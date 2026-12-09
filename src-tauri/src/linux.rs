use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder, Window};
use zbus::{fdo::DBusProxy, Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

#[derive(Default, Serialize)]
pub struct BatteryDetails {
    pub present: bool,
    pub percent: Option<u8>,
    pub plugged_in: bool,
    pub charging: bool,
    pub seconds_left: Option<u64>,
    pub seconds_to_full: Option<u64>,
    pub health_percent: Option<u8>,
    pub power_mode: Option<&'static str>,
}

#[derive(Clone, Serialize)]
pub struct VolumeChangeEvent {
    pub volume: f32,
    pub is_muted: bool,
}

#[derive(Clone, Serialize)]
pub struct MediaInfo {
    pub title: String,
    pub artist: String,
    pub is_playing: bool,
    pub has_media: bool,
    pub artwork: Option<Vec<String>>,
    pub position_ms: i64,
    pub duration_ms: i64,
    pub seek_enabled: bool,
    pub position_updated_at: u64,
}

static CPU_SAMPLE: Mutex<Option<(u64, u64)>> = Mutex::new(None);
static NETWORK_SAMPLE: Mutex<Option<(u64, u64, std::time::Instant)>> = Mutex::new(None);

fn wpctl(args: &[&str]) -> Result<String, String> {
    let output = Command::new("wpctl")
        .args(args)
        .output()
        .map_err(|error| format!("Failed to run wpctl: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "wpctl {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn volume_state() -> Result<VolumeChangeEvent, String> {
    let output = wpctl(&["get-volume", "@DEFAULT_AUDIO_SINK@"])?;
    let volume = output
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<f32>().ok())
        .ok_or_else(|| format!("Unrecognized wpctl volume output: {output}"))?;
    Ok(VolumeChangeEvent {
        volume: volume.clamp(0.0, 1.0),
        is_muted: output.contains("[MUTED]"),
    })
}

#[tauri::command]
pub fn get_volume() -> Result<f32, String> {
    volume_state().map(|state| state.volume)
}

#[tauri::command]
pub fn get_volume_state() -> Result<VolumeChangeEvent, String> {
    volume_state()
}

#[tauri::command]
pub fn set_volume(volume: f32) -> Result<(), String> {
    if !volume.is_finite() {
        return Err("Volume must be a finite number".into());
    }
    wpctl(&[
        "set-volume",
        "@DEFAULT_AUDIO_SINK@",
        &format!("{:.3}", volume.clamp(0.0, 1.0)),
    ])?;
    Ok(())
}

#[tauri::command]
pub fn set_mute(muted: bool) -> Result<(), String> {
    wpctl(&[
        "set-mute",
        "@DEFAULT_AUDIO_SINK@",
        if muted { "1" } else { "0" },
    ])?;
    Ok(())
}

fn battery_details() -> Result<BatteryDetails, String> {
    let supplies = fs::read_dir("/sys/class/power_supply")
        .map_err(|error| format!("Failed to read power supplies: {error}"))?;
    let mut details = BatteryDetails::default();
    let mut external_online = false;
    for entry in supplies {
        let entry = entry.map_err(|error| format!("Failed to read power supply: {error}"))?;
        let path = entry.path();
        let kind = fs::read_to_string(path.join("type"))
            .map_err(|error| format!("Failed to read power supply type: {error}"))?;
        if kind.trim() == "Battery" {
            details.present = true;
            details.percent = fs::read_to_string(path.join("capacity"))
                .ok()
                .and_then(|value| value.trim().parse::<u8>().ok())
                .filter(|value| *value <= 100);
            let status = fs::read_to_string(path.join("status")).unwrap_or_default();
            details.charging = status.trim().eq_ignore_ascii_case("charging");
            let full = read_power_value(&path, "charge_full")
                .or_else(|| read_power_value(&path, "energy_full"));
            let design = read_power_value(&path, "charge_full_design")
                .or_else(|| read_power_value(&path, "energy_full_design"));
            details.health_percent = full
                .zip(design)
                .filter(|(_full, design)| *design > 0)
                .map(|(full, design)| ((full.saturating_mul(100) / design).min(100)) as u8);
        } else if fs::read_to_string(path.join("online"))
            .ok()
            .is_some_and(|value| value.trim() == "1")
        {
            external_online = true;
        }
    }
    details.plugged_in = external_online;
    Ok(details)
}

fn read_power_value(path: &std::path::Path, name: &str) -> Option<u64> {
    fs::read_to_string(path.join(name))
        .ok()
        .and_then(|value| value.trim().parse().ok())
}

#[tauri::command]
pub async fn get_battery_details() -> Result<BatteryDetails, String> {
    battery_details()
}

async fn mpris_player() -> Result<(Connection, String), String> {
    let connection = Connection::session()
        .await
        .map_err(|error| format!("Failed to connect to the session D-Bus: {error}"))?;
    let dbus = DBusProxy::new(&connection)
        .await
        .map_err(|error| format!("Failed to query MPRIS players: {error}"))?;
    let names = dbus
        .list_names()
        .await
        .map_err(|error| format!("Failed to list session D-Bus names: {error}"))?;
    let player = names
        .into_iter()
        .map(|name| name.to_string())
        .find(|name| name.starts_with("org.mpris.MediaPlayer2."));
    player
        .map(|name| (connection, name))
        .ok_or_else(|| "No MPRIS media player is available".into())
}

async fn mpris_call(method: &str, position: Option<i64>) -> Result<(), String> {
    let (connection, name) = mpris_player().await?;
    let proxy = Proxy::new(
        &connection,
        name.as_str(),
        "/org/mpris/MediaPlayer2",
        "org.mpris.MediaPlayer2.Player",
    )
    .await
    .map_err(|error| format!("Failed to connect to the MPRIS player: {error}"))?;
    if let Some(position) = position {
        let metadata: HashMap<String, OwnedValue> = proxy
            .get_property("Metadata")
            .await
            .map_err(|error| format!("Failed to read MPRIS metadata: {error}"))?;
        let track_id: OwnedObjectPath = metadata
            .get("mpris:trackid")
            .cloned()
            .ok_or_else(|| "MPRIS player did not provide a track id".to_string())?
            .try_into()
            .map_err(|error| format!("Invalid MPRIS track id: {error}"))?;
        proxy
            .call::<_, _, ()>("SetPosition", &(track_id, position.max(0) * 1000))
            .await
            .map_err(|error| format!("Failed to seek the MPRIS player: {error}"))?;
    } else {
        proxy
            .call::<_, _, ()>(method, &())
            .await
            .map_err(|error| format!("MPRIS {method} failed: {error}"))?;
    }
    Ok(())
}

#[tauri::command]
pub async fn media_play_pause() -> Result<(), String> {
    mpris_call("PlayPause", None).await
}

#[tauri::command]
pub async fn media_next() -> Result<(), String> {
    mpris_call("Next", None).await
}

#[tauri::command]
pub async fn media_previous() -> Result<(), String> {
    mpris_call("Previous", None).await
}

#[tauri::command]
pub async fn media_seek(position_ms: f64) -> Result<(), String> {
    if !position_ms.is_finite() || position_ms < 0.0 {
        return Err("Media position must be a non-negative finite number".into());
    }
    mpris_call("SetPosition", Some(position_ms.min(i64::MAX as f64) as i64)).await
}

fn property_string(metadata: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    metadata
        .get(key)
        .and_then(|value| String::try_from(value.clone()).ok())
}

async fn read_mpris_media() -> Result<MediaInfo, String> {
    let (connection, name) = mpris_player().await?;
    let proxy = Proxy::new(
        &connection,
        name.as_str(),
        "/org/mpris/MediaPlayer2",
        "org.mpris.MediaPlayer2.Player",
    )
    .await
    .map_err(|error| format!("Failed to connect to the MPRIS player: {error}"))?;
    let metadata: HashMap<String, OwnedValue> = proxy
        .get_property("Metadata")
        .await
        .map_err(|error| format!("Failed to read MPRIS metadata: {error}"))?;
    let playback: String = proxy
        .get_property("PlaybackStatus")
        .await
        .map_err(|error| format!("Failed to read MPRIS playback status: {error}"))?;
    let position_us: i64 = proxy.get_property("Position").await.unwrap_or_default();
    let artists: Option<Vec<String>> = metadata
        .get("xesam:artist")
        .and_then(|value| Vec::<String>::try_from(value.clone()).ok());
    let duration_us: i64 = metadata
        .get("mpris:length")
        .and_then(|value| i64::try_from(value.clone()).ok())
        .unwrap_or_default();
    let title = property_string(&metadata, "xesam:title").unwrap_or_default();
    let artist = artists
        .and_then(|values| values.into_iter().next())
        .unwrap_or_default();
    let has_media = !title.is_empty() || !artist.is_empty();
    Ok(MediaInfo {
        title,
        artist,
        is_playing: playback == "Playing",
        has_media,
        artwork: None,
        position_ms: position_us.max(0) / 1000,
        duration_ms: duration_us.max(0) / 1000,
        seek_enabled: true,
        position_updated_at: now_ms(),
    })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

fn emit_media(app: &AppHandle) {
    tauri::async_runtime::spawn({
        let app = app.clone();
        async move {
            let media = read_mpris_media().await.unwrap_or(MediaInfo {
                title: String::new(),
                artist: String::new(),
                is_playing: false,
                has_media: false,
                artwork: None,
                position_ms: 0,
                duration_ms: 0,
                seek_enabled: false,
                position_updated_at: now_ms(),
            });
            let _ = app.emit("media-update", media);
        }
    });
}

#[tauri::command]
pub fn open_settings_window(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("settings") {
        window.center().map_err(|error| error.to_string())?;
        window.show().map_err(|error| error.to_string())?;
        window.set_focus().map_err(|error| error.to_string())?;
    } else {
        WebviewWindowBuilder::new(
            &app,
            "settings",
            WebviewUrl::App("settings.html".into()),
        )
        .title("Bloom Settings")
        .inner_size(740.0, 560.0)
        .decorations(false)
        .center()
        .build()
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub fn set_ignore_cursor_events(window: Window, ignore: bool) -> Result<(), String> {
    window
        .set_ignore_cursor_events(ignore)
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub fn init_dock(_app: AppHandle, _mode: String) {}

#[tauri::command]
pub fn toggle_dock(app: AppHandle, enable: bool) -> Result<(), String> {
    if !enable {
        if let Some(window) = app.get_webview_window("dock") {
            window.destroy().map_err(|error| error.to_string())?;
        }
        return Ok(());
    }

    let window = if let Some(window) = app.get_webview_window("dock") {
        window
    } else {
        WebviewWindowBuilder::new(
            &app,
            "dock",
            WebviewUrl::App("dock.html".into()),
        )
        .title("Bloom Dock")
        .inner_size(1920.0, 600.0)
        .position(0.0, 480.0)
        .decorations(false)
        .transparent(true)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .closable(false)
        .always_on_top(true)
        .visible_on_all_workspaces(true)
        .skip_taskbar(true)
        .shadow(false)
        .visible(true)
        .build()
        .map_err(|error| error.to_string())?
    };
    window.show().map_err(|error| error.to_string())
}

#[tauri::command]
pub fn hide_overlay(app: AppHandle) {
    if let Some(window) = app.get_webview_window("overlay") {
        let _ = window.hide();
    }
}

#[tauri::command]
pub fn get_cpu_usage() -> Result<u32, String> {
    let stat = fs::read_to_string("/proc/stat").map_err(|error| error.to_string())?;
    let line = stat.lines().next().ok_or("Missing CPU statistics")?;
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|error| format!("Invalid CPU statistics: {error}"))?;
    if values.len() < 4 {
        return Err("Incomplete CPU statistics".into());
    }
    let idle = values[3] + values.get(4).copied().unwrap_or_default();
    let total: u64 = values.iter().sum();
    let mut sample = CPU_SAMPLE.lock().map_err(|error| error.to_string())?;
    let usage = if let Some((previous_total, previous_idle)) = *sample {
        let total_delta = total.saturating_sub(previous_total);
        let idle_delta = idle.saturating_sub(previous_idle);
        if total_delta == 0 {
            0
        } else {
            ((total_delta.saturating_sub(idle_delta)) * 100 / total_delta) as u32
        }
    } else {
        0
    };
    *sample = Some((total, idle));
    Ok(usage.min(100))
}

#[tauri::command]
pub fn get_ram_usage() -> Result<f32, String> {
    let meminfo = fs::read_to_string("/proc/meminfo").map_err(|error| error.to_string())?;
    let read_kib = |key: &str| {
        meminfo
            .lines()
            .find(|line| line.starts_with(key))
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|value| value.parse::<u64>().ok())
    };
    let total = read_kib("MemTotal:").ok_or("Missing total memory")?;
    let available = read_kib("MemAvailable:").ok_or("Missing available memory")?;
    if total == 0 {
        return Err("Total memory is zero".into());
    }
    Ok((total.saturating_sub(available) as f32 / total as f32) * 100.0)
}

#[tauri::command]
pub fn get_disk_space() -> Result<u64, String> {
    let output = Command::new("df")
        .args(["-Pk", "/"])
        .output()
        .map_err(|error| format!("Failed to run df: {error}"))?;
    if !output.status.success() {
        return Err(format!("df failed: {}", String::from_utf8_lossy(&output.stderr)));
    }
    let line = String::from_utf8_lossy(&output.stdout)
        .lines()
        .nth(1)
        .ok_or("Missing disk usage data")?
        .to_string();
    let available_kib = line
        .split_whitespace()
        .nth(3)
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or("Invalid disk usage data")?;
    Ok(available_kib * 1024)
}

#[tauri::command]
pub fn get_network_speed() -> Result<(u64, u64), String> {
    let content = fs::read_to_string("/proc/net/dev").map_err(|error| error.to_string())?;
    let (mut received, mut transmitted) = (0_u64, 0_u64);
    for line in content.lines().skip(2) {
        let Some((interface, stats)) = line.split_once(':') else {
            continue;
        };
        if interface.trim() == "lo" {
            continue;
        }
        let values: Vec<u64> = stats
            .split_whitespace()
            .filter_map(|value| value.parse().ok())
            .collect();
        if values.len() >= 9 {
            received += values[0];
            transmitted += values[8];
        }
    }
    let now = std::time::Instant::now();
    let mut sample = NETWORK_SAMPLE.lock().map_err(|error| error.to_string())?;
    let speed = sample
        .replace((received, transmitted, now))
        .map(|(old_rx, old_tx, old_time)| {
            let elapsed = now.duration_since(old_time).as_secs_f64().max(0.001);
            (
                (received.saturating_sub(old_rx) as f64 / elapsed) as u64,
                (transmitted.saturating_sub(old_tx) as f64 / elapsed) as u64,
            )
        })
        .unwrap_or_default();
    Ok(speed)
}

#[tauri::command]
pub fn get_brightness() -> u32 {
    let Ok(backlights) = fs::read_dir("/sys/class/backlight") else {
        return 0;
    };
    for entry in backlights.flatten() {
        let path = entry.path();
        let brightness = fs::read_to_string(path.join("brightness"))
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok());
        let maximum = fs::read_to_string(path.join("max_brightness"))
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok());
        if let (Some(brightness), Some(maximum)) = (brightness, maximum.filter(|v| *v > 0)) {
            return brightness.saturating_mul(100) / maximum;
        }
    }
    0
}

pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_drag::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![]),
        ))
        .invoke_handler(tauri::generate_handler![
            get_battery_details,
            get_brightness,
            get_cpu_usage,
            get_disk_space,
            get_network_speed,
            get_ram_usage,
            get_volume,
            get_volume_state,
            hide_overlay,
            init_dock,
            media_next,
            media_play_pause,
            media_previous,
            media_seek,
            open_settings_window,
            set_ignore_cursor_events,
            set_mute,
            set_volume,
            toggle_dock
        ])
        .setup(|app| {
            if let Some(window) = app.get_webview_window("main") {
                let monitor = window
                    .primary_monitor()?
                    .ok_or_else(|| std::io::Error::other("Primary monitor is unavailable"))?;
                let size = window.outer_size()?;
                let monitor_position = monitor.position();
                let monitor_size = monitor.size();
                let x =
                    monitor_position.x + (monitor_size.width as i32 - size.width as i32) / 2;
                let y = monitor_position.y + 32;
                window.set_position(tauri::PhysicalPosition::new(x, y))?;
                window.set_always_on_top(true)?;
                window.set_skip_taskbar(true)?;
                window.show()?;
            }
            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    emit_media(&app_handle);
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Bloom for Linux");
    app.run(|_, _| {});
}

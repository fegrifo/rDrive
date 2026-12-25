use crate::config::AppConfig;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

const APP_DESKTOP_NAME: &str = "rdrive.desktop";
const APP_ICON_NAME: &str = "rdrive";
const EMBEDDED_SVG: &str = include_str!("../assets/gdrive-fuse.svg");

fn applications_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from(".local/share"))
        .join("applications")
}

fn icons_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from(".local/share"))
        .join("icons/hicolor/scalable/apps")
}

fn autostart_file_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("autostart")
        .join(APP_DESKTOP_NAME)
}

fn current_exe_str() -> String {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "gdrive-fuse".to_string())
}

fn desktop_entry_content(exec_cmd: &str) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=rDrive\n\
         Comment=Sua nuvem sob demanda, montada direto no explorador de arquivos do Linux — feito em Rust\n\
         Exec={exec_cmd}\n\
         Icon={APP_ICON_NAME}\n\
         Terminal=false\n\
         Categories=Utility;Network;FileTransfer;\n\
         StartupNotify=true\n"
    )
}

/// Installs `~/.local/share/icons/hicolor/scalable/apps/rdrive.svg` and
/// `~/.local/share/applications/rdrive.desktop` so the app appears in the system launcher.
pub fn ensure_desktop_entry_installed() -> Result<()> {
    let icon_dir = icons_dir();
    std::fs::create_dir_all(&icon_dir)?;
    let icon_path = icon_dir.join("rdrive.svg");
    if !icon_path.exists() {
        std::fs::write(&icon_path, EMBEDDED_SVG)
            .with_context(|| format!("Failed to write icon at {}", icon_path.display()))?;
    }

    let app_dir = applications_dir();
    std::fs::create_dir_all(&app_dir)?;
    let desktop_path = app_dir.join(APP_DESKTOP_NAME);
    let exec_cmd = current_exe_str();
    std::fs::write(&desktop_path, desktop_entry_content(&exec_cmd))
        .with_context(|| format!("Failed to write desktop entry at {}", desktop_path.display()))?;

    Ok(())
}

pub fn is_autostart_enabled() -> bool {
    autostart_file_path().exists()
}

pub fn set_autostart(enabled: bool) -> Result<()> {
    let path = autostart_file_path();
    if enabled {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let exec_cmd = current_exe_str();
        std::fs::write(&path, desktop_entry_content(&exec_cmd))
            .with_context(|| format!("Failed to enable autostart at {}", path.display()))?;
    } else if path.exists() {
        std::fs::remove_file(&path)
            .with_context(|| format!("Failed to remove autostart at {}", path.display()))?;
    }
    Ok(())
}

pub fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total += dir_size_bytes(&p);
        } else if let Ok(meta) = entry.metadata() {
            total += meta.len();
        }
    }
    total
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_gb(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    format!("{:.2} GB", (bytes as f64) / GB)
}

pub fn clear_files_cache() -> Result<()> {
    let dir = AppConfig::files_cache_dir();
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    std::fs::create_dir_all(&dir)?;
    Ok(())
}

pub fn clear_thumbnails_cache() -> Result<()> {
    let base = AppConfig::thumbnails_cache_dir();
    for sub in ["normal", "large"] {
        let dir = base.join(sub);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
            std::fs::create_dir_all(&dir)?;
        }
    }
    Ok(())
}

/// Sends a lightweight desktop notification via `notify-send` when files finish syncing.
pub fn send_sync_notification(body: &str) {
    let _ = std::process::Command::new("notify-send")
        .args(["-a", "rDrive", "-i", APP_ICON_NAME, "rDrive", body])
        .spawn();
}

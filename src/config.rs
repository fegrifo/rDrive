use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    #[default]
    KeepBoth,
    LocalWins,
    RemoteWins,
}

impl ConflictPolicy {
    pub fn from_index(idx: i32) -> Self {
        match idx {
            1 => Self::LocalWins,
            2 => Self::RemoteWins,
            _ => Self::KeepBoth,
        }
    }

    pub fn to_index(self) -> i32 {
        match self {
            Self::KeepBoth => 0,
            Self::LocalWins => 1,
            Self::RemoteWins => 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub mount_point: PathBuf,
    pub cache_limit_bytes: u64,
    /// Number of days an unpinned cached file remains offline before eviction (0 = unlimited).
    pub offline_ttl_days: u32,
    /// Conflict resolution policy when a file is edited both offline and in the cloud.
    pub conflict_policy: ConflictPolicy,
    /// UI language code (e.g. "en", "pt", "es", "zh", "hi", "fr", "ar", "bn", "ru", "id").
    pub language: Option<String>,
    pub oauth_client_id: Option<String>,
    pub oauth_client_secret: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        Self {
            mount_point: home.join("GoogleDrive"),
            cache_limit_bytes: 5 * 1024 * 1024 * 1024, // 5 GiB
            offline_ttl_days: 7,
            conflict_policy: ConflictPolicy::KeepBoth,
            language: None,
            oauth_client_id: None,
            oauth_client_secret: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoogleCredentialsFile {
    installed: Option<GoogleInstalledCreds>,
    web: Option<GoogleInstalledCreds>,
}

#[derive(Debug, Deserialize)]
struct GoogleInstalledCreds {
    client_id: String,
    client_secret: Option<String>,
}

impl AppConfig {
    pub fn config_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from(".config"))
            .join("gdrive-fuse")
    }

    pub fn config_file_path() -> PathBuf {
        Self::config_dir().join("config.toml")
    }

    pub fn credentials_json_path() -> PathBuf {
        Self::config_dir().join("credentials.json")
    }

    pub fn cache_dir() -> PathBuf {
        dirs::cache_dir()
            .unwrap_or_else(|| PathBuf::from(".cache"))
            .join("gdrive-fuse")
    }

    pub fn files_cache_dir() -> PathBuf {
        Self::cache_dir().join("files")
    }

    pub fn thumbnails_cache_dir() -> PathBuf {
        dirs::cache_dir()
            .unwrap_or_else(|| PathBuf::from(".cache"))
            .join("thumbnails")
    }

    pub fn db_path() -> PathBuf {
        Self::cache_dir().join("metadata.db")
    }

    pub fn save(&self) -> Result<()> {
        let dir = Self::config_dir();
        std::fs::create_dir_all(&dir)?;
        let path = Self::config_file_path();
        let toml_str = toml::to_string_pretty(self)
            .context("Failed to serialize AppConfig to TOML")?;
        std::fs::write(&path, toml_str)
            .with_context(|| format!("Failed to write config file at {}", path.display()))?;
        Ok(())
    }

    /// Returns `(client_id, client_secret)` if configured via `config.toml`,
    /// `credentials.json`, or `GDRIVE_CLIENT_ID` / `GDRIVE_CLIENT_SECRET`.
    pub fn effective_oauth_credentials(&self) -> Option<(String, Option<String>)> {
        self.oauth_client_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| (id.to_string(), self.oauth_client_secret.clone()))
    }

    /// Loads config from `~/.config/gdrive-fuse/config.toml` and `credentials.json`
    /// if present, then overlays `GDRIVE_CLIENT_ID` and `GDRIVE_CLIENT_SECRET`.
    pub fn load() -> Result<Self> {
        let path = Self::config_file_path();
        let mut cfg = if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("Failed to read config file at {}", path.display()))?;
            toml::from_str::<AppConfig>(&raw)
                .with_context(|| format!("Failed to parse TOML in {}", path.display()))?
        } else {
            Self::default()
        };

        if cfg.oauth_client_id.is_none() {
            let creds_path = Self::credentials_json_path();
            if creds_path.exists() {
                let raw = std::fs::read_to_string(&creds_path).with_context(|| {
                    format!("Failed to read Google credentials at {}", creds_path.display())
                })?;
                let parsed: GoogleCredentialsFile =
                    serde_json::from_str(&raw).with_context(|| {
                        format!(
                            "Failed to parse Google credentials JSON at {}",
                            creds_path.display()
                        )
                    })?;
                if let Some(creds) = parsed.installed.or(parsed.web) {
                    cfg.oauth_client_id = Some(creds.client_id);
                    if cfg.oauth_client_secret.is_none() {
                        cfg.oauth_client_secret = creds.client_secret;
                    }
                }
            }
        }

        if let Ok(id) = std::env::var("GDRIVE_CLIENT_ID")
            && !id.trim().is_empty()
        {
            cfg.oauth_client_id = Some(id);
        }

        if let Ok(secret) = std::env::var("GDRIVE_CLIENT_SECRET")
            && !secret.trim().is_empty()
        {
            cfg.oauth_client_secret = Some(secret);
        }

        Ok(cfg)
    }
}

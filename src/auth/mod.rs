pub mod oauth_pkce;

use crate::config::AppConfig;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
struct CachedToken {
    access_token: String,
    expires_at: Instant,
    account_email: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AuthCheckReport {
    pub access_token_preview: String,
    pub expires_in_secs: u64,
    pub drive_user_email: Option<String>,
    pub drive_user_name: Option<String>,
    pub storage_usage_bytes: Option<u64>,
    pub storage_limit_bytes: Option<u64>,
    pub drive_api_ok: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveAboutResponse {
    user: Option<DriveUser>,
    storage_quota: Option<DriveStorageQuota>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveStorageQuota {
    usage: Option<String>,
    limit: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveUser {
    display_name: Option<String>,
    email_address: Option<String>,
}

/// Manages authentication via OAuth2 Loopback (`127.0.0.1`) + PKCE and
/// persists the `refresh_token` + account email in `org.freedesktop.secrets`.
#[derive(Clone)]
pub struct AuthManager {
    config: Arc<RwLock<AppConfig>>,
    http: reqwest::Client,
    cached: Arc<Mutex<Option<CachedToken>>>,
}

impl AuthManager {
    pub fn new(config: AppConfig) -> Self {
        Self {
            config: Arc::new(RwLock::new(config)),
            http: reqwest::Client::new(),
            cached: Arc::new(Mutex::new(None)),
        }
    }

    pub fn has_oauth_credentials(&self) -> bool {
        self.config
            .read()
            .expect("config lock poisoned")
            .effective_oauth_credentials()
            .is_some()
    }

    pub fn update_oauth_credentials(
        &self,
        client_id: String,
        client_secret: Option<String>,
    ) -> Result<()> {
        let mut cfg = self.config.write().expect("config lock poisoned");
        cfg.oauth_client_id = Some(client_id.trim().to_string());
        cfg.oauth_client_secret = client_secret
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        cfg.save()
    }

    pub fn has_saved_session(&self) -> bool {
        oauth_pkce::load_refresh_token()
            .ok()
            .flatten()
            .is_some()
    }

    pub fn saved_account_email(&self) -> Option<String> {
        oauth_pkce::load_account_email().ok().flatten()
    }

    /// Clears the in-memory token and removes `refresh_token` + email from the system keyring.
    pub async fn disconnect(&self) -> Result<()> {
        {
            let mut guard = self.cached.lock().await;
            *guard = None;
        }
        oauth_pkce::clear_credentials()
    }

    /// Returns a valid `access_token`, refreshing silently via `refresh_token`.
    /// Never launches a browser in the background if the 7-day token expired.
    pub async fn get_access_token(&self) -> Result<(String, Option<String>, u64)> {
        {
            let guard = self.cached.lock().await;
            if let Some(tok) = guard.as_ref() {
                let now = Instant::now();
                if tok.expires_at > now + Duration::from_secs(60) {
                    let remaining = tok.expires_at.saturating_duration_since(now).as_secs();
                    return Ok((
                        tok.access_token.clone(),
                        tok.account_email.clone(),
                        remaining,
                    ));
                }
            }
        }

        let (fresh, expires_in) = self.acquire_fresh_token(false).await?;
        let mut guard = self.cached.lock().await;
        *guard = Some(fresh.clone());
        Ok((fresh.access_token, fresh.account_email, expires_in))
    }

    /// Acquires a token (via saved `refresh_token` or interactive browser PKCE)
    /// and validates it against Google Drive API v3.
    pub async fn check_auth(&self) -> Result<AuthCheckReport> {
        self.check_auth_inner(true).await
    }

    /// Validates session silently using only the stored `refresh_token` (no browser popup).
    pub async fn check_auth_silent(&self) -> Result<AuthCheckReport> {
        self.check_auth_inner(false).await
    }

    async fn check_auth_inner(&self, allow_interactive: bool) -> Result<AuthCheckReport> {
        let (tok, expires_in) = self.acquire_fresh_token(allow_interactive).await?;

        let preview = if tok.access_token.len() > 14 {
            format!(
                "{}...{}",
                &tok.access_token[..8],
                &tok.access_token[tok.access_token.len() - 4..]
            )
        } else {
            "<token>".to_string()
        };

        let (drive_api_ok, drive_user_email, drive_user_name, storage_usage_bytes, storage_limit_bytes, api_note) =
            self.verify_drive_api(&tok.access_token).await;

        if let Some(email) = &drive_user_email {
            let _ = oauth_pkce::save_account_email(email);
        }

        let mut notes = Vec::new();
        if let Some(note) = api_note {
            notes.push(note);
        }

        Ok(AuthCheckReport {
            access_token_preview: preview,
            expires_in_secs: expires_in,
            drive_user_email,
            drive_user_name,
            storage_usage_bytes,
            storage_limit_bytes,
            drive_api_ok,
            notes,
        })
    }

    async fn acquire_fresh_token(&self, allow_interactive: bool) -> Result<(CachedToken, u64)> {
        let creds = self
            .config
            .read()
            .expect("config lock poisoned")
            .effective_oauth_credentials();
        let Some((client_id, client_secret)) = creds else {
            bail!(
                "Client ID OAuth não configurado. Configure via tela inicial, ~/.config/gdrive-fuse/credentials.json ou GDRIVE_CLIENT_ID."
            );
        };
        let pkce_tok = if allow_interactive {
            oauth_pkce::get_or_login(&client_id, client_secret.as_deref())
                .await
                .context("OAuth2 PKCE authentication failed")?
        } else {
            match oauth_pkce::refresh_only(&client_id, client_secret.as_deref()).await? {
                Some(tok) => tok,
                None => bail!("Sessão expirada (7 dias). Clique em 'Entrar com o Google' para renovar."),
            }
        };

        let mut email = self.saved_account_email();
        if email.is_none() {
            let (_, fetched_email, _, _, _, _) = self.verify_drive_api(&pkce_tok.access_token).await;
            if let Some(e) = fetched_email {
                let _ = oauth_pkce::save_account_email(&e);
                email = Some(e);
            }
        }

        let ttl = pkce_tok.expires_in_secs;
        let cached = CachedToken {
            access_token: pkce_tok.access_token,
            expires_at: Instant::now() + Duration::from_secs(ttl),
            account_email: email,
        };
        Ok((cached, ttl))
    }

    async fn verify_drive_api(
        &self,
        access_token: &str,
    ) -> (
        bool,
        Option<String>,
        Option<String>,
        Option<u64>,
        Option<u64>,
        Option<String>,
    ) {
        let res = self
            .http
            .get("https://www.googleapis.com/drive/v3/about")
            .query(&[(
                "fields",
                "user(emailAddress,displayName),storageQuota(usage,limit)",
            )])
            .bearer_auth(access_token)
            .send()
            .await;

        match res {
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<DriveAboutResponse>().await {
                    Ok(about) => {
                        let email = about.user.as_ref().and_then(|u| u.email_address.clone());
                        let name = about.user.as_ref().and_then(|u| u.display_name.clone());
                        let usage = about
                            .storage_quota
                            .as_ref()
                            .and_then(|q| q.usage.as_deref())
                            .and_then(|s| s.parse::<u64>().ok());
                        let limit = about
                            .storage_quota
                            .as_ref()
                            .and_then(|q| q.limit.as_deref())
                            .and_then(|s| s.parse::<u64>().ok());
                        (true, email, name, usage, limit, None)
                    }
                    Err(e) => (
                        true,
                        None,
                        None,
                        None,
                        None,
                        Some(format!("Drive API respondeu 200, mas falhou parse JSON: {e}")),
                    ),
                }
            }
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                (
                    false,
                    None,
                    None,
                    None,
                    None,
                    Some(format!("Drive API retornou HTTP {status}: {body}")),
                )
            }
            Err(e) => (
                false,
                None,
                None,
                None,
                None,
                Some(format!("Erro de rede ao validar Drive API: {e}")),
            ),
        }
    }
}

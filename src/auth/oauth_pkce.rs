use anyhow::{Context, Result, bail};
use oauth2::basic::BasicClient;
use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, PkceCodeChallenge, RedirectUrl,
    RefreshToken, Scope, TokenResponse, TokenUrl, reqwest::async_http_client,
};
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive";

const KEYRING_SERVICE: &str = "gdrive-fuse";
const KEYRING_REFRESH_USER: &str = "google_oauth_refresh_token";
const KEYRING_EMAIL_USER: &str = "google_account_email";

#[derive(Debug, Clone)]
pub struct PkceToken {
    pub access_token: String,
    pub expires_in_secs: u64,
}

fn build_oauth_client(
    client_id: &str,
    client_secret: Option<&str>,
    redirect_url: Option<String>,
) -> Result<BasicClient> {
    let mut client = BasicClient::new(
        ClientId::new(client_id.to_string()),
        client_secret.map(|s| ClientSecret::new(s.to_string())),
        AuthUrl::new(GOOGLE_AUTH_URL.to_string())?,
        Some(TokenUrl::new(GOOGLE_TOKEN_URL.to_string())?),
    );

    if let Some(url) = redirect_url {
        client = client.set_redirect_uri(RedirectUrl::new(url)?);
    }

    Ok(client)
}

fn keyring_get(user: &str) -> Result<Option<String>> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, user)
        .context("Failed to open system keyring entry")?;
    match entry.get_password() {
        Ok(val) if !val.trim().is_empty() => Ok(Some(val)),
        Ok(_) | Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("Keyring read error ({user}): {e}")),
    }
}

fn keyring_set(user: &str, value: &str) -> Result<()> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, user)
        .context("Failed to open system keyring entry")?;
    entry
        .set_password(value)
        .with_context(|| format!("Failed to store {user} in system keyring (org.freedesktop.secrets)"))?;
    Ok(())
}

fn keyring_delete(user: &str) -> Result<()> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, user)?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(anyhow::anyhow!("Failed to clear keyring entry ({user}): {e}")),
    }
}

pub fn load_refresh_token() -> Result<Option<String>> {
    keyring_get(KEYRING_REFRESH_USER)
}

pub fn load_account_email() -> Result<Option<String>> {
    keyring_get(KEYRING_EMAIL_USER)
}

pub fn save_account_email(email: &str) -> Result<()> {
    keyring_set(KEYRING_EMAIL_USER, email)
}

/// Clears both the stored `refresh_token` and the connected account email from the system keyring.
pub fn clear_credentials() -> Result<()> {
    keyring_delete(KEYRING_REFRESH_USER)?;
    keyring_delete(KEYRING_EMAIL_USER)?;
    Ok(())
}

/// Tries to refresh an `access_token` silently using the stored `refresh_token`.
/// Returns `Ok(None)` if no token is stored or if the 7-day Testing token expired.
pub async fn refresh_only(
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<Option<PkceToken>> {
    if let Some(refresh) = load_refresh_token()? {
        tracing::debug!("Found stored refresh_token in keyring; refreshing access_token");
        let client = build_oauth_client(client_id, client_secret, None)?;
        match client
            .exchange_refresh_token(&RefreshToken::new(refresh))
            .request_async(async_http_client)
            .await
        {
            Ok(resp) => {
                if let Some(new_refresh) = resp.refresh_token() {
                    let _ = keyring_set(KEYRING_REFRESH_USER, new_refresh.secret());
                }
                return Ok(Some(PkceToken {
                    access_token: resp.access_token().secret().clone(),
                    expires_in_secs: resp.expires_in().map(|d| d.as_secs()).unwrap_or(3600),
                }));
            }
            Err(e) => {
                tracing::warn!("Stored refresh_token failed/expired ({e})");
                return Ok(None);
            }
        }
    }
    Ok(None)
}

/// Refreshes an access token using a stored refresh_token, or runs interactive
/// browser PKCE login if no valid refresh_token is available.
pub async fn get_or_login(
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<PkceToken> {
    if let Some(tok) = refresh_only(client_id, client_secret).await? {
        return Ok(tok);
    }
    interactive_pkce_login(client_id, client_secret).await
}

async fn interactive_pkce_login(
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<PkceToken> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("Failed to bind local OAuth2 loopback listener")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}");

    let client = build_oauth_client(client_id, client_secret, Some(redirect_uri))?;
    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

    let (auth_url, csrf_token) = client
        .authorize_url(CsrfToken::new_random)
        .add_scope(Scope::new(DRIVE_SCOPE.to_string()))
        .add_extra_param("access_type", "offline")
        .add_extra_param("prompt", "select_account consent")
        .set_pkce_challenge(pkce_challenge)
        .url();

    tracing::info!("Abrindo navegador para login OAuth2 PKCE (select_account)...");
    if let Err(e) = open::that(auth_url.as_str()) {
        tracing::warn!("Não foi possível abrir o navegador automaticamente ({e}). Abra manualmente:\n{auth_url}");
    }

    let (code, state) = wait_for_callback(listener).await?;
    if state != *csrf_token.secret() {
        bail!("OAuth2 CSRF state mismatch; aborting authentication");
    }

    let token_resp = client
        .exchange_code(AuthorizationCode::new(code))
        .set_pkce_verifier(pkce_verifier)
        .request_async(async_http_client)
        .await
        .context("Failed to exchange OAuth2 authorization code for tokens")?;

    if let Some(refresh) = token_resp.refresh_token() {
        keyring_set(KEYRING_REFRESH_USER, refresh.secret())?;
    } else {
        tracing::warn!("Google did not return a refresh_token; session may not persist");
    }

    Ok(PkceToken {
        access_token: token_resp.access_token().secret().clone(),
        expires_in_secs: token_resp
            .expires_in()
            .map(|d| d.as_secs())
            .unwrap_or(3600),
    })
}

async fn wait_for_callback(listener: TcpListener) -> Result<(String, String)> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            continue;
        }

        let req_str = String::from_utf8_lossy(&buf[..n]);
        let first_line = req_str.lines().next().unwrap_or_default();
        let path = first_line.split_whitespace().nth(1).unwrap_or("/");

        if path.starts_with("/favicon.ico") {
            let _ = stream
                .write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n")
                .await;
            continue;
        }

        let parsed = Url::parse(&format!("http://127.0.0.1{path}"))
            .context("Failed to parse OAuth2 callback URL")?;
        let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();

        if let Some(err) = params.get("error") {
            let body = format!(
                "<html><body><h2>Autenticacao cancelada</h2><p>Erro: {err}</p></body></html>"
            );
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            bail!("OAuth2 provider returned error: {err}");
        }

        if let (Some(code), Some(state)) = (params.get("code"), params.get("state")) {
            let body = "<html><body><h2>rDrive conectado!</h2><p>Voce ja pode fechar esta aba.</p></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            return Ok((code.clone(), state.clone()));
        }

        let _ = stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nMissing code/state")
            .await;
    }
}

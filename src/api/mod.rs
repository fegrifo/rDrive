use crate::auth::AuthManager;
use crate::db::{DriveFileRecord, MetadataDb};
use anyhow::{Context, Result, bail};
use chrono::DateTime;
use reqwest::{Response, StatusCode};
use serde::Deserialize;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

const DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const FILE_FIELDS: &str = "id,name,mimeType,size,modifiedTime,parents,md5Checksum,webViewLink,thumbnailLink,trashed";

#[derive(Debug, Clone, Default)]
pub struct SyncStats {
    pub was_initial: bool,
    pub upserted: usize,
    pub removed: usize,
    pub total_files: u64,
    pub total_dirs: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileVersionResponse {
    md5_checksum: Option<String>,
    modified_time: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RootIdResponse {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartPageTokenResponse {
    start_page_token: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileListResponse {
    next_page_token: Option<String>,
    #[serde(default)]
    files: Vec<ApiDriveFile>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangesListResponse {
    next_page_token: Option<String>,
    new_start_page_token: Option<String>,
    #[serde(default)]
    changes: Vec<ApiDriveChange>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiDriveChange {
    file_id: Option<String>,
    removed: Option<bool>,
    file: Option<ApiDriveFile>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiDriveFile {
    id: String,
    name: Option<String>,
    mime_type: Option<String>,
    size: Option<String>,
    modified_time: Option<String>,
    parents: Option<Vec<String>>,
    md5_checksum: Option<String>,
    web_view_link: Option<String>,
    thumbnail_link: Option<String>,
    trashed: Option<bool>,
}

#[derive(Clone)]
pub struct DriveClient {
    http: reqwest::Client,
    auth: Arc<AuthManager>,
}

impl DriveClient {
    pub fn new(auth: Arc<AuthManager>) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .expect("Failed to build reqwest client"),
            auth,
        }
    }

    async fn send_with_retry<F>(&self, mut make_req: F) -> Result<Response>
    where
        F: FnMut(&reqwest::Client, &str) -> reqwest::RequestBuilder,
    {
        let mut backoff = Duration::from_millis(500);
        for attempt in 0..6 {
            let (token, _, _) = self.auth.get_access_token().await?;
            let resp = make_req(&self.http, &token).send().await;

            match resp {
                Ok(r) if r.status().is_success() => return Ok(r),
                Ok(r)
                    if r.status() == StatusCode::TOO_MANY_REQUESTS
                        || r.status().is_server_error() =>
                {
                    let status = r.status();
                    if attempt == 5 {
                        let body = r.text().await.unwrap_or_default();
                        bail!("Google Drive API error {status} after retries: {body}");
                    }
                    tracing::warn!(
                        "Drive API returned {status}; retrying in {:?} (attempt {}/5)",
                        backoff,
                        attempt + 1
                    );
                    tokio::time::sleep(backoff).await;
                    backoff *= 2;
                }
                Ok(r) => {
                    let status = r.status();
                    let body = r.text().await.unwrap_or_default();
                    bail!("Google Drive API returned HTTP {status}: {body}");
                }
                Err(e) => {
                    if attempt == 5 {
                        return Err(e.into());
                    }
                    tracing::warn!("Network error ({e}); retrying in {:?}", backoff);
                    tokio::time::sleep(backoff).await;
                    backoff *= 2;
                }
            }
        }
        unreachable!()
    }

    async fn get_my_drive_root_id(&self) -> Result<String> {
        let resp = self
            .send_with_retry(|http, token| {
                http.get(format!("{DRIVE_API_BASE}/files/root"))
                    .query(&[("fields", "id")])
                    .bearer_auth(token)
            })
            .await?;
        let parsed: RootIdResponse = resp.json().await?;
        Ok(parsed.id)
    }

    async fn get_start_page_token(&self) -> Result<String> {
        let resp = self
            .send_with_retry(|http, token| {
                http.get(format!("{DRIVE_API_BASE}/changes/startPageToken"))
                    .query(&[("supportsAllDrives", "false")])
                    .bearer_auth(token)
            })
            .await?;
        let parsed: StartPageTokenResponse = resp.json().await?;
        Ok(parsed.start_page_token)
    }

    /// Runs initial full sync (`files.list`) if no `changes_page_token` is persisted,
    /// otherwise runs incremental sync (`changes.list`) and updates SQLite.
    pub async fn sync_metadata(&self, db: &MetadataDb) -> Result<SyncStats> {
        let my_drive_root_id = match db.get_sync_value("my_drive_root_id")? {
            Some(id) => id,
            None => {
                let id = self.get_my_drive_root_id().await?;
                db.set_sync_value("my_drive_root_id", &id)?;
                id
            }
        };

        let existing_token = db.get_sync_value("changes_page_token")?;
        let mut stats = SyncStats::default();

        if let Some(page_token) = existing_token {
            stats.was_initial = false;
            self.sync_incremental(db, &my_drive_root_id, page_token, &mut stats)
                .await?;
        } else {
            stats.was_initial = true;
            let start_token = self.get_start_page_token().await?;
            self.sync_full(db, &my_drive_root_id, &mut stats).await?;
            db.set_sync_value("changes_page_token", &start_token)?;
            db.set_sync_value("initial_sync_done", "1")?;
        }

        let (total_files, total_dirs) = db.count_nodes()?;
        stats.total_files = total_files;
        stats.total_dirs = total_dirs;
        db.set_sync_value(
            "last_sync_secs",
            &chrono::Utc::now().timestamp().to_string(),
        )?;

        Ok(stats)
    }

    async fn sync_full(
        &self,
        db: &MetadataDb,
        my_drive_root_id: &str,
        stats: &mut SyncStats,
    ) -> Result<()> {
        let mut next_page: Option<String> = None;
        let list_fields = format!("nextPageToken,files({FILE_FIELDS})");

        loop {
            let page_arg = next_page.clone();
            let fields_arg = list_fields.clone();
            let resp = self
                .send_with_retry(|http, token| {
                    let mut req = http
                        .get(format!("{DRIVE_API_BASE}/files"))
                        .query(&[
                            ("pageSize", "1000"),
                            ("spaces", "drive"),
                            ("q", "trashed = false"),
                            ("fields", fields_arg.as_str()),
                        ])
                        .bearer_auth(token);
                    if let Some(pt) = &page_arg {
                        req = req.query(&[("pageToken", pt.as_str())]);
                    }
                    req
                })
                .await?;

            let parsed: FileListResponse = resp.json().await?;
            let records: Vec<DriveFileRecord> = parsed
                .files
                .into_iter()
                .map(|f| convert_api_file(f, my_drive_root_id))
                .collect();

            stats.upserted += records.len();
            db.upsert_nodes_batch(&records)?;

            match parsed.next_page_token {
                Some(pt) if !pt.is_empty() => next_page = Some(pt),
                _ => break,
            }
        }

        Ok(())
    }

    async fn sync_incremental(
        &self,
        db: &MetadataDb,
        my_drive_root_id: &str,
        mut page_token: String,
        stats: &mut SyncStats,
    ) -> Result<()> {
        let change_fields = format!(
            "nextPageToken,newStartPageToken,changes(fileId,removed,file({FILE_FIELDS}))"
        );

        loop {
            let pt_arg = page_token.clone();
            let fields_arg = change_fields.clone();
            let resp = self
                .send_with_retry(|http, token| {
                    http.get(format!("{DRIVE_API_BASE}/changes"))
                        .query(&[
                            ("pageToken", pt_arg.as_str()),
                            ("pageSize", "1000"),
                            ("spaces", "drive"),
                            ("fields", fields_arg.as_str()),
                        ])
                        .bearer_auth(token)
                })
                .await?;

            let parsed: ChangesListResponse = resp.json().await?;
            let mut upserts = Vec::new();

            for ch in parsed.changes {
                let removed = ch.removed.unwrap_or(false);
                if removed {
                    if let Some(fid) = ch.file_id {
                        db.mark_removed(&fid)?;
                        stats.removed += 1;
                    }
                    continue;
                }

                if let Some(file) = ch.file {
                    if file.trashed.unwrap_or(false) {
                        db.mark_removed(&file.id)?;
                        stats.removed += 1;
                    } else {
                        upserts.push(convert_api_file(file, my_drive_root_id));
                    }
                }
            }

            if !upserts.is_empty() {
                stats.upserted += upserts.len();
                db.upsert_nodes_batch(&upserts)?;
            }

            if let Some(next) = parsed.next_page_token {
                page_token = next;
            } else {
                if let Some(new_start) = parsed.new_start_page_token {
                    db.set_sync_value("changes_page_token", &new_start)?;
                }
                break;
            }
        }

        Ok(())
    }

    /// Downloads a byte range (`[start, start + len - 1]`) for on-demand FUSE `read()`.
    pub async fn download_range(&self, file_id: &str, start: u64, len: u64) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = start.saturating_add(len).saturating_sub(1);
        let range_header = format!("bytes={start}-{end}");
        let url = format!("{DRIVE_API_BASE}/files/{file_id}");

        let resp = self
            .send_with_retry(|http, token| {
                http.get(&url)
                    .query(&[("alt", "media")])
                    .header(reqwest::header::RANGE, &range_header)
                    .bearer_auth(token)
            })
            .await?;

        let bytes = resp.bytes().await?;
        Ok(bytes.to_vec())
    }

    /// Downloads the entire file to `dest_path` (used for full hydration before write or caching).
    pub async fn download_full(&self, file_id: &str, dest_path: &Path) -> Result<u64> {
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let url = format!("{DRIVE_API_BASE}/files/{file_id}");
        let mut resp = self
            .send_with_retry(|http, token| {
                http.get(&url)
                    .query(&[("alt", "media")])
                    .bearer_auth(token)
            })
            .await?;

        let tmp_path = dest_path.with_extension("part");
        let mut file = tokio::fs::File::create(&tmp_path)
            .await
            .with_context(|| format!("Failed to create temp cache file {}", tmp_path.display()))?;

        let mut total: u64 = 0;
        while let Some(chunk) = resp.chunk().await? {
            file.write_all(&chunk).await?;
            total += chunk.len() as u64;
        }
        file.flush().await?;
        drop(file);

        tokio::fs::rename(&tmp_path, dest_path).await?;
        Ok(total)
    }

    /// Exports a native Google Workspace file (Docs/Sheets/Slides) into a real local file.
    pub async fn export_file(
        &self,
        file_id: &str,
        export_mime: &str,
        dest_path: &Path,
    ) -> Result<u64> {
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let url = format!("{DRIVE_API_BASE}/files/{file_id}/export");
        let mut resp = self
            .send_with_retry(|http, token| {
                http.get(&url)
                    .query(&[("mimeType", export_mime)])
                    .bearer_auth(token)
            })
            .await?;

        let tmp_path = dest_path.with_extension("part");
        let mut file = tokio::fs::File::create(&tmp_path)
            .await
            .with_context(|| format!("Failed to create temp export file {}", tmp_path.display()))?;

        let mut total: u64 = 0;
        while let Some(chunk) = resp.chunk().await? {
            file.write_all(&chunk).await?;
            total += chunk.len() as u64;
        }
        file.flush().await?;
        drop(file);

        tokio::fs::rename(&tmp_path, dest_path).await?;
        Ok(total)
    }

    /// Downloads arbitrary bytes (e.g. `thumbnailLink`) with Bearer auth and retry.
    pub async fn download_bytes_auth(&self, url: &str) -> Result<Vec<u8>> {
        let resp = self
            .send_with_retry(|http, token| http.get(url).bearer_auth(token))
            .await?;
        Ok(resp.bytes().await?.to_vec())
    }

    pub async fn create_remote_folder(&self, name: &str, parent_drive_id: &str) -> Result<String> {
        let body = serde_json::json!({
            "name": name,
            "mimeType": FOLDER_MIME,
            "parents": [parent_drive_id]
        });
        let resp = self
            .send_with_retry(|http, token| {
                http.post(format!("{DRIVE_API_BASE}/files"))
                    .query(&[("fields", "id")])
                    .bearer_auth(token)
                    .json(&body)
            })
            .await?;
        let parsed: RootIdResponse = resp.json().await?;
        Ok(parsed.id)
    }

    pub async fn create_remote_file(
        &self,
        name: &str,
        parent_drive_id: &str,
        mime_type: &str,
        local_path: &Path,
    ) -> Result<String> {
        let meta = serde_json::json!({
            "name": name,
            "mimeType": mime_type,
            "parents": [parent_drive_id]
        });
        let resp = self
            .send_with_retry(|http, token| {
                http.post(format!("{DRIVE_API_BASE}/files"))
                    .query(&[("fields", "id")])
                    .bearer_auth(token)
                    .json(&meta)
            })
            .await?;
        let created: RootIdResponse = resp.json().await?;
        if local_path.exists() {
            let meta_len = std::fs::metadata(local_path).map(|m| m.len()).unwrap_or(0);
            if meta_len > 0 {
                self.update_remote_file_content(&created.id, local_path).await?;
            }
        }
        Ok(created.id)
    }

    pub async fn update_remote_file_content(&self, drive_id: &str, local_path: &Path) -> Result<()> {
        let data = tokio::fs::read(local_path).await?;
        let url = format!("https://www.googleapis.com/upload/drive/v3/files/{drive_id}");
        self.send_with_retry(|http, token| {
            http.patch(&url)
                .query(&[("uploadType", "media")])
                .bearer_auth(token)
                .body(data.clone())
        })
        .await?;
        Ok(())
    }

    pub async fn rename_or_move_remote(
        &self,
        drive_id: &str,
        new_name: &str,
        new_parent: Option<&str>,
        old_parent: Option<&str>,
    ) -> Result<()> {
        let url = format!("{DRIVE_API_BASE}/files/{drive_id}");
        let body = serde_json::json!({ "name": new_name });
        self.send_with_retry(|http, token| {
            let mut req = http.patch(&url).bearer_auth(token).json(&body);
            if let Some(np) = new_parent {
                req = req.query(&[("addParents", np)]);
            }
            if let Some(op) = old_parent {
                req = req.query(&[("removeParents", op)]);
            }
            req
        })
        .await?;
        Ok(())
    }

    pub async fn trash_remote(&self, drive_id: &str) -> Result<()> {
        let url = format!("{DRIVE_API_BASE}/files/{drive_id}");
        let body = serde_json::json!({ "trashed": true });
        self.send_with_retry(|http, token| http.patch(&url).bearer_auth(token).json(&body))
            .await?;
        Ok(())
    }

    /// Fetches the current remote `md5Checksum` and `modifiedTime` for conflict detection.
    pub async fn get_remote_file_version(&self, drive_id: &str) -> Result<(Option<String>, i64)> {
        let url = format!("{DRIVE_API_BASE}/files/{drive_id}");
        let resp = self
            .send_with_retry(|http, token| {
                http.get(&url)
                    .query(&[("fields", "md5Checksum,modifiedTime")])
                    .bearer_auth(token)
            })
            .await?;
        let parsed: FileVersionResponse = resp.json().await?;
        let mtime = parsed
            .modified_time
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp())
            .unwrap_or(0);
        Ok((parsed.md5_checksum, mtime))
    }
}

fn convert_api_file(f: ApiDriveFile, my_drive_root_id: &str) -> DriveFileRecord {
    let mime_type = f
        .mime_type
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let is_dir = mime_type == FOLDER_MIME;
    let size = f
        .size
        .as_deref()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);

    let mtime_secs = f
        .modified_time
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp())
        .unwrap_or(0);

    let parent_drive_id = f.parents.and_then(|mut p| p.drain(..).next()).map(|pid| {
        if pid == my_drive_root_id {
            "root".to_string()
        } else {
            pid
        }
    });

    DriveFileRecord {
        drive_id: f.id,
        parent_drive_id,
        name: f.name.unwrap_or_else(|| "Sem título".to_string()),
        mime_type,
        is_dir,
        size,
        mtime_secs,
        md5_checksum: f.md5_checksum,
        web_view_link: f.web_view_link,
        thumbnail_link: f.thumbnail_link,
        trashed: f.trashed.unwrap_or(false),
    }
}

use crate::common::normalize_mtime_secs;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct DriveFileRecord {
    pub drive_id: String,
    pub parent_drive_id: Option<String>,
    pub name: String,
    pub mime_type: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime_secs: i64,
    pub md5_checksum: Option<String>,
    pub web_view_link: Option<String>,
    pub thumbnail_link: Option<String>,
    pub trashed: bool,
}

#[derive(Debug, Clone)]
pub struct NodeRecord {
    pub inode: u64,
    pub drive_id: String,
    pub parent_drive_id: Option<String>,
    pub name: String,
    pub mime_type: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime_secs: i64,
    pub md5_checksum: Option<String>,
    pub web_view_link: Option<String>,
    pub thumbnail_link: Option<String>,
    pub trashed: bool,
    pub pinned_offline: bool,
    pub cached_bytes: u64,
    pub is_hydrated: bool,
    pub last_accessed_secs: i64,
}

#[derive(Debug, Clone)]
pub struct ActivityRecord {
    pub name: String,
    pub rel_path: String,
    pub status: String,
    pub kind: String,
    pub timestamp_secs: i64,
}

#[derive(Debug, Clone)]
pub struct PendingUpload {
    pub id: i64,
    pub inode: u64,
    pub op: String,
    pub base_md5: Option<String>,
    pub base_mtime_secs: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct DuplicateEntry {
    pub inode: u64,
    pub drive_id: String,
    pub name: String,
    pub rel_path: String,
    pub mtime_secs: i64,
}

#[derive(Debug, Clone)]
pub struct DuplicateGroup {
    pub md5_checksum: String,
    pub size: u64,
    pub entries: Vec<DuplicateEntry>,
}

#[derive(Clone)]
pub struct MetadataDb {
    conn: Arc<Mutex<Connection>>,
}

impl MetadataDb {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create SQLite directory at {}", parent.display())
            })?;
        }

        let conn = Connection::open(path)
            .with_context(|| format!("Failed to open SQLite database at {}", path.display()))?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;",
        )
        .context("Failed to configure SQLite WAL pragmas")?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.migrate()?;
        db.ensure_root()?;
        Ok(db)
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS nodes (
                inode INTEGER PRIMARY KEY AUTOINCREMENT,
                drive_id TEXT NOT NULL UNIQUE,
                parent_drive_id TEXT,
                name TEXT NOT NULL,
                mime_type TEXT NOT NULL,
                is_dir INTEGER NOT NULL,
                size INTEGER NOT NULL DEFAULT 0,
                mtime_secs INTEGER NOT NULL DEFAULT 0,
                md5_checksum TEXT,
                web_view_link TEXT,
                thumbnail_link TEXT,
                trashed INTEGER NOT NULL DEFAULT 0,
                pinned_offline INTEGER NOT NULL DEFAULT 0,
                cached_bytes INTEGER NOT NULL DEFAULT 0,
                is_hydrated INTEGER NOT NULL DEFAULT 0,
                last_accessed_secs INTEGER NOT NULL DEFAULT 0
            );

            CREATE INDEX IF NOT EXISTS idx_nodes_parent
                ON nodes(parent_drive_id, trashed, name);
            CREATE INDEX IF NOT EXISTS idx_nodes_drive_id
                ON nodes(drive_id);

            CREATE TABLE IF NOT EXISTS sync_state (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS pending_uploads (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                drive_id TEXT,
                inode INTEGER NOT NULL,
                op TEXT NOT NULL,
                base_md5 TEXT,
                base_mtime_secs INTEGER,
                created_at_secs INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_nodes_md5_size
                ON nodes(md5_checksum, size) WHERE trashed = 0 AND is_dir = 0;

            CREATE TABLE IF NOT EXISTS recent_activity (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                rel_path TEXT NOT NULL,
                status TEXT NOT NULL,
                kind TEXT NOT NULL,
                timestamp_secs INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS thumbnail_state (
                drive_id TEXT PRIMARY KEY,
                mtime_secs INTEGER NOT NULL
            );",
        )
        .context("Failed to run SQLite schema migrations")?;

        // Safe incremental column additions for existing databases
        let _ = conn.execute("ALTER TABLE pending_uploads ADD COLUMN base_md5 TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE pending_uploads ADD COLUMN base_mtime_secs INTEGER",
            [],
        );
        Ok(())
    }

    fn ensure_root(&self) -> Result<()> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        conn.execute(
            "INSERT OR IGNORE INTO nodes (
                inode, drive_id, parent_drive_id, name, mime_type, is_dir, size, mtime_secs, trashed
            ) VALUES (
                1, 'root', NULL, '/', 'application/vnd.google-apps.folder', 1, 0, 0, 0
            )",
            [],
        )
        .context("Failed to ensure root inode=1 in SQLite")?;
        Ok(())
    }

    pub fn get_sync_value(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let val = conn
            .query_row(
                "SELECT value FROM sync_state WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(val)
    }

    pub fn set_sync_value(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        conn.execute(
            "INSERT INTO sync_state (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn upsert_nodes_batch(&self, records: &[DriveFileRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().expect("SQLite mutex poisoned");
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO nodes (
                    drive_id, parent_drive_id, name, mime_type, is_dir, size, mtime_secs,
                    md5_checksum, web_view_link, thumbnail_link, trashed
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                ON CONFLICT(drive_id) DO UPDATE SET
                    parent_drive_id = excluded.parent_drive_id,
                    name = excluded.name,
                    mime_type = excluded.mime_type,
                    is_dir = excluded.is_dir,
                    size = excluded.size,
                    mtime_secs = excluded.mtime_secs,
                    md5_checksum = excluded.md5_checksum,
                    web_view_link = excluded.web_view_link,
                    thumbnail_link = excluded.thumbnail_link,
                    trashed = excluded.trashed",
            )?;

            for r in records {
                if r.drive_id == "root" {
                    continue;
                }
                stmt.execute(params![
                    r.drive_id,
                    r.parent_drive_id,
                    r.name,
                    r.mime_type,
                    r.is_dir as i64,
                    r.size as i64,
                    normalize_mtime_secs(r.mtime_secs),
                    r.md5_checksum,
                    r.web_view_link,
                    r.thumbnail_link,
                    r.trashed as i64,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn mark_removed(&self, drive_id: &str) -> Result<()> {
        if drive_id == "root" {
            return Ok(());
        }
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        conn.execute(
            "UPDATE nodes SET trashed = 1 WHERE drive_id = ?1",
            params![drive_id],
        )?;
        Ok(())
    }

    pub fn get_node_by_inode(&self, inode: u64) -> Result<Option<NodeRecord>> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let node = conn
            .query_row(
                "SELECT inode, drive_id, parent_drive_id, name, mime_type, is_dir, size, mtime_secs,
                        md5_checksum, web_view_link, thumbnail_link, trashed, pinned_offline,
                        cached_bytes, is_hydrated, last_accessed_secs
                 FROM nodes WHERE inode = ?1 AND trashed = 0",
                params![inode as i64],
                row_to_node,
            )
            .optional()?;
        Ok(node)
    }

    pub fn get_node_by_drive_id(&self, drive_id: &str) -> Result<Option<NodeRecord>> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let node = conn
            .query_row(
                "SELECT inode, drive_id, parent_drive_id, name, mime_type, is_dir, size, mtime_secs,
                        md5_checksum, web_view_link, thumbnail_link, trashed, pinned_offline,
                        cached_bytes, is_hydrated, last_accessed_secs
                 FROM nodes WHERE drive_id = ?1 AND trashed = 0",
                params![drive_id],
                row_to_node,
            )
            .optional()?;
        Ok(node)
    }

    pub fn lookup_child(&self, parent_inode: u64, name: &str) -> Result<Option<NodeRecord>> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let parent_drive_id: Option<String> = conn
            .query_row(
                "SELECT drive_id FROM nodes WHERE inode = ?1",
                params![parent_inode as i64],
                |row| row.get(0),
            )
            .optional()?;

        let Some(parent_id) = parent_drive_id else {
            return Ok(None);
        };

        let child = conn
            .query_row(
                "SELECT inode, drive_id, parent_drive_id, name, mime_type, is_dir, size, mtime_secs,
                        md5_checksum, web_view_link, thumbnail_link, trashed, pinned_offline,
                        cached_bytes, is_hydrated, last_accessed_secs
                 FROM nodes
                 WHERE parent_drive_id = ?1 AND name = ?2 AND trashed = 0
                 LIMIT 1",
                params![parent_id, name],
                row_to_node,
            )
            .optional()?;
        Ok(child)
    }

    pub fn list_children(&self, parent_inode: u64) -> Result<Vec<NodeRecord>> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let parent_drive_id: Option<String> = conn
            .query_row(
                "SELECT drive_id FROM nodes WHERE inode = ?1",
                params![parent_inode as i64],
                |row| row.get(0),
            )
            .optional()?;

        let Some(parent_id) = parent_drive_id else {
            return Ok(Vec::new());
        };

        let mut stmt = conn.prepare(
            "SELECT inode, drive_id, parent_drive_id, name, mime_type, is_dir, size, mtime_secs,
                    md5_checksum, web_view_link, thumbnail_link, trashed, pinned_offline,
                    cached_bytes, is_hydrated, last_accessed_secs
             FROM nodes
             WHERE parent_drive_id = ?1 AND trashed = 0
             ORDER BY is_dir DESC, name COLLATE NOCASE ASC",
        )?;

        let rows = stmt.query_map(params![parent_id], row_to_node)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Reconstructs the relative path from root (e.g. `Documents/report.pdf`) for a given `drive_id`.
    pub fn resolve_rel_path(&self, drive_id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let mut parts = Vec::new();
        let mut current = drive_id.to_string();

        for _ in 0..64 {
            if current == "root" {
                parts.reverse();
                return Ok(Some(parts.join("/")));
            }
            let row: Option<(Option<String>, String)> = conn
                .query_row(
                    "SELECT parent_drive_id, name FROM nodes WHERE drive_id = ?1 AND trashed = 0",
                    params![current],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;

            match row {
                Some((Some(parent), name)) => {
                    parts.push(name);
                    current = parent;
                }
                Some((None, name)) => {
                    parts.push(name);
                    parts.reverse();
                    return Ok(Some(parts.join("/")));
                }
                None => return Ok(None),
            }
        }

        Ok(None)
    }

    pub fn count_nodes(&self) -> Result<(u64, u64)> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let files: i64 = conn.query_row(
            "SELECT COUNT(*) FROM nodes WHERE trashed = 0 AND is_dir = 0 AND inode != 1",
            [],
            |r| r.get(0),
        )?;
        let dirs: i64 = conn.query_row(
            "SELECT COUNT(*) FROM nodes WHERE trashed = 0 AND is_dir = 1 AND inode != 1",
            [],
            |r| r.get(0),
        )?;
        Ok((files as u64, dirs as u64))
    }

    pub fn record_activity(
        &self,
        name: &str,
        rel_path: &str,
        status: &str,
        kind: &str,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        conn.execute(
            "INSERT INTO recent_activity (name, rel_path, status, kind, timestamp_secs)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![name, rel_path, status, kind, now],
        )?;
        // Keep only latest 100 entries
        conn.execute(
            "DELETE FROM recent_activity WHERE id NOT IN (
                SELECT id FROM recent_activity ORDER BY id DESC LIMIT 100
             )",
            [],
        )?;
        Ok(())
    }

    pub fn recent_activities(&self, limit: usize) -> Result<Vec<ActivityRecord>> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT name, rel_path, status, kind, timestamp_secs
             FROM recent_activity
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(ActivityRecord {
                name: r.get(0)?,
                rel_path: r.get(1)?,
                status: r.get(2)?,
                kind: r.get(3)?,
                timestamp_secs: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn mark_hydrated(&self, inode: u64, cached_bytes: u64) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        conn.execute(
            "UPDATE nodes SET is_hydrated = 1, cached_bytes = ?1, last_accessed_secs = ?2 WHERE inode = ?3",
            params![cached_bytes as i64, now, inode as i64],
        )?;
        Ok(())
    }

    pub fn touch_accessed(&self, inode: u64) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        conn.execute(
            "UPDATE nodes SET last_accessed_secs = ?1 WHERE inode = ?2",
            params![now, inode as i64],
        )?;
        Ok(())
    }

    pub fn total_cached_bytes(&self) -> Result<u64> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let total: i64 = conn.query_row(
            "SELECT COALESCE(SUM(cached_bytes), 0) FROM nodes WHERE is_hydrated = 1 AND trashed = 0",
            [],
            |r| r.get(0),
        )?;
        Ok(total.max(0) as u64)
    }

    pub fn evictable_cached_nodes(&self) -> Result<Vec<NodeRecord>> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT inode, drive_id, parent_drive_id, name, mime_type, is_dir, size, mtime_secs,
                    md5_checksum, web_view_link, thumbnail_link, trashed, pinned_offline,
                    cached_bytes, is_hydrated, last_accessed_secs
             FROM nodes
             WHERE is_hydrated = 1 AND pinned_offline = 0 AND is_dir = 0 AND trashed = 0
             ORDER BY last_accessed_secs ASC",
        )?;
        let rows = stmt.query_map([], row_to_node)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn mark_evicted(&self, inode: u64) -> Result<()> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        conn.execute(
            "UPDATE nodes SET is_hydrated = 0, cached_bytes = 0 WHERE inode = ?1",
            params![inode as i64],
        )?;
        Ok(())
    }

    pub fn create_local_node(
        &self,
        parent_inode: u64,
        name: &str,
        mime_type: &str,
        is_dir: bool,
    ) -> Result<NodeRecord> {
        let now = chrono::Utc::now().timestamp();
        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(now);
        let temp_drive_id = format!("local-{nanos}");

        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let parent_drive_id: String = conn.query_row(
            "SELECT drive_id FROM nodes WHERE inode = ?1",
            params![parent_inode as i64],
            |r| r.get(0),
        )?;

        conn.execute(
            "INSERT INTO nodes (
                drive_id, parent_drive_id, name, mime_type, is_dir, size, mtime_secs,
                trashed, is_hydrated, last_accessed_secs
             ) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, 0, 1, ?6)",
            params![
                temp_drive_id,
                parent_drive_id,
                name,
                mime_type,
                is_dir as i64,
                now
            ],
        )?;
        let inode = conn.last_insert_rowid() as u64;
        drop(conn);

        self.get_node_by_inode(inode)?
            .context("Newly created local node disappeared")
    }

    pub fn update_node_size_mtime(&self, inode: u64, size: u64, mtime_secs: i64) -> Result<()> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        conn.execute(
            "UPDATE nodes SET size = ?1, cached_bytes = ?1, mtime_secs = ?2, is_hydrated = 1, last_accessed_secs = ?2 WHERE inode = ?3",
            params![size as i64, normalize_mtime_secs(mtime_secs), inode as i64],
        )?;
        Ok(())
    }

    pub fn rename_node(&self, inode: u64, new_parent_inode: u64, new_name: &str) -> Result<()> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let new_parent_drive_id: String = conn.query_row(
            "SELECT drive_id FROM nodes WHERE inode = ?1",
            params![new_parent_inode as i64],
            |r| r.get(0),
        )?;
        conn.execute(
            "UPDATE nodes SET parent_drive_id = ?1, name = ?2 WHERE inode = ?3",
            params![new_parent_drive_id, new_name, inode as i64],
        )?;
        Ok(())
    }

    pub fn trash_node(&self, inode: u64) -> Result<()> {
        if inode == 1 {
            return Ok(());
        }
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        conn.execute(
            "UPDATE nodes SET trashed = 1 WHERE inode = ?1",
            params![inode as i64],
        )?;
        Ok(())
    }

    pub fn enqueue_upload(&self, inode: u64, op: &str) -> Result<()> {
        self.enqueue_upload_with_base(inode, op, None, None)
    }

    pub fn enqueue_upload_with_base(
        &self,
        inode: u64,
        op: &str,
        base_md5: Option<&str>,
        base_mtime_secs: Option<i64>,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let drive_id: Option<String> = conn
            .query_row(
                "SELECT drive_id FROM nodes WHERE inode = ?1",
                params![inode as i64],
                |r| r.get(0),
            )
            .optional()?;

        if op == "update" {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pending_uploads WHERE inode = ?1 AND op IN ('create', 'update'))",
                params![inode as i64],
                |r| r.get(0),
            )?;
            if exists {
                return Ok(());
            }
        }

        conn.execute(
            "INSERT INTO pending_uploads (drive_id, inode, op, base_md5, base_mtime_secs, created_at_secs)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![drive_id, inode as i64, op, base_md5, base_mtime_secs, now],
        )?;
        Ok(())
    }

    pub fn list_pending_uploads(&self) -> Result<Vec<PendingUpload>> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, inode, op, base_md5, base_mtime_secs FROM pending_uploads ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PendingUpload {
                id: r.get(0)?,
                inode: r.get::<_, i64>(1)? as u64,
                op: r.get(2)?,
                base_md5: r.get(3)?,
                base_mtime_secs: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn delete_pending_upload(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        conn.execute("DELETE FROM pending_uploads WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn update_drive_id_after_create(&self, inode: u64, real_drive_id: &str) -> Result<()> {
        let mut conn = self.conn.lock().expect("SQLite mutex poisoned");
        let tx = conn.transaction()?;
        let old_drive_id: String = tx.query_row(
            "SELECT drive_id FROM nodes WHERE inode = ?1",
            params![inode as i64],
            |r| r.get(0),
        )?;
        tx.execute(
            "UPDATE nodes SET drive_id = ?1 WHERE inode = ?2",
            params![real_drive_id, inode as i64],
        )?;
        tx.execute(
            "UPDATE nodes SET parent_drive_id = ?1 WHERE parent_drive_id = ?2",
            params![real_drive_id, old_drive_id],
        )?;
        tx.execute(
            "UPDATE pending_uploads SET drive_id = ?1 WHERE inode = ?2",
            params![real_drive_id, inode as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn nodes_needing_thumbnails(&self, limit: usize) -> Result<Vec<NodeRecord>> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT n.inode, n.drive_id, n.parent_drive_id, n.name, n.mime_type, n.is_dir, n.size, n.mtime_secs,
                    n.md5_checksum, n.web_view_link, n.thumbnail_link, n.trashed, n.pinned_offline,
                    n.cached_bytes, n.is_hydrated, n.last_accessed_secs
             FROM nodes n
             LEFT JOIN thumbnail_state t ON n.drive_id = t.drive_id
             WHERE n.trashed = 0
               AND n.is_dir = 0
               AND n.thumbnail_link IS NOT NULL
               AND (t.mtime_secs IS NULL OR t.mtime_secs != n.mtime_secs)
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], row_to_node)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn mark_thumbnail_fetched(&self, drive_id: &str, mtime_secs: i64) -> Result<()> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        conn.execute(
            "INSERT INTO thumbnail_state (drive_id, mtime_secs) VALUES (?1, ?2)
             ON CONFLICT(drive_id) DO UPDATE SET mtime_secs = excluded.mtime_secs",
            params![drive_id, normalize_mtime_secs(mtime_secs)],
        )?;
        Ok(())
    }

    pub fn unhydrated_files(&self, limit: usize) -> Result<Vec<NodeRecord>> {
        let conn = self.conn.lock().expect("SQLite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT inode, drive_id, parent_drive_id, name, mime_type, is_dir, size, mtime_secs,
                    md5_checksum, web_view_link, thumbnail_link, trashed, pinned_offline,
                    cached_bytes, is_hydrated, last_accessed_secs
             FROM nodes
             WHERE trashed = 0 AND is_dir = 0 AND is_hydrated = 0
               AND mime_type NOT LIKE 'application/vnd.google-apps.%'
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], row_to_node)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Finds groups of exact binary duplicate files (`md5_checksum` + `size` match) offline in SQLite.
    pub fn find_duplicates(&self, max_groups: usize) -> Result<Vec<DuplicateGroup>> {
        let groups_raw: Vec<(String, i64)> = {
            let conn = self.conn.lock().expect("SQLite mutex poisoned");
            let mut stmt = conn.prepare(
                "SELECT md5_checksum, size
                 FROM nodes
                 WHERE trashed = 0 AND is_dir = 0 AND md5_checksum IS NOT NULL AND size > 0
                 GROUP BY md5_checksum, size
                 HAVING COUNT(*) > 1
                 ORDER BY (size * (COUNT(*) - 1)) DESC
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![max_groups as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v
        };

        let mut groups = Vec::with_capacity(groups_raw.len());
        for (md5, size) in groups_raw {
            let items: Vec<(u64, String, String, i64)> = {
                let conn = self.conn.lock().expect("SQLite mutex poisoned");
                let mut stmt = conn.prepare(
                    "SELECT inode, drive_id, name, mtime_secs
                     FROM nodes
                     WHERE trashed = 0 AND is_dir = 0 AND md5_checksum = ?1 AND size = ?2
                     ORDER BY mtime_secs ASC, inode ASC",
                )?;
                let rows = stmt.query_map(params![md5, size], |r| {
                    Ok((
                        r.get::<_, i64>(0)? as u64,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })?;
                let mut v = Vec::new();
                for r in rows {
                    v.push(r?);
                }
                v
            };

            let mut entries = Vec::with_capacity(items.len());
            for (inode, drive_id, name, mtime_secs) in items {
                let rel_path = self
                    .resolve_rel_path(&drive_id)?
                    .unwrap_or_else(|| name.clone());
                entries.push(DuplicateEntry {
                    inode,
                    drive_id,
                    name,
                    rel_path,
                    mtime_secs,
                });
            }

            if entries.len() > 1 {
                groups.push(DuplicateGroup {
                    md5_checksum: md5,
                    size: size as u64,
                    entries,
                });
            }
        }

        Ok(groups)
    }
}

fn row_to_node(row: &rusqlite::Row<'_>) -> rusqlite::Result<NodeRecord> {
    Ok(NodeRecord {
        inode: row.get::<_, i64>(0)? as u64,
        drive_id: row.get(1)?,
        parent_drive_id: row.get(2)?,
        name: row.get(3)?,
        mime_type: row.get(4)?,
        is_dir: row.get::<_, i64>(5)? != 0,
        size: row.get::<_, i64>(6)? as u64,
        mtime_secs: row.get(7)?,
        md5_checksum: row.get(8)?,
        web_view_link: row.get(9)?,
        thumbnail_link: row.get(10)?,
        trashed: row.get::<_, i64>(11)? != 0,
        pinned_offline: row.get::<_, i64>(12)? != 0,
        cached_bytes: row.get::<_, i64>(13)? as u64,
        is_hydrated: row.get::<_, i64>(14)? != 0,
        last_accessed_secs: row.get(15)?,
    })
}

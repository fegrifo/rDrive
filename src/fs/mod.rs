use crate::api::DriveClient;
use crate::common::{display_name_for_node, google_export_target, normalize_mtime_secs};
use crate::config::{AppConfig, ConflictPolicy};
use crate::db::{MetadataDb, NodeRecord};
use anyhow::{Context, Result};
use fuser::{
    BackgroundSession, FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite,
    Request, TimeOrNow,
};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::runtime::Handle;

const TTL: Duration = Duration::from_secs(1);
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const GOOGLE_APPS_PREFIX: &str = "application/vnd.google-apps.";

// Standard Linux open(2) / errno constants
const O_ACCMODE: i32 = 0o3;
const O_RDONLY: i32 = 0;
const O_TRUNC: i32 = 0o1000;

const ENOENT: i32 = 2;
const EIO: i32 = 5;
const EBADF: i32 = 9;
const EEXIST: i32 = 17;
const ENOTDIR: i32 = 20;
const EISDIR: i32 = 21;
const EINVAL: i32 = 22;
const EROFS: i32 = 30;

#[derive(Debug, Clone)]
struct OpenHandle {
    ino: u64,
    writable: bool,
    dirty: bool,
    is_google_doc: bool,
    base_md5: Option<String>,
    base_mtime: Option<i64>,
}

pub struct GdriveFs {
    db: MetadataDb,
    drive: DriveClient,
    rt: Handle,
    cache_dir: PathBuf,
    cache_limit_bytes: u64,
    offline_ttl_days: Arc<AtomicU32>,
    uid: u32,
    gid: u32,
    next_fh: AtomicU64,
    handles: Mutex<HashMap<u64, OpenHandle>>,
    on_activity: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl GdriveFs {
    pub fn new(
        db: MetadataDb,
        drive: DriveClient,
        rt: Handle,
        cache_dir: PathBuf,
        cache_limit_bytes: u64,
        offline_ttl_days: Arc<AtomicU32>,
        on_activity: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self> {
        std::fs::create_dir_all(&cache_dir)?;
        let uid = unsafe_getuid();
        let gid = unsafe_getgid();
        Ok(Self {
            db,
            drive,
            rt,
            cache_dir,
            cache_limit_bytes,
            offline_ttl_days,
            uid,
            gid,
            next_fh: AtomicU64::new(1),
            handles: Mutex::new(HashMap::new()),
            on_activity,
        })
    }

    fn cache_file_path(&self, ino: u64) -> PathBuf {
        self.cache_dir.join(ino.to_string())
    }

    fn is_google_native_doc(node: &NodeRecord) -> bool {
        !node.is_dir && google_export_target(&node.mime_type).is_some()
    }

    fn display_name(node: &NodeRecord) -> String {
        display_name_for_node(&node.name, &node.mime_type, node.is_dir)
    }

    fn node_to_attr(&self, node: &NodeRecord) -> FileAttr {
        let mtime_secs = normalize_mtime_secs(node.mtime_secs);
        let mtime = if mtime_secs >= 0 {
            UNIX_EPOCH + Duration::from_secs(mtime_secs as u64)
        } else {
            UNIX_EPOCH
        };

        let size = node.size;

        let kind = if node.is_dir {
            FileType::Directory
        } else {
            FileType::RegularFile
        };

        let perm = if node.is_dir { 0o755 } else { 0o644 };

        FileAttr {
            ino: node.inode,
            size,
            blocks: size.div_ceil(512),
            atime: mtime,
            mtime,
            ctime: mtime,
            crtime: mtime,
            kind,
            perm,
            nlink: if node.is_dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn hydrate_full_sync(&self, node: &NodeRecord) -> Result<PathBuf> {
        let path = self.cache_file_path(node.inode);
        if path.exists() && node.is_hydrated {
            let _ = self.db.touch_accessed(node.inode);
            return Ok(path);
        }

        if node.drive_id.starts_with("local-") {
            if !path.exists() {
                File::create(&path)?;
            }
            self.db.mark_hydrated(node.inode, node.size)?;
            return Ok(path);
        }

        let downloaded = if let Some((_, export_mime)) = google_export_target(&node.mime_type) {
            let bytes = self.rt.block_on(self.drive.export_file(
                &node.drive_id,
                export_mime,
                &path,
            ))?;
            let _ = self
                .db
                .update_node_size_mtime(node.inode, bytes, node.mtime_secs);
            bytes
        } else {
            self.rt
                .block_on(self.drive.download_full(&node.drive_id, &path))?
        };
        self.db.mark_hydrated(node.inode, downloaded)?;

        if let Ok(Some(rel_path)) = self.db.resolve_rel_path(&node.drive_id) {
            let _ = self.db.record_activity(
                &Self::display_name(node),
                &rel_path,
                "Baixado sob demanda",
                kind_badge(&node.mime_type, node.is_dir),
            );
            if let Some(cb) = &self.on_activity {
                cb();
            }
        }

        evict_lru_if_needed(
            &self.db,
            &self.cache_dir,
            self.cache_limit_bytes,
            self.offline_ttl_days.load(Ordering::SeqCst),
        );
        Ok(path)
    }

    fn lookup_by_display_name(&self, parent: u64, name: &str) -> Result<Option<NodeRecord>> {
        if let Some(node) = self.db.lookup_child(parent, name)? {
            return Ok(Some(node));
        }
        for ext in [".docx", ".xlsx", ".pptx", ".png", ".pdf"] {
            if let Some(stripped) = name.strip_suffix(ext)
                && let Some(node) = self.db.lookup_child(parent, stripped)?
                && Self::is_google_native_doc(&node)
                && Self::display_name(&node) == name
            {
                return Ok(Some(node));
            }
        }
        Ok(None)
    }

    fn notify_activity(&self) {
        if let Some(cb) = &self.on_activity {
            cb();
        }
    }
}

impl Filesystem for GdriveFs {
    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let Some(name_str) = name.to_str() else {
            reply.error(ENOENT);
            return;
        };
        match self.lookup_by_display_name(parent, name_str) {
            Ok(Some(node)) => {
                let attr = self.node_to_attr(&node);
                reply.entry(&TTL, &attr, 0);
            }
            Ok(None) => reply.error(ENOENT),
            Err(e) => {
                tracing::error!("FUSE lookup error: {e}");
                reply.error(EIO);
            }
        }
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        match self.db.get_node_by_inode(ino) {
            Ok(Some(node)) => {
                let attr = self.node_to_attr(&node);
                reply.attr(&TTL, &attr);
            }
            Ok(None) => reply.error(ENOENT),
            Err(e) => {
                tracing::error!("FUSE getattr error: {e}");
                reply.error(EIO);
            }
        }
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let children = match self.db.list_children(ino) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("FUSE readdir error: {e}");
                reply.error(EIO);
                return;
            }
        };

        let mut entries: Vec<(u64, FileType, String)> = Vec::with_capacity(children.len() + 2);
        entries.push((ino, FileType::Directory, ".".to_string()));
        entries.push((1, FileType::Directory, "..".to_string()));
        for child in children {
            let kind = if child.is_dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            };
            entries.push((child.inode, kind, Self::display_name(&child)));
        }

        for (idx, (child_ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            if reply.add(child_ino, (idx + 1) as i64, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let node = match self.db.get_node_by_inode(ino) {
            Ok(Some(n)) => n,
            Ok(None) => {
                reply.error(ENOENT);
                return;
            }
            Err(e) => {
                tracing::error!("FUSE open error: {e}");
                reply.error(EIO);
                return;
            }
        };

        if node.is_dir {
            reply.error(EISDIR);
            return;
        }

        let is_google_doc = Self::is_google_native_doc(&node);
        let accmode = flags & O_ACCMODE;
        let writable = accmode != O_RDONLY || (flags & O_TRUNC) != 0;

        if is_google_doc && !node.is_hydrated {
            // Export native Google Workspace doc to real .docx/.xlsx/.pptx/.pdf on open
            if let Err(e) = self.hydrate_full_sync(&node) {
                tracing::error!("Falha ao exportar documento Google (ino={ino}): {e}");
                reply.error(EIO);
                return;
            }
        }

        if writable {
            // Mandatory full hydration before allowing any write
            if let Err(e) = self.hydrate_full_sync(&node) {
                tracing::error!("Falha na hidratação antes de escrita (ino={ino}): {e}");
                reply.error(EIO);
                return;
            }
            if (flags & O_TRUNC) != 0 {
                let path = self.cache_file_path(ino);
                if let Err(e) = OpenOptions::new().write(true).truncate(true).open(&path) {
                    tracing::error!("Erro ao truncar arquivo em cache: {e}");
                    reply.error(EIO);
                    return;
                }
                let now = chrono::Utc::now().timestamp();
                let _ = self.db.update_node_size_mtime(ino, 0, now);
            }
        }

        let fh = self.next_fh.fetch_add(1, Ordering::SeqCst);
        self.handles.lock().unwrap().insert(
            fh,
            OpenHandle {
                ino,
                writable,
                dirty: writable && (flags & O_TRUNC) != 0,
                is_google_doc,
                base_md5: node.md5_checksum.clone(),
                base_mtime: Some(node.mtime_secs),
            },
        );

        reply.opened(fh, 0);
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        if offset < 0 {
            reply.error(EINVAL);
            return;
        }

        let mut node = match self.db.get_node_by_inode(ino) {
            Ok(Some(n)) => n,
            Ok(None) => {
                reply.error(ENOENT);
                return;
            }
            Err(e) => {
                tracing::error!("FUSE read DB error: {e}");
                reply.error(EIO);
                return;
            }
        };

        if Self::is_google_native_doc(&node) && !node.is_hydrated {
            if let Err(e) = self.hydrate_full_sync(&node) {
                tracing::error!("Export failed for {}: {e}", node.name);
                reply.error(EIO);
                return;
            }
            if let Ok(Some(updated)) = self.db.get_node_by_inode(ino) {
                node = updated;
            }
        }

        let off = offset as u64;
        if off >= node.size {
            reply.data(&[]);
            return;
        }

        let cache_path = self.cache_file_path(ino);
        if cache_path.exists() && node.is_hydrated {
            let _ = self.db.touch_accessed(ino);
            match File::open(&cache_path) {
                Ok(mut f) => {
                    if f.seek(SeekFrom::Start(off)).is_err() {
                        reply.error(EIO);
                        return;
                    }
                    let to_read = (size as u64).min(node.size - off) as usize;
                    let mut buf = vec![0u8; to_read];
                    match f.read(&mut buf) {
                        Ok(n) => reply.data(&buf[..n]),
                        Err(_) => reply.error(EIO),
                    }
                }
                Err(_) => reply.error(EIO),
            }
            return;
        }

        // Streaming / on-demand hydration:
        // For files <= 16 MiB, hydrate fully once so subsequent reads are local & fast;
        // for larger files, stream exact HTTP Range!
        if node.size <= 16 * 1024 * 1024 {
            match self.hydrate_full_sync(&node) {
                Ok(path) => match File::open(&path) {
                    Ok(mut f) => {
                        if f.seek(SeekFrom::Start(off)).is_err() {
                            reply.error(EIO);
                            return;
                        }
                        let to_read = (size as u64).min(node.size - off) as usize;
                        let mut buf = vec![0u8; to_read];
                        match f.read(&mut buf) {
                            Ok(n) => reply.data(&buf[..n]),
                            Err(_) => reply.error(EIO),
                        }
                    }
                    Err(_) => reply.error(EIO),
                },
                Err(e) => {
                    tracing::error!("On-demand hydration failed for {}: {e}", node.name);
                    reply.error(EIO);
                }
            }
        } else {
            let to_read = (size as u64).min(node.size - off);
            match self
                .rt
                .block_on(self.drive.download_range(&node.drive_id, off, to_read))
            {
                Ok(bytes) => {
                    if off == 0
                        && let Ok(Some(rel_path)) = self.db.resolve_rel_path(&node.drive_id)
                    {
                        let _ = self.db.record_activity(
                            &node.name,
                            &rel_path,
                            "Streaming sob demanda",
                            kind_badge(&node.mime_type, node.is_dir),
                        );
                        self.notify_activity();
                    }
                    reply.data(&bytes);
                }
                Err(e) => {
                    tracing::error!("HTTP Range read failed for {}: {e}", node.name);
                    reply.error(EIO);
                }
            }
        }
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        if offset < 0 {
            reply.error(EINVAL);
            return;
        }

        let is_writable = {
            let handles = self.handles.lock().unwrap();
            match handles.get(&fh) {
                Some(h) if h.ino == ino && h.writable && !h.is_google_doc => true,
                Some(_) => {
                    reply.error(EROFS);
                    return;
                }
                None => {
                    reply.error(EBADF);
                    return;
                }
            }
        };

        if !is_writable {
            reply.error(EROFS);
            return;
        }

        let path = self.cache_file_path(ino);
        let mut f = match OpenOptions::new().create(true).write(true).open(&path) {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("FUSE write open error: {e}");
                reply.error(EIO);
                return;
            }
        };

        if f.seek(SeekFrom::Start(offset as u64)).is_err() || f.write_all(data).is_err() {
            reply.error(EIO);
            return;
        }

        if let Ok(meta) = f.metadata() {
            let now = chrono::Utc::now().timestamp();
            let _ = self.db.update_node_size_mtime(ino, meta.len(), now);
        }

        if let Some(h) = self.handles.lock().unwrap().get_mut(&fh) {
            h.dirty = true;
        }

        reply.written(data.len() as u32);
    }

    fn flush(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        _fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn release(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let handle = self.handles.lock().unwrap().remove(&fh);
        if let Some(h) = handle
            && h.dirty
        {
            let _ = self.db.enqueue_upload_with_base(
                ino,
                "update",
                h.base_md5.as_deref(),
                h.base_mtime,
            );
            if let Ok(Some(node)) = self.db.get_node_by_inode(ino)
                && let Ok(Some(rel_path)) = self.db.resolve_rel_path(&node.drive_id)
            {
                let _ = self.db.record_activity(
                    &node.name,
                    &rel_path,
                    "Modificado (na fila de upload)",
                    kind_badge(&node.mime_type, node.is_dir),
                );
                self.notify_activity();
            }
            evict_lru_if_needed(
            &self.db,
            &self.cache_dir,
            self.cache_limit_bytes,
            self.offline_ttl_days.load(Ordering::SeqCst),
        );
        }
        reply.ok();
    }

    fn create(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let Some(name_str) = name.to_str() else {
            reply.error(EINVAL);
            return;
        };

        if let Ok(Some(_)) = self.lookup_by_display_name(parent, name_str) {
            reply.error(EEXIST);
            return;
        }

        let node = match self
            .db
            .create_local_node(parent, name_str, "application/octet-stream", false)
        {
            Ok(n) => n,
            Err(e) => {
                tracing::error!("FUSE create DB error: {e}");
                reply.error(EIO);
                return;
            }
        };

        let cache_path = self.cache_file_path(node.inode);
        if let Err(e) = File::create(&cache_path) {
            tracing::error!("FUSE create cache file error: {e}");
            reply.error(EIO);
            return;
        }

        let _ = self.db.enqueue_upload(node.inode, "create");
        let fh = self.next_fh.fetch_add(1, Ordering::SeqCst);
        self.handles.lock().unwrap().insert(
            fh,
            OpenHandle {
                ino: node.inode,
                writable: true,
                dirty: true,
                is_google_doc: false,
                base_md5: None,
                base_mtime: None,
            },
        );

        let attr = self.node_to_attr(&node);
        reply.created(&TTL, &attr, 0, fh, 0);
    }

    fn mkdir(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let Some(name_str) = name.to_str() else {
            reply.error(EINVAL);
            return;
        };
        if let Ok(Some(_)) = self.lookup_by_display_name(parent, name_str) {
            reply.error(EEXIST);
            return;
        }
        match self.db.create_local_node(parent, name_str, FOLDER_MIME, true) {
            Ok(node) => {
                let _ = self.db.enqueue_upload(node.inode, "create");
                let attr = self.node_to_attr(&node);
                reply.entry(&TTL, &attr, 0);
            }
            Err(e) => {
                tracing::error!("FUSE mkdir error: {e}");
                reply.error(EIO);
            }
        }
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(name_str) = name.to_str() else {
            reply.error(ENOENT);
            return;
        };
        match self.lookup_by_display_name(parent, name_str) {
            Ok(Some(node)) if node.is_dir => reply.error(EISDIR),
            Ok(Some(node)) => {
                let _ = self.db.trash_node(node.inode);
                let _ = self.db.enqueue_upload(node.inode, "delete");
                let _ = std::fs::remove_file(self.cache_file_path(node.inode));
                reply.ok();
            }
            Ok(None) => reply.error(ENOENT),
            Err(_) => reply.error(EIO),
        }
    }

    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(name_str) = name.to_str() else {
            reply.error(ENOENT);
            return;
        };
        match self.lookup_by_display_name(parent, name_str) {
            Ok(Some(node)) if !node.is_dir => reply.error(ENOTDIR),
            Ok(Some(node)) => {
                let _ = self.db.trash_node(node.inode);
                let _ = self.db.enqueue_upload(node.inode, "delete");
                reply.ok();
            }
            Ok(None) => reply.error(ENOENT),
            Err(_) => reply.error(EIO),
        }
    }

    fn rename(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        _flags: u32,
        reply: ReplyEmpty,
    ) {
        let (Some(old_str), Some(new_str)) = (name.to_str(), newname.to_str()) else {
            reply.error(EINVAL);
            return;
        };
        match self.lookup_by_display_name(parent, old_str) {
            Ok(Some(node)) => {
                if let Err(e) = self.db.rename_node(node.inode, newparent, new_str) {
                    tracing::error!("FUSE rename error: {e}");
                    reply.error(EIO);
                    return;
                }
                let _ = self.db.enqueue_upload(node.inode, "rename");
                reply.ok();
            }
            Ok(None) => reply.error(ENOENT),
            Err(_) => reply.error(EIO),
        }
    }

    fn setattr(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        let node = match self.db.get_node_by_inode(ino) {
            Ok(Some(n)) => n,
            Ok(None) => {
                reply.error(ENOENT);
                return;
            }
            Err(_) => {
                reply.error(EIO);
                return;
            }
        };

        if let Some(new_size) = size
            && !node.is_dir
            && !Self::is_google_native_doc(&node)
        {
            if let Err(e) = self.hydrate_full_sync(&node) {
                tracing::error!("setattr hydrate error: {e}");
                reply.error(EIO);
                return;
            }
            let path = self.cache_file_path(ino);
            if let Ok(f) = OpenOptions::new().write(true).open(&path) {
                let _ = f.set_len(new_size);
            }
            let new_mtime = match mtime {
                Some(TimeOrNow::SpecificTime(st)) => st
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(node.mtime_secs),
                _ => chrono::Utc::now().timestamp(),
            };
            let _ = self.db.update_node_size_mtime(ino, new_size, new_mtime);
            let _ = self.db.enqueue_upload(ino, "update");
        }

        match self.db.get_node_by_inode(ino) {
            Ok(Some(updated)) => {
                let attr = self.node_to_attr(&updated);
                reply.attr(&TTL, &attr);
            }
            _ => reply.error(EIO),
        }
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        reply.statfs(1_000_000_000, 500_000_000, 500_000_000, 1_000_000, 900_000, 4096, 255, 4096);
    }
}

pub fn mount_fuse(
    mount_point: &Path,
    db: MetadataDb,
    drive: DriveClient,
    rt: Handle,
    cache_limit_bytes: u64,
    offline_ttl_days: Arc<AtomicU32>,
    on_activity: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<BackgroundSession> {
    std::fs::create_dir_all(mount_point)
        .with_context(|| format!("Failed to create mount point {}", mount_point.display()))?;

    let fs = GdriveFs::new(
        db,
        drive,
        rt,
        AppConfig::files_cache_dir(),
        cache_limit_bytes,
        offline_ttl_days,
        on_activity,
    )?;

    let options = [MountOption::FSName("rdrive".to_string())];
    let session = fuser::spawn_mount2(fs, mount_point, &options)
        .with_context(|| format!("Failed to mount FUSE at {}", mount_point.display()))?;

    tracing::info!("rDrive montado via FUSE em {}", mount_point.display());
    Ok(session)
}

pub fn evict_lru_if_needed(
    db: &MetadataDb,
    cache_dir: &Path,
    limit_bytes: u64,
    offline_ttl_days: u32,
) {
    let Ok(candidates) = db.evictable_cached_nodes() else {
        return;
    };
    let mut total = db.total_cached_bytes().unwrap_or(0);
    let now = chrono::Utc::now().timestamp();
    let ttl_secs = (offline_ttl_days as i64) * 86_400;

    // 1. Evict files whose offline TTL has expired (if offline_ttl_days > 0)
    let mut remaining = Vec::new();
    for node in candidates {
        if offline_ttl_days > 0 && (now - node.last_accessed_secs) > ttl_secs {
            let path = cache_dir.join(node.inode.to_string());
            let _ = std::fs::remove_file(&path);
            let _ = db.mark_evicted(node.inode);
            total = total.saturating_sub(node.cached_bytes);
            tracing::debug!("TTL eviction ({offline_ttl_days}d): removido {} do cache", node.name);
        } else {
            remaining.push(node);
        }
    }

    // 2. Evict oldest LRU files if total cached bytes still exceed limit_bytes
    for node in remaining {
        if total <= limit_bytes {
            break;
        }
        let path = cache_dir.join(node.inode.to_string());
        let _ = std::fs::remove_file(&path);
        let _ = db.mark_evicted(node.inode);
        total = total.saturating_sub(node.cached_bytes);
        tracing::debug!("LRU eviction: removido {} do cache local", node.name);
    }
}

fn conflict_copy_name(original_name: &str) -> String {
    let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
    if let Some((stem, ext)) = original_name.rsplit_once('.')
        && !stem.is_empty()
    {
        return format!("{stem} (conflict {date}).{ext}");
    }
    format!("{original_name} (conflict {date})")
}

/// Processes queued offline writes/creates/renames/deletes in background,
/// applying the configured `ConflictPolicy` if remote changed while offline.
pub async fn process_pending_uploads(
    db: &MetadataDb,
    drive: &DriveClient,
    cache_dir: &Path,
    paused: &AtomicBool,
    conflict_policy: ConflictPolicy,
    on_activity: Option<&Arc<dyn Fn() + Send + Sync>>,
) {
    if paused.load(Ordering::SeqCst) {
        return;
    }
    let Ok(items) = db.list_pending_uploads() else {
        return;
    };

    for item in items {
        if paused.load(Ordering::SeqCst) {
            break;
        }
        let Ok(Some(node)) = db.get_node_by_inode(item.inode) else {
            // Node was deleted before upload; check if we need remote trash
            let _ = db.delete_pending_upload(item.id);
            continue;
        };

        let res: Result<()> = async {
            match item.op.as_str() {
                "create" => {
                    if node.drive_id.starts_with("local-") {
                        let parent_id = node.parent_drive_id.as_deref().unwrap_or("root");
                        let real_id = if node.is_dir {
                            drive.create_remote_folder(&node.name, parent_id).await?
                        } else {
                            let local_path = cache_dir.join(node.inode.to_string());
                            drive
                                .create_remote_file(
                                    &node.name,
                                    parent_id,
                                    &node.mime_type,
                                    &local_path,
                                )
                                .await?
                        };
                        db.update_drive_id_after_create(node.inode, &real_id)?;
                    }
                    Ok(())
                }
                "update" => {
                    if node.drive_id.starts_with("local-") {
                        let parent_id = node.parent_drive_id.as_deref().unwrap_or("root");
                        let local_path = cache_dir.join(node.inode.to_string());
                        let real_id = drive
                            .create_remote_file(&node.name, parent_id, &node.mime_type, &local_path)
                            .await?;
                        db.update_drive_id_after_create(node.inode, &real_id)?;
                        Ok(())
                    } else {
                        let local_path = cache_dir.join(node.inode.to_string());
                        let has_conflict = if conflict_policy != ConflictPolicy::LocalWins {
                            match drive.get_remote_file_version(&node.drive_id).await {
                                Ok((remote_md5, remote_mtime)) => {
                                    let md5_changed = item.base_md5.is_some()
                                        && remote_md5.is_some()
                                        && remote_md5 != item.base_md5;
                                    let mtime_changed = item.base_mtime_secs.is_some()
                                        && Some(remote_mtime) != item.base_mtime_secs;
                                    md5_changed || mtime_changed
                                }
                                Err(_) => false,
                            }
                        } else {
                            false
                        };

                        if has_conflict {
                            match conflict_policy {
                                ConflictPolicy::KeepBoth => {
                                    let parent_id =
                                        node.parent_drive_id.as_deref().unwrap_or("root");
                                    let copy_name = conflict_copy_name(&node.name);
                                    tracing::warn!(
                                        "Conflito detectado em '{}': criando cópia '{}'",
                                        node.name,
                                        copy_name
                                    );
                                    drive
                                        .create_remote_file(
                                            &copy_name,
                                            parent_id,
                                            &node.mime_type,
                                            &local_path,
                                        )
                                        .await?;
                                    // Restore original local cache to remote version
                                    let bytes =
                                        drive.download_full(&node.drive_id, &local_path).await?;
                                    let _ = db.mark_hydrated(node.inode, bytes);
                                    Ok(())
                                }
                                ConflictPolicy::RemoteWins => {
                                    tracing::warn!(
                                        "Conflito em '{}': mantendo versão da nuvem",
                                        node.name
                                    );
                                    let bytes =
                                        drive.download_full(&node.drive_id, &local_path).await?;
                                    let _ = db.mark_hydrated(node.inode, bytes);
                                    Ok(())
                                }
                                ConflictPolicy::LocalWins => {
                                    drive
                                        .update_remote_file_content(&node.drive_id, &local_path)
                                        .await
                                }
                            }
                        } else {
                            drive
                                .update_remote_file_content(&node.drive_id, &local_path)
                                .await
                        }
                    }
                }
                "rename" => {
                    if node.drive_id.starts_with("local-") {
                        Ok(())
                    } else {
                        drive
                            .rename_or_move_remote(
                                &node.drive_id,
                                &node.name,
                                node.parent_drive_id.as_deref(),
                                None,
                            )
                            .await
                    }
                }
                "delete" => {
                    if node.drive_id.starts_with("local-") {
                        Ok(())
                    } else {
                        drive.trash_remote(&node.drive_id).await
                    }
                }
                _ => Ok(()),
            }
        }
        .await;

        match res {
            Ok(()) => {
                let _ = db.delete_pending_upload(item.id);
                if let Ok(Some(rel_path)) = db.resolve_rel_path(&node.drive_id) {
                    let _ = db.record_activity(
                        &node.name,
                        &rel_path,
                        "Enviado para o Google Drive",
                        kind_badge(&node.mime_type, node.is_dir),
                    );
                    if let Some(cb) = on_activity {
                        cb();
                    }
                }
            }
            Err(e) => {
                tracing::warn!("Falha no upload em background (op={}): {e}", item.op);
                break;
            }
        }
    }
}

/// If Mirror mode (`sync_mode == 1`) is active, pre-hydrates uncached files in background.
pub async fn process_mirror_hydration(
    db: &MetadataDb,
    drive: &DriveClient,
    cache_dir: &Path,
    paused: &AtomicBool,
) {
    if paused.load(Ordering::SeqCst) {
        return;
    }
    let Ok(nodes) = db.unhydrated_files(5) else {
        return;
    };
    for node in nodes {
        if paused.load(Ordering::SeqCst) || node.drive_id.starts_with("local-") {
            break;
        }
        let dest = cache_dir.join(node.inode.to_string());
        match drive.download_full(&node.drive_id, &dest).await {
            Ok(bytes) => {
                let _ = db.mark_hydrated(node.inode, bytes);
            }
            Err(e) => {
                tracing::warn!("Mirror hydration failed for {}: {e}", node.name);
                break;
            }
        }
    }
}

pub fn kind_badge(mime_type: &str, is_dir: bool) -> &'static str {
    if is_dir {
        return "DIR";
    }
    if mime_type.starts_with("image/") {
        return "IMG";
    }
    if mime_type.starts_with("video/") {
        return "VID";
    }
    if mime_type == "application/pdf" {
        return "PDF";
    }
    if mime_type.starts_with("application/vnd.google-apps.") {
        return "GDOC";
    }
    "FILE"
}

fn unsafe_getuid() -> u32 {
    // Parse `/proc/self/status` Uid line safely without requiring `libc` crate
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u32>().ok())
        })
        .unwrap_or(1000)
}

fn unsafe_getgid() -> u32 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Gid:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u32>().ok())
        })
        .unwrap_or(1000)
}

use crate::api::DriveClient;
use crate::common::{display_name_for_node, normalize_mtime_secs, path_to_thumbnail_uri};
use crate::db::MetadataDb;
use anyhow::Result;
use image::DynamicImage;
use md5::{Digest, Md5};
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

fn thumbnails_base_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from(".cache"))
        .join("thumbnails")
}

fn md5_hex(input: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

fn write_freedesktop_png(
    img: &DynamicImage,
    dest_path: &Path,
    thumb_uri: &str,
    mtime_secs: i64,
) -> Result<()> {
    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();

    let tmp_path = dest_path.with_extension("png.tmp");
    {
        let file = File::create(&tmp_path)?;
        let w = BufWriter::new(file);
        let mut encoder = png::Encoder::new(w, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.add_text_chunk("Thumb::URI".to_string(), thumb_uri.to_string())?;
        encoder.add_text_chunk("Thumb::MTime".to_string(), mtime_secs.to_string())?;
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&rgba)?;
    }

    std::fs::rename(&tmp_path, dest_path)?;
    Ok(())
}

fn upgrade_thumbnail_url(url: &str) -> String {
    if let Some(idx) = url.rfind("=s") {
        let suffix = &url[idx + 2..];
        if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
            return format!("{}=s256", &url[..idx]);
        }
    }
    url.to_string()
}

/// Downloads `thumbnailLink` for newly synced files and writes FreeDesktop-compliant
/// PNGs into `~/.cache/thumbnails/{normal,large}/` without triggering FUSE reads.
pub async fn process_pending_thumbnails(
    db: &MetadataDb,
    drive: &DriveClient,
    mount_point: &Path,
    paused: &AtomicBool,
    batch_limit: usize,
) -> usize {
    if paused.load(Ordering::SeqCst) {
        return 0;
    }

    let Ok(nodes) = db.nodes_needing_thumbnails(batch_limit) else {
        return 0;
    };

    let base = thumbnails_base_dir();
    let normal_dir = base.join("normal");
    let large_dir = base.join("large");
    let mut processed = 0usize;

    for node in nodes {
        if paused.load(Ordering::SeqCst) {
            break;
        }
        let Some(link) = node.thumbnail_link.as_deref() else {
            continue;
        };

        let Ok(Some(mut rel_path)) = db.resolve_rel_path(&node.drive_id) else {
            continue;
        };

        let expected_name = display_name_for_node(&node.name, &node.mime_type, node.is_dir);
        if expected_name != node.name
            && let Some(ext) = expected_name.strip_prefix(&node.name)
            && !rel_path.ends_with(ext)
        {
            rel_path.push_str(ext);
        }

        let full_mount_path = mount_point.join(&rel_path);
        let Some(thumb_uri) = path_to_thumbnail_uri(&full_mount_path) else {
            continue;
        };
        let mtime = normalize_mtime_secs(node.mtime_secs);
        let hash = md5_hex(&thumb_uri);
        let normal_path = normal_dir.join(format!("{hash}.png"));
        let large_path = large_dir.join(format!("{hash}.png"));

        let url = upgrade_thumbnail_url(link);
        match drive.download_bytes_auth(&url).await {
            Ok(bytes) => match image::load_from_memory(&bytes) {
                Ok(img) => {
                    let normal_img = img.thumbnail(128, 128);
                    let large_img = img.thumbnail(256, 256);
                    if let Err(e) = write_freedesktop_png(&normal_img, &normal_path, &thumb_uri, mtime)
                    {
                        tracing::debug!("Falha ao gravar miniatura normal para {}: {e}", node.name);
                    }
                    if let Err(e) = write_freedesktop_png(&large_img, &large_path, &thumb_uri, mtime)
                    {
                        tracing::debug!("Falha ao gravar miniatura large para {}: {e}", node.name);
                    }
                    let _ = db.mark_thumbnail_fetched(&node.drive_id, mtime);
                    processed += 1;
                }
                Err(e) => {
                    tracing::debug!("Falha ao decodificar miniatura de {}: {e}", node.name);
                    let _ = db.mark_thumbnail_fetched(&node.drive_id, mtime);
                }
            },
            Err(e) => {
                tracing::debug!("Falha ao baixar thumbnailLink de {}: {e}", node.name);
            }
        }
    }

    processed
}

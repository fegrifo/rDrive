use std::path::Path;
use url::Url;

const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const SHORTCUT_MIME: &str = "application/vnd.google-apps.shortcut";
const GOOGLE_APPS_PREFIX: &str = "application/vnd.google-apps.";

/// Converts an absolute local path inside the FUSE mount into the exact `file://` URI
/// required by the FreeDesktop Thumbnail Managing Standard (`Thumb::URI`).
pub fn path_to_thumbnail_uri(path: &Path) -> Option<String> {
    Url::from_file_path(path).ok().map(|u| u.to_string())
}

/// Normalizes timestamps to exact whole-second Unix timestamps (`i64`) so
/// `fuser` `st_mtime` and FreeDesktop `Thumb::MTime` always match identically.
pub fn normalize_mtime_secs(unix_secs: i64) -> i64 {
    unix_secs
}

/// Maps native Google Workspace MIME types to standard real-file `(extension, export_mime)`
/// so users can open them directly in LibreOffice, MS Office, PDF viewers, etc.
pub fn google_export_target(mime_type: &str) -> Option<(&'static str, &'static str)> {
    if mime_type == FOLDER_MIME || mime_type == SHORTCUT_MIME {
        return None;
    }
    if !mime_type.starts_with(GOOGLE_APPS_PREFIX) {
        return None;
    }
    Some(match mime_type {
        "application/vnd.google-apps.document" => (
            ".docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ),
        "application/vnd.google-apps.spreadsheet" => (
            ".xlsx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ),
        "application/vnd.google-apps.presentation" => (
            ".pptx",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        ),
        "application/vnd.google-apps.drawing" => (".png", "image/png"),
        _ => (".pdf", "application/pdf"),
    })
}

/// Returns the filename exposed by FUSE (appending `.docx`/`.xlsx`/`.pptx`/`.pdf`
/// for native Google Workspace files if not already present).
pub fn display_name_for_node(name: &str, mime_type: &str, is_dir: bool) -> String {
    if is_dir {
        return name.to_string();
    }
    if let Some((ext, _)) = google_export_target(mime_type)
        && !name.to_ascii_lowercase().ends_with(ext)
    {
        return format!("{name}{ext}");
    }
    name.to_string()
}

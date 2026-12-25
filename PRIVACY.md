# Privacy Policy — rDrive

**Effective Date:** December 25, 2026

**rDrive** is an open-source, local-first Google Drive desktop client for Linux built in Rust. Your privacy is fundamental to how rDrive works.

## 1. Data Collection and Storage
- **No Third-Party Servers:** rDrive runs entirely on your local Linux machine and communicates directly with Google's official APIs (`accounts.google.com`, `oauth2.googleapis.com`, and `www.googleapis.com`). rDrive does **not** operate any backend server, telemetry, analytics, or crash-reporting service.
- **Credentials & Tokens:** Your OAuth2 `refresh_token` and connected account email are stored locally in your Linux system keyring (`org.freedesktop.secrets`). Your OAuth Client ID/Secret (if configured) is stored locally in `~/.config/gdrive-fuse/config.toml`.
- **File Metadata & Cache:** File metadata (`metadata.db`), on-demand downloaded files (`~/.cache/gdrive-fuse/files/`), and FreeDesktop thumbnails (`~/.cache/thumbnails/`) are stored strictly on your local disk.

## 2. How Google User Data Is Used
When you sign in with Google, rDrive requests access to Google Drive (`https://www.googleapis.com/auth/drive`) solely to:
- List your Google Drive files and folders in your local FUSE mount (`~/GoogleDrive`).
- Download file contents on demand when you open them, and fetch lightweight `thumbnailLink` previews.
- Upload local edits, creations, renames, or trash actions you explicitly perform inside your mounted folder.
- Display your Google Drive storage quota and connected account email in the application window.

rDrive does **not** sell, share, transfer, or disclose any Google user data to third parties.

## 3. Data Retention & Revocation
- You can disconnect your account at any time using **Preferences → Disconnect account** (or `rdrive --logout`), which unmounts the FUSE directory and deletes stored tokens from your system keyring.
- You can clear cached files and thumbnails at any time using **Preferences → Clear cache**.
- You can revoke rDrive's access to your Google account at any time via [Google Account Permissions](https://myaccount.google.com/permissions).

## 4. Contact
If you have questions about this Privacy Policy, please contact: **felipe7salazar@gmail.com** or open an issue on the [rDrive GitHub repository](https://github.com/fegrifo/rDrive).

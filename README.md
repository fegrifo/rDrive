# rDrive

**Your cloud on demand, mounted directly in your Linux file explorer — fast, light, and built in Rust.**

**rDrive** is a native Google Drive desktop client for Linux built with **Rust**, **FUSE** (`fuser`), **SQLite (WAL)**, **Slint**, and **StatusNotifierItem** (`ksni`).

## Features
- **On-Demand FUSE Mount (`~/GoogleDrive`):** Your entire Google Drive tree appears instantly while occupying 0 bytes on disk until files are opened, with HTTP `Range` streaming and configurable LRU/TTL cache eviction.
- **Simple Browser Authentication:** OAuth2 Loopback + PKCE flow with Google account picker (`prompt=select_account`) and secure `refresh_token` persistence in the system keyring (`org.freedesktop.secrets`).
- **Instant FreeDesktop Thumbnails:** Downloads lightweight `thumbnailLink` previews in the background and writes FreeDesktop-compliant PNGs (`~/.cache/thumbnails/normal/` & `large/`) without triggering full file downloads in FUSE.
- **Offline Writes & Incremental Sync:** Local edits, file creations, renames, and deletions are queued in SQLite and synced in the background via Google Drive API v3 (`files.list` + `changes.list`).
- **Compact Slint UI & System Tray:** Shows live sync status, Google Drive storage quota, recent activity, Stream vs. Mirror modes, offline retention TTL (`1d`, `7d`, `30d`, `Always`), separated data vs. thumbnail cache usage in GB, and 10 built-in languages.
- **10 Languages Supported:** English, 中文, हिन्दी, Español, Français, العربية, বাংলা, Português, Русский, and Bahasa Indonesia (auto-detected from system locale or selectable in Preferences).

## Building & Running
```bash
# Launch GUI + system tray + automatic FUSE mount
cargo run

# Headless daemon mode (ideal for systemd --user)
cargo run -- --headless

# CLI diagnostics
cargo run -- --check-auth
cargo run -- --sync-now
cargo run -- --logout
```

## Configuration & OAuth Setup
On first launch, rDrive guides you through creating your own Google Cloud OAuth2 Desktop Client ID in 3 steps (`1. Create Project` → `2. Enable Drive API` → `3. OAuth & Key`), or you can place a downloaded `credentials.json` in `~/.config/gdrive-fuse/credentials.json` (or set `GDRIVE_CLIENT_ID` / `GDRIVE_CLIENT_SECRET`).

Configuration is stored locally in `~/.config/gdrive-fuse/config.toml`.

## Privacy Policy
See [PRIVACY.md](PRIVACY.md) for details on how rDrive handles local tokens, cached files, and Google Drive API access.

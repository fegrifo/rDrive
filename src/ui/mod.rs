use crate::api::DriveClient;
use crate::auth::AuthManager;
use crate::config::{AppConfig, ConflictPolicy};
use crate::db::MetadataDb;
use crate::desktop;
use crate::fs::{mount_fuse, process_mirror_hydration, process_pending_uploads};
use crate::i18n::{self, Language};
use crate::thumbnails::process_pending_thumbnails;
use anyhow::Result;
use chrono::{DateTime, Local};
use fuser::BackgroundSession;
use ksni::menu::StandardItem;
use ksni::{MenuItem, Tray, TrayMethods};
use slint::{CloseRequestResponse, ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::runtime::Handle;

slint::include_modules!();

#[derive(Clone)]
pub struct DaemonUiState {
    pub window: Weak<MainWindow>,
    pub mount_point: PathBuf,
    pub window_visible: Arc<AtomicBool>,
    pub sync_paused: Arc<AtomicBool>,
    pub sync_mode: Arc<AtomicI32>,
    pub fuse_session: Arc<Mutex<Option<BackgroundSession>>>,
}

struct GdriveTray {
    state: DaemonUiState,
}

impl Tray for GdriveTray {
    fn id(&self) -> String {
        "rdrive".to_string()
    }

    fn icon_name(&self) -> String {
        "rdrive".to_string()
    }

    fn title(&self) -> String {
        "rDrive".to_string()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let weak = self.state.window.clone();
        let vis = self.state.window_visible.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(win) = weak.upgrade() {
                let currently_visible = vis.load(Ordering::SeqCst);
                if currently_visible {
                    let _ = win.hide();
                    vis.store(false, Ordering::SeqCst);
                } else {
                    let _ = win.show();
                    vis.store(true, Ordering::SeqCst);
                }
            }
        });
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let paused = self.state.sync_paused.load(Ordering::SeqCst);
        vec![
            StandardItem {
                label: "Abrir Google Drive".to_string(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = std::fs::create_dir_all(&tray.state.mount_point);
                    if let Err(e) = open::that(&tray.state.mount_point) {
                        tracing::warn!("Falha ao abrir pasta: {e}");
                    }
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Mostrar janela".to_string(),
                activate: Box::new(|tray: &mut Self| {
                    let weak = tray.state.window.clone();
                    let vis = tray.state.window_visible.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(win) = weak.upgrade() {
                            let _ = win.show();
                            vis.store(true, Ordering::SeqCst);
                        }
                    });
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: if paused {
                    "Retomar sincronização".to_string()
                } else {
                    "Pausar sincronização".to_string()
                },
                activate: Box::new(|tray: &mut Self| {
                    let now_paused = !tray.state.sync_paused.load(Ordering::SeqCst);
                    tray.state.sync_paused.store(now_paused, Ordering::SeqCst);
                    let weak = tray.state.window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(win) = weak.upgrade() {
                            win.set_sync_paused(now_paused);
                            win.set_sync_status(SharedString::from(if now_paused {
                                "Sincronização pausada"
                            } else {
                                "Tudo atualizado"
                            }));
                        }
                    });
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Preferências".to_string(),
                activate: Box::new(|tray: &mut Self| {
                    let weak = tray.state.window.clone();
                    let vis = tray.state.window_visible.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(win) = weak.upgrade() {
                            if win.get_current_page() != 0 {
                                win.set_current_page(2);
                            }
                            let _ = win.show();
                            vis.store(true, Ordering::SeqCst);
                        }
                    });
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Sair".to_string(),
                activate: Box::new(|tray: &mut Self| {
                    unmount_session(&tray.state.fuse_session, &tray.state.mount_point);
                    let _ = slint::invoke_from_event_loop(|| {
                        let _ = slint::quit_event_loop();
                    });
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub fn unmount_session(session_lock: &Mutex<Option<BackgroundSession>>, mount_point: &Path) {
    if let Ok(mut guard) = session_lock.lock()
        && let Some(sess) = guard.take()
    {
        drop(sess);
    }
    unmount_fuse_safely(mount_point);
}

/// Safely unmounts the FUSE mountpoint if it is currently mounted.
pub fn unmount_fuse_safely(mount_point: &Path) {
    if !mount_point.exists() {
        return;
    }
    match Command::new("fusermount3")
        .arg("-u")
        .arg(mount_point)
        .status()
    {
        Ok(status) if status.success() => {
            tracing::info!("FUSE desmontado com segurança: {}", mount_point.display());
        }
        Ok(status) => {
            tracing::debug!(
                "fusermount3 -u retornou {} para {} (pode não estar montado)",
                status,
                mount_point.display()
            );
        }
        Err(e) => {
            tracing::warn!("Falha ao executar fusermount3 -u: {e}");
        }
    }
}

fn ensure_fuse_mounted(
    session_lock: &Mutex<Option<BackgroundSession>>,
    mount_point: &Path,
    db: &MetadataDb,
    drive: &DriveClient,
    rt: &Handle,
    cache_limit_bytes: u64,
    offline_ttl_days: Arc<AtomicU32>,
    on_activity: Arc<dyn Fn() + Send + Sync>,
) {
    let mut guard = session_lock.lock().unwrap();
    if guard.is_some() {
        return;
    }
    match mount_fuse(
        mount_point,
        db.clone(),
        drive.clone(),
        rt.clone(),
        cache_limit_bytes,
        offline_ttl_days,
        Some(on_activity),
    ) {
        Ok(sess) => {
            *guard = Some(sess);
        }
        Err(e) => {
            tracing::error!("Erro ao montar FUSE em {}: {e}", mount_point.display());
        }
    }
}

fn format_unix_date(secs: i64) -> String {
    DateTime::from_timestamp(secs, 0)
        .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "Data desconhecida".to_string())
}

fn load_duplicates_into_ui(win: &MainWindow, db: &MetadataDb) {
    match db.find_duplicates(50) {
        Ok(groups) => {
            let mut rows = Vec::new();
            let mut reclaimable_bytes: u64 = 0;
            let group_count = groups.len();

            for g in &groups {
                reclaimable_bytes += g.size * ((g.entries.len().saturating_sub(1)) as u64);
                for (idx, e) in g.entries.iter().enumerate() {
                    let header = if idx == 0 {
                        format!(
                            "{} • {} ({} cópias)",
                            e.name,
                            desktop::format_bytes(g.size),
                            g.entries.len()
                        )
                    } else {
                        String::new()
                    };
                    rows.push(DuplicateRow {
                        group_id: SharedString::from(&g.md5_checksum),
                        group_header: SharedString::from(header),
                        inode: e.inode as i32,
                        drive_id: SharedString::from(&e.drive_id),
                        rel_path: SharedString::from(&e.rel_path),
                        mtime_label: SharedString::from(format_unix_date(e.mtime_secs)),
                        // Default: keep the newest copy (last in ASC order)
                        keep: idx + 1 == g.entries.len(),
                    });
                }
            }

            win.set_duplicates_summary(SharedString::from(if group_count == 0 {
                "Nenhum arquivo duplicado encontrado.".to_string()
            } else {
                format!(
                    "{group_count} grupo(s) encontrado(s) • {} recuperáveis",
                    desktop::format_bytes(reclaimable_bytes)
                )
            }));
            win.set_duplicate_rows(ModelRc::new(VecModel::from(rows)));
            win.set_duplicates_status(SharedString::from(""));
        }
        Err(e) => {
            win.set_duplicates_status(SharedString::from(format!(
                "Erro ao buscar duplicados: {e}"
            )));
        }
    }
}

fn apply_language(win: &MainWindow, lang: Language) {
    let s = i18n::strings_for(lang);
    let idx = Language::ALL
        .iter()
        .position(|l| *l == lang)
        .unwrap_or(0) as i32;
    win.set_selected_language_index(idx);
    win.set_tr_login_subtitle(SharedString::from(s.login_subtitle));
    win.set_tr_sign_in(SharedString::from(s.sign_in_google));
    win.set_tr_signing_in(SharedString::from(s.signing_in));
    win.set_tr_recent_activity(SharedString::from(s.recent_activity));
    win.set_tr_no_activity(SharedString::from(s.no_activity));
    win.set_tr_pause(SharedString::from(s.pause));
    win.set_tr_resume(SharedString::from(s.resume));
    win.set_tr_back(SharedString::from(s.back));
    win.set_tr_preferences(SharedString::from(s.preferences));
    win.set_tr_sync_mode(SharedString::from(s.sync_mode));
    win.set_tr_streaming_title(SharedString::from(s.streaming_title));
    win.set_tr_streaming_sub(SharedString::from(s.streaming_sub));
    win.set_tr_mirror_title(SharedString::from(s.mirror_title));
    win.set_tr_mirror_sub(SharedString::from(s.mirror_sub));
    win.set_tr_offline_ttl(SharedString::from(s.offline_ttl));
    win.set_tr_ttl_1d(SharedString::from(s.ttl_1d));
    win.set_tr_ttl_7d(SharedString::from(s.ttl_7d));
    win.set_tr_ttl_30d(SharedString::from(s.ttl_30d));
    win.set_tr_ttl_always(SharedString::from(s.ttl_always));
    win.set_tr_mount_folder(SharedString::from(s.mount_folder));
    win.set_tr_data_cache(SharedString::from(s.data_cache));
    win.set_tr_thumb_cache(SharedString::from(s.thumb_cache));
    win.set_tr_total_cache(SharedString::from(s.total_cache));
    win.set_tr_clear_cache(SharedString::from(s.clear_cache));
    win.set_tr_autostart(SharedString::from(s.autostart));
    win.set_tr_language(SharedString::from(s.language_label));
    win.set_tr_disconnect(SharedString::from(s.disconnect));
    win.set_tr_disconnecting(SharedString::from(s.disconnecting));
    if win.get_sync_paused() {
        win.set_sync_status(SharedString::from(s.sync_paused));
    } else if win.get_current_page() == 1 && !win.get_sync_active() {
        win.set_sync_status(SharedString::from(s.up_to_date));
    }
}

fn refresh_recent_items(win: &MainWindow, db: &MetadataDb) {
    if let Ok(rows) = db.recent_activities(30) {
        let items: Vec<ActivityItem> = rows
            .into_iter()
            .map(|r| ActivityItem {
                name: SharedString::from(r.name),
                rel_path: SharedString::from(r.rel_path),
                status: SharedString::from(r.status),
                kind: SharedString::from(r.kind),
            })
            .collect();
        win.set_recent_items(ModelRc::new(VecModel::from(items)));
    }
    let data_bytes = desktop::dir_size_bytes(&AppConfig::files_cache_dir());
    let thumb_bytes = desktop::dir_size_bytes(&AppConfig::thumbnails_cache_dir());
    win.set_data_cache_usage(SharedString::from(desktop::format_gb(data_bytes)));
    win.set_thumbnails_cache_usage(SharedString::from(desktop::format_gb(thumb_bytes)));
    win.set_total_cache_usage(SharedString::from(desktop::format_gb(
        data_bytes + thumb_bytes,
    )));
}

fn update_window_from_auth_report(win: &MainWindow, report: &crate::auth::AuthCheckReport) {
    let email = report
        .drive_user_email
        .clone()
        .unwrap_or_else(|| "Conta Google conectada".to_string());
    let initial = email
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "G".to_string());

    win.set_account_email(SharedString::from(email));
    win.set_account_initial(SharedString::from(initial));

    if let (Some(used), Some(limit)) = (report.storage_usage_bytes, report.storage_limit_bytes)
        && limit > 0
    {
        win.set_storage_used_ratio((used as f32) / (limit as f32));
        win.set_storage_label(SharedString::from(format!(
            "{} de {} usados",
            desktop::format_bytes(used),
            desktop::format_bytes(limit)
        )));
    }

    win.set_login_error(SharedString::from(""));
    win.set_current_page(1);
    win.set_sync_status(SharedString::from("Tudo atualizado"));
}

fn make_activity_notifier(weak: Weak<MainWindow>, db: MetadataDb) -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(move || {
        let weak_ui = weak.clone();
        let db_ui = db.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(win) = weak_ui.upgrade() {
                refresh_recent_items(&win, &db_ui);
            }
        });
    })
}

async fn run_sync_cycle(
    weak: &Weak<MainWindow>,
    drive: &DriveClient,
    db: &MetadataDb,
    mount_point: &Path,
    sync_paused: &AtomicBool,
    sync_mode: &AtomicI32,
    conflict_policy: &AtomicU8,
    on_activity: &Arc<dyn Fn() + Send + Sync>,
) {
    if sync_paused.load(Ordering::SeqCst) {
        return;
    }

    let _ = slint::invoke_from_event_loop({
        let weak_ui = weak.clone();
        move || {
            if let Some(win) = weak_ui.upgrade() {
                win.set_sync_active(true);
                win.set_sync_progress(0.35);
                win.set_sync_status(SharedString::from("Sincronizando metadados..."));
            }
        }
    });

    let res = drive.sync_metadata(db).await;

    if res.is_ok() {
        let thumbs = process_pending_thumbnails(db, drive, mount_point, sync_paused, 30).await;
        if thumbs > 0 {
            tracing::info!("Baixadas {thumbs} miniaturas FreeDesktop");
        }
        let policy = ConflictPolicy::from_index(conflict_policy.load(Ordering::SeqCst) as i32);
        process_pending_uploads(
            db,
            drive,
            &AppConfig::files_cache_dir(),
            sync_paused,
            policy,
            Some(on_activity),
        )
        .await;
        if sync_mode.load(Ordering::SeqCst) == 1 {
            process_mirror_hydration(db, drive, &AppConfig::files_cache_dir(), sync_paused).await;
        }
    }

    let _ = slint::invoke_from_event_loop({
        let weak_ui = weak.clone();
        let db_ui = db.clone();
        move || {
            if let Some(win) = weak_ui.upgrade() {
                win.set_sync_active(false);
                win.set_sync_progress(1.0);
                match res {
                    Ok(stats) => {
                        win.set_sync_status(SharedString::from(format!(
                            "Tudo atualizado ({} arquivos, {} pastas)",
                            stats.total_files, stats.total_dirs
                        )));
                        refresh_recent_items(&win, &db_ui);
                        if stats.was_initial || stats.upserted > 0 || stats.removed > 0 {
                            let idx = win.get_selected_language_index().max(0) as usize;
                            let lang = Language::ALL.get(idx).copied().unwrap_or(Language::En);
                            let s = i18n::strings_for(lang);
                            desktop::send_sync_notification(s.files_synced_notif);
                        }
                    }
                    Err(e) => {
                        win.set_sync_status(SharedString::from(format!("Erro no sync: {e}")));
                    }
                }
            }
        }
    });
}

/// Runs the Slint event loop on the main thread, mounts FUSE, spawns the `ksni`
/// tray icon and background sync/thumbnail/upload loops, and keeps the app alive
/// when closed (`X`) until "Sair" or `SIGINT`/`SIGTERM`.
pub fn run_ui(
    rt_handle: Handle,
    auth: Arc<AuthManager>,
    db: MetadataDb,
    drive: DriveClient,
    config: AppConfig,
) -> Result<()> {
    if let Err(e) = desktop::ensure_desktop_entry_installed() {
        tracing::warn!("Não foi possível instalar .desktop/ícone automaticamente: {e}");
    }

    let window = MainWindow::new()?;
    let mount_path: PathBuf = config.mount_point.clone();
    let window_visible = Arc::new(AtomicBool::new(true));
    let sync_paused = Arc::new(AtomicBool::new(false));
    let sync_mode = Arc::new(AtomicI32::new(0));
    let offline_ttl_days = Arc::new(AtomicU32::new(config.offline_ttl_days));
    let conflict_policy = Arc::new(AtomicU8::new(config.conflict_policy.to_index() as u8));
    let fuse_session: Arc<Mutex<Option<BackgroundSession>>> = Arc::new(Mutex::new(None));

    let initial_lang = config
        .language
        .as_deref()
        .map(Language::from_code)
        .unwrap_or_else(Language::detect_system);
    apply_language(&window, initial_lang);

    window.set_mount_path(SharedString::from(mount_path.display().to_string()));
    window.set_offline_ttl_days(config.offline_ttl_days as i32);
    window.set_conflict_policy(config.conflict_policy.to_index());
    window.set_autostart_enabled(desktop::is_autostart_enabled());
    window.set_has_oauth_credentials(auth.has_oauth_credentials());
    if let Some((cid, csec)) = config.effective_oauth_credentials() {
        window.set_oauth_client_id_input(SharedString::from(cid));
        if let Some(sec) = csec {
            window.set_oauth_client_secret_input(SharedString::from(sec));
        }
    }
    refresh_recent_items(&window, &db);

    let activity_notifier = make_activity_notifier(window.as_weak(), db.clone());

    if auth.has_saved_session() {
        let email = auth
            .saved_account_email()
            .unwrap_or_else(|| "Sessão salva".to_string());
        let initial = email
            .chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "G".to_string());
        window.set_account_email(SharedString::from(email));
        window.set_account_initial(SharedString::from(initial));
        window.set_current_page(1);
        window.set_sync_status(SharedString::from("Montando FUSE e verificando sessão..."));

        // Mount FUSE immediately (offline browsing works from SQLite right away!)
        ensure_fuse_mounted(
            &fuse_session,
            &mount_path,
            &db,
            &drive,
            &rt_handle,
            config.cache_limit_bytes,
            offline_ttl_days.clone(),
            activity_notifier.clone(),
        );

        let weak = window.as_weak();
        let auth_bg = auth.clone();
        let drive_bg = drive.clone();
        let db_bg = db.clone();
        let mp_bg = mount_path.clone();
        let paused_bg = sync_paused.clone();
        let mode_bg = sync_mode.clone();
        let policy_bg = conflict_policy.clone();
        let notify_bg = activity_notifier.clone();
        rt_handle.spawn(async move {
            let res = auth_bg.check_auth_silent().await;
            let expired = res
                .as_ref()
                .err()
                .is_some_and(|e| e.to_string().contains("Sessão expirada"));
            let _ = slint::invoke_from_event_loop({
                let weak_ui = weak.clone();
                move || {
                    if let Some(win) = weak_ui.upgrade() {
                        match &res {
                            Ok(report) => update_window_from_auth_report(&win, report),
                            Err(e) => {
                                if expired {
                                    desktop::send_sync_notification(
                                        "Sessão do Google Drive expirou (7 dias). Clique em Entrar para renovar.",
                                    );
                                    win.set_login_error(SharedString::from(
                                        "Sessão semanal expirou. Clique abaixo para renovar por mais 7 dias.",
                                    ));
                                    win.set_current_page(0);
                                } else {
                                    win.set_sync_status(SharedString::from(format!(
                                        "Modo offline ({e})"
                                    )));
                                }
                            }
                        }
                    }
                }
            });
            if !expired {
                run_sync_cycle(
                    &weak,
                    &drive_bg,
                    &db_bg,
                    &mp_bg,
                    &paused_bg,
                    &mode_bg,
                    &policy_bg,
                    &notify_bg,
                )
                .await;
            }
        });
    } else {
        window.set_current_page(0);
    }

    // Periodic background sync + thumbnail + upload worker (every 30s)
    {
        let weak = window.as_weak();
        let auth_bg = auth.clone();
        let drive_bg = drive.clone();
        let db_bg = db.clone();
        let mp_bg = mount_path.clone();
        let paused_bg = sync_paused.clone();
        let mode_bg = sync_mode.clone();
        let policy_bg = conflict_policy.clone();
        let notify_bg = activity_notifier.clone();
        rt_handle.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.tick().await; // skip immediate tick
            loop {
                interval.tick().await;
                if auth_bg.has_saved_session() {
                    run_sync_cycle(
                        &weak,
                        &drive_bg,
                        &db_bg,
                        &mp_bg,
                        &paused_bg,
                        &mode_bg,
                        &policy_bg,
                        &notify_bg,
                    )
                    .await;
                }
            }
        });
    }

    // SIGINT / SIGTERM clean unmount handler
    {
        let sess_sig = fuse_session.clone();
        let mp_sig = mount_path.clone();
        rt_handle.spawn(async move {
            wait_for_shutdown_signal().await;
            tracing::info!("Sinal de encerramento recebido; desmontando FUSE...");
            unmount_session(&sess_sig, &mp_sig);
            let _ = slint::invoke_from_event_loop(|| {
                let _ = slint::quit_event_loop();
            });
        });
    }

    // Spawn ksni StatusNotifierItem tray icon
    let tray_state = DaemonUiState {
        window: window.as_weak(),
        mount_point: mount_path.clone(),
        window_visible: window_visible.clone(),
        sync_paused: sync_paused.clone(),
        sync_mode: sync_mode.clone(),
        fuse_session: fuse_session.clone(),
    };
    rt_handle.spawn(async move {
        let tray = GdriveTray { state: tray_state };
        if let Err(e) = tray.spawn().await {
            tracing::warn!("Falha ao registrar ícone na bandeja (StatusNotifierItem): {e}");
        }
    });

    // Closing the window hides it to the tray instead of exiting
    {
        let vis = window_visible.clone();
        window.window().on_close_requested(move || {
            vis.store(false, Ordering::SeqCst);
            CloseRequestResponse::HideWindow
        });
    }

    // Open Google Cloud Console guided links (New Project -> Enable Drive API -> Google Auth Platform)
    window.on_open_google_console_step(move |step| {
        let url = match step {
            1 => "https://console.cloud.google.com/projectcreate",
            2 => "https://console.cloud.google.com/apis/library/drive.googleapis.com",
            _ => "https://console.cloud.google.com/auth/overview",
        };
        if let Err(e) = open::that(url) {
            tracing::warn!("Falha ao abrir navegador ({url}): {e}");
        }
    });

    // Save Client ID / Secret and immediately connect (Screen 1 inline setup)
    {
        let weak = window.as_weak();
        let rt = rt_handle.clone();
        let auth = auth.clone();
        let drive = drive.clone();
        let db = db.clone();
        let paused = sync_paused.clone();
        let mode = sync_mode.clone();
        let policy = conflict_policy.clone();
        let sess_lock = fuse_session.clone();
        let mp = mount_path.clone();
        let cache_limit = config.cache_limit_bytes;
        let ttl_days = offline_ttl_days.clone();
        let notify = activity_notifier.clone();

        window.on_save_and_connect_clicked(move |cid, csec| {
            let Some(win) = weak.upgrade() else { return };
            let cid_str = cid.to_string();
            let csec_opt = if csec.trim().is_empty() {
                None
            } else {
                Some(csec.to_string())
            };

            if let Err(e) = auth.update_oauth_credentials(cid_str, csec_opt) {
                win.set_login_error(SharedString::from(format!("Erro ao salvar chaves: {e}")));
                return;
            }

            win.set_has_oauth_credentials(true);
            win.set_show_oauth_setup(false);
            win.set_is_busy(true);
            win.set_login_error(SharedString::from(""));

            let weak_inner = weak.clone();
            let auth = auth.clone();
            let rt_bg = rt.clone();
            let drive_bg = drive.clone();
            let db_bg = db.clone();
            let paused_bg = paused.clone();
            let mode_bg = mode.clone();
            let policy_bg = policy.clone();
            let sess_bg = sess_lock.clone();
            let mp_bg = mp.clone();
            let ttl_bg = ttl_days.clone();
            let notify_bg = notify.clone();

            rt.spawn(async move {
                let res = auth.check_auth().await;
                let _ = slint::invoke_from_event_loop({
                    let weak_ui = weak_inner.clone();
                    let rt_ui = rt_bg.clone();
                    let drive_ui = drive_bg.clone();
                    let db_ui = db_bg.clone();
                    let sess_ui = sess_bg.clone();
                    let mp_ui = mp_bg.clone();
                    let ttl_ui = ttl_bg.clone();
                    let notify_ui = notify_bg.clone();
                    move || {
                        if let Some(win) = weak_ui.upgrade() {
                            win.set_is_busy(false);
                            match res {
                                Ok(report) => {
                                    update_window_from_auth_report(&win, &report);
                                    ensure_fuse_mounted(
                                        &sess_ui,
                                        &mp_ui,
                                        &db_ui,
                                        &drive_ui,
                                        &rt_ui,
                                        cache_limit,
                                        ttl_ui,
                                        notify_ui,
                                    );
                                }
                                Err(e) => {
                                    win.set_login_error(SharedString::from(format!("Erro: {e}")));
                                }
                            }
                        }
                    }
                });

                if auth.has_saved_session() {
                    run_sync_cycle(
                        &weak_inner,
                        &drive_bg,
                        &db_bg,
                        &mp_bg,
                        &paused_bg,
                        &mode_bg,
                        &policy_bg,
                        &notify_bg,
                    )
                    .await;
                }
            });
        });
    }

    // Login button (Screen 1)
    {
        let weak = window.as_weak();
        let rt = rt_handle.clone();
        let auth = auth.clone();
        let drive = drive.clone();
        let db = db.clone();
        let paused = sync_paused.clone();
        let mode = sync_mode.clone();
        let policy = conflict_policy.clone();
        let sess_lock = fuse_session.clone();
        let mp = mount_path.clone();
        let cache_limit = config.cache_limit_bytes;
        let ttl_days = offline_ttl_days.clone();
        let notify = activity_notifier.clone();

        window.on_connect_clicked(move || {
            let Some(win) = weak.upgrade() else { return };
            win.set_is_busy(true);
            win.set_login_error(SharedString::from(""));

            let weak_inner = weak.clone();
            let auth = auth.clone();
            let rt_bg = rt.clone();
            let drive_bg = drive.clone();
            let db_bg = db.clone();
            let paused_bg = paused.clone();
            let mode_bg = mode.clone();
            let policy_bg = policy.clone();
            let sess_bg = sess_lock.clone();
            let mp_bg = mp.clone();
            let ttl_bg = ttl_days.clone();
            let notify_bg = notify.clone();

            rt.spawn(async move {
                let res = auth.check_auth().await;
                let _ = slint::invoke_from_event_loop({
                    let weak_ui = weak_inner.clone();
                    let rt_ui = rt_bg.clone();
                    let drive_ui = drive_bg.clone();
                    let db_ui = db_bg.clone();
                    let sess_ui = sess_bg.clone();
                    let mp_ui = mp_bg.clone();
                    let ttl_ui = ttl_bg.clone();
                    let notify_ui = notify_bg.clone();
                    move || {
                        if let Some(win) = weak_ui.upgrade() {
                            win.set_is_busy(false);
                            match res {
                                Ok(report) => {
                                    update_window_from_auth_report(&win, &report);
                                    ensure_fuse_mounted(
                                        &sess_ui,
                                        &mp_ui,
                                        &db_ui,
                                        &drive_ui,
                                        &rt_ui,
                                        cache_limit,
                                        ttl_ui,
                                        notify_ui,
                                    );
                                }
                                Err(e) => {
                                    win.set_login_error(SharedString::from(format!("Erro: {e}")));
                                }
                            }
                        }
                    }
                });

                if auth.has_saved_session() {
                    run_sync_cycle(
                        &weak_inner,
                        &drive_bg,
                        &db_bg,
                        &mp_bg,
                        &paused_bg,
                        &mode_bg,
                        &policy_bg,
                        &notify_bg,
                    )
                    .await;
                }
            });
        });
    }

    // Disconnect account button (Screen 3)
    {
        let weak = window.as_weak();
        let rt = rt_handle.clone();
        let auth = auth.clone();
        let mp = mount_path.clone();
        let sess_lock = fuse_session.clone();
        window.on_disconnect_clicked(move || {
            let Some(win) = weak.upgrade() else { return };
            win.set_is_busy(true);

            let weak_inner = weak.clone();
            let auth = auth.clone();
            let mp = mp.clone();
            let sess_bg = sess_lock.clone();
            rt.spawn(async move {
                unmount_session(&sess_bg, &mp);
                let res = auth.disconnect().await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(win) = weak_inner.upgrade() {
                        win.set_is_busy(false);
                        match res {
                            Ok(()) => {
                                win.set_account_email(SharedString::from(""));
                                win.set_account_initial(SharedString::from("G"));
                                win.set_login_error(SharedString::from(""));
                                win.set_current_page(0);
                            }
                            Err(e) => {
                                win.set_sync_status(SharedString::from(format!(
                                    "Erro ao desconectar: {e}"
                                )));
                            }
                        }
                    }
                });
            });
        });
    }

    // Open mounted folder
    {
        let mp = mount_path.clone();
        window.on_open_folder_clicked(move || {
            let _ = std::fs::create_dir_all(&mp);
            if let Err(e) = open::that(&mp) {
                tracing::warn!("Falha ao abrir pasta {}: {e}", mp.display());
            }
        });
    }

    // Open recent activity item
    {
        let mp = mount_path.clone();
        window.on_open_activity_item(move |rel_path| {
            let full = mp.join(rel_path.as_str());
            if let Err(e) = open::that(&full) {
                tracing::warn!("Falha ao abrir arquivo {}: {e}", full.display());
            }
        });
    }

    // Pause / Resume sync
    {
        let weak = window.as_weak();
        let paused_flag = sync_paused.clone();
        window.on_toggle_pause_sync(move || {
            let now_paused = !paused_flag.load(Ordering::SeqCst);
            paused_flag.store(now_paused, Ordering::SeqCst);
            if let Some(win) = weak.upgrade() {
                win.set_sync_paused(now_paused);
                win.set_sync_status(SharedString::from(if now_paused {
                    "Sincronização pausada"
                } else {
                    "Tudo atualizado"
                }));
            }
        });
    }

    // Sync mode radio-card selection
    {
        let mode_flag = sync_mode.clone();
        window.on_set_sync_mode(move |mode| {
            mode_flag.store(mode, Ordering::SeqCst);
            tracing::info!(
                "Modo de sincronização alterado para: {}",
                if mode == 0 {
                    "Streaming (sob demanda)"
                } else {
                    "Espelhar (offline)"
                }
            );
        });
    }

    // Offline TTL selection (1, 7, 30 days or 0 = Always)
    {
        let ttl_flag = offline_ttl_days.clone();
        let mut cfg_mut = config.clone();
        window.on_set_offline_ttl(move |days| {
            let d = days.max(0) as u32;
            ttl_flag.store(d, Ordering::SeqCst);
            cfg_mut.offline_ttl_days = d;
            if let Err(e) = cfg_mut.save() {
                tracing::warn!("Falha ao salvar config.toml: {e}");
            }
        });
    }

    // Clear local cache (dados + miniaturas)
    {
        let weak = window.as_weak();
        let db_cache = db.clone();
        window.on_clear_cache_clicked(move || {
            if let Err(e) = desktop::clear_files_cache() {
                tracing::warn!("Falha ao limpar cache de dados: {e}");
            }
            if let Err(e) = desktop::clear_thumbnails_cache() {
                tracing::warn!("Falha ao limpar cache de miniaturas: {e}");
            }
            if let Ok(nodes) = db_cache.evictable_cached_nodes() {
                for n in nodes {
                    let _ = db_cache.mark_evicted(n.inode);
                }
            }
            if let Some(win) = weak.upgrade() {
                refresh_recent_items(&win, &db_cache);
            }
        });
    }

    // Language selection (persists to config.toml and updates UI immediately)
    {
        let weak = window.as_weak();
        let mut cfg_lang = config.clone();
        window.on_set_language(move |idx| {
            let lang = Language::ALL
                .get(idx.max(0) as usize)
                .copied()
                .unwrap_or(Language::En);
            cfg_lang.language = Some(lang.code().to_string());
            if let Err(e) = cfg_lang.save() {
                tracing::warn!("Falha ao salvar idioma em config.toml: {e}");
            }
            if let Some(win) = weak.upgrade() {
                apply_language(&win, lang);
            }
        });
    }

    // Conflict policy selection
    {
        let policy_flag = conflict_policy.clone();
        let mut cfg_pol = config.clone();
        window.on_set_conflict_policy(move |idx| {
            let policy = ConflictPolicy::from_index(idx);
            policy_flag.store(policy.to_index() as u8, Ordering::SeqCst);
            cfg_pol.conflict_policy = policy;
            if let Err(e) = cfg_pol.save() {
                tracing::warn!("Falha ao salvar conflict_policy em config.toml: {e}");
            }
        });
    }

    // Duplicate Finder: scan SQLite (zero network downloads)
    {
        let weak = window.as_weak();
        let db_dup = db.clone();
        window.on_open_duplicates_clicked(move || {
            if let Some(win) = weak.upgrade() {
                load_duplicates_into_ui(&win, &db_dup);
            }
        });
    }

    // Duplicate Finder: toggle keep checkbox for a row
    {
        let weak = window.as_weak();
        window.on_toggle_duplicate_keep(move |idx| {
            let Some(win) = weak.upgrade() else { return };
            let model = win.get_duplicate_rows();
            let mut rows: Vec<DuplicateRow> = (0..model.row_count())
                .filter_map(|i| model.row_data(i))
                .collect();
            if let Some(row) = rows.get_mut(idx.max(0) as usize) {
                row.keep = !row.keep;
            }
            win.set_duplicate_rows(ModelRc::new(VecModel::from(rows)));
            win.set_duplicates_status(SharedString::from(""));
        });
    }

    // Duplicate Finder: 1-click preset (0 = newest, 1 = oldest, 2 = shortest path)
    {
        let weak = window.as_weak();
        let db_dup = db.clone();
        window.on_select_duplicate_preset(move |preset| {
            let Some(win) = weak.upgrade() else { return };
            let Ok(groups) = db_dup.find_duplicates(50) else {
                return;
            };
            let mut rows = Vec::new();
            for g in &groups {
                let winner_idx = match preset {
                    0 => g
                        .entries
                        .iter()
                        .enumerate()
                        .max_by_key(|(_, e)| e.mtime_secs)
                        .map(|(i, _)| i)
                        .unwrap_or(0),
                    1 => g
                        .entries
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, e)| e.mtime_secs)
                        .map(|(i, _)| i)
                        .unwrap_or(0),
                    _ => g
                        .entries
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, e)| e.rel_path.len())
                        .map(|(i, _)| i)
                        .unwrap_or(0),
                };

                for (idx, e) in g.entries.iter().enumerate() {
                    let header = if idx == 0 {
                        format!(
                            "{} • {} ({} cópias)",
                            e.name,
                            desktop::format_bytes(g.size),
                            g.entries.len()
                        )
                    } else {
                        String::new()
                    };
                    rows.push(DuplicateRow {
                        group_id: SharedString::from(&g.md5_checksum),
                        group_header: SharedString::from(header),
                        inode: e.inode as i32,
                        drive_id: SharedString::from(&e.drive_id),
                        rel_path: SharedString::from(&e.rel_path),
                        mtime_label: SharedString::from(format_unix_date(e.mtime_secs)),
                        keep: idx == winner_idx,
                    });
                }
            }
            win.set_duplicate_rows(ModelRc::new(VecModel::from(rows)));
            win.set_duplicates_status(SharedString::from(""));
        });
    }

    // Duplicate Finder: move unchecked copies to Google Drive Trash (safety-checked)
    {
        let weak = window.as_weak();
        let rt = rt_handle.clone();
        let drive_dup = drive.clone();
        let db_dup = db.clone();
        window.on_trash_unselected_duplicates(move || {
            let Some(win) = weak.upgrade() else { return };
            let model = win.get_duplicate_rows();
            let rows: Vec<DuplicateRow> = (0..model.row_count())
                .filter_map(|i| model.row_data(i))
                .collect();

            // Safety check: every group must keep at least 1 copy!
            let mut group_keeps: HashMap<String, usize> = HashMap::new();
            for r in &rows {
                let entry = group_keeps.entry(r.group_id.to_string()).or_insert(0);
                if r.keep {
                    *entry += 1;
                }
            }
            if group_keeps.values().any(|&kept| kept == 0) {
                win.set_duplicates_status(SharedString::from(
                    "Bloqueado por segurança: mantenha pelo menos 1 cópia marcada em cada grupo.",
                ));
                return;
            }

            let to_trash: Vec<(u64, String)> = rows
                .into_iter()
                .filter(|r| !r.keep)
                .map(|r| (r.inode as u64, r.drive_id.to_string()))
                .collect();

            if to_trash.is_empty() {
                win.set_duplicates_status(SharedString::from(
                    "Nenhuma cópia desmarcada para enviar à lixeira.",
                ));
                return;
            }

            win.set_is_busy(true);
            win.set_duplicates_status(SharedString::from(format!(
                "Movendo {} arquivo(s) para a Lixeira...",
                to_trash.len()
            )));

            let weak_inner = weak.clone();
            let drive_bg = drive_dup.clone();
            let db_bg = db_dup.clone();
            rt.spawn(async move {
                let mut trashed_count = 0usize;
                for (ino, drive_id) in to_trash {
                    if drive_bg.trash_remote(&drive_id).await.is_ok() {
                        let _ = db_bg.trash_node(ino);
                        trashed_count += 1;
                    }
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(win) = weak_inner.upgrade() {
                        win.set_is_busy(false);
                        load_duplicates_into_ui(&win, &db_bg);
                        win.set_duplicates_status(SharedString::from(format!(
                            "{trashed_count} cópia(s) movida(s) para a Lixeira do Google Drive."
                        )));
                    }
                });
            });
        });
    }

    // Autostart toggle (~/.config/autostart/rdrive.desktop)
    window.on_toggle_autostart(move |enabled| {
        if let Err(e) = desktop::set_autostart(enabled) {
            tracing::warn!("Falha ao alterar autostart: {e}");
        }
    });

    window.show()?;
    slint::run_event_loop_until_quit()?;

    unmount_session(&fuse_session, &mount_path);
    Ok(())
}

pub async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

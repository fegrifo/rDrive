mod api;
mod auth;
mod common;
mod config;
mod db;
mod desktop;
mod fs;
mod i18n;
mod thumbnails;
mod ui;

use anyhow::Result;
use api::DriveClient;
use auth::AuthManager;
use clap::Parser;
use config::AppConfig;
use db::MetadataDb;
use std::path::PathBuf;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "rdrive",
    version,
    about = "rDrive — Sua nuvem sob demanda, montada direto no explorador de arquivos do Linux. Feito em Rust."
)]
struct Cli {
    /// Verifica a autenticação OAuth2 PKCE e testa o acesso à Google Drive API v3
    #[arg(long)]
    check_auth: bool,

    /// Sincroniza metadados do Google Drive para o SQLite local e exibe estatísticas
    #[arg(long)]
    sync_now: bool,

    /// Executa sem abrir a janela gráfica Slint (ideal para systemd --user)
    #[arg(long)]
    headless: bool,

    /// Diretório de montagem FUSE (padrão: ~/GoogleDrive)
    #[arg(long, value_name = "DIR")]
    mount_point: Option<PathBuf>,

    /// Remove o refresh_token e o e-mail salvos no keyring (permite trocar de conta)
    #[arg(long)]
    logout: bool,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let mut cfg = AppConfig::load()?;
    if let Some(mp) = cli.mount_point {
        cfg.mount_point = mp;
    }

    if cli.logout {
        auth::oauth_pkce::clear_credentials()?;
        println!("Credenciais OAuth2 (refresh_token e e-mail) removidas do keyring.");
        if !cli.check_auth {
            return Ok(());
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let auth = Arc::new(AuthManager::new(cfg.clone()));

    if cli.check_auth {
        return rt.block_on(run_check_auth(&auth));
    }

    let db = MetadataDb::open(&AppConfig::db_path())?;
    let drive = DriveClient::new(auth.clone());

    if cli.sync_now {
        return rt.block_on(async {
            println!("Sincronizando metadados com a Google Drive API v3...");
            let stats = drive.sync_metadata(&db).await?;
            println!(
                "Modo:     {}",
                if stats.was_initial {
                    "Sincronização inicial (files.list)"
                } else {
                    "Sincronização incremental (changes.list)"
                }
            );
            println!("Atualizados/inseridos: {}", stats.upserted);
            println!("Removidos/lixeira:     {}", stats.removed);
            println!(
                "Total no SQLite:       {} arquivos, {} pastas",
                stats.total_files, stats.total_dirs
            );
            println!("Banco SQLite:          {}", AppConfig::db_path().display());
            Ok(())
        });
    }

    if cli.headless {
        tracing::info!(
            "Modo --headless ativo (mount_point={}). Autenticando e montando FUSE...",
            cfg.mount_point.display()
        );
        return rt.block_on(async {
            let (_, email, ttl) = auth.get_access_token().await?;
            tracing::info!(
                "Autenticado como {} (token válido por {}s).",
                email.as_deref().unwrap_or("conta Google"),
                ttl
            );

            let ttl_days = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(
                cfg.offline_ttl_days,
            ));
            let session = fs::mount_fuse(
                &cfg.mount_point,
                db.clone(),
                drive.clone(),
                rt.handle().clone(),
                cfg.cache_limit_bytes,
                ttl_days,
                None,
            )?;

            let paused = std::sync::atomic::AtomicBool::new(false);
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));

            loop {
                tokio::select! {
                    _ = ui::wait_for_shutdown_signal() => {
                        tracing::info!("Encerrando modo --headless e desmontando FUSE...");
                        break;
                    }
                    _ = interval.tick() => {
                        match drive.sync_metadata(&db).await {
                            Ok(stats) => {
                                tracing::info!(
                                    "Sync concluído ({} arquivos, {} pastas).",
                                    stats.total_files,
                                    stats.total_dirs
                                );
                                thumbnails::process_pending_thumbnails(
                                    &db,
                                    &drive,
                                    &cfg.mount_point,
                                    &paused,
                                    30,
                                ).await;
                                fs::process_pending_uploads(
                                    &db,
                                    &drive,
                                    &AppConfig::files_cache_dir(),
                                    &paused,
                                    cfg.conflict_policy,
                                    None,
                                )
                                .await;
                            }
                            Err(e) => tracing::warn!("Erro no sync em background: {e}"),
                        }
                    }
                }
            }

            drop(session);
            ui::unmount_fuse_safely(&cfg.mount_point);
            Ok(())
        });
    }

    // Slint UI runs on main thread; Tokio runtime stays active for async callbacks
    ui::run_ui(rt.handle().clone(), auth, db, drive, cfg)
}

async fn run_check_auth(auth: &AuthManager) -> Result<()> {
    println!("Verificando autenticação do Google Drive (OAuth2 PKCE + Keyring)...\n");

    let report = auth.check_auth().await?;

    println!("Access Token: {}", report.access_token_preview);
    println!("Expira em:    {}s", report.expires_in_secs);
    println!(
        "Drive API v3: {}",
        if report.drive_api_ok {
            "OK (acesso validado)"
        } else {
            "FALHOU"
        }
    );

    if let Some(email) = &report.drive_user_email {
        let name = report.drive_user_name.as_deref().unwrap_or("");
        if name.is_empty() {
            println!("Usuário:      {email}");
        } else {
            println!("Usuário:      {name} <{email}>");
        }
    }

    if !report.notes.is_empty() {
        println!("\nObservações:");
        for note in &report.notes {
            println!("  - {note}");
        }
    }

    if !report.drive_api_ok {
        anyhow::bail!("Token obtido, mas a validação na Google Drive API v3 falhou.");
    }

    Ok(())
}

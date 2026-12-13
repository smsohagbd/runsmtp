use std::{path::Path, sync::Arc, time::Duration};

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use resend_relay::{admin, auth, config::Config, db, scheduler, settings, smtp, AppState};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    match args.first().map(String::as_str) {
        Some("hash-password") => {
            let Some(password) = args.get(1) else {
                bail!("usage: resend-relay hash-password <password>");
            };
            println!("{}", auth::hash_password(password)?);
            Ok(())
        }
        Some("gen-key") => {
            let mut key = [0u8; 32];
            use aes_gcm::aead::rand_core::RngCore;
            use aes_gcm::aead::OsRng;
            OsRng.fill_bytes(&mut key);
            println!("{}", B64.encode(key));
            Ok(())
        }
        Some("demo") => resend_relay::demo::run().await,
        Some("help" | "-h" | "--help") => {
            println!(
                "resend-relay\n\nusage:\n  resend-relay [--config <path>]   run the relay\n  resend-relay demo                one-email end-to-end test with mock Stalwart + Resend\n  resend-relay hash-password <password>\n  resend-relay gen-key"
            );
            Ok(())
        }
        _ => serve(args).await,
    }
}

async fn serve(args: Vec<String>) -> Result<()> {
    let path = match args.as_slice() {
        [flag, value] if flag == "--config" => value.clone(),
        [] => std::env::var("CONFIG_PATH").unwrap_or_else(|_| "config.toml".to_string()),
        _ => bail!("usage: resend-relay [--config <path>]"),
    };

    let cfg = Config::load(Path::new(&path))?;

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("resend_relay={level}", level = cfg.log.level)));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    tracing::info!(config = %path, db = %cfg.db.path, "starting resend relay");

    let pool = db::connect(Path::new(&cfg.db.path)).await?;
    scheduler::recover(&pool).await?;

    let enc_key = cfg.load_key()?;
    settings::seed(&pool, &cfg, &enc_key).await?;
    auth::ensure_default_admin(&pool).await?;
    tracing::info!(
        username = auth::DEFAULT_ADMIN_USERNAME,
        "fixed admin login ready"
    );

    if cfg.verifier.url.trim().is_empty() {
        tracing::info!(
            "verifier has no URL yet; set it in the dashboard at http://{}",
            cfg.admin.bind
        );
    }
    if cfg.resend.webhook_secret.trim().is_empty() {
        tracing::warn!(
            "Resend webhook secret is not set; /webhooks/resend accepts unsigned events"
        );
    }

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("resend-relay/0.1")
        .build()
        .context("building shared http client")?;

    let state = Arc::new(AppState {
        pool,
        cfg: Arc::new(cfg),
        http,
        enc_key,
        tick_lock: tokio::sync::Mutex::new(()),
    });

    let smtp_state = state.clone();
    tokio::spawn(async move {
        if let Err(error) = smtp::serve(smtp_state).await {
            tracing::error!(error = %error, "smtp server stopped");
        }
    });

    let scheduler_state = state.clone();
    tokio::spawn(async move {
        scheduler::run(scheduler_state).await;
    });

    let retention_state = state.clone();
    tokio::spawn(async move {
        resend_relay::retention::run(retention_state).await;
    });

    let tracking_state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        match resend_relay::tracking::sync_recent(&tracking_state, 200).await {
            Ok((batches, events)) if batches > 0 => {
                tracing::info!(batches, events, "backfilled tracking from Resend")
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(error = %error, "tracking backfill failed"),
        }
    });

    admin::serve(state).await?;
    Ok(())
}

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use gra::bot::{self, Bot};
use gra::config::{Cli, Command, Config};
use gra::db::Db;
use gra::ig::{Credentials, IgSession, read_cookies};
use gra::{poller, tg};
use std::path::Path;
use std::sync::Arc;
use tracing::{error, info, warn};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{Builder as RollingBuilder, Rotation};
use tracing_subscriber::EnvFilter;

/// Rotated log files kept on disk.
const MAX_LOG_FILES: usize = 7;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load(&cli)?;
    let _log_guard = init_tracing(&cfg)?;
    match cli.command {
        Some(Command::Doctor {
            cookies,
            username,
            user_agent,
        }) => doctor(&cfg, &cookies, username.as_deref(), user_agent).await,
        Some(Command::CheckAll { due_only }) => check_all(cfg, due_only).await,
        None => serve(cfg).await,
    }
}

/// `gra check-all`: check all active (or due) accounts once and exit.
async fn check_all(cfg: Config, due_only: bool) -> Result<()> {
    let cfg = Arc::new(cfg);
    let db = Db::open(&cfg.db_path)?;
    db.sync_global_cookie_sets(&cfg.cookie_sets).await?;
    let tg = Arc::new(tg::Tg::new(&cfg.bot_token, &cfg.tg_base_url)?);
    poller::run_once(db, tg, cfg, due_only).await
}

/// Run the daemon: bot listener + poller until a shutdown signal.
async fn serve(cfg: Config) -> Result<()> {
    let cfg = Arc::new(cfg);
    let db = Db::open(&cfg.db_path)?;
    db.sync_global_cookie_sets(&cfg.cookie_sets).await?;
    info!("database ready at {}", cfg.db_path);

    let tg = Arc::new(tg::Tg::new(&cfg.bot_token, &cfg.tg_base_url)?);
    let me = tg.get_me().await.context("connecting to Telegram")?;
    info!(
        "connected as @{} ({})",
        me.username.as_deref().unwrap_or("?"),
        me.id
    );
    if let Err(e) = tg.delete_webhook().await {
        warn!("deleteWebhook failed (long polling may not work): {e:#}");
    }
    let commands: Vec<_> = bot::COMMANDS
        .iter()
        .map(|&(command, description)| tg::BotCommand {
            command,
            description,
        })
        .collect();
    if let Err(e) = tg.set_my_commands(&commands).await {
        warn!("setMyCommands failed: {e:#}");
    }

    let bot = Arc::new(Bot::new(db.clone(), tg.clone(), cfg.clone()));
    let mut poller = tokio::spawn(poller::run(db, tg, cfg));
    let mut listener = tokio::spawn(bot.run());
    let outcome = tokio::select! {
        signal = shutdown_signal() => {
            info!("{signal} received, shutting down");
            Ok(())
        }
        res = &mut poller => Err(anyhow!("poller stopped unexpectedly: {res:?}")),
        res = &mut listener => Err(anyhow!("bot listener stopped unexpectedly: {res:?}")),
    };
    poller.abort();
    listener.abort();
    outcome.inspect_err(|e| error!("{e:#}"))
}

#[cfg(unix)]
async fn shutdown_signal() -> &'static str {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            warn!("SIGTERM handler unavailable: {e}");
            let _ = tokio::signal::ctrl_c().await;
            return "SIGINT";
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "SIGINT",
        _ = term.recv() => "SIGTERM",
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() -> &'static str {
    let _ = tokio::signal::ctrl_c().await;
    "Ctrl-C"
}

/// Log to stderr, or to a daily-rotated file. Keep the guard alive until exit.
fn init_tracing(cfg: &Config) -> Result<Option<WorkerGuard>> {
    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(&cfg.log_level))
        .with_context(|| format!("invalid log_level {:?}", cfg.log_level))?;
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact();
    let Some(path) = &cfg.log_file else {
        builder.init();
        return Ok(None);
    };
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let prefix = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("log_file must name a file")?;
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating log directory {}", dir.display()))?;
    let appender = RollingBuilder::new()
        .rotation(Rotation::DAILY)
        .max_log_files(MAX_LOG_FILES)
        .filename_prefix(prefix)
        .build(dir)
        .with_context(|| format!("opening log file {}", path.display()))?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    builder.with_ansi(false).with_writer(writer).init();
    Ok(Some(guard))
}

/// `gra doctor`: verify cookies and/or fetch a profile.
async fn doctor(
    cfg: &Config,
    cookies: &str,
    username: Option<&str>,
    user_agent: Option<String>,
) -> Result<()> {
    let creds = Credentials {
        cookies: read_cookies(cookies)?,
        ua: user_agent.unwrap_or_default(),
    };
    println!(
        "cookies parsed: {} fields",
        creds.cookies.split("; ").count()
    );
    let session = IgSession::new(cfg, &creds)?;
    let mut ok = true;

    let identity = creds.identity();
    match (&identity.user_id, identity.has_session) {
        (Some(id), true) => match session.following(id, 1).await {
            Ok(_) => println!("✅ authenticated as Instagram id {id}"),
            Err(e) => {
                println!("❌ login test failed: {e:#}");
                ok = false;
            }
        },
        (Some(_), false) => println!("⚠️  cookies have ds_user_id but no sessionid"),
        (None, _) => println!("⚠️  cookies have no ds_user_id (anonymous use only)"),
    }

    if let Some(u) = username {
        match session.profile(u).await {
            Ok(p) => println!(
                "✅ {} — {} — {} followers, {} following, {} posts{}",
                p.username,
                p.full_name.unwrap_or_default(),
                p.followers,
                p.following,
                p.posts,
                if p.is_private { " (private)" } else { "" }
            ),
            Err(e) => {
                println!("❌ profile fetch failed: {e:#}");
                ok = false;
            }
        }
    }

    if !ok {
        bail!("doctor found problems");
    }
    Ok(())
}

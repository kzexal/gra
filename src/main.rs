use anyhow::Result;
use clap::Parser;
use gra::config::{Cli, Cmd, Config, GlobalCmd};
use gra::db::Db;
use gra::{bot, fmt, ig, poller, state, tg};
use std::sync::Arc;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load(&cli)?;

    let _log_guard = init_tracing(&cfg.log_level, &cfg.log_file)?;
    match &cli.cmd {
        Some(Cmd::Doctor {
            cookies,
            username,
            user_agent,
        }) => return doctor(cookies, username.as_deref(), user_agent.as_deref(), &cfg).await,
        Some(Cmd::Global(action)) => return global_cmd(action, &cfg).await,
        None => {}
    }

    let db = Db::open(&cfg.db_path)?;
    db.migrate()?;
    db.migrate_legacy_user_cookies().await?;
    db.dedupe_cookie_sets().await?;
    db.seed_global_cookie_sets(&cfg.cookie_sets).await?;
    db.seed_global_accounts(&cfg.global_accounts).await?;
    info!("database ready at {}", cfg.db_path);

    let tg = Arc::new(tg::Tg::new(&cfg.bot_token, &cfg.tg_base_url)?);
    let me = tg.get_me().await?;
    info!(
        "connected as @{} ({})",
        me.username.as_deref().unwrap_or("?"),
        me.id
    );
    if let Err(e) = tg.delete_webhook().await {
        error!("deleteWebhook failed (continuing with long polling): {e:#}");
    }
    let commands = [
        ("start", "Main menu"),
        ("accounts", "Your tracked accounts"),
        ("add", "Track a new account"),
        ("remove", "Stop tracking an account"),
        ("stats", "Follower & post statistics"),
        ("settings", "Per-account settings"),
        ("cookies", "Manage your Instagram cookies"),
        ("defaults", "Defaults for new accounts"),
        ("whoami", "Your configuration"),
        ("help", "Help"),
    ];
    let commands: Vec<tg::BotCommand> = commands
        .iter()
        .map(|(c, d)| tg::BotCommand {
            command: c.to_string(),
            description: d.to_string(),
        })
        .collect();
    if let Err(e) = tg.set_my_commands(&commands).await {
        error!("setMyCommands failed: {e:#}");
    }

    let st = Arc::new(state::State::default());
    let cfg2 = cfg.clone();
    let db2 = db.clone();
    let tg2 = tg.clone();
    let poller_task = tokio::spawn(async move { poller::run(db2, tg2, cfg2).await });
    let listener_task = tokio::spawn(async move { bot::run_listener(db, tg, cfg, st).await });

    tokio::select! {
        _ = tokio::signal::ctrl_c() => info!("SIGINT received, shutting down"),
        _ = async {
            let mut sig = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("install SIGTERM handler");
            sig.recv().await;
        } => info!("SIGTERM received, shutting down"),
        r = poller_task => error!("poller exited unexpectedly: {r:?}"),
        r = listener_task => error!("listener exited unexpectedly: {r:?}"),
    }
    Ok(())
}

/// Returns a guard that must be kept alive while the process runs.
fn init_tracing(
    level: &str,
    log_file: &str,
) -> Result<Option<tracing_appender::non_blocking::WorkerGuard>> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    let mk = || {
        tracing_subscriber::fmt()
            .with_env_filter(filter.clone())
            .with_target(false)
            .compact()
    };
    if log_file.is_empty() {
        mk().init();
        Ok(None)
    } else {
        // Rotate daily, keep 7 files — long-running daemons need bounded logs.
        // `log_file` is a file path; the appender wants (directory, prefix).
        let path = std::path::Path::new(log_file);
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        std::fs::create_dir_all(dir)
            .map_err(|e| anyhow::anyhow!("creating log dir {}: {e}", dir.display()))?;
        let prefix = path.file_name().and_then(|n| n.to_str()).unwrap_or("gra");
        let appender = tracing_appender::rolling::Builder::new()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .max_log_files(7)
            .filename_prefix(prefix)
            .build(dir)
            .map_err(|e| anyhow::anyhow!("opening log file {log_file}: {e}"))?;
        let (non_blocking, guard) = tracing_appender::non_blocking(appender);
        mk().with_writer(non_blocking).init();
        Ok(Some(guard))
    }
}

/// `gra global add|list` — server-owner catalog, managed outside the bot.
async fn global_cmd(action: &GlobalCmd, cfg: &Config) -> Result<()> {
    let db = Db::open(&cfg.db_path)?;
    db.migrate()?;
    match action {
        GlobalCmd::Add {
            username,
            interval_secs,
        } => {
            let username = username.trim().trim_start_matches('@').to_lowercase();
            let ga = gra::config::GlobalAccount {
                username: username.clone(),
                interval_secs: interval_secs.unwrap_or(1800),
            };
            if ga.interval_secs < 60 {
                anyhow::bail!("interval_secs must be >= 60");
            }
            db.seed_global_accounts(std::slice::from_ref(&ga)).await?;
            println!(
                "✅ global account @{username} registered (interval {}s)",
                ga.interval_secs
            );
            // fetch profile so the catalog row is informative
            let session = ig::IgSession::new(instagram::UA_DEFAULT.to_string(), String::new(), cfg);
            match session.account_info(&username).await {
                Ok(info) => {
                    db.update_global_account_meta(&username, &info).await?;
                    println!(
                        "   @{} — {} followers · {} following · {} posts",
                        info.username, info.followers, info.following, info.posts
                    );
                }
                Err(e) => println!("   ⚠️ could not fetch profile: {e}"),
            }
        }
        GlobalCmd::List => {
            let accounts = db.list_global_accounts().await?;
            if accounts.is_empty() {
                println!("global catalog is empty");
            }
            for a in &accounts {
                println!(
                    "@{:<30} {} followers · interval {}s · created {}",
                    a.username,
                    a.followers
                        .map(|f| f.to_string())
                        .unwrap_or_else(|| "?".into()),
                    a.poll_interval_secs,
                    fmt::dt(a.created_at)
                );
            }
        }
    }
    Ok(())
}

/// `gra doctor` — quick connectivity check for cookies / an account.
async fn doctor(
    cookies: &str,
    username: Option<&str>,
    user_agent: Option<&str>,
    cfg: &Config,
) -> Result<()> {
    let normalized = ig::parse_cookies_input(cookies)?;
    println!("cookies parsed: {} fields", normalized.split(';').count());
    let ua = user_agent.unwrap_or(instagram::UA_DEFAULT).to_string();
    let session = ig::IgSession::new(ua, normalized, cfg);
    let (ds_id, has_session) = ig::cookie_account(&session.cookies);
    let mut ok = true;
    if let Some(id) = &ds_id {
        if has_session {
            match session.following_list(id, 1).await {
                Ok(list) => {
                    println!(
                        "✅ authenticated as Instagram id {id} (following: {})",
                        list.len()
                    )
                }
                Err(e) => {
                    println!("⚠️  login test failed: {e}");
                    ok = false;
                }
            }
        } else {
            println!("⚠️  cookies have ds_user_id but no sessionid");
        }
    }
    if let Some(u) = username {
        match session.account_info(u).await {
            Ok(info) => {
                println!(
                    "✅ @{} — {} — {} followers, {} following, {} posts{}",
                    info.username,
                    info.full_name.unwrap_or_default(),
                    info.followers,
                    info.following,
                    info.posts,
                    if info.is_private { " (private)" } else { "" }
                );
            }
            Err(e) => {
                println!("❌ profile fetch failed: {e}");
                ok = false;
            }
        }
    }
    if !ok {
        std::process::exit(1);
    }
    Ok(())
}

use anyhow::{Context, Result, bail};
use clap::Parser;
use serde::Deserialize;
use std::path::PathBuf;

/// Poll interval presets offered in the bot (seconds -> label).
pub const INTERVALS: [(i64, &str); 9] = [
    (300, "5m"),
    (600, "10m"),
    (900, "15m"),
    (1800, "30m"),
    (3600, "1h"),
    (7200, "2h"),
    (21600, "6h"),
    (43200, "12h"),
    (86400, "1d"),
];

#[derive(Parser, Clone, Debug)]
#[command(
    name = "gra",
    version,
    about = "Instagram -> Telegram bridge daemon",
    long_about = "Tracks Instagram accounts, downloads new posts/stories and sends them to your \
                  Telegram chat through a bot. Everything is configurable via config file, \
                  environment variables or CLI flags."
)]
pub struct Cli {
    /// Path to the TOML config file (default: ./gra.toml if present).
    #[arg(long, short = 'c', global = true)]
    pub config: Option<PathBuf>,
    /// Telegram bot token (overrides config file / GRA_BOT_TOKEN).
    #[arg(long, global = true)]
    pub bot_token: Option<String>,
    /// SQLite database path or URI (overrides config / GRA_DB_PATH).
    #[arg(long, global = true)]
    pub db_path: Option<String>,
    /// Scheduler tick in seconds.
    #[arg(long, global = true)]
    pub tick_secs: Option<u64>,
    /// Log level (trace|debug|info|warn|error).
    #[arg(long, global = true)]
    pub log_level: Option<String>,
    /// Comma-separated allowlist of Telegram user ids (empty = everyone).
    #[arg(long, global = true)]
    pub allowed_users: Option<String>,

    /// Admin/utility subcommands.
    #[command(subcommand)]
    pub cmd: Option<Cmd>,
}

#[derive(Parser, Clone, Debug)]
pub enum Cmd {
    /// Quick connectivity check for cookies / an Instagram account.
    Doctor {
        /// Cookies: 'k=v; k2=v2', cookies.txt content, or a cookie table.
        #[arg(long)]
        cookies: String,
        /// Instagram username to fetch (optional).
        #[arg(long)]
        username: Option<String>,
        /// User-Agent string (optional).
        #[arg(long)]
        user_agent: Option<String>,
    },
    /// Manage the server-owner global account catalog (added at startup from
    /// the config or via this CLI; not shown in the bot).
    #[command(subcommand)]
    Global(GlobalCmd),
}

#[derive(Parser, Clone, Debug)]
pub enum GlobalCmd {
    /// Add an account to the global catalog.
    Add {
        /// Instagram username.
        username: String,
        /// Poll interval hint in seconds.
        #[arg(long)]
        interval_secs: Option<i64>,
    },
    /// List the global catalog.
    List,
}

/// Final merged configuration. Every value is configurable.
#[derive(Clone, Debug)]
pub struct Config {
    /// Telegram bot token (required). Env: GRA_BOT_TOKEN
    pub bot_token: String,
    /// SQLite database path or `file:` URI. Env: GRA_DB_PATH
    pub db_path: String,
    /// How often the scheduler wakes up (seconds).
    pub tick_secs: u64,
    /// Delay between Instagram API pages (milliseconds).
    pub ig_delay_ms: u64,
    /// Extra pause between Instagram calls within one account check (seconds).
    pub ig_extra_delay_secs: u64,
    /// HTTP timeout for outbound requests (seconds).
    pub http_timeout_secs: u64,
    /// Max concurrent account checks.
    pub max_concurrent_checks: usize,
    /// Log level for tracing.
    pub log_level: String,
    /// Optional log file (rotated daily). Empty = stderr only.
    pub log_file: String,
    /// Optional allowlist of Telegram user ids (empty = allow everyone).
    pub allowed_user_ids: Vec<i64>,
    /// Default poll interval for new accounts (seconds).
    pub default_interval_secs: i64,
    /// Default: send new posts.
    pub default_send_posts: bool,
    /// Default: send new stories (requires per-user cookies).
    pub default_send_stories: bool,
    /// Default: send videos too (not just images).
    pub default_send_videos: bool,
    /// Default: record follower/following counts on every check.
    pub default_track_followers: bool,
    /// Max media items delivered per account per check.
    pub max_send_per_check: usize,
    /// Max media items per Telegram album (1-10).
    pub media_group_size: usize,
    /// Max users shown from the "my following" list.
    pub max_follow_list: usize,
    /// Telegram API base URL (overridable for tests / local servers).
    pub tg_base_url: String,
    /// Instagram API base URL (overridable for tests).
    pub ig_base_url: String,
    /// Global (server-owner) cookie sets, shared by all users.
    pub cookie_sets: Vec<GlobalCookieSet>,
    /// Global (server-owner) tracked accounts, subscribable by any user.
    pub global_accounts: Vec<GlobalAccount>,
}

/// One shared cookie set defined by the server owner in the config file.
#[derive(Clone, Debug, Deserialize)]
pub struct GlobalCookieSet {
    /// Display name shown in the bot (e.g. "owner").
    pub name: String,
    /// 'k=v; k2=v2', cookies.txt content, or `file:./path.txt`.
    pub cookies: String,
    /// Optional User-Agent; falls back to the default.
    #[serde(default)]
    pub ua: String,
}

/// One globally available account defined by the server owner.
#[derive(Clone, Debug, Deserialize)]
pub struct GlobalAccount {
    /// Instagram username.
    pub username: String,
    /// Poll interval in seconds (default 1800).
    #[serde(default = "default_interval")]
    pub interval_secs: i64,
}

fn default_interval() -> i64 {
    1800
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bot_token: String::new(),
            db_path: "gra.db".into(),
            tick_secs: 15,
            ig_delay_ms: 1200,
            ig_extra_delay_secs: 2,
            http_timeout_secs: 60,
            max_concurrent_checks: 2,
            log_level: "info".into(),
            log_file: String::new(),
            allowed_user_ids: Vec::new(),
            default_interval_secs: 1800,
            default_send_posts: true,
            default_send_stories: true,
            default_send_videos: true,
            default_track_followers: true,
            max_send_per_check: 5,
            media_group_size: 10,
            max_follow_list: 60,
            tg_base_url: "https://api.telegram.org".into(),
            ig_base_url: "https://www.instagram.com".into(),
            cookie_sets: Vec::new(),
            global_accounts: Vec::new(),
        }
    }
}

/// Overlay loaded from the TOML file: `None` = keep current value.
#[derive(Deserialize, Default)]
struct Patch {
    bot_token: Option<String>,
    db_path: Option<String>,
    tick_secs: Option<u64>,
    ig_delay_ms: Option<u64>,
    ig_extra_delay_secs: Option<u64>,
    http_timeout_secs: Option<u64>,
    max_concurrent_checks: Option<usize>,
    log_level: Option<String>,
    log_file: Option<String>,
    allowed_user_ids: Option<Vec<i64>>,
    default_interval_secs: Option<i64>,
    default_send_posts: Option<bool>,
    default_send_stories: Option<bool>,
    default_send_videos: Option<bool>,
    default_track_followers: Option<bool>,
    max_send_per_check: Option<usize>,
    media_group_size: Option<usize>,
    max_follow_list: Option<usize>,
    tg_base_url: Option<String>,
    ig_base_url: Option<String>,
    cookie_sets: Option<Vec<GlobalCookieSet>>,
    global_accounts: Option<Vec<GlobalAccount>>,
}

impl Patch {
    fn apply(self, c: &mut Config) {
        macro_rules! set {
            ($($f:ident),+) => { $( if let Some(v) = self.$f { c.$f = v; } )+ };
        }
        set!(
            bot_token,
            db_path,
            tick_secs,
            ig_delay_ms,
            ig_extra_delay_secs,
            http_timeout_secs,
            max_concurrent_checks,
            log_level,
            log_file,
            allowed_user_ids,
            default_interval_secs,
            default_send_posts,
            default_send_stories,
            default_send_videos,
            default_track_followers,
            max_send_per_check,
            media_group_size,
            max_follow_list,
            tg_base_url,
            ig_base_url
        );
        if let Some(v) = self.cookie_sets {
            c.cookie_sets = v;
        }
        if let Some(v) = self.global_accounts {
            c.global_accounts = v;
        }
    }
}

impl Config {
    /// Merge: built-in defaults <- config file <- environment <- CLI flags.
    pub fn load(cli: &Cli) -> Result<Self> {
        let mut cfg = Config::default();

        let path = cli
            .config
            .clone()
            .or_else(|| std::env::var("GRA_CONFIG").ok().map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("gra.toml"));
        if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("reading config file {}", path.display()))?;
            let patch: Patch = toml::from_str(&raw).context("parsing config file")?;
            patch.apply(&mut cfg);
        }

        if let Ok(v) = std::env::var("GRA_BOT_TOKEN") {
            cfg.bot_token = v;
        }
        if let Ok(v) = std::env::var("GRA_DB_PATH") {
            cfg.db_path = v;
        }
        if let Ok(v) = std::env::var("GRA_TICK_SECS") {
            cfg.tick_secs = v.parse().context("GRA_TICK_SECS must be a number")?;
        }
        if let Ok(v) = std::env::var("GRA_LOG_LEVEL") {
            cfg.log_level = v;
        }
        if let Ok(v) = std::env::var("GRA_ALLOWED_USER_IDS") {
            cfg.allowed_user_ids = v.split(',').filter_map(|s| s.trim().parse().ok()).collect();
        }

        if let Some(v) = &cli.bot_token {
            cfg.bot_token = v.clone();
        }
        if let Some(v) = &cli.db_path {
            cfg.db_path = v.clone();
        }
        if let Some(v) = cli.tick_secs {
            cfg.tick_secs = v;
        }
        if let Some(v) = &cli.log_level {
            cfg.log_level = v.clone();
        }
        if let Some(v) = &cli.allowed_users {
            cfg.allowed_user_ids = v.split(',').filter_map(|s| s.trim().parse().ok()).collect();
        }

        cfg.validate(cli.cmd.is_none())?;
        Ok(cfg)
    }

    fn validate(&self, need_token: bool) -> Result<()> {
        if need_token && self.bot_token.is_empty() {
            bail!(
                "no bot token configured: set bot_token in gra.toml, GRA_BOT_TOKEN, or --bot-token"
            );
        }
        if self.db_path.is_empty() {
            bail!("db_path must not be empty");
        }
        if self.default_interval_secs < 60 {
            bail!("default_interval_secs must be >= 60");
        }
        if self.max_concurrent_checks == 0 {
            bail!("max_concurrent_checks must be >= 1");
        }
        if !(1..=10).contains(&self.media_group_size) {
            bail!("media_group_size must be 1-10");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let c = Config::default();
        assert!(c.default_interval_secs >= 60);
        assert!(c.bot_token.is_empty());
        assert!(c.media_group_size <= 10);
        assert_eq!(c.tg_base_url, "https://api.telegram.org");
    }

    #[test]
    fn toml_overrides_only_present_keys() {
        let raw = r#"
bot_token = "tok"
db_path = "/data/x.db"
tick_secs = 7
allowed_user_ids = [1, 2]
"#;
        let patch: Patch = toml::from_str(raw).unwrap();
        let mut c = Config::default();
        patch.apply(&mut c);
        assert_eq!(c.bot_token, "tok");
        assert_eq!(c.db_path, "/data/x.db");
        assert_eq!(c.tick_secs, 7);
        assert_eq!(c.allowed_user_ids, vec![1, 2]);
        // untouched keys keep defaults
        assert_eq!(c.media_group_size, 10);
        assert_eq!(c.tg_base_url, "https://api.telegram.org");
        assert_eq!(c.default_interval_secs, 1800);
    }

    #[test]
    fn load_rejects_empty_token() {
        let cli = Cli::try_parse_from(["gra", "--config", "/nonexistent"]).unwrap();
        assert!(Config::load(&cli).is_err());
    }

    #[test]
    fn doctor_does_not_need_token() {
        let cli = Cli::try_parse_from([
            "gra",
            "--config",
            "/nonexistent",
            "doctor",
            "--cookies",
            "a=b",
        ])
        .unwrap();
        let cfg = Config::load(&cli).unwrap();
        assert!(cfg.bot_token.is_empty());
    }

    #[test]
    fn intervals_sorted_ascending() {
        let mut prev = 0;
        for (secs, _) in INTERVALS {
            assert!(secs > prev);
            prev = secs;
        }
    }
}

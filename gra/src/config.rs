//! Configuration: built-in defaults ← TOML file ← environment ← CLI flags.

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Config file used when neither `--config` nor `GRA_CONFIG` is given.
pub const DEFAULT_CONFIG_PATH: &str = "gra.toml";

/// Smallest poll interval accepted anywhere (seconds).
pub const MIN_INTERVAL_SECS: i64 = 60;

/// Poll interval presets offered in the bot: `(seconds, label)`.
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

/// Whether `secs` is one of the [`INTERVALS`] presets.
pub fn is_interval_preset(secs: i64) -> bool {
    INTERVALS.iter().any(|(s, _)| *s == secs)
}

#[derive(Parser, Debug)]
#[command(
    name = "gra",
    version,
    about = "Instagram -> Telegram bridge daemon",
    long_about = "Tracks Instagram accounts, downloads new posts and stories and sends them to \
                  Telegram chats through a bot. Settings come from the config file, environment \
                  variables and CLI flags (highest precedence)."
)]
pub struct Cli {
    /// TOML config file [default: ./gra.toml if present].
    #[arg(long, short = 'c', env = "GRA_CONFIG", global = true)]
    pub config: Option<PathBuf>,
    /// Telegram bot token.
    #[arg(long, env = "GRA_BOT_TOKEN", global = true, hide_env_values = true)]
    pub bot_token: Option<String>,
    /// SQLite database path or `file:` URI.
    #[arg(long, env = "GRA_DB_PATH", global = true)]
    pub db_path: Option<String>,
    /// Scheduler tick in seconds.
    #[arg(long, env = "GRA_TICK_SECS", global = true)]
    pub tick_secs: Option<u64>,
    /// Log level or tracing filter (e.g. `info`, `gra=debug`).
    #[arg(long, env = "GRA_LOG_LEVEL", global = true)]
    pub log_level: Option<String>,
    /// Log file (rotated daily); empty logs to stderr only.
    #[arg(long, env = "GRA_LOG_FILE", global = true)]
    pub log_file: Option<PathBuf>,
    /// Comma-separated allowlist of Telegram user ids (empty = everyone).
    #[arg(
        long,
        env = "GRA_ALLOWED_USER_IDS",
        global = true,
        value_delimiter = ','
    )]
    pub allowed_users: Option<Vec<i64>>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Check cookies and/or fetch an Instagram profile, then exit.
    Doctor {
        /// Cookies: `k=v; k2=v2`, cookies.txt content, a cookie table, or `file:<path>`.
        #[arg(long)]
        cookies: String,
        /// Instagram username to fetch.
        #[arg(long)]
        username: Option<String>,
        /// Browser User-Agent the cookies belong to.
        #[arg(long)]
        user_agent: Option<String>,
    },
    /// Check all active accounts once, deliver new posts/stories, then exit.
    CheckAll {
        /// Only check accounts whose poll interval has elapsed.
        #[arg(long)]
        due_only: bool,
    },
}

/// Final merged configuration.
///
/// Deliberately not `Debug`: it holds the bot token and global cookies.
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Telegram bot token (required to run the daemon).
    pub bot_token: String,
    /// SQLite database path or `file:` URI.
    pub db_path: String,
    /// How often the scheduler looks for due accounts (seconds).
    pub tick_secs: u64,
    /// Delay between paginated Instagram requests (milliseconds).
    pub ig_delay_ms: u64,
    /// Timeout for outbound HTTP requests (seconds).
    pub http_timeout_secs: u64,
    /// Maximum number of accounts checked in parallel.
    pub max_concurrent_checks: usize,
    /// Tracing filter, e.g. `info` or `gra=debug,warn`.
    pub log_level: String,
    /// Log file rotated daily (7 kept); `None` logs to stderr.
    pub log_file: Option<PathBuf>,
    /// Telegram user ids allowed to use the bot; empty allows everyone.
    pub allowed_user_ids: Vec<i64>,
    /// Defaults for new users (they can change their own in `/defaults`).
    pub default_interval_secs: i64,
    pub default_send_posts: bool,
    pub default_send_stories: bool,
    pub default_send_videos: bool,
    pub default_track_stats: bool,
    /// Max posts delivered per account per check; the rest follow next check.
    pub max_send_per_check: usize,
    /// Max items per Telegram album (2-10).
    pub media_group_size: usize,
    /// Max entries loaded from a user's "following" list.
    pub max_follow_list: usize,
    /// Telegram Bot API base URL (overridable for tests / local Bot API server).
    pub tg_base_url: String,
    /// Instagram base URL (overridable for tests).
    pub ig_base_url: String,
    /// Server-owner cookie sets shared with every user as a fallback.
    pub cookie_sets: Vec<GlobalCookieSet>,
}

/// A shared cookie set defined by the server owner.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalCookieSet {
    /// Display name shown in the bot (unique among global sets).
    pub name: String,
    /// `k=v; k2=v2`, cookies.txt content, a cookie table, or `file:<path>`.
    pub cookies: String,
    /// Browser User-Agent; empty uses the built-in default.
    #[serde(default)]
    pub ua: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bot_token: String::new(),
            db_path: "gra.db".into(),
            tick_secs: 15,
            ig_delay_ms: 1200,
            http_timeout_secs: 60,
            max_concurrent_checks: 2,
            log_level: "info".into(),
            log_file: None,
            allowed_user_ids: Vec::new(),
            default_interval_secs: 1800,
            default_send_posts: true,
            default_send_stories: true,
            default_send_videos: true,
            default_track_stats: true,
            max_send_per_check: 5,
            media_group_size: 10,
            max_follow_list: 60,
            tg_base_url: "https://api.telegram.org".into(),
            ig_base_url: "https://www.instagram.com".into(),
            cookie_sets: Vec::new(),
        }
    }
}

impl Config {
    /// Load the config file (if any), apply environment/CLI overrides and validate.
    pub fn load(cli: &Cli) -> Result<Self> {
        let mut cfg = match &cli.config {
            Some(path) => Self::from_file(path)?,
            None if Path::new(DEFAULT_CONFIG_PATH).exists() => {
                Self::from_file(Path::new(DEFAULT_CONFIG_PATH))?
            }
            None => Self::default(),
        };
        cfg.apply_overrides(cli);
        cfg.validate(cli.command.is_none())?;
        Ok(cfg)
    }

    pub fn from_file(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading config file {}", path.display()))?;
        Self::from_toml(&raw).with_context(|| format!("parsing config file {}", path.display()))
    }

    pub fn from_toml(raw: &str) -> Result<Self> {
        Ok(toml::from_str(raw)?)
    }

    /// Environment variables are folded into the CLI values by clap.
    fn apply_overrides(&mut self, cli: &Cli) {
        if let Some(v) = &cli.bot_token {
            self.bot_token.clone_from(v);
        }
        if let Some(v) = &cli.db_path {
            self.db_path.clone_from(v);
        }
        if let Some(v) = cli.tick_secs {
            self.tick_secs = v;
        }
        if let Some(v) = &cli.log_level {
            self.log_level.clone_from(v);
        }
        if let Some(v) = &cli.log_file {
            self.log_file = (!v.as_os_str().is_empty()).then(|| v.clone());
        }
        if let Some(v) = &cli.allowed_users {
            self.allowed_user_ids.clone_from(v);
        }
    }

    /// Reject values the daemon cannot work with.
    pub fn validate(&self, need_token: bool) -> Result<()> {
        ensure!(
            !need_token || !self.bot_token.is_empty(),
            "no bot token configured: set bot_token in gra.toml, GRA_BOT_TOKEN, or --bot-token"
        );
        ensure!(!self.db_path.is_empty(), "db_path must not be empty");
        ensure!(self.tick_secs >= 1, "tick_secs must be >= 1");
        ensure!(
            self.http_timeout_secs >= 1,
            "http_timeout_secs must be >= 1"
        );
        ensure!(
            self.default_interval_secs >= MIN_INTERVAL_SECS,
            "default_interval_secs must be >= {MIN_INTERVAL_SECS}"
        );
        ensure!(
            self.max_concurrent_checks >= 1,
            "max_concurrent_checks must be >= 1"
        );
        ensure!(
            self.max_send_per_check >= 1,
            "max_send_per_check must be >= 1"
        );
        ensure!(
            (2..=10).contains(&self.media_group_size),
            "media_group_size must be 2-10 (Telegram album limits)"
        );
        ensure!(self.max_follow_list >= 1, "max_follow_list must be >= 1");
        let mut names = HashSet::new();
        for set in &self.cookie_sets {
            let name = set.name.trim().to_lowercase();
            ensure!(!name.is_empty(), "cookie_sets: name must not be empty");
            ensure!(
                names.insert(name),
                "cookie_sets: duplicate name {:?}",
                set.name
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        let c = Config::default();
        c.validate(false).unwrap();
        assert!(
            c.validate(true).is_err(),
            "token is required for the daemon"
        );
    }

    #[test]
    fn toml_overrides_only_present_keys() {
        let c = Config::from_toml(
            r#"
bot_token = "tok"
db_path = "/data/x.db"
tick_secs = 7
allowed_user_ids = [1, 2]

[[cookie_sets]]
name = "owner"
cookies = "sessionid=x"
"#,
        )
        .unwrap();
        assert_eq!(c.bot_token, "tok");
        assert_eq!(c.db_path, "/data/x.db");
        assert_eq!(c.tick_secs, 7);
        assert_eq!(c.allowed_user_ids, vec![1, 2]);
        assert_eq!(c.cookie_sets.len(), 1);
        assert_eq!(c.media_group_size, 10);
        assert_eq!(c.default_interval_secs, 1800);
        c.validate(true).unwrap();
    }

    #[test]
    fn example_config_matches_defaults() {
        let c = Config::from_toml(include_str!("../gra.toml.example")).unwrap();
        c.validate(false).unwrap();
        let d = Config::default();
        assert_eq!(c.db_path, d.db_path);
        assert_eq!(c.tick_secs, d.tick_secs);
        assert_eq!(c.media_group_size, d.media_group_size);
        assert_eq!(c.default_interval_secs, d.default_interval_secs);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(Config::from_toml("bot_tokn = \"typo\"").is_err());
    }

    #[test]
    fn invalid_values_are_rejected() {
        for raw in [
            "media_group_size = 1",
            "default_interval_secs = 10",
            "max_concurrent_checks = 0",
            "[[cookie_sets]]\nname = \"a\"\ncookies = \"x=1\"\n[[cookie_sets]]\nname = \"A\"\ncookies = \"y=1\"",
        ] {
            let c = Config::from_toml(raw).unwrap();
            assert!(c.validate(false).is_err(), "{raw}");
        }
    }

    #[test]
    fn cli_overrides_apply() {
        let cli = Cli::try_parse_from([
            "gra",
            "--bot-token",
            "t",
            "--allowed-users",
            "1,2",
            "doctor",
            "--cookies",
            "a=b",
        ])
        .unwrap();
        let mut c = Config::default();
        c.apply_overrides(&cli);
        assert_eq!(c.bot_token, "t");
        assert_eq!(c.allowed_user_ids, vec![1, 2]);
        assert!(matches!(cli.command, Some(Command::Doctor { .. })));
    }

    #[test]
    fn missing_explicit_config_is_an_error() {
        let cli = Cli::try_parse_from(["gra", "--config", "/nonexistent/gra.toml"]).unwrap();
        assert!(Config::load(&cli).is_err());
    }

    #[test]
    fn intervals_sorted_and_above_minimum() {
        assert!(INTERVALS.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(INTERVALS[0].0 >= MIN_INTERVAL_SECS);
        assert!(is_interval_preset(900));
        assert!(!is_interval_preset(901));
    }

    #[test]
    fn check_all_command_parses() {
        let cli = Cli::try_parse_from(["gra", "check-all"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::CheckAll { due_only: false })
        ));

        let cli_due = Cli::try_parse_from(["gra", "check-all", "--due-only"]).unwrap();
        assert!(matches!(
            cli_due.command,
            Some(Command::CheckAll { due_only: true })
        ));
    }
}

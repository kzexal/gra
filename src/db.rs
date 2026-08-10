use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

/// Telegram user (one bot chat) with per-user Instagram credentials.
#[derive(Clone, Debug)]
pub struct User {
    pub id: i64,
    pub tg_chat_id: i64,
    pub tg_user_id: i64,
    pub ig_cookies: String,
    pub ig_ua: String,
    pub settings: UserSettings,
}

/// Defaults applied to accounts this user creates.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct UserSettings {
    pub interval_secs: i64,
    pub send_posts: bool,
    pub send_stories: bool,
    pub send_videos: bool,
    pub track_followers: bool,
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            interval_secs: 1800,
            send_posts: true,
            send_stories: true,
            send_videos: true,
            track_followers: true,
        }
    }
}

/// One tracked Instagram account.
#[derive(Clone, Debug)]
pub struct Account {
    pub id: i64,
    pub user_id: i64,
    pub username: String,
    pub ig_user_id: Option<String>,
    pub full_name: Option<String>,
    pub bio: Option<String>,
    pub avatar_url: Option<String>,
    pub followers: Option<i64>,
    pub following: Option<i64>,
    pub posts: Option<i64>,
    pub poll_interval_secs: i64,
    pub settings: AccountSettings,
    pub is_active: bool,
    pub last_checked_at: i64,
    pub last_post_ts: i64,
    pub error: Option<String>,
    pub created_at: i64,
    /// Linked cookie set (None = auto: user default, then global).
    pub cookie_set_id: Option<i64>,
}

/// Explicit column list so row parsing survives schema migrations.
const ACC_COLS: &str = "id, user_id, ig_username, ig_user_id, full_name, bio, avatar_url, \
    followers, following, posts, poll_interval_secs, settings, is_active, last_checked_at, \
    last_post_ts, error, created_at, cookie_set_id";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountSettings {
    pub send_posts: bool,
    pub send_stories: bool,
    pub send_videos: bool,
    pub track_followers: bool,
    /// True = never use cookies for this account (public-only).
    pub no_cookies: bool,
}

impl Default for AccountSettings {
    fn default() -> Self {
        Self {
            send_posts: true,
            send_stories: true,
            send_videos: true,
            track_followers: true,
            no_cookies: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Stat {
    pub ts: i64,
    pub followers: Option<i64>,
    pub following: Option<i64>,
    pub posts: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct DueAccount {
    pub account: Account,
    pub user: User,
}

#[derive(Clone, Debug)]
pub struct CookieSet {
    pub id: i64,
    /// 0 = global (server owner)
    pub user_id: i64,
    pub name: String,
    pub cookies: String,
    pub ua: String,
    pub created_at: i64,
}

pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    pub fn open(path: &str) -> Result<Arc<Self>> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )
        .with_context(|| format!("opening database {path}"))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(Arc::new(Self {
            conn: Mutex::new(conn),
        }))
    }

    pub fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            r#"
CREATE TABLE IF NOT EXISTS users (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    tg_chat_id  INTEGER NOT NULL UNIQUE,
    tg_user_id  INTEGER NOT NULL DEFAULT 0,
    ig_cookies  TEXT NOT NULL DEFAULT '',
    ig_ua       TEXT NOT NULL DEFAULT '',
    settings    TEXT NOT NULL DEFAULT '{}',
    created_at  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS accounts (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id            INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    ig_username        TEXT NOT NULL,
    ig_user_id         TEXT,
    full_name          TEXT,
    bio                TEXT,
    avatar_url         TEXT,
    followers          INTEGER,
    following          INTEGER,
    posts              INTEGER,
    poll_interval_secs INTEGER NOT NULL DEFAULT 1800,
    settings           TEXT NOT NULL DEFAULT '{}',
    is_active          INTEGER NOT NULL DEFAULT 1,
    last_checked_at    INTEGER NOT NULL DEFAULT 0,
    last_post_ts       INTEGER NOT NULL DEFAULT 0,
    error              TEXT,
    created_at         INTEGER NOT NULL,
    UNIQUE(user_id, ig_username)
);
CREATE TABLE IF NOT EXISTS cookie_sets (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id    INTEGER NOT NULL DEFAULT 0,
    name       TEXT NOT NULL DEFAULT 'default',
    cookies    TEXT NOT NULL,
    ua         TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS stats (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    ts         INTEGER NOT NULL,
    followers  INTEGER,
    following  INTEGER,
    posts      INTEGER
);
CREATE TABLE IF NOT EXISTS delivered (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    kind       TEXT NOT NULL,
    media_key  TEXT NOT NULL,
    ts         INTEGER NOT NULL,
    UNIQUE(account_id, kind, media_key)
);
CREATE INDEX IF NOT EXISTS idx_accounts_user    ON accounts(user_id);
CREATE INDEX IF NOT EXISTS idx_stats_account    ON stats(account_id, ts);
CREATE INDEX IF NOT EXISTS idx_delivered        ON delivered(account_id, kind);
"#,
        )?;
        // lightweight column migration: accounts.cookie_set_id
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(accounts)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        if !cols.iter().any(|c| c == "cookie_set_id") {
            conn.execute_batch("ALTER TABLE accounts ADD COLUMN cookie_set_id INTEGER")?;
        }
        Ok(())
    }

    /// Seed global (server-owner) cookie sets from the config; idempotent.
    pub async fn seed_global_cookie_sets(
        self: &Arc<Self>,
        sets: &[crate::config::GlobalCookieSet],
    ) -> Result<()> {
        let sets = sets.to_vec();
        self.call(move |conn| {
            let now = crate::fmt::unix_now();
            for s in &sets {
                let cookies = resolve_cookie_input(&s.cookies)?;
                let n: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM cookie_sets WHERE user_id = 0 AND name = ?1",
                    [&s.name],
                    |r| r.get(0),
                )?;
                if n > 0 {
                    conn.execute(
                        "UPDATE cookie_sets SET cookies = ?1, ua = ?2 WHERE user_id = 0 AND name = ?3",
                        params![cookies, s.ua, s.name],
                    )?;
                } else {
                    conn.execute(
                        "INSERT INTO cookie_sets (user_id, name, cookies, ua, created_at) VALUES (0, ?1, ?2, ?3, ?4)",
                        params![s.name, cookies, s.ua, now],
                    )?;
                }
            }
            Ok(())
        })
        .await
    }

    /// Seed global (server-owner) accounts from the config; idempotent.
    pub async fn seed_global_accounts(
        self: &Arc<Self>,
        accounts: &[crate::config::GlobalAccount],
    ) -> Result<()> {
        let sys = self.system_user_id().await?;
        let accounts = accounts.to_vec();
        self.call(move |conn| {
            let now = crate::fmt::unix_now();
            for a in &accounts {
                let username = a.username.to_lowercase();
                let n: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM accounts WHERE user_id = ?1 AND ig_username = ?2",
                    params![sys, username],
                    |r| r.get(0),
                )?;
                if n == 0 {
                    conn.execute(
                        "INSERT INTO accounts (user_id, ig_username, poll_interval_secs, settings, last_post_ts, created_at)
                         VALUES (?1, ?2, ?3, '{}', ?4, ?5)",
                        params![sys, username, a.interval_secs, now, now],
                    )?;
                }
            }
            Ok(())
        })
        .await
    }

    /// The dedicated "system" user that owns global (server-owner) accounts.
    async fn system_user_id(self: &Arc<Self>) -> Result<i64> {
        self.get_or_create_user(0, 0).await.map(|u| u.id)
    }

    /// One-off migration: move a user's legacy cookie fields into a cookie set.
    pub async fn migrate_legacy_user_cookies(self: &Arc<Self>) -> Result<()> {
        self.call(move |conn| {
            let rows: Vec<(i64, String, String)> = {
                let mut stmt = conn.prepare("SELECT id, ig_cookies, ig_ua FROM users WHERE ig_cookies != ''")?;
                stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            let now = crate::fmt::unix_now();
            for (uid, cookies, ua) in rows {
                let n: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM cookie_sets WHERE user_id = ?1 AND name = 'default'",
                    [uid],
                    |r| r.get(0),
                )?;
                if n == 0 {
                    conn.execute(
                        "INSERT INTO cookie_sets (user_id, name, cookies, ua, created_at) VALUES (?1, 'default', ?2, ?3, ?4)",
                        params![uid, cookies, ua, now],
                    )?;
                }
            }
            Ok(())
        })
        .await
    }

    /// Cleanup: remove duplicate cookie sets (same owner + name), keeping the
    /// newest; account links to removed sets are reset to auto.
    pub async fn dedupe_cookie_sets(self: &Arc<Self>) -> Result<()> {
        self.call(move |conn| {
            loop {
                let dup: Option<i64> = conn
                    .query_row(
                        "SELECT s1.id FROM cookie_sets s1
                         JOIN cookie_sets s2 ON s1.user_id = s2.user_id AND s1.name = s2.name
                         WHERE s1.id < s2.id LIMIT 1",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                let Some(id) = dup else { break };
                conn.execute("DELETE FROM cookie_sets WHERE id = ?1", [id])?;
                conn.execute(
                    "UPDATE accounts SET cookie_set_id = NULL WHERE cookie_set_id = ?1",
                    [id],
                )?;
            }
            Ok(())
        })
        .await
    }

    async fn call<T, F>(self: &Arc<Self>, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let conn = this.conn.lock().unwrap();
            f(&conn)
        })
        .await
        .context("db task panicked")?
    }

    // ---------- users ----------

    pub async fn get_or_create_user(self: &Arc<Self>, chat_id: i64, user_id: i64) -> Result<User> {
        let existing = self.user_by_chat(chat_id).await?;
        if let Some(u) = existing {
            return Ok(u);
        }
        let id = self
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO users (tg_chat_id, tg_user_id, created_at) VALUES (?1, ?2, ?3)",
                    params![chat_id, user_id, crate::fmt::unix_now()],
                )?;
                Ok(conn.last_insert_rowid())
            })
            .await?;
        self.call(move |conn| {
            let row = conn.query_row(
                "SELECT id, tg_chat_id, tg_user_id, ig_cookies, ig_ua, settings FROM users WHERE id = ?1",
                [id],
                row_to_user,
            )?;
            Ok(row)
        })
        .await
    }

    pub async fn user_by_chat(self: &Arc<Self>, chat_id: i64) -> Result<Option<User>> {
        self.call(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT id, tg_chat_id, tg_user_id, ig_cookies, ig_ua, settings FROM users WHERE tg_chat_id = ?1",
                    [chat_id],
                    row_to_user,
                )
                .optional()?)
        })
        .await
    }

    pub async fn set_user_credentials(
        self: &Arc<Self>,
        chat_id: i64,
        cookies: &str,
        ua: &str,
    ) -> Result<()> {
        let cookies = cookies.to_string();
        let ua = ua.to_string();
        self.call(move |conn| {
            conn.execute(
                "UPDATE users SET ig_cookies = ?1, ig_ua = ?2 WHERE tg_chat_id = ?3",
                params![cookies, ua, chat_id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn set_user_settings(self: &Arc<Self>, chat_id: i64, s: &UserSettings) -> Result<()> {
        let s = serde_json::to_string(s)?;
        self.call(move |conn| {
            conn.execute(
                "UPDATE users SET settings = ?1 WHERE tg_chat_id = ?2",
                params![s, chat_id],
            )?;
            Ok(())
        })
        .await
    }

    // ---------- cookie sets ----------

    /// Cookie sets usable by this user: their own + globals (user_id = 0).
    pub async fn list_cookie_sets(self: &Arc<Self>, user_id: i64) -> Result<Vec<CookieSet>> {
        self.call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT * FROM cookie_sets WHERE user_id = ?1 OR user_id = 0 ORDER BY user_id, id",
            )?;
            let rows = stmt
                .query_map([user_id], |row| {
                    Ok(CookieSet {
                        id: row.get(0)?,
                        user_id: row.get(1)?,
                        name: row.get(2)?,
                        cookies: row.get(3)?,
                        ua: row.get(4)?,
                        created_at: row.get(5)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_cookie_set(self: &Arc<Self>, id: i64) -> Result<Option<CookieSet>> {
        self.call(move |conn| {
            Ok(conn
                .query_row("SELECT * FROM cookie_sets WHERE id = ?1", [id], |row| {
                    Ok(CookieSet {
                        id: row.get(0)?,
                        user_id: row.get(1)?,
                        name: row.get(2)?,
                        cookies: row.get(3)?,
                        ua: row.get(4)?,
                        created_at: row.get(5)?,
                    })
                })
                .optional()?)
        })
        .await
    }

    pub async fn add_cookie_set(
        self: &Arc<Self>,
        user_id: i64,
        name: &str,
        cookies: &str,
        ua: &str,
    ) -> Result<i64> {
        let (name, cookies, ua) = (name.to_string(), cookies.to_string(), ua.to_string());
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO cookie_sets (user_id, name, cookies, ua, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![user_id, name, cookies, ua, crate::fmt::unix_now()],
            )?;
            Ok(conn.last_insert_rowid())
        })
        .await
    }

    /// Replace cookies + UA of an existing set (name kept).
    pub async fn update_cookie_set(
        self: &Arc<Self>,
        id: i64,
        name: &str,
        cookies: &str,
        ua: &str,
    ) -> Result<()> {
        let (name, cookies, ua) = (name.to_string(), cookies.to_string(), ua.to_string());
        self.call(move |conn| {
            conn.execute(
                "UPDATE cookie_sets SET name = ?1, cookies = ?2, ua = ?3 WHERE id = ?4",
                params![name, cookies, ua, id],
            )?;
            Ok(())
        })
        .await
    }

    /// Rename a cookie set.
    pub async fn rename_cookie_set(self: &Arc<Self>, id: i64, name: &str) -> Result<()> {
        let name = name.to_string();
        self.call(move |conn| {
            conn.execute(
                "UPDATE cookie_sets SET name = ?1 WHERE id = ?2",
                params![name, id],
            )?;
            Ok(())
        })
        .await
    }

    /// Delete a set; globals (user_id = 0) can only be removed by the owner id 0.
    pub async fn delete_cookie_set(self: &Arc<Self>, id: i64, user_id: i64) -> Result<()> {
        self.call(move |conn| {
            let n = conn.execute(
                "DELETE FROM cookie_sets WHERE id = ?1 AND (user_id = ?2 OR ?2 = 0)",
                params![id, user_id],
            )?;
            if n == 0 {
                bail!("cookie set not found or not yours");
            }
            conn.execute(
                "UPDATE accounts SET cookie_set_id = NULL WHERE cookie_set_id = ?1",
                [id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn set_account_cookie_set(
        self: &Arc<Self>,
        account_id: i64,
        set_id: Option<i64>,
    ) -> Result<()> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE accounts SET cookie_set_id = ?1 WHERE id = ?2",
                params![set_id, account_id],
            )?;
            Ok(())
        })
        .await
    }

    /// Credentials for a check: the account's linked set, else the user's
    /// default, else the first global set, else anonymous.
    pub async fn resolve_credentials(
        self: &Arc<Self>,
        user: &User,
        account: &Account,
    ) -> Result<(String, String)> {
        if !account.settings.no_cookies
            && let Some(sid) = account.cookie_set_id
            && let Some(set) = self.get_cookie_set(sid).await?
            && (set.user_id == user.id || set.user_id == 0)
        {
            return Ok((set.cookies, set.ua));
        }
        if !account.settings.no_cookies && !user.ig_cookies.is_empty() {
            return Ok((user.ig_cookies.clone(), user.ig_ua.clone()));
        }
        if !account.settings.no_cookies {
            // fall back to the first global set
            let globals = self.list_cookie_sets(user.id).await?;
            if let Some(g) = globals.into_iter().find(|s| s.user_id == 0) {
                return Ok((g.cookies, g.ua));
            }
        }
        Ok((String::new(), String::new()))
    }

    // ---------- accounts ----------

    pub async fn add_account(
        self: &Arc<Self>,
        user_id: i64,
        username: &str,
        interval: i64,
        settings: &AccountSettings,
    ) -> Result<i64> {
        let username = username.to_lowercase();
        if self
            .account_by_username(user_id, &username)
            .await?
            .is_some()
        {
            bail!("@{username} is already being tracked");
        }
        let settings_json = serde_json::to_string(settings)?;
        let now = crate::fmt::unix_now();
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO accounts (user_id, ig_username, poll_interval_secs, settings, last_post_ts, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![user_id, username, interval, settings_json, now, now],
            )?;
            Ok(conn.last_insert_rowid())
        })
        .await
    }

    pub async fn account_by_username(
        self: &Arc<Self>,
        user_id: i64,
        username: &str,
    ) -> Result<Option<Account>> {
        let username = username.to_lowercase();
        self.call(move |conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {ACC_COLS} FROM accounts WHERE user_id = ?1 AND ig_username = ?2"
                    ),
                    params![user_id, username],
                    row_to_account,
                )
                .optional()?)
        })
        .await
    }

    pub async fn list_accounts(self: &Arc<Self>, user_id: i64) -> Result<Vec<Account>> {
        self.call(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {ACC_COLS} FROM accounts WHERE user_id = ?1 ORDER BY ig_username"
            ))?;
            let rows = stmt
                .query_map([user_id], row_to_account)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_account(self: &Arc<Self>, id: i64) -> Result<Option<Account>> {
        self.call(move |conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {ACC_COLS} FROM accounts WHERE id = ?1"),
                    [id],
                    row_to_account,
                )
                .optional()?)
        })
        .await
    }

    /// Global accounts (owned by the system user); managed only via config / CLI.
    pub async fn list_global_accounts(self: &Arc<Self>) -> Result<Vec<Account>> {
        let sys = self.system_user_id().await?;
        self.call(move |conn| {
            let sql =
                format!("SELECT {ACC_COLS} FROM accounts WHERE user_id = ?1 ORDER BY ig_username");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map([sys], row_to_account)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Fill profile data on a global catalog row (used by `gra global add`).
    pub async fn update_global_account_meta(
        self: &Arc<Self>,
        username: &str,
        info: &crate::ig::IgAccountInfo,
    ) -> Result<()> {
        let sys = self.system_user_id().await?;
        let username = username.to_string();
        let info = info.clone();
        self.call(move |conn| {
            conn.execute(
                "UPDATE accounts SET ig_user_id = ?1, full_name = ?2, followers = ?3, following = ?4, posts = ?5
                 WHERE user_id = ?6 AND ig_username = ?7",
                params![info.id, info.full_name, info.followers, info.following, info.posts, sys, username],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn remove_account(self: &Arc<Self>, id: i64) -> Result<()> {
        self.call(move |conn| {
            conn.execute("DELETE FROM accounts WHERE id = ?1", [id])?;
            Ok(())
        })
        .await
    }

    pub async fn set_account_active(self: &Arc<Self>, id: i64, active: bool) -> Result<()> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE accounts SET is_active = ?1 WHERE id = ?2",
                params![active as i64, id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn set_account_interval(self: &Arc<Self>, id: i64, secs: i64) -> Result<()> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE accounts SET poll_interval_secs = ?1 WHERE id = ?2",
                params![secs, id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn set_account_setting(
        self: &Arc<Self>,
        id: i64,
        key: &str,
        val: bool,
    ) -> Result<()> {
        let key = key.to_string();
        let acc = self.get_account(id).await?;
        let Some(acc) = acc else {
            bail!("account not found")
        };
        let mut s = acc.settings;
        match key.as_str() {
            "posts" => s.send_posts = val,
            "stories" => s.send_stories = val,
            "videos" => s.send_videos = val,
            "followers" => s.track_followers = val,
            _ => bail!("unknown setting {key}"),
        }
        let json = serde_json::to_string(&s)?;
        self.call(move |conn| {
            conn.execute(
                "UPDATE accounts SET settings = ?1 WHERE id = ?2",
                params![json, id],
            )?;
            Ok(())
        })
        .await
    }

    /// Replace the whole settings JSON of an account.
    pub async fn set_account_settings_json(
        self: &Arc<Self>,
        id: i64,
        s: &AccountSettings,
    ) -> Result<()> {
        let json = serde_json::to_string(s)?;
        self.call(move |conn| {
            conn.execute(
                "UPDATE accounts SET settings = ?1 WHERE id = ?2",
                params![json, id],
            )?;
            Ok(())
        })
        .await
    }

    /// Persist profile metadata + current counts; fills ig_user_id when known.
    pub async fn update_account_meta(
        self: &Arc<Self>,
        id: i64,
        info: &crate::ig::IgAccountInfo,
    ) -> Result<()> {
        let (full_name, bio, avatar) = (
            info.full_name.clone(),
            info.bio.clone(),
            info.avatar.clone(),
        );
        let ig_user_id = info.id.clone();
        let (followers, following, posts) = (info.followers, info.following, info.posts);
        self.call(move |conn| {
            conn.execute(
                "UPDATE accounts SET ig_user_id = ?1, full_name = ?2, bio = ?3, avatar_url = ?4,
                        followers = ?5, following = ?6, posts = ?7 WHERE id = ?8",
                params![
                    ig_user_id, full_name, bio, avatar, followers, following, posts, id
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn set_last_checked(self: &Arc<Self>, id: i64, ts: i64) -> Result<()> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE accounts SET last_checked_at = ?1 WHERE id = ?2",
                params![ts, id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn set_last_post_ts(self: &Arc<Self>, id: i64, ts: i64) -> Result<()> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE accounts SET last_post_ts = ?1 WHERE id = ?2",
                params![ts, id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn set_account_error(self: &Arc<Self>, id: i64, error: Option<&str>) -> Result<()> {
        let error = error.map(str::to_string);
        self.call(move |conn| {
            conn.execute(
                "UPDATE accounts SET error = ?1 WHERE id = ?2",
                params![error, id],
            )?;
            Ok(())
        })
        .await
    }

    /// Accounts whose poll interval has elapsed, with their owning user.
    pub async fn due_accounts(self: &Arc<Self>, now: i64) -> Result<Vec<DueAccount>> {
        self.call(move |conn| {
            let a_cols: String = ACC_COLS
                .split(", ")
                .map(|c| format!("a.{c}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT {a_cols}, u.id, u.tg_chat_id, u.tg_user_id, u.ig_cookies, u.ig_ua, u.settings \
                 FROM accounts a JOIN users u ON u.id = a.user_id \
                 WHERE a.is_active = 1 AND u.tg_chat_id != 0 \
                   AND a.last_checked_at + a.poll_interval_secs <= ?1 \
                 ORDER BY a.last_checked_at"
            );
            let mut stmt = conn.prepare(&sql)?;
            // account occupies indices 0..17, user starts at 18
            let rows = stmt
                .query_map([now], |row| {
                    let acc = row_to_account(row)?;
                    let user = row_to_user_at(row, 18)?;
                    Ok(DueAccount { account: acc, user })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    // ---------- stats ----------

    pub async fn record_stats(
        self: &Arc<Self>,
        account_id: i64,
        ts: i64,
        followers: i64,
        following: i64,
        posts: i64,
    ) -> Result<()> {
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO stats (account_id, ts, followers, following, posts) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![account_id, ts, followers, following, posts],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn stats_history(
        self: &Arc<Self>,
        account_id: i64,
        limit: usize,
    ) -> Result<Vec<Stat>> {
        self.call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT ts, followers, following, posts FROM stats
                 WHERE account_id = ?1 ORDER BY ts DESC LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![account_id, limit as i64], |row| {
                    Ok(Stat {
                        ts: row.get(0)?,
                        followers: row.get(1)?,
                        following: row.get(2)?,
                        posts: row.get(3)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    // ---------- delivered (dedup) ----------

    pub async fn is_delivered(
        self: &Arc<Self>,
        account_id: i64,
        kind: &str,
        key: &str,
    ) -> Result<bool> {
        let kind = kind.to_string();
        let key = key.to_string();
        self.call(move |conn| {
            let n: i64 = conn.query_row(
                "SELECT COUNT(*) FROM delivered WHERE account_id = ?1 AND kind = ?2 AND media_key = ?3",
                params![account_id, kind, key],
                |r| r.get(0),
            )?;
            Ok(n > 0)
        })
        .await
    }

    pub async fn mark_delivered(
        self: &Arc<Self>,
        account_id: i64,
        kind: &str,
        key: &str,
        ts: i64,
    ) -> Result<()> {
        let kind = kind.to_string();
        let key = key.to_string();
        self.call(move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO delivered (account_id, kind, media_key, ts) VALUES (?1, ?2, ?3, ?4)",
                params![account_id, kind, key, ts],
            )?;
            Ok(())
        })
        .await
    }
}

fn row_to_user(row: &rusqlite::Row) -> rusqlite::Result<User> {
    row_to_user_at(row, 0)
}

fn row_to_user_at(row: &rusqlite::Row, o: usize) -> rusqlite::Result<User> {
    let settings_json: String = row.get(o + 5)?;
    let settings = serde_json::from_str(&settings_json).unwrap_or_default();
    Ok(User {
        id: row.get(o)?,
        tg_chat_id: row.get(o + 1)?,
        tg_user_id: row.get(o + 2)?,
        ig_cookies: row.get(o + 3)?,
        ig_ua: row.get(o + 4)?,
        settings,
    })
}

fn row_to_account(row: &rusqlite::Row) -> rusqlite::Result<Account> {
    let settings_json: String = row.get(11)?;
    let settings = serde_json::from_str(&settings_json).unwrap_or_default();
    Ok(Account {
        id: row.get(0)?,
        user_id: row.get(1)?,
        username: row.get(2)?,
        ig_user_id: row.get(3)?,
        full_name: row.get(4)?,
        bio: row.get(5)?,
        avatar_url: row.get(6)?,
        followers: row.get(7)?,
        following: row.get(8)?,
        posts: row.get(9)?,
        poll_interval_secs: row.get(10)?,
        settings,
        is_active: row.get(12)?,
        last_checked_at: row.get(13)?,
        last_post_ts: row.get(14)?,
        error: row.get(15)?,
        created_at: row.get(16)?,
        cookie_set_id: row.get(17)?,
    })
}

/// Expand a config cookie value: `file:./path` reads the file, anything else
/// is passed through `parse_cookies_input` (normalized k=v pairs).
fn resolve_cookie_input(value: &str) -> Result<String> {
    if let Some(path) = value.strip_prefix("file:") {
        let raw = std::fs::read_to_string(path.trim())
            .map_err(|e| anyhow::anyhow!("reading cookie file {path}: {e}"))?;
        crate::ig::parse_cookies_input(&raw)
    } else {
        crate::ig::parse_cookies_input(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> Arc<Db> {
        let db = Db::open(":memory:").unwrap();
        db.migrate().unwrap();
        db
    }

    #[tokio::test]
    async fn user_roundtrip() {
        let db = test_db();
        let u = db.get_or_create_user(42, 1).await.unwrap();
        assert_eq!(u.ig_cookies, "");
        let u2 = db.get_or_create_user(42, 1).await.unwrap();
        assert_eq!(u.id, u2.id);
        db.set_user_credentials(42, "a=b; c=d", "UA/1")
            .await
            .unwrap();
        let u3 = db.user_by_chat(42).await.unwrap().unwrap();
        assert_eq!(u3.ig_cookies, "a=b; c=d");
        assert_eq!(u3.ig_ua, "UA/1");
    }

    #[tokio::test]
    async fn account_crud_and_dedup() {
        let db = test_db();
        let u = db.get_or_create_user(42, 1).await.unwrap();
        let id = db
            .add_account(u.id, "TestUser", 300, &AccountSettings::default())
            .await
            .unwrap();
        assert!(id > 0);
        assert!(
            db.add_account(u.id, "testuser", 300, &AccountSettings::default())
                .await
                .is_err()
        );
        let acc = db.get_account(id).await.unwrap().unwrap();
        assert_eq!(acc.username, "testuser");
        assert_eq!(acc.poll_interval_secs, 300);
        db.set_account_interval(id, 900).await.unwrap();
        assert_eq!(
            db.get_account(id)
                .await
                .unwrap()
                .unwrap()
                .poll_interval_secs,
            900
        );
        db.set_account_setting(id, "stories", false).await.unwrap();
        assert!(
            !db.get_account(id)
                .await
                .unwrap()
                .unwrap()
                .settings
                .send_stories
        );
        db.remove_account(id).await.unwrap();
        assert!(db.get_account(id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn stats_and_delivered() {
        let db = test_db();
        let u = db.get_or_create_user(42, 1).await.unwrap();
        let id = db
            .add_account(u.id, "u", 300, &AccountSettings::default())
            .await
            .unwrap();
        db.record_stats(id, 100, 10, 2, 3).await.unwrap();
        db.record_stats(id, 200, 12, 2, 4).await.unwrap();
        let h = db.stats_history(id, 10).await.unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].followers, Some(12));

        assert!(!db.is_delivered(id, "post", "AbC").await.unwrap());
        db.mark_delivered(id, "post", "AbC", 100).await.unwrap();
        db.mark_delivered(id, "post", "AbC", 100).await.unwrap(); // idempotent
        assert!(db.is_delivered(id, "post", "AbC").await.unwrap());
        assert!(!db.is_delivered(id, "story", "AbC").await.unwrap());
    }

    #[tokio::test]
    async fn due_accounts_respect_interval() {
        let db = test_db();
        let u = db.get_or_create_user(42, 1).await.unwrap();
        let id = db
            .add_account(u.id, "u", 300, &AccountSettings::default())
            .await
            .unwrap();
        // created now, last_checked 0 -> due immediately
        let due = db.due_accounts(1_000_000).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].account.id, id);
        db.set_last_checked(id, 1_000_000).await.unwrap();
        let due = db.due_accounts(1_000_299).await.unwrap();
        assert!(due.is_empty());
        let due = db.due_accounts(1_000_300).await.unwrap();
        assert_eq!(due.len(), 1);
        db.set_account_active(id, false).await.unwrap();
        assert!(db.due_accounts(1_000_400).await.unwrap().is_empty());
    }
}

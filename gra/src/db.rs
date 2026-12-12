//! SQLite persistence: users, cookie sets, tracked accounts, stats history and
//! delivery deduplication.
//!
//! All access goes through one connection guarded by a mutex and executed on
//! the blocking thread pool, so callers can stay async.

use crate::config::{GlobalCookieSet, MIN_INTERVAL_SECS};
use crate::ig::{Credentials, Profile, read_cookies};
use crate::unix_now;
use anyhow::{Context, Result, anyhow, bail, ensure};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, Row, Transaction, params};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Bump when [`SCHEMA`] changes; v1 databases migrate automatically to v2.
const SCHEMA_VERSION: i64 = 2;

const SCHEMA: &str = r#"
CREATE TABLE users (
    id                    INTEGER PRIMARY KEY,
    tg_chat_id            INTEGER NOT NULL UNIQUE,
    tg_user_id            INTEGER NOT NULL,
    default_cookie_set_id INTEGER REFERENCES cookie_sets(id) ON DELETE SET NULL,
    interval_secs         INTEGER NOT NULL,
    send_posts            INTEGER NOT NULL,
    send_stories          INTEGER NOT NULL,
    send_videos           INTEGER NOT NULL,
    track_stats           INTEGER NOT NULL,
    created_at            INTEGER NOT NULL
);

-- user_id NULL = global set defined by the server owner in the config.
CREATE TABLE cookie_sets (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER REFERENCES users(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    cookies    TEXT NOT NULL,
    ua         TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX cookie_sets_user_name
    ON cookie_sets(user_id, name COLLATE NOCASE) WHERE user_id IS NOT NULL;
CREATE UNIQUE INDEX cookie_sets_global_name
    ON cookie_sets(name COLLATE NOCASE) WHERE user_id IS NULL;

CREATE TABLE accounts (
    id              INTEGER PRIMARY KEY,
    user_id         INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    username        TEXT NOT NULL,
    ig_user_id      TEXT,
    full_name       TEXT,
    followers       INTEGER,
    following       INTEGER,
    posts           INTEGER,
    interval_secs   INTEGER NOT NULL,
    send_posts      INTEGER NOT NULL,
    send_stories    INTEGER NOT NULL,
    send_videos     INTEGER NOT NULL,
    track_stats     INTEGER NOT NULL,
    cookie_set_id   INTEGER REFERENCES cookie_sets(id) ON DELETE SET NULL,
    anonymous       INTEGER NOT NULL DEFAULT 0,
    is_private      INTEGER,
    is_active       INTEGER NOT NULL DEFAULT 1,
    last_checked_at INTEGER NOT NULL DEFAULT 0,
    last_post_ts    INTEGER NOT NULL,
    error           TEXT,
    created_at      INTEGER NOT NULL,
    UNIQUE (user_id, username)
);
CREATE INDEX accounts_due ON accounts(is_active, last_checked_at);

CREATE TABLE stats (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    ts         INTEGER NOT NULL,
    followers  INTEGER NOT NULL,
    following  INTEGER NOT NULL,
    posts      INTEGER NOT NULL
);
CREATE INDEX stats_account_ts ON stats(account_id, ts);

CREATE TABLE delivered (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    kind       TEXT NOT NULL CHECK (kind IN ('post', 'story')),
    media_key  TEXT NOT NULL,
    ts         INTEGER NOT NULL,
    PRIMARY KEY (account_id, kind, media_key)
) WITHOUT ROWID;
"#;

const USER_COLUMNS: &str = "id, tg_chat_id, tg_user_id, default_cookie_set_id, interval_secs, \
     send_posts, send_stories, send_videos, track_stats";

const ACCOUNT_COLUMNS: &str = "a.id, a.user_id, a.username, a.ig_user_id, a.full_name, \
     a.followers, a.following, a.posts, a.interval_secs, a.send_posts, a.send_stories, \
     a.send_videos, a.track_stats, a.cookie_set_id, a.anonymous, a.is_private, a.is_active, \
     a.last_checked_at, a.last_post_ts, a.error, a.created_at";

const COOKIE_SET_COLUMNS: &str = "id, user_id, name, cookies, ua";

// ---------- model ----------

/// What gets delivered / recorded for an account (and user defaults).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub send_posts: bool,
    pub send_stories: bool,
    pub send_videos: bool,
    pub track_stats: bool,
}

impl Settings {
    pub fn get(&self, t: Toggle) -> bool {
        match t {
            Toggle::Posts => self.send_posts,
            Toggle::Stories => self.send_stories,
            Toggle::Videos => self.send_videos,
            Toggle::Stats => self.track_stats,
        }
    }

    fn from_row(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            send_posts: row.get("send_posts")?,
            send_stories: row.get("send_stories")?,
            send_videos: row.get("send_videos")?,
            track_stats: row.get("track_stats")?,
        })
    }
}

/// One switchable [`Settings`] flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggle {
    Posts,
    Stories,
    Videos,
    Stats,
}

impl Toggle {
    pub const ALL: [Toggle; 4] = [Self::Posts, Self::Stories, Self::Videos, Self::Stats];

    /// Short stable key (used in callback data).
    pub fn key(self) -> &'static str {
        match self {
            Self::Posts => "posts",
            Self::Stories => "stories",
            Self::Videos => "videos",
            Self::Stats => "stats",
        }
    }

    /// Column holding the flag in `users` and `accounts` (never user input).
    fn column(self) -> &'static str {
        match self {
            Self::Posts => "send_posts",
            Self::Stories => "send_stories",
            Self::Videos => "send_videos",
            Self::Stats => "track_stats",
        }
    }
}

impl FromStr for Toggle {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|t| t.key() == s)
            .ok_or_else(|| anyhow!("unknown setting {s:?}"))
    }
}

/// A Telegram chat using the bot, with its defaults for new accounts.
#[derive(Clone, Debug)]
pub struct User {
    pub id: i64,
    pub tg_chat_id: i64,
    pub tg_user_id: i64,
    /// The user's preferred cookie set ("Auto" resolves to it first).
    pub default_cookie_set_id: Option<i64>,
    pub interval_secs: i64,
    pub settings: Settings,
}

impl User {
    fn from_row(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            tg_chat_id: row.get("tg_chat_id")?,
            tg_user_id: row.get("tg_user_id")?,
            default_cookie_set_id: row.get("default_cookie_set_id")?,
            interval_secs: row.get("interval_secs")?,
            settings: Settings::from_row(row)?,
        })
    }
}

/// Which cookies an account is checked with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CookieChoice {
    /// User default set, then the first global set, then anonymous.
    Auto,
    /// Never use cookies (public data only).
    Anonymous,
    /// A specific cookie set (own or global).
    Set(i64),
}

/// One tracked Instagram account.
#[derive(Clone, Debug)]
pub struct Account {
    pub id: i64,
    pub user_id: i64,
    pub username: String,
    pub ig_user_id: Option<String>,
    pub full_name: Option<String>,
    pub followers: Option<i64>,
    pub following: Option<i64>,
    pub posts: Option<i64>,
    pub interval_secs: i64,
    pub settings: Settings,
    pub cookies: CookieChoice,
    pub is_private: Option<bool>,
    pub is_active: bool,
    pub last_checked_at: i64,
    /// Newest delivered post timestamp; only newer posts are delivered.
    pub last_post_ts: i64,
    pub error: Option<String>,
    pub created_at: i64,
}

impl Account {
    fn from_row(row: &Row) -> rusqlite::Result<Self> {
        let set: Option<i64> = row.get("cookie_set_id")?;
        let anonymous: bool = row.get("anonymous")?;
        Ok(Self {
            id: row.get("id")?,
            user_id: row.get("user_id")?,
            username: row.get("username")?,
            ig_user_id: row.get("ig_user_id")?,
            full_name: row.get("full_name")?,
            followers: row.get("followers")?,
            following: row.get("following")?,
            posts: row.get("posts")?,
            interval_secs: row.get("interval_secs")?,
            settings: Settings::from_row(row)?,
            cookies: match (anonymous, set) {
                (true, _) => CookieChoice::Anonymous,
                (false, Some(id)) => CookieChoice::Set(id),
                (false, None) => CookieChoice::Auto,
            },
            is_private: row.get("is_private")?,
            is_active: row.get("is_active")?,
            last_checked_at: row.get("last_checked_at")?,
            last_post_ts: row.get("last_post_ts")?,
            error: row.get("error")?,
            created_at: row.get("created_at")?,
        })
    }
}

/// An account whose poll interval elapsed, with the chat to deliver to.
#[derive(Clone, Debug)]
pub struct DueAccount {
    pub account: Account,
    pub chat_id: i64,
}

#[derive(Clone, Debug)]
pub struct CookieSet {
    pub id: i64,
    /// Owner; `None` for global (server-owner) sets.
    pub user_id: Option<i64>,
    pub name: String,
    pub cookies: String,
    pub ua: String,
}

impl CookieSet {
    pub fn is_global(&self) -> bool {
        self.user_id.is_none()
    }

    pub fn credentials(&self) -> Credentials {
        Credentials {
            cookies: self.cookies.clone(),
            ua: self.ua.clone(),
        }
    }

    fn from_row(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            user_id: row.get("user_id")?,
            name: row.get("name")?,
            cookies: row.get("cookies")?,
            ua: row.get("ua")?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    pub ts: i64,
    pub followers: i64,
    pub following: i64,
    pub posts: i64,
}

/// Kind of delivered media, for deduplication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Post,
    Story,
}

impl MediaKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Post => "post",
            Self::Story => "story",
        }
    }
}

// ---------- database ----------

pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    /// Open (or create) the database and apply the schema.
    pub fn open(path: &str) -> Result<Arc<Self>> {
        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening database {path}"))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(Duration::from_secs(5))?;
        init_schema(&mut conn)?;
        Ok(Arc::new(Self {
            conn: Mutex::new(conn),
        }))
    }

    /// Run `f` on the connection in the blocking pool.
    async fn call<T, F>(self: &Arc<Self>, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let mut conn = this
                .conn
                .lock()
                .map_err(|_| anyhow!("database lock poisoned"))?;
            f(&mut conn)
        })
        .await
        .context("database task panicked")?
    }

    /// Run `f` inside a transaction (committed on `Ok`).
    async fn transaction<T, F>(self: &Arc<Self>, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction) -> Result<T> + Send + 'static,
    {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let out = f(&tx)?;
            tx.commit()?;
            Ok(out)
        })
        .await
    }

    // ---------- users ----------

    /// Fetch the user for a chat, creating it with the given defaults.
    pub async fn get_or_create_user(
        self: &Arc<Self>,
        chat_id: i64,
        tg_user_id: i64,
        interval_secs: i64,
        settings: Settings,
    ) -> Result<User> {
        self.call(move |conn| {
            let select = format!("SELECT {USER_COLUMNS} FROM users WHERE tg_chat_id = ?1");
            if let Some(user) = conn
                .query_row(&select, [chat_id], User::from_row)
                .optional()?
            {
                return Ok(user);
            }
            conn.execute(
                "INSERT INTO users (tg_chat_id, tg_user_id, interval_secs, send_posts, \
                 send_stories, send_videos, track_stats, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) ON CONFLICT (tg_chat_id) DO NOTHING",
                params![
                    chat_id,
                    tg_user_id,
                    interval_secs,
                    settings.send_posts,
                    settings.send_stories,
                    settings.send_videos,
                    settings.track_stats,
                    unix_now()
                ],
            )?;
            Ok(conn.query_row(&select, [chat_id], User::from_row)?)
        })
        .await
    }

    pub async fn user(self: &Arc<Self>, id: i64) -> Result<User> {
        self.call(move |conn| {
            Ok(conn.query_row(
                &format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?1"),
                [id],
                User::from_row,
            )?)
        })
        .await
    }

    pub async fn set_user_interval(self: &Arc<Self>, user_id: i64, secs: i64) -> Result<()> {
        ensure!(secs >= MIN_INTERVAL_SECS, "interval too short");
        self.call(move |conn| {
            conn.execute(
                "UPDATE users SET interval_secs = ?1 WHERE id = ?2",
                params![secs, user_id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn toggle_user_setting(self: &Arc<Self>, user_id: i64, t: Toggle) -> Result<()> {
        let col = t.column();
        self.call(move |conn| {
            conn.execute(
                &format!("UPDATE users SET {col} = NOT {col} WHERE id = ?1"),
                [user_id],
            )?;
            Ok(())
        })
        .await
    }

    /// Make one of the user's own sets their default.
    pub async fn set_default_cookie_set(self: &Arc<Self>, user_id: i64, set_id: i64) -> Result<()> {
        self.call(move |conn| {
            let n = conn.execute(
                "UPDATE users SET default_cookie_set_id = ?1 WHERE id = ?2 \
                 AND EXISTS (SELECT 1 FROM cookie_sets WHERE id = ?1 AND user_id = ?2)",
                params![set_id, user_id],
            )?;
            ensure!(n == 1, "cookie set not found");
            Ok(())
        })
        .await
    }

    // ---------- cookie sets ----------

    /// Make the global sets match the config: upsert by name, delete the rest.
    pub async fn sync_global_cookie_sets(self: &Arc<Self>, sets: &[GlobalCookieSet]) -> Result<()> {
        let sets: Vec<(String, String, String)> = sets
            .iter()
            .map(|s| {
                let cookies =
                    read_cookies(&s.cookies).with_context(|| format!("cookie set {:?}", s.name))?;
                Ok((s.name.trim().to_string(), cookies, s.ua.trim().to_string()))
            })
            .collect::<Result<_>>()?;
        self.transaction(move |tx| {
            let now = unix_now();
            let mut keep = Vec::with_capacity(sets.len());
            for (name, cookies, ua) in &sets {
                let existing: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM cookie_sets WHERE user_id IS NULL AND name = ?1 COLLATE NOCASE",
                        [name],
                        |r| r.get(0),
                    )
                    .optional()?;
                let id = match existing {
                    Some(id) => {
                        tx.execute(
                            "UPDATE cookie_sets SET name = ?1, cookies = ?2, ua = ?3 WHERE id = ?4",
                            params![name, cookies, ua, id],
                        )?;
                        id
                    }
                    None => {
                        tx.execute(
                            "INSERT INTO cookie_sets (user_id, name, cookies, ua, created_at) \
                             VALUES (NULL, ?1, ?2, ?3, ?4)",
                            params![name, cookies, ua, now],
                        )?;
                        tx.last_insert_rowid()
                    }
                };
                keep.push(id);
            }
            let globals: Vec<i64> = tx
                .prepare("SELECT id FROM cookie_sets WHERE user_id IS NULL")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for id in globals.into_iter().filter(|id| !keep.contains(id)) {
                tx.execute("DELETE FROM cookie_sets WHERE id = ?1", [id])?;
            }
            Ok(())
        })
        .await
    }

    /// Sets usable by a user: their own (oldest first), then the global ones.
    pub async fn list_cookie_sets(self: &Arc<Self>, user_id: i64) -> Result<Vec<CookieSet>> {
        self.call(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COOKIE_SET_COLUMNS} FROM cookie_sets \
                 WHERE user_id = ?1 OR user_id IS NULL ORDER BY user_id IS NULL, id"
            ))?;
            let rows = stmt
                .query_map([user_id], CookieSet::from_row)?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
        .await
    }

    /// A set the user may use (own or global).
    pub async fn usable_cookie_set(
        self: &Arc<Self>,
        user_id: i64,
        id: i64,
    ) -> Result<Option<CookieSet>> {
        self.call(move |conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {COOKIE_SET_COLUMNS} FROM cookie_sets \
                         WHERE id = ?1 AND (user_id = ?2 OR user_id IS NULL)"
                    ),
                    params![id, user_id],
                    CookieSet::from_row,
                )
                .optional()?)
        })
        .await
    }

    /// Store cookies from `/login` and make them the user's default set.
    ///
    /// Identical cookies update the existing set in place (keeping account
    /// links and, unless `name` is given, its name). New cookies get `name`
    /// (or "default"), suffixed with a number when it is taken.
    pub async fn save_login(
        self: &Arc<Self>,
        user_id: i64,
        cookies: &str,
        ua: &str,
        name: Option<&str>,
    ) -> Result<CookieSet> {
        let (cookies, ua) = (cookies.to_string(), ua.to_string());
        let name = name.map(str::to_string);
        self.transaction(move |tx| {
            let existing: Option<i64> = tx
                .query_row(
                    "SELECT id FROM cookie_sets WHERE user_id = ?1 AND cookies = ?2",
                    params![user_id, cookies],
                    |r| r.get(0),
                )
                .optional()?;
            let id = match existing {
                Some(id) => {
                    tx.execute(
                        "UPDATE cookie_sets SET ua = ?1 WHERE id = ?2",
                        params![ua, id],
                    )?;
                    if let Some(name) = &name {
                        let name = unique_set_name(tx, user_id, name, Some(id))?;
                        tx.execute(
                            "UPDATE cookie_sets SET name = ?1 WHERE id = ?2",
                            params![name, id],
                        )?;
                    }
                    id
                }
                None => {
                    let name =
                        unique_set_name(tx, user_id, name.as_deref().unwrap_or("default"), None)?;
                    tx.execute(
                        "INSERT INTO cookie_sets (user_id, name, cookies, ua, created_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![user_id, name, cookies, ua, unix_now()],
                    )?;
                    tx.last_insert_rowid()
                }
            };
            tx.execute(
                "UPDATE users SET default_cookie_set_id = ?1 WHERE id = ?2",
                params![id, user_id],
            )?;
            Ok(tx.query_row(
                &format!("SELECT {COOKIE_SET_COLUMNS} FROM cookie_sets WHERE id = ?1"),
                [id],
                CookieSet::from_row,
            )?)
        })
        .await
    }

    /// Rename one of the user's own sets; names are unique per user.
    pub async fn rename_cookie_set(
        self: &Arc<Self>,
        user_id: i64,
        id: i64,
        name: &str,
    ) -> Result<()> {
        let name = name.to_string();
        self.call(move |conn| {
            let res = conn.execute(
                "UPDATE cookie_sets SET name = ?1 WHERE id = ?2 AND user_id = ?3",
                params![name, id, user_id],
            );
            match res {
                Ok(1) => Ok(()),
                Ok(_) => bail!("cookie set not found"),
                Err(e) if is_unique_violation(&e) => bail!("a set named {name:?} already exists"),
                Err(e) => Err(e.into()),
            }
        })
        .await
    }

    /// Delete one of the user's own sets. Accounts linked to it fall back to
    /// Auto; if it was the default, the newest remaining set takes over.
    pub async fn delete_cookie_set(self: &Arc<Self>, user_id: i64, id: i64) -> Result<()> {
        self.transaction(move |tx| {
            let n = tx.execute(
                "DELETE FROM cookie_sets WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
            )?;
            ensure!(n == 1, "cookie set not found");
            tx.execute(
                "UPDATE users SET default_cookie_set_id = \
                 (SELECT id FROM cookie_sets WHERE user_id = ?1 ORDER BY id DESC LIMIT 1) \
                 WHERE id = ?1 AND default_cookie_set_id IS NULL",
                [user_id],
            )?;
            Ok(())
        })
        .await
    }

    /// The user's own default credentials (never a global set).
    pub async fn own_credentials(self: &Arc<Self>, user_id: i64) -> Result<Option<Credentials>> {
        self.call(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT cs.cookies, cs.ua FROM users u \
                     JOIN cookie_sets cs ON cs.id = u.default_cookie_set_id WHERE u.id = ?1",
                    [user_id],
                    |r| {
                        Ok(Credentials {
                            cookies: r.get(0)?,
                            ua: r.get(1)?,
                        })
                    },
                )
                .optional()?)
        })
        .await
    }

    /// Credentials for a user-level request: own default, else the first
    /// global set, else anonymous.
    pub async fn user_credentials(self: &Arc<Self>, user_id: i64) -> Result<Credentials> {
        self.call(move |conn| {
            resolve(
                conn,
                "SELECT cs.cookies, cs.ua FROM users u JOIN cookie_sets cs ON cs.id = COALESCE(
                    u.default_cookie_set_id,
                    (SELECT id FROM cookie_sets WHERE user_id IS NULL ORDER BY id LIMIT 1))
                 WHERE u.id = ?1",
                user_id,
            )
        })
        .await
    }

    /// Credentials for checking an account: its linked set, else the user's
    /// default, else the first global set, else anonymous.
    pub async fn account_credentials(self: &Arc<Self>, account_id: i64) -> Result<Credentials> {
        self.call(move |conn| {
            resolve(
                conn,
                "SELECT cs.cookies, cs.ua FROM accounts a JOIN users u ON u.id = a.user_id
                 JOIN cookie_sets cs ON cs.id = COALESCE(
                    a.cookie_set_id,
                    u.default_cookie_set_id,
                    (SELECT id FROM cookie_sets WHERE user_id IS NULL ORDER BY id LIMIT 1))
                 WHERE a.id = ?1 AND a.anonymous = 0",
                account_id,
            )
        })
        .await
    }

    // ---------- accounts ----------

    /// Start tracking `username` with the user's defaults. Only posts newer
    /// than now are delivered (no backfill).
    pub async fn add_account(self: &Arc<Self>, user: &User, username: &str) -> Result<Account> {
        let (user_id, interval, s) = (user.id, user.interval_secs, user.settings);
        let username = username.to_lowercase();
        self.call(move |conn| {
            let now = unix_now();
            let res = conn.execute(
                "INSERT INTO accounts (user_id, username, interval_secs, send_posts, \
                 send_stories, send_videos, track_stats, last_post_ts, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
                params![
                    user_id,
                    username,
                    interval,
                    s.send_posts,
                    s.send_stories,
                    s.send_videos,
                    s.track_stats,
                    now
                ],
            );
            match res {
                Ok(_) => {}
                Err(e) if is_unique_violation(&e) => {
                    bail!("{username} is already being tracked")
                }
                Err(e) => return Err(e.into()),
            }
            Ok(conn.query_row(
                &format!("SELECT {ACCOUNT_COLUMNS} FROM accounts a WHERE a.id = ?1"),
                [conn.last_insert_rowid()],
                Account::from_row,
            )?)
        })
        .await
    }

    /// An account owned by `user_id`.
    pub async fn account(self: &Arc<Self>, user_id: i64, id: i64) -> Result<Option<Account>> {
        self.call(move |conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {ACCOUNT_COLUMNS} FROM accounts a WHERE a.id = ?1 AND a.user_id = ?2"
                    ),
                    params![id, user_id],
                    Account::from_row,
                )
                .optional()?)
        })
        .await
    }

    pub async fn is_tracked(self: &Arc<Self>, user_id: i64, username: &str) -> Result<bool> {
        let username = username.to_lowercase();
        self.call(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT 1 FROM accounts WHERE user_id = ?1 AND username = ?2",
                    params![user_id, username],
                    |_| Ok(()),
                )
                .optional()?
                .is_some())
        })
        .await
    }

    pub async fn list_accounts(self: &Arc<Self>, user_id: i64) -> Result<Vec<Account>> {
        self.call(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {ACCOUNT_COLUMNS} FROM accounts a WHERE a.user_id = ?1 ORDER BY a.username"
            ))?;
            let rows = stmt
                .query_map([user_id], Account::from_row)?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
        .await
    }

    /// Active accounts whose poll interval has elapsed, least recently checked first.
    pub async fn due_accounts(self: &Arc<Self>, now: i64) -> Result<Vec<DueAccount>> {
        self.call(move |conn| {
            query_due_accounts(
                conn,
                "a.is_active = 1 AND a.last_checked_at + a.interval_secs <= ?1",
                [now],
            )
        })
        .await
    }

    /// All active accounts (ignoring poll intervals), least recently checked first.
    pub async fn active_accounts(self: &Arc<Self>) -> Result<Vec<DueAccount>> {
        self.call(move |conn| query_due_accounts(conn, "a.is_active = 1", []))
            .await
    }

    pub async fn remove_account(self: &Arc<Self>, user_id: i64, id: i64) -> Result<()> {
        self.update_account(user_id, id, "DELETE FROM accounts", [])
            .await
    }

    pub async fn set_account_active(
        self: &Arc<Self>,
        user_id: i64,
        id: i64,
        active: bool,
    ) -> Result<()> {
        self.update_account(
            user_id,
            id,
            "UPDATE accounts SET is_active = ?3",
            [active.into()],
        )
        .await
    }

    pub async fn set_account_interval(
        self: &Arc<Self>,
        user_id: i64,
        id: i64,
        secs: i64,
    ) -> Result<()> {
        ensure!(secs >= MIN_INTERVAL_SECS, "interval too short");
        self.update_account(
            user_id,
            id,
            "UPDATE accounts SET interval_secs = ?3",
            [secs.into()],
        )
        .await
    }

    pub async fn toggle_account_setting(
        self: &Arc<Self>,
        user_id: i64,
        id: i64,
        t: Toggle,
    ) -> Result<()> {
        let col = t.column();
        self.update_account(
            user_id,
            id,
            &format!("UPDATE accounts SET {col} = NOT {col}"),
            [],
        )
        .await
    }

    /// Choose which cookies an account uses; linked sets must be usable by the user.
    pub async fn set_account_cookies(
        self: &Arc<Self>,
        user_id: i64,
        id: i64,
        choice: CookieChoice,
    ) -> Result<()> {
        if let CookieChoice::Set(set_id) = choice {
            ensure!(
                self.usable_cookie_set(user_id, set_id).await?.is_some(),
                "cookie set not found"
            );
        }
        let (set, anonymous) = match choice {
            CookieChoice::Auto => (None, false),
            CookieChoice::Anonymous => (None, true),
            CookieChoice::Set(s) => (Some(s), false),
        };
        self.update_account(
            user_id,
            id,
            "UPDATE accounts SET cookie_set_id = ?3, anonymous = ?4",
            [set.into(), anonymous.into()],
        )
        .await
    }

    /// Run `<sql> WHERE id = ?1 AND user_id = ?2` with extra params `?3..`.
    async fn update_account<const N: usize>(
        self: &Arc<Self>,
        user_id: i64,
        id: i64,
        sql: &str,
        extra: [rusqlite::types::Value; N],
    ) -> Result<()> {
        let sql = format!("{sql} WHERE id = ?1 AND user_id = ?2");
        self.call(move |conn| {
            let mut values: Vec<rusqlite::types::Value> = vec![id.into(), user_id.into()];
            values.extend(extra);
            let n = conn.execute(&sql, rusqlite::params_from_iter(values))?;
            ensure!(n == 1, "account not found");
            Ok(())
        })
        .await
    }

    /// Store the latest profile data on the account.
    pub async fn update_account_profile(self: &Arc<Self>, id: i64, p: &Profile) -> Result<()> {
        let p = p.clone();
        self.call(move |conn| {
            conn.execute(
                "UPDATE accounts SET ig_user_id = ?1, full_name = ?2, followers = ?3, \
                 following = ?4, posts = ?5, is_private = ?6 WHERE id = ?7",
                params![
                    p.id,
                    p.full_name,
                    p.followers,
                    p.following,
                    p.posts,
                    p.is_private,
                    id
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Mark a successful check: stamp the time and clear any error.
    pub async fn finish_check(self: &Arc<Self>, id: i64, now: i64) -> Result<()> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE accounts SET last_checked_at = ?1, error = NULL WHERE id = ?2",
                params![now, id],
            )?;
            Ok(())
        })
        .await
    }

    /// Record a failed check. The time is stamped too, so a failing account
    /// is retried on its normal interval instead of every tick.
    pub async fn fail_check(self: &Arc<Self>, id: i64, now: i64, error: &str) -> Result<()> {
        let error = error.to_string();
        self.call(move |conn| {
            conn.execute(
                "UPDATE accounts SET last_checked_at = ?1, error = ?2 WHERE id = ?3",
                params![now, error, id],
            )?;
            Ok(())
        })
        .await
    }

    // ---------- stats ----------

    /// Append a stats row unless the counters are unchanged since the last one.
    pub async fn record_stats(
        self: &Arc<Self>,
        account_id: i64,
        ts: i64,
        p: &Profile,
    ) -> Result<()> {
        let (followers, following, posts) = (p.followers, p.following, p.posts);
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO stats (account_id, ts, followers, following, posts) \
                 SELECT ?1, ?2, ?3, ?4, ?5 WHERE NOT EXISTS ( \
                    SELECT 1 FROM (SELECT followers, following, posts FROM stats \
                                   WHERE account_id = ?1 ORDER BY ts DESC LIMIT 1) last \
                    WHERE last.followers = ?3 AND last.following = ?4 AND last.posts = ?5)",
                params![account_id, ts, followers, following, posts],
            )?;
            Ok(())
        })
        .await
    }

    /// Most recent stats rows, newest first.
    pub async fn stats_history(
        self: &Arc<Self>,
        account_id: i64,
        limit: usize,
    ) -> Result<Vec<Stat>> {
        self.call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT ts, followers, following, posts FROM stats \
                 WHERE account_id = ?1 ORDER BY ts DESC LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![account_id, limit as i64], |r| {
                    Ok(Stat {
                        ts: r.get(0)?,
                        followers: r.get(1)?,
                        following: r.get(2)?,
                        posts: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
        .await
    }

    // ---------- delivery dedup ----------

    pub async fn is_delivered(
        self: &Arc<Self>,
        account_id: i64,
        kind: MediaKind,
        key: &str,
    ) -> Result<bool> {
        let key = key.to_string();
        self.call(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT 1 FROM delivered WHERE account_id = ?1 AND kind = ?2 AND media_key = ?3",
                    params![account_id, kind.as_str(), key],
                    |_| Ok(()),
                )
                .optional()?
                .is_some())
        })
        .await
    }

    /// Remember a delivery; for posts also advance the account's post watermark.
    pub async fn mark_delivered(
        self: &Arc<Self>,
        account_id: i64,
        kind: MediaKind,
        key: &str,
        post_ts: Option<i64>,
    ) -> Result<()> {
        let key = key.to_string();
        self.transaction(move |tx| {
            tx.execute(
                "INSERT OR IGNORE INTO delivered (account_id, kind, media_key, ts) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![account_id, kind.as_str(), key, unix_now()],
            )?;
            if let Some(ts) = post_ts {
                tx.execute(
                    "UPDATE accounts SET last_post_ts = MAX(last_post_ts, ?1) WHERE id = ?2",
                    params![ts, account_id],
                )?;
            }
            Ok(())
        })
        .await
    }
}

// ---------- helpers ----------

fn init_schema(conn: &mut Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    match version {
        SCHEMA_VERSION => Ok(()),
        1 => {
            let tx = conn.transaction()?;
            tx.execute_batch("ALTER TABLE accounts ADD COLUMN is_private INTEGER;")?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
            Ok(())
        }
        0 => {
            let has_tables: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table')",
                [],
                |r| r.get(0),
            )?;
            ensure!(
                !has_tables,
                "the database was created by an older, incompatible gra version; \
                 move it away or point db_path to a new file"
            );
            let tx = conn.transaction()?;
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
            Ok(())
        }
        v => bail!("database schema v{v} is not supported (expected v{SCHEMA_VERSION})"),
    }
}

/// Run a credentials query; no row means anonymous.
fn resolve(conn: &Connection, sql: &str, id: i64) -> Result<Credentials> {
    Ok(conn
        .query_row(sql, [id], |r| {
            Ok(Credentials {
                cookies: r.get(0)?,
                ua: r.get(1)?,
            })
        })
        .optional()?
        .unwrap_or_default())
}

/// `base`, or `base 2`, `base 3`, … — the first name the user doesn't have yet.
fn unique_set_name(
    tx: &Transaction,
    user_id: i64,
    base: &str,
    except: Option<i64>,
) -> Result<String> {
    let taken = |name: &str| -> rusqlite::Result<bool> {
        tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM cookie_sets WHERE user_id = ?1 \
             AND name = ?2 COLLATE NOCASE AND id IS NOT ?3)",
            params![user_id, name, except],
            |r| r.get(0),
        )
    };
    let mut name = base.to_string();
    let mut n = 2;
    while taken(&name)? {
        name = format!("{base} {n}");
        n += 1;
    }
    Ok(name)
}

fn query_due_accounts<P: rusqlite::Params>(
    conn: &Connection,
    where_clause: &str,
    params: P,
) -> Result<Vec<DueAccount>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {ACCOUNT_COLUMNS}, u.tg_chat_id FROM accounts a \
         JOIN users u ON u.id = a.user_id \
         WHERE {where_clause} \
         ORDER BY a.last_checked_at"
    ))?;
    let rows = stmt
        .query_map(params, |row| {
            Ok(DueAccount {
                account: Account::from_row(row)?,
                chat_id: row.get("tg_chat_id")?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

fn is_unique_violation(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if f.code == ErrorCode::ConstraintViolation)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_ON: Settings = Settings {
        send_posts: true,
        send_stories: true,
        send_videos: true,
        track_stats: true,
    };

    fn profile(followers: i64) -> Profile {
        Profile {
            id: "1".into(),
            username: "u".into(),
            full_name: None,
            followers,
            following: 2,
            posts: 3,
            is_private: false,
        }
    }

    async fn setup() -> (Arc<Db>, User) {
        let db = Db::open(":memory:").unwrap();
        let user = db.get_or_create_user(42, 7, 1800, ALL_ON).await.unwrap();
        (db, user)
    }

    #[tokio::test]
    async fn user_is_created_once() {
        let (db, u) = setup().await;
        let again = db.get_or_create_user(42, 7, 600, ALL_ON).await.unwrap();
        assert_eq!(u.id, again.id);
        assert_eq!(again.interval_secs, 1800, "existing user keeps settings");
        db.toggle_user_setting(u.id, Toggle::Videos).await.unwrap();
        db.set_user_interval(u.id, 900).await.unwrap();
        let u = db.user(u.id).await.unwrap();
        assert!(!u.settings.send_videos);
        assert_eq!(u.interval_secs, 900);
    }

    #[tokio::test]
    async fn account_crud_and_ownership() {
        let (db, u) = setup().await;
        let other = db.get_or_create_user(43, 8, 1800, ALL_ON).await.unwrap();
        let acc = db.add_account(&u, "TestUser").await.unwrap();
        assert_eq!(acc.username, "testuser");
        assert_eq!(acc.cookies, CookieChoice::Auto);
        assert!(db.add_account(&u, "testuser").await.is_err());
        assert!(db.is_tracked(u.id, "TESTUSER").await.unwrap());

        assert!(db.account(other.id, acc.id).await.unwrap().is_none());
        assert!(
            db.set_account_interval(other.id, acc.id, 900)
                .await
                .is_err()
        );
        assert!(db.remove_account(other.id, acc.id).await.is_err());

        db.set_account_interval(u.id, acc.id, 900).await.unwrap();
        db.toggle_account_setting(u.id, acc.id, Toggle::Stories)
            .await
            .unwrap();
        let acc = db.account(u.id, acc.id).await.unwrap().unwrap();
        assert_eq!(acc.interval_secs, 900);
        assert!(!acc.settings.send_stories);

        db.remove_account(u.id, acc.id).await.unwrap();
        assert!(db.account(u.id, acc.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn stats_skip_unchanged_counters() {
        let (db, u) = setup().await;
        let acc = db.add_account(&u, "u").await.unwrap();
        db.record_stats(acc.id, 100, &profile(10)).await.unwrap();
        db.record_stats(acc.id, 200, &profile(10)).await.unwrap();
        db.record_stats(acc.id, 300, &profile(12)).await.unwrap();
        let h = db.stats_history(acc.id, 10).await.unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!((h[0].ts, h[0].followers), (300, 12));
    }

    #[tokio::test]
    async fn delivered_dedup_and_watermark() {
        let (db, u) = setup().await;
        let acc = db.add_account(&u, "u").await.unwrap();
        assert!(
            !db.is_delivered(acc.id, MediaKind::Post, "AbC")
                .await
                .unwrap()
        );
        let ts = acc.last_post_ts + 50;
        db.mark_delivered(acc.id, MediaKind::Post, "AbC", Some(ts))
            .await
            .unwrap();
        db.mark_delivered(acc.id, MediaKind::Post, "AbC", Some(ts - 100))
            .await
            .unwrap();
        assert!(
            db.is_delivered(acc.id, MediaKind::Post, "AbC")
                .await
                .unwrap()
        );
        assert!(
            !db.is_delivered(acc.id, MediaKind::Story, "AbC")
                .await
                .unwrap()
        );
        let acc = db.account(u.id, acc.id).await.unwrap().unwrap();
        assert_eq!(acc.last_post_ts, ts, "watermark never moves backwards");
    }

    #[tokio::test]
    async fn due_accounts_respect_interval_and_pause() {
        let (db, u) = setup().await;
        let acc = db.add_account(&u, "u").await.unwrap();
        db.set_account_interval(u.id, acc.id, 300).await.unwrap();
        let due = db.due_accounts(1_000_000).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].chat_id, 42);
        db.finish_check(acc.id, 1_000_000).await.unwrap();
        assert!(db.due_accounts(1_000_299).await.unwrap().is_empty());
        assert_eq!(db.active_accounts().await.unwrap().len(), 1);
        assert_eq!(db.due_accounts(1_000_300).await.unwrap().len(), 1);
        db.set_account_active(u.id, acc.id, false).await.unwrap();
        assert!(db.due_accounts(1_000_400).await.unwrap().is_empty());
        assert!(db.active_accounts().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn credentials_resolution_chain() {
        let (db, u) = setup().await;
        let acc = db.add_account(&u, "x").await.unwrap();
        assert!(db.account_credentials(acc.id).await.unwrap().is_anonymous());

        db.sync_global_cookie_sets(&[GlobalCookieSet {
            name: "owner".into(),
            cookies: "sessionid=GLOBAL".into(),
            ua: String::new(),
        }])
        .await
        .unwrap();
        let c = db.account_credentials(acc.id).await.unwrap();
        assert_eq!(c.cookies, "sessionid=GLOBAL");
        assert!(db.own_credentials(u.id).await.unwrap().is_none());

        let mine = db
            .save_login(u.id, "sessionid=MINE", "UA/1", None)
            .await
            .unwrap();
        assert_eq!(mine.name, "default");
        assert_eq!(
            db.account_credentials(acc.id).await.unwrap().cookies,
            "sessionid=MINE"
        );

        let other = db
            .save_login(u.id, "sessionid=WORK", "UA/2", Some("work"))
            .await
            .unwrap();
        db.set_default_cookie_set(u.id, mine.id).await.unwrap();
        db.set_account_cookies(u.id, acc.id, CookieChoice::Set(other.id))
            .await
            .unwrap();
        let c = db.account_credentials(acc.id).await.unwrap();
        assert_eq!(
            (c.cookies.as_str(), c.ua.as_str()),
            ("sessionid=WORK", "UA/2")
        );

        db.set_account_cookies(u.id, acc.id, CookieChoice::Anonymous)
            .await
            .unwrap();
        assert!(db.account_credentials(acc.id).await.unwrap().is_anonymous());

        // Deleting the linked set falls back to Auto (the user default).
        db.set_account_cookies(u.id, acc.id, CookieChoice::Set(other.id))
            .await
            .unwrap();
        db.delete_cookie_set(u.id, other.id).await.unwrap();
        let acc = db.account(u.id, acc.id).await.unwrap().unwrap();
        assert_eq!(acc.cookies, CookieChoice::Auto);
        assert_eq!(
            db.account_credentials(acc.id).await.unwrap().cookies,
            "sessionid=MINE"
        );

        // Deleting the default promotes nothing when no own set is left -> global.
        db.delete_cookie_set(u.id, mine.id).await.unwrap();
        assert_eq!(
            db.account_credentials(acc.id).await.unwrap().cookies,
            "sessionid=GLOBAL"
        );

        // Removing the global set from the config removes it from the database.
        db.sync_global_cookie_sets(&[]).await.unwrap();
        assert!(db.account_credentials(acc.id).await.unwrap().is_anonymous());
    }

    #[tokio::test]
    async fn foreign_cookie_sets_are_rejected() {
        let (db, u) = setup().await;
        let other = db.get_or_create_user(43, 8, 1800, ALL_ON).await.unwrap();
        let theirs = db
            .save_login(other.id, "sessionid=T", "", None)
            .await
            .unwrap();
        let acc = db.add_account(&u, "x").await.unwrap();
        assert!(
            db.set_account_cookies(u.id, acc.id, CookieChoice::Set(theirs.id))
                .await
                .is_err()
        );
        assert!(db.set_default_cookie_set(u.id, theirs.id).await.is_err());
        assert!(db.delete_cookie_set(u.id, theirs.id).await.is_err());
        assert!(db.rename_cookie_set(u.id, theirs.id, "mine").await.is_err());
    }

    #[tokio::test]
    async fn save_login_names_and_dedup() {
        let (db, u) = setup().await;
        let a = db.save_login(u.id, "sessionid=A", "", None).await.unwrap();
        let b = db.save_login(u.id, "sessionid=B", "", None).await.unwrap();
        assert_eq!((a.name.as_str(), b.name.as_str()), ("default", "default 2"));
        // Same cookies again: updated in place, name kept.
        let a2 = db
            .save_login(u.id, "sessionid=A", "UA/9", None)
            .await
            .unwrap();
        assert_eq!(
            (a2.id, a2.name.as_str(), a2.ua.as_str()),
            (a.id, "default", "UA/9")
        );
        assert_eq!(
            db.user(u.id).await.unwrap().default_cookie_set_id,
            Some(a.id)
        );
        assert!(db.rename_cookie_set(u.id, b.id, "DEFAULT").await.is_err());
        db.rename_cookie_set(u.id, b.id, "work").await.unwrap();
        assert_eq!(db.list_cookie_sets(u.id).await.unwrap().len(), 2);
    }

    #[test]
    fn rejects_legacy_database() {
        let dir = std::env::temp_dir().join(format!("gra-legacy-{}.db", std::process::id()));
        let path = dir.to_str().unwrap();
        {
            let conn = Connection::open(path).unwrap();
            conn.execute_batch("CREATE TABLE users (id INTEGER PRIMARY KEY);")
                .unwrap();
        }
        let err = Db::open(path).err().expect("legacy db must be rejected");
        assert!(format!("{err:#}").contains("older"));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn migrates_v1_database_to_v2() {
        let dir = std::env::temp_dir().join(format!("gra-v1-{}.db", std::process::id()));
        let path = dir.to_str().unwrap();
        let _ = std::fs::remove_file(path);
        {
            let conn = Connection::open(path).unwrap();
            conn.execute_batch(
                "CREATE TABLE users (
                    id INTEGER PRIMARY KEY, tg_chat_id INTEGER NOT NULL UNIQUE, tg_user_id INTEGER NOT NULL,
                    default_cookie_set_id INTEGER, interval_secs INTEGER NOT NULL,
                    send_posts INTEGER NOT NULL, send_stories INTEGER NOT NULL,
                    send_videos INTEGER NOT NULL, track_stats INTEGER NOT NULL, created_at INTEGER NOT NULL
                );
                CREATE TABLE cookie_sets (
                    id INTEGER PRIMARY KEY, user_id INTEGER, name TEXT NOT NULL,
                    cookies TEXT NOT NULL, ua TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL
                );
                CREATE TABLE accounts (
                    id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, username TEXT NOT NULL,
                    ig_user_id TEXT, full_name TEXT, followers INTEGER, following INTEGER, posts INTEGER,
                    interval_secs INTEGER NOT NULL, send_posts INTEGER NOT NULL, send_stories INTEGER NOT NULL,
                    send_videos INTEGER NOT NULL, track_stats INTEGER NOT NULL, cookie_set_id INTEGER,
                    anonymous INTEGER NOT NULL DEFAULT 0, is_active INTEGER NOT NULL DEFAULT 1,
                    last_checked_at INTEGER NOT NULL DEFAULT 0, last_post_ts INTEGER NOT NULL,
                    error TEXT, created_at INTEGER NOT NULL, UNIQUE (user_id, username)
                );
                CREATE TABLE stats (account_id INTEGER NOT NULL, ts INTEGER NOT NULL, followers INTEGER NOT NULL, following INTEGER NOT NULL, posts INTEGER NOT NULL);
                CREATE TABLE delivered (account_id INTEGER NOT NULL, kind TEXT NOT NULL, media_key TEXT NOT NULL, ts INTEGER NOT NULL, PRIMARY KEY (account_id, kind, media_key)) WITHOUT ROWID;
                PRAGMA user_version = 1;"
            ).unwrap();
        }
        let db = Db::open(path).unwrap();
        let user = db.get_or_create_user(42, 7, 1800, ALL_ON).await.unwrap();
        let acc = db.add_account(&user, "privuser").await.unwrap();
        assert_eq!(acc.is_private, None);
        let mut p = profile(10);
        p.is_private = true;
        db.update_account_profile(acc.id, &p).await.unwrap();
        let updated = db.account(user.id, acc.id).await.unwrap().unwrap();
        assert_eq!(updated.is_private, Some(true));
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn toggle_keys_roundtrip() {
        for t in Toggle::ALL {
            assert_eq!(t.key().parse::<Toggle>().unwrap(), t);
        }
        assert!("nope".parse::<Toggle>().is_err());
    }
}

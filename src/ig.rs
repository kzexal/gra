//! Instagram access: profiles, posts, stories, the following list and media
//! downloads, bound to one set of credentials.

use crate::config::Config;
use anyhow::{Context, Result, bail};
use instagram::clean::{clean_media_item, clean_profile, clean_story, parse_cookies};
use instagram::client::Client as ApiClient;
use instagram::models::{MediaItem, Source, StoryItem};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;
use wreq_util::Emulation;

/// Referer sent with CDN downloads.
const CDN_REFERER: &str = "https://www.instagram.com/";
/// Upper bound on following-list pages fetched in one go.
const MAX_FOLLOWING_PAGES: usize = 20;

/// Cookies + User-Agent used for Instagram requests. Empty cookies = anonymous.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Credentials {
    /// Normalized `k=v; k2=v2` cookie string.
    pub cookies: String,
    /// Browser User-Agent; empty uses [`instagram::UA_DEFAULT`].
    pub ua: String,
}

impl Credentials {
    pub fn anonymous() -> Self {
        Self::default()
    }

    pub fn is_anonymous(&self) -> bool {
        self.cookies.is_empty()
    }

    pub fn user_agent(&self) -> &str {
        if self.ua.is_empty() {
            instagram::UA_DEFAULT
        } else {
            &self.ua
        }
    }

    pub fn identity(&self) -> CookieIdentity {
        CookieIdentity::of(&self.cookies)
    }
}

/// Who a cookie string logs in as.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CookieIdentity {
    /// Instagram numeric user id (`ds_user_id`).
    pub user_id: Option<String>,
    /// Whether a `sessionid` cookie is present.
    pub has_session: bool,
}

impl CookieIdentity {
    pub fn of(cookies: &str) -> Self {
        let map = parse_cookies(cookies);
        Self {
            user_id: map.get("ds_user_id").cloned(),
            has_session: map.contains_key("sessionid"),
        }
    }

    /// Both `ds_user_id` and `sessionid` are present.
    pub fn is_complete(&self) -> bool {
        self.user_id.is_some() && self.has_session
    }
}

/// Public profile data and counters.
#[derive(Clone, Debug)]
pub struct Profile {
    pub id: String,
    pub username: String,
    pub full_name: Option<String>,
    pub followers: i64,
    pub following: i64,
    pub posts: i64,
    pub is_private: bool,
}

/// One entry of a "following" list.
#[derive(Clone, Debug)]
pub struct Followee {
    pub username: String,
    pub full_name: Option<String>,
    pub is_private: bool,
}

/// Result of a size-capped download.
pub enum Download {
    Bytes(Vec<u8>),
    TooLarge,
}

/// A scraping session bound to one set of credentials.
pub struct IgSession {
    api: ApiClient,
    http: wreq::Client,
    base_url: String,
    cookie_header: String,
    csrf_token: Option<String>,
    page_delay: Duration,
}

impl IgSession {
    pub fn new(cfg: &Config, creds: &Credentials) -> Result<Self> {
        let cookies = parse_cookies(&creds.cookies);
        let mut api = ApiClient::with_base(creds.user_agent(), &cookies, &cfg.ig_base_url)?;
        api.page_delay_ms = cfg.ig_delay_ms;
        let http = wreq::Client::builder()
            .emulation(Emulation::Chrome149)
            .timeout(Duration::from_secs(cfg.http_timeout_secs))
            .user_agent(creds.user_agent())
            .build()
            .context("building Instagram HTTP client")?;
        Ok(Self {
            api,
            http,
            base_url: cfg.ig_base_url.trim_end_matches('/').to_string(),
            cookie_header: creds.cookies.clone(),
            csrf_token: cookies.get("csrftoken").cloned(),
            page_delay: Duration::from_millis(cfg.ig_delay_ms),
        })
    }

    /// Profile info with follower/following/post counts.
    pub async fn profile(&self, username: &str) -> Result<Profile> {
        let raw = self.api.get_profile(username).await?;
        let p = clean_profile(&raw);
        let Some(id) = p.id.filter(|id| !id.is_empty()) else {
            bail!("profile @{username} has no id (blocked or not found?)");
        };
        Ok(Profile {
            id,
            username: p.username.unwrap_or_else(|| username.to_string()),
            full_name: p.full_name.filter(|n| !n.is_empty()),
            followers: p.followers.unwrap_or(0),
            following: p.following.unwrap_or(0),
            posts: p.posts_count.unwrap_or(0),
            is_private: p.is_private.unwrap_or(false),
        })
    }

    /// Latest posts, paginated up to `want` items.
    pub async fn recent_posts(
        &self,
        user_id: &str,
        username: &str,
        want: usize,
    ) -> Result<Vec<MediaItem>> {
        let feed = self
            .api
            .get_feed(user_id, username, Some(want as u64), &[], false)
            .await?;
        Ok(feed
            .items
            .iter()
            .map(|p| clean_media_item(p, Source::Posts, None))
            .collect())
    }

    /// Currently active stories (needs cookies of an account that can see them).
    pub async fn active_stories(&self, user_id: &str, username: &str) -> Result<Vec<StoryItem>> {
        let raw = self.api.get_stories(user_id, username).await?;
        Ok(raw
            .iter()
            .map(|it| clean_story(it, Some(username)))
            .collect())
    }

    /// Accounts followed by `user_id` (requires a logged-in session).
    pub async fn following(&self, user_id: &str, limit: usize) -> Result<Vec<Followee>> {
        #[derive(Deserialize)]
        struct Page {
            #[serde(default)]
            users: Vec<Entry>,
            #[serde(default)]
            big_list: bool,
            next_max_id: Option<Value>,
        }
        #[derive(Deserialize)]
        struct Entry {
            #[serde(default)]
            username: String,
            full_name: Option<String>,
            #[serde(default)]
            is_private: bool,
        }

        let url = format!("{}/api/v1/friendships/{user_id}/following/", self.base_url);
        let referer = format!("{}/", self.base_url);
        let mut out = Vec::new();
        let mut max_id: Option<String> = None;
        for page_no in 0..MAX_FOLLOWING_PAGES {
            if page_no > 0 && !self.page_delay.is_zero() {
                tokio::time::sleep(self.page_delay).await;
            }
            let mut params = vec![("count", "100".to_string())];
            if let Some(m) = &max_id {
                params.push(("max_id", m.clone()));
            }
            let mut req = self
                .http
                .get(&url)
                .query(&params)
                .header("X-IG-App-ID", instagram::IG_APP_ID)
                .header("X-Requested-With", "XMLHttpRequest")
                .header("Referer", &referer)
                .header("Cookie", &self.cookie_header);
            if let Some(c) = &self.csrf_token {
                req = req.header("X-CSRFToken", c);
            }
            let resp = req
                .send()
                .await
                .map_err(wreq::Error::without_uri)
                .context("requesting following list")?;
            let status = resp.status();
            let body = resp.text().await.context("reading following list")?;
            if status.as_u16() == 429 {
                bail!("Instagram rate limit (HTTP 429), try again later");
            }
            if !status.is_success() {
                let msg = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|v| v.get("message")?.as_str().map(str::to_string))
                    .unwrap_or_else(|| "unexpected response".into());
                bail!("following list failed (HTTP {status}): {msg}");
            }
            let page: Page =
                serde_json::from_str(&body).context("decoding following list response")?;
            for u in page.users.into_iter().filter(|u| !u.username.is_empty()) {
                out.push(Followee {
                    username: u.username,
                    full_name: u.full_name.filter(|n| !n.is_empty()),
                    is_private: u.is_private,
                });
                if out.len() >= limit {
                    return Ok(out);
                }
            }
            max_id = page.next_max_id.and_then(|v| match v {
                Value::String(s) => Some(s),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            });
            if !page.big_list || max_id.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// Download media from the CDN, refusing bodies larger than `max_bytes`.
    pub async fn download(&self, url: &str, max_bytes: usize) -> Result<Download> {
        let resp = self
            .http
            .get(url)
            .header("Referer", CDN_REFERER)
            .send()
            .await
            .map_err(wreq::Error::without_uri)
            .context("downloading media")?;
        let status = resp.status();
        if !status.is_success() {
            bail!("media download failed (HTTP {status})");
        }
        if resp
            .content_length()
            .is_some_and(|len| len > max_bytes as u64)
        {
            return Ok(Download::TooLarge);
        }
        let bytes = resp.bytes().await.context("reading media body")?;
        if bytes.len() > max_bytes {
            return Ok(Download::TooLarge);
        }
        Ok(Download::Bytes(bytes.to_vec()))
    }
}

/// Read cookies from a config/CLI value: `file:<path>` loads the file, any
/// other value is parsed directly.
pub fn read_cookies(value: &str) -> Result<String> {
    match value.strip_prefix("file:") {
        Some(path) => {
            let path = path.trim();
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("reading cookie file {path}"))?;
            parse_cookies_input(&raw)
        }
        None => parse_cookies_input(value),
    }
}

/// Normalize user-supplied cookies into a `k=v; k2=v2` string.
///
/// Accepts raw pairs, Netscape `cookies.txt` content, or a Cookie-Editor
/// style table (rows like `|name|value|domain|path|expires|...|`).
pub fn parse_cookies_input(input: &str) -> Result<String> {
    let lines: Vec<&str> = input
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        bail!("empty input");
    }

    let is_table = lines
        .iter()
        .any(|l| l.starts_with('|') && l.split('|').count() >= 7);
    let is_netscape = lines
        .iter()
        .any(|l| !l.starts_with('#') && l.split('\t').count() == 7);

    let candidates: Vec<(String, String)> = if is_table {
        lines
            .iter()
            .filter(|l| l.starts_with('|'))
            .filter_map(|l| {
                let cells: Vec<&str> = l.split('|').map(str::trim).collect();
                let name = cells.get(1)?.trim_matches('"');
                let value = cells.get(2)?.trim_matches('"');
                // Skip header/separator rows (`|---|`, `| Name |`).
                (name.len() > 2 && !name.contains(' ') && !name.starts_with('-'))
                    .then(|| (name.to_string(), value.to_string()))
            })
            .collect()
    } else if is_netscape {
        lines
            .iter()
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| {
                let cells: Vec<&str> = l.split('\t').collect();
                (cells.len() == 7)
                    .then(|| (cells[5].trim().to_string(), cells[6].trim().to_string()))
            })
            .collect()
    } else {
        lines
            .join(" ")
            .split(';')
            .filter_map(|chunk| {
                let (k, v) = chunk.split_once('=')?;
                Some((
                    k.trim().trim_matches('"').to_string(),
                    v.trim().trim_matches('"').to_string(),
                ))
            })
            .collect()
    };

    let mut seen = HashSet::new();
    let pairs: Vec<String> = candidates
        .into_iter()
        .filter(|(k, v)| !k.is_empty() && !v.is_empty() && seen.insert(k.clone()))
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    if pairs.is_empty() {
        bail!(
            "could not parse cookies — send them as 'k=v; k2=v2', a cookies.txt file, \
             or a cookie table"
        );
    }
    Ok(pairs.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_kv_string() {
        let out = parse_cookies_input(" a = 1; b=\"2 3\" ; c=4 ; a=dup").unwrap();
        assert_eq!(out, "a=1; b=2 3; c=4");
    }

    #[test]
    fn parse_netscape_file() {
        let raw = "# Netscape HTTP Cookie File\n\
.instagram.com\tTRUE\t/\tTRUE\t0\tcsrftoken\tAAAA\n\
.instagram.com\tTRUE\t/\tFALSE\t123\tsessionid\tBBBB\n";
        let out = parse_cookies_input(raw).unwrap();
        assert_eq!(out, "csrftoken=AAAA; sessionid=BBBB");
    }

    #[test]
    fn parse_cookie_editor_table() {
        let raw = "\
|   |   |   |   |   |   |   |   |   |   |   |   |   |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
|csrftoken|FAKEcsrftokenVALUE1234567890ab|.instagram.com|/|2027-02-06T15:55:55.808Z|41||✓||||Medium|
|ds_user_id|98765432101|.instagram.com|/|2026-11-08T15:55:55.809Z|21||✓|None|||Medium|
";
        let out = parse_cookies_input(raw).unwrap();
        assert_eq!(
            out,
            "csrftoken=FAKEcsrftokenVALUE1234567890ab; ds_user_id=98765432101"
        );
    }

    #[test]
    fn parse_rejects_junk() {
        assert!(parse_cookies_input("hello world").is_err());
        assert!(parse_cookies_input("").is_err());
        assert!(parse_cookies_input("  \n ").is_err());
        assert!(parse_cookies_input("a=").is_err());
    }

    #[test]
    fn cookie_identity() {
        let id = CookieIdentity::of("ds_user_id=98765432101; sessionid=x%3Ay");
        assert_eq!(id.user_id.as_deref(), Some("98765432101"));
        assert!(id.is_complete());
        let id = CookieIdentity::of("csrftoken=z");
        assert_eq!(id, CookieIdentity::default());
    }

    #[test]
    fn credentials_default_user_agent() {
        let c = Credentials::anonymous();
        assert!(c.is_anonymous());
        assert_eq!(c.user_agent(), instagram::UA_DEFAULT);
    }
}

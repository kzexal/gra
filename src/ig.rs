use crate::config::Config;
use anyhow::{Context, Result, bail};
use instagram::clean::{clean_media_item, clean_profile, clean_story, parse_cookies};
use instagram::client::Client as IgClient;
use instagram::models::{MediaItem, Source, StoryItem};
use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;
use wreq_util::Emulation;

/// Max media bytes Telegram accepts (multipart upload).
pub const MAX_UPLOAD_BYTES: usize = 50 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct IgAccountInfo {
    pub id: String,
    pub username: String,
    pub full_name: Option<String>,
    pub bio: Option<String>,
    pub followers: i64,
    pub following: i64,
    pub posts: i64,
    pub is_private: bool,
    pub avatar: Option<String>,
}

#[derive(Clone, Debug)]
pub struct IgFollow {
    pub username: String,
    pub full_name: Option<String>,
    pub is_private: bool,
}

/// A scraping session bound to one user's cookies and user-agent.
pub struct IgSession {
    pub ua: String,
    pub cookies: String,
    base_url: String,
    page_delay_ms: u64,
    http_timeout: Duration,
}

impl IgSession {
    pub fn new(ua: String, cookies: String, cfg: &Config) -> Self {
        Self {
            ua,
            cookies,
            base_url: cfg.ig_base_url.clone(),
            page_delay_ms: cfg.ig_delay_ms,
            http_timeout: Duration::from_secs(cfg.http_timeout_secs.max(10)),
        }
    }

    pub fn cookies_map(&self) -> HashMap<String, String> {
        parse_cookies(&self.cookies)
    }

    pub fn client(&self) -> Result<IgClient> {
        let mut c = IgClient::with_base(&self.ua, &self.cookies_map(), &self.base_url)?;
        c.page_delay_ms = self.page_delay_ms;
        Ok(c)
    }

    fn http(&self) -> Result<wreq::Client> {
        Ok(wreq::Client::builder()
            .emulation(Emulation::Chrome131)
            .timeout(self.http_timeout)
            .user_agent(&self.ua)
            .build()?)
    }

    /// Profile info + follower/following/post counts.
    pub async fn account_info(&self, username: &str) -> Result<IgAccountInfo> {
        let raw = self.client()?.get_profile(username).await?;
        let p = clean_profile(&raw);
        let id = p.id.clone().unwrap_or_default();
        if id.is_empty() {
            bail!("profile has no id (blocked?)");
        }
        Ok(IgAccountInfo {
            id,
            username: p.username.unwrap_or_else(|| username.to_string()),
            full_name: p.full_name,
            bio: p.biography,
            followers: p.followers.unwrap_or(0),
            following: p.following.unwrap_or(0),
            posts: p.posts_count.unwrap_or(0),
            is_private: p.is_private.unwrap_or(false),
            avatar: p.profile_pic_url_hd.or(p.profile_pic_url),
        })
    }

    /// Latest posts (paginated up to `want` items).
    pub async fn recent_posts(
        &self,
        user_id: &str,
        username: &str,
        want: usize,
    ) -> Result<Vec<MediaItem>> {
        let feed = self
            .client()?
            .get_feed(user_id, username, Some(want as u64), &[], false)
            .await?;
        Ok(feed
            .items
            .iter()
            .map(|p| clean_media_item(p, Source::Posts, None))
            .collect())
    }

    /// Currently active stories (requires cookies + following).
    pub async fn active_stories(&self, user_id: &str, username: &str) -> Result<Vec<StoryItem>> {
        let raw = self.client()?.get_stories(user_id, username).await?;
        Ok(raw
            .iter()
            .map(|it| clean_story(it, Some(username)))
            .collect())
    }

    /// Accounts the user follows (from the cookie session), paginated.
    pub async fn following_list(&self, user_id: &str, limit: usize) -> Result<Vec<IgFollow>> {
        self.friends(user_id, "following", limit).await
    }

    async fn friends(&self, user_id: &str, kind: &str, limit: usize) -> Result<Vec<IgFollow>> {
        let http = self.http()?;
        let cookies = self.cookies_map();
        let csrf = cookies.get("csrftoken").cloned();
        let cookie_hdr = cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        let mut out: Vec<IgFollow> = Vec::new();
        let mut max_id: Option<String> = None;
        for _page in 0..20 {
            let mut params: Vec<(String, String)> = vec![("count".to_string(), "100".to_string())];
            if let Some(m) = &max_id {
                params.push(("max_id".to_string(), m.clone()));
            }
            let mut req = http
                .get(format!(
                    "{}/api/v1/friendships/{user_id}/{kind}/",
                    self.base_url
                ))
                .query(&params)
                .header("X-IG-App-ID", instagram::IG_APP_ID)
                .header("X-Requested-With", "XMLHttpRequest")
                .header("Referer", "https://www.instagram.com/".to_string())
                .header("Cookie", &cookie_hdr);
            if let Some(c) = &csrf {
                req = req.header("X-CSRFToken", c);
            }
            let resp = req.send().await?;
            let status = resp.status();
            let data: Value = resp.json().await?;
            if status != 200 {
                let msg = data
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("error");
                if status == 429 {
                    bail!("rate limited (429), try again later");
                }
                bail!("friendships {kind} failed (HTTP {status}): {msg}");
            }
            if let Some(users) = data.get("users").and_then(|u| u.as_array()) {
                for u in users {
                    let username = u
                        .get("username")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    if username.is_empty() {
                        continue;
                    }
                    out.push(IgFollow {
                        username,
                        full_name: u
                            .get("full_name")
                            .and_then(|x| x.as_str())
                            .map(str::to_string),
                        is_private: u
                            .get("is_private")
                            .and_then(|x| x.as_bool())
                            .unwrap_or(false),
                    });
                    if out.len() >= limit {
                        return Ok(out);
                    }
                }
            }
            let more = data
                .get("big_list")
                .and_then(|b| b.as_bool())
                .unwrap_or(false);
            max_id = data
                .get("next_max_id")
                .and_then(|m| m.as_str())
                .map(str::to_string);
            if !more || max_id.is_none() {
                break;
            }
            if self.page_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.page_delay_ms)).await;
            }
        }
        Ok(out)
    }

    /// Download media bytes (CDN URLs).
    pub async fn download(&self, url: &str) -> Result<Vec<u8>> {
        let resp = self
            .http()?
            .get(url)
            .header("Referer", "https://www.instagram.com/")
            .send()
            .await
            .with_context(|| format!("downloading {url:.80}"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .with_context(|| format!("reading body of {url:.80}"))?;
        if !status.is_success() {
            bail!("download failed (HTTP {status})");
        }
        Ok(bytes.to_vec())
    }
}

/// Parse user-supplied cookies into a normalized `k=v; k2=v2` string.
/// Accepts: raw pairs, Netscape cookies.txt content, or a Cookie-Editor
/// table (rows like `|name|value|domain|path|expires|...|`).
pub fn parse_cookies_input(input: &str) -> Result<String> {
    let input = input.trim();
    if input.is_empty() {
        bail!("empty input");
    }
    let lines: Vec<&str> = input
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        bail!("empty input");
    }

    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    let is_table = lines
        .iter()
        .any(|l| l.starts_with('|') && l.split('|').count() >= 7);
    let is_netscape = lines
        .iter()
        .any(|l| !l.starts_with('#') && l.contains('\t') && l.split('\t').count() == 7);

    if is_table {
        for line in &lines {
            if !line.starts_with('|') {
                continue;
            }
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            if cells.len() < 3 {
                continue;
            }
            let name = cells[1].trim_matches('"');
            let value = cells[2].trim_matches('"');
            if name.is_empty() || name.len() <= 2 || name.contains(' ') || value.is_empty() {
                continue; // header row / junk
            }
            if seen.insert(name.to_string()) {
                pairs.push((name.to_string(), value.to_string()));
            }
        }
    } else if is_netscape {
        for line in &lines {
            if line.starts_with('#') {
                continue;
            }
            let cells: Vec<&str> = line.split('\t').collect();
            if cells.len() != 7 {
                continue;
            }
            let (name, value) = (cells[5].trim(), cells[6].trim());
            if name.is_empty() || value.is_empty() {
                continue;
            }
            if seen.insert(name.to_string()) {
                pairs.push((name.to_string(), value.to_string()));
            }
        }
    } else {
        for chunk in lines.join(" ").split(';') {
            let kv: Vec<&str> = chunk.splitn(2, '=').collect();
            if kv.len() != 2 {
                continue;
            }
            let name = kv[0].trim().trim_matches('"');
            let value = kv[1].trim().trim_matches('"');
            if name.is_empty() || value.is_empty() {
                continue;
            }
            if seen.insert(name.to_string()) {
                pairs.push((name.to_string(), value.to_string()));
            }
        }
    }

    if pairs.is_empty() {
        bail!(
            "could not parse cookies — send them as 'k=v; k2=v2', a cookies.txt file, \
             or a cookie table"
        );
    }
    let out = pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    Ok(out)
}

/// `(ds_user_id, has_sessionid)` if present in the stored cookies.
pub fn cookie_account(cookies: &str) -> (Option<String>, bool) {
    let map = parse_cookies(cookies);
    let id = map.get("ds_user_id").cloned();
    let session = map.contains_key("sessionid");
    (id, session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_kv_string() {
        let out = parse_cookies_input(" a = 1; b=\"2 3\" ; c=4 ").unwrap();
        assert_eq!(out, "a=1; b=2 3; c=4");
    }

    #[test]
    fn parse_netscape_file() {
        let raw = "# Netscape HTTP Cookie File\n\
.instagram.com\tTRUE\t/\tTRUE\t0\tcsrftoken\tAAAA\n\
.instagram.com\tTRUE\t/\tFALSE\t123\tsessionid\tBBBB\n";
        let out = parse_cookies_input(raw).unwrap();
        assert!(out.contains("csrftoken=AAAA"));
        assert!(out.contains("sessionid=BBBB"));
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
        assert!(out.contains("csrftoken=FAKEcsrftokenVALUE1234567890ab"));
        assert!(out.contains("ds_user_id=98765432101"));
        assert!(!out.contains("name"));
    }

    #[test]
    fn parse_rejects_junk() {
        assert!(parse_cookies_input("hello world").is_err());
        assert!(parse_cookies_input("").is_err());
        assert!(parse_cookies_input("a=").is_err());
    }

    #[test]
    fn cookie_account_extracts_id() {
        let c = "ds_user_id=98765432101; sessionid=x%3Ay";
        assert_eq!(cookie_account(c), (Some("98765432101".into()), true));
        let c2 = "csrftoken=z";
        assert_eq!(cookie_account(c2), (None, false));
    }
}

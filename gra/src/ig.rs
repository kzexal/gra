//! Instagram access: profiles, posts, stories, the following list and media
//! downloads, bound to one set of credentials.
//!
//! When `ig_base_url` points to `https://www.instagram.com`, profile, post, and
//! story fetches are delegated to the Python Playwright sidecar (`fetcher/fetch.py`)
//! via `tokio::process::Command`. Non-production base URLs (e.g. wiremock in
//! integration tests) continue to use the HTTP client directly.

use crate::config::Config;
use anyhow::{Context, Result, bail};
use instagram::clean::{clean_media_item, clean_profile, clean_story, parse_cookies};
use instagram::client::Client as ApiClient;
use instagram::models::{CarouselEntry, ImageInfo, MediaItem, Source, StoryItem, VideoInfo};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{debug, warn};
use wreq_util::Emulation;

/// Referer sent with CDN downloads.
const CDN_REFERER: &str = "https://www.instagram.com/";
/// Upper bound on following-list pages fetched in one go.
const MAX_FOLLOWING_PAGES: usize = 20;
/// Default post window requested from the Playwright fetcher.
const DEFAULT_FETCH_LIMIT: usize = 24;
/// Production Instagram base URL that triggers Playwright sidecar mode.
const PROD_IG_BASE_URL: &str = "https://www.instagram.com";

/// Returned when `fetch.py` reports that the saved browser session expired or hit a challenge.
#[derive(Debug)]
pub struct SessionExpiredError {
    pub username: String,
    pub message: String,
}

impl fmt::Display for SessionExpiredError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Instagram session expired while checking @{}: {}",
            self.username, self.message
        )
    }
}

impl std::error::Error for SessionExpiredError {}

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

#[derive(Clone, Debug)]
struct CachedFetch {
    limit: usize,
    profile: Profile,
    posts: Vec<MediaItem>,
    stories: Vec<StoryItem>,
}

#[derive(Deserialize)]
struct FetchOutput {
    status: String,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    profile: Option<FetchProfile>,
    #[serde(default)]
    posts: Vec<FetchPost>,
    #[serde(default)]
    stories: Vec<FetchStory>,
    #[serde(default)]
    warning: Option<String>,
}

#[derive(Deserialize)]
struct FetchProfile {
    id: String,
    username: String,
    #[serde(default)]
    full_name: String,
    #[serde(default)]
    is_private: bool,
    #[serde(default)]
    followers: i64,
    #[serde(default)]
    following: i64,
    #[serde(default)]
    posts: i64,
}

#[derive(Deserialize)]
struct FetchCarouselItem {
    index: usize,
    #[serde(default)]
    is_video: bool,
    #[serde(default)]
    image_url: Option<String>,
    #[serde(default)]
    video_url: Option<String>,
}

#[derive(Deserialize)]
struct FetchPost {
    id: String,
    shortcode: String,
    #[serde(default)]
    is_video: bool,
    #[serde(default)]
    caption: Option<String>,
    #[serde(default)]
    timestamp: Option<i64>,
    #[serde(default)]
    permalink: String,
    #[serde(default)]
    media_urls: Vec<String>,
    #[serde(default)]
    local_files: Vec<String>,
    #[serde(default)]
    like_count: Option<i64>,
    #[serde(default)]
    comment_count: Option<i64>,
    #[serde(default)]
    view_count: Option<i64>,
    #[serde(default)]
    play_count: Option<i64>,
    #[serde(default)]
    product_type: Option<String>,
    #[serde(default)]
    image_url: Option<String>,
    #[serde(default)]
    video_url: Option<String>,
    #[serde(default)]
    carousel: Vec<FetchCarouselItem>,
}

#[derive(Deserialize)]
struct FetchStory {
    id: String,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    is_video: bool,
    #[serde(default)]
    timestamp: Option<i64>,
    #[serde(default)]
    expiring_at: Option<i64>,
    #[serde(default)]
    caption: Option<String>,
    #[serde(default)]
    image_url: Option<String>,
    #[serde(default)]
    video_url: Option<String>,
    #[serde(default)]
    media_url: Option<String>,
    #[serde(default)]
    local_file: Option<String>,
}

/// A scraping session bound to one set of credentials.
pub struct IgSession {
    api: ApiClient,
    http: wreq::Client,
    base_url: String,
    use_playwright: bool,
    root_dir: PathBuf,
    timeout: Duration,
    cookie_header: String,
    csrf_token: Option<String>,
    page_delay: Duration,
    cached: Mutex<HashMap<String, CachedFetch>>,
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
        let base_url = cfg.ig_base_url.trim_end_matches('/').to_string();
        let use_playwright = base_url == PROD_IG_BASE_URL;
        Ok(Self {
            api,
            http,
            base_url,
            use_playwright,
            root_dir: resolve_root_dir(),
            timeout: Duration::from_secs(cfg.http_timeout_secs),
            cookie_header: creds.cookies.clone(),
            csrf_token: cookies.get("csrftoken").cloned(),
            page_delay: Duration::from_millis(cfg.ig_delay_ms),
            cached: Mutex::new(HashMap::new()),
        })
    }

    fn python_bin(&self) -> PathBuf {
        let venv_win = self.root_dir.join("fetcher/.venv/Scripts/python.exe");
        if venv_win.exists() {
            return venv_win;
        }
        let venv_unix = self.root_dir.join("fetcher/.venv/bin/python");
        if venv_unix.exists() {
            return venv_unix;
        }
        PathBuf::from("python")
    }

    fn fetch_script(&self) -> PathBuf {
        self.root_dir.join("fetcher/fetch.py")
    }

    async fn fetch_via_playwright(&self, username: &str, limit: usize) -> Result<CachedFetch> {
        let key = username.trim().trim_start_matches('@').to_lowercase();
        {
            let guard = self.cached.lock().await;
            if let Some(hit) = guard.get(&key)
                && hit.limit >= limit
            {
                return Ok(hit.clone());
            }
        }

        let script = self.fetch_script();
        if !script.exists() {
            bail!("Playwright fetcher script not found at {}", script.display());
        }

        let mut cmd = Command::new(self.python_bin());
        cmd.arg(&script)
            .arg("--username")
            .arg(&key)
            .arg("--limit")
            .arg(limit.to_string())
            .kill_on_drop(true);

        let output = tokio::time::timeout(self.timeout, cmd.output())
            .await
            .with_context(|| format!("fetch.py timed out after {}s for @{key}", self.timeout.as_secs()))?
            .with_context(|| format!("spawning fetch.py for @{key}"))?;

        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.trim().is_empty() {
            debug!("fetch.py stderr (@{key}): {}", stderr.trim());
        }

        let stdout = String::from_utf8(output.stdout)
            .with_context(|| format!("fetch.py stdout for @{key} was not valid UTF-8"))?;
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            bail!(
                "fetch.py produced empty stdout for @{key} (exit {:?}): {}",
                output.status.code(),
                stderr.trim()
            );
        }

        let parsed = parse_fetch_output(trimmed, &key)?;
        if let Some(warn_msg) = &parsed.warning {
            warn!("fetch.py warning for @{key}: {warn_msg}");
        }

        let cached = CachedFetch {
            limit,
            profile: parsed.profile,
            posts: parsed.posts,
            stories: parsed.stories,
        };
        self.cached.lock().await.insert(key, cached.clone());
        Ok(cached)
    }

    /// Profile info with follower/following/post counts.
    pub async fn profile(&self, username: &str) -> Result<Profile> {
        if self.use_playwright {
            return Ok(self
                .fetch_via_playwright(username, DEFAULT_FETCH_LIMIT)
                .await?
                .profile);
        }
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
        if self.use_playwright {
            let mut posts = self.fetch_via_playwright(username, want).await?.posts;
            posts.truncate(want);
            return Ok(posts);
        }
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

    /// Currently active stories (needs a logged-in session that can see them).
    pub async fn active_stories(&self, user_id: &str, username: &str) -> Result<Vec<StoryItem>> {
        if self.use_playwright {
            return Ok(self
                .fetch_via_playwright(username, DEFAULT_FETCH_LIMIT)
                .await?
                .stories);
        }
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

    /// Download media from the CDN (or local tmp file), refusing bodies larger than `max_bytes`.
    pub async fn download(&self, url: &str, max_bytes: usize) -> Result<Download> {
        if let Some(local_path) = local_path_from_source(url) {
            return read_and_cleanup_local(&local_path, max_bytes);
        }

        match self.download_direct(url, max_bytes).await {
            Ok(dl) => Ok(dl),
            Err(direct_err) if self.use_playwright => {
                debug!(
                    "direct CDN download failed ({direct_err:#}), retrying via Playwright session"
                );
                self.download_via_playwright(url, max_bytes).await
            }
            Err(e) => Err(e),
        }
    }

    async fn download_direct(&self, url: &str, max_bytes: usize) -> Result<Download> {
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

    async fn download_via_playwright(&self, url: &str, max_bytes: usize) -> Result<Download> {
        let script = self.fetch_script();
        if !script.exists() {
            bail!("Playwright fetcher script not found at {}", script.display());
        }
        let tmp_dir = self.root_dir.join("tmp");
        std::fs::create_dir_all(&tmp_dir)
            .with_context(|| format!("creating tmp dir {}", tmp_dir.display()))?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let out_path = tmp_dir.join(format!("gra_dl_{stamp}.bin"));

        let mut cmd = Command::new(self.python_bin());
        cmd.arg(&script)
            .arg("--download-url")
            .arg(url)
            .arg("--out")
            .arg(&out_path)
            .kill_on_drop(true);

        let output = tokio::time::timeout(self.timeout, cmd.output()).await;
        let res = match output {
            Ok(Ok(out)) => {
                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    Err(anyhow::anyhow!(
                        "Playwright media download failed: {} {}",
                        stdout.trim(),
                        stderr.trim()
                    ))
                } else {
                    read_and_cleanup_local(&out_path, max_bytes)
                }
            }
            Ok(Err(e)) => Err(e).context("spawning fetch.py --download-url"),
            Err(_) => Err(anyhow::anyhow!("fetch.py --download-url timed out")),
        };
        let _ = std::fs::remove_file(&out_path);
        res
    }
}

struct ParsedFetch {
    profile: Profile,
    posts: Vec<MediaItem>,
    stories: Vec<StoryItem>,
    warning: Option<String>,
}

fn parse_fetch_output(raw_json: &str, expected_username: &str) -> Result<ParsedFetch> {
    let out: FetchOutput =
        serde_json::from_str(raw_json).context("decoding JSON output from fetch.py")?;
    match out.status.as_str() {
        "ok" => {
            let Some(p) = out.profile else {
                bail!("fetch.py returned status 'ok' without profile object");
            };
            let profile = Profile {
                id: p.id,
                username: p.username.clone(),
                full_name: (!p.full_name.is_empty()).then_some(p.full_name),
                followers: p.followers,
                following: p.following,
                posts: p.posts,
                is_private: p.is_private,
            };
            let posts = out.posts.into_iter().map(map_fetch_post).collect();
            let stories = out
                .stories
                .into_iter()
                .map(|s| map_fetch_story(s, &profile.username))
                .collect();
            Ok(ParsedFetch {
                profile,
                posts,
                stories,
                warning: out.warning.filter(|w| !w.trim().is_empty()),
            })
        }
        "session_expired" => Err(anyhow::Error::new(SessionExpiredError {
            username: out
                .username
                .unwrap_or_else(|| expected_username.to_string()),
            message: out
                .message
                .unwrap_or_else(|| "Redirected to login or challenge page".to_string()),
        })),
        "error" => {
            let msg = out.message.unwrap_or_else(|| "unknown error".to_string());
            bail!("fetch.py error: {msg}");
        }
        other => bail!("unexpected fetch.py status {other:?}"),
    }
}

fn map_fetch_post(p: FetchPost) -> MediaItem {
    let mut carousel = Vec::new();
    if !p.carousel.is_empty() {
        for c in p.carousel {
            let local = p.local_files.get(c.index).cloned();
            let img_url = if !c.is_video {
                local.clone().or(c.image_url)
            } else {
                c.image_url
            };
            let vid_url = if c.is_video {
                local.or(c.video_url)
            } else {
                c.video_url
            };
            carousel.push(CarouselEntry {
                index: c.index,
                media_type: if c.is_video { "video".into() } else { "photo".into() },
                image: img_url.map(|url| ImageInfo {
                    url,
                    width: None,
                    height: None,
                }),
                video: vid_url.map(|url| VideoInfo {
                    url,
                    width: None,
                    height: None,
                    duration: None,
                }),
                accessibility_caption: None,
            });
        }
    } else if p.media_urls.len() > 1 {
        for (idx, murl) in p.media_urls.iter().enumerate() {
            let chosen = p
                .local_files
                .get(idx)
                .cloned()
                .unwrap_or_else(|| murl.clone());
            let entry_is_video = looks_like_video(murl);
            carousel.push(CarouselEntry {
                index: idx,
                media_type: if entry_is_video {
                    "video".into()
                } else {
                    "photo".into()
                },
                image: (!entry_is_video).then(|| ImageInfo {
                    url: chosen.clone(),
                    width: None,
                    height: None,
                }),
                video: entry_is_video.then(|| VideoInfo {
                    url: chosen,
                    width: None,
                    height: None,
                    duration: None,
                }),
                accessibility_caption: None,
            });
        }
    }

    let first_local = p.local_files.first().cloned();
    let first_media = p.media_urls.first().cloned();
    let (image, video) = if carousel.is_empty() {
        if p.is_video {
            let v_url = first_local.or(p.video_url).or(first_media);
            let i_url = p.image_url;
            (
                i_url.map(|url| ImageInfo {
                    url,
                    width: None,
                    height: None,
                }),
                v_url.map(|url| VideoInfo {
                    url,
                    width: None,
                    height: None,
                    duration: None,
                }),
            )
        } else {
            let i_url = first_local.or(p.image_url).or(first_media);
            (
                i_url.map(|url| ImageInfo {
                    url,
                    width: None,
                    height: None,
                }),
                None,
            )
        }
    } else {
        (None, None)
    };

    let media_type = if !carousel.is_empty() {
        "carousel".to_string()
    } else if p.is_video {
        "video".to_string()
    } else {
        "photo".to_string()
    };

    let carousel_len = (!carousel.is_empty()).then_some(carousel.len() as i64);
    MediaItem {
        shortcode: p.shortcode,
        url: p.permalink,
        source: "posts".to_string(),
        pk: Some(p.id),
        media_type,
        product_type: p.product_type,
        timestamp: p.timestamp,
        datetime: None,
        caption: p.caption,
        accessibility_caption: None,
        like_count: p.like_count,
        comment_count: p.comment_count,
        view_count: p.view_count,
        play_count: p.play_count,
        media_repost_count: None,
        is_paid_partnership: None,
        location: None,
        owner: None,
        dimensions: None,
        image,
        video,
        carousel,
        carousel_media_count: carousel_len,
    }
}

fn map_fetch_story(s: FetchStory, username: &str) -> StoryItem {
    let media_fallback = s.local_file.or(s.media_url);
    let (image_url, video_url) = if s.is_video {
        (s.image_url, s.video_url.or(media_fallback))
    } else {
        (s.image_url.or(media_fallback), s.video_url)
    };
    let story_url = s
        .url
        .unwrap_or_else(|| format!("https://www.instagram.com/stories/{username}/{}/", s.id));
    StoryItem {
        id: Some(s.id),
        code: s.code,
        url: Some(story_url),
        media_type: if s.is_video {
            "video".into()
        } else {
            "photo".into()
        },
        timestamp: s.timestamp,
        datetime: None,
        expiring_at: s.expiring_at,
        caption: s.caption,
        has_audio: None,
        music_metadata: None,
        viewer_count: None,
        dimensions: None,
        image: image_url.map(|url| ImageInfo {
            url,
            width: None,
            height: None,
        }),
        video: video_url.map(|url| VideoInfo {
            url,
            width: None,
            height: None,
            duration: None,
        }),
    }
}

fn looks_like_video(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains(".mp4") || lower.contains("video")
}

fn local_path_from_source(source: &str) -> Option<PathBuf> {
    if let Some(rest) = source.strip_prefix("file://") {
        return Some(PathBuf::from(rest));
    }
    if !source.starts_with("http://") && !source.starts_with("https://") {
        let p = PathBuf::from(source);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn read_and_cleanup_local(path: &Path, max_bytes: usize) -> Result<Download> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("reading media metadata {}", path.display()))?;
    if meta.len() > max_bytes as u64 {
        let _ = std::fs::remove_file(path);
        return Ok(Download::TooLarge);
    }
    let bytes = std::fs::read(path)
        .with_context(|| format!("reading temporary media file {}", path.display()))?;
    let _ = std::fs::remove_file(path);
    if bytes.len() > max_bytes {
        return Ok(Download::TooLarge);
    }
    Ok(Download::Bytes(bytes))
}

fn resolve_root_dir() -> PathBuf {
    if let Ok(env_root) = std::env::var("GRA_ROOT") {
        let candidate = PathBuf::from(env_root);
        if candidate.join("fetcher/fetch.py").exists() {
            return candidate;
        }
    }
    if let Ok(cwd) = std::env::current_dir()
        && let Some(found) = find_fetcher_root(&cwd)
    {
        return found;
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
        && let Some(found) = find_fetcher_root(parent)
    {
        return found;
    }
    PathBuf::from(".")
}

fn find_fetcher_root(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    for _ in 0..5 {
        let dir = cur?;
        if dir.join("fetcher/fetch.py").exists() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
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

    #[test]
    fn parse_fetch_ok_json() {
        let json = r#"{
            "status": "ok",
            "profile": {
                "id": "51469374998",
                "username": "yenmachboduong",
                "full_name": "10 Kg",
                "is_private": false,
                "followers": 239,
                "following": 159
            },
            "posts": [
                {
                    "id": "345678901234567890",
                    "shortcode": "ABC123xyz",
                    "is_video": false,
                    "caption": "hello",
                    "timestamp": 1765500000,
                    "permalink": "https://www.instagram.com/p/ABC123xyz/",
                    "media_urls": ["https://cdn.example/1.jpg"],
                    "local_files": []
                }
            ],
            "stories": [
                {
                    "id": "999",
                    "url": "https://www.instagram.com/stories/yenmachboduong/999/",
                    "is_video": true,
                    "timestamp": 1765500100,
                    "media_url": "https://cdn.example/story.mp4"
                }
            ],
            "warning": null
        }"#;
        let parsed = parse_fetch_output(json, "yenmachboduong").unwrap();
        assert_eq!(parsed.profile.id, "51469374998");
        assert_eq!(parsed.profile.followers, 239);
        assert_eq!(parsed.posts.len(), 1);
        assert_eq!(parsed.posts[0].shortcode, "ABC123xyz");
        assert_eq!(
            parsed.posts[0].image.as_ref().unwrap().url,
            "https://cdn.example/1.jpg"
        );
        assert_eq!(parsed.stories.len(), 1);
        assert_eq!(
            parsed.stories[0].video.as_ref().unwrap().url,
            "https://cdn.example/story.mp4"
        );
    }

    #[test]
    fn parse_fetch_session_expired_json() {
        let json = r#"{
            "status": "session_expired",
            "username": "yenmachboduong",
            "message": "Redirected to login or challenge page"
        }"#;
        let err = parse_fetch_output(json, "yenmachboduong")
            .err()
            .expect("should error");
        let expired = err
            .downcast_ref::<SessionExpiredError>()
            .expect("should be SessionExpiredError");
        assert_eq!(expired.username, "yenmachboduong");
    }
}

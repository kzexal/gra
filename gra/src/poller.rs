//! Background scheduler: checks due accounts and delivers new posts/stories.
//!
//! Delivery is at-least-once per item. Media that can't be sent (too large,
//! videos disabled, upload rejected) falls back to the caption with a link; if
//! even that fails, the check errors and the item is retried next time.

use crate::config::Config;
use crate::db::{Account, Db, DueAccount, MediaKind as Kind};
use crate::ig::{Download, IgSession, SessionExpiredError};
use crate::render;
use crate::tg::{Media, MediaKind, Tg};
use crate::unix_now;
use anyhow::Result;
use instagram::models::{MediaItem, StoryItem};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{error, info, warn};

/// How many recent posts are fetched to find new ones.
const POSTS_WINDOW: usize = 24;
/// Production Instagram base URL (Playwright sidecar mode).
const PROD_IG_BASE_URL: &str = "https://www.instagram.com";

/// Random-looking delay between 10 and 25 seconds (inclusive) between account checks.
fn inter_check_delay() -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    Duration::from_secs(10 + u64::from(nanos % 16))
}

/// Run forever, checking due accounts every `tick_secs`.
pub async fn run(db: Arc<Db>, tg: Arc<Tg>, cfg: Arc<Config>) {
    let mut ticker = tokio::time::interval(Duration::from_secs(cfg.tick_secs));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let limit = Arc::new(Semaphore::new(cfg.max_concurrent_checks));
    let is_live_ig = cfg.ig_base_url.trim_end_matches('/') == PROD_IG_BASE_URL;
    loop {
        ticker.tick().await;
        let due = match db.due_accounts(unix_now()).await {
            Ok(due) => due,
            Err(e) => {
                error!("loading due accounts failed: {e:#}");
                continue;
            }
        };
        run_batch(&db, &tg, &cfg, due, &limit, is_live_ig).await;
    }
}

/// Check all active (or due) accounts once, then return.
pub async fn run_once(db: Arc<Db>, tg: Arc<Tg>, cfg: Arc<Config>, due_only: bool) -> Result<()> {
    let accounts = if due_only {
        db.due_accounts(unix_now()).await?
    } else {
        db.active_accounts().await?
    };
    info!("one-shot check started for {} account(s)", accounts.len());
    let limit = Arc::new(Semaphore::new(cfg.max_concurrent_checks));
    let is_live_ig = cfg.ig_base_url.trim_end_matches('/') == PROD_IG_BASE_URL;
    run_batch(&db, &tg, &cfg, accounts, &limit, is_live_ig).await;
    info!("one-shot check finished");
    Ok(())
}

async fn run_batch(
    db: &Arc<Db>,
    tg: &Arc<Tg>,
    cfg: &Arc<Config>,
    due: Vec<DueAccount>,
    limit: &Arc<Semaphore>,
    is_live_ig: bool,
) {
    let remaining = Arc::new(AtomicUsize::new(due.len()));
    let session_alert_sent = Arc::new(AtomicBool::new(false));
    let mut checks = JoinSet::new();
    for due in due {
        let (db, tg, cfg, limit, remaining, session_alert_sent) = (
            db.clone(),
            tg.clone(),
            cfg.clone(),
            limit.clone(),
            remaining.clone(),
            session_alert_sent.clone(),
        );
        checks.spawn(async move {
            let Ok(_permit) = limit.acquire_owned().await else {
                return;
            };
            process_with_alert(&db, &tg, &cfg, &due, &session_alert_sent).await;
            if is_live_ig && remaining.fetch_sub(1, Ordering::Relaxed) > 1 {
                let delay = inter_check_delay();
                info!("waiting {}s before next Instagram check", delay.as_secs());
                tokio::time::sleep(delay).await;
            }
        });
    }
    while let Some(res) = checks.join_next().await {
        if let Err(e) = res {
            error!("account check task panicked: {e}");
        }
    }
}

/// Check one account and record/report the outcome.
pub async fn process(db: &Arc<Db>, tg: &Tg, cfg: &Config, due: &DueAccount) {
    let session_alert_sent = AtomicBool::new(false);
    process_with_alert(db, tg, cfg, due, &session_alert_sent).await;
}

async fn process_with_alert(
    db: &Arc<Db>,
    tg: &Tg,
    cfg: &Config,
    due: &DueAccount,
    session_alert_sent: &AtomicBool,
) {
    if let Err(e) = check_account(db, tg, cfg, due).await {
        report_failure(db, tg, due, &e, session_alert_sent).await;
    }
}

/// Store the error and tell the user — once, when the account starts failing.
async fn report_failure(
    db: &Arc<Db>,
    tg: &Tg,
    due: &DueAccount,
    e: &anyhow::Error,
    session_alert_sent: &AtomicBool,
) {
    let acc = &due.account;
    let err = format!("{e:#}");
    error!("check of {} failed: {err}", acc.username);
    if let Err(e) = db
        .fail_check(acc.id, unix_now(), &render::truncate(&err, 200))
        .await
    {
        error!("storing check error failed: {e:#}");
    }
    if e.downcast_ref::<SessionExpiredError>().is_some() {
        if acc.error.is_none() && !session_alert_sent.swap(true, Ordering::SeqCst) {
            let text = format!(
                "🔐 <b>Instagram session expired</b>\nCheck for {} was redirected to login/challenge.\n\nRun <code>.\\fetcher\\.venv\\Scripts\\python.exe .\\fetcher\\fetch.py --login</code> to log in again.",
                render::ig_link(&acc.username)
            );
            if let Err(e) = tg.send_message(due.chat_id, &text, None, false).await {
                warn!("session-expired alert for {} not sent: {e:#}", acc.username);
            }
        }
        return;
    }
    if acc.error.is_none() {
        let text = format!(
            "⚠️ {} check failed\n<code>{}</code>\n\nI'll keep retrying on its interval.",
            render::ig_link(&acc.username),
            render::esc(&render::truncate(&err, 300))
        );
        if let Err(e) = tg.send_message(due.chat_id, &text, None, false).await {
            warn!("failure notice for {} not sent: {e:#}", acc.username);
        }
    }
}

/// One full check of an account: profile + stats, new posts, new stories.
pub async fn check_account(db: &Arc<Db>, tg: &Tg, cfg: &Config, due: &DueAccount) -> Result<()> {
    let acc = &due.account;
    let now = unix_now();
    let creds = db.account_credentials(acc.id).await?;
    let session = IgSession::new(cfg, &creds)?;

    let profile = session.profile(&acc.username).await?;
    if acc.is_private == Some(true) && !profile.is_private {
        let text = format!(
            "🔓 <b>Account is now public!</b>\n{} switched from private to public.\n👥 {} followers · 🖼 {} posts",
            render::ig_link(&acc.username),
            render::num(profile.followers),
            render::num(profile.posts)
        );
        if let Err(e) = tg.send_message(due.chat_id, &text, None, false).await {
            warn!("public-status notice for {} not sent: {e:#}", acc.username);
        }
    } else if acc.is_private == Some(false) && profile.is_private {
        let text = format!("🔒 {} switched to <b>private</b>.", render::ig_link(&acc.username));
        if let Err(e) = tg.send_message(due.chat_id, &text, None, false).await {
            warn!("private-status notice for {} not sent: {e:#}", acc.username);
        }
    }
    db.update_account_profile(acc.id, &profile).await?;
    if acc.settings.track_stats {
        db.record_stats(acc.id, now, &profile).await?;
    }

    let sender = Sender {
        tg,
        session: &session,
        cfg,
        chat_id: due.chat_id,
        acc,
    };
    if acc.settings.send_posts {
        let posts = session
            .recent_posts(&profile.id, &profile.username, POSTS_WINDOW)
            .await?;
        deliver_posts(db, &sender, posts).await?;
    }
    if acc.settings.send_stories
        && (!creds.is_anonymous() || cfg.ig_base_url.trim_end_matches('/') == PROD_IG_BASE_URL)
    {
        // Stories need a session that can see them; a failure here shouldn't
        // block posts and stats.
        match session.active_stories(&profile.id, &profile.username).await {
            Ok(stories) => deliver_stories(db, &sender, stories).await?,
            Err(e) => warn!("stories of {} unavailable: {e:#}", acc.username),
        }
    }

    db.finish_check(acc.id, now).await
}

/// Deliver posts newer than the watermark, oldest first, up to the per-check cap.
async fn deliver_posts(db: &Arc<Db>, sender: &Sender<'_>, posts: Vec<MediaItem>) -> Result<()> {
    let acc = sender.acc;
    let mut fresh: Vec<(i64, MediaItem)> = posts
        .into_iter()
        .filter(|p| !p.shortcode.is_empty())
        .filter_map(|p| {
            p.timestamp
                .filter(|ts| *ts > acc.last_post_ts)
                .map(|ts| (ts, p))
        })
        .collect();
    fresh.sort_by_key(|(ts, _)| *ts);

    let mut sent = 0;
    for (ts, item) in fresh {
        if db.is_delivered(acc.id, Kind::Post, &item.shortcode).await? {
            continue;
        }
        if sent == sender.cfg.max_send_per_check {
            break; // the rest goes out on the next check
        }
        sender.post(&item).await?;
        db.mark_delivered(acc.id, Kind::Post, &item.shortcode, Some(ts))
            .await?;
        sent += 1;
    }
    Ok(())
}

async fn deliver_stories(
    db: &Arc<Db>,
    sender: &Sender<'_>,
    mut stories: Vec<StoryItem>,
) -> Result<()> {
    let acc = sender.acc;
    stories.sort_by_key(|s| s.timestamp.unwrap_or(0));
    for story in stories {
        let Some(key) = story.id.clone().or_else(|| story.code.clone()) else {
            continue;
        };
        if db.is_delivered(acc.id, Kind::Story, &key).await? {
            continue;
        }
        sender.story(&story, &key).await?;
        db.mark_delivered(acc.id, Kind::Story, &key, None).await?;
    }
    Ok(())
}

/// Where a media file comes from and what it will be called.
struct Source {
    kind: MediaKind,
    url: String,
    filename: String,
}

/// Everything needed to deliver one account's media to its chat.
struct Sender<'a> {
    tg: &'a Tg,
    session: &'a IgSession,
    cfg: &'a Config,
    chat_id: i64,
    acc: &'a Account,
}

impl Sender<'_> {
    async fn post(&self, item: &MediaItem) -> Result<()> {
        let base = &item.shortcode;
        let file = |kind: MediaKind, suffix: &str| format!("{base}{suffix}.{}", kind.extension());
        let mut sources = Vec::new();
        if item.carousel.is_empty() {
            if let Some(v) = &item.video {
                sources.push(Source {
                    kind: MediaKind::Video,
                    url: v.url.clone(),
                    filename: file(MediaKind::Video, ""),
                });
            } else if let Some(img) = &item.image {
                sources.push(Source {
                    kind: MediaKind::Photo,
                    url: img.url.clone(),
                    filename: file(MediaKind::Photo, ""),
                });
            }
        } else {
            for e in &item.carousel {
                let suffix = format!("_{:02}", e.index);
                if let Some(v) = &e.video {
                    sources.push(Source {
                        kind: MediaKind::Video,
                        url: v.url.clone(),
                        filename: file(MediaKind::Video, &suffix),
                    });
                } else if let Some(img) = &e.image {
                    sources.push(Source {
                        kind: MediaKind::Photo,
                        url: img.url.clone(),
                        filename: file(MediaKind::Photo, &suffix),
                    });
                }
            }
        }
        let caption = render::post_caption(&self.acc.username, item);
        self.deliver(caption, sources).await
    }

    async fn story(&self, story: &StoryItem, key: &str) -> Result<()> {
        let source = match (&story.video, &story.image) {
            (Some(v), _) => Some((MediaKind::Video, v.url.clone())),
            (None, Some(img)) => Some((MediaKind::Photo, img.url.clone())),
            (None, None) => None,
        };
        let sources = source
            .map(|(kind, url)| Source {
                kind,
                url,
                filename: format!("{key}.{}", kind.extension()),
            })
            .into_iter()
            .collect();
        let caption = render::story_caption(&self.acc.username, story);
        self.deliver(caption, sources).await
    }

    /// Download what can be sent and upload it; fall back to a text message
    /// when nothing (or not everything) could be uploaded.
    async fn deliver(&self, caption: String, sources: Vec<Source>) -> Result<()> {
        let mut media = Vec::new();
        let mut skipped: Option<&str> = sources.is_empty().then_some("no media found");
        for src in sources {
            if src.kind == MediaKind::Video && !self.acc.settings.send_videos {
                skipped = Some("videos are turned off for this account");
                continue;
            }
            match self
                .session
                .download(&src.url, src.kind.max_upload_bytes())
                .await
            {
                Ok(Download::Bytes(bytes)) => media.push(Media {
                    kind: src.kind,
                    bytes,
                    filename: src.filename,
                }),
                Ok(Download::TooLarge) => skipped = Some("media too large for Telegram"),
                Err(e) => {
                    warn!("download for {} failed: {e:#}", self.acc.username);
                    skipped = Some("media could not be downloaded");
                }
            }
        }

        let caption = match skipped {
            Some(reason) => caption + &render::media_skipped_note(reason),
            None => caption,
        };
        if !media.is_empty() {
            match self.upload(&caption, &media).await {
                Ok(()) => return Ok(()),
                Err(e) => warn!(
                    "upload for {} failed, sending text: {e:#}",
                    self.acc.username
                ),
            }
        }
        let text = if media.is_empty() {
            caption
        } else {
            caption + &render::media_skipped_note("media upload failed")
        };
        self.tg.send_message(self.chat_id, &text, None, true).await
    }

    /// Single item → photo/video; several → albums (a lone leftover is sent singly).
    async fn upload(&self, caption: &str, media: &[Media]) -> Result<()> {
        let mut caption = Some(caption);
        for chunk in media.chunks(self.cfg.media_group_size) {
            match chunk {
                [single] => {
                    self.tg
                        .send_media(self.chat_id, single, caption.unwrap_or(""), true)
                        .await?
                }
                _ => {
                    self.tg
                        .send_album(self.chat_id, chunk, caption, true)
                        .await?
                }
            }
            caption = None;
        }
        Ok(())
    }
}

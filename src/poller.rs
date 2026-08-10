use crate::config::Config;
use crate::db::{Account, Db};
use crate::fmt;
use crate::ig::{IgSession, MAX_UPLOAD_BYTES};
use crate::tg::{MediaGroupItem, Tg};
use anyhow::Result;
use instagram::models::{MediaItem, StoryItem};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tracing::{error, warn};

/// How many recent items we look at to detect new posts.
const POSTS_WINDOW: usize = 24;

pub async fn run(db: Arc<Db>, tg: Arc<Tg>, cfg: Config) {
    let mut ticker = tokio::time::interval(Duration::from_secs(cfg.tick_secs.max(5)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // account_id -> when we last notified the user about a failing account
    let mut notified: HashMap<i64, Instant> = HashMap::new();
    let sem = Arc::new(Semaphore::new(cfg.max_concurrent_checks.max(1)));

    loop {
        ticker.tick().await;
        let now = fmt::unix_now();
        let due = match db.due_accounts(now).await {
            Ok(d) => d,
            Err(e) => {
                error!("due_accounts query failed: {e:#}");
                continue;
            }
        };
        if due.is_empty() {
            continue;
        }
        let mut handles = Vec::with_capacity(due.len());
        for d in due {
            let permit = match sem.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => break,
            };
            let db = db.clone();
            let tg = tg.clone();
            let cfg = cfg.clone();
            handles.push(tokio::spawn(async move {
                let _permit = permit;
                let res = check_account(&db, &tg, &cfg, d.account.clone(), d.user.clone()).await;
                (d, res)
            }));
        }
        for h in handles {
            let (d, res) = match h.await {
                Ok(x) => x,
                Err(e) => {
                    error!("check task panicked: {e}");
                    continue;
                }
            };
            match res {
                Ok(()) => {}
                Err(e) => {
                    let err = format!("{e:#}");
                    error!("check @{} failed: {}", d.account.username, err);
                    let already = notified
                        .get(&d.account.id)
                        .map(|t| t.elapsed() < Duration::from_secs(3600))
                        .unwrap_or(false);
                    let _ = db
                        .set_account_error(d.account.id, Some(&fmt::truncate(&err, 200)))
                        .await;
                    if !already {
                        notified.insert(d.account.id, Instant::now());
                        let text = format!(
                            "⚠️ {} check failed\n<code>{}</code>\n\nI'll retry automatically.",
                            fmt::ig_link(&d.account.username),
                            fmt::esc(&fmt::truncate(&err, 300))
                        );
                        let _ = tg
                            .send_message(d.user.tg_chat_id, &text, None, None, true)
                            .await;
                    }
                }
            }
        }
    }
}

/// One full poll of a single account: profile stats + new posts + new stories.
pub async fn check_account(
    db: &Arc<Db>,
    tg: &Arc<Tg>,
    cfg: &Config,
    account: Account,
    user: crate::db::User,
) -> Result<()> {
    let now = fmt::unix_now();
    let (cookies, ua) = db.resolve_credentials(&user, &account).await?;
    let has_cookies = !cookies.is_empty();
    let session = IgSession::new(
        if ua.is_empty() {
            instagram::UA_DEFAULT.to_string()
        } else {
            ua
        },
        cookies,
        cfg,
    );

    let info = session.account_info(&account.username).await?;
    db.update_account_meta(account.id, &info).await?;

    // Record counts on every check — the history powers the stats trends.
    db.record_stats(account.id, now, info.followers, info.following, info.posts)
        .await?;

    if account.settings.send_posts {
        let posts = session
            .recent_posts(&info.id, &info.username, POSTS_WINDOW)
            .await?;
        let mut fresh: Vec<&MediaItem> = posts
            .iter()
            .filter(|p| p.timestamp.is_some_and(|t| t > account.last_post_ts))
            .collect();
        fresh.sort_by_key(|p| p.timestamp.unwrap_or(0));
        fresh.truncate(cfg.max_send_per_check);

        let mut max_ts = account.last_post_ts;
        for item in fresh {
            if db.is_delivered(account.id, "post", &item.shortcode).await? {
                continue;
            }
            if item.shortcode.is_empty() {
                max_ts = max_ts.max(item.timestamp.unwrap_or(0));
                continue;
            }
            match send_post(tg, &session, cfg, &account, &user, item).await {
                Ok(()) => {
                    db.mark_delivered(account.id, "post", &item.shortcode, now)
                        .await?;
                    max_ts = max_ts.max(item.timestamp.unwrap_or(0));
                }
                Err(e) => warn!(
                    "post {} by @{} not delivered: {e}",
                    item.shortcode, account.username
                ),
            }
        }
        if max_ts > account.last_post_ts {
            db.set_last_post_ts(account.id, max_ts).await?;
        }
    }

    if account.settings.send_stories && has_cookies {
        match session.active_stories(&info.id, &info.username).await {
            Ok(mut stories) => {
                stories.sort_by_key(|s| s.timestamp.unwrap_or(0));
                for s in stories {
                    let key = s.id.clone().or_else(|| s.code.clone()).unwrap_or_default();
                    if key.is_empty() || db.is_delivered(account.id, "story", &key).await? {
                        continue;
                    }
                    match send_story(tg, &session, cfg, &account, &user, &s).await {
                        Ok(()) => {
                            db.mark_delivered(account.id, "story", &key, now).await?;
                        }
                        Err(e) => warn!("story by @{} not delivered: {e}", account.username),
                    }
                }
            }
            Err(e) => {
                // Stories need login/following; don't fail the whole check.
                warn!("stories for @{} failed: {e:#}", account.username);
            }
        }
    }

    db.set_last_checked(account.id, now).await?;
    if account.error.is_some() {
        db.set_account_error(account.id, None).await?;
    }
    Ok(())
}

async fn send_post(
    tg: &Tg,
    session: &IgSession,
    cfg: &Config,
    acc: &Account,
    user: &crate::db::User,
    item: &MediaItem,
) -> Result<()> {
    let caption = fmt::post_caption(&acc.username, item);
    let chat = user.tg_chat_id;
    let base = if item.shortcode.is_empty() {
        "media".to_string()
    } else {
        item.shortcode.clone()
    };

    if !item.carousel.is_empty() {
        let mut entries: Vec<MediaGroupItem> = Vec::new();
        for e in &item.carousel {
            let url = e
                .video
                .as_ref()
                .map(|v| v.url.clone())
                .or_else(|| e.image.as_ref().map(|i| i.url.clone()));
            let Some(url) = url else { continue };
            match session.download(&url).await {
                Ok(bytes) if bytes.len() <= MAX_UPLOAD_BYTES => entries.push(MediaGroupItem {
                    is_video: e.video.is_some(),
                    bytes,
                    filename: format!(
                        "{}_{:02}.{}",
                        base,
                        e.index,
                        if e.video.is_some() { "mp4" } else { "jpg" }
                    ),
                }),
                Ok(_) => warn!("carousel item too large, skipped: {url:.80}"),
                Err(e) => warn!("carousel item download failed: {e}"),
            }
        }
        if entries.is_empty() {
            anyhow::bail!("no carousel media could be downloaded");
        }
        for (i, chunk) in entries.chunks(cfg.media_group_size).enumerate() {
            let cap = if i == 0 { Some(caption.as_str()) } else { None };
            tg.send_media_group(chat, chunk.to_vec(), cap, false)
                .await?;
        }
    } else if let Some(v) = &item.video {
        let bytes = session.download(&v.url).await?;
        if bytes.len() > MAX_UPLOAD_BYTES {
            oversized(tg, chat, &caption).await?;
        } else {
            tg.send_video(chat, bytes, &format!("{base}.mp4"), &caption, false)
                .await?;
        }
    } else if let Some(img) = &item.image {
        let bytes = session.download(&img.url).await?;
        if bytes.len() > MAX_UPLOAD_BYTES {
            oversized(tg, chat, &caption).await?;
        } else {
            tg.send_photo(chat, bytes, &format!("{base}.jpg"), &caption, false)
                .await?;
        }
    } else {
        anyhow::bail!("post has no downloadable media");
    }
    Ok(())
}

async fn send_story(
    tg: &Tg,
    session: &IgSession,
    _cfg: &Config,
    acc: &Account,
    user: &crate::db::User,
    story: &StoryItem,
) -> Result<()> {
    let caption = fmt::story_caption(&acc.username, story);
    let chat = user.tg_chat_id;
    let key = story
        .id
        .clone()
        .or_else(|| story.code.clone())
        .unwrap_or_else(|| "story".to_string());

    if let Some(v) = &story.video {
        let bytes = session.download(&v.url).await?;
        if bytes.len() > MAX_UPLOAD_BYTES {
            oversized(tg, chat, &caption).await?;
        } else {
            tg.send_video(chat, bytes, &format!("{key}.mp4"), &caption, false)
                .await?;
        }
    } else if let Some(img) = &story.image {
        let bytes = session.download(&img.url).await?;
        if bytes.len() > MAX_UPLOAD_BYTES {
            oversized(tg, chat, &caption).await?;
        } else {
            tg.send_photo(chat, bytes, &format!("{key}.jpg"), &caption, false)
                .await?;
        }
    } else {
        anyhow::bail!("story has no media");
    }
    Ok(())
}

/// Media too big for Telegram: deliver the caption as text instead.
async fn oversized(tg: &Tg, chat: i64, caption: &str) -> Result<()> {
    let text = format!("{caption}\n\n⚠️ <i>media is too large for Telegram, link above</i>");
    tg.send_message(chat, &text, None, None, false).await?;
    Ok(())
}

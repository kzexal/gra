//! Live tests against the real Instagram API.
//!
//! They need real cookies and are skipped unless:
//!   GRA_LIVE_COOKIES='k=v; k2=v2'   (or path to a cookies.txt file)
//! Run with:  cargo test --test live -- --ignored --nocapture

use gra::config::Config;
use gra::ig::IgSession;
use std::sync::OnceLock;

fn cookies() -> &'static str {
    static C: OnceLock<String> = OnceLock::new();
    C.get_or_init(|| {
        let raw = std::env::var("GRA_LIVE_COOKIES").expect("GRA_LIVE_COOKIES not set");
        let normalized = gra::ig::parse_cookies_input(&raw).expect("bad cookies");
        eprintln!("normalized cookies: {}", normalized);
        normalized
    })
}

fn session() -> IgSession {
    IgSession::new(
        std::env::var("GRA_LIVE_UA").unwrap_or_else(|_| instagram::UA_DEFAULT.to_string()),
        cookies().to_string(),
        &Config::default(),
    )
}

#[tokio::test]
#[ignore]
async fn live_profile_info() {
    let s = session();
    let info = s.account_info("instagram").await.expect("profile fetch");
    eprintln!(
        "@{} id={} followers={} following={} posts={} private={}",
        info.username, info.id, info.followers, info.following, info.posts, info.is_private
    );
    assert!(!info.id.is_empty());
    assert!(info.followers > 0);
}

#[tokio::test]
#[ignore]
async fn live_recent_posts_and_download() {
    let s = session();
    let info = s.account_info("instagram").await.unwrap();
    let posts = s
        .recent_posts(&info.id, &info.username, 5)
        .await
        .expect("feed");
    eprintln!("fetched {} posts, newest:", posts.len());
    for p in posts.iter().take(3) {
        eprintln!(
            "  {} type={} ts={:?} likes={:?} img={:?} video={}",
            p.shortcode,
            p.media_type,
            p.timestamp,
            p.like_count,
            p.image.as_ref().map(|i| i.url.len()),
            p.video.is_some()
        );
    }
    assert!(!posts.is_empty());
    // download the first image
    if let Some(img) = &posts[0].image {
        let bytes = s.download(&img.url).await.expect("download");
        eprintln!("downloaded {} bytes", bytes.len());
        assert!(bytes.len() > 1000);
        assert!(bytes.len() < 20_000_000);
    }
}

#[tokio::test]
#[ignore]
async fn live_stories() {
    let s = session();
    let info = s.account_info("instagram").await.unwrap();
    match s.active_stories(&info.id, &info.username).await {
        Ok(stories) => eprintln!("@instagram stories: {} active", stories.len()),
        Err(e) => eprintln!("stories unavailable (expected unless following): {e}"),
    }
}

#[tokio::test]
#[ignore]
async fn live_auth_and_following_list() {
    let s = session();
    let (ds_id, has_session) = gra::ig::cookie_account(cookies());
    eprintln!("ds_user_id={ds_id:?} has_sessionid={has_session}");
    let Some(ds) = ds_id else { return };
    if has_session {
        let list = s
            .following_list(&ds, 10)
            .await
            .expect("following list with cookies");
        eprintln!("you follow {} accounts (showing {}):", 10, list.len());
        for u in &list {
            eprintln!(
                "  @{} {} private={}",
                u.username,
                u.full_name.as_deref().unwrap_or(""),
                u.is_private
            );
        }
        assert!(!list.is_empty());
    }
}

//! Live tests against the real Instagram API.
//!
//! They need real cookies and are ignored by default:
//!   GRA_LIVE_COOKIES='k=v; k2=v2'   (or `file:./cookies.txt`)
//!   GRA_LIVE_UA='Mozilla/5.0 ...'   (optional)
//! Run with: `cargo test --test live -- --ignored --nocapture`

use gra::config::Config;
use gra::ig::{Credentials, Download, IgSession, read_cookies};

fn credentials() -> Credentials {
    let raw = std::env::var("GRA_LIVE_COOKIES").expect("GRA_LIVE_COOKIES not set");
    Credentials {
        cookies: read_cookies(&raw).expect("unparseable GRA_LIVE_COOKIES"),
        ua: std::env::var("GRA_LIVE_UA").unwrap_or_default(),
    }
}

fn session(creds: &Credentials) -> IgSession {
    IgSession::new(&Config::default(), creds).expect("session")
}

#[tokio::test]
#[ignore]
async fn live_profile() {
    let s = session(&credentials());
    let p = s.profile("instagram").await.expect("profile fetch");
    eprintln!(
        "{} id={} followers={} following={} posts={} private={}",
        p.username, p.id, p.followers, p.following, p.posts, p.is_private
    );
    assert!(!p.id.is_empty());
    assert!(p.followers > 0);
}

#[tokio::test]
#[ignore]
async fn live_recent_posts_and_download() {
    let s = session(&credentials());
    let p = s.profile("instagram").await.unwrap();
    let posts = s.recent_posts(&p.id, &p.username, 5).await.expect("feed");
    eprintln!("fetched {} posts", posts.len());
    for post in posts.iter().take(3) {
        eprintln!(
            "  {} type={} ts={:?} likes={:?} video={}",
            post.shortcode,
            post.media_type,
            post.timestamp,
            post.like_count,
            post.video.is_some()
        );
    }
    assert!(!posts.is_empty());
    if let Some(img) = &posts[0].image {
        match s.download(&img.url, 20_000_000).await.expect("download") {
            Download::Bytes(bytes) => {
                eprintln!("downloaded {} bytes", bytes.len());
                assert!(bytes.len() > 1000);
            }
            Download::TooLarge => panic!("thumbnail unexpectedly large"),
        }
    }
}

#[tokio::test]
#[ignore]
async fn live_stories() {
    let s = session(&credentials());
    let p = s.profile("instagram").await.unwrap();
    match s.active_stories(&p.id, &p.username).await {
        Ok(stories) => eprintln!("instagram stories: {} active", stories.len()),
        Err(e) => eprintln!("stories unavailable (expected unless visible to you): {e:#}"),
    }
}

#[tokio::test]
#[ignore]
async fn live_following_list() {
    let creds = credentials();
    let identity = creds.identity();
    eprintln!(
        "ds_user_id present={} sessionid present={}",
        identity.user_id.is_some(),
        identity.has_session
    );
    let (Some(id), true) = (identity.user_id, identity.has_session) else {
        return;
    };
    let list = session(&creds)
        .following(&id, 10)
        .await
        .expect("following list");
    for u in &list {
        eprintln!(
            "  {} {} private={}",
            u.username,
            u.full_name.as_deref().unwrap_or(""),
            u.is_private
        );
    }
    assert!(!list.is_empty());
}

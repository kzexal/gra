//! End-to-end tests with mocked Telegram + Instagram APIs (wiremock).

use gra::config::Config;
use gra::db::{AccountSettings, Db};
use gra::ig::IgSession;
use gra::state::State;
use gra::tg::Tg;
use gra::{bot, fmt, poller};
use serde_json::{Value, json};
use std::sync::Arc;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "TESTTOKEN";
const CHAT: i64 = 42;

fn cfg(tg_base: &str, ig_base: &str) -> Config {
    Config {
        bot_token: TOKEN.to_string(),
        tg_base_url: tg_base.to_string(),
        ig_base_url: ig_base.to_string(),
        tick_secs: 60,
        http_timeout_secs: 10,
        ig_delay_ms: 0,
        max_send_per_check: 5,
        media_group_size: 10,
        ..Config::default()
    }
}

fn tg_ok_message() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "ok": true,
        "result": { "message_id": 1, "chat": { "id": CHAT } }
    }))
}

async fn mount_tg(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path(format!("/bot{TOKEN}/getMe")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": { "id": 1, "is_bot": true, "first_name": "t", "username": "t" }
        })))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{TOKEN}/deleteWebhook")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": true})))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{TOKEN}/setMyCommands")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": true})))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{TOKEN}/getUpdates")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": []})))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{TOKEN}/sendMessage")))
        .respond_with(tg_ok_message())
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{TOKEN}/sendPhoto")))
        .respond_with(tg_ok_message())
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{TOKEN}/sendVideo")))
        .respond_with(tg_ok_message())
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{TOKEN}/sendMediaGroup")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": [{ "message_id": 1, "chat": { "id": CHAT } }]
        })))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{TOKEN}/editMessageText")))
        .respond_with(tg_ok_message())
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{TOKEN}/editMessageReplyMarkup")))
        .respond_with(tg_ok_message())
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{TOKEN}/answerCallbackQuery")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": true})))
        .mount(server)
        .await;
}

fn profile_json(username: &str, id: &str, followers: i64, posts: i64) -> Value {
    json!({
        "data": { "user": {
            "id": id,
            "username": username,
            "full_name": "Test Full Name",
            "biography": "test bio",
            "is_private": false,
            "is_verified": false,
            "edge_followed_by": { "count": followers },
            "edge_follow": { "count": 10 },
            "edge_owner_to_timeline_media": { "count": posts },
            "profile_pic_url_hd": "https://mock/media/avatar.jpg"
        }}
    })
}

fn feed_item(code: &str, ts: i64, media_type: i64, url: &str) -> Value {
    json!({
        "pk": code,
        "id": format!("{code}_111"),
        "code": code,
        "media_type": media_type,
        "taken_at": ts,
        "product_type": "feed",
        "caption": { "text": format!("caption of {code}") },
        "like_count": 123,
        "comment_count": 4,
        "view_count": 5000,
        "image_versions2": { "candidates": [
            { "width": 1080, "height": 1080, "url": url }
        ]},
        "original_width": 1080,
        "original_height": 1080
    })
}

fn story_item(pk: &str, ts: i64, url: &str) -> Value {
    json!({
        "pk": pk,
        "media_type": 1,
        "taken_at": ts,
        "expiring_at": ts + 86400,
        "code": "storycode",
        "image_versions2": { "candidates": [
            { "width": 1080, "height": 1920, "url": url }
        ]}
    })
}

/// Full poller pipeline: profile stats, new post delivered, new story delivered,
/// dedup on the second run.
#[tokio::test]
async fn poller_delivers_new_posts_and_stories_once() {
    let tg_server = MockServer::start().await;
    let ig_server = MockServer::start().await;
    mount_tg(&tg_server).await;

    let db = Db::open(":memory:").unwrap();
    db.migrate().unwrap();
    let user = db.get_or_create_user(CHAT, 1).await.unwrap();
    db.set_user_credentials(CHAT, "ds_user_id=1; sessionid=s; csrftoken=c", "UA/1")
        .await
        .unwrap();
    let acc_id = db
        .add_account(user.id, "test", 60, &AccountSettings::default())
        .await
        .unwrap();
    let acc = db.get_account(acc_id).await.unwrap().unwrap();
    let now = acc.created_at; // last_post_ts watermark

    // IG mock: profile, feed with one fresh post, stories with one item.
    let media_base = ig_server.uri();
    Mock::given(method("GET"))
        .and(path("/api/v1/users/web_profile_info/"))
        .and(query_param("username", "test"))
        .respond_with(ResponseTemplate::new(200).set_body_json(profile_json("test", "111", 999, 7)))
        .mount(&ig_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/feed/user/111/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [
                feed_item("NEWCODE", now + 100, 1, &format!("{media_base}/media/new1.jpg")),
                feed_item("OLDCODE", now - 100, 1, &format!("{media_base}/media/old.jpg"))
            ],
            "num_results": 2,
            "more_available": false
        })))
        .mount(&ig_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/feed/reels_media/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "reels": { "111": { "items": [ story_item("STORY1", now + 200, &format!("{media_base}/media/story1.jpg")) ] } }
        })))
        .mount(&ig_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/media/new1.jpg"))
        .respond_with(
            ResponseTemplate::new(200).set_body_bytes(vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3]),
        )
        .mount(&ig_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/media/story1.jpg"))
        .respond_with(
            ResponseTemplate::new(200).set_body_bytes(vec![0xFF, 0xD8, 0xFF, 0xE0, 4, 5, 6]),
        )
        .mount(&ig_server)
        .await;

    let cfg = cfg(&tg_server.uri(), &ig_server.uri());
    let tg = Arc::new(Tg::new(TOKEN, &cfg.tg_base_url).unwrap());
    let user_now = db.user_by_chat(CHAT).await.unwrap().unwrap();

    // ---- first check ----
    poller::check_account(&db, &tg, &cfg, acc.clone(), user_now.clone())
        .await
        .expect("check should succeed");

    assert!(db.is_delivered(acc_id, "post", "NEWCODE").await.unwrap());
    assert!(!db.is_delivered(acc_id, "post", "OLDCODE").await.unwrap());
    assert!(db.is_delivered(acc_id, "story", "STORY1").await.unwrap());
    let stats = db.stats_history(acc_id, 10).await.unwrap();
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].followers, Some(999));

    let photos = tg_server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path().ends_with("/sendPhoto"))
        .count();
    assert_eq!(photos, 2, "one post photo + one story photo");

    // ---- second check: nothing new ----
    poller::check_account(&db, &tg, &cfg, acc.clone(), user_now)
        .await
        .expect("second check should succeed");
    let photos2 = tg_server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path().ends_with("/sendPhoto"))
        .count();
    assert_eq!(photos2, 2, "no duplicate delivery");
}

/// Bot menu + add-account flow + track confirmation via callbacks.
#[tokio::test]
async fn bot_add_flow_end_to_end() {
    let tg_server = MockServer::start().await;
    let ig_server = MockServer::start().await;
    mount_tg(&tg_server).await;

    let db = Db::open(":memory:").unwrap();
    db.migrate().unwrap();
    let cfg = cfg(&tg_server.uri(), &ig_server.uri());
    let tg = Arc::new(Tg::new(TOKEN, &cfg.tg_base_url).unwrap());
    let st = Arc::new(State::default());

    Mock::given(method("GET"))
        .and(path("/api/v1/users/web_profile_info/"))
        .and(query_param("username", "bob"))
        .respond_with(ResponseTemplate::new(200).set_body_json(profile_json("bob", "222", 555, 3)))
        .mount(&ig_server)
        .await;

    // 1. /start
    let start = json!({
        "update_id": 1,
        "message": { "message_id": 10, "chat": { "id": CHAT }, "from": { "id": 7, "first_name": "U" }, "text": "/start" }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(start).unwrap())
        .await
        .unwrap();
    let sent = tg_server.received_requests().await.unwrap();
    let start_msg = sent
        .iter()
        .find(|r| r.url.path().ends_with("/sendMessage"))
        .expect("sendMessage for /start");
    let body: Value = serde_json::from_slice(&start_msg.body).unwrap();
    assert!(body["text"].as_str().unwrap().contains("Welcome to Gra"));

    // 2. /add -> flow asks for username
    let add = json!({
        "update_id": 2,
        "message": { "message_id": 11, "chat": { "id": CHAT }, "from": { "id": 7 }, "text": "/add" }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(add).unwrap())
        .await
        .unwrap();

    // 3. username -> confirm card with Track button
    let name = json!({
        "update_id": 3,
        "message": { "message_id": 12, "chat": { "id": CHAT }, "from": { "id": 7 }, "text": "bob" }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(name).unwrap())
        .await
        .unwrap();
    let sent = tg_server.received_requests().await.unwrap();
    let confirm = sent
        .iter()
        .filter(|r| r.url.path().ends_with("/sendMessage"))
        .rev()
        .find(|_| true)
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .unwrap();
    eprintln!("CONFIRM BODY: {}", confirm);
    assert!(confirm["text"].as_str().unwrap().contains("bob"));
    assert!(!confirm["text"].as_str().unwrap().contains("@bob"));
    let kb = confirm["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(kb, "acc_track:bob");

    // 4. tap Track -> account created
    let cb = json!({
        "update_id": 4,
        "callback_query": {
            "id": "cq1",
            "from": { "id": 7 },
            "message": { "message_id": 12, "chat": { "id": CHAT } },
            "data": kb
        }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(cb).unwrap())
        .await
        .unwrap();
    let accounts = db.list_accounts(1).await.unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].username, "bob");
    assert_eq!(accounts[0].poll_interval_secs, 1800); // default interval
    assert!(accounts[0].settings.send_posts);

    // 5. tap manage -> account panel rendered
    let cb2 = json!({
        "update_id": 5,
        "callback_query": {
            "id": "cq2",
            "from": { "id": 7 },
            "message": { "message_id": 12, "chat": { "id": CHAT } },
            "data": format!("acc:{}", accounts[0].id)
        }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(cb2).unwrap())
        .await
        .unwrap();
    let sent = tg_server.received_requests().await.unwrap();
    let panel = sent
        .iter()
        .rev()
        .find(|r| r.url.path().ends_with("/editMessageText"))
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .unwrap();
    assert!(panel["text"].as_str().unwrap().contains("📊"));
    assert!(panel["text"].as_str().unwrap().contains("bob"));
    assert!(!panel["text"].as_str().unwrap().contains("@bob"));

    // 6. /whoami
    let who = json!({
        "update_id": 6,
        "message": { "message_id": 13, "chat": { "id": CHAT }, "from": { "id": 7 }, "text": "/whoami" }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(who).unwrap())
        .await
        .unwrap();
    let sent = tg_server.received_requests().await.unwrap();
    let whoami = sent
        .iter()
        .filter(|r| r.url.path().ends_with("/sendMessage"))
        .rev()
        .find(|_| true)
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .unwrap();
    assert!(
        whoami["text"]
            .as_str()
            .unwrap()
            .contains("Your configuration")
    );
    assert!(whoami["text"].as_str().unwrap().contains("❌ not set"));
}

/// Cookies login flow: parse -> UA step -> saved + auth test against mock IG.
#[tokio::test]
async fn login_flow_stores_cookies() {
    let tg_server = MockServer::start().await;
    let ig_server = MockServer::start().await;
    mount_tg(&tg_server).await;

    let db = Db::open(":memory:").unwrap();
    db.migrate().unwrap();
    let cfg = cfg(&tg_server.uri(), &ig_server.uri());
    let tg = Arc::new(Tg::new(TOKEN, &cfg.tg_base_url).unwrap());
    let st = Arc::new(State::default());

    db.get_or_create_user(CHAT, 7).await.unwrap();

    // IG mock for the auth test (following list of ds_user_id=1)
    Mock::given(method("GET"))
        .and(path("/api/v1/friendships/1/following/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "users": [{ "pk": "2", "username": "x", "full_name": "X" }],
            "big_list": false
        })))
        .mount(&ig_server)
        .await;

    let login = json!({
        "update_id": 1,
        "message": { "message_id": 10, "chat": { "id": CHAT }, "from": { "id": 7 }, "text": "/login" }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(login).unwrap())
        .await
        .unwrap();

    let cookies = json!({
        "update_id": 2,
        "message": { "message_id": 11, "chat": { "id": CHAT }, "from": { "id": 7 },
            "text": "csrftoken=abc; sessionid=xyz%3A123; ds_user_id=1" }
    });
    bot::handle_update(
        &db,
        &tg,
        &cfg,
        &st,
        serde_json::from_value(cookies).unwrap(),
    )
    .await
    .unwrap();

    let ua = json!({
        "update_id": 3,
        "message": { "message_id": 12, "chat": { "id": CHAT }, "from": { "id": 7 },
            "text": "Mozilla/5.0 (Chrome) 999" }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(ua).unwrap())
        .await
        .unwrap();

    let u = db.user_by_chat(CHAT).await.unwrap().unwrap();
    assert!(u.ig_cookies.contains("sessionid=xyz%3A123"));
    assert_eq!(u.ig_ua, "Mozilla/5.0 (Chrome) 999");
    assert_eq!(st.take_flow(CHAT), None);

    let sent = tg_server.received_requests().await.unwrap();
    let final_msg = sent
        .iter()
        .filter(|r| r.url.path().ends_with("/sendMessage"))
        .rev()
        .find(|_| true)
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .unwrap();
    assert!(
        final_msg["text"]
            .as_str()
            .unwrap()
            .contains("Authenticated as Instagram id")
    );
}

/// Followers/following counts are recorded even without cookies (public data).
#[tokio::test]
async fn stats_recorded_without_cookies() {
    let tg_server = MockServer::start().await;
    let ig_server = MockServer::start().await;
    mount_tg(&tg_server).await;

    let db = Db::open(":memory:").unwrap();
    db.migrate().unwrap();
    let user = db.get_or_create_user(CHAT, 1).await.unwrap();
    let acc_id = db
        .add_account(user.id, "test", 60, &AccountSettings::default())
        .await
        .unwrap();

    Mock::given(method("GET"))
        .and(path("/api/v1/users/web_profile_info/"))
        .and(query_param("username", "test"))
        .respond_with(ResponseTemplate::new(200).set_body_json(profile_json("test", "111", 42, 5)))
        .mount(&ig_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/feed/user/111/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [], "more_available": false
        })))
        .mount(&ig_server)
        .await;

    let cfg = cfg(&tg_server.uri(), &ig_server.uri());
    let tg = Arc::new(Tg::new(TOKEN, &cfg.tg_base_url).unwrap());
    let acc = db.get_account(acc_id).await.unwrap().unwrap();
    poller::check_account(&db, &tg, &cfg, acc, user)
        .await
        .unwrap();

    let acc = db.get_account(acc_id).await.unwrap().unwrap();
    assert_eq!(acc.followers, Some(42));
    assert_eq!(acc.posts, Some(5));
    let stats = db.stats_history(acc_id, 5).await.unwrap();
    assert_eq!(stats[0].followers, Some(42));
}

/// Direct unit checks of the IG session against the mocked API.
#[tokio::test]
async fn ig_session_mock_roundtrip() {
    let ig_server = MockServer::start().await;
    let c = Config {
        ig_base_url: ig_server.uri(),
        ig_delay_ms: 0,
        ..Config::default()
    };

    Mock::given(method("GET"))
        .and(path("/api/v1/users/web_profile_info/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(profile_json("t", "111", 1, 1)))
        .mount(&ig_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/feed/user/111/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [ feed_item("A", fmt::unix_now(), 1, "https://mock/media/a.jpg") ],
            "more_available": false
        })))
        .mount(&ig_server)
        .await;

    let s = IgSession::new("UA".into(), "csrftoken=x".into(), &c);
    let info = s.account_info("t").await.unwrap();
    assert_eq!(info.id, "111");
    assert_eq!(info.followers, 1);
    let posts = s.recent_posts("111", "t", 24).await.unwrap();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].shortcode, "A");
    assert!(posts[0].image.is_some());
}

/// Regression: tracking accepts an Instagram profile URL, not only a bare name.
#[tokio::test]
async fn add_account_accepts_profile_url() {
    let tg_server = MockServer::start().await;
    let ig_server = MockServer::start().await;
    mount_tg(&tg_server).await;

    let db = Db::open(":memory:").unwrap();
    db.migrate().unwrap();
    let cfg = cfg(&tg_server.uri(), &ig_server.uri());
    let tg = Arc::new(Tg::new(TOKEN, &cfg.tg_base_url).unwrap());
    let st = Arc::new(State::default());

    Mock::given(method("GET"))
        .and(path("/api/v1/users/web_profile_info/"))
        .and(query_param("username", "bob"))
        .respond_with(ResponseTemplate::new(200).set_body_json(profile_json("bob", "222", 5, 3)))
        .mount(&ig_server)
        .await;

    db.get_or_create_user(CHAT, 7).await.unwrap();

    let add = json!({
        "update_id": 1,
        "message": { "message_id": 10, "chat": { "id": CHAT }, "from": { "id": 7 }, "text": "/add" }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(add).unwrap())
        .await
        .unwrap();

    // user pastes a full profile link
    let url = json!({
        "update_id": 2,
        "message": { "message_id": 11, "chat": { "id": CHAT }, "from": { "id": 7 },
            "text": "https://www.instagram.com/Bob/" }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(url).unwrap())
        .await
        .unwrap();

    let sent = tg_server.received_requests().await.unwrap();
    let confirm = sent
        .iter()
        .filter(|r| r.url.path().ends_with("/sendMessage"))
        .rev()
        .find(|_| true)
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .unwrap();
    assert!(
        confirm["text"].as_str().unwrap().contains("bob"),
        "confirm card should mention bob: {confirm}"
    );
}

/// Regression: cookies.txt uploaded as a FILE (document message) is accepted.
#[tokio::test]
async fn login_accepts_cookies_txt_file() {
    let tg_server = MockServer::start().await;
    let ig_server = MockServer::start().await;
    mount_tg(&tg_server).await;

    let db = Db::open(":memory:").unwrap();
    db.migrate().unwrap();
    let cfg = cfg(&tg_server.uri(), &ig_server.uri());
    let tg = Arc::new(Tg::new(TOKEN, &cfg.tg_base_url).unwrap());
    let st = Arc::new(State::default());
    db.get_or_create_user(CHAT, 7).await.unwrap();

    // auth test endpoint
    Mock::given(method("GET"))
        .and(path("/api/v1/friendships/1/following/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "users": [], "big_list": false
        })))
        .mount(&ig_server)
        .await;
    // getFile + file download
    Mock::given(method("POST"))
        .and(path(format!("/bot{TOKEN}/getFile")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": { "file_id": "f1", "file_path": "cookies.txt" }
        })))
        .mount(&tg_server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/file/bot{TOKEN}/cookies.txt")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(
            b"# Netscape HTTP Cookie File\n.instagram.com\tTRUE\t/\tTRUE\t0\tsessionid\tXYZ\n.instagram.com\tTRUE\t/\tTRUE\t0\tcsrftoken\tCSRF\n.instagram.com\tTRUE\t/\tFALSE\t0\tds_user_id\t1\n".to_vec(),
        ))
        .mount(&tg_server)
        .await;

    let login = json!({
        "update_id": 1,
        "message": { "message_id": 10, "chat": { "id": CHAT }, "from": { "id": 7 }, "text": "/login" }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(login).unwrap())
        .await
        .unwrap();

    let file_msg = json!({
        "update_id": 2,
        "message": { "message_id": 11, "chat": { "id": CHAT }, "from": { "id": 7 },
            "document": { "file_id": "f1", "file_name": "cookies.txt", "mime_type": "text/plain" } }
    });
    bot::handle_update(
        &db,
        &tg,
        &cfg,
        &st,
        serde_json::from_value(file_msg).unwrap(),
    )
    .await
    .unwrap();

    // the UA prompt must have been sent (proves cookies were parsed)
    let sent = tg_server.received_requests().await.unwrap();
    let prompt = sent
        .iter()
        .filter(|r| r.url.path().ends_with("/sendMessage"))
        .rev()
        .find(|_| true)
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .unwrap();
    assert!(
        prompt["text"].as_str().unwrap().contains("User-Agent"),
        "expected UA prompt: {prompt}"
    );

    // skip UA (plain text "skip" as the flow expects)
    let skip = json!({
        "update_id": 3,
        "message": { "message_id": 12, "chat": { "id": CHAT }, "from": { "id": 7 }, "text": "skip" }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(skip).unwrap())
        .await
        .unwrap();

    let u = db.user_by_chat(CHAT).await.unwrap().unwrap();
    assert!(u.ig_cookies.contains("sessionid=XYZ"));
    assert!(u.ig_cookies.contains("ds_user_id=1"));
}

/// Regression: settings buttons reflect the NEW state immediately (no stale UI).
#[tokio::test]
async fn settings_toggle_updates_panel_immediately() {
    let tg_server = MockServer::start().await;
    let ig_server = MockServer::start().await;
    mount_tg(&tg_server).await;

    let db = Db::open(":memory:").unwrap();
    db.migrate().unwrap();
    let cfg = cfg(&tg_server.uri(), &ig_server.uri());
    let tg = Arc::new(Tg::new(TOKEN, &cfg.tg_base_url).unwrap());
    let st = Arc::new(State::default());
    let user = db.get_or_create_user(CHAT, 7).await.unwrap();
    let acc_id = db
        .add_account(user.id, "bob", 1800, &AccountSettings::default())
        .await
        .unwrap();
    let acc = db.get_account(acc_id).await.unwrap().unwrap();
    assert!(acc.settings.send_stories);

    // toggle stories OFF
    let cb = json!({
        "update_id": 1,
        "callback_query": {
            "id": "cq1", "from": { "id": 7 },
            "message": { "message_id": 5, "chat": { "id": CHAT } },
            "data": format!("acc_toggle:{acc_id}:stories")
        }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(cb).unwrap())
        .await
        .unwrap();
    let acc = db.get_account(acc_id).await.unwrap().unwrap();
    assert!(!acc.settings.send_stories, "stories should now be OFF");

    let sent = tg_server.received_requests().await.unwrap();
    let panel = sent
        .iter()
        .filter(|r| r.url.path().ends_with("/editMessageText"))
        .rev()
        .find(|_| true)
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .unwrap();
    let text = panel["text"].as_str().unwrap();
    assert!(
        text.contains("📖 stories ❌"),
        "panel must show the new state: {text}"
    );

    // interval change: highlight moves to the new value immediately
    let cb2 = json!({
        "update_id": 2,
        "callback_query": {
            "id": "cq2", "from": { "id": 7 },
            "message": { "message_id": 5, "chat": { "id": CHAT } },
            "data": format!("acc_interval:{acc_id}:900")
        }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(cb2).unwrap())
        .await
        .unwrap();
    let sent = tg_server.received_requests().await.unwrap();
    let panel = sent
        .iter()
        .filter(|r| r.url.path().ends_with("/editMessageText"))
        .rev()
        .find(|_| true)
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .unwrap();
    let kb = serde_json::to_string(&panel["reply_markup"]).unwrap();
    assert!(kb.contains("15m ✅"), "15m must be highlighted: {kb}");
    assert!(
        !kb.contains("30m ✅"),
        "30m must not be highlighted anymore: {kb}"
    );
}

/// Regression: story caption link has the /stories/{username}/{pk}/ form.
#[test]
fn story_link_is_full_url() {
    let story = instagram::models::StoryItem {
        id: Some("3960765580606365509".into()),
        code: Some("code".into()),
        url: Some("https://www.instagram.com/stories/heyhelen_asmr/3960765580606365509/".into()),
        media_type: "photo".into(),
        timestamp: Some(fmt::unix_now()),
        datetime: None,
        expiring_at: Some(fmt::unix_now() + 86400),
        caption: None,
        has_audio: None,
        music_metadata: None,
        viewer_count: None,
        dimensions: None,
        image: None,
        video: None,
    };
    let cap = fmt::story_caption("heyhelen_asmr", &story);
    assert!(
        cap.contains("https://www.instagram.com/stories/heyhelen_asmr/3960765580606365509/"),
        "bad story link: {cap}"
    );
}

/// Cookie-set resolution: account link -> user default -> global fallback.
#[tokio::test]
async fn cookie_set_resolution_chain() {
    let db = Db::open(":memory:").unwrap();
    db.migrate().unwrap();

    // global set (server owner)
    db.seed_global_cookie_sets(&[gra::config::GlobalCookieSet {
        name: "owner".into(),
        cookies: "sessionid=GLOBAL; ds_user_id=1".into(),
        ua: String::new(),
    }])
    .await
    .unwrap();
    // global accounts seeding
    db.seed_global_accounts(&[gra::config::GlobalAccount {
        username: "globuser".into(),
        interval_secs: 600,
    }])
    .await
    .unwrap();
    let globals = db.list_global_accounts().await.unwrap();
    assert_eq!(globals.len(), 1);
    assert_eq!(globals[0].username, "globuser");
    assert_eq!(globals[0].poll_interval_secs, 600);
    // seeding is idempotent
    db.seed_global_accounts(&[gra::config::GlobalAccount {
        username: "globuser".into(),
        interval_secs: 600,
    }])
    .await
    .unwrap();
    assert_eq!(db.list_global_accounts().await.unwrap().len(), 1);

    let user = db.get_or_create_user(CHAT, 7).await.unwrap();
    let acc = db
        .get_account(
            db.add_account(user.id, "x", 300, &AccountSettings::default())
                .await
                .unwrap(),
        )
        .await
        .unwrap()
        .unwrap();

    // no user cookies -> global fallback
    let (cookies, _) = db.resolve_credentials(&user, &acc).await.unwrap();
    assert!(cookies.contains("sessionid=GLOBAL"), "global fallback");

    // user adds their own set -> becomes the default
    db.set_user_credentials(CHAT, "sessionid=MINE; ds_user_id=2", "UA/2")
        .await
        .unwrap();
    let user = db.user_by_chat(CHAT).await.unwrap().unwrap();
    let (cookies, _) = db.resolve_credentials(&user, &acc).await.unwrap();
    assert!(cookies.contains("sessionid=MINE"), "user default wins");

    // link a specific set to the account
    let set_id = db
        .add_cookie_set(user.id, "private", "sessionid=PRIV; ds_user_id=3", "UA/3")
        .await
        .unwrap();
    db.set_account_cookie_set(acc.id, Some(set_id))
        .await
        .unwrap();
    let acc2 = db.get_account(acc.id).await.unwrap().unwrap();
    let (cookies, ua) = db.resolve_credentials(&user, &acc2).await.unwrap();
    assert!(cookies.contains("sessionid=PRIV"));
    assert_eq!(ua, "UA/3");

    // delete the set -> falls back to user default, link cleared
    db.delete_cookie_set(set_id, user.id).await.unwrap();
    let acc3 = db.get_account(acc.id).await.unwrap().unwrap();
    assert!(acc3.cookie_set_id.is_none());
    let (cookies, _) = db.resolve_credentials(&user, &acc3).await.unwrap();
    assert!(cookies.contains("sessionid=MINE"));
}

/// Account settings can link a specific cookie set (auto/none/named).
#[tokio::test]
async fn account_cookie_link_callback() {
    let tg_server = MockServer::start().await;
    let ig_server = MockServer::start().await;
    mount_tg(&tg_server).await;

    let db = Db::open(":memory:").unwrap();
    db.migrate().unwrap();
    let cfg = cfg(&tg_server.uri(), &ig_server.uri());
    let tg = Arc::new(Tg::new(TOKEN, &cfg.tg_base_url).unwrap());
    let st = Arc::new(State::default());
    let user = db.get_or_create_user(CHAT, 7).await.unwrap();
    let acc_id = db
        .add_account(user.id, "bob", 1800, &AccountSettings::default())
        .await
        .unwrap();
    let set_id = db
        .add_cookie_set(user.id, "myacc", "sessionid=1", "UA/1")
        .await
        .unwrap();

    let cb = json!({
        "update_id": 1,
        "callback_query": {
            "id": "cq1", "from": { "id": 7 },
            "message": { "message_id": 5, "chat": { "id": CHAT } },
            "data": format!("acc_cookie_set:{acc_id}:{set_id}")
        }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(cb).unwrap())
        .await
        .unwrap();
    let acc = db.get_account(acc_id).await.unwrap().unwrap();
    assert_eq!(acc.cookie_set_id, Some(set_id));
    assert!(!acc.settings.no_cookies);

    // explicit "none"
    let cb2 = json!({
        "update_id": 2,
        "callback_query": {
            "id": "cq2", "from": { "id": 7 },
            "message": { "message_id": 5, "chat": { "id": CHAT } },
            "data": format!("acc_cookie_set:{acc_id}:-1")
        }
    });
    bot::handle_update(&db, &tg, &cfg, &st, serde_json::from_value(cb2).unwrap())
        .await
        .unwrap();
    let acc = db.get_account(acc_id).await.unwrap().unwrap();
    assert!(acc.settings.no_cookies);
    let (cookies, _) = db.resolve_credentials(&user, &acc).await.unwrap();
    assert!(cookies.is_empty(), "no_cookies must force anonymous");
}

/// Regression: logging in twice with the same cookies must not duplicate sets.
#[tokio::test]
async fn login_twice_does_not_duplicate_cookie_sets() {
    let tg_server = MockServer::start().await;
    let ig_server = MockServer::start().await;
    mount_tg(&tg_server).await;

    let db = Db::open(":memory:").unwrap();
    db.migrate().unwrap();
    let cfg = cfg(&tg_server.uri(), &ig_server.uri());
    let tg = Arc::new(Tg::new(TOKEN, &cfg.tg_base_url).unwrap());
    let st = Arc::new(State::default());
    db.get_or_create_user(CHAT, 7).await.unwrap();

    Mock::given(method("GET"))
        .and(path("/api/v1/friendships/1/following/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"users": [], "big_list": false})),
        )
        .mount(&ig_server)
        .await;

    let login = |update_id: i64, mid: i64, text: &str| {
        json!({
            "update_id": update_id,
            "message": { "message_id": mid, "chat": { "id": CHAT }, "from": { "id": 7 }, "text": text }
        })
    };

    // first login: same cookies twice
    for (i, text) in [
        "sessionid=S; csrftoken=C; ds_user_id=1",
        "sessionid=S; csrftoken=C; ds_user_id=1",
    ]
    .iter()
    .enumerate()
    {
        let id = i as i64 + 1;
        bot::handle_update(
            &db,
            &tg,
            &cfg,
            &st,
            serde_json::from_value(login(id, 10 + id, "/login")).unwrap(),
        )
        .await
        .unwrap();
        bot::handle_update(
            &db,
            &tg,
            &cfg,
            &st,
            serde_json::from_value(login(id + 10, 20 + id, text)).unwrap(),
        )
        .await
        .unwrap();
        bot::handle_update(
            &db,
            &tg,
            &cfg,
            &st,
            serde_json::from_value(login(id + 20, 30 + id, "skip")).unwrap(),
        )
        .await
        .unwrap();
    }

    let sets = db.list_cookie_sets(1).await.unwrap();
    let own: Vec<_> = sets.iter().filter(|s| s.user_id == 1).collect();
    assert_eq!(own.len(), 1, "only one 'default' set expected, got {own:?}");
    assert_eq!(own[0].name, "default");
    assert!(own[0].cookies.contains("sessionid=S"));
}

/// Regression: a second (different) cookie set gets its own distinguishable
/// name — the flow asks for one instead of silently duplicating "default".
#[tokio::test]
async fn second_cookie_set_gets_unique_name() {
    let tg_server = MockServer::start().await;
    let ig_server = MockServer::start().await;
    mount_tg(&tg_server).await;

    let db = Db::open(":memory:").unwrap();
    db.migrate().unwrap();
    let cfg = cfg(&tg_server.uri(), &ig_server.uri());
    let tg = Arc::new(Tg::new(TOKEN, &cfg.tg_base_url).unwrap());
    let st = Arc::new(State::default());
    db.get_or_create_user(CHAT, 7).await.unwrap();

    Mock::given(method("GET"))
        .and(path("/api/v1/friendships/1/following/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"users": [], "big_list": false})),
        )
        .mount(&ig_server)
        .await;

    let upd = |id: i64, mid: i64, text: &str| {
        json!({
            "update_id": id,
            "message": { "message_id": mid, "chat": { "id": CHAT }, "from": { "id": 7 }, "text": text }
        })
    };
    // first login: no name step, saved as "default"
    bot::handle_update(
        &db,
        &tg,
        &cfg,
        &st,
        serde_json::from_value(upd(1, 10, "/login")).unwrap(),
    )
    .await
    .unwrap();
    bot::handle_update(
        &db,
        &tg,
        &cfg,
        &st,
        serde_json::from_value(upd(2, 11, "sessionid=S1; csrftoken=C1; ds_user_id=1")).unwrap(),
    )
    .await
    .unwrap();
    bot::handle_update(
        &db,
        &tg,
        &cfg,
        &st,
        serde_json::from_value(upd(3, 12, "skip")).unwrap(),
    )
    .await
    .unwrap();
    let all_sets = db.list_cookie_sets(1).await.unwrap();
    let own: Vec<_> = all_sets.into_iter().filter(|s| s.user_id == 1).collect();
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].name, "default");

    // second login with DIFFERENT cookies: name step appears
    bot::handle_update(
        &db,
        &tg,
        &cfg,
        &st,
        serde_json::from_value(upd(4, 13, "/login")).unwrap(),
    )
    .await
    .unwrap();
    bot::handle_update(
        &db,
        &tg,
        &cfg,
        &st,
        serde_json::from_value(upd(5, 14, "sessionid=S2; csrftoken=C2; ds_user_id=2")).unwrap(),
    )
    .await
    .unwrap();
    bot::handle_update(
        &db,
        &tg,
        &cfg,
        &st,
        serde_json::from_value(upd(6, 15, "skip")).unwrap(),
    )
    .await
    .unwrap();

    let sent = tg_server.received_requests().await.unwrap();
    let prompt = sent
        .iter()
        .filter(|r| r.url.path().ends_with("/sendMessage"))
        .rev()
        .find(|_| true)
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .unwrap();
    assert!(
        prompt["text"]
            .as_str()
            .unwrap()
            .contains("Name this cookie set"),
        "{prompt}"
    );

    // give it a name
    bot::handle_update(
        &db,
        &tg,
        &cfg,
        &st,
        serde_json::from_value(upd(7, 16, "work")).unwrap(),
    )
    .await
    .unwrap();
    let own: Vec<_> = db
        .list_cookie_sets(1)
        .await
        .unwrap()
        .into_iter()
        .filter(|s| s.user_id == 1)
        .collect();
    assert_eq!(own.len(), 2);
    assert!(
        own.iter()
            .any(|s| s.name == "default" && s.cookies.contains("S1"))
    );
    assert!(
        own.iter()
            .any(|s| s.name == "work" && s.cookies.contains("S2"))
    );

    // same cookies again -> updates in place, no third set
    bot::handle_update(
        &db,
        &tg,
        &cfg,
        &st,
        serde_json::from_value(upd(8, 17, "/login")).unwrap(),
    )
    .await
    .unwrap();
    bot::handle_update(
        &db,
        &tg,
        &cfg,
        &st,
        serde_json::from_value(upd(9, 18, "sessionid=S2; csrftoken=C2; ds_user_id=2")).unwrap(),
    )
    .await
    .unwrap();
    bot::handle_update(
        &db,
        &tg,
        &cfg,
        &st,
        serde_json::from_value(upd(10, 19, "skip")).unwrap(),
    )
    .await
    .unwrap();
    let own: Vec<_> = db
        .list_cookie_sets(1)
        .await
        .unwrap()
        .into_iter()
        .filter(|s| s.user_id == 1)
        .collect();
    assert_eq!(own.len(), 2, "same cookies must update in place: {own:?}");
}

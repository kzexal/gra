//! End-to-end tests against mocked Telegram and Instagram APIs (wiremock).

use gra::bot::Bot;
use gra::config::Config;
use gra::db::{CookieChoice, Db, DueAccount, Settings, Toggle, User};
use gra::ig::{Credentials, IgSession};
use gra::tg::Tg;
use gra::{poller, render, unix_now};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "TESTTOKEN";
const CHAT: i64 = 42;
const FROM: i64 = 7;
const JPEG: [u8; 7] = [0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3];

struct Harness {
    tg_server: MockServer,
    ig_server: MockServer,
    db: Arc<Db>,
    tg: Arc<Tg>,
    cfg: Arc<Config>,
    bot: Bot,
    update_id: AtomicI64,
}

impl Harness {
    async fn new() -> Self {
        Self::with_config(|_| {}).await
    }

    async fn with_config(tweak: impl FnOnce(&mut Config)) -> Self {
        let tg_server = MockServer::start().await;
        let ig_server = MockServer::start().await;
        mount_telegram(&tg_server).await;
        let mut cfg = Config {
            bot_token: TOKEN.into(),
            tg_base_url: tg_server.uri(),
            ig_base_url: ig_server.uri(),
            http_timeout_secs: 10,
            ig_delay_ms: 0,
            ..Config::default()
        };
        tweak(&mut cfg);
        cfg.validate(true).unwrap();
        let cfg = Arc::new(cfg);
        let db = Db::open(":memory:").unwrap();
        let tg = Arc::new(Tg::new(TOKEN, &cfg.tg_base_url).unwrap());
        let bot = Bot::new(db.clone(), tg.clone(), cfg.clone());
        Self {
            tg_server,
            ig_server,
            db,
            tg,
            cfg,
            bot,
            update_id: AtomicI64::new(1),
        }
    }

    async fn update(&self, body: Value) {
        let mut update = body;
        update["update_id"] = json!(self.update_id.fetch_add(1, Ordering::SeqCst));
        self.bot
            .handle_update(serde_json::from_value(update).unwrap())
            .await
            .unwrap();
    }

    async fn text(&self, text: &str) {
        self.update(json!({ "message": {
            "message_id": 10, "chat": { "id": CHAT }, "from": { "id": FROM }, "text": text
        }}))
        .await;
    }

    async fn press(&self, data: impl ToString) {
        self.update(json!({ "callback_query": {
            "id": "cq", "from": { "id": FROM },
            "message": { "message_id": 5, "chat": { "id": CHAT } },
            "data": data.to_string()
        }}))
        .await;
    }

    /// `/login`, paste cookies, skip the User-Agent step.
    async fn login(&self, cookies: &str) {
        self.text("/login").await;
        self.text(cookies).await;
        self.text("skip").await;
    }

    async fn user(&self) -> User {
        self.db
            .get_or_create_user(CHAT, FROM, 1800, all_on())
            .await
            .unwrap()
    }

    /// JSON bodies sent to a Telegram method, oldest first.
    async fn sent(&self, tg_method: &str) -> Vec<Value> {
        self.tg_server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.url.path().ends_with(&format!("/{tg_method}")))
            .map(|r| serde_json::from_slice(&r.body).unwrap_or(Value::Null))
            .collect()
    }

    async fn count(&self, tg_method: &str) -> usize {
        self.sent(tg_method).await.len()
    }

    async fn last_text(&self, tg_method: &str) -> String {
        let last = self.sent(tg_method).await.pop().expect("no such request");
        last["text"].as_str().unwrap_or_default().to_string()
    }

    async fn last_keyboard(&self, tg_method: &str) -> String {
        let last = self.sent(tg_method).await.pop().expect("no such request");
        last["reply_markup"].to_string()
    }

    async fn check(&self, account_id: i64) -> anyhow::Result<()> {
        let due = self
            .db
            .due_accounts(i64::MAX / 2)
            .await
            .unwrap()
            .into_iter()
            .find(|d| d.account.id == account_id)
            .expect("account is due");
        poller::check_account(&self.db, &self.tg, &self.cfg, &due).await
    }

    async fn ig_get(&self, ig_path: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(ig_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&self.ig_server)
            .await;
    }

    async fn ig_profile(&self, username: &str, id: &str, followers: i64) {
        Mock::given(method("GET"))
            .and(path("/api/v1/users/web_profile_info/"))
            .and(query_param("username", username))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(profile_json(username, id, followers)),
            )
            .mount(&self.ig_server)
            .await;
    }

    async fn ig_media(&self, media_path: &str) {
        Mock::given(method("GET"))
            .and(path(media_path))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(JPEG.to_vec()))
            .mount(&self.ig_server)
            .await;
    }

    async fn ig_following(&self, ds_user_id: &str, users: Value) {
        self.ig_get(
            &format!("/api/v1/friendships/{ds_user_id}/following/"),
            json!({ "users": users, "big_list": false }),
        )
        .await;
    }

    fn media_url(&self, media_path: &str) -> String {
        format!("{}{media_path}", self.ig_server.uri())
    }
}

fn all_on() -> Settings {
    Settings {
        send_posts: true,
        send_stories: true,
        send_videos: true,
        track_stats: true,
    }
}

async fn mount_telegram(server: &MockServer) {
    let ok = |result: Value| {
        ResponseTemplate::new(200).set_body_json(json!({ "ok": true, "result": result }))
    };
    let message = json!({ "message_id": 1, "chat": { "id": CHAT } });
    for (m, result) in [
        (
            "getMe",
            json!({ "id": 1, "is_bot": true, "first_name": "t", "username": "t" }),
        ),
        ("deleteWebhook", json!(true)),
        ("setMyCommands", json!(true)),
        ("getUpdates", json!([])),
        ("answerCallbackQuery", json!(true)),
        ("sendMessage", message.clone()),
        ("editMessageText", message.clone()),
        ("sendPhoto", message.clone()),
        ("sendVideo", message.clone()),
        ("sendMediaGroup", json!([message])),
    ] {
        Mock::given(method("POST"))
            .and(path(format!("/bot{TOKEN}/{m}")))
            .respond_with(ok(result))
            .mount(server)
            .await;
    }
}

fn profile_json(username: &str, id: &str, followers: i64) -> Value {
    json!({ "data": { "user": {
        "id": id,
        "username": username,
        "full_name": "Test Full Name",
        "is_private": false,
        "edge_followed_by": { "count": followers },
        "edge_follow": { "count": 10 },
        "edge_owner_to_timeline_media": { "count": 7 }
    }}})
}

fn image(url: &str) -> Value {
    json!({ "candidates": [{ "width": 1080, "height": 1080, "url": url }] })
}

fn feed_item(code: &str, ts: i64, url: &str) -> Value {
    json!({
        "pk": code, "id": format!("{code}_111"), "code": code, "media_type": 1,
        "taken_at": ts, "caption": { "text": format!("caption of {code}") },
        "like_count": 123, "comment_count": 4,
        "image_versions2": image(url)
    })
}

fn feed(items: Vec<Value>) -> Value {
    json!({ "items": items, "more_available": false })
}

fn story_item(pk: &str, ts: i64, url: &str) -> Value {
    json!({
        "pk": pk, "media_type": 1, "taken_at": ts, "expiring_at": ts + 86_400,
        "code": "storycode", "image_versions2": image(url)
    })
}

// ---------- poller ----------

/// Full pipeline: stats, a fresh post and a story delivered once; old posts ignored.
#[tokio::test]
async fn poller_delivers_new_posts_and_stories_once() {
    let h = Harness::new().await;
    let user = h.user().await;
    h.db.save_login(
        user.id,
        "ds_user_id=1; sessionid=s; csrftoken=c",
        "UA/1",
        None,
    )
    .await
    .unwrap();
    let acc = h.db.add_account(&user, "test").await.unwrap();
    let now = acc.created_at;

    h.ig_profile("test", "111", 999).await;
    h.ig_get(
        "/api/v1/feed/user/111/",
        feed(vec![
            feed_item("NEWCODE", now + 100, &h.media_url("/media/new.jpg")),
            feed_item("OLDCODE", now - 100, &h.media_url("/media/old.jpg")),
        ]),
    )
    .await;
    h.ig_get(
        "/api/v1/feed/reels_media/",
        json!({ "reels": { "111": { "items": [
            story_item("STORY1", now + 200, &h.media_url("/media/story.jpg"))
        ]}}}),
    )
    .await;
    h.ig_media("/media/new.jpg").await;
    h.ig_media("/media/story.jpg").await;

    h.check(acc.id).await.expect("first check");
    assert_eq!(h.count("sendPhoto").await, 2, "one post + one story");
    let stats = h.db.stats_history(acc.id, 10).await.unwrap();
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].followers, 999);
    let acc = h.db.account(user.id, acc.id).await.unwrap().unwrap();
    assert_eq!(acc.followers, Some(999));
    assert_eq!(acc.last_post_ts, now + 100);
    assert!(acc.error.is_none());

    h.check(acc.id).await.expect("second check");
    assert_eq!(h.count("sendPhoto").await, 2, "no duplicate delivery");
    assert_eq!(
        h.db.stats_history(acc.id, 10).await.unwrap().len(),
        1,
        "unchanged stats"
    );
}

#[tokio::test]
async fn poller_run_once_checks_active_and_due_only() {
    let h = Harness::new().await;
    let user = h.user().await;
    let acc = h.db.add_account(&user, "test").await.unwrap();
    let now = acc.created_at;
    h.db.finish_check(acc.id, unix_now()).await.unwrap();

    h.ig_profile("test", "111", 10).await;
    h.ig_get(
        "/api/v1/feed/user/111/",
        feed(vec![feed_item("ONE", now + 50, &h.media_url("/media/one.jpg"))]),
    )
    .await;
    h.ig_get(
        "/api/v1/feed/reels_media/",
        json!({ "reels": { "111": { "items": [] }}}),
    )
    .await;
    h.ig_media("/media/one.jpg").await;

    // With due_only=true, recently checked account is skipped.
    poller::run_once(h.db.clone(), h.tg.clone(), h.cfg.clone(), true)
        .await
        .unwrap();
    assert_eq!(h.count("sendPhoto").await, 0);

    // With due_only=false, active account is checked regardless of interval.
    poller::run_once(h.db.clone(), h.tg.clone(), h.cfg.clone(), false)
        .await
        .unwrap();
    assert_eq!(h.count("sendPhoto").await, 1);
}

/// Carousels go out as albums (respecting media_group_size); a lone leftover
/// item is sent as a single photo because albums need at least two items.
#[tokio::test]
async fn poller_splits_carousels_into_albums() {
    let h = Harness::with_config(|c| c.media_group_size = 2).await;
    let user = h.user().await;
    let acc = h.db.add_account(&user, "test").await.unwrap();
    h.ig_profile("test", "111", 1).await;
    let carousel: Vec<Value> = (0..3)
        .map(|i| {
            json!({ "media_type": 1, "image_versions2": image(&h.media_url(&format!("/media/c{i}.jpg"))) })
        })
        .collect();
    for i in 0..3 {
        h.ig_media(&format!("/media/c{i}.jpg")).await;
    }
    h.ig_get(
        "/api/v1/feed/user/111/",
        feed(vec![json!({
            "pk": "C", "code": "CAROUSEL", "media_type": 8,
            "taken_at": acc.created_at + 10, "carousel_media": carousel
        })]),
    )
    .await;

    h.check(acc.id).await.unwrap();
    assert_eq!(h.count("sendMediaGroup").await, 1);
    assert_eq!(h.count("sendPhoto").await, 1);
}

/// `send_videos = false` delivers the caption with a note instead of the video;
/// `track_stats = false` records no stats.
#[tokio::test]
async fn poller_respects_video_and_stats_settings() {
    let h = Harness::new().await;
    let user = h.user().await;
    let acc = h.db.add_account(&user, "test").await.unwrap();
    h.db.toggle_account_setting(user.id, acc.id, Toggle::Videos)
        .await
        .unwrap();
    h.db.toggle_account_setting(user.id, acc.id, Toggle::Stats)
        .await
        .unwrap();
    h.ig_profile("test", "111", 1).await;
    h.ig_get(
        "/api/v1/feed/user/111/",
        feed(vec![json!({
            "pk": "V", "code": "VIDEO", "media_type": 2, "taken_at": acc.created_at + 10,
            "image_versions2": image(&h.media_url("/media/thumb.jpg")),
            "video_versions": [{ "url": h.media_url("/media/v.mp4"), "width": 720, "height": 1280 }]
        })]),
    )
    .await;

    h.check(acc.id).await.unwrap();
    assert_eq!(h.count("sendVideo").await, 0);
    let text = h.last_text("sendMessage").await;
    assert!(text.contains("instagram.com/p/VIDEO/"), "{text}");
    assert!(text.contains("videos are turned off"), "{text}");
    assert!(h.db.stats_history(acc.id, 10).await.unwrap().is_empty());
}

/// A failing account is reported once, stamped, and retried on its interval.
#[tokio::test]
async fn poller_reports_failures_once() {
    let h = Harness::new().await;
    let user = h.user().await;
    let acc = h.db.add_account(&user, "gone").await.unwrap();
    Mock::given(method("GET"))
        .and(path("/api/v1/users/web_profile_info/"))
        .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
        .mount(&h.ig_server)
        .await;

    for _ in 0..2 {
        let due = DueAccount {
            account: h.db.account(user.id, acc.id).await.unwrap().unwrap(),
            chat_id: CHAT,
        };
        poller::process(&h.db, &h.tg, &h.cfg, &due).await;
    }
    let acc = h.db.account(user.id, acc.id).await.unwrap().unwrap();
    assert!(acc.error.is_some());
    assert!(acc.last_checked_at > 0, "failed checks are stamped");
    assert!(h.db.due_accounts(unix_now()).await.unwrap().is_empty());
    assert_eq!(h.count("sendMessage").await, 1, "notified only once");
}

// ---------- bot ----------

/// Menu, /add flow, confirmation, account panel and /whoami.
#[tokio::test]
async fn bot_add_flow_end_to_end() {
    let h = Harness::new().await;
    h.ig_profile("bob", "222", 555).await;

    h.text("/start").await;
    assert!(h.last_text("sendMessage").await.contains("Welcome to Gra"));

    h.text("/add").await;
    h.text("bob").await;
    let sent = h.sent("sendMessage").await;
    let confirm = sent.last().unwrap();
    let text = confirm["text"].as_str().unwrap();
    assert!(text.contains("bob") && !text.contains("@bob"), "{text}");
    let track = confirm["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(track, "track:bob");

    h.press(&track).await;
    let user = h.user().await;
    let accounts = h.db.list_accounts(user.id).await.unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].username, "bob");
    assert_eq!(accounts[0].interval_secs, 1800);
    assert!(accounts[0].settings.send_posts);

    h.press(format!("acc:{}", accounts[0].id)).await;
    let panel = h.last_text("editMessageText").await;
    assert!(panel.contains("📊") && panel.contains("bob") && !panel.contains("@bob"));

    h.text("/whoami").await;
    let who = h.last_text("sendMessage").await;
    assert!(
        who.contains("Your configuration") && who.contains("❌ not set"),
        "{who}"
    );
}

/// `/add <link>` works directly and a profile URL is accepted as input.
#[tokio::test]
async fn add_accepts_profile_links() {
    let h = Harness::new().await;
    h.ig_profile("bob", "222", 5).await;

    h.text("/add https://www.instagram.com/Bob/").await;
    assert!(h.last_text("sendMessage").await.contains("Track it?"));

    h.text("/add").await;
    h.text("not a valid name!").await;
    assert!(
        h.last_text("sendMessage")
            .await
            .contains("invalid username")
    );
    // The flow stays open after an error, so a retry works.
    h.text("https://www.instagram.com/bob").await;
    assert!(h.last_text("sendMessage").await.contains("Track it?"));
}

/// Callbacks are answered exactly once; foreign accounts are refused.
#[tokio::test]
async fn callbacks_enforce_ownership() {
    let h = Harness::new().await;
    let other =
        h.db.get_or_create_user(99, 99, 1800, all_on())
            .await
            .unwrap();
    let theirs = h.db.add_account(&other, "secret").await.unwrap();

    h.press(format!("rm_yes:{}", theirs.id)).await;
    assert!(h.db.account(other.id, theirs.id).await.unwrap().is_some());
    let answers = h.sent("answerCallbackQuery").await;
    assert_eq!(answers.len(), 1);
    assert!(answers[0]["text"].as_str().unwrap().contains("not found"));

    h.press("garbage:data").await;
    assert_eq!(h.count("answerCallbackQuery").await, 2);
}

/// Users outside the allowlist get nothing but a refusal.
#[tokio::test]
async fn allowlist_blocks_strangers() {
    let h = Harness::with_config(|c| c.allowed_user_ids = vec![1]).await;
    h.text("/start").await;
    assert!(h.last_text("sendMessage").await.contains("not allowed"));
    h.press("menu").await;
    assert_eq!(h.count("editMessageText").await, 0);
    assert!(h.db.list_cookie_sets(1).await.unwrap().is_empty());
}

/// Settings toggles and interval changes are reflected immediately.
#[tokio::test]
async fn settings_update_panel_immediately() {
    let h = Harness::new().await;
    let user = h.user().await;
    let acc = h.db.add_account(&user, "bob").await.unwrap();

    h.press(format!("tog:{}:stories", acc.id)).await;
    let acc2 = h.db.account(user.id, acc.id).await.unwrap().unwrap();
    assert!(!acc2.settings.send_stories);
    assert!(
        h.last_text("editMessageText")
            .await
            .contains("📖 stories ❌")
    );

    h.press(format!("int:{}:900", acc.id)).await;
    let kb = h.last_keyboard("editMessageText").await;
    assert!(kb.contains("15m ✅") && !kb.contains("30m ✅"), "{kb}");

    // Arbitrary intervals (forged callback data) are refused.
    h.press(format!("int:{}:1", acc.id)).await;
    let acc3 = h.db.account(user.id, acc.id).await.unwrap().unwrap();
    assert_eq!(acc3.interval_secs, 900);
}

/// Defaults for new accounts are applied when tracking.
#[tokio::test]
async fn defaults_apply_to_new_accounts() {
    let h = Harness::with_config(|c| c.default_send_videos = false).await;
    h.press("def_int:3600").await;
    h.press("def_tog:stories").await;
    h.press("track:alice").await;
    let user = h.user().await;
    let acc = &h.db.list_accounts(user.id).await.unwrap()[0];
    assert_eq!(acc.interval_secs, 3600);
    assert!(!acc.settings.send_stories);
    assert!(
        !acc.settings.send_videos,
        "config default applies to new users"
    );
    assert!(acc.settings.send_posts);
}

/// Accounts can link a specific cookie set, Auto, or None.
#[tokio::test]
async fn account_cookie_choice() {
    let h = Harness::new().await;
    let user = h.user().await;
    let acc = h.db.add_account(&user, "bob").await.unwrap();
    let set =
        h.db.save_login(user.id, "sessionid=1", "UA/1", Some("myacc"))
            .await
            .unwrap();
    let other =
        h.db.get_or_create_user(99, 99, 1800, all_on())
            .await
            .unwrap();
    let foreign =
        h.db.save_login(other.id, "sessionid=X", "", None)
            .await
            .unwrap();

    h.press(format!("acc_ck_set:{}:{}", acc.id, set.id)).await;
    let a = h.db.account(user.id, acc.id).await.unwrap().unwrap();
    assert_eq!(a.cookies, CookieChoice::Set(set.id));
    assert!(
        h.last_keyboard("editMessageText")
            .await
            .contains("Cookies: myacc")
    );

    h.press(format!("acc_ck_set:{}:none", acc.id)).await;
    let a = h.db.account(user.id, acc.id).await.unwrap().unwrap();
    assert_eq!(a.cookies, CookieChoice::Anonymous);
    assert!(
        h.db.account_credentials(acc.id)
            .await
            .unwrap()
            .is_anonymous()
    );

    h.press(format!("acc_ck:{}", acc.id)).await;
    assert!(h.last_keyboard("editMessageText").await.contains("None ✅"));

    h.press(format!("acc_ck_set:{}:{}", acc.id, foreign.id))
        .await;
    let a = h.db.account(user.id, acc.id).await.unwrap().unwrap();
    assert_eq!(a.cookies, CookieChoice::Anonymous, "foreign set refused");
}

// ---------- login ----------

/// /login → cookies → UA → saved as default and tested with the NEW cookies.
#[tokio::test]
async fn login_flow_saves_and_tests_new_cookies() {
    let h = Harness::new().await;
    h.ig_following("1", json!([{ "username": "x" }])).await;

    h.text("/login").await;
    h.text("csrftoken=abc; sessionid=xyz%3A123; ds_user_id=1")
        .await;
    assert!(h.last_text("sendMessage").await.contains("User-Agent"));
    h.text("Mozilla/5.0 (Chrome) 999").await;

    let user = h.user().await;
    let creds = h.db.own_credentials(user.id).await.unwrap().unwrap();
    assert!(creds.cookies.contains("sessionid=xyz%3A123"));
    assert_eq!(creds.ua, "Mozilla/5.0 (Chrome) 999");
    assert_eq!(h.bot.state().take_flow(CHAT), None);
    assert!(
        h.last_text("sendMessage")
            .await
            .contains("Authenticated as Instagram id")
    );
}

/// A cookies.txt document is accepted during /login; the UA step can be skipped.
#[tokio::test]
async fn login_accepts_cookies_txt_file() {
    let h = Harness::new().await;
    h.ig_following("1", json!([])).await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{TOKEN}/getFile")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": { "file_id": "f1", "file_path": "cookies.txt" }
        })))
        .mount(&h.tg_server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/file/bot{TOKEN}/cookies.txt")))
        .respond_with(
            ResponseTemplate::new(200).set_body_bytes(
                b"# Netscape HTTP Cookie File\n\
.instagram.com\tTRUE\t/\tTRUE\t0\tsessionid\tXYZ\n\
.instagram.com\tTRUE\t/\tTRUE\t0\tcsrftoken\tCSRF\n\
.instagram.com\tTRUE\t/\tFALSE\t0\tds_user_id\t1\n"
                    .to_vec(),
            ),
        )
        .mount(&h.tg_server)
        .await;

    h.text("/login").await;
    h.update(json!({ "message": {
        "message_id": 11, "chat": { "id": CHAT }, "from": { "id": FROM },
        "document": { "file_id": "f1", "file_size": 200 }
    }}))
    .await;
    assert!(h.last_text("sendMessage").await.contains("User-Agent"));
    h.press("skip_ua").await;

    let user = h.user().await;
    let creds = h.db.own_credentials(user.id).await.unwrap().unwrap();
    assert_eq!(creds.cookies, "sessionid=XYZ; csrftoken=CSRF; ds_user_id=1");
    assert!(creds.ua.is_empty(), "skipped UA uses the default");
}

/// Re-sending identical cookies updates in place; different ones ask for a name.
#[tokio::test]
async fn login_names_and_deduplicates_cookie_sets() {
    let h = Harness::new().await;
    h.ig_following("1", json!([])).await;
    h.ig_following("2", json!([])).await;
    h.login("sessionid=S1; csrftoken=C1; ds_user_id=1").await;
    h.login("sessionid=S1; csrftoken=C1; ds_user_id=1").await;
    let user = h.user().await;
    let sets = h.db.list_cookie_sets(user.id).await.unwrap();
    assert_eq!(sets.len(), 1);
    assert_eq!(sets[0].name, "default");

    h.login("sessionid=S2; csrftoken=C2; ds_user_id=2").await;
    assert!(
        h.last_text("sendMessage")
            .await
            .contains("Name this cookie set")
    );
    h.text("work").await;
    let sets = h.db.list_cookie_sets(user.id).await.unwrap();
    assert_eq!(sets.len(), 2);
    assert!(
        sets.iter()
            .any(|s| s.name == "work" && s.cookies.contains("S2"))
    );
    let work_id = sets.iter().find(|s| s.name == "work").unwrap().id;
    assert_eq!(h.user().await.default_cookie_set_id, Some(work_id));

    // Same cookies again: updated in place, name and default kept.
    h.login("sessionid=S2; csrftoken=C2; ds_user_id=2").await;
    let sets = h.db.list_cookie_sets(user.id).await.unwrap();
    assert_eq!(
        sets.len(),
        2,
        "{:?}",
        sets.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
    assert!(sets.iter().any(|s| s.name == "work"));
    assert!(
        h.last_text("sendMessage")
            .await
            .contains("saved as <b>work</b>")
    );

    // Re-login with the first cookies makes that set the default again.
    h.login("sessionid=S1; csrftoken=C1; ds_user_id=1").await;
    let default_id = sets.iter().find(|s| s.name == "default").unwrap().id;
    assert_eq!(h.user().await.default_cookie_set_id, Some(default_id));
}

/// The following list is loaded with the user's own cookies; entries can be added.
#[tokio::test]
async fn following_list_adds_accounts() {
    let h = Harness::new().await;
    h.press("add_fol").await;
    assert!(
        h.last_text("editMessageText")
            .await
            .contains("Cookies required")
    );

    let user = h.user().await;
    h.db.save_login(user.id, "sessionid=S; ds_user_id=5", "", None)
        .await
        .unwrap();
    h.ig_following(
        "5",
        json!([{ "username": "Alice", "full_name": "A", "is_private": true }, { "username": "bob" }]),
    )
    .await;
    h.press("add_fol").await;
    let kb = h.last_keyboard("editMessageText").await;
    assert!(kb.contains("fol_add:alice") && kb.contains("🔒"), "{kb}");

    h.press("fol_add:alice").await;
    assert!(h.db.is_tracked(user.id, "alice").await.unwrap());
    let toast = h.sent("answerCallbackQuery").await.pop().unwrap();
    assert!(toast["text"].as_str().unwrap().contains("alice added"));
}

// ---------- misc ----------

#[tokio::test]
async fn ig_session_against_mock() {
    let h = Harness::new().await;
    h.ig_profile("t", "111", 1).await;
    h.ig_get(
        "/api/v1/feed/user/111/",
        feed(vec![feed_item("A", unix_now(), "https://mock/media/a.jpg")]),
    )
    .await;

    let creds = Credentials {
        cookies: "csrftoken=x".into(),
        ua: "UA".into(),
    };
    let s = IgSession::new(&h.cfg, &creds).unwrap();
    let p = s.profile("t").await.unwrap();
    assert_eq!((p.id.as_str(), p.followers), ("111", 1));
    let posts = s.recent_posts("111", "t", 24).await.unwrap();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].shortcode, "A");
    assert!(posts[0].image.is_some());
}

#[test]
fn story_link_is_full_url() {
    let story = instagram::models::StoryItem {
        id: Some("3960765580606365509".into()),
        code: Some("code".into()),
        url: Some("https://www.instagram.com/stories/natgeo/3960765580606365509/".into()),
        media_type: "photo".into(),
        timestamp: Some(unix_now()),
        datetime: None,
        expiring_at: Some(unix_now() + 86_400),
        caption: None,
        has_audio: None,
        music_metadata: None,
        viewer_count: None,
        dimensions: None,
        image: None,
        video: None,
    };
    let cap = render::story_caption("natgeo", &story);
    assert!(
        cap.contains("https://www.instagram.com/stories/natgeo/3960765580606365509/"),
        "{cap}"
    );
}

#[tokio::test]
async fn poller_notifies_when_private_becomes_public() {
    let h = Harness::new().await;
    let user = h.user().await;
    let acc = h.db.add_account(&user, "privtest").await.unwrap();

    // First check: account is private, no posts available.
    Mock::given(method("GET"))
        .and(path("/api/v1/users/web_profile_info/"))
        .and(query_param("username", "privtest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "user": {
                "id": "222", "username": "privtest", "full_name": "Priv",
                "is_private": true,
                "edge_followed_by": { "count": 50 },
                "edge_follow": { "count": 10 },
                "edge_owner_to_timeline_media": { "count": 4 }
            }}
        })))
        .up_to_n_times(1)
        .mount(&h.ig_server)
        .await;
    h.ig_get("/api/v1/feed/user/222/", feed(vec![])).await;

    h.check(acc.id).await.expect("private check");
    assert_eq!(h.count("sendMessage").await, 0, "no alert on initial private check");
    let updated = h.db.account(user.id, acc.id).await.unwrap().unwrap();
    assert_eq!(updated.is_private, Some(true));

    // Second check: account switched to public.
    Mock::given(method("GET"))
        .and(path("/api/v1/users/web_profile_info/"))
        .and(query_param("username", "privtest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "user": {
                "id": "222", "username": "privtest", "full_name": "Priv",
                "is_private": false,
                "edge_followed_by": { "count": 52 },
                "edge_follow": { "count": 10 },
                "edge_owner_to_timeline_media": { "count": 4 }
            }}
        })))
        .mount(&h.ig_server)
        .await;

    h.check(acc.id).await.expect("public check");
    assert_eq!(h.count("sendMessage").await, 1, "notified when account went public");
    let msg = h.last_text("sendMessage").await;
    assert!(msg.contains("public"), "{msg}");
    let updated = h.db.account(user.id, acc.id).await.unwrap().unwrap();
    assert_eq!(updated.is_private, Some(false));
}

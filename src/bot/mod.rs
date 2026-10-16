//! Interactive Telegram UI: commands, inline-button callbacks and multi-step
//! input flows (adding accounts, logging in with cookies).
//!
//! Updates are handled concurrently across chats but strictly in order within
//! a chat, so a slow Instagram request in one chat never blocks the others.

mod callback;
mod views;

pub use callback::{Callback, ListMode};

use crate::config::{Config, is_interval_preset};
use crate::db::{CookieChoice, CookieSet, Db, Settings, User};
use crate::ig::{Credentials, IgSession, parse_cookies_input};
use crate::render::{esc, truncate};
use crate::state::{Flow, State};
use crate::tg::{CallbackQuery, Document, Message, Tg, Update};
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{error, warn};
use views::View;

/// Bot commands: registered with Telegram and listed in /help.
pub const COMMANDS: [(&str, &str); 12] = [
    ("start", "Main menu"),
    ("accounts", "Your tracked accounts"),
    ("add", "Track a new account (/add name)"),
    ("remove", "Stop tracking an account"),
    ("stats", "Follower & post statistics"),
    ("settings", "Per-account settings"),
    ("defaults", "Defaults for new accounts"),
    ("login", "Add Instagram cookies"),
    ("cookies", "Manage your cookie sets"),
    ("whoami", "Your configuration"),
    ("cancel", "Cancel the current action"),
    ("help", "Help"),
];

/// Server-side long-poll wait for `getUpdates`.
const LONG_POLL_SECS: u64 = 30;
/// A per-chat worker exits after this long without updates.
const CHAT_IDLE: Duration = Duration::from_secs(300);
/// Largest accepted cookies file.
const MAX_COOKIE_FILE_BYTES: u64 = 256 * 1024;
/// Stats rows shown in the stats panel.
const STATS_HISTORY: usize = 30;
/// Max cookie set name length (characters).
const MAX_SET_NAME: usize = 24;

pub struct Bot {
    db: Arc<Db>,
    tg: Arc<Tg>,
    cfg: Arc<Config>,
    state: State,
    queues: Mutex<HashMap<i64, mpsc::UnboundedSender<Update>>>,
}

impl Bot {
    pub fn new(db: Arc<Db>, tg: Arc<Tg>, cfg: Arc<Config>) -> Self {
        Self {
            db,
            tg,
            cfg,
            state: State::default(),
            queues: Mutex::default(),
        }
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    /// Long-poll Telegram forever, handing updates to per-chat workers.
    pub async fn run(self: Arc<Self>) {
        let mut offset = 0;
        loop {
            match self.tg.get_updates(offset, LONG_POLL_SECS).await {
                Ok(updates) => {
                    for update in updates {
                        offset = update.update_id + 1;
                        self.dispatch(update);
                    }
                }
                Err(e) => {
                    error!("getUpdates failed: {e:#}");
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
            }
        }
    }

    /// Queue an update on its chat's worker, starting one if needed.
    fn dispatch(self: &Arc<Self>, update: Update) {
        let chat_id = update_chat_id(&update).unwrap_or(0);
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        let update = match queues.get(&chat_id) {
            Some(tx) => match tx.send(update) {
                Ok(()) => return,
                // The worker retired; start a new one below.
                Err(mpsc::error::SendError(update)) => update,
            },
            None => update,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        // Can't fail: `rx` is alive.
        let _ = tx.send(update);
        queues.insert(chat_id, tx);
        tokio::spawn(Arc::clone(self).chat_worker(chat_id, rx));
    }

    async fn chat_worker(self: Arc<Self>, chat_id: i64, mut rx: mpsc::UnboundedReceiver<Update>) {
        loop {
            match tokio::time::timeout(CHAT_IDLE, rx.recv()).await {
                Ok(Some(update)) => {
                    if let Err(e) = self.handle_update(update).await {
                        error!("update handling failed: {e:#}");
                    }
                }
                Ok(None) => return,
                Err(_idle) => {
                    // Senders only push while holding this lock, so an empty
                    // queue checked under it can't receive anything new.
                    let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
                    if rx.is_empty() {
                        queues.remove(&chat_id);
                        return;
                    }
                }
            }
        }
    }

    /// Handle one update (public for end-to-end tests).
    pub async fn handle_update(&self, update: Update) -> Result<()> {
        if let Some(cq) = update.callback_query {
            self.on_callback_query(cq).await
        } else if let Some(msg) = update.message {
            self.on_message(msg).await
        } else {
            Ok(())
        }
    }

    fn allowed(&self, tg_user_id: i64) -> bool {
        self.cfg.allowed_user_ids.is_empty() || self.cfg.allowed_user_ids.contains(&tg_user_id)
    }

    async fn user(&self, chat_id: i64, tg_user_id: i64) -> Result<User> {
        let c = &self.cfg;
        let defaults = Settings {
            send_posts: c.default_send_posts,
            send_stories: c.default_send_stories,
            send_videos: c.default_send_videos,
            track_stats: c.default_track_stats,
        };
        self.db
            .get_or_create_user(chat_id, tg_user_id, c.default_interval_secs, defaults)
            .await
    }

    // ---------- messages ----------

    async fn on_message(&self, msg: Message) -> Result<()> {
        let (Some(chat), Some(from)) = (&msg.chat, &msg.from) else {
            return Ok(());
        };
        if !self.allowed(from.id) {
            return self
                .tg
                .send_message(
                    chat.id,
                    "⛔ <b>You are not allowed to use this bot.</b>",
                    None,
                    false,
                )
                .await;
        }
        let ctx = Ctx::new(self, self.user(chat.id, from.id).await?, None, None);

        let res = if let Some(doc) = &msg.document {
            self.on_document(&ctx, doc).await
        } else {
            let text = msg.text.as_deref().unwrap_or_default();
            match parse_command(text) {
                Some((cmd, args)) => {
                    self.state.clear_flow(ctx.chat_id);
                    self.on_command(&ctx, &cmd, args).await
                }
                None => match self.state.take_flow(ctx.chat_id) {
                    Some(flow) => return self.on_flow_input(&ctx, flow, text).await,
                    None => {
                        ctx.show(views::notice("Use the buttons below, or /help."))
                            .await
                    }
                },
            }
        };
        if let Err(e) = res {
            warn!("message handling failed: {e:#}");
            ctx.report(&e).await;
        }
        Ok(())
    }

    async fn on_command(&self, ctx: &Ctx<'_>, cmd: &str, args: &str) -> Result<()> {
        match cmd {
            "start" => ctx.show(views::welcome()).await,
            "menu" | "cancel" => ctx.show(views::menu()).await,
            "help" => ctx.show(views::help()).await,
            "accounts" => self.show_list(ctx, ListMode::Manage, 0).await,
            "remove" => self.show_list(ctx, ListMode::Remove, 0).await,
            "stats" => self.show_list(ctx, ListMode::Stats, 0).await,
            "settings" => self.show_list(ctx, ListMode::Settings, 0).await,
            "add" if args.is_empty() => self.start_add(ctx).await,
            "add" => {
                self.with_flow(ctx, Flow::AddUsername, self.preview(ctx, args))
                    .await
            }
            "defaults" => ctx.show(views::defaults(&ctx.user)).await,
            "login" => self.start_login(ctx).await,
            "cookies" => self.show_cookie_sets(ctx).await,
            "whoami" => {
                let set = self.default_cookie_set(&ctx.user).await?;
                ctx.show(views::notice(crate::render::whoami_card(
                    &ctx.user,
                    set.as_ref(),
                )))
                .await
            }
            other => {
                ctx.show(views::notice(format!(
                    "🤔 Unknown command <code>/{}</code> — see /help.",
                    esc(other)
                )))
                .await
            }
        }
    }

    async fn on_document(&self, ctx: &Ctx<'_>, doc: &Document) -> Result<()> {
        match self.state.take_flow(ctx.chat_id) {
            Some(Flow::LoginCookies) => {
                let content = self.tg.download_text(doc, MAX_COOKIE_FILE_BYTES).await;
                match content {
                    Ok(text) => self.on_flow_input(ctx, Flow::LoginCookies, &text).await,
                    Err(e) => {
                        self.state.set_flow(ctx.chat_id, Flow::LoginCookies);
                        Err(e.context("could not read the file"))
                    }
                }
            }
            Some(flow) => {
                self.state.set_flow(ctx.chat_id, flow);
                bail!("I'm expecting a text message here")
            }
            None => {
                ctx.show(views::notice(
                    "📄 I received a file, but I'm not waiting for one.\n\nIf it's your \
                     <b>cookies.txt</b>, tap /login first and send it again.",
                ))
                .await
            }
        }
    }

    /// Handle text sent while a flow is pending. On failure the flow is
    /// restored so the user can simply try again (or cancel).
    async fn on_flow_input(&self, ctx: &Ctx<'_>, flow: Flow, input: &str) -> Result<()> {
        let input = input.trim();
        let res = match flow.clone() {
            Flow::AddUsername => self.preview(ctx, input).await,
            Flow::LoginCookies => {
                let cookies = parse_cookies_input(input)?;
                let fields = cookies.split("; ").count();
                self.state.set_flow(ctx.chat_id, Flow::LoginUa { cookies });
                ctx.show(views::ua_prompt(fields)).await
            }
            Flow::LoginUa { cookies } => {
                let ua = if input.eq_ignore_ascii_case("skip") {
                    ""
                } else {
                    input
                };
                self.ask_name_or_finish(ctx, cookies, ua.to_string()).await
            }
            Flow::LoginName { cookies, ua } => {
                let name = if input.eq_ignore_ascii_case("skip") {
                    None
                } else {
                    Some(set_name(input)?)
                };
                self.finish_login(ctx, &cookies, &ua, name.as_deref()).await
            }
            Flow::RenameCookieSet(id) => {
                self.db
                    .rename_cookie_set(ctx.user.id, id, &set_name(input)?)
                    .await?;
                self.show_cookie_sets(ctx).await
            }
        };
        if let Err(e) = &res {
            self.state.set_flow(ctx.chat_id, flow);
            warn!("flow input failed: {e:#}");
            ctx.show(views::prompt(format!(
                "⚠️ {}",
                esc(&truncate(&format!("{e:#}"), 300))
            )))
            .await?;
        }
        Ok(())
    }

    // ---------- callbacks ----------

    async fn on_callback_query(&self, cq: CallbackQuery) -> Result<()> {
        let Some((chat_id, message_id)) = cq
            .message
            .as_ref()
            .and_then(|m| Some((m.chat.as_ref()?.id, m.message_id)))
        else {
            return self
                .tg
                .answer_callback(&cq.id, Some("⚠️ message too old"))
                .await;
        };
        if !self.allowed(cq.from.id) {
            return self
                .tg
                .answer_callback(&cq.id, Some("⛔ you are not allowed"))
                .await;
        }
        let user = self.user(chat_id, cq.from.id).await?;
        let ctx = Ctx::new(self, user, Some(message_id), Some(cq.id));
        let data = cq.data.unwrap_or_default();
        let res = match data.parse::<Callback>() {
            Ok(cb) => self.on_callback(&ctx, cb).await,
            Err(e) => Err(e),
        };
        match res {
            Ok(()) => ctx.ack(None).await,
            Err(e) => {
                warn!("callback {data:?} failed: {e:#}");
                ctx.report(&e).await;
            }
        }
        Ok(())
    }

    async fn on_callback(&self, ctx: &Ctx<'_>, cb: Callback) -> Result<()> {
        let uid = ctx.user.id;
        match cb {
            Callback::Noop => Ok(()),
            Callback::Menu => ctx.show(views::menu()).await,
            Callback::Help => ctx.show(views::help()).await,
            Callback::Cancel => {
                self.state.clear_flow(ctx.chat_id);
                ctx.show(views::menu()).await
            }

            // cookies
            Callback::Login => self.start_login(ctx).await,
            Callback::Cookies => self.show_cookie_sets(ctx).await,
            Callback::CookieDefault(id) => {
                self.db.set_default_cookie_set(uid, id).await?;
                self.show_cookie_sets(ctx).await
            }
            Callback::CookieRename(id) => {
                let set = self.own_cookie_set(uid, id).await?;
                self.state.set_flow(ctx.chat_id, Flow::RenameCookieSet(id));
                ctx.show(views::rename_prompt(&set)).await
            }
            Callback::CookieDelete(id) => {
                let set = self.own_cookie_set(uid, id).await?;
                ctx.show(views::confirm_cookie_delete(&set)).await
            }
            Callback::CookieDeleteConfirm(id) => {
                self.db.delete_cookie_set(uid, id).await?;
                self.show_cookie_sets(ctx).await
            }
            Callback::SkipUa => match self.state.take_flow(ctx.chat_id) {
                Some(Flow::LoginUa { cookies }) => {
                    self.ask_name_or_finish(ctx, cookies, String::new()).await
                }
                _ => bail!("this login has expired — start again with /login"),
            },
            Callback::SkipName => match self.state.take_flow(ctx.chat_id) {
                Some(Flow::LoginName { cookies, ua }) => {
                    self.finish_login(ctx, &cookies, &ua, None).await
                }
                _ => bail!("this login has expired — start again with /login"),
            },

            // defaults
            Callback::Defaults => ctx.show(views::defaults(&ctx.user)).await,
            Callback::DefaultInterval(secs) => {
                ensure!(is_interval_preset(secs), "unsupported interval");
                self.db.set_user_interval(uid, secs).await?;
                ctx.show(views::defaults(&self.db.user(uid).await?)).await
            }
            Callback::DefaultToggle(t) => {
                self.db.toggle_user_setting(uid, t).await?;
                ctx.show(views::defaults(&self.db.user(uid).await?)).await
            }

            // adding accounts
            Callback::AddManual => self.start_add(ctx).await,
            Callback::AddFollowing => self.load_following(ctx).await,
            Callback::FollowPage(page) => match self.state.follows_at(ctx.chat_id, page) {
                Some(list) => {
                    ctx.show(views::following(
                        &list.items,
                        list.page,
                        self.cfg.max_follow_list,
                    ))
                    .await
                }
                None => self.load_following(ctx).await,
            },
            Callback::FollowAdd(username) => {
                let username = parse_username(&username).context("invalid username")?;
                let toast = if self.db.is_tracked(uid, &username).await? {
                    format!("{username} is already tracked")
                } else {
                    self.db.add_account(&ctx.user, &username).await?;
                    format!("✅ {username} added")
                };
                ctx.ack(Some(&toast)).await;
                match self.state.follows(ctx.chat_id) {
                    Some(list) => {
                        ctx.show(views::following(
                            &list.items,
                            list.page,
                            self.cfg.max_follow_list,
                        ))
                        .await
                    }
                    None => Ok(()),
                }
            }
            Callback::Track(username) => {
                let username = parse_username(&username).context("invalid username")?;
                if self.db.is_tracked(uid, &username).await? {
                    return ctx.show(views::already_tracked(&username)).await;
                }
                let acc = self.db.add_account(&ctx.user, &username).await?;
                ctx.show(views::tracking_started(&acc)).await
            }

            // accounts
            Callback::List(mode, page) => self.show_list(ctx, mode, page).await,
            Callback::Account(id) => {
                ctx.show(views::account(&self.account(uid, id).await?))
                    .await
            }
            Callback::AccountStats(id) => {
                let acc = self.account(uid, id).await?;
                let history = self.db.stats_history(id, STATS_HISTORY).await?;
                ctx.show(views::stats(&acc, &history)).await
            }
            Callback::AccountSettings(id) => self.show_account_settings(ctx, id).await,
            Callback::AccountCookies(id) => {
                let acc = self.account(uid, id).await?;
                let sets = self.db.list_cookie_sets(uid).await?;
                ctx.show(views::cookie_choice(&acc, &sets)).await
            }
            Callback::SetAccountCookies(id, choice) => {
                self.db.set_account_cookies(uid, id, choice).await?;
                self.show_account_settings(ctx, id).await
            }
            Callback::Pause(id) | Callback::Resume(id) => {
                let active = matches!(cb, Callback::Resume(_));
                self.db.set_account_active(uid, id, active).await?;
                ctx.show(views::account(&self.account(uid, id).await?))
                    .await
            }
            Callback::Remove(id) => {
                ctx.show(views::confirm_remove(&self.account(uid, id).await?))
                    .await
            }
            Callback::RemoveConfirm(id) => {
                let acc = self.account(uid, id).await?;
                self.db.remove_account(uid, id).await?;
                ctx.show(views::removed(&acc.username)).await
            }
            Callback::Interval(id, secs) => {
                ensure!(is_interval_preset(secs), "unsupported interval");
                self.db.set_account_interval(uid, id, secs).await?;
                self.show_account_settings(ctx, id).await
            }
            Callback::Toggle(id, t) => {
                self.db.toggle_account_setting(uid, id, t).await?;
                self.show_account_settings(ctx, id).await
            }
        }
    }

    // ---------- shared actions ----------

    async fn account(&self, user_id: i64, id: i64) -> Result<crate::db::Account> {
        self.db
            .account(user_id, id)
            .await?
            .context("account not found")
    }

    async fn own_cookie_set(&self, user_id: i64, id: i64) -> Result<CookieSet> {
        match self.db.usable_cookie_set(user_id, id).await? {
            Some(set) if !set.is_global() => Ok(set),
            Some(_) => bail!("server cookie sets can't be changed from the bot"),
            None => bail!("cookie set not found"),
        }
    }

    async fn default_cookie_set(&self, user: &User) -> Result<Option<CookieSet>> {
        match user.default_cookie_set_id {
            Some(id) => self.db.usable_cookie_set(user.id, id).await,
            None => Ok(None),
        }
    }

    /// Run `action`; on error leave `flow` pending so the user can retry.
    async fn with_flow(
        &self,
        ctx: &Ctx<'_>,
        flow: Flow,
        action: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        let res = action.await;
        if res.is_err() {
            self.state.set_flow(ctx.chat_id, flow);
        }
        res
    }

    async fn show_list(&self, ctx: &Ctx<'_>, mode: ListMode, page: usize) -> Result<()> {
        let accounts = self.db.list_accounts(ctx.user.id).await?;
        ctx.show(views::account_list(&accounts, mode, page)).await
    }

    async fn show_account_settings(&self, ctx: &Ctx<'_>, id: i64) -> Result<()> {
        let acc = self.account(ctx.user.id, id).await?;
        let set = match acc.cookies {
            CookieChoice::Set(set_id) => self.db.usable_cookie_set(ctx.user.id, set_id).await?,
            _ => None,
        };
        let label = views::cookie_label(acc.cookies, set.as_ref());
        ctx.show(views::account_settings(&acc, &label)).await
    }

    async fn show_cookie_sets(&self, ctx: &Ctx<'_>) -> Result<()> {
        let user = self.db.user(ctx.user.id).await?;
        let sets = self.db.list_cookie_sets(user.id).await?;
        ctx.show(views::cookie_sets(&sets, user.default_cookie_set_id))
            .await
    }

    async fn start_add(&self, ctx: &Ctx<'_>) -> Result<()> {
        self.state.set_flow(ctx.chat_id, Flow::AddUsername);
        ctx.show(views::add_prompt()).await
    }

    /// Look up a profile and ask for confirmation before tracking it.
    async fn preview(&self, ctx: &Ctx<'_>, input: &str) -> Result<()> {
        let Some(username) = parse_username(input) else {
            bail!("invalid username — send a name like natgeo or a link like instagram.com/natgeo");
        };
        if self.db.is_tracked(ctx.user.id, &username).await? {
            bail!("{username} is already being tracked");
        }
        let creds = self.db.user_credentials(ctx.user.id).await?;
        let profile = IgSession::new(&self.cfg, &creds)?
            .profile(&username)
            .await
            .with_context(|| format!("could not fetch {username}"))?;
        ctx.show(views::confirm_track(&profile)).await
    }

    async fn start_login(&self, ctx: &Ctx<'_>) -> Result<()> {
        self.state.set_flow(ctx.chat_id, Flow::LoginCookies);
        ctx.show(views::login_prompt(
            ctx.user.default_cookie_set_id.is_some(),
        ))
        .await
    }

    /// Ask for a name only when this adds a new set next to existing ones;
    /// known cookies are refreshed in place.
    async fn ask_name_or_finish(&self, ctx: &Ctx<'_>, cookies: String, ua: String) -> Result<()> {
        let sets = self.db.list_cookie_sets(ctx.user.id).await?;
        let mut own = sets.iter().filter(|s| !s.is_global());
        let known = own.clone().any(|s| s.cookies == cookies);
        if !known && own.next().is_some() {
            self.state
                .set_flow(ctx.chat_id, Flow::LoginName { cookies, ua });
            ctx.show(views::name_prompt()).await
        } else {
            self.finish_login(ctx, &cookies, &ua, None).await
        }
    }

    /// Save the cookies, make them the default and test them.
    async fn finish_login(
        &self,
        ctx: &Ctx<'_>,
        cookies: &str,
        ua: &str,
        name: Option<&str>,
    ) -> Result<()> {
        let set = self.db.save_login(ctx.user.id, cookies, ua, name).await?;
        self.state.clear_flow(ctx.chat_id);

        let creds = set.credentials();
        let mut lines = vec![format!(
            "🔑 Cookies saved as <b>{}</b> ⭐ (your default)\n🌐 User-Agent: <code>{}</code>",
            esc(&set.name),
            esc(&truncate(creds.user_agent(), 70))
        )];
        let identity = creds.identity();
        match (&identity.user_id, identity.has_session) {
            (Some(id), true) => {
                let test = match IgSession::new(&self.cfg, &creds) {
                    Ok(session) => session.following(id, 1).await.map(drop),
                    Err(e) => Err(e),
                };
                lines.push(match test {
                    Ok(()) => format!("✅ Authenticated as Instagram id <code>{}</code>", esc(id)),
                    Err(e) => format!(
                        "⚠️ Saved, but the login test failed: {}\n\nThis may be temporary (rate \
                         limiting). Make sure <code>sessionid</code>, <code>csrftoken</code> and \
                         <code>ds_user_id</code> are included.",
                        esc(&truncate(&e.to_string(), 140))
                    ),
                });
            }
            (Some(_), false) => lines.push(
                "⚠️ No <code>sessionid</code> found — stories and the following list need it."
                    .into(),
            ),
            (None, _) => lines
                .push("⚠️ No <code>ds_user_id</code> found — the following list needs it.".into()),
        }
        ctx.show(views::notice(lines.join("\n"))).await
    }

    /// Fetch the user's following list with their own cookies.
    async fn load_following(&self, ctx: &Ctx<'_>) -> Result<()> {
        let Some(creds) = self.db.own_credentials(ctx.user.id).await? else {
            return ctx.show(views::cookies_required()).await;
        };
        let identity = creds.identity();
        let (Some(ig_id), true) = (identity.user_id, identity.has_session) else {
            return ctx.show(views::cookies_required()).await;
        };
        // Loading can take a while: answer the button press right away.
        ctx.ack(Some("⏳ Loading your following list…")).await;
        let result = self.fetch_following(&creds, &ig_id).await;
        match result {
            Ok(list) => {
                self.state.set_follows(ctx.chat_id, list.clone());
                ctx.show(views::following(&list, 0, self.cfg.max_follow_list))
                    .await
            }
            Err(e) => {
                ctx.show(views::notice(format!(
                    "⚠️ Could not load your following list:\n{}",
                    esc(&truncate(&format!("{e:#}"), 200))
                )))
                .await
            }
        }
    }

    async fn fetch_following(
        &self,
        creds: &Credentials,
        ig_id: &str,
    ) -> Result<Vec<crate::ig::Followee>> {
        IgSession::new(&self.cfg, creds)?
            .following(ig_id, self.cfg.max_follow_list)
            .await
    }
}

/// Per-update context: who is talking and where to answer.
struct Ctx<'a> {
    bot: &'a Bot,
    user: User,
    chat_id: i64,
    /// Message to edit in place (set for button presses).
    edit: Option<i64>,
    callback_id: Option<String>,
    acked: AtomicBool,
}

impl<'a> Ctx<'a> {
    fn new(bot: &'a Bot, user: User, edit: Option<i64>, callback_id: Option<String>) -> Self {
        Self {
            bot,
            chat_id: user.tg_chat_id,
            user,
            edit,
            callback_id,
            acked: AtomicBool::new(false),
        }
    }

    /// Edit the pressed message, or send a new one for commands/text.
    async fn show(&self, view: View) -> Result<()> {
        let tg = &self.bot.tg;
        match self.edit {
            Some(mid) => {
                tg.edit_message(self.chat_id, mid, &view.text, Some(&view.keyboard))
                    .await
            }
            None => {
                tg.send_message(self.chat_id, &view.text, Some(&view.keyboard), false)
                    .await
            }
        }
    }

    /// Answer the callback query once (no-op for messages or when already answered).
    async fn ack(&self, toast: Option<&str>) {
        let Some(id) = &self.callback_id else { return };
        if self.acked.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Err(e) = self.bot.tg.answer_callback(id, toast).await {
            warn!("answerCallbackQuery failed: {e:#}");
        }
    }

    /// Tell the user something went wrong: a toast if possible, else a message.
    async fn report(&self, e: &anyhow::Error) {
        let text = format!("⚠️ {}", truncate(&format!("{e:#}"), 180));
        if self.callback_id.is_some() && !self.acked.load(Ordering::SeqCst) {
            self.ack(Some(&text)).await;
        } else if let Err(e) = self
            .bot
            .tg
            .send_message(self.chat_id, &esc(&text), None, false)
            .await
        {
            warn!("error report not sent: {e:#}");
        }
    }
}

fn update_chat_id(update: &Update) -> Option<i64> {
    let msg = update
        .message
        .as_ref()
        .or_else(|| update.callback_query.as_ref()?.message.as_ref())?;
    msg.chat.as_ref().map(|c| c.id)
}

/// `/cmd@bot args` → `("cmd", "args")`; `None` for non-command text.
fn parse_command(text: &str) -> Option<(String, &str)> {
    let rest = text.trim().strip_prefix('/')?;
    let (head, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let cmd = head.split('@').next().unwrap_or_default().to_lowercase();
    Some((cmd, args.trim()))
}

/// Accept `name`, `@name`, an Instagram profile URL or a t.me link (Telegram
/// sometimes rewrites `@name` into one). Returns the lowercase username.
fn parse_username(input: &str) -> Option<String> {
    let raw = input.trim().trim_start_matches('@');
    let mut name = instagram::parse_target(raw).0;
    if name.is_empty()
        && let Some((_, rest)) = raw.split_once("t.me/")
    {
        name = rest
            .split(['/', '?'])
            .next()
            .unwrap_or_default()
            .to_string();
    }
    let name = name.to_lowercase();
    let valid = (1..=30).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
    valid.then_some(name)
}

/// Cookie set names: letters, digits, space, `-`, `_`, `.`; trimmed and short.
fn set_name(input: &str) -> Result<String> {
    let name: String = input
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
        .take(MAX_SET_NAME)
        .collect();
    let name = name.trim().to_string();
    ensure!(
        !name.is_empty(),
        "the name can't be empty — use letters, digits, spaces, - and _"
    );
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_parse() {
        assert_eq!(parse_command("/start"), Some(("start".into(), "")));
        assert_eq!(
            parse_command(" /Add@gra_bot  natgeo "),
            Some(("add".into(), "natgeo"))
        );
        assert_eq!(parse_command("hello"), None);
    }

    #[test]
    fn usernames_parse() {
        assert_eq!(parse_username("@NatGeo").as_deref(), Some("natgeo"));
        assert_eq!(
            parse_username("https://www.instagram.com/nat.geo_1/").as_deref(),
            Some("nat.geo_1")
        );
        assert_eq!(
            parse_username("https://t.me/natgeo").as_deref(),
            Some("natgeo")
        );
        assert_eq!(parse_username("not valid!"), None);
        assert_eq!(parse_username(&"a".repeat(31)), None);
    }

    #[test]
    fn set_names_are_sanitized() {
        assert_eq!(set_name("  my <work> set  ").unwrap(), "my work set");
        assert!(set_name("<>").is_err());
        assert_eq!(set_name(&"x".repeat(40)).unwrap().len(), MAX_SET_NAME);
    }

    #[test]
    fn commands_fit_telegram_limits() {
        for (cmd, desc) in COMMANDS {
            assert!(cmd.len() <= 32 && cmd.chars().all(|c| c.is_ascii_lowercase()));
            assert!((1..=256).contains(&desc.len()));
        }
    }
}

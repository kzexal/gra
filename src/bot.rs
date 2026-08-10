use crate::config::{Config, INTERVALS};
use crate::db::{Account, Db, User};
use crate::fmt;
use crate::ig::{IgSession, parse_cookies_input};
use crate::state::{Flow, State};
use crate::tg::{Tg, btn, kb};
use anyhow::Result;
use std::sync::Arc;
use tracing::{error, warn};

const PAGE_SIZE: usize = 6;

pub async fn run_listener(db: Arc<Db>, tg: Arc<Tg>, cfg: Config, st: Arc<State>) {
    let mut offset = 0i64;
    loop {
        match tg.get_updates(offset, 30).await {
            Ok(updates) => {
                for u in updates {
                    offset = u.update_id + 1;
                    if let Err(e) = handle_update(&db, &tg, &cfg, &st, u).await {
                        error!("update handler failed: {e:#}");
                    }
                }
            }
            Err(e) => {
                error!("getUpdates failed: {e:#}");
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
        }
    }
}

pub async fn handle_update(
    db: &Arc<Db>,
    tg: &Tg,
    cfg: &Config,
    st: &Arc<State>,
    update: crate::tg::Update,
) -> Result<()> {
    if let Some(cq) = update.callback_query {
        let chat_id = cq
            .message
            .as_ref()
            .and_then(|m| m.chat.as_ref())
            .map(|c| c.id);
        let Some(chat_id) = chat_id else {
            let _ = tg
                .answer_callback_query(&cq.id, Some("⚠️ no chat context"))
                .await;
            return Ok(());
        };
        if !allowed(cfg, cq.from.id) {
            let _ = tg
                .answer_callback_query(&cq.id, Some("⛔ you are not allowed"))
                .await;
            return Ok(());
        }
        let user = db.get_or_create_user(chat_id, cq.from.id).await?;
        let message_id = cq.message.as_ref().map(|m| m.message_id);
        let data = cq.data.clone().unwrap_or_default();
        // Acknowledge as soon as possible; a toast is sent for action results.
        let _ = tg.answer_callback_query(&cq.id, None).await;
        if let Err(e) =
            handle_callback(db, tg, cfg, st, &user, chat_id, message_id, &cq.id, &data).await
        {
            warn!("callback {data:?} failed: {e:#}");
            let _ = tg
                .answer_callback_query(&cq.id, Some(&fmt::truncate(&format!("⚠️ {e}"), 180)))
                .await;
        }
        return Ok(());
    }

    let Some(msg) = update.message else {
        return Ok(());
    };
    let chat_id = msg.chat.as_ref().map(|c| c.id).unwrap_or(0);
    let Some(from) = &msg.from else { return Ok(()) };
    if !allowed(cfg, from.id) {
        let _ = tg
            .send_message(
                chat_id,
                "⛔ <b>You are not allowed to use this bot.</b>",
                None,
                None,
                true,
            )
            .await;
        return Ok(());
    }
    let user = db.get_or_create_user(chat_id, from.id).await?;
    let text = msg.text.clone().unwrap_or_default();
    let reply_to = None; // no "reply" UI on menus

    // A file (e.g. a cookies.txt upload): download and treat its content as text.
    if let Some(doc) = &msg.document {
        if let Some(flow) = st.take_flow(chat_id) {
            let content = match tg.download_document_text(doc).await {
                Ok(t) => t,
                Err(e) => {
                    st.set_flow(chat_id, flow);
                    warn!("document download failed: {e:#}");
                    let _ = tg
                        .send_message(
                            chat_id,
                            &format!("⚠️ could not read the file: {e}"),
                            None,
                            reply_to,
                            true,
                        )
                        .await;
                    return Ok(());
                }
            };
            let res = handle_flow_input(db, tg, cfg, st, &user, chat_id, flow, &content).await;
            if res.is_err() {
                st.set_flow(chat_id, flow);
                let _ = tg
                    .send_message(
                        chat_id,
                        &format!("⚠️ {}", res.err().unwrap()),
                        Some(&kb(vec![vec![btn("❌ Cancel", "cancel")]])),
                        reply_to,
                        true,
                    )
                    .await;
            }
            return Ok(());
        }
        let _ = tg
            .send_message(
                chat_id,
                "📄 I received a file, but I'm not waiting for one.\n\nIf that's your \
                 <b>cookies.txt</b>, tap /login first, then send the file again.",
                None,
                reply_to,
                true,
            )
            .await;
        return Ok(());
    }

    // In-flow input first (unless it's a command like /cancel).
    if !text.trim_start().starts_with('/')
        && let Some(flow) = st.take_flow(chat_id)
    {
        if let Err(e) = handle_flow_input(db, tg, cfg, st, &user, chat_id, flow, &text).await {
            warn!("flow input failed: {e:#}");
            let _ = tg
                .send_message(
                    chat_id,
                    &format!("⚠️ {e}"),
                    Some(&kb(vec![vec![btn("❌ Cancel", "cancel")]])),
                    reply_to,
                    true,
                )
                .await;
        }
        return Ok(());
    }

    let cmd = text
        .trim()
        .split('@')
        .next()
        .unwrap_or("")
        .trim()
        .trim_start_matches('/')
        .to_lowercase();
    match cmd.as_str() {
        "start" => welcome(tg, chat_id, reply_to).await?,
        "help" => send_help(tg, chat_id, reply_to).await?,
        "menu" => menu(tg, chat_id, reply_to, None).await?,
        "accounts" => list_view(db, tg, &user, chat_id, None, 0, Mode::Manage).await?,
        "add" => {
            st.set_flow(chat_id, Flow::AddUsername);
            tg.send_message(
                chat_id,
                "➕ <b>Add account</b>\n\nSend me the Instagram username you want to track (without @).",
                Some(&kb(vec![vec![btn("❌ Cancel", "cancel")]])),
                reply_to,
                true,
            )
            .await?;
        }
        "remove" => list_view(db, tg, &user, chat_id, None, 0, Mode::Remove).await?,
        "stats" => list_view(db, tg, &user, chat_id, None, 0, Mode::Stats).await?,
        "settings" => list_view(db, tg, &user, chat_id, None, 0, Mode::Settings).await?,
        "defaults" => defaults_panel(tg, &user, chat_id, None).await?,
        "login" => login_prompt(tg, st, chat_id, &user, None).await?,
        "cookies" => cookies_panel(db, tg, &user, chat_id, None).await?,
        "whoami" => {
            tg.send_message(chat_id, &fmt::whoami_card(&user), None, reply_to, true)
                .await?;
        }
        "cancel" => {
            st.clear_flow(chat_id);
            menu(tg, chat_id, reply_to, None).await?;
        }
        "" => {
            tg.send_message(
                chat_id,
                "Use the buttons below, or /help.",
                Some(&menu_kb()),
                reply_to,
                true,
            )
            .await?;
        }
        other => {
            tg.send_message(
                chat_id,
                &format!(
                    "🤔 Unknown command <code>/{}</code>\n\nUse /help to see what I can do.",
                    fmt::esc(other)
                ),
                None,
                reply_to,
                true,
            )
            .await?;
        }
    }
    Ok(())
}

fn allowed(cfg: &Config, user_id: i64) -> bool {
    cfg.allowed_user_ids.is_empty() || cfg.allowed_user_ids.contains(&user_id)
}

// ---------------- flows ----------------

#[allow(clippy::too_many_arguments)]
async fn handle_flow_input(
    db: &Arc<Db>,
    tg: &Tg,
    cfg: &Config,
    st: &Arc<State>,
    user: &User,
    chat_id: i64,
    flow: Flow,
    input: &str,
) -> Result<()> {
    match flow {
        Flow::AddUsername => {
            // Accept `@user`, `user`, an Instagram profile URL, or a t.me link
            // (Telegram autocorrects `@user` into one when typed).
            let raw = input.trim().trim_start_matches('@');
            let mut username = instagram::parse_target(raw).0;
            if username.is_empty()
                && let Some((_, rest)) = raw.split_once("t.me/")
            {
                username = rest.split('/').next().unwrap_or("").to_string();
            }
            let username = username.to_lowercase();
            if !is_valid_username(&username) {
                st.set_flow(chat_id, Flow::AddUsername);
                anyhow::bail!(
                    "invalid username — send a name like <code>heyhelen_asmr</code> or a profile \
                     link like <code>instagram.com/heyhelen_asmr</code>"
                );
            }
            if db.account_by_username(user.id, &username).await?.is_some() {
                anyhow::bail!("@{username} is already being tracked");
            }
            let session = session_for(user, cfg);
            match session.account_info(&username).await {
                Ok(info) => {
                    let mut text = format!("👤 {}", fmt::ig_link(&info.username));
                    if let Some(f) = &info.full_name
                        && !f.is_empty()
                    {
                        text.push_str(&format!("\n👤 {}", fmt::esc(f)));
                    }
                    text.push_str(&format!(
                        "\n👥 {} followers · 🧑 {} following · 🖼 {} posts",
                        fmt::num(info.followers),
                        fmt::num(info.following),
                        fmt::num(info.posts)
                    ));
                    if info.is_private {
                        text.push_str(
                            "\n🔒 <b>private profile</b> — needs your cookies to fetch posts",
                        );
                    }
                    text.push_str(
                        "\n\nTrack it? New posts & stories will be delivered here. Only new content \
                         from now on — no backfill.",
                    );
                    tg.send_message(
                        chat_id,
                        &text,
                        Some(&kb(vec![vec![
                            btn("✅ Track", format!("acc_track:{}", info.username)),
                            btn("❌ Cancel", "cancel"),
                        ]])),
                        None,
                        true,
                    )
                    .await?;
                }
                Err(e) => {
                    st.set_flow(chat_id, Flow::AddUsername);
                    anyhow::bail!("could not fetch @{username}: {e}");
                }
            }
        }
        Flow::LoginCookies => match parse_cookies_input(input) {
            Ok(normalized) => {
                st.set_flow(chat_id, Flow::LoginUa);
                let fields = normalized.split(';').count();
                st.set_pending_cookies(chat_id, normalized);
                tg.send_message(
                    chat_id,
                    &format!(
                        "✅ Cookies parsed (<b>{fields}</b> fields).\n\nNow send your browser's \
                         <b>User-Agent</b> string (the browser the cookies were exported from), \
                         or press ⏭ Skip to use the default.",
                    ),
                    Some(&kb(vec![
                        vec![btn("⏭ Skip (default UA)", "ua:skip")],
                        vec![btn("❌ Cancel", "cancel")],
                    ])),
                    None,
                    true,
                )
                .await?;
            }
            Err(e) => {
                st.set_flow(chat_id, Flow::LoginCookies);
                anyhow::bail!("{e}");
            }
        },
        Flow::LoginUa => {
            let ua = if input.trim().eq_ignore_ascii_case("skip") {
                instagram::UA_DEFAULT.to_string()
            } else {
                input.trim().to_string()
            };
            maybe_ask_cookie_name(db, tg, cfg, st, user, chat_id, ua).await?;
        }
        Flow::LoginName => {
            let ua = st
                .take_pending_ua(chat_id)
                .unwrap_or_else(|| instagram::UA_DEFAULT.to_string());
            let name = if input.trim().eq_ignore_ascii_case("skip") {
                None
            } else {
                Some(input.trim().to_string())
            };
            finish_login(db, tg, cfg, st, user, chat_id, ua, name).await?;
        }
        Flow::LoginRename(set_id) => {
            let name = sanitize_set_name(input.trim());
            if name.is_empty() {
                st.set_flow(chat_id, Flow::LoginRename(set_id));
                anyhow::bail!("name can't be empty — letters, digits, spaces, - and _ only");
            }
            let set = db
                .get_cookie_set(set_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("cookie set not found"))?;
            if set.user_id != user.id {
                anyhow::bail!("not your cookie set");
            }
            // keep names unique per user
            let sets = db.list_cookie_sets(user.id).await?;
            let taken = sets.iter().any(|s| {
                s.id != set_id && s.user_id == user.id && s.name.eq_ignore_ascii_case(&name)
            });
            if taken {
                st.set_flow(chat_id, Flow::LoginRename(set_id));
                anyhow::bail!("a set named <b>{name}</b> already exists");
            }
            db.rename_cookie_set(set_id, &name).await?;
            st.clear_flow(chat_id);
            cookies_panel(db, tg, user, chat_id, None).await?;
        }
    }
    Ok(())
}

/// After the UA step: if the user already has cookie sets, ask for a name so
/// sets stay distinguishable; otherwise save straight away as "default".
async fn maybe_ask_cookie_name(
    db: &Arc<Db>,
    tg: &Tg,
    cfg: &Config,
    st: &Arc<State>,
    user: &User,
    chat_id: i64,
    ua: String,
) -> Result<()> {
    let sets = db.list_cookie_sets(user.id).await?;
    let has_own = sets.iter().any(|s| s.user_id == user.id);
    if has_own {
        st.set_flow(chat_id, Flow::LoginName);
        st.set_pending_ua(chat_id, ua);
        tg.send_message(
            chat_id,
            "🏷 <b>Name this cookie set</b>\n\nGive it a short name (e.g. <code>main</code>, \
             <code>work</code>, <code>friend</code>) so you can tell sets apart and link them to \
             accounts — or press ⏭ Skip for <code>default</code>.",
            Some(&kb(vec![
                vec![btn("⏭ Skip (default)", "name:skip")],
                vec![btn("❌ Cancel", "cancel")],
            ])),
            None,
            true,
        )
        .await?;
    } else {
        finish_login(db, tg, cfg, st, user, chat_id, ua, None).await?;
    }
    Ok(())
}

/// Cookie set names: short, safe characters, trimmed.
fn sanitize_set_name(s: &str) -> String {
    s.chars()
        .take(24)
        .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-' || *c == '_' || *c == '.')
        .collect::<String>()
        .trim()
        .to_string()
}

#[allow(clippy::too_many_arguments)]
async fn finish_login(
    db: &Arc<Db>,
    tg: &Tg,
    cfg: &Config,
    st: &Arc<State>,
    user: &User,
    chat_id: i64,
    ua: String,
    requested_name: Option<String>,
) -> Result<()> {
    let cookies = st.take_pending_cookies(chat_id).unwrap_or_default();
    db.set_user_credentials(chat_id, &cookies, &ua).await?;
    // store as a named cookie set with a distinguishable name
    if !cookies.is_empty() {
        let sets = db.list_cookie_sets(user.id).await?;
        let own: Vec<_> = sets.into_iter().filter(|s| s.user_id == user.id).collect();
        let requested = requested_name
            .as_deref()
            .map(sanitize_set_name)
            .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case("skip"));
        let name = requested.clone().unwrap_or_else(|| "default".to_string());
        if let Some(existing) = own.iter().find(|s| s.cookies == cookies) {
            // same cookies again -> update in place (keeps account links)
            let _ = db
                .update_cookie_set(existing.id, &name, &cookies, &ua)
                .await;
        } else {
            // unique name: "default", "default 2", ... when the name is taken
            let taken = |n: &str| own.iter().any(|s| s.name.eq_ignore_ascii_case(n));
            let mut final_name = name.clone();
            let mut i = 2;
            while taken(&final_name) {
                final_name = format!("{name} {i}");
                i += 1;
            }
            let _ = db.add_cookie_set(user.id, &final_name, &cookies, &ua).await;
        }
    }
    st.clear_flow(chat_id);

    let session = session_for(user, cfg);
    let (ds_id, has_session) = crate::ig::cookie_account(&cookies);
    let mut lines = vec![
        "🔑 <b>Cookies saved</b> ✅".to_string(),
        format!(
            "🌐 User-Agent: <code>{}</code>",
            fmt::esc(&fmt::truncate(&ua, 70))
        ),
    ];
    if let Some(id) = &ds_id {
        if has_session {
            match session.following_list(id, 1).await {
                Ok(_) => lines.push(format!(
                    "✅ Authenticated as Instagram id <code>{id}</code>"
                )),
                Err(e) => lines.push(format!(
                    "⚠️ Saved, but the login test failed: {}\n\nIt may be temporary (rate \
                     limiting) — stories and your following list will work if it succeeds later. \
                     The three cookies that matter: <code>sessionid</code>, <code>csrftoken</code>, \
                     <code>ds_user_id</code>.",
                    fmt::esc(&fmt::truncate(&format!("{e}"), 140))
                )),
            }
        } else {
            lines.push(
                "⚠️ No <code>sessionid</code> found — stories and the following list won't work \
                 without it. Add it and /login again."
                    .into(),
            );
        }
    } else {
        lines.push(
            "⚠️ No <code>ds_user_id</code> found — add it for the following list and stats.".into(),
        );
    }
    lines.push("\nYou can now add accounts — including your own following list.".into());
    tg.send_message(chat_id, &lines.join("\n"), Some(&menu_kb()), None, true)
        .await?;
    let _ = db;
    Ok(())
}

// ---------------- callbacks ----------------

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Manage,
    Remove,
    Stats,
    Settings,
}

#[allow(clippy::too_many_arguments)]
async fn handle_callback(
    db: &Arc<Db>,
    tg: &Tg,
    cfg: &Config,
    st: &Arc<State>,
    user: &User,
    chat_id: i64,
    message_id: Option<i64>,
    cq_id: &str,
    data: &str,
) -> Result<()> {
    let mid = || message_id.ok_or_else(|| anyhow::anyhow!("no message context"));
    match data {
        "menu" | "back" => menu(tg, chat_id, None, Some(mid()?)).await,
        "help" => send_help(tg, chat_id, None).await,
        "noop" => Ok(()),
        "cancel" => {
            st.clear_flow(chat_id);
            menu(tg, chat_id, None, Some(mid()?)).await
        }
        "login" => login_prompt(tg, st, chat_id, user, Some(mid()?)).await,
        "cookies" => cookies_panel(db, tg, user, chat_id, Some(mid()?)).await,
        "cookies_add" => login_prompt(tg, st, chat_id, user, Some(mid()?)).await,
        s if s.starts_with("cookies_del:") => {
            let id: i64 = s[12..].parse()?;
            let set = db
                .get_cookie_set(id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("not found"))?;
            if set.user_id == 0 {
                anyhow::bail!("global cookie sets can't be deleted from the bot");
            }
            let _ = tg
                .edit_message_text(
                    chat_id,
                    mid()?,
                    &format!(
                        "🗑 Delete cookie set <b>{}</b>?\n\nAccounts linked to it will fall back to Auto.",
                        fmt::esc(&set.name)
                    ),
                    Some(&kb(vec![vec![
                        btn("✅ Yes, delete", format!("cookies_del_yes:{id}")),
                        btn("🔙 No", "cookies"),
                    ]])),
                )
                .await;
            Ok(())
        }
        s if s.starts_with("cookies_del_yes:") => {
            let id: i64 = s[16..].parse()?;
            db.delete_cookie_set(id, user.id).await?;
            cookies_panel(db, tg, user, chat_id, Some(mid()?)).await
        }
        "ua:skip" => {
            maybe_ask_cookie_name(
                db,
                tg,
                cfg,
                st,
                user,
                chat_id,
                instagram::UA_DEFAULT.to_string(),
            )
            .await
        }
        "name:skip" => {
            let ua = st
                .take_pending_ua(chat_id)
                .unwrap_or_else(|| instagram::UA_DEFAULT.to_string());
            finish_login(db, tg, cfg, st, user, chat_id, ua, None).await
        }
        s if s.starts_with("cookies_rename:") => {
            let id: i64 = s[15..].parse()?;
            let set = db
                .get_cookie_set(id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("cookie set not found"))?;
            if set.user_id != user.id {
                anyhow::bail!("not your cookie set");
            }
            st.set_flow(chat_id, Flow::LoginRename(id));
            tg.send_message(
                chat_id,
                &format!(
                    "🏷 <b>Rename</b> <code>{}</code>\n\nSend the new name.",
                    fmt::esc(&set.name)
                ),
                Some(&kb(vec![vec![btn("❌ Cancel", "cancel")]])),
                None,
                true,
            )
            .await?;
            Ok(())
        }
        "defs" => defaults_panel(tg, user, chat_id, Some(mid()?)).await,
        "add:manual" => {
            st.set_flow(chat_id, Flow::AddUsername);
            let _ = tg
                .edit_message_text(
                    chat_id,
                    mid()?,
                    "➕ <b>Add account</b>\n\nSend me the Instagram username you want to track (without @).",
                    Some(&kb(vec![vec![btn("❌ Cancel", "cancel")]])),
                )
                .await;
            Ok(())
        }
        "add:following" => {
            if user.ig_cookies.is_empty() {
                let _ = tg
                    .edit_message_text(
                        chat_id,
                        mid()?,
                        "🔑 <b>Cookies required</b>\n\nTo list accounts from your subscriptions, \
                         add your Instagram cookies first via /login.",
                        Some(&kb(vec![vec![btn("🔑 Add cookies", "login")]])),
                    )
                    .await;
                Ok(())
            } else {
                fetch_following(tg, cfg, st, user, chat_id, mid()?, 0).await
            }
        }
        s if s.starts_with("accs:") => {
            let page = s[5..].parse().unwrap_or(0);
            list_view(db, tg, user, chat_id, Some(mid()?), page, Mode::Manage).await
        }
        s if s.starts_with("rm:") => {
            let page = s[3..].parse().unwrap_or(0);
            list_view(db, tg, user, chat_id, Some(mid()?), page, Mode::Remove).await
        }
        s if s.starts_with("sts:") => {
            let page = s[4..].parse().unwrap_or(0);
            list_view(db, tg, user, chat_id, Some(mid()?), page, Mode::Stats).await
        }
        s if s.starts_with("set:") => {
            let page = s[4..].parse().unwrap_or(0);
            list_view(db, tg, user, chat_id, Some(mid()?), page, Mode::Settings).await
        }
        s if s.starts_with("acc:") => {
            let acc = owned_account(db, user, &s[4..]).await?;
            account_panel(db, tg, chat_id, mid()?, &acc).await
        }
        s if s.starts_with("acc_stats:") => {
            let acc = owned_account(db, user, &s[10..]).await?;
            stats_panel(db, tg, chat_id, mid()?, &acc).await
        }
        s if s.starts_with("acc_settings:") => {
            let acc = owned_account(db, user, &s[13..]).await?;
            settings_panel(db, tg, chat_id, mid()?, &acc).await
        }
        s if s.starts_with("acc_cookie:") => {
            let acc = owned_account(db, user, &s[11..]).await?;
            cookie_pick_panel(db, tg, user, chat_id, mid()?, &acc).await
        }
        s if s.starts_with("acc_cookie_set:") => {
            let rest = &s[15..];
            let (id, set) = rest
                .split_once(':')
                .ok_or_else(|| anyhow::anyhow!("bad callback"))?;
            let acc = owned_account(db, user, id).await?;
            let set: i64 = set.parse()?;
            let linked = match set {
                0 => None,      // auto
                -1 => Some(-1), // explicit none
                n => Some(n),
            };
            if linked == Some(-1) {
                db.set_account_cookie_set(acc.id, None).await?;
                // mark "none" explicitly via the account settings JSON
                let mut s2 = acc.settings.clone();
                s2.no_cookies = true;
                db.set_account_settings_json(acc.id, &s2).await?;
            } else {
                let mut s2 = acc.settings.clone();
                s2.no_cookies = false;
                db.set_account_settings_json(acc.id, &s2).await?;
                db.set_account_cookie_set(acc.id, linked).await?;
            }
            let acc = db.get_account(acc.id).await?.unwrap();
            settings_panel(db, tg, chat_id, mid()?, &acc).await
        }
        s if s.starts_with("acc_pause:") => {
            let acc = owned_account(db, user, &s[10..]).await?;
            db.set_account_active(acc.id, false).await?;
            account_panel(db, tg, chat_id, mid()?, &acc).await
        }
        s if s.starts_with("acc_resume:") => {
            let acc = owned_account(db, user, &s[11..]).await?;
            db.set_account_active(acc.id, true).await?;
            account_panel(db, tg, chat_id, mid()?, &acc).await
        }
        s if s.starts_with("acc_remove:") => {
            let acc = owned_account(db, user, &s[11..]).await?;
            let _ = tg
                .edit_message_text(
                    chat_id,
                    mid()?,
                    &format!(
                        "🗑 Remove {}?\n\nAll its stats and history will be deleted.",
                        fmt::ig_link(&acc.username)
                    ),
                    Some(&kb(vec![vec![
                        btn("✅ Yes, remove", format!("acc_remove_yes:{}", acc.id)),
                        btn("🔙 No", format!("acc:{}", acc.id)),
                    ]])),
                )
                .await;
            Ok(())
        }
        s if s.starts_with("acc_remove_yes:") => {
            let acc = owned_account(db, user, &s[15..]).await?;
            db.remove_account(acc.id).await?;
            let _ = tg
                .edit_message_text(
                    chat_id,
                    mid()?,
                    &format!("🗑 {} removed.", fmt::ig_link(&acc.username)),
                    Some(&menu_kb()),
                )
                .await;
            Ok(())
        }
        s if s.starts_with("acc_interval:") => {
            let rest = &s[13..];
            let (id, secs) = rest
                .split_once(':')
                .ok_or_else(|| anyhow::anyhow!("bad callback"))?;
            let acc = owned_account(db, user, id).await?;
            db.set_account_interval(acc.id, secs.parse()?).await?;
            let acc = db.get_account(acc.id).await?.unwrap();
            settings_panel(db, tg, chat_id, mid()?, &acc).await
        }
        s if s.starts_with("acc_toggle:") => {
            let rest = &s[11..];
            let (id, key) = rest
                .split_once(':')
                .ok_or_else(|| anyhow::anyhow!("bad callback"))?;
            let acc = owned_account(db, user, id).await?;
            let cur = match key {
                "posts" => acc.settings.send_posts,
                "stories" => acc.settings.send_stories,
                "videos" => acc.settings.send_videos,
                "followers" => acc.settings.track_followers,
                _ => anyhow::bail!("unknown setting"),
            };
            db.set_account_setting(acc.id, key, !cur).await?;
            let acc = db.get_account(acc.id).await?.unwrap();
            settings_panel(db, tg, chat_id, mid()?, &acc).await
        }
        s if s.starts_with("acc_track:") => {
            let username = s[10..].to_lowercase();
            if db.account_by_username(user.id, &username).await?.is_some() {
                let _ = tg
                    .edit_message_text(
                        chat_id,
                        mid()?,
                        &format!(
                            "⚠️ <b>@{}</b> is already being tracked.",
                            fmt::esc(&username)
                        ),
                        Some(&kb(vec![vec![btn("📋 Accounts", "accs:0")]])),
                    )
                    .await;
                return Ok(());
            }
            let id = db
                .add_account(
                    user.id,
                    &username,
                    user.settings.interval_secs,
                    &settings_from(user, cfg),
                )
                .await?;
            let acc = db.get_account(id).await?.unwrap();
            let _ = tg
                .edit_message_text(
                    chat_id,
                    mid()?,
                    &format!(
                        "✅ Tracking {}\n⏱ every {}\n\nFirst check will run shortly.",
                        fmt::ig_link(&acc.username),
                        fmt::fmt_interval(acc.poll_interval_secs)
                    ),
                    Some(&kb(vec![vec![
                        btn("📋 Accounts", "accs:0"),
                        btn("⚙️", format!("acc_settings:{id}")),
                    ]])),
                )
                .await;
            Ok(())
        }
        s if s.starts_with("fol_page:") => {
            let page = s[9..].parse().unwrap_or(0);
            st.set_follow_page(chat_id, page);
            let _ = tg
                .edit_message_text(chat_id, mid()?, "Loading…", None)
                .await;
            follow_list(tg, st, user, chat_id, mid()?, page).await
        }
        s if s.starts_with("fol_add:") => {
            let username = s[8..].to_lowercase();
            if db.account_by_username(user.id, &username).await?.is_some() {
                let _ = tg
                    .answer_callback_query(cq_id, Some(&format!("⚠️ {username} already tracked")))
                    .await;
                return Ok(());
            }
            db.add_account(
                user.id,
                &username,
                user.settings.interval_secs,
                &settings_from(user, cfg),
            )
            .await?;
            let _ = tg
                .answer_callback_query(cq_id, Some(&format!("✅ {username} added")))
                .await;
            // stay on the list (same page) so a large following list can be
            // browsed page by page
            let page = st.follow_page(chat_id);
            follow_list(tg, st, user, chat_id, mid()?, page).await
        }
        s if s.starts_with("def_interval:") => {
            let secs: i64 = s[13..].parse()?;
            let mut s2 = user.settings.clone();
            s2.interval_secs = secs;
            db.set_user_settings(chat_id, &s2).await?;
            let u2 = db.user_by_chat(chat_id).await?.unwrap();
            defaults_panel(tg, &u2, chat_id, Some(mid()?)).await
        }
        s if s.starts_with("def_toggle:") => {
            let key = &s[11..];
            let mut s2 = user.settings.clone();
            match key {
                "posts" => s2.send_posts = !s2.send_posts,
                "stories" => s2.send_stories = !s2.send_stories,
                "videos" => s2.send_videos = !s2.send_videos,
                "followers" => s2.track_followers = !s2.track_followers,
                _ => anyhow::bail!("unknown setting"),
            }
            db.set_user_settings(chat_id, &s2).await?;
            let u2 = db.user_by_chat(chat_id).await?.unwrap();
            defaults_panel(tg, &u2, chat_id, Some(mid()?)).await
        }
        _ => {
            warn!("unhandled callback: {data}");
            Ok(())
        }
    }
}

async fn owned_account(db: &Arc<Db>, user: &User, id: &str) -> Result<Account> {
    let id: i64 = id.parse()?;
    let acc = db
        .get_account(id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("account not found"))?;
    if acc.user_id != user.id {
        anyhow::bail!("not your account");
    }
    Ok(acc)
}

// ---------------- views ----------------

fn menu_kb() -> crate::tg::Keyboard {
    kb(vec![
        vec![btn("📋 My accounts", "accs:0")],
        vec![
            btn("➕ Add account", "add:manual"),
            btn("➕ From my following", "add:following"),
        ],
        vec![btn("🔑 Cookies", "cookies"), btn("⚙️ Defaults", "defs")],
        vec![btn("❓ Help", "help")],
    ])
}

async fn welcome(tg: &Tg, chat_id: i64, reply_to: Option<i64>) -> Result<()> {
    tg.send_message(
        chat_id,
        "👋 <b>Welcome to Gra!</b>\n\n\
         I watch Instagram accounts for you: new <b>posts</b> and <b>stories</b> land right here, \
         with follower & post statistics tracked over time.\n\n\
         <i>Quick start</i>: tap ➕ Add account, or /cookies to attach your Instagram cookies \
         (needed for stories and for adding accounts from your following list).",
        Some(&menu_kb()),
        reply_to,
        true,
    )
    .await?;
    Ok(())
}

async fn send_help(tg: &Tg, chat_id: i64, reply_to: Option<i64>) -> Result<()> {
    let text = "❓ <b>Help</b>\n\n\
/start — main menu\n\
/accounts — your tracked accounts\n\
/add — track a new account\n\
/remove — stop tracking\n\
/stats — follower & post statistics\n\
/settings — per-account tweaks (interval, posts/stories/videos, cookies)\n\
/cookies — manage your Instagram cookie sets\n\
/defaults — defaults for new accounts\n\
/whoami — your configuration\n\n\
<i>Tips</i>\n\
• Stories require cookies from an account that follows the target.\n\
• Pick short intervals for fast story delivery.\n\
• Media is downloaded and re-uploaded to Telegram — nothing stays on disk.";
    tg.send_message(chat_id, text, Some(&menu_kb()), reply_to, true)
        .await?;
    Ok(())
}

async fn menu(tg: &Tg, chat_id: i64, reply_to: Option<i64>, edit: Option<i64>) -> Result<()> {
    let text =
        "👋 <b>Gra</b> — Instagram → Telegram\n\nTrack accounts, get new posts & stories here.";
    let k = menu_kb();
    if let Some(mid) = edit {
        tg.edit_message_text(chat_id, mid, text, Some(&k)).await?;
    } else {
        tg.send_message(chat_id, text, Some(&k), reply_to, true)
            .await?;
    }
    Ok(())
}

async fn list_view(
    db: &Arc<Db>,
    tg: &Tg,
    user: &User,
    chat_id: i64,
    edit: Option<i64>,
    page: usize,
    mode: Mode,
) -> Result<()> {
    let accounts = db.list_accounts(user.id).await?;
    if accounts.is_empty() {
        let text = "📋 <b>No accounts yet</b>\n\nAdd your first one: ➕ Add account, or list who you \
                    follow with ➕ From my following.";
        let k = kb(vec![
            vec![
                btn("➕ Add account", "add:manual"),
                btn("➕ From my following", "add:following"),
            ],
            vec![btn("🔑 Cookies", "cookies"), btn("◀️ Menu", "menu")],
        ]);
        if let Some(mid) = edit {
            tg.edit_message_text(chat_id, mid, text, Some(&k)).await?;
        } else {
            tg.send_message(chat_id, text, Some(&k), None, true).await?;
        }
        return Ok(());
    }
    let total = accounts.len();
    let pages = total.div_ceil(PAGE_SIZE).max(1);
    let page = page.min(pages - 1);
    let slice = &accounts[page * PAGE_SIZE..((page + 1) * PAGE_SIZE).min(total)];

    let (title, hint) = match mode {
        Mode::Manage => ("📋 <b>Your accounts</b>", "Tap an account to manage it."),
        Mode::Remove => ("🗑 <b>Remove account</b>", "Tap an account to remove it."),
        Mode::Stats => ("📈 <b>Statistics</b>", "Tap an account for its statistics."),
        Mode::Settings => ("⚙️ <b>Settings</b>", "Tap an account to tweak it."),
    };
    let mut text = format!("{title} ({total})\n\n{hint}\n");
    let mut rows: Vec<Vec<crate::tg::InlineKeyboardButton>> = Vec::new();
    for acc in slice {
        let status = if !acc.is_active {
            " ⏸"
        } else if acc.error.is_some() {
            " ⚠️"
        } else {
            ""
        };
        text.push_str(&format!(
            "\n• {}{} — {} followers",
            fmt::ig_link(&acc.username),
            status,
            acc.followers.map(fmt::num).unwrap_or_else(|| "?".into())
        ));
        let (label, cb) = match mode {
            Mode::Manage => (format!("📊 @{}", acc.username), format!("acc:{}", acc.id)),
            Mode::Remove => (
                format!("🗑 @{}", acc.username),
                format!("acc_remove:{}", acc.id),
            ),
            Mode::Stats => (
                format!("📈 @{}", acc.username),
                format!("acc_stats:{}", acc.id),
            ),
            Mode::Settings => (
                format!("⚙️ @{}", acc.username),
                format!("acc_settings:{}", acc.id),
            ),
        };
        rows.push(vec![btn(label, cb)]);
    }
    if pages > 1 {
        let pfx = match mode {
            Mode::Manage => "accs",
            Mode::Remove => "rm",
            Mode::Stats => "sts",
            Mode::Settings => "set",
        };
        let mut nav = Vec::new();
        if page > 0 {
            nav.push(btn("◀️", format!("{pfx}:{}", page - 1)));
        }
        nav.push(btn(format!("{}/{}", page + 1, pages), "noop"));
        if page + 1 < pages {
            nav.push(btn("▶️", format!("{pfx}:{}", page + 1)));
        }
        rows.push(nav);
    }
    rows.push(vec![
        btn("➕ Add", "add:manual"),
        btn("🔑 Cookies", "cookies"),
        btn("◀️ Menu", "menu"),
    ]);
    if let Some(mid) = edit {
        tg.edit_message_text(chat_id, mid, &text, Some(&kb(rows)))
            .await?;
    } else {
        tg.send_message(chat_id, &text, Some(&kb(rows)), None, true)
            .await?;
    }
    Ok(())
}

async fn account_panel(db: &Arc<Db>, tg: &Tg, chat_id: i64, mid: i64, acc: &Account) -> Result<()> {
    let acc = db.get_account(acc.id).await?.unwrap_or_else(|| acc.clone());
    let text = fmt::account_card(&acc);
    let rows = vec![
        vec![
            btn("📈 Stats", format!("acc_stats:{}", acc.id)),
            btn("⚙️ Settings", format!("acc_settings:{}", acc.id)),
        ],
        vec![
            if acc.is_active {
                btn("⏸ Pause", format!("acc_pause:{}", acc.id))
            } else {
                btn("▶️ Resume", format!("acc_resume:{}", acc.id))
            },
            btn("🗑 Remove", format!("acc_remove:{}", acc.id)),
        ],
        vec![btn("◀️ Back", "accs:0")],
    ];
    tg.edit_message_text(chat_id, mid, &text, Some(&kb(rows)))
        .await?;
    Ok(())
}

async fn stats_panel(db: &Arc<Db>, tg: &Tg, chat_id: i64, mid: i64, acc: &Account) -> Result<()> {
    let history = db.stats_history(acc.id, 7).await?;
    let acc = db.get_account(acc.id).await?.unwrap_or_else(|| acc.clone());
    let text = fmt::stats_card(&acc, &history);
    let rows = vec![
        vec![btn("🔄 Refresh", format!("acc_stats:{}", acc.id))],
        vec![btn("◀️ Back", format!("acc:{}", acc.id))],
    ];
    tg.edit_message_text(chat_id, mid, &text, Some(&kb(rows)))
        .await?;
    Ok(())
}

async fn settings_panel(
    db: &Arc<Db>,
    tg: &Tg,
    chat_id: i64,
    mid: i64,
    acc: &Account,
) -> Result<()> {
    let s = &acc.settings;
    let mut text = format!("⚙️ {} — settings", fmt::ig_link(&acc.username));
    text.push_str(&format!(
        "\n⏱ every {} · 🕒 last check {}\n📷 posts {} · 📖 stories {} · 🎬 videos {} · 👥 stats {}",
        fmt::fmt_interval(acc.poll_interval_secs),
        fmt::rel(acc.last_checked_at),
        fmt::on(s.send_posts),
        fmt::on(s.send_stories),
        fmt::on(s.send_videos),
        fmt::on(s.track_followers)
    ));
    text.push_str("\n\n<i>Pick a check interval or toggle what gets delivered.</i>");
    let cur = acc.poll_interval_secs;
    let int_rows: Vec<Vec<crate::tg::InlineKeyboardButton>> = INTERVALS
        .chunks(4)
        .map(|chunk| {
            chunk
                .iter()
                .map(|(secs, label)| {
                    btn(
                        format!("{}{}", label, if cur == *secs { " ✅" } else { "" }),
                        format!("acc_interval:{}:{}", acc.id, secs),
                    )
                })
                .collect()
        })
        .collect();
    let mut rows = int_rows;
    rows.push(vec![
        btn(
            format!("📷 Posts: {}", fmt::on(s.send_posts)),
            format!("acc_toggle:{}:posts", acc.id),
        ),
        btn(
            format!("📖 Stories: {}", fmt::on(s.send_stories)),
            format!("acc_toggle:{}:stories", acc.id),
        ),
    ]);
    rows.push(vec![
        btn(
            format!("🎬 Videos: {}", fmt::on(s.send_videos)),
            format!("acc_toggle:{}:videos", acc.id),
        ),
        btn(
            format!("👥 Stats: {}", fmt::on(s.track_followers)),
            format!("acc_toggle:{}:followers", acc.id),
        ),
    ]);
    // cookie set row
    let cookie_label = if s.no_cookies {
        "🚫 None".to_string()
    } else if let Some(sid) = acc.cookie_set_id {
        match db.get_cookie_set(sid).await? {
            Some(set) if set.user_id == 0 => format!("🌐 {}", set.name),
            Some(set) => set.name,
            None => "🔄 Auto".to_string(),
        }
    } else {
        "🔄 Auto".to_string()
    };
    rows.push(vec![btn(
        format!("🔑 Cookies: {cookie_label}"),
        format!("acc_cookie:{}", acc.id),
    )]);
    rows.push(vec![btn("◀️ Back", format!("acc:{}", acc.id))]);
    tg.edit_message_text(chat_id, mid, &text, Some(&kb(rows)))
        .await?;
    Ok(())
}

async fn defaults_panel(tg: &Tg, user: &User, chat_id: i64, edit: Option<i64>) -> Result<()> {
    let s = &user.settings;
    let mut text = String::from("⚙️ <b>Defaults</b> — applied to new accounts");
    text.push_str(&format!(
        "\n⏱ interval: <b>{}</b>\n📷 posts {} · 📖 stories {} · 🎬 videos {} · 👥 stats {}",
        fmt::fmt_interval(s.interval_secs),
        fmt::on(s.send_posts),
        fmt::on(s.send_stories),
        fmt::on(s.send_videos),
        fmt::on(s.track_followers)
    ));
    text.push_str("\n\n<i>Change them and every account you add from now on will use these.</i>");
    text.push_str(
        "\n🔑 <b>Cookies</b>: new accounts use Auto — your default set (or the first global 🌐 one). \
         Link a specific set per account in its ⚙️ Settings.",
    );
    let cur = s.interval_secs;
    let int_rows: Vec<Vec<crate::tg::InlineKeyboardButton>> = INTERVALS
        .chunks(4)
        .map(|chunk| {
            chunk
                .iter()
                .map(|(secs, label)| {
                    btn(
                        format!("{}{}", label, if cur == *secs { " ✅" } else { "" }),
                        format!("def_interval:{secs}"),
                    )
                })
                .collect()
        })
        .collect();
    let mut rows = int_rows;
    rows.push(vec![
        btn(
            format!("📷 Posts: {}", fmt::on(s.send_posts)),
            "def_toggle:posts".to_string(),
        ),
        btn(
            format!("📖 Stories: {}", fmt::on(s.send_stories)),
            "def_toggle:stories".to_string(),
        ),
    ]);
    rows.push(vec![
        btn(
            format!("🎬 Videos: {}", fmt::on(s.send_videos)),
            "def_toggle:videos".to_string(),
        ),
        btn(
            format!("👥 Stats: {}", fmt::on(s.track_followers)),
            "def_toggle:followers".to_string(),
        ),
    ]);
    rows.push(vec![btn("◀️ Menu", "menu")]);
    if let Some(mid) = edit {
        tg.edit_message_text(chat_id, mid, &text, Some(&kb(rows)))
            .await?;
    } else {
        tg.send_message(chat_id, &text, Some(&kb(rows)), None, true)
            .await?;
    }
    Ok(())
}

async fn login_prompt(
    tg: &Tg,
    st: &Arc<State>,
    chat_id: i64,
    user: &User,
    edit: Option<i64>,
) -> Result<()> {
    let text = if user.ig_cookies.is_empty() {
        "🔑 <b>Add cookies</b>\n\nSend me your Instagram cookies to unlock:\n• 📖 stories & \
         private profiles\n• ➕ your following list\n\n<b>What to send</b> — one of:\n• <code>k=v; k2=v2</code> \
         string\n• a <code>cookies.txt</code> file (send it as a file)\n• the cookie table from \
         your browser extension\n\n<b>Minimum set</b>: <code>sessionid</code>, <code>csrftoken</code>, \
         <code>ds_user_id</code> (export from the browser you're logged into Instagram with).\n\n\
         They are stored locally and only used to fetch Instagram data."
    } else {
        "🔑 <b>Replace cookies</b>\n\nYour cookies are already set — send new ones to replace them.\n\n\
         <code>k=v; k2=v2</code>, a <code>cookies.txt</code> file, or the browser cookie table; \
         minimum: <code>sessionid</code>, <code>csrftoken</code>, <code>ds_user_id</code>. They are \
         stored locally and only used to fetch Instagram data."
    };
    st.set_flow(chat_id, Flow::LoginCookies);
    let k = kb(vec![vec![btn("❌ Cancel", "cancel")]]);
    if let Some(mid) = edit {
        tg.edit_message_text(chat_id, mid, text, Some(&k)).await?;
    } else {
        tg.send_message(chat_id, text, Some(&k), None, true).await?;
    }
    Ok(())
}

/// /cookies — manage the user's cookie sets (own + globals from the server).
async fn cookies_panel(
    db: &Arc<Db>,
    tg: &Tg,
    user: &User,
    chat_id: i64,
    edit: Option<i64>,
) -> Result<()> {
    let sets = db.list_cookie_sets(user.id).await?;
    let mut text = String::from("🔑 <b>Cookie sets</b>\n\n");
    if sets.is_empty() {
        text.push_str("No cookies yet. Add one to unlock stories, private profiles and your following list.\n");
    }
    for s in &sets {
        let (ds, has_session) = crate::ig::cookie_account(&s.cookies);
        let icon = if ds.is_some() && has_session {
            "✅"
        } else {
            "⚠️"
        };
        let owner = if s.user_id == 0 { "🌐 " } else { "" };
        let active = if s.user_id != 0 && s.cookies == user.ig_cookies {
            " ⭐ active"
        } else {
            ""
        };
        let ds = ds.unwrap_or_default();
        let id = if ds.is_empty() {
            "no ds_user_id".to_string()
        } else {
            format!("IG {ds}")
        };
        text.push_str(&format!(
            "{icon} {owner}<b>{}</b> — {id}{}{}\n",
            fmt::esc(&s.name),
            if s.ua.is_empty() { "" } else { " · custom UA" },
            active
        ));
    }
    text.push_str(
        "\n<i>⭐ active = used for new accounts by default. Rename your sets to tell them apart \
         (e.g. <code>main</code>, <code>work</code>), and link a set to a specific account in \
         its ⚙️ Settings. 🌐 sets come from the server.</i>",
    );
    let mut rows = vec![vec![btn("➕ Add cookies", "cookies_add")]];
    for s in &sets {
        if s.user_id == 0 {
            continue;
        }
        rows.push(vec![
            btn(format!("🏷 {}", s.name), format!("cookies_rename:{}", s.id)),
            btn(format!("🗑 {}", s.name), format!("cookies_del:{}", s.id)),
        ]);
    }
    rows.push(vec![btn("◀️ Menu", "menu")]);
    let k = kb(rows);
    if let Some(mid) = edit {
        tg.edit_message_text(chat_id, mid, &text, Some(&k)).await?;
    } else {
        tg.send_message(chat_id, &text, Some(&k), None, true)
            .await?;
    }
    Ok(())
}

/// Pick which cookie set an account should use.
async fn cookie_pick_panel(
    db: &Arc<Db>,
    tg: &Tg,
    user: &User,
    chat_id: i64,
    mid: i64,
    acc: &Account,
) -> Result<()> {
    let sets = db.list_cookie_sets(user.id).await?;
    let mut text = format!(
        "🔑 <b>@{}</b> — which cookies?\n\n",
        fmt::esc(&acc.username)
    );
    text.push_str(
        "<b>Auto</b> — your default, then the first global set\n\
         <b>None</b> — anonymous (public profiles only)\n\
         Or link one of these:",
    );
    let mut rows = vec![vec![
        btn(
            format!(
                "🔄 Auto{}",
                if acc.cookie_set_id.is_none() {
                    " ✅"
                } else {
                    ""
                }
            ),
            format!("acc_cookie_set:{}:0", acc.id),
        ),
        btn(
            format!(
                "🚫 None{}",
                if acc.cookie_set_id == Some(-1) {
                    " ✅"
                } else {
                    ""
                }
            ),
            format!("acc_cookie_set:{}:-1", acc.id),
        ),
    ]];
    for s in &sets {
        let owner = if s.user_id == 0 { "🌐 " } else { "" };
        let sel = if acc.cookie_set_id == Some(s.id) {
            " ✅"
        } else {
            ""
        };
        rows.push(vec![btn(
            format!("{owner}{}{sel}", s.name),
            format!("acc_cookie_set:{}:{}", acc.id, s.id),
        )]);
    }
    rows.push(vec![btn("◀️ Back", format!("acc_settings:{}", acc.id))]);
    tg.edit_message_text(chat_id, mid, &text, Some(&kb(rows)))
        .await?;
    Ok(())
}

async fn fetch_following(
    tg: &Tg,
    cfg: &Config,
    st: &Arc<State>,
    user: &User,
    chat_id: i64,
    mid: i64,
    page: usize,
) -> Result<()> {
    let _ = tg
        .edit_message_text(chat_id, mid, "⏳ Loading your following list…", None)
        .await;
    let session = session_for(user, cfg);
    let (ds_id, _) = crate::ig::cookie_account(&user.ig_cookies);
    let Some(ds_id) = ds_id else {
        let _ = tg
            .edit_message_text(chat_id, mid, "⚠️ No ds_user_id in your cookies.", None)
            .await;
        return Ok(());
    };
    match session.following_list(&ds_id, cfg.max_follow_list).await {
        Ok(list) => {
            st.set_follows(chat_id, list.clone());
            if list.is_empty() {
                let k = menu_kb();
                let _ = tg
                    .edit_message_text(chat_id, mid, "You follow nobody? 🤔", Some(&k))
                    .await;
                return Ok(());
            }
            follow_list(tg, st, user, chat_id, mid, page).await
        }
        Err(e) => {
            let _ = tg
                .edit_message_text(
                    chat_id,
                    mid,
                    &format!(
                        "⚠️ Could not load your following list:\n{}",
                        fmt::esc(&fmt::truncate(&format!("{e}"), 200))
                    ),
                    Some(&kb(vec![vec![btn("◀️ Menu", "menu")]])),
                )
                .await;
            Ok(())
        }
    }
}

async fn follow_list(
    tg: &Tg,
    st: &Arc<State>,
    _user: &User,
    chat_id: i64,
    mid: i64,
    page: usize,
) -> Result<()> {
    let list = st.get_follows(chat_id).unwrap_or_default();
    if list.is_empty() {
        let _ = tg
            .edit_message_text(chat_id, mid, "List expired — try again.", None)
            .await;
        return Ok(());
    }
    let total = list.len();
    let pages = total.div_ceil(PAGE_SIZE).max(1);
    let page = page.min(pages - 1);
    let slice = &list[page * PAGE_SIZE..((page + 1) * PAGE_SIZE).min(total)];
    let note = if total >= 60 {
        " (showing the first 60 — refresh to reload)"
    } else {
        ""
    };
    let text = format!(
        "👥 <b>Your following</b> ({total}{note})\n\nTap ➕ to start tracking (with your default settings)."
    );
    let mut rows: Vec<Vec<crate::tg::InlineKeyboardButton>> = Vec::new();
    for u in slice {
        let mut label = format!("➕ @{}", u.username);
        if let Some(f) = &u.full_name
            && !f.is_empty()
        {
            label.push_str(&format!(" — {}", f));
        }
        if u.is_private {
            label.push_str(" 🔒");
        }
        rows.push(vec![btn(label, format!("fol_add:{}", u.username))]);
    }
    if pages > 1 {
        let mut nav = Vec::new();
        if page > 0 {
            nav.push(btn("◀️", format!("fol_page:{}", page - 1)));
        }
        nav.push(btn(format!("{}/{}", page + 1, pages), "noop"));
        if page + 1 < pages {
            nav.push(btn("▶️", format!("fol_page:{}", page + 1)));
        }
        rows.push(nav);
    }
    rows.push(vec![
        btn("🔑 Refresh list", "add:following"),
        btn("◀️ Menu", "menu"),
    ]);
    tg.edit_message_text(chat_id, mid, &text, Some(&kb(rows)))
        .await?;
    Ok(())
}

// ---------------- helpers ----------------

fn is_valid_username(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 30
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
}

fn session_for(user: &User, cfg: &Config) -> IgSession {
    IgSession::new(
        if user.ig_ua.is_empty() {
            instagram::UA_DEFAULT.to_string()
        } else {
            user.ig_ua.clone()
        },
        user.ig_cookies.clone(),
        cfg,
    )
}

/// Defaults applied to new accounts of this user (user settings AND config).
fn settings_from(user: &User, cfg: &Config) -> crate::db::AccountSettings {
    let u = &user.settings;
    crate::db::AccountSettings {
        send_posts: u.send_posts && cfg.default_send_posts,
        send_stories: u.send_stories && cfg.default_send_stories,
        send_videos: u.send_videos && cfg.default_send_videos,
        track_followers: u.track_followers && cfg.default_track_followers,
        no_cookies: false,
    }
}

//! Screens of the bot: pure functions from data to text + inline keyboard.

use super::COMMANDS;
use super::callback::{Callback, ListMode};
use crate::config::INTERVALS;
use crate::db::{Account, CookieChoice, CookieSet, Settings, Stat, Toggle, User};
use crate::ig::{Followee, Profile};
use crate::render::{self, esc, ig_link, interval_label, num, on};
use crate::tg::{Button, Keyboard};

/// Items per page in paginated lists.
pub const PAGE_SIZE: usize = 6;

pub struct View {
    pub text: String,
    pub keyboard: Keyboard,
}

impl View {
    fn new(text: impl Into<String>, rows: Vec<Vec<Button>>) -> Self {
        Self {
            text: text.into(),
            keyboard: Keyboard::new(rows),
        }
    }
}

fn btn(text: impl Into<String>, cb: Callback) -> Button {
    Button::callback(text, cb)
}

fn mark(selected: bool) -> &'static str {
    if selected { " ✅" } else { "" }
}

fn cancel_row() -> Vec<Button> {
    vec![btn("❌ Cancel", Callback::Cancel)]
}

fn menu_row() -> Vec<Button> {
    vec![btn("◀️ Menu", Callback::Menu)]
}

/// Interval preset buttons, four per row, with the current one marked.
fn interval_rows(current: i64, cb: impl Fn(i64) -> Callback) -> Vec<Vec<Button>> {
    INTERVALS
        .chunks(4)
        .map(|chunk| {
            chunk
                .iter()
                .map(|&(secs, label)| btn(format!("{label}{}", mark(current == secs)), cb(secs)))
                .collect()
        })
        .collect()
}

/// Two rows of on/off toggles for [`Settings`].
fn toggle_rows(s: &Settings, cb: impl Fn(Toggle) -> Callback) -> Vec<Vec<Button>> {
    let label = |t: Toggle| {
        let name = match t {
            Toggle::Posts => "📷 Posts",
            Toggle::Stories => "📖 Stories",
            Toggle::Videos => "🎬 Videos",
            Toggle::Stats => "👥 Stats",
        };
        btn(format!("{name}: {}", on(s.get(t))), cb(t))
    };
    vec![
        vec![label(Toggle::Posts), label(Toggle::Stories)],
        vec![label(Toggle::Videos), label(Toggle::Stats)],
    ]
}

/// Clamp `page` and return the slice bounds plus the page count.
fn paginate(total: usize, page: usize) -> (usize, std::ops::Range<usize>, usize) {
    let pages = total.div_ceil(PAGE_SIZE).max(1);
    let page = page.min(pages - 1);
    let start = page * PAGE_SIZE;
    (page, start..(start + PAGE_SIZE).min(total), pages)
}

fn nav_row(page: usize, pages: usize, cb: impl Fn(usize) -> Callback) -> Option<Vec<Button>> {
    (pages > 1).then(|| {
        let mut row = Vec::new();
        if page > 0 {
            row.push(btn("◀️", cb(page - 1)));
        }
        row.push(btn(format!("{}/{pages}", page + 1), Callback::Noop));
        if page + 1 < pages {
            row.push(btn("▶️", cb(page + 1)));
        }
        row
    })
}

// ---------- general ----------

fn menu_rows() -> Vec<Vec<Button>> {
    vec![
        vec![btn("📋 My accounts", Callback::List(ListMode::Manage, 0))],
        vec![
            btn("➕ Add account", Callback::AddManual),
            btn("➕ From my following", Callback::AddFollowing),
        ],
        vec![
            btn("🔑 Cookies", Callback::Cookies),
            btn("⚙️ Defaults", Callback::Defaults),
        ],
        vec![btn("❓ Help", Callback::Help)],
    ]
}

pub fn menu() -> View {
    View::new(
        "👋 <b>Gra</b> — Instagram → Telegram\n\nTrack accounts, get new posts & stories here.",
        menu_rows(),
    )
}

pub fn welcome() -> View {
    View::new(
        "👋 <b>Welcome to Gra!</b>\n\n\
         I watch Instagram accounts for you: new <b>posts</b> and <b>stories</b> land right here, \
         with follower & post statistics tracked over time.\n\n\
         <i>Quick start</i>: tap ➕ Add account, or /login to attach your Instagram cookies \
         (needed for stories, private profiles and adding accounts from your following list).",
        menu_rows(),
    )
}

pub fn help() -> View {
    let mut text = String::from("❓ <b>Help</b>\n\n");
    for (cmd, desc) in COMMANDS {
        text.push_str(&format!("/{cmd} — {desc}\n"));
    }
    text.push_str(
        "\n<i>Tips</i>\n\
         • Stories need cookies of an account that can see them.\n\
         • Shorter intervals mean faster story delivery (and more Instagram requests).\n\
         • Media is re-uploaded to Telegram — nothing is stored on disk.",
    );
    View::new(text, menu_rows())
}

pub fn notice(text: impl Into<String>) -> View {
    View::new(text, menu_rows())
}

pub fn prompt(text: impl Into<String>) -> View {
    View::new(text, vec![cancel_row()])
}

// ---------- accounts ----------

pub fn add_prompt() -> View {
    prompt(
        "➕ <b>Add account</b>\n\nSend the Instagram username to track, or a profile link \
         (<code>instagram.com/name</code>).",
    )
}

pub fn confirm_track(p: &Profile) -> View {
    let mut text = format!("👤 {}", ig_link(&p.username));
    if let Some(f) = &p.full_name {
        text.push_str(&format!(" — {}", esc(f)));
    }
    text.push_str(&format!(
        "\n👥 {} followers · 🧑 {} following · 🖼 {} posts",
        num(p.followers),
        num(p.following),
        num(p.posts)
    ));
    if p.is_private {
        text.push_str("\n🔒 <b>private profile</b> — needs cookies of an approved follower");
    }
    text.push_str(
        "\n\nTrack it? New posts & stories will be delivered here — only new content from now \
         on, no backfill.",
    );
    View::new(
        text,
        vec![vec![
            btn("✅ Track", Callback::Track(p.username.to_lowercase())),
            btn("❌ Cancel", Callback::Cancel),
        ]],
    )
}

pub fn tracking_started(acc: &Account) -> View {
    View::new(
        format!(
            "✅ Tracking {}\n⏱ every {}\n\nThe first check runs shortly.",
            ig_link(&acc.username),
            interval_label(acc.interval_secs)
        ),
        vec![vec![
            btn("📋 Accounts", Callback::List(ListMode::Manage, 0)),
            btn("⚙️ Settings", Callback::AccountSettings(acc.id)),
        ]],
    )
}

pub fn already_tracked(username: &str) -> View {
    View::new(
        format!("⚠️ {} is already being tracked.", ig_link(username)),
        vec![vec![btn(
            "📋 Accounts",
            Callback::List(ListMode::Manage, 0),
        )]],
    )
}

pub fn account_list(accounts: &[Account], mode: ListMode, page: usize) -> View {
    if accounts.is_empty() {
        return View::new(
            "📋 <b>No accounts yet</b>\n\nAdd your first one, or pick from the accounts you \
             follow.",
            vec![
                vec![
                    btn("➕ Add account", Callback::AddManual),
                    btn("➕ From my following", Callback::AddFollowing),
                ],
                vec![
                    btn("🔑 Cookies", Callback::Cookies),
                    btn("◀️ Menu", Callback::Menu),
                ],
            ],
        );
    }
    let (title, hint, icon) = match mode {
        ListMode::Manage => (
            "📋 <b>Your accounts</b>",
            "Tap an account to manage it.",
            "📊",
        ),
        ListMode::Remove => (
            "🗑 <b>Remove account</b>",
            "Tap an account to remove it.",
            "🗑",
        ),
        ListMode::Stats => (
            "📈 <b>Statistics</b>",
            "Tap an account for its statistics.",
            "📈",
        ),
        ListMode::Settings => ("⚙️ <b>Settings</b>", "Tap an account to tweak it.", "⚙️"),
    };
    let (page, range, pages) = paginate(accounts.len(), page);
    let mut text = format!("{title} ({})\n\n{hint}\n", accounts.len());
    let mut rows = Vec::new();
    for acc in &accounts[range] {
        let status = match (acc.is_active, &acc.error) {
            (false, _) => " ⏸",
            (true, Some(_)) => " ⚠️",
            (true, None) => "",
        };
        text.push_str(&format!(
            "\n• {}{status} — {} followers",
            ig_link(&acc.username),
            acc.followers.map(num).unwrap_or_else(|| "?".into())
        ));
        let cb = match mode {
            ListMode::Manage => Callback::Account(acc.id),
            ListMode::Remove => Callback::Remove(acc.id),
            ListMode::Stats => Callback::AccountStats(acc.id),
            ListMode::Settings => Callback::AccountSettings(acc.id),
        };
        rows.push(vec![btn(format!("{icon} @{}", acc.username), cb)]);
    }
    rows.extend(nav_row(page, pages, |p| Callback::List(mode, p)));
    rows.push(vec![
        btn("➕ Add", Callback::AddManual),
        btn("🔑 Cookies", Callback::Cookies),
        btn("◀️ Menu", Callback::Menu),
    ]);
    View::new(text, rows)
}

pub fn account(acc: &Account) -> View {
    let id = acc.id;
    View::new(
        render::account_card(acc),
        vec![
            vec![
                btn("📈 Stats", Callback::AccountStats(id)),
                btn("⚙️ Settings", Callback::AccountSettings(id)),
            ],
            vec![
                if acc.is_active {
                    btn("⏸ Pause", Callback::Pause(id))
                } else {
                    btn("▶️ Resume", Callback::Resume(id))
                },
                btn("🗑 Remove", Callback::Remove(id)),
            ],
            vec![btn("◀️ Back", Callback::List(ListMode::Manage, 0))],
        ],
    )
}

pub fn stats(acc: &Account, history: &[Stat]) -> View {
    View::new(
        render::stats_card(acc, history),
        vec![
            vec![btn("🔄 Refresh", Callback::AccountStats(acc.id))],
            vec![btn("◀️ Back", Callback::Account(acc.id))],
        ],
    )
}

/// `cookie_label` describes the account's [`CookieChoice`] (see [`cookie_label`]).
pub fn account_settings(acc: &Account, cookie_label: &str) -> View {
    let id = acc.id;
    let text = format!(
        "⚙️ {} — settings\n⏱ every {} · 🕒 last check {}\n{}\n\n\
         <i>Pick a check interval or toggle what gets delivered.</i>",
        ig_link(&acc.username),
        interval_label(acc.interval_secs),
        render::rel(acc.last_checked_at),
        render::settings_line(&acc.settings)
    );
    let mut rows = interval_rows(acc.interval_secs, |s| Callback::Interval(id, s));
    rows.extend(toggle_rows(&acc.settings, |t| Callback::Toggle(id, t)));
    rows.push(vec![btn(
        format!("🔑 Cookies: {cookie_label}"),
        Callback::AccountCookies(id),
    )]);
    rows.push(vec![btn("◀️ Back", Callback::Account(id))]);
    View::new(text, rows)
}

pub fn cookie_label(choice: CookieChoice, set: Option<&CookieSet>) -> String {
    match (choice, set) {
        (CookieChoice::Anonymous, _) => "🚫 None".into(),
        (CookieChoice::Set(_), Some(s)) if s.is_global() => format!("🌐 {}", s.name),
        (CookieChoice::Set(_), Some(s)) => s.name.clone(),
        _ => "🔄 Auto".into(),
    }
}

pub fn confirm_remove(acc: &Account) -> View {
    View::new(
        format!(
            "🗑 Remove {}?\n\nIts stats history will be deleted.",
            ig_link(&acc.username)
        ),
        vec![vec![
            btn("✅ Yes, remove", Callback::RemoveConfirm(acc.id)),
            btn("🔙 No", Callback::Account(acc.id)),
        ]],
    )
}

pub fn removed(username: &str) -> View {
    notice(format!("🗑 {} removed.", ig_link(username)))
}

// ---------- defaults ----------

pub fn defaults(user: &User) -> View {
    let text = format!(
        "⚙️ <b>Defaults</b> — applied to accounts you add from now on\n\
         ⏱ interval: <b>{}</b>\n{}\n\n\
         🔑 New accounts use <b>Auto</b> cookies: your default set, else the server's 🌐 set. \
         Link a specific set per account in its ⚙️ Settings.",
        interval_label(user.interval_secs),
        render::settings_line(&user.settings)
    );
    let mut rows = interval_rows(user.interval_secs, Callback::DefaultInterval);
    rows.extend(toggle_rows(&user.settings, Callback::DefaultToggle));
    rows.push(menu_row());
    View::new(text, rows)
}

// ---------- cookies ----------

pub fn login_prompt(has_cookies: bool) -> View {
    let intro = if has_cookies {
        "🔑 <b>Add cookies</b>\n\nSend another cookie set — or the same cookies again to \
         refresh them. It becomes your default."
    } else {
        "🔑 <b>Add cookies</b>\n\nYour Instagram cookies unlock:\n• 📖 stories & private \
         profiles\n• ➕ adding accounts from your following list"
    };
    prompt(format!(
        "{intro}\n\n<b>Send one of</b>:\n• a <code>k=v; k2=v2</code> string\n• a \
         <code>cookies.txt</code> file (as a document)\n• the cookie table of your browser \
         extension\n\n<b>Minimum</b>: <code>sessionid</code>, <code>csrftoken</code>, \
         <code>ds_user_id</code> — exported from a browser logged into Instagram.\n\n\
         Cookies are stored on this bot's server and only used to fetch Instagram data."
    ))
}

pub fn ua_prompt(fields: usize) -> View {
    View::new(
        format!(
            "✅ Cookies parsed (<b>{fields}</b> fields).\n\nNow send the <b>User-Agent</b> of \
             the browser the cookies come from, or skip to use the default."
        ),
        vec![
            vec![btn("⏭ Skip (default UA)", Callback::SkipUa)],
            cancel_row(),
        ],
    )
}

pub fn name_prompt() -> View {
    View::new(
        "🏷 <b>Name this cookie set</b>\n\nA short name (e.g. <code>main</code>, \
         <code>work</code>) tells your sets apart when linking them to accounts.",
        vec![
            vec![btn("⏭ Skip (automatic name)", Callback::SkipName)],
            cancel_row(),
        ],
    )
}

pub fn rename_prompt(set: &CookieSet) -> View {
    prompt(format!(
        "🏷 <b>Rename</b> <code>{}</code>\n\nSend the new name.",
        esc(&set.name)
    ))
}

pub fn cookie_sets(sets: &[CookieSet], default_id: Option<i64>) -> View {
    let mut text = String::from("🔑 <b>Cookie sets</b>\n\n");
    if sets.is_empty() {
        text.push_str(
            "No cookies yet. Add a set to unlock stories, private profiles and your following \
             list.\n",
        );
    }
    for s in sets {
        let identity = s.credentials().identity();
        let status = if identity.is_complete() {
            "✅"
        } else {
            "⚠️"
        };
        let owner = if s.is_global() { "🌐 " } else { "" };
        let star = if default_id == Some(s.id) { " ⭐" } else { "" };
        let ig = identity
            .user_id
            .map(|id| format!("IG {}", esc(&id)))
            .unwrap_or_else(|| "no ds_user_id".into());
        let ua = if s.ua.is_empty() { "" } else { " · custom UA" };
        text.push_str(&format!(
            "{status} {owner}<b>{}</b>{star} — {ig}{ua}\n",
            esc(&s.name)
        ));
    }
    text.push_str(
        "\n<i>⭐ default = used by accounts on Auto. 🌐 sets are shared by the server and \
         used when you have none.</i>",
    );
    let mut rows = vec![vec![btn("➕ Add cookies", Callback::Login)]];
    for s in sets.iter().filter(|s| !s.is_global()) {
        let mut row = Vec::new();
        if default_id != Some(s.id) {
            row.push(btn(format!("⭐ {}", s.name), Callback::CookieDefault(s.id)));
        }
        row.push(btn(format!("🏷 {}", s.name), Callback::CookieRename(s.id)));
        row.push(btn(format!("🗑 {}", s.name), Callback::CookieDelete(s.id)));
        rows.push(row);
    }
    rows.push(menu_row());
    View::new(text, rows)
}

pub fn confirm_cookie_delete(set: &CookieSet) -> View {
    View::new(
        format!(
            "🗑 Delete cookie set <b>{}</b>?\n\nAccounts linked to it fall back to Auto.",
            esc(&set.name)
        ),
        vec![vec![
            btn("✅ Yes, delete", Callback::CookieDeleteConfirm(set.id)),
            btn("🔙 No", Callback::Cookies),
        ]],
    )
}

pub fn cookie_choice(acc: &Account, sets: &[CookieSet]) -> View {
    let id = acc.id;
    let text = format!(
        "🔑 {} — which cookies?\n\n<b>Auto</b> — your default set, else the server's 🌐 set\n\
         <b>None</b> — anonymous (public profiles only)\nOr link a specific set:",
        ig_link(&acc.username)
    );
    let mut rows = vec![vec![
        btn(
            format!("🔄 Auto{}", mark(acc.cookies == CookieChoice::Auto)),
            Callback::SetAccountCookies(id, CookieChoice::Auto),
        ),
        btn(
            format!("🚫 None{}", mark(acc.cookies == CookieChoice::Anonymous)),
            Callback::SetAccountCookies(id, CookieChoice::Anonymous),
        ),
    ]];
    for s in sets {
        let owner = if s.is_global() { "🌐 " } else { "" };
        let selected = acc.cookies == CookieChoice::Set(s.id);
        rows.push(vec![btn(
            format!("{owner}{}{}", s.name, mark(selected)),
            Callback::SetAccountCookies(id, CookieChoice::Set(s.id)),
        )]);
    }
    rows.push(vec![btn("◀️ Back", Callback::AccountSettings(id))]);
    View::new(text, rows)
}

pub fn cookies_required() -> View {
    View::new(
        "🔑 <b>Cookies required</b>\n\nTo list the accounts you follow, add your own Instagram \
         cookies (with <code>ds_user_id</code> and <code>sessionid</code>) first.",
        vec![vec![btn("🔑 Add cookies", Callback::Login)], menu_row()],
    )
}

// ---------- following ----------

pub fn following(list: &[Followee], page: usize, max: usize) -> View {
    if list.is_empty() {
        return notice("👥 Your following list is empty.");
    }
    let (page, range, pages) = paginate(list.len(), page);
    let note = if list.len() >= max {
        format!(" — first {max} shown")
    } else {
        String::new()
    };
    let text = format!(
        "👥 <b>Your following</b> ({}{note})\n\nTap ➕ to track an account with your defaults.",
        list.len()
    );
    let mut rows = Vec::new();
    for u in &list[range] {
        let mut label = format!("➕ @{}", u.username);
        if let Some(f) = &u.full_name {
            label.push_str(&format!(" — {f}"));
        }
        if u.is_private {
            label.push_str(" 🔒");
        }
        rows.push(vec![btn(
            label,
            Callback::FollowAdd(u.username.to_lowercase()),
        )]);
    }
    rows.extend(nav_row(page, pages, Callback::FollowPage));
    rows.push(vec![
        btn("🔄 Reload", Callback::AddFollowing),
        btn("◀️ Menu", Callback::Menu),
    ]);
    View::new(text, rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagination_clamps() {
        assert_eq!(paginate(0, 5), (0, 0..0, 1));
        assert_eq!(paginate(7, 0), (0, 0..6, 2));
        assert_eq!(paginate(7, 9), (1, 6..7, 2));
        assert!(nav_row(0, 1, Callback::FollowPage).is_none());
        assert_eq!(nav_row(1, 3, Callback::FollowPage).unwrap().len(), 3);
    }
}

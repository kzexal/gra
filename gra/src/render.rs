//! Text builders for Telegram messages (HTML parse mode).

use crate::db::{Account, CookieSet, Settings, Stat, User};
use crate::unix_now;
use chrono::DateTime;
use instagram::models::{MediaItem, StoryItem};

const IG_BASE: &str = "https://www.instagram.com";
/// Instagram caption excerpt length (Telegram captions allow 1024 chars).
const CAPTION_CHARS: usize = 300;

/// Escape text for Telegram HTML (also safe inside attribute values).
pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Username as a link to the profile. The `@` is left out on purpose so
/// Telegram doesn't turn it into a t.me mention.
pub fn ig_link(username: &str) -> String {
    let u = esc(username);
    format!("<a href=\"{IG_BASE}/{u}/\">{u}</a>")
}

/// 1234567 -> "1,234,567"
pub fn num(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if n < 0 {
        out.push('-');
    }
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// 12345 -> "12.3K", 1500000 -> "1.5M"; small numbers stay exact.
pub fn num_short(n: i64) -> String {
    let abs = n.unsigned_abs() as f64;
    let sign = if n < 0 { "-" } else { "" };
    match n.unsigned_abs() {
        a if a >= 1_000_000_000 => format!("{sign}{:.1}B", abs / 1e9),
        a if a >= 1_000_000 => format!("{sign}{:.1}M", abs / 1e6),
        a if a >= 10_000 => format!("{sign}{:.1}K", abs / 1e3),
        _ => num(n),
    }
}

/// Signed difference, e.g. "+12" / "-3".
fn delta(d: i64) -> String {
    if d >= 0 {
        format!("+{}", num(d))
    } else {
        num(d)
    }
}

/// "2026-08-10 12:34 UTC"
pub fn dt(ts: i64) -> String {
    DateTime::from_timestamp(ts, 0)
        .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "?".into())
}

/// Compact relative time: "never", "just now", "5m ago", "2h ago", "3d ago",
/// or the absolute date beyond a week.
pub fn rel(ts: i64) -> String {
    if ts <= 0 {
        return "never".into();
    }
    match unix_now() - ts {
        d if d < 60 => "just now".into(),
        d if d < 3600 => format!("{}m ago", d / 60),
        d if d < 86_400 => format!("{}h ago", d / 3600),
        d if d < 7 * 86_400 => format!("{}d ago", d / 86_400),
        _ => dt(ts),
    }
}

/// Truncate to `max` characters, appending "…" when cut.
pub fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}

/// 900 -> "15m", 7200 -> "2h", 86400 -> "1d"
pub fn interval_label(secs: i64) -> String {
    match secs.max(60) {
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

pub fn on(b: bool) -> &'static str {
    if b { "✅" } else { "❌" }
}

/// "📷 posts ✅ · 📖 stories ❌ · 🎬 videos ✅ · 👥 stats ✅"
pub fn settings_line(s: &Settings) -> String {
    format!(
        "📷 posts {} · 📖 stories {} · 🎬 videos {} · 👥 stats {}",
        on(s.send_posts),
        on(s.send_stories),
        on(s.send_videos),
        on(s.track_stats)
    )
}

// ---------- deliveries ----------

pub fn post_caption(username: &str, item: &MediaItem) -> String {
    let mut out = format!("🆕 {} posted", ig_link(username));
    if let Some(c) = item
        .caption
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        out.push_str("\n\n");
        out.push_str(&esc(&truncate(c, CAPTION_CHARS)));
    }
    let mut meta = Vec::new();
    if let Some(l) = item.like_count {
        meta.push(format!("❤️ {}", num_short(l)));
    }
    if let Some(c) = item.comment_count {
        meta.push(format!("💬 {}", num_short(c)));
    }
    if let Some(v) = item.view_count.or(item.play_count) {
        meta.push(format!("👁 {}", num_short(v)));
    }
    if !meta.is_empty() {
        out.push_str("\n\n");
        out.push_str(&meta.join(" · "));
    }
    if let Some(t) = item.timestamp {
        out.push_str(&format!("\n🕒 {}", rel(t)));
    }
    if !item.shortcode.is_empty() {
        out.push_str(&format!("\n🔗 {IG_BASE}/p/{}/", esc(&item.shortcode)));
    }
    out
}

pub fn story_caption(username: &str, story: &StoryItem) -> String {
    let mut out = format!("📖 {} — story", ig_link(username));
    if let Some(t) = story.timestamp {
        out.push_str(&format!("\n🕒 {}", rel(t)));
    }
    if let Some(left) = story.expiring_at.map(|e| e - unix_now()).filter(|l| *l > 0) {
        out.push_str(&format!("\n⏳ expires in {}h", left / 3600));
    }
    let link = story
        .url
        .clone()
        .or_else(|| {
            story
                .id
                .as_ref()
                .map(|id| format!("{IG_BASE}/stories/{username}/{id}/"))
        })
        .unwrap_or_else(|| format!("{IG_BASE}/{username}/"));
    out.push_str(&format!("\n🔗 {}", esc(&link)));
    out
}

/// Appended to a caption when the media itself is not delivered.
pub fn media_skipped_note(reason: &str) -> String {
    format!("\n\n⚠️ <i>{} — open the link above</i>", esc(reason))
}

// ---------- bot cards ----------

pub fn account_card(acc: &Account) -> String {
    let mut out = format!("📊 {}", ig_link(&acc.username));
    if let Some(f) = &acc.full_name {
        out.push_str(&format!("\n👤 {}", esc(f)));
    }
    let counts: Vec<String> = [
        acc.followers.map(|n| format!("👥 {} followers", num(n))),
        acc.following.map(|n| format!("🧑 {} following", num(n))),
        acc.posts.map(|n| format!("🖼 {} posts", num(n))),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !counts.is_empty() {
        out.push_str(&format!("\n{}", counts.join(" · ")));
    }
    out.push_str(&format!("\n📅 tracked since {}", dt(acc.created_at)));
    out.push_str(&format!(
        "\n⏱ every {} · 🕒 last check {}",
        interval_label(acc.interval_secs),
        rel(acc.last_checked_at)
    ));
    out.push_str(&format!("\n{}", settings_line(&acc.settings)));
    if acc.is_private == Some(true) {
        out.push_str("\n🔒 <b>private</b>");
    }
    if !acc.is_active {
        out.push_str("\n⏸ <b>paused</b>");
    }
    if let Some(e) = &acc.error {
        out.push_str(&format!("\n⚠️ {}", esc(&truncate(e, 100))));
    }
    out
}

/// Stats card; `history` is newest first (one row per change).
pub fn stats_card(acc: &Account, history: &[Stat]) -> String {
    let mut out = format!("📈 {} — stats", ig_link(&acc.username));
    let Some(cur) = history.first() else {
        out.push_str(if acc.settings.track_stats {
            "\n\nNo data yet — the first check will record it."
        } else {
            "\n\nStats tracking is off for this account (⚙️ Settings)."
        });
        return out;
    };
    let prev = history.get(1);
    let change = |f: fn(&Stat) -> i64| {
        prev.map(|p| format!(" <b>{}</b>", delta(f(cur) - f(p))))
            .unwrap_or_default()
    };
    out.push_str(&format!(
        "\n👥 Followers: <b>{}</b>{}",
        num(cur.followers),
        change(|s| s.followers)
    ));
    out.push_str(&format!(
        "\n🧑 Following: <b>{}</b>{}",
        num(cur.following),
        change(|s| s.following)
    ));
    out.push_str(&format!(
        "\n🖼 Posts: <b>{}</b>{}",
        num(cur.posts),
        change(|s| s.posts)
    ));
    out.push_str(&format!(
        "\n📅 tracked since {} · 🕒 last check {}",
        dt(acc.created_at),
        rel(acc.last_checked_at)
    ));

    if history.len() >= 2 {
        let followers: Vec<i64> = history.iter().rev().map(|s| s.followers).collect();
        let posts: Vec<i64> = history.iter().rev().map(|s| s.posts).collect();
        for (label, series) in [
            ("👥 <b>followers</b>", &followers),
            ("🖼 <b>posts</b>", &posts),
        ] {
            out.push_str(&format!(
                "\n\n{label}  {}\n<i>{} → {}</i>",
                sparkline(series),
                num(series[0]),
                num(series[series.len() - 1])
            ));
        }
        out.push_str("\n\n<b>Recent changes</b>");
        for s in history.iter().take(6).rev() {
            out.push_str(&format!(
                "\n{} — 👥 {} · 🧑 {} · 🖼 {}",
                dt(s.ts),
                num(s.followers),
                num(s.following),
                num(s.posts)
            ));
        }
    }
    out
}

/// Tiny inline bar chart (▁▂▃▄▅▆▇█) over a series of values.
pub fn sparkline(series: &[i64]) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let (Some(min), Some(max)) = (series.iter().min(), series.iter().max()) else {
        return String::new();
    };
    let (min, max) = (i128::from(*min), i128::from(*max));
    let range = (max - min).max(1);
    series
        .iter()
        .map(|v| BARS[((i128::from(*v) - min) * 7 / range).clamp(0, 7) as usize])
        .collect()
}

pub fn whoami_card(user: &User, default_set: Option<&CookieSet>) -> String {
    let mut out = String::from("🪪 <b>Your configuration</b>");
    out.push_str(&format!(
        "\n🆔 Telegram id <code>{}</code>",
        user.tg_user_id
    ));
    match default_set {
        Some(set) => {
            let identity = set.credentials().identity();
            out.push_str(&format!("\n🔑 Default cookies: <b>{}</b>", esc(&set.name)));
            match (&identity.user_id, identity.has_session) {
                (Some(id), true) => out.push_str(&format!(" (Instagram id {})", esc(id))),
                (Some(id), false) => {
                    out.push_str(&format!(" (Instagram id {}, ⚠️ no sessionid)", esc(id)))
                }
                (None, _) => out.push_str(" (⚠️ no ds_user_id)"),
            }
            if !set.ua.is_empty() {
                out.push_str(&format!(
                    "\n🌐 User-Agent: <code>{}</code>",
                    esc(&truncate(&set.ua, 70))
                ));
            }
        }
        None => out.push_str("\n🔑 Cookies: ❌ not set — /login to add"),
    }
    out.push_str(&format!(
        "\n⏱ default interval: {}\n{}",
        interval_label(user.interval_secs),
        settings_line(&user.settings)
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(num(0), "0");
        assert_eq!(num(1234), "1,234");
        assert_eq!(num(-1_234_567), "-1,234,567");
        assert_eq!(num_short(999), "999");
        assert_eq!(num_short(12_345), "12.3K");
        assert_eq!(num_short(1_500_000), "1.5M");
        assert_eq!(num_short(-1_500_000), "-1.5M");
        assert_eq!(delta(3), "+3");
        assert_eq!(delta(-1200), "-1,200");
    }

    #[test]
    fn escape_html() {
        assert_eq!(esc("a<b>&\"c"), "a&lt;b&gt;&amp;&quot;c");
    }

    #[test]
    fn relative_and_absolute_time() {
        let now = unix_now();
        assert_eq!(rel(0), "never");
        assert_eq!(rel(now - 5), "just now");
        assert_eq!(rel(now + 50), "just now");
        assert_eq!(rel(now - 300), "5m ago");
        assert_eq!(rel(now - 7200), "2h ago");
        assert_eq!(rel(now - 40 * 86_400), dt(now - 40 * 86_400));
        assert_eq!(dt(0), "1970-01-01 00:00 UTC");
        assert_eq!(dt(1_786_365_240), "2026-08-10 12:34 UTC");
    }

    #[test]
    fn truncate_counts_chars() {
        assert_eq!(truncate("abc", 5), "abc");
        assert_eq!(truncate("abcdef", 3), "abc…");
        assert_eq!(truncate("ééé", 2), "éé…");
    }

    #[test]
    fn intervals() {
        assert_eq!(interval_label(900), "15m");
        assert_eq!(interval_label(7200), "2h");
        assert_eq!(interval_label(86_400), "1d");
    }

    #[test]
    fn sparkline_scales() {
        assert_eq!(sparkline(&[]), "");
        assert_eq!(sparkline(&[5, 5]), "▁▁");
        assert_eq!(sparkline(&[0, 7]), "▁█");
        assert_eq!(sparkline(&[i64::MIN, i64::MAX]).chars().count(), 2);
    }

    #[test]
    fn post_caption_has_link_and_counts() {
        let item = MediaItem {
            shortcode: "AbC123".into(),
            url: "https://www.instagram.com/p/AbC123/".into(),
            source: "posts".into(),
            pk: Some("1".into()),
            media_type: "photo".into(),
            product_type: None,
            timestamp: Some(unix_now()),
            datetime: None,
            caption: Some("hello <world>".into()),
            accessibility_caption: None,
            like_count: Some(12_345),
            comment_count: Some(2),
            view_count: None,
            play_count: None,
            media_repost_count: None,
            is_paid_partnership: None,
            location: None,
            owner: None,
            dimensions: None,
            image: None,
            video: None,
            carousel: vec![],
            carousel_media_count: None,
        };
        let c = post_caption("some_user", &item);
        assert!(c.contains("some_user"));
        assert!(!c.contains("@some_user"), "@ must not appear in text");
        assert!(c.contains("hello &lt;world&gt;"));
        assert!(c.contains("12.3K"));
        assert!(c.contains("instagram.com/p/AbC123/"));
    }
}

use crate::db::{Account, Stat, User};
use instagram::models::{MediaItem, StoryItem};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Escape text for Telegram HTML parse mode.
pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Username as a real link to the Instagram profile (no `@` in text — the `@`
/// is reserved for buttons). Wrapping in an anchor also stops Telegram from
/// auto-turning `@name` into a t.me mention.
pub fn ig_link(username: &str) -> String {
    let u = esc(username);
    format!("<a href=\"https://www.instagram.com/{u}/\">{u}</a>")
}

/// 12345 -> "12,345"
pub fn num(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + 4);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if neg {
        out.insert(0, '-');
    }
    out
}

/// 1234 -> "1.2K", 1500000 -> "1.5M"
pub fn num_short(n: i64) -> String {
    let abs = n.unsigned_abs();
    let (v, suffix) = match abs {
        a if a >= 1_000_000_000 => (a as f64 / 1e9, "B"),
        a if a >= 1_000_000 => (a as f64 / 1e6, "M"),
        a if a >= 10_000 => (a as f64 / 1e3, "K"),
        _ => return num(n),
    };
    format!("{:.1}{}", v, suffix)
}

/// Compact relative time, e.g. "just now", "5m ago", "2h ago", "3d ago".
pub fn rel(ts: i64) -> String {
    if ts <= 0 {
        return "never".into();
    }
    let d = unix_now() - ts;
    if d < 0 {
        return "just now".into();
    }
    match d {
        d if d < 60 => "just now".into(),
        d if d < 3600 => format!("{}m ago", d / 60),
        d if d < 86400 => format!("{}h ago", d / 3600),
        d if d < 7 * 86400 => format!("{}d ago", d / 86400),
        _ => dt(ts),
    }
}

/// "2026-08-10 12:34 UTC"
pub fn dt(ts: i64) -> String {
    let secs = ts.max(0);
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (h, m) = (rem / 3600, (rem % 3600) / 60);
    let (mut y, mut mo, mut d) = (1970, 1, 1);
    let mut n = days;
    let mdays = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    loop {
        let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        let ydays = if leap { 366 } else { 365 };
        if n < ydays {
            break;
        }
        n -= ydays;
        y += 1;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    for (i, days_in_month) in mdays.iter().enumerate() {
        let dim = if i == 1 && leap { 29 } else { *days_in_month };
        if n < dim {
            mo = i + 1;
            d = n + 1;
            break;
        }
        n -= dim;
    }
    format!("{:04}-{:02}-{:02} {:02}:{:02} UTC", y, mo, d, h, m)
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

// ---------- text builders ----------

pub fn post_caption(username: &str, item: &MediaItem) -> String {
    let mut out = format!("🆕 {} posted", ig_link(username));
    if let Some(c) = &item.caption {
        let c = truncate(c, 300);
        if !c.trim().is_empty() {
            out.push_str("\n\n");
            out.push_str(&esc(&c));
        }
    }
    let mut meta: Vec<String> = Vec::new();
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
        out.push_str(&format!(
            "\n🔗 https://www.instagram.com/p/{}/",
            item.shortcode
        ));
    }
    out
}

pub fn story_caption(username: &str, story: &StoryItem) -> String {
    let mut out = format!("📖 {} — story", ig_link(username));
    if let Some(t) = story.timestamp {
        out.push_str(&format!("\n🕒 {}", rel(t)));
    }
    if let Some(e) = story.expiring_at {
        let left = e - unix_now();
        if left > 0 {
            out.push_str(&format!("\n⏳ expires in {}h", left / 3600));
        }
    }
    let link = story
        .url
        .clone()
        .or_else(|| {
            story
                .id
                .clone()
                .map(|id| format!("https://www.instagram.com/stories/{username}/{id}/"))
        })
        .unwrap_or_else(|| format!("https://www.instagram.com/{username}/"));
    out.push_str(&format!("\n🔗 {link}"));
    out
}

pub fn account_card(acc: &Account) -> String {
    let mut out = format!("📊 {}", ig_link(&acc.username));
    if let Some(f) = &acc.full_name
        && !f.is_empty()
    {
        out.push_str(&format!("\n👤 {}", esc(f)));
    }
    let mut counts = Vec::new();
    if let Some(f) = acc.followers {
        counts.push(format!("👥 {} followers", num(f)));
    }
    if let Some(f) = acc.following {
        counts.push(format!("{} following", num(f)));
    }
    if let Some(p) = acc.posts {
        counts.push(format!("🖼 {} posts", num(p)));
    }
    if !counts.is_empty() {
        out.push_str(&format!("\n{}", counts.join(" · ")));
    }
    let mut meta = Vec::new();
    if let Some(id) = &acc.ig_user_id {
        meta.push(format!("🆔 <code>{}</code>", esc(id)));
    }
    if acc.avatar_url.is_some() {
        meta.push("🖼 pic ✅".into());
    }
    meta.push(format!("📅 since {}", dt(acc.created_at)));
    if !meta.is_empty() {
        out.push_str(&format!("\n{}", meta.join(" · ")));
    }
    out.push_str(&format!(
        "\n⏱ every {} · 🕒 last check {}",
        fmt_interval(acc.poll_interval_secs),
        rel(acc.last_checked_at)
    ));
    let s = &acc.settings;
    out.push_str(&format!(
        "\n📷 posts {} · 📖 stories {} · 🎬 videos {}",
        on(s.send_posts),
        on(s.send_stories),
        on(s.send_videos)
    ));
    if !acc.is_active {
        out.push_str("\n⏸ <b>paused</b>");
    }
    if let Some(e) = &acc.error {
        out.push_str(&format!("\n⚠️ {}", esc(&truncate(e, 100))));
    }
    out
}

pub fn stats_card(acc: &Account, history: &[Stat]) -> String {
    let mut out = format!("📈 {} — stats", ig_link(&acc.username));
    let cur = history.first();
    let prev = history.get(1);
    let first = history.last();
    let delta = |f: fn(&Stat) -> Option<i64>| -> String {
        match (prev.and_then(f), cur.and_then(f)) {
            (Some(p), Some(c)) if c >= p => format!(" <b>+{}</b>", num(c - p)),
            (Some(p), Some(c)) => format!(" <b>{}</b>", num(c - p)),
            _ => String::new(),
        }
    };
    if let Some(c) = cur {
        let f = c.followers.map(num).unwrap_or_else(|| "?".into());
        let g = c.following.map(num).unwrap_or_else(|| "?".into());
        let p = c.posts.map(num).unwrap_or_else(|| "?".into());
        out.push_str(&format!(
            "\n👥 Followers: <b>{f}</b>{}",
            delta(|s| s.followers)
        ));
        out.push_str(&format!(
            "\n🧑 Following: <b>{g}</b>{}",
            delta(|s| s.following)
        ));
        out.push_str(&format!("\n🖼 Posts: <b>{p}</b>{}", delta(|s| s.posts)));
    }
    if let Some(f) = first {
        out.push_str(&format!("\n📅 tracking since {}", dt(f.ts)));
    }
    out.push_str(&format!("\n🕒 last check {}", rel(acc.last_checked_at)));

    // Trend lines (sparklines) for followers and posts over the history.
    let fol: Vec<i64> = history.iter().rev().filter_map(|s| s.followers).collect();
    let pos: Vec<i64> = history.iter().rev().filter_map(|s| s.posts).collect();
    if fol.len() >= 2 {
        out.push_str(&format!(
            "\n\n👥 <b>followers</b>  {}\n<i>{} → {}</i>",
            sparkline(&fol),
            num(*fol.first().unwrap()),
            num(*fol.last().unwrap())
        ));
    }
    if pos.len() >= 2 {
        out.push_str(&format!(
            "\n🖼 <b>posts</b>  {}\n<i>{} → {}</i>",
            sparkline(&pos),
            num(*pos.first().unwrap()),
            num(*pos.last().unwrap())
        ));
    }
    if history.len() > 1 {
        out.push_str("\n\n<b>History</b>");
        for s in history.iter().take(6).rev() {
            let f = s.followers.map(num).unwrap_or_else(|| "?".into());
            let g = s.following.map(num).unwrap_or_else(|| "?".into());
            let p = s.posts.map(num).unwrap_or_else(|| "?".into());
            out.push_str(&format!("\n{} — 👥 {f} · 🧑 {g} · 🖼 {p}", dt(s.ts)));
        }
    }
    out
}

/// Tiny inline bar chart (▁▂▃▄▅▆▇█) over a series of values.
pub fn sparkline(series: &[i64]) -> String {
    if series.is_empty() {
        return String::new();
    }
    let (min, max) = series
        .iter()
        .fold((i64::MAX, i64::MIN), |(mn, mx), v| (mn.min(*v), mx.max(*v)));
    let range = (max - min).max(1);
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    series
        .iter()
        .map(|v| {
            let idx = (((v - min) * 7) / range) as usize;
            BARS[idx.min(7)]
        })
        .collect()
}

pub fn whoami_card(u: &User) -> String {
    let has = !u.ig_cookies.is_empty();
    let (cookie_user, cookie_ok) = crate::ig::cookie_account(&u.ig_cookies);
    let mut out = String::from("🪪 <b>Your configuration</b>");
    out.push_str(&format!("\n🆔 Telegram id <code>{}</code>", u.tg_user_id));
    out.push_str(&format!(
        "\n🔑 Cookies: {}",
        if has {
            "✅ set".to_string()
        } else {
            "❌ not set — /login to add".to_string()
        }
    ));
    if let Some(id) = cookie_user.as_ref() {
        out.push_str(&format!(
            " (Instagram id {id}{})",
            if cookie_ok { "" } else { ", ⚠️ unverified" }
        ));
    } else if has {
        out.push_str(" (no ds_user_id found)");
    }
    if !u.ig_ua.is_empty() {
        out.push_str(&format!(
            "\n🌐 User-Agent: <code>{}</code>",
            esc(&truncate(&u.ig_ua, 70))
        ));
    }
    let s = &u.settings;
    out.push_str(&format!(
        "\n⏱ default interval: {}",
        fmt_interval(s.interval_secs)
    ));
    out.push_str(&format!(
        "\n📷 posts {} · 📖 stories {} · 🎬 videos {} · 👥 stats {}",
        on(s.send_posts),
        on(s.send_stories),
        on(s.send_videos),
        on(s.track_followers)
    ));
    if cookie_user.is_some() {
        out.push_str("\n\n<i>Stories and private profiles are fetched using your cookies.</i>");
    }
    out
}

pub fn fmt_interval(secs: i64) -> String {
    let secs = secs.max(60);
    match secs {
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

pub fn on(b: bool) -> &'static str {
    if b { "✅" } else { "❌" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(num(0), "0");
        assert_eq!(num(1234), "1,234");
        assert_eq!(num(-1234567), "-1,234,567");
        assert_eq!(num_short(999), "999");
        assert_eq!(num_short(12345), "12.3K");
        assert_eq!(num_short(1_500_000), "1.5M");
    }

    #[test]
    fn escape_html() {
        assert_eq!(esc("a<b>&c"), "a&lt;b&gt;&amp;c");
    }

    #[test]
    fn relative_and_dt() {
        let now = unix_now();
        assert_eq!(rel(now - 5), "just now");
        assert_eq!(rel(now - 300), "5m ago");
        assert_eq!(rel(now - 7200), "2h ago");
        assert_eq!(rel(now - 40 * 86400), dt(now - 40 * 86400));
        assert!(rel(now - 40 * 86400).starts_with("20"));
        assert_eq!(dt(0), "1970-01-01 00:00 UTC");
    }

    #[test]
    fn truncate_works() {
        assert_eq!(truncate("abc", 5), "abc");
        assert_eq!(truncate("abcdef", 3), "abc…");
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
            like_count: Some(12345),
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
        assert!(c.contains("instagram.com/p/AbC123"));
    }
}

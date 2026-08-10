# Bot usage

Everything user-facing happens through the Telegram bot. Each Telegram chat is
a separate user with its own accounts, cookie sets and settings.

## Commands

| Command      | What it does |
|--------------|--------------|
| `/start`     | Main menu with buttons |
| `/accounts`  | List tracked accounts (tap to manage: stats, settings, pause, remove) |
| `/add`       | Track a new account — accepts a username, `@user`, an Instagram profile link or a `t.me` link |
| `/remove`    | Stop tracking |
| `/stats`     | Follower / following / posts counts with deltas, history and trend charts |
| `/settings`  | Per-account check interval (5m → 1d), what gets delivered (posts, stories, videos) and which cookie set to use |
| `/cookies`   | Manage your Instagram cookie sets (add, rename, delete; 🌐 globals read-only) |
| `/login`     | Quick-add cookies (string, cookies.txt file, or browser table) |
| `/defaults`  | Defaults applied to accounts you add later |
| `/whoami`    | Your configuration summary |
| `/help`      | Help |

## Adding accounts

Tap ➕ **Add account** (or `/add`) and send the username. A profile card is
fetched live and confirmed before tracking starts:

```
You:   /add
Bot:   Send me the Instagram username…
You:   https://www.instagram.com/heyhelen_asmr/
Bot:   👤 heyhelen_asmr — 40017 followers · 24 following · 120 posts
       Track it?                        [✅ Track] [❌ Cancel]
```

- a **username**, `@user`, an **Instagram profile link** or a **t.me link**
  are all accepted;
- only **new** content is delivered from that moment — no backfill;
- the account gets the interval and toggles from your `/defaults`.

You can also tap ➕ **From my following** — with your cookies set, the bot
lists accounts you follow with pagination, and you can add them one by one
(the list stays on the same page after each add).

## Managing an account

Tap an account in `/accounts` to open its panel:

```
📊 heyhelen_asmr
👤 HeyHelen_ASMR
👥 40,017 followers · 24 following · 🖼 120 posts
⏱ every 30m · 🕒 last check 2m ago
📷 posts ✅ · 📖 stories ❌ · 🎬 videos ✅

[📈 Stats] [⚙️ Settings] [⏸ Pause] [🗑 Remove] [◀️ Back]
```

From here you can pause/resume polling, remove the account, jump to
statistics, or tweak per-account settings: check interval, what gets
delivered, and which cookie set is used.

## Cookies

Instagram cookies unlock stories, private profiles and the following list.
They are stored **only in your local database** and sent only to Instagram.

Send them in any of these forms:

- `k=v; k2=v2` string — the minimum is `sessionid`, `csrftoken`, `ds_user_id`;
- a `cookies.txt` file (Netscape format) sent as a file;
- the cookie table copied from a browser extension.

The flow walks you through it:

```
You:   /login
Bot:   🔑 Add cookies — send k=v; k2=v2, a cookies.txt file, or a table
You:   sessionid=…; csrftoken=…; ds_user_id=…
Bot:   ✅ Cookies parsed (3 fields) — send your User-Agent or ⏭ Skip
You:   ⏭ Skip
Bot:   🏷 Name this cookie set — main / work / friend, or ⏭ Skip (default)
You:   main
Bot:   ✅ Authenticated as Instagram id 123456789
```

The name step appears only when you already have sets — it keeps them
distinguishable. Sets can be renamed anytime in `/cookies` and are shown with
their Instagram id and an `⭐ active` marker for the default one.

### Linking cookies to an account

`⚙️ Settings → 🔑 Cookies` lets you choose per account:

- **Auto** — your default set, then the server's global 🌐 set, then anonymous;
- a specific set of yours (e.g. the friend who follows a private profile);
- **None** — anonymous, public data only.

## Statistics

Counts are recorded on every check, so trends build up over time. `/stats`
shows:

- current followers / following / posts with deltas vs the previous check;
- sparkline trend lines for followers and posts;
- the last checks as a history list.

## Behaviour notes

- **Stories** need cookies from an Instagram account that *follows* the target.
- If a check fails, you get one warning per hour per account; the full error
  chain is written to the daemon log.
- Media is downloaded and re-uploaded to Telegram — nothing stays on disk.
- The bot never attaches replies to its menus, and account names in texts link
  to the Instagram profile (no `@`-mentions).

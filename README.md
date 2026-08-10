# gra — Instagram → Telegram bridge daemon

<img src="https://raw.githubusercontent.com/maxylev/gra/refs/heads/main/docs/public/scr.png" alt="Track Instagram accounts from a Telegram bot: new posts & stories are downloaded and delivered straight to your chat, and follower/following/post counts are recorded over time for statistics.">

Track Instagram accounts from a Telegram bot: **new posts & stories are
downloaded and delivered straight to your chat**, and follower/following/post
counts are recorded over time for statistics.

- Multi-user: many Telegram chats, many accounts per user, all isolated.
- Every user brings their own Instagram cookies via the bot (`/login`) — used
  for stories, private profiles and listing your following.
- Per-account polling frequency and delivery toggles, configurable in the bot.
- SQLite storage (path configurable — mount a volume, use a `file:` URI).
- No hard-coding: everything server-side is config via TOML / env / CLI.
- Uses the [`instagram`](https://crates.io/crates/instagram) crate for scraping
  (wreq with Chrome TLS emulation) and a minimal Telegram client on the same
  HTTP stack.

> Unofficial, not affiliated with Instagram or Meta. Use only to archive and
> watch content you are allowed to access, and respect Instagram's Terms of
> Use and rate limits.

**Full documentation: [maxylev.github.io/gra](https://maxylev.github.io/gra/)**

---

## Install

```sh
cargo install gra
```

or run the Docker image (Alpine, ~12 MB binary):

```sh
docker run --rm -v "$PWD/data:/data" \
  ghcr.io/maxylev/gra:latest \
  --bot-token <TOKEN>
```

## Quick start

1. Create a bot with [@BotFather](https://t.me/BotFather) and copy its token.
2. Write a config file:

```toml
# gra.toml
bot_token = "123456:ABC-DEF1234ghIkl-zyx57W2v1u123ew11"
db_path   = "gra.db"
```

3. Run `gra` and message your bot:

```
/start        — main menu
/add          — track an account (e.g. follow your favorite artist)
/login        — paste your Instagram cookies (unlocks stories & your following list)
/stats        — follower & post statistics
/settings     — per-account interval and toggles
```

That's it. New posts and stories are delivered to your chat automatically.

## Bot features

| Command    | What it does |
|------------|--------------|
| `/start`   | Main menu with buttons |
| `/accounts`| List tracked accounts (tap to manage: stats, settings, pause, remove) |
| `/add`     | Track a new account by username or profile link |
| `/remove`  | Stop tracking |
| `/stats`   | Follower / following / posts counts with deltas, history and trend charts |
| `/settings`| Per-account check interval (5m → 1d), what gets delivered (posts, stories, videos), and which cookie set to use |
| `/cookies` | Manage your Instagram cookie sets (add, rename, delete; globals 🌐 read-only) |
| `/login`   | Quick-add cookies (string, cookies.txt file, or browser table) |
| `/defaults`| Defaults applied to accounts you add later |
| `/whoami`  | Your configuration summary |

Notes:

- **Stories** need cookies from an Instagram account that *follows* the target.
- **Cookie sets**: each login asks for a distinguishable name (or auto
  `default`, `default 2`, …); sets can be renamed in `/cookies`, and a private
  account can be linked to a specific set via `⚙️ Settings → 🔑 Cookies`.
  Without any cookies, tracked accounts fall back to the server's **global**
  sets, then anonymous.
- **Global accounts** are a server-owner catalog, added via the config or
  `gra global add|list` CLI. They are **not** shown in the bot — every user
  only sees the accounts they added or subscribed to.
- Only **new content** is delivered (no backfill): a post made after you add
  the account is picked up at the next check.
- **Statistics** are recorded on every check — the longer an account is
  tracked, the richer the trend lines in `/stats`.
- Media is downloaded and re-uploaded to Telegram; nothing is kept on disk.

## Configuration

Everything server-side is configurable; nothing is hard-coded. Merge order:
**defaults ← `gra.toml` (or `--config`) ← env (`GRA_*`) ← CLI flags**.

| Key | Default | Description |
|-----|---------|-------------|
| `bot_token` | — | Telegram bot token (env `GRA_BOT_TOKEN`) |
| `db_path` | `gra.db` | SQLite path or `file:` URI (env `GRA_DB_PATH`) |
| `tick_secs` | `15` | Scheduler wake-up interval |
| `ig_delay_ms` | `1200` | Pause between Instagram paginated requests |
| `ig_extra_delay_secs` | `2` | Pause between API calls within one check |
| `http_timeout_secs` | `60` | Outbound HTTP timeout |
| `max_concurrent_checks` | `2` | Parallel account checks |
| `log_level` | `info` | tracing level (env `GRA_LOG_LEVEL`) |
| `log_file` | (empty) | Optional log file, rotated daily (7 kept); empty = stderr only |
| `allowed_user_ids` | `[]` | Telegram allowlist; empty = everyone (env `GRA_ALLOWED_USER_IDS` = `1,2,3`) |
| `default_interval_secs` | `1800` | Default poll interval for new accounts |
| `default_send_posts` | `true` | Default: deliver posts |
| `default_send_stories` | `true` | Default: deliver stories |
| `default_send_videos` | `true` | Default: deliver videos |
| `default_track_followers` | `true` | Default: record counts |
| `max_send_per_check` | `5` | Max media items delivered per account per check |
| `media_group_size` | `10` | Max items per Telegram album |
| `max_follow_list` | `60` | Max entries of "your following" shown in the bot |
| `tg_base_url` | `https://api.telegram.org` | Telegram API base (local server support) |
| `ig_base_url` | `https://www.instagram.com` | Instagram API base (tests) |
| `cookie_sets` | `[]` | Global cookie sets shared by all users (`name`, `cookies` — supports `file:./path` —, `ua`) |
| `global_accounts` | `[]` | Accounts any user can subscribe to with one tap (`username`, `interval_secs`) |

Example with a remote/mounted database:

```toml
bot_token = "123456:..."
db_path   = "file:/data/gra.db?mode=rwc"   # or a network mount path
log_level = "info"
allowed_user_ids = [11111111, 22222222]

[[cookie_sets]]                              # server-owner cookies
name = "owner"
cookies = "sessionid=...; csrftoken=...; ds_user_id=..."
ua = "Mozilla/5.0 ..."

[[global_accounts]]                          # one-tap subscribe for everyone
username = "heyhelen_asmr"
interval_secs = 1800
```

Global sets and accounts are seeded into the database on startup
(idempotent) — re-running the daemon with an updated config refreshes them.

### `gra global add|list`

Server-owner catalog of global accounts (seeded into the database, not shown
in the bot):

```sh
gra global add heyhelen_asmr --interval 1800
gra global list
```

### `gra doctor`

Quick connectivity check before running the daemon:

```sh
gra doctor --cookies "sessionid=...; csrftoken=..." --username someuser
gra doctor --cookies cookies.txt --user-agent "Mozilla/5.0 ..."
```

## Docker

```sh
# build locally
docker build -t gra:local .

# run with a persistent volume
docker run -d --name gra \
  -v "$PWD/data:/data" \
  -e GRA_BOT_TOKEN="123456:..." \
  --restart unless-stopped \
  ghcr.io/maxylev/gra:latest
```

The image runs as a non-root user (`10001`); make the volume writable if
needed: `chown -R 10001 data`.

## Development

```sh
cargo test                 # unit + wiremock integration tests (no network)
GRA_LIVE_COOKIES='...' cargo test --test live -- --ignored   # real Instagram
cargo clippy --all-targets -- -D warnings
```

Release is automated via GitHub Actions: pushing a `v*` tag publishes to
[crates.io](https://crates.io) (`cargo install gra`) and pushes a multi-arch
Docker image to GHCR. Set the `CARGO_REGISTRY_TOKEN` secret in your repo.

## How it works

```
┌──────────────┐   long polling    ┌────────────┐
│ Telegram bot │◄─────────────────►│            │
│  (buttons)   │                   │   gra      │
└──────────────┘   posts/stories   │  daemon    │
┌──────────────┐◄─────────────────►│            │
│  Instagram   │  profile/feed/    │  (tokio)   │
│    API       │  stories/follows  │            │
└──────────────┘                   └─────┬──────┘
                                         │ SQLite
```

- `bot` — Telegram update loop, commands, flows and inline keyboards
- `poller` — scheduler; checks each due account: profile stats → new posts →
  new stories → download → send to the owner's chat (dedup via `delivered`)
- `ig` — Instagram session over the `instagram` crate + friendships extension
- `tg` — minimal Telegram Bot API client (multipart uploads, HTML formatting)
- `db` — SQLite schema: `users`, `accounts`, `stats`, `delivered`

## Security notes

- Instagram cookies are stored **only in your local database** and are sent
  only to Instagram. Never share them, and restrict access to the bot with
  `allowed_user_ids` if you run a public instance.
- The bot token is read from config/env/CLI only — it is never embedded.

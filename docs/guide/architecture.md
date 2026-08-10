# Architecture

```
┌──────────────┐   long polling    ┌────────────┐
│ Telegram bot │◄─────────────────►│            │
│  (buttons)   │                    │   gra      │
└──────────────┘   posts/stories   │  daemon    │
┌──────────────┐◄─────────────────►│            │
│  Instagram   │  profile/feed/    │  (tokio)   │
│    API       │  stories/follows  │            │
└──────────────┘                   └─────┬──────┘
                                        │ SQLite
```

## Crates

| Crate | Role |
|-------|------|
| [`instagram`](https://crates.io/crates/instagram) | Scraping: profile, feed, stories, media cleaning — HTTP via `wreq` (BoringSSL with a Chrome TLS emulation profile, so Instagram's WAF is satisfied) |
| `wreq` / `wreq-util` | HTTP stack shared by the Telegram client and the friendships (followers/following) extension |
| `rusqlite` | SQLite storage (bundled) |
| `tokio` | Async runtime: scheduler, long polling, downloads |

The Telegram Bot API client is a small hand-rolled module on the same HTTP
stack — no extra dependency tree.

## Modules (`src/`)

| Module | Responsibility |
|--------|----------------|
| `bot.rs` | Update loop (long polling with offsets), commands, flows, inline keyboards |
| `poller.rs` | Scheduler: checks each due account → stats → new posts → new stories → download → deliver |
| `ig.rs` | Instagram session over the `instagram` crate + followers/following endpoint + cookie input parsing (string / cookies.txt / table) |
| `tg.rs` | Minimal Telegram Bot API client: updates, messages, albums, multipart uploads |
| `db.rs` | SQLite schema and queries: `users`, `accounts`, `cookie_sets`, `stats`, `delivered` |
| `config.rs` | TOML + env + CLI merging |
| `state.rs` | In-memory chat flows (username / cookies / UA / name steps) and list caches |
| `fmt.rs` | Message formatting, HTML escaping, numbers, dates, sparkline charts |

## Poll loop

Every `tick_secs` the scheduler asks SQLite for accounts whose
`last_checked_at + poll_interval_secs` has passed, then runs checks with a
concurrency cap. Each check:

1. **Profile** — `web_profile_info` → followers/following/posts; the row is
   updated and a `stats` row recorded (this powers the trend charts).
2. **Posts** — paginated feed; items newer than the watermark are downloaded
   and sent (photo / video / carousel album, capped per check), then marked
   `delivered` so restarts never re-send.
3. **Stories** — `reels_media`, deduplicated by media id; non-fatal on
   failure (stories need login/following).

## Credentials resolution

For each check the daemon resolves cookies in order:

```
account-linked cookie set  →  user's default  →  first global 🌐 set  →  anonymous
```

Global cookie sets come from `[[cookie_sets]]` in the config; global accounts
are a separate catalog (`[[global_accounts]]` / `gra global`) that is not
polled and not shown in the bot.

## Storage

SQLite (WAL mode). `db_path` accepts plain paths and `file:` URIs, so the
database can live on a mounted volume or a network file. The schema is
migrated automatically on startup (`users`, `accounts`, `cookie_sets`,
`stats`, `delivered`).

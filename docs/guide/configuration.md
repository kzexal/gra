# Configuration

Everything server-side is configurable; nothing is hard-coded. Merge order:

```
defaults ← gra.toml (or --config) ← env (GRA_*) ← CLI flags
```

## Options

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
| `tg_base_url` | `https://api.telegram.org` | Telegram API base (local Bot API server support) |
| `ig_base_url` | `https://www.instagram.com` | Instagram API base (tests) |
| `cookie_sets` | `[]` | Global cookie sets shared by all users (`name`, `cookies` — supports `file:./path` —, `ua`) |
| `global_accounts` | `[]` | Server-owner account catalog (`username`, `interval_secs`) |

## Example

```toml
bot_token = "123456:..."
db_path   = "file:/data/gra.db?mode=rwc"   # or a network mount path
log_level = "info"
log_file  = "gra.log"                       # daily rotation, 7 files kept
allowed_user_ids = [11111111, 22222222]

[[cookie_sets]]                              # server-owner cookies
name = "owner"
cookies = "sessionid=...; csrftoken=...; ds_user_id=..."
ua = "Mozilla/5.0 ..."

[[global_accounts]]                          # server-owner catalog (see CLI)
username = "heyhelen_asmr"
interval_secs = 1800
```

Global sets and accounts are seeded into the database on startup
(idempotent) — re-running the daemon with an updated config refreshes them.

## Environment variables

| Variable | Overrides |
|----------|-----------|
| `GRA_BOT_TOKEN` | `bot_token` |
| `GRA_DB_PATH` | `db_path` |
| `GRA_TICK_SECS` | `tick_secs` |
| `GRA_LOG_LEVEL` | `log_level` |
| `GRA_ALLOWED_USER_IDS` | `allowed_user_ids` (comma separated) |
| `GRA_CONFIG` | config file path (like `--config`) |

## CLI flags

```
gra [--config FILE] [--bot-token TOKEN] [--db-path PATH]
    [--tick-secs N] [--log-level LEVEL] [--allowed-users IDS]
    <COMMAND>
```

Every flag is `global=true`, so it also applies to subcommands.

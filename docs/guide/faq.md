# FAQ & security

## General

### Why do I get rate-limited (429) by Instagram?

Instagram's WAF fingerprints HTTP clients. `gra` uses `wreq` with a Chrome
TLS emulation profile (via the `instagram` crate), which normally passes. It
still respects rate limits: it sleeps between pages and backs off on 429. If
you scrape hundreds of accounts from a datacenter IP, you will hit limits
sooner — keep intervals reasonable (≥ 5 minutes).

### Why are my stories not delivered?

Stories require cookies from an Instagram account that **follows** the target,
and the cookie session must be healthy. Check `/whoami` for the cookie status
and the daemon log for the story fetch error (story failures are non-fatal by
design).

### Why don't I see old posts after adding an account?

No backfill is intentional — only content published after the account was
added is delivered.

### What does "Auto" mean for cookies?

`⚙️ Settings → 🔑 Cookies: Auto` resolves credentials per check: the account's
linked set → your default set → the first global 🌐 set → anonymous.

### How is statistics data kept?

One `stats` row per account per check. The history is bounded only by disk
space — you can prune it directly in SQLite if needed.

## Security

### Where are my cookies stored?

In the local SQLite database (`cookie_sets` / `users` tables). They are sent
only to Instagram and never logged, exported or transmitted anywhere else.

### The bot token / cookies in my logs?

The daemon never logs cookie values or tokens. Set `log_level = "debug"` only
temporarily; the daily-rotating `log_file` keeps at most 7 files.

### Should I run a public instance?

If the bot is reachable by strangers, restrict it:

```toml
allowed_user_ids = [11111111, 22222222]   # everyone else is ignored
```

Telegram user ids are shown by `/whoami` — the first user to `/start` can
read theirs and add it to the allowlist.

### Is this affiliated with Instagram?

No. `gra` is an independent, unofficial tool built on Instagram's public web
APIs. Content belongs to its owners — archive only what you are allowed to
access and respect Instagram's Terms of Use.

## Troubleshooting

### The bot doesn't answer

- Check `gra` is running and the log shows `connected as @...`.
- Only one instance may poll a bot — a second instance gets HTTP 409 and the
  first one keeps the connection. Stop other copies.
- Webhooks and long polling are mutually exclusive; the daemon calls
  `deleteWebhook` on start.

### `useragent mismatch` errors

Instagram binds sessions to the browser fingerprint. In `/login`, send the
User-Agent of the browser the cookies were exported from (the exact string
from your browser's user-agent header).

### Media fails to send

Telegram accepts up to 10 MB photos and 50 MB videos via multipart. Larger
files are reported as "too large" and only the caption with the link is
delivered.

### Where are the logs?

`log_file` (daily rotation, 7 kept) or stderr. Error notifications are also
sent to the affected user once per hour per failing account.

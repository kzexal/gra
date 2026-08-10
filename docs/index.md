---
layout: home

hero:
  name: gra
  text: Instagram → Telegram bridge
  tagline: Track Instagram accounts from a Telegram bot — new posts & stories are downloaded and delivered straight to your chat, with follower statistics tracked over time.
  image:
    src: /logo.svg
    alt: gra logo
  actions:
    - theme: brand
      text: Quick start
      link: /guide/quick-start
    - theme: alt
      text: View on GitHub
      link: https://github.com/maxylev/gra

features:
  - icon: 📥
    title: Automatic delivery
    details: New posts, reels and stories are downloaded and sent to your chat as media — no browser, no manual checking.
  - icon: 📊
    title: Statistics & trends
    details: Follower, following and post counts are recorded on every check, with deltas, history and sparkline trend charts.
  - icon: 👥
    title: Multi-user
    details: Many Telegram chats, many accounts each, fully isolated. Every user brings their own Instagram cookies via the bot.
  - icon: 🔑
    title: Cookie sets
    details: Named, switchable cookie sets per user; link the right one to the right account (e.g. for private profiles) — or rely on the server's global fallback.
  - icon: 🐳
    title: Tiny & self-hosted
    details: A single Rust binary (~9 MB) or a minimal Alpine Docker image. SQLite storage, everything configurable.
  - icon: 🧩
    title: Zero hard-coding
    details: Server-side behaviour comes from a TOML config, environment variables and CLI flags. Nothing is baked in.
---

<div class="home-section">

## What it looks like

<div class="screenshot">

![gra bot in Telegram](/scr.png "New post and story delivered by the bot, with the account panel")

</div>

## How it works

<div class="steps">

<div class="step">

**1 · Track**

Add any Instagram account from the bot — by username, profile link or straight from your own following list. Each account gets its own check interval (5m → 1d) and delivery toggles.

</div>

<div class="step">

**2 · Watch**

The daemon polls the account on schedule: profile counts are recorded for statistics, and every new post, reel, carousel or story is detected.

</div>

<div class="step">

**3 · Deliver**

New media is downloaded and re-uploaded to Telegram with captions, stats and links — albums for carousels, photos and videos, stories as they appear. Nothing is ever sent twice.

</div>

</div>

## Commands

| Command | Purpose |
|---------|---------|
| `/accounts` | your tracked accounts |
| `/add` | track a new account (name, link, or from your following) |
| `/stats` | follower & post statistics with trend charts |
| `/settings` | per-account interval and delivery toggles |
| `/cookies` | manage your Instagram cookie sets |
| `/defaults` | defaults for new accounts |

## Start in under a minute

```sh
cargo install gra
```

```toml
# gra.toml
bot_token = "123456:ABC-DEF1234ghIkl-zyx57W2v1u123ew11"
```

```sh
gra
```

Message your bot: `/start`, `/login` with your cookies, `/add someuser` — done.

<div align="center" style="margin-top: 24px">

**Rust · SQLite · Docker · MIT** — not affiliated with Instagram or Meta.

</div>

</div>

# Quick start

[![crates.io](https://img.shields.io/crates/v/gra?style=flat-square&logo=rust)](https://crates.io/crates/gra)
[![CI](https://img.shields.io/github/actions/workflow/status/maxylev/gra/ci.yml?style=flat-square&logo=github)](https://github.com/maxylev/gra/actions)
[![License](https://img.shields.io/badge/license-MIT-blue.svg?style=flat-square)](https://github.com/maxylev/gra/blob/main/LICENSE)
[![Docker](https://img.shields.io/badge/docker-ghcr.io%2Fmaxylev%2Fgra-2496ed.svg?style=flat-square&logo=docker)](https://github.com/maxylev/gra/pkgs/container/gra)

`gra` is a daemon that bridges Instagram to Telegram:

1. You create a bot with [@BotFather](https://t.me/BotFather).
2. `gra` runs in the background and answers the bot.
3. You add accounts to track — new posts and stories arrive in the chat as media.

> Unofficial, not affiliated with Instagram or Meta Platforms, Inc. Use only
> to archive and watch content you are allowed to access, and respect
> Instagram's [Terms of Use](https://help.instagram.com/581066165581870) and
> rate limits.

## Install

```sh
cargo install gra
```

or use the Docker image (Alpine, ~9 MB binary):

```sh
docker run --rm -v "$PWD/data:/data" \
  ghcr.io/maxylev/gra:latest \
  --bot-token <TOKEN>
```

## Configure

Create a `gra.toml` next to the binary (see [Configuration](/guide/configuration)
for every option):

```toml
bot_token = "123456:ABC-DEF1234ghIkl-zyx57W2v1u123ew11"
db_path   = "gra.db"
```

The token can also come from the `GRA_BOT_TOKEN` environment variable or the
`--bot-token` flag — it is never hard-coded.

## Run

```sh
gra
```

The daemon connects to your bot, registers the command list and starts
long-polling for updates.

## A complete first session

```text
You:   /start
Bot:   👋 Welcome to Gra!  (main menu with buttons)

You:   /login
Bot:   🔑 Add cookies — send k=v; k2=v2, a cookies.txt file, or a table

You:   sessionid=...; csrftoken=...; ds_user_id=...
Bot:   ✅ Cookies parsed (3 fields) — send your User-Agent or ⏭ Skip
You:   ⏭ Skip
Bot:   ✅ Authenticated as Instagram id 123456789

You:   /add heyhelen_asmr
Bot:   👤 heyhelen_asmr — 40017 followers · 24 following · 120 posts
       Track it?  [✅ Track]  [❌ Cancel]
You:   ✅ Track
Bot:   ✅ Tracking heyhelen_asmr — every 30m

…a few minutes later, when a new post appears:
Bot:   🆕 heyhelen_asmr posted  [photo]  ❤️ 1.2K · 💬 34 · 🕒 2m ago
       https://www.instagram.com/p/AbC123/
```

From then on the daemon polls the account on your chosen interval, records
statistics, and delivers new posts and stories to the chat. Everything else —
accounts, intervals, toggles, cookie sets — is managed with the buttons in
the bot, no config editing needed.

## Check connectivity first

```sh
gra doctor --cookies "sessionid=...; csrftoken=...; ds_user_id=..." --username someuser
```

`doctor` verifies that the cookies authenticate and that the profile is
fetchable before you run the daemon.

## What happens on each check

For every tracked account, at its configured interval, the daemon:

1. fetches profile info (followers, following, posts) and records a stats row;
2. looks for posts newer than the last seen one — downloads media and sends it
   to the chat (albums for carousels);
3. checks active stories (when cookies are available) and sends new ones;
4. stores what was delivered, so nothing is ever sent twice.

Only **new** content is delivered — there is no backfill.

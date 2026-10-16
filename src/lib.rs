//! `gra` — Instagram → Telegram bridge daemon.
//!
//! Tracks Instagram accounts, downloads new posts and stories, and delivers
//! them to Telegram chats through a bot. Multi-user: every chat manages its
//! own tracked accounts and Instagram cookie sets.
//!
//! Module map:
//! - [`config`]: CLI flags, environment and TOML configuration.
//! - [`db`]: SQLite persistence (users, cookie sets, accounts, stats, dedup).
//! - [`ig`]: Instagram session (profiles, posts, stories, following, media).
//! - [`tg`]: minimal Telegram Bot API client.
//! - [`poller`]: background scheduler that checks accounts and delivers media.
//! - [`bot`]: interactive Telegram UI (commands, callbacks, input flows).
//! - [`state`]: short-lived per-chat conversation state.
//! - [`render`]: HTML text builders for Telegram messages.

pub mod bot;
pub mod config;
pub mod db;
pub mod ig;
pub mod poller;
pub mod render;
pub mod state;
pub mod tg;

/// Current Unix time in seconds.
pub fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

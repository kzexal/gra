//! `gra` — Instagram → Telegram bridge daemon.
//!
//! Tracks Instagram accounts, downloads new posts and stories, and delivers
//! them to a Telegram chat through a bot. Multi-user; every user brings their
//! own Instagram cookies via the bot.

pub mod bot;
pub mod config;
pub mod db;
pub mod fmt;
pub mod ig;
pub mod poller;
pub mod state;
pub mod tg;

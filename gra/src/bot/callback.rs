//! Typed inline-button callbacks and their compact wire format
//! (`callback_data` is limited to 64 bytes).

use crate::db::{CookieChoice, Toggle};
use anyhow::{Result, anyhow};
use std::fmt;
use std::str::FromStr;

/// Which action an account list leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListMode {
    Manage,
    Remove,
    Stats,
    Settings,
}

impl ListMode {
    const ALL: [ListMode; 4] = [Self::Manage, Self::Remove, Self::Stats, Self::Settings];

    fn key(self) -> &'static str {
        match self {
            Self::Manage => "m",
            Self::Remove => "r",
            Self::Stats => "s",
            Self::Settings => "c",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Callback {
    Menu,
    Help,
    Noop,
    Cancel,
    // cookies
    Login,
    Cookies,
    CookieDefault(i64),
    CookieRename(i64),
    CookieDelete(i64),
    CookieDeleteConfirm(i64),
    SkipUa,
    SkipName,
    // defaults for new accounts
    Defaults,
    DefaultInterval(i64),
    DefaultToggle(Toggle),
    // adding accounts
    AddManual,
    AddFollowing,
    FollowPage(usize),
    FollowAdd(String),
    Track(String),
    // accounts
    List(ListMode, usize),
    Account(i64),
    AccountStats(i64),
    AccountSettings(i64),
    AccountCookies(i64),
    SetAccountCookies(i64, CookieChoice),
    Pause(i64),
    Resume(i64),
    Remove(i64),
    RemoveConfirm(i64),
    Interval(i64, i64),
    Toggle(i64, Toggle),
}

impl fmt::Display for Callback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use Callback::*;
        match self {
            Menu => write!(f, "menu"),
            Help => write!(f, "help"),
            Noop => write!(f, "noop"),
            Cancel => write!(f, "cancel"),
            Login => write!(f, "login"),
            Cookies => write!(f, "cookies"),
            CookieDefault(id) => write!(f, "ck_def:{id}"),
            CookieRename(id) => write!(f, "ck_ren:{id}"),
            CookieDelete(id) => write!(f, "ck_del:{id}"),
            CookieDeleteConfirm(id) => write!(f, "ck_del_yes:{id}"),
            SkipUa => write!(f, "skip_ua"),
            SkipName => write!(f, "skip_name"),
            Defaults => write!(f, "defs"),
            DefaultInterval(secs) => write!(f, "def_int:{secs}"),
            DefaultToggle(t) => write!(f, "def_tog:{}", t.key()),
            AddManual => write!(f, "add"),
            AddFollowing => write!(f, "add_fol"),
            FollowPage(p) => write!(f, "fol:{p}"),
            FollowAdd(u) => write!(f, "fol_add:{u}"),
            Track(u) => write!(f, "track:{u}"),
            List(mode, page) => write!(f, "list:{}:{page}", mode.key()),
            Account(id) => write!(f, "acc:{id}"),
            AccountStats(id) => write!(f, "acc_stats:{id}"),
            AccountSettings(id) => write!(f, "acc_set:{id}"),
            AccountCookies(id) => write!(f, "acc_ck:{id}"),
            SetAccountCookies(id, choice) => match choice {
                CookieChoice::Auto => write!(f, "acc_ck_set:{id}:auto"),
                CookieChoice::Anonymous => write!(f, "acc_ck_set:{id}:none"),
                CookieChoice::Set(set) => write!(f, "acc_ck_set:{id}:{set}"),
            },
            Pause(id) => write!(f, "pause:{id}"),
            Resume(id) => write!(f, "resume:{id}"),
            Remove(id) => write!(f, "rm:{id}"),
            RemoveConfirm(id) => write!(f, "rm_yes:{id}"),
            Interval(id, secs) => write!(f, "int:{id}:{secs}"),
            Toggle(id, t) => write!(f, "tog:{id}:{}", t.key()),
        }
    }
}

impl From<Callback> for String {
    fn from(cb: Callback) -> Self {
        cb.to_string()
    }
}

impl FromStr for Callback {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        use Callback::*;
        let bad = || anyhow!("malformed callback {s:?}");
        let (tag, arg) = s.split_once(':').unwrap_or((s, ""));
        let id = || arg.parse::<i64>().map_err(|_| bad());
        let pair = || -> Result<(i64, &str)> {
            let (a, b) = arg.split_once(':').ok_or_else(bad)?;
            Ok((a.parse().map_err(|_| bad())?, b))
        };
        let username = || (!arg.is_empty()).then(|| arg.to_string()).ok_or_else(bad);
        Ok(match tag {
            "menu" => Menu,
            "help" => Help,
            "noop" => Noop,
            "cancel" => Cancel,
            "login" => Login,
            "cookies" => Cookies,
            "ck_def" => CookieDefault(id()?),
            "ck_ren" => CookieRename(id()?),
            "ck_del" => CookieDelete(id()?),
            "ck_del_yes" => CookieDeleteConfirm(id()?),
            "skip_ua" => SkipUa,
            "skip_name" => SkipName,
            "defs" => Defaults,
            "def_int" => DefaultInterval(id()?),
            "def_tog" => DefaultToggle(arg.parse()?),
            "add" => AddManual,
            "add_fol" => AddFollowing,
            "fol" => FollowPage(arg.parse().map_err(|_| bad())?),
            "fol_add" => FollowAdd(username()?),
            "track" => Track(username()?),
            "list" => {
                let (mode, page) = arg.split_once(':').ok_or_else(bad)?;
                let mode = ListMode::ALL
                    .into_iter()
                    .find(|m| m.key() == mode)
                    .ok_or_else(bad)?;
                List(mode, page.parse().map_err(|_| bad())?)
            }
            "acc" => Account(id()?),
            "acc_stats" => AccountStats(id()?),
            "acc_set" => AccountSettings(id()?),
            "acc_ck" => AccountCookies(id()?),
            "acc_ck_set" => {
                let (acc, choice) = pair()?;
                let choice = match choice {
                    "auto" => CookieChoice::Auto,
                    "none" => CookieChoice::Anonymous,
                    n => CookieChoice::Set(n.parse().map_err(|_| bad())?),
                };
                SetAccountCookies(acc, choice)
            }
            "pause" => Pause(id()?),
            "resume" => Resume(id()?),
            "rm" => Remove(id()?),
            "rm_yes" => RemoveConfirm(id()?),
            "int" => {
                let (acc, secs) = pair()?;
                Interval(acc, secs.parse().map_err(|_| bad())?)
            }
            "tog" => {
                let (acc, key) = pair()?;
                Toggle(acc, key.parse()?)
            }
            _ => return Err(bad()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_all_variants() {
        use Callback::*;
        let long_name = "a".repeat(30);
        let all = vec![
            Menu,
            Help,
            Noop,
            Cancel,
            Login,
            Cookies,
            CookieDefault(1),
            CookieRename(2),
            CookieDelete(3),
            CookieDeleteConfirm(4),
            SkipUa,
            SkipName,
            Defaults,
            DefaultInterval(900),
            DefaultToggle(crate::db::Toggle::Videos),
            AddManual,
            AddFollowing,
            FollowPage(3),
            FollowAdd(long_name.clone()),
            Track(long_name),
            List(ListMode::Stats, 2),
            Account(i64::MAX),
            AccountStats(5),
            AccountSettings(6),
            AccountCookies(7),
            SetAccountCookies(8, CookieChoice::Auto),
            SetAccountCookies(8, CookieChoice::Anonymous),
            SetAccountCookies(i64::MAX, CookieChoice::Set(i64::MAX)),
            Pause(9),
            Resume(10),
            Remove(11),
            RemoveConfirm(12),
            Interval(i64::MAX, 86_400),
            Toggle(13, crate::db::Toggle::Stats),
        ];
        for cb in all {
            let wire = cb.to_string();
            assert!(wire.len() <= 64, "{wire} exceeds 64 bytes");
            assert_eq!(wire.parse::<Callback>().unwrap(), cb, "{wire}");
        }
    }

    #[test]
    fn rejects_malformed() {
        for s in [
            "",
            "acc",
            "acc:x",
            "int:1",
            "tog:1:nope",
            "list:z:0",
            "track:",
            "zzz",
        ] {
            assert!(s.parse::<Callback>().is_err(), "{s:?}");
        }
    }
}

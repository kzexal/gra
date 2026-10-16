//! Short-lived, in-memory conversation state per chat. Entries expire after
//! [`TTL`] so abandoned flows don't linger (or keep pasted cookies around).

use crate::ig::Followee;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const TTL: Duration = Duration::from_secs(10 * 60);

/// What the bot expects as the next text input in a chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Flow {
    /// An Instagram username or profile link to track.
    AddUsername,
    /// Cookies (text or a cookies.txt document).
    LoginCookies,
    /// The browser User-Agent for already parsed cookies (or "skip").
    LoginUa { cookies: String },
    /// A name for the new cookie set (or "skip").
    LoginName { cookies: String, ua: String },
    /// A new name for an existing cookie set.
    RenameCookieSet(i64),
}

/// A cached "following" list being browsed page by page.
#[derive(Clone, Debug, Default)]
pub struct FollowList {
    pub items: Vec<Followee>,
    pub page: usize,
}

#[derive(Default)]
pub struct State {
    flows: TtlMap<Flow>,
    follows: TtlMap<FollowList>,
}

impl State {
    pub fn set_flow(&self, chat_id: i64, flow: Flow) {
        self.flows.insert(chat_id, flow);
    }

    /// Remove and return the pending flow, if it hasn't expired.
    pub fn take_flow(&self, chat_id: i64) -> Option<Flow> {
        self.flows.take(chat_id)
    }

    pub fn clear_flow(&self, chat_id: i64) {
        self.flows.take(chat_id);
    }

    pub fn set_follows(&self, chat_id: i64, items: Vec<Followee>) {
        self.follows.insert(chat_id, FollowList { items, page: 0 });
    }

    /// The cached list with its page set to `page` (if still cached).
    pub fn follows_at(&self, chat_id: i64, page: usize) -> Option<FollowList> {
        self.follows.update(chat_id, |list| list.page = page)
    }

    /// The cached list at its last visited page.
    pub fn follows(&self, chat_id: i64) -> Option<FollowList> {
        self.follows.update(chat_id, |_| {})
    }
}

/// A chat-keyed map whose entries expire [`TTL`] after their last write.
struct TtlMap<V> {
    inner: Mutex<HashMap<i64, (V, Instant)>>,
}

impl<V> Default for TtlMap<V> {
    fn default() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }
}

impl<V: Clone> TtlMap<V> {
    /// Lock and drop expired entries. The map holds plain data, so a
    /// poisoned lock is still consistent and safe to reuse.
    fn lock(&self) -> MutexGuard<'_, HashMap<i64, (V, Instant)>> {
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.retain(|_, (_, at)| at.elapsed() <= TTL);
        map
    }

    fn insert(&self, key: i64, value: V) {
        self.lock().insert(key, (value, Instant::now()));
    }

    fn take(&self, key: i64) -> Option<V> {
        self.lock().remove(&key).map(|(v, _)| v)
    }

    fn update(&self, key: i64, f: impl FnOnce(&mut V)) -> Option<V> {
        let mut map = self.lock();
        let (value, at) = map.get_mut(&key)?;
        f(value);
        *at = Instant::now();
        Some(value.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flow_roundtrip() {
        let s = State::default();
        assert_eq!(s.take_flow(1), None);
        s.set_flow(
            1,
            Flow::LoginUa {
                cookies: "a=b".into(),
            },
        );
        assert_eq!(
            s.take_flow(1),
            Some(Flow::LoginUa {
                cookies: "a=b".into()
            })
        );
        assert_eq!(s.take_flow(1), None);
    }

    #[test]
    fn follows_remember_page() {
        let s = State::default();
        assert!(s.follows(1).is_none());
        s.set_follows(1, Vec::new());
        assert_eq!(s.follows_at(1, 3).unwrap().page, 3);
        assert_eq!(s.follows(1).unwrap().page, 3);
    }
}

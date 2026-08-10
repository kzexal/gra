use crate::ig::IgFollow;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const FLOW_TTL: Duration = Duration::from_secs(10 * 60);

/// What the bot is waiting for from a given chat.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Flow {
    /// waiting for an Instagram username to track
    AddUsername,
    /// waiting for cookies to be pasted
    LoginCookies,
    /// waiting for the browser User-Agent (or "skip")
    LoginUa,
    /// waiting for a name for the new cookie set (or "skip")
    LoginName,
    /// waiting for a new name for an existing cookie set
    LoginRename(i64),
}

#[derive(Default)]
pub struct State {
    flows: Mutex<HashMap<i64, (Flow, Instant)>>,
    /// normalized cookies awaiting the User-Agent step of /login
    pending_cookies: Mutex<HashMap<i64, (String, Instant)>>,
    /// User-Agent awaiting the name step of /login
    pending_ua: Mutex<HashMap<i64, (String, Instant)>>,
    /// "who I follow" list cache per chat (for the add-from-following flow)
    follows: Mutex<HashMap<i64, (Vec<IgFollow>, Instant)>>,
    /// last visited page of the following list, per chat
    follow_page: Mutex<HashMap<i64, usize>>,
}

impl State {
    pub fn set_flow(&self, chat_id: i64, f: Flow) {
        self.flows
            .lock()
            .unwrap()
            .insert(chat_id, (f, Instant::now()));
    }

    pub fn clear_flow(&self, chat_id: i64) {
        self.flows.lock().unwrap().remove(&chat_id);
    }

    pub fn take_flow(&self, chat_id: i64) -> Option<Flow> {
        let mut m = self.flows.lock().unwrap();
        let expired = m
            .get(&chat_id)
            .map(|(_, t)| t.elapsed() > FLOW_TTL)
            .unwrap_or(true);
        if expired {
            m.remove(&chat_id);
            return None;
        }
        m.remove(&chat_id).map(|(f, _)| f)
    }

    pub fn set_follows(&self, chat_id: i64, list: Vec<IgFollow>) {
        self.follows
            .lock()
            .unwrap()
            .insert(chat_id, (list, Instant::now()));
    }

    pub fn set_pending_cookies(&self, chat_id: i64, cookies: String) {
        self.pending_cookies
            .lock()
            .unwrap()
            .insert(chat_id, (cookies, Instant::now()));
    }

    pub fn set_pending_ua(&self, chat_id: i64, ua: String) {
        self.pending_ua
            .lock()
            .unwrap()
            .insert(chat_id, (ua, Instant::now()));
    }

    pub fn take_pending_ua(&self, chat_id: i64) -> Option<String> {
        let mut m = self.pending_ua.lock().unwrap();
        let expired = m
            .get(&chat_id)
            .map(|(_, t)| t.elapsed() > FLOW_TTL)
            .unwrap_or(true);
        if expired {
            m.remove(&chat_id);
            return None;
        }
        m.remove(&chat_id).map(|(c, _)| c)
    }

    pub fn take_pending_cookies(&self, chat_id: i64) -> Option<String> {
        let mut m = self.pending_cookies.lock().unwrap();
        let expired = m
            .get(&chat_id)
            .map(|(_, t)| t.elapsed() > FLOW_TTL)
            .unwrap_or(true);
        if expired {
            m.remove(&chat_id);
            return None;
        }
        m.remove(&chat_id).map(|(c, _)| c)
    }

    pub fn get_follows(&self, chat_id: i64) -> Option<Vec<IgFollow>> {
        let mut m = self.follows.lock().unwrap();
        match m.get(&chat_id) {
            Some((_, t)) if t.elapsed() > FLOW_TTL => {
                m.remove(&chat_id);
                None
            }
            Some((l, _)) => Some(l.clone()),
            None => None,
        }
    }

    pub fn set_follow_page(&self, chat_id: i64, page: usize) {
        self.follow_page.lock().unwrap().insert(chat_id, page);
    }

    pub fn follow_page(&self, chat_id: i64) -> usize {
        self.follow_page
            .lock()
            .unwrap()
            .get(&chat_id)
            .copied()
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flow_roundtrip() {
        let s = State::default();
        assert_eq!(s.take_flow(1), None);
        s.set_flow(1, Flow::AddUsername);
        assert_eq!(s.take_flow(1), Some(Flow::AddUsername));
        assert_eq!(s.take_flow(1), None);
    }
}

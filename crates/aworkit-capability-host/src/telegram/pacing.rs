//! Pacing for outbound Telegram messages.
//!
//! Telegram tolerates short bursts but starts answering 429 when a chat sees
//! more than about one message per second, and a bot may not broadcast more than
//! about thirty messages per second. One `Pacer` per delivery worker is the
//! whole mechanism: it answers how long to wait before the next send.

use std::collections::{BTreeMap, VecDeque};

/// The quiet period one chat owes between two messages.
pub const PER_CHAT_INTERVAL_MS: u64 = 1050;
/// The sliding window of the global cap.
pub const GLOBAL_WINDOW_MS: u64 = 1000;
/// How many messages may leave inside that window.
pub const GLOBAL_LIMIT: usize = 30;

/// Reserves send slots for many chats.
#[derive(Debug, Default)]
pub struct Pacer {
    next_allowed: BTreeMap<String, u64>,
    sent: VecDeque<u64>,
}

impl Pacer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns zero when this chat may send now, otherwise the milliseconds to
    /// wait. A zero answer reserves the slot; a non-zero answer changes nothing,
    /// so a caller that waits and asks again is never charged twice.
    pub fn reserve(&mut self, chat_id: &str, now_ms: u64) -> u64 {
        let mut wait = 0;
        if let Some(next) = self.next_allowed.get(chat_id) {
            if *next > now_ms {
                wait = next - now_ms;
            }
        }
        while let Some(front) = self.sent.front() {
            if now_ms.saturating_sub(*front) >= GLOBAL_WINDOW_MS {
                self.sent.pop_front();
            } else {
                break;
            }
        }
        if self.sent.len() >= GLOBAL_LIMIT {
            if let Some(oldest) = self.sent.front() {
                wait = wait.max(oldest + GLOBAL_WINDOW_MS - now_ms);
            }
        }
        if wait == 0 {
            self.next_allowed
                .insert(chat_id.to_owned(), now_ms + PER_CHAT_INTERVAL_MS);
            self.sent.push_back(now_ms);
        }
        wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_chat_waits_between_messages() {
        let mut pacer = Pacer::new();
        assert_eq!(pacer.reserve("1", 0), 0);
        assert_eq!(pacer.reserve("1", 0), PER_CHAT_INTERVAL_MS);
        assert_eq!(pacer.reserve("1", 2000), 0);
    }

    #[test]
    fn separate_chats_do_not_block_each_other() {
        let mut pacer = Pacer::new();
        assert_eq!(pacer.reserve("1", 0), 0);
        assert_eq!(pacer.reserve("2", 0), 0);
    }

    #[test]
    fn the_global_cap_delays_the_thirty_first() {
        let mut pacer = Pacer::new();
        for chat in 0..GLOBAL_LIMIT {
            assert_eq!(pacer.reserve(&chat.to_string(), 0), 0);
        }
        assert_eq!(pacer.reserve("late", 0), GLOBAL_WINDOW_MS);
        assert_eq!(pacer.reserve("late", GLOBAL_WINDOW_MS), 0);
    }

    #[test]
    fn a_refused_reservation_is_not_charged() {
        let mut pacer = Pacer::new();
        pacer.reserve("1", 0);
        assert_eq!(pacer.reserve("1", 0), PER_CHAT_INTERVAL_MS);
        // Still the same wait: the second ask reserved nothing.
        assert_eq!(pacer.reserve("1", 0), PER_CHAT_INTERVAL_MS);
    }
}

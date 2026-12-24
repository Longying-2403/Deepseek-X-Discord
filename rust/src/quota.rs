//! 按用户、服务器或操作分别计数的滑动窗口。

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

#[derive(Debug)]
pub struct SlidingWindow<K> {
    events: HashMap<K, VecDeque<f64>>,
}

impl<K> Default for SlidingWindow<K> {
    fn default() -> Self {
        Self {
            events: HashMap::new(),
        }
    }
}

impl<K: Eq + Hash> SlidingWindow<K> {
    /// 时间单位为秒。恰好经过一个窗口的事件已过期，被拒绝的请求不占额度。
    pub fn allow(&mut self, key: K, limit: usize, window: f64, now: f64) -> bool {
        let events = self.events.entry(key).or_default();
        while events.front().is_some_and(|first| now - first >= window) {
            events.pop_front();
        }
        if events.len() >= limit {
            return false;
        }
        events.push_back(now);
        true
    }

    /// 只回收整队过期的键。仍然活跃的队列在下一次 allow 时清理旧事件。
    pub fn prune(&mut self, window: f64, now: f64) {
        self.events
            .retain(|_, events| events.back().is_some_and(|last| now - last < window));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_per_user_and_expires_at_window_boundary() {
        let mut w = SlidingWindow::default();
        assert!(w.allow((1, 42), 2, 60.0, 0.0));
        assert!(w.allow((1, 42), 2, 60.0, 1.0));
        assert!(!w.allow((1, 42), 2, 60.0, 2.0));
        assert!(w.allow((2, 42), 2, 60.0, 2.0));
        assert!(!w.allow((1, 42), 2, 60.0, 59.999));
        assert!(w.allow((1, 42), 2, 60.0, 60.0));
        assert!(w.allow((1, 42), 2, 60.0, 61.0));
    }

    #[test]
    fn prune_removes_empty_and_expired_keys_only() {
        let mut w = SlidingWindow::default();
        assert!(!w.allow("empty", 0, 60.0, 0.0));
        assert!(w.allow("expired", 2, 60.0, 0.0));
        assert!(w.allow("active", 2, 60.0, 0.0));
        assert!(w.allow("active", 2, 60.0, 10.0));
        w.prune(60.0, 60.0);
        assert_eq!(w.events.len(), 1);
        assert_eq!(w.events["active"].len(), 2);
        w.prune(60.0, 70.0);
        assert!(w.events.is_empty());
    }
}

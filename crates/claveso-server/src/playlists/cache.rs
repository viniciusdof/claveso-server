use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) const CAPACITY: usize = 256;
pub(super) const CLOCK_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Stamp {
    pub catalog: i64,
    pub user: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Key {
    pub user_id: i64,
    pub rules: String,
}

#[derive(Debug)]
struct Entry {
    stamp: Stamp,
    computed_at: Instant,
    follows_clock: bool,
    ids: Arc<[i64]>,
}

#[derive(Debug, Default)]
pub(super) struct SmartCache {
    entries: HashMap<Key, Entry>,
}

impl SmartCache {
    pub fn get(&self, key: &Key, stamp: Stamp, now: Instant) -> Option<Arc<[i64]>> {
        self.entries
            .get(key)
            .filter(|entry| entry.stamp == stamp)
            .filter(|entry| {
                !entry.follows_clock || now.saturating_duration_since(entry.computed_at) < CLOCK_TTL
            })
            .map(|entry| Arc::clone(&entry.ids))
    }

    pub fn put(
        &mut self,
        key: Key,
        stamp: Stamp,
        follows_clock: bool,
        ids: Arc<[i64]>,
        now: Instant,
    ) {
        if self.entries.len() >= CAPACITY && !self.entries.contains_key(&key) {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.computed_at)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(
            key,
            Entry {
                stamp,
                computed_at: now,
                follows_clock,
                ids,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(user_id: i64) -> Key {
        Key {
            user_id,
            rules: "{}".to_owned(),
        }
    }

    const STAMP: Stamp = Stamp {
        catalog: 1,
        user: 1,
    };

    #[test]
    fn an_entry_serves_only_its_own_stamp() {
        let now = Instant::now();
        let mut cache = SmartCache::default();
        cache.put(key(1), STAMP, false, Arc::from([7]), now);
        assert_eq!(cache.get(&key(1), STAMP, now).as_deref(), Some(&[7][..]));
        assert!(cache.get(&key(2), STAMP, now).is_none());
        for stale in [
            Stamp {
                catalog: 2,
                ..STAMP
            },
            Stamp { user: 2, ..STAMP },
        ] {
            assert!(cache.get(&key(1), stale, now).is_none(), "{stale:?}");
        }
        assert!(
            cache.get(&key(1), STAMP, now + CLOCK_TTL * 100).is_some(),
            "rules without a clock do not expire"
        );
    }

    #[test]
    fn clock_rules_expire() {
        let now = Instant::now();
        let mut cache = SmartCache::default();
        cache.put(key(1), STAMP, true, Arc::from([7]), now);
        assert!(cache.get(&key(1), STAMP, now + CLOCK_TTL / 2).is_some());
        assert!(cache.get(&key(1), STAMP, now + CLOCK_TTL).is_none());
    }

    #[test]
    fn the_oldest_entry_makes_room() {
        let start = Instant::now();
        let mut cache = SmartCache::default();
        let mut at = start;
        for user in 0..CAPACITY {
            cache.put(
                key(i64::try_from(user).unwrap()),
                STAMP,
                false,
                Arc::from([]),
                at,
            );
            at += Duration::from_millis(1);
        }
        cache.put(key(-1), STAMP, false, Arc::from([]), at);
        assert_eq!(cache.entries.len(), CAPACITY);
        assert!(cache.get(&key(0), STAMP, at).is_none());
        assert!(cache.get(&key(1), STAMP, at).is_some());
        assert!(cache.get(&key(-1), STAMP, at).is_some());
    }
}

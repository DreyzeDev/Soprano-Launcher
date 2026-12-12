//! The set of 8-byte words that value waits have named ([`super::waited_at`]),
//! read without a lock.
//!
//! Every bottom-of-pipe value write of every recording thread asks whether
//! its memory was named by a wait (`super::waited`). Words are only ever
//! added, and the title names a few dozen of them in its first frames, so a
//! read takes no lock: an open-addressing table of atomics, probed linearly.
//! Added words go in under a lock (one writer at a time). A table is kept
//! under half full; words beyond that go to a locked spill set, which a read
//! consults only after a miss and only once something has spilled.

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Slots; a power of two. Half of them hold 512 words, ten times what a title names.
const SLOTS: usize = 1024;

pub(super) struct WordSet {
    /// Keys are `word | 1`: a word is a multiple of 8, so a key is never 0 (empty).
    table: [AtomicU64; SLOTS],
    adding: Mutex<Adding>,
    spilled: AtomicBool,
}

struct Adding {
    in_table: usize,
    spill: BTreeSet<u64>,
}

fn start(key: u64) -> usize {
    // Fibonacci hashing of the word's index; the high bits are the well mixed ones.
    ((key >> 3).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - SLOTS.trailing_zeros())) as usize
}

impl WordSet {
    pub(super) const fn new() -> Self {
        Self { table: [const { AtomicU64::new(0) }; SLOTS], adding: Mutex::new(Adding { in_table: 0, spill: BTreeSet::new() }), spilled: AtomicBool::new(false) }
    }

    fn in_table(&self, key: u64) -> bool {
        let mut at = start(key);
        // The table is under half full, so a probe ends at an empty slot.
        loop {
            match self.table[at].load(Ordering::Acquire) {
                0 => return false,
                found if found == key => return true,
                _ => at = (at + 1) & (SLOTS - 1),
            }
        }
    }

    /// Whether `word` (a multiple of 8) was added.
    pub(super) fn contains(&self, word: u64) -> bool {
        let key = word | 1;
        if self.in_table(key) {
            return true;
        }
        self.spilled.load(Ordering::Acquire) && self.adding.lock().unwrap_or_else(|e| e.into_inner()).spill.contains(&word)
    }

    pub(super) fn insert(&self, word: u64) {
        let key = word | 1;
        let mut adding = self.adding.lock().unwrap_or_else(|e| e.into_inner());
        if self.in_table(key) || adding.spill.contains(&word) {
            return;
        }
        if adding.in_table < SLOTS / 2 {
            let mut at = start(key);
            while self.table[at].load(Ordering::Relaxed) != 0 {
                at = (at + 1) & (SLOTS - 1);
            }
            self.table[at].store(key, Ordering::Release);
            adding.in_table += 1;
        } else {
            adding.spill.insert(word);
            self.spilled.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_answers_as_a_hash_set_does() {
        let set = WordSet::new();
        let mut model = std::collections::HashSet::new();
        let mut seed = 0x1234_5678_9abc_def0_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        // More words than the table holds, so the spill is used too.
        for _ in 0..3_000 {
            let word = (next() % 20_000) * 8;
            set.insert(word);
            model.insert(word);
            for _ in 0..3 {
                let ask = (next() % 20_000) * 8;
                assert_eq!(set.contains(ask), model.contains(&ask), "word {ask:#x}");
            }
        }
        assert!(set.spilled.load(Ordering::Relaxed), "the test must reach the spill");
        for ask in (0..20_000u64).map(|i| i * 8) {
            assert_eq!(set.contains(ask), model.contains(&ask));
        }
    }

    #[test]
    fn word_zero_and_neighbours_are_ordinary() {
        let set = WordSet::new();
        assert!(!set.contains(0));
        set.insert(0);
        assert!(set.contains(0));
        assert!(!set.contains(8));
        set.insert(0); // twice
        assert_eq!(set.adding.lock().unwrap().in_table, 1);
    }

    #[test]
    fn readers_see_words_added_by_another_thread_in_the_end() {
        let set = std::sync::Arc::new(WordSet::new());
        let writer = {
            let set = set.clone();
            std::thread::spawn(move || (0..400u64).for_each(|i| set.insert(i * 64)))
        };
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let set = set.clone();
                std::thread::spawn(move || {
                    // Never a word that was not added.
                    (0..400u64).for_each(|i| assert!(!set.contains(i * 64 + 8)));
                })
            })
            .collect();
        writer.join().unwrap();
        readers.into_iter().for_each(|r| r.join().unwrap());
        assert!((0..400u64).all(|i| set.contains(i * 64)));
    }
}

//! Bounded per-session skill load deduplication cache strategy.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::sync::Mutex;

/// Default maximum entries retained by [`BoundedSkillLoadCache`] before
/// evicting the least-recently-used entry.
pub const DEFAULT_SKILL_CACHE_MAX_ENTRIES: usize = 256;

/// Deduplication key scoped to a specific skill name, expanded-body digest,
/// UTF-8-snapped byte offset, and page size.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SkillCacheKey {
    pub skill_name: String,
    pub expanded_digest: String,
    pub offset: usize,
    pub page_bytes: usize,
}

impl SkillCacheKey {
    pub fn new(
        skill_name: impl Into<String>,
        expanded_digest: impl Into<String>,
        offset: usize,
        page_bytes: usize,
    ) -> Self {
        Self {
            skill_name: skill_name.into(),
            expanded_digest: expanded_digest.into(),
            offset,
            page_bytes,
        }
    }
}

/// Strategy trait for per-session skill load deduplication caches.
/// Secondary hosts may supply a custom implementation via
/// [`crate::SkillTool::with_cache`].
pub trait SkillLoadCache: Send + Sync {
    fn contains(&self, key: &SkillCacheKey) -> bool;
    fn record(&self, key: SkillCacheKey);
    fn clear(&self);
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug)]
struct BoundedCacheState {
    order: VecDeque<SkillCacheKey>,
    entries: HashSet<SkillCacheKey>,
    max_entries: usize,
}

impl BoundedCacheState {
    fn promote(&mut self, key: &SkillCacheKey) {
        if let Some(pos) = self.order.iter().position(|item| item == key)
            && let Some(item) = self.order.remove(pos)
        {
            self.order.push_back(item);
        }
    }
}

/// Thread-safe bounded LRU cache implementing [`SkillLoadCache`].
/// Prevents unbounded memory growth when skills are invoked with varying
/// `args` or offsets over long sessions.
pub struct BoundedSkillLoadCache {
    state: Mutex<BoundedCacheState>,
}

impl Default for BoundedSkillLoadCache {
    fn default() -> Self {
        Self::new()
    }
}

impl BoundedSkillLoadCache {
    pub fn new() -> Self {
        Self::with_max_entries(DEFAULT_SKILL_CACHE_MAX_ENTRIES)
    }

    pub fn with_max_entries(max_entries: usize) -> Self {
        Self {
            state: Mutex::new(BoundedCacheState {
                order: VecDeque::with_capacity(max_entries.min(DEFAULT_SKILL_CACHE_MAX_ENTRIES)),
                entries: HashSet::new(),
                max_entries,
            }),
        }
    }

    pub fn max_entries(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .max_entries
    }
}

impl fmt::Debug for BoundedSkillLoadCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f.debug_struct("BoundedSkillLoadCache")
            .field("len", &state.entries.len())
            .field("max_entries", &state.max_entries)
            .finish()
    }
}

impl SkillLoadCache for BoundedSkillLoadCache {
    fn contains(&self, key: &SkillCacheKey) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.entries.contains(key) {
            state.promote(key);
            true
        } else {
            false
        }
    }

    fn record(&self, key: SkillCacheKey) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.max_entries == 0 {
            return;
        }
        if state.entries.contains(&key) {
            state.promote(&key);
            return;
        }
        while state.entries.len() >= state.max_entries {
            if let Some(oldest) = state.order.pop_front() {
                state.entries.remove(&oldest);
            } else {
                break;
            }
        }
        state.order.push_back(key.clone());
        state.entries.insert(key);
    }

    fn clear(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.order.clear();
        state.entries.clear();
    }

    fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .len()
    }
}

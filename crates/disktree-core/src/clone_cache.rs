//! Per-scan reuse of confirmed full-clone metadata, without a serial consumer.

use std::hash::{Hash, Hasher as _};
use std::sync::Mutex;

use rustc_hash::{FxHashMap, FxHashSet, FxHasher};

use crate::sharing::CloneInfo;

const SHARDS: usize = 64;
const GROUPS_PER_SHARD: usize = 1_000_000 / SHARDS;
const ALIASES_PER_SHARD: usize = GROUPS_PER_SHARD;

struct Sample {
    references: u32,
    remaining: u32,
    data_bytes: u64,
    /// Allocated only for hardlinked clones (`links > 1`), saving 32 bytes on
    /// the 99.5 % of clone groups whose members have a single name.
    aliases: Option<Box<FxHashSet<u64>>>,
}

impl Sample {
    const fn info(&self, device: u64, id: u64) -> CloneInfo {
        CloneInfo {
            device,
            id,
            references: self.references,
            private_bytes: Some(0),
            data_bytes: self.data_bytes,
        }
    }
}

#[derive(Default)]
struct Shard {
    groups: FxHashMap<(u64, u64), Sample>,
    aliases: usize,
}

pub struct Cache {
    shards: [Mutex<Shard>; SHARDS],
    group_limit: usize,
    alias_limit: usize,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::new(Shard::default())),
            group_limit: GROUPS_PER_SHARD,
            alias_limit: ALIASES_PER_SHARD,
        }
    }
}

impl Cache {
    fn shard(&self, key: (u64, u64)) -> &Mutex<Shard> {
        let mut hash = FxHasher::default();
        key.hash(&mut hash);
        let index = usize::try_from(hash.finish() % SHARDS as u64)
            .expect("shard index fits");
        &self.shards[index]
    }

    /// Whether another file of this group was found to share all its
    /// blocks: only such a file is sampled. For a listing that leaves the
    /// sharing flags out (`macos::Clones::Ids`), which every file of a
    /// group shares. A group past the cache's room is not known here, and
    /// its files read their own flags: that costs time, not accuracy.
    pub fn shares_all(&self, device: u64, id: u64) -> bool {
        let key = (device, id);
        device != 0
            && id != 0
            && self
                .shard(key)
                .lock()
                .expect("clone cache")
                .groups
                .contains_key(&key)
    }

    /// Drop all cached groups once directory enumeration ends, freeing tens of
    /// megabytes before `relayout`, `aggregate` and `sharing::refresh` run.
    pub fn clear(&self) {
        for shard in &self.shards {
            let mut shard = shard.lock().expect("clone cache");
            shard.groups = FxHashMap::default();
            shard.aliases = 0;
        }
    }

    /// Record a confirmed full-clone observation obtained directly from a bulk
    /// listing so descendant `Clones::Ids` listings can reuse it without a
    /// per-file probe. Returns `true` when the group was already cached (a
    /// repeated clone copy rather than a first sighting).
    pub fn seed(
        &self,
        device: u64,
        id: u64,
        inode: u64,
        links: u64,
        info: CloneInfo,
    ) -> bool {
        if device == 0
            || id == 0
            || inode == 0
            || info.device != device
            || info.id != id
            || info.references < 2
            || info.private_bytes != Some(0)
        {
            return false;
        }
        let key = (device, id);
        let mut shard = self.shard(key).lock().expect("clone cache");
        let alias_room = shard.aliases < self.alias_limit;
        let existed = if let Some(sample) = shard.groups.get_mut(&key) {
            if sample.data_bytes == info.data_bytes {
                if sample
                    .aliases
                    .as_deref()
                    .is_some_and(|set| set.contains(&inode))
                {
                    return true;
                }
                if sample.remaining > 0 {
                    sample.remaining -= 1;
                    if links > 1
                        && alias_room
                        && sample
                            .aliases
                            .get_or_insert_with(Box::default)
                            .insert(inode)
                    {
                        shard.aliases += 1;
                    }
                    return true;
                }
            }
            // Exhausted budget (`remaining == 0`, e.g. clone group grew) or
            // changed `data_bytes`: refresh the sample like `Cache::get` so
            // descendant `Clones::Ids` lookups reuse the fresh reference count.
            if let Some(old) = shard.groups.remove(&key) {
                shard.aliases -=
                    old.aliases.as_deref().map_or(0, FxHashSet::len);
            }
            true
        } else {
            false
        };
        if shard.groups.len() < self.group_limit
            && (links == 1 || shard.aliases < self.alias_limit)
        {
            let aliases = if links > 1 {
                let mut set = FxHashSet::default();
                set.insert(inode);
                shard.aliases += 1;
                Some(Box::new(set))
            } else {
                None
            };
            shard.groups.insert(
                key,
                Sample {
                    references: info.references,
                    remaining: info.references - 1,
                    data_bytes: info.data_bytes,
                    aliases,
                },
            );
        }
        existed
    }

    /// A reference count is a reuse budget, not a permanent fact. A later
    /// member past that budget is measured again, catching clone growth.
    /// Modified clones and unknown physical volumes are never reused.
    pub fn get(
        &self,
        device: u64,
        id: u64,
        inode: u64,
        links: u64,
        allocated: u64,
        measure: impl FnOnce() -> CloneInfo,
    ) -> CloneInfo {
        let key = (device, id);
        if device != 0 && id != 0 && inode != 0 {
            let mut shard = self.shard(key).lock().expect("clone cache");
            let alias_room = shard.aliases < self.alias_limit;
            if let Some(sample) = shard
                .groups
                .get_mut(&key)
                .filter(|sample| sample.data_bytes == allocated)
            {
                if sample
                    .aliases
                    .as_deref()
                    .is_some_and(|set| set.contains(&inode))
                {
                    return sample.info(device, id);
                }
                if sample.remaining > 0 && (links == 1 || alias_room) {
                    sample.remaining -= 1;
                    let info = sample.info(device, id);
                    if links > 1
                        && sample
                            .aliases
                            .get_or_insert_with(Box::default)
                            .insert(inode)
                    {
                        shard.aliases += 1;
                    }
                    return info;
                }
            }
            drop(shard);
        }
        // Filesystem calls never hold a shard lock. Racing first samples
        // may duplicate a query; they cannot funnel directory workers into
        // one slow reader. Each scan owns its cache, including re-scans.
        let info = measure();
        if device == 0
            || inode == 0
            || info.device != device
            || info.id != id
            || info.references < 2
            || info.private_bytes != Some(0)
        {
            return info;
        }
        let mut shard = self.shard(key).lock().expect("clone cache");
        if let Some(old) = shard.groups.remove(&key) {
            shard.aliases -= old.aliases.as_deref().map_or(0, FxHashSet::len);
        }
        if shard.groups.len() < self.group_limit
            && (links == 1 || shard.aliases < self.alias_limit)
        {
            let aliases = if links > 1 {
                let mut set = FxHashSet::default();
                set.insert(inode);
                shard.aliases += 1;
                Some(Box::new(set))
            } else {
                None
            };
            shard.groups.insert(
                key,
                Sample {
                    references: info.references,
                    remaining: info.references - 1,
                    data_bytes: info.data_bytes,
                    aliases,
                },
            );
        }
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn sample(device: u64, id: u64, references: u32) -> CloneInfo {
        CloneInfo {
            device,
            id,
            references,
            private_bytes: Some(0),
            data_bytes: 4096,
        }
    }

    #[test]
    fn volume_scope_scan_lifetime_and_memory_caps_limit_reuse() {
        let cache = Cache {
            group_limit: 1,
            alias_limit: 1,
            ..Cache::default()
        };
        let calls = Cell::new(0);
        for device in 1..=128 {
            for inode in 1..=3 {
                let value = cache.get(device, 42, inode, 2, 4096, || {
                    calls.set(calls.get() + 1);
                    sample(device, 42, 3)
                });
                assert_eq!(value.device, device);
            }
        }
        for shard in &cache.shards {
            let shard = shard.lock().expect("cache");
            assert!(shard.groups.len() <= 1);
            assert!(shard.aliases <= 1);
            drop(shard);
        }
        assert!(calls.get() > 128, "capped aliases must be measured");
        let fresh = Cache::default();
        let mut measured = false;
        fresh.get(1, 42, 1, 1, 4096, || {
            measured = true;
            sample(1, 42, 3)
        });
        assert!(measured, "new scans must not reuse previous observations");
    }

    #[test]
    fn only_a_sampled_group_is_known_to_share_all_its_blocks() {
        let cache = Cache::default();
        assert!(!cache.shares_all(1, 42));
        cache.get(1, 42, 1, 1, 4096, || sample(1, 42, 2));
        assert!(cache.shares_all(1, 42));
        // A modified member is never a sample, nor is an unknown volume.
        cache.get(1, 43, 2, 1, 4096, || {
            let mut info = sample(1, 43, 2);
            info.private_bytes = Some(4096);
            info
        });
        assert!(!cache.shares_all(1, 43));
        cache.get(0, 44, 3, 1, 4096, || sample(0, 44, 2));
        assert!(!cache.shares_all(0, 44));
    }

    #[test]
    fn seeded_bulk_observations_populate_cache_and_respect_budgets() {
        let cache = Cache::default();
        let seeded = sample(1, 99, 3);
        assert!(!cache.seed(1, 99, 10, 1, seeded));
        assert!(cache.shares_all(1, 99));
        let seeded_again = sample(1, 102, 3);
        assert!(!cache.seed(1, 102, 30, 1, seeded_again));
        assert!(cache.seed(1, 102, 31, 1, seeded_again));

        // Subsequent members consume the remaining budget without measuring.
        let mut calls = 0;
        for inode in [11, 12] {
            let got = cache.get(1, 99, inode, 1, 4096, || {
                calls += 1;
                sample(1, 99, 3)
            });
            assert_eq!(got, seeded);
        }
        assert_eq!(calls, 0);

        // Once the remaining budget reaches zero, the next member measures.
        let _ = cache.get(1, 99, 13, 1, 4096, || {
            calls += 1;
            sample(1, 99, 3)
        });
        assert_eq!(calls, 1);

        // Partial clones or unknown devices are never seeded.
        let mut partial = sample(1, 100, 2);
        partial.private_bytes = Some(4096);
        cache.seed(1, 100, 20, 1, partial);
        assert!(!cache.shares_all(1, 100));
        cache.seed(0, 101, 21, 1, sample(0, 101, 2));
        assert!(!cache.shares_all(0, 101));
    }

    #[test]
    fn different_all_fork_allocation_requires_a_fresh_private_measurement() {
        let cache = Cache::default();
        cache.get(1, 42, 1, 1, 4096, || sample(1, 42, 2));
        let mut measured = false;
        let info = cache.get(1, 42, 2, 1, 8192, || {
            measured = true;
            let mut info = sample(1, 42, 2);
            info.private_bytes = Some(4096);
            info
        });
        assert!(
            measured,
            "a resource fork must not inherit another member's zero private size"
        );
        assert_eq!(info.private_bytes, Some(4096));
    }

    #[test]
    fn reference_budget_refreshes_and_hardlink_aliases_do_not_spend_it() {
        let cache = Cache::default();
        let calls = Cell::new(0);
        for (inode, links, refs) in [(1, 2, 2), (1, 2, 2), (2, 1, 2), (3, 1, 3)]
        {
            let info = cache.get(1, 42, inode, links, 4096, || {
                calls.set(calls.get() + 1);
                sample(1, 42, refs)
            });
            assert_eq!(info.references, refs);
        }
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn unknown_volumes_and_modified_members_are_measured_individually() {
        for device in [0, 1] {
            let cache = Cache::default();
            let calls = Cell::new(0);
            for inode in 1..=8 {
                cache.get(device, 42, inode, 1, 4096, || {
                    calls.set(calls.get() + 1);
                    let mut info = sample(device, 42, 8);
                    info.private_bytes = Some(4096);
                    info
                });
            }
            assert_eq!(calls.get(), 8);
        }
    }

    #[test]
    fn clone_groups_bound_queries_as_both_groups_and_members_grow() {
        for n in [128_u32, 1024] {
            let cache = Cache::default();
            let calls = Cell::new(0);
            for group in 1..=n {
                for inode in 1..=n {
                    cache.get(
                        1,
                        u64::from(group),
                        u64::from(inode),
                        1,
                        4096,
                        || {
                            calls.set(calls.get() + 1);
                            sample(1, u64::from(group), n)
                        },
                    );
                }
            }
            assert_eq!(calls.get(), n, "one query per confirmed group");
        }
    }

    #[test]
    fn clear_drops_cached_groups_and_resets_alias_budgets() {
        let cache = Cache::default();
        cache.get(1, 42, 1, 2, 4096, || sample(1, 42, 3));
        assert!(cache.shares_all(1, 42));

        cache.clear();
        assert!(!cache.shares_all(1, 42));
        for shard in &cache.shards {
            let shard = shard.lock().expect("cache");
            assert!(shard.groups.is_empty());
            assert_eq!(shard.aliases, 0);
            drop(shard);
        }

        let mut measured = false;
        cache.get(1, 42, 1, 2, 4096, || {
            measured = true;
            sample(1, 42, 3)
        });
        assert!(measured, "cleared cache must measure again");
    }

    #[test]
    fn seeded_group_growth_refreshes_budget_without_per_member_misses() {
        for n in [32_u32, 64, 128] {
            let cache = Cache::default();
            // Initially 2 clones are seeded, exhausting `remaining` to 0.
            assert!(!cache.seed(1, 50, 1, 1, sample(1, 50, 2)));
            assert!(cache.seed(1, 50, 2, 1, sample(1, 50, 2)));

            // Group later grows to `n` clones and a new member is observed in
            // `FlagsBulk` with `references = n`. Subsequent `Ids` lookups must
            // reuse the refreshed budget with zero `measure()` calls.
            assert!(cache.seed(1, 50, 3, 1, sample(1, 50, n)));
            let calls = Cell::new(0_u32);
            for inode in 4..=n {
                let info = cache.get(1, 50, u64::from(inode), 1, 4096, || {
                    calls.set(calls.get() + 1);
                    sample(1, 50, n)
                });
                assert_eq!(info.references, n);
            }
            assert_eq!(
                calls.get(),
                0,
                "n={n}: refreshed seed must avoid per-member misses"
            );
        }
    }

    #[test]
    fn seed_and_get_sequence_preserves_shard_invariants_under_tight_caps() {
        let mut rng = crate::test_rng::Rng::new(7);
        for _ in 0..128 {
            let group_limit = (rng.below(4) + 1) as usize;
            let alias_limit = (rng.below(4) + 1) as usize;
            let cache = Cache {
                group_limit,
                alias_limit,
                ..Cache::default()
            };
            for _ in 0..80 {
                let op = rng.below(4);
                let device = rng.below(3);
                let id = rng.below(6);
                let inode = rng.below(8);
                let links = if rng.percent(35) { 2 } else { 1 };
                let data_bytes = (rng.below(3) + 1) * 4096;
                let refs = u32::try_from(rng.below(5)).expect("small");
                let info = CloneInfo {
                    device,
                    id,
                    references: refs,
                    private_bytes: if rng.percent(80) {
                        Some(0)
                    } else {
                        Some(4096)
                    },
                    data_bytes,
                };
                match op {
                    0 => {
                        let _ = cache.seed(device, id, inode, links, info);
                    }
                    1 => {
                        let _ = cache.get(
                            device,
                            id,
                            inode,
                            links,
                            data_bytes,
                            || info,
                        );
                    }
                    2 => {
                        let _ = cache.shares_all(device, id);
                    }
                    _ => {
                        if rng.percent(10) {
                            cache.clear();
                        }
                    }
                }
                for shard in &cache.shards {
                    let shard = shard.lock().expect("shard");
                    assert!(shard.groups.len() <= group_limit);
                    assert!(shard.aliases <= alias_limit);
                    let actual_aliases: usize = shard
                        .groups
                        .values()
                        .map(|s| s.aliases.as_deref().map_or(0, FxHashSet::len))
                        .sum();
                    assert_eq!(shard.aliases, actual_aliases);
                    drop(shard);
                }
            }
        }
    }
}

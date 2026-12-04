//! Fallback, budget, copy-on-write and differential property tests for
//! bounded-write disk spilling.

use std::num::NonZeroU64;
use std::path::PathBuf;

use proptest::prelude::*;

use super::spill::fault;
use super::*;
use crate::sharing::{Allocation, CloneInfo};
use crate::space::SpaceInfo;
use crate::tree::{Metric, aggregate, reorder};

fn ample_space() -> SpaceInfo {
    SpaceInfo {
        total: 100 * 1024 * 1024 * 1024,
        free: 50 * 1024 * 1024 * 1024,
        available: 50 * 1024 * 1024 * 1024,
        native: None,
    }
}

fn zero_space() -> SpaceInfo {
    SpaceInfo {
        total: 100 * 1024 * 1024 * 1024,
        free: 0,
        available: 0,
        native: None,
    }
}

fn permissive_budget(
    min_spill_bytes: u64,
    max_write_bytes: u64,
    spill_sealed_nodes: bool,
) -> SpillBudget {
    SpillBudget {
        min_spill_bytes,
        max_write_bytes,
        min_free_bytes: 1024 * 1024,
        min_free_percent: 1,
        max_free_divisor: 10,
        spill_sealed_nodes,
        dir: None,
    }
}

fn assert_trees_equal(actual: Node<'_>, expected: Node<'_>) {
    assert_eq!(actual.name(), expected.name());
    assert_eq!(actual.kind, expected.kind);
    assert_eq!(actual.bytes, expected.bytes);
    assert_eq!(actual.files, expected.files);
    assert_eq!(actual.dirs, expected.dirs);
    assert_eq!(actual.inode, expected.inode);
    assert_eq!(actual.unread, expected.unread);
    assert_eq!(actual.modified, expected.modified);
    assert_eq!(actual.category, expected.category);
    assert_eq!(actual.reclaim, expected.reclaim);
    assert_eq!(actual.allocation(), expected.allocation());
    assert_eq!(actual.stored_sharing(), expected.stored_sharing());
    assert_eq!(actual.children().len(), expected.children().len());
    for (left, right) in actual.children().iter().zip(expected.children()) {
        assert_trees_equal(left, right);
    }
}

fn build_rich_tree(policy: SpillPolicy, groups: usize) -> Tree {
    let mut tree = Tree::build_with_spill(policy, |builder| {
        let mut dirs = Vec::with_capacity(groups);
        for group in 0..groups {
            let mut leaves = Vec::with_capacity(6);
            // SharedClone (0 private bytes, no inode)
            let shared_size = 4096 + (group as u64 % 5) * 4096;
            leaves.push((
                format!("shared-{group}-é🦀.bin"),
                Facts::entry(NodeKind::File, shared_size),
                Some(Allocation {
                    bytes: shared_size,
                    identity: None,
                    links: 1,
                    followed: false,
                    clone: Some(CloneInfo {
                        device: 1,
                        id: (group as u64 % 8) + 1,
                        references: 4,
                        private_bytes: Some(0),
                        data_bytes: shared_size,
                    }),
                }),
            ));
            // PartialClone (non-zero private bytes, no inode)
            let partial_size = 8192;
            leaves.push((
                format!("partial-{group}.dat"),
                Facts::entry(NodeKind::File, partial_size),
                Some(Allocation {
                    bytes: partial_size,
                    identity: None,
                    links: 1,
                    followed: false,
                    clone: Some(CloneInfo {
                        device: 1,
                        id: 1000 + group as u64,
                        references: 2,
                        private_bytes: Some(1024),
                        data_bytes: partial_size,
                    }),
                }),
            ));
            // Hardlinked file (has Some(inode))
            let mut linked_facts = Facts::entry(NodeKind::File, 2048);
            linked_facts.inode =
                NonZeroU64::new(50_000 + group as u64).map(|ino| (7, ino));
            leaves.push((
                format!("link-{group}"),
                linked_facts,
                Some(Allocation {
                    bytes: 2048,
                    identity: Some((7, 50_000 + group as u64)),
                    links: 2,
                    followed: false,
                    clone: None,
                }),
            ));
            // Plain file (inode = None, no allocation)
            leaves.push((
                format!("plain-{group}-αβγ.txt"),
                Facts::entry(NodeKind::File, 512 + group as u64),
                None,
            ));

            let built =
                builder.leaves(leaves.iter().map(|(name, facts, alloc)| {
                    (name.as_str(), *facts, *alloc)
                }));
            dirs.push(builder.directory(
                &format!("dir-{group:04}"),
                Facts::directory(),
                None,
                built,
            ));
        }
        builder.directory("root", Facts::directory(), None, dirs)
    });
    aggregate(&mut tree, Metric::Bytes);
    crate::classify::classify(&mut tree);
    tree.seal_cold_buffers();
    tree
}

#[test]
fn zero_bytes_free_fallback_writes_nothing_and_matches_oracle() {
    let oracle = build_rich_tree(SpillPolicy::Off, 40);
    let budget = permissive_budget(0, 128 * 1024 * 1024, true);

    let spilled = fault::with(fault::Plan::space(zero_space()), || {
        build_rich_tree(SpillPolicy::Bounded(budget), 40)
    });

    let stats = spilled.spill_stats();
    assert_eq!(stats.bytes_written, 0);
    assert_eq!(stats.spilled_bytes(), 0);
    assert_eq!(stats.fallback, Some(SpillFallback::LowFreeSpace));
    assert_trees_equal(spilled.root(), oracle.root());
}

#[test]
fn real_scan_with_zero_bytes_free_behaves_like_off() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("alpha/beta")).expect("mkdir");
    std::fs::write(dir.path().join("alpha/one.txt"), b"hello world")
        .expect("write");
    std::fs::write(dir.path().join("alpha/beta/two.bin"), vec![7u8; 4096])
        .expect("write");

    let oracle =
        crate::scan::scan(dir.path(), crate::scan::ScanOptions::default())
            .expect("oracle scan");

    let options = crate::scan::ScanOptions {
        spill: SpillPolicy::Bounded(permissive_budget(
            0,
            64 * 1024 * 1024,
            true,
        )),
        ..crate::scan::ScanOptions::default()
    };

    let zero_tree =
        fault::with_global(fault::Plan::space(zero_space()), || {
            crate::scan::scan(dir.path(), options).expect("zero-free scan")
        });

    let stats = zero_tree.spill_stats();
    assert_eq!(stats.bytes_written, 0);
    assert_eq!(stats.spilled_bytes(), 0);
    assert_eq!(stats.fallback, Some(SpillFallback::LowFreeSpace));
    assert_trees_equal(zero_tree.root(), oracle.root());
}

#[test]
fn mid_scan_enospc_rolls_back_stage1_to_ram_and_matches_oracle() {
    // Build enough directories with unique ~50-byte leaf names (~6 MiB of
    // packed leaf blocks) to fill more than one 4 MiB Stage 1 chunk so chunk 0
    // commits to disk and chunk 1 fails with ENOSPC, triggering full rollback.
    let dir_count = 160usize;
    let leaves_per_dir = 800usize;
    let build = |policy: SpillPolicy| {
        let mut tree = Tree::build_with_spill(policy, |builder| {
            let mut dirs = Vec::with_capacity(dir_count);
            for d in 0..dir_count {
                let mut batch = Vec::with_capacity(leaves_per_dir);
                for i in 0..leaves_per_dir {
                    let id = d * leaves_per_dir + i;
                    batch.push((
                        format!(
                            "entry-{id:07}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
                        ),
                        Facts::entry(NodeKind::File, (id % 1024) as u64 + 1),
                        None,
                    ));
                }
                let built = builder
                    .leaves(batch.iter().map(|(n, f, a)| (n.as_str(), *f, *a)));
                dirs.push(builder.directory(
                    &format!("dir-{d:04}"),
                    Facts::directory(),
                    None,
                    built,
                ));
            }
            builder.directory("root", Facts::directory(), None, dirs)
        });
        aggregate(&mut tree, Metric::Bytes);
        tree.seal_cold_buffers();
        tree
    };

    let oracle = build(SpillPolicy::Off);
    let budget = permissive_budget(64 * 1024, 64 * 1024 * 1024, true);

    // Allow the first 4 MiB leaf chunk to commit, then fail the next write
    // with ENOSPC.
    let mut plan = fault::Plan::fail_write_after(4 * 1024 * 1024 + 64 * 1024);
    plan.space = Some(ample_space());
    let recovered = fault::with(plan, || build(SpillPolicy::Bounded(budget)));

    let stats = recovered.spill_stats();
    assert!(
        stats.bytes_written >= 3 * 1024 * 1024,
        "expected first leaf chunk to write before ENOSPC rollback, got {}",
        stats.bytes_written
    );
    assert_eq!(
        stats.nodes_spilled_bytes, 0,
        "rollback must close unlinked file and hold leaf chunks in RAM"
    );
    assert_eq!(stats.names_spilled_bytes, 0);
    assert_eq!(stats.fallback, Some(SpillFallback::IoError));
    assert_trees_equal(recovered.root(), oracle.root());
}

#[test]
fn stage2_enospc_keeps_dirs_and_names_in_ram_and_matches_oracle() {
    let oracle = build_rich_tree(SpillPolicy::Off, 80);
    let budget = permissive_budget(1024, 64 * 1024 * 1024, true);

    // Let Stage 1 packed leaves (~6–8 KiB) finish, then fail Stage 2 write.
    let mut plan = fault::Plan::fail_write_after(10 * 1024);
    plan.space = Some(ample_space());
    let tree =
        fault::with(plan, || build_rich_tree(SpillPolicy::Bounded(budget), 80));

    let stats = tree.spill_stats();
    assert!(stats.nodes_spilled_bytes > 0);
    assert_eq!(stats.names_spilled_bytes, 0);
    assert_eq!(stats.allocations_spilled_bytes, 0);
    assert_eq!(stats.fallback, Some(SpillFallback::IoError));
    assert_trees_equal(tree.root(), oracle.root());
}

#[test]
fn open_failure_and_missing_dir_fall_back_to_ram() {
    let oracle = build_rich_tree(SpillPolicy::Off, 20);

    let budget_open = permissive_budget(0, 64 * 1024 * 1024, true);
    let failed_open = fault::with(fault::Plan::fail_open(), || {
        build_rich_tree(SpillPolicy::Bounded(budget_open), 20)
    });
    assert_eq!(failed_open.spill_stats().bytes_written, 0);
    assert_eq!(
        failed_open.spill_stats().fallback,
        Some(SpillFallback::IoError)
    );
    assert_trees_equal(failed_open.root(), oracle.root());

    let mut budget_dir = permissive_budget(0, 64 * 1024 * 1024, true);
    budget_dir.dir = Some(PathBuf::from(
        "/nonexistent/pwrdisk-spill-directory-does-not-exist",
    ));
    let missing_dir = build_rich_tree(SpillPolicy::Bounded(budget_dir), 20);
    assert_eq!(missing_dir.spill_stats().bytes_written, 0);
    assert_eq!(
        missing_dir.spill_stats().fallback,
        Some(SpillFallback::IoError)
    );
    assert_trees_equal(missing_dir.root(), oracle.root());
}

#[test]
fn tight_write_budget_caps_total_writes_and_matches_oracle() {
    let oracle = build_rich_tree(SpillPolicy::Off, 80);
    // Cap well below total tree size so Stage 1 or Stage 2 hits BudgetReached
    // and keeps overflow tables in RAM.
    let cap = 2000u64;
    let budget = permissive_budget(512, cap, true);
    let tree = fault::with(fault::Plan::space(ample_space()), || {
        build_rich_tree(SpillPolicy::Bounded(budget), 80)
    });

    let stats = tree.spill_stats();
    assert!(stats.bytes_written <= cap);
    assert_eq!(stats.fallback, Some(SpillFallback::BudgetReached));
    assert_trees_equal(tree.root(), oracle.root());
}

#[test]
fn full_two_stage_spill_supports_clone_reorder_absorb_and_treemap() {
    let mut oracle = build_rich_tree(SpillPolicy::Off, 60);
    let budget = permissive_budget(1024, 64 * 1024 * 1024, true);
    let tree = fault::with(fault::Plan::space(ample_space()), || {
        build_rich_tree(SpillPolicy::Bounded(budget), 60)
    });

    let stats = tree.spill_stats();
    assert!(stats.names_spilled_bytes > 0);
    assert!(stats.nodes_spilled_bytes > 0);
    assert!(stats.allocations_spilled_bytes > 0);
    assert_eq!(stats.fallback, None);
    assert_trees_equal(tree.root(), oracle.root());

    // Cloning shares the read-only mappings with zero extra writes.
    let mut copy = tree.clone();
    assert_eq!(copy.spill_stats(), stats);

    // Mutating the clone (`reorder`) copies `dirs` back to RAM without
    // writing to disk or disturbing the original spilled tree.
    reorder(&mut copy, Metric::Files);
    reorder(&mut oracle, Metric::Files);
    assert!(
        copy.spill_stats().nodes_spilled_bytes < stats.nodes_spilled_bytes,
        "reordering must copy dirs back to RAM while keeping leaves/names read-only"
    );
    assert_eq!(
        copy.spill_stats().names_spilled_bytes,
        stats.names_spilled_bytes
    );
    assert_eq!(
        copy.spill_stats().bytes_written,
        stats.bytes_written,
        "copy-on-write mutation must not write extra bytes to disk"
    );
    assert_eq!(
        tree.spill_stats().nodes_spilled_bytes,
        stats.nodes_spilled_bytes
    );
    assert_trees_equal(copy.root(), oracle.root());

    // Absorbing a spilled tree whole into another build preserves all data.
    let wrapped_spilled = Tree::build_with_spill(
        SpillPolicy::Bounded(permissive_budget(1024, 64 * 1024 * 1024, true)),
        |builder| {
            let sub = builder.copy_named(tree.root(), "imported");
            builder.directory("outer", Facts::directory(), None, vec![sub])
        },
    );
    let wrapped_oracle = Tree::build(|builder| {
        let sub = builder.copy_named(oracle.root(), "imported");
        builder.directory("outer", Facts::directory(), None, vec![sub])
    });
    // Compare after ranking both identically by Bytes.
    let mut ws = wrapped_spilled;
    let mut wo = wrapped_oracle;
    reorder(&mut ws, Metric::Bytes);
    reorder(&mut wo, Metric::Bytes);
    assert_trees_equal(ws.root(), wo.root());

    // Treemap layout over the spilled tree matches the in-RAM oracle exactly.
    let bounds = crate::treemap::Rect {
        x: 0.0,
        y: 0.0,
        w: 1200.0,
        h: 800.0,
    };
    let options = crate::treemap::LayoutOptions::default();
    let mut oracle_bytes = build_rich_tree(SpillPolicy::Off, 60);
    reorder(&mut oracle_bytes, Metric::Bytes);
    let spilled_tiles = crate::treemap::layout(
        tree.root(),
        &[],
        bounds,
        Metric::Bytes,
        &options,
    );
    let oracle_tiles = crate::treemap::layout(
        oracle_bytes.root(),
        &[],
        bounds,
        Metric::Bytes,
        &options,
    );
    assert_eq!(spilled_tiles.len(), oracle_tiles.len());
    for (left, right) in spilled_tiles.iter().zip(&oracle_tiles) {
        assert_eq!(left.kind, right.kind);
        assert_eq!(left.rect, right.rect);
        assert_eq!(left.depth, right.depth);
        assert_eq!(left.header, right.header);
    }
}

#[test]
fn scan_options_serde_defaults_spill_to_off() {
    let legacy = serde_json::json!({
        "apparent_size": false,
        "follow_links": false,
        "include_hidden": true,
        "one_filesystem": true,
        "max_depth": null,
        "dedup_hardlinks": true,
        "metric": "Bytes"
    });
    let parsed: crate::scan::ScanOptions =
        serde_json::from_value(legacy).expect("legacy options deserialize");
    assert_eq!(parsed.spill, SpillPolicy::Off);

    let bounded = crate::scan::ScanOptions {
        spill: SpillPolicy::Bounded(SpillBudget::default()),
        ..crate::scan::ScanOptions::default()
    };
    let json = serde_json::to_string(&bounded).expect("serialize");
    let round_trip: crate::scan::ScanOptions =
        serde_json::from_str(&json).expect("deserialize");
    assert_eq!(round_trip.spill, bounded.spill);
}

#[derive(Clone, Debug)]
struct GenEntry {
    name: String,
    bytes: u64,
    dir_slot: u8,
    has_inode: bool,
    clone_kind: u8,
}

fn gen_entry() -> impl Strategy<Value = GenEntry> {
    (
        prop_oneof!["[a-zA-Z0-9._-]{1,24}", "[a-z]{1,8}é🦀[a-z]{1,6}",],
        0u64..100_000,
        0u8..8,
        any::<bool>(),
        0u8..4,
    )
        .prop_map(|(name, bytes, dir_slot, has_inode, clone_kind)| {
            GenEntry {
                name,
                bytes,
                dir_slot,
                has_inode,
                clone_kind,
            }
        })
}

fn build_from_gen(policy: SpillPolicy, entries: &[GenEntry]) -> Tree {
    let mut tree = Tree::build_with_spill(policy, |builder| {
        let mut buckets: [Vec<Built<'_>>; 8] =
            std::array::from_fn(|_| Vec::new());
        for (idx, item) in entries.iter().enumerate() {
            let mut facts = Facts::entry(NodeKind::File, item.bytes);
            if item.has_inode && item.clone_kind != 1 && item.clone_kind != 2 {
                facts.inode = NonZeroU64::new(idx as u64 + 1).map(|i| (3, i));
            }
            let allocation = match item.clone_kind {
                1 => Some(Allocation {
                    bytes: item.bytes,
                    identity: None,
                    links: 1,
                    followed: false,
                    clone: Some(CloneInfo {
                        device: 1,
                        id: (idx as u64 % 5) + 1,
                        references: 3,
                        private_bytes: Some(0),
                        data_bytes: item.bytes,
                    }),
                }),
                2 => Some(Allocation {
                    bytes: item.bytes,
                    identity: None,
                    links: 1,
                    followed: false,
                    clone: Some(CloneInfo {
                        device: 1,
                        id: 100 + idx as u64,
                        references: 2,
                        private_bytes: Some(item.bytes / 2),
                        data_bytes: item.bytes,
                    }),
                }),
                3 if facts.inode.is_some() => Some(Allocation {
                    bytes: item.bytes,
                    identity: facts.inode.map(|(d, i)| (d, i.get())),
                    links: 2,
                    followed: false,
                    clone: None,
                }),
                _ => None,
            };
            buckets[item.dir_slot as usize]
                .push(builder.leaf(&item.name, facts, allocation));
        }
        let dirs: Vec<_> = buckets
            .into_iter()
            .enumerate()
            .map(|(slot, children)| {
                builder.directory(
                    &format!("d{slot}"),
                    Facts::directory(),
                    None,
                    children,
                )
            })
            .collect();
        builder.directory("root", Facts::directory(), None, dirs)
    });
    aggregate(&mut tree, Metric::Bytes);
    crate::classify::classify(&mut tree);
    tree.seal_cold_buffers();
    tree
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn proptest_differential_spill_matches_ram_oracle(
        entries in prop::collection::vec(gen_entry(), 1..150),
        min_spill in prop_oneof![Just(0u64), Just(512u64), Just(4096u64), Just(1_000_000u64)],
        max_write in prop_oneof![Just(0u64), Just(256u64), Just(1500u64), Just(16_384u64), Just(4 * 1024 * 1024u64)],
        spill_nodes in any::<bool>(),
    ) {
        let mut oracle = build_from_gen(SpillPolicy::Off, &entries);
        let budget = permissive_budget(min_spill, max_write, spill_nodes);
        let mut candidate = fault::with(
            fault::Plan::space(ample_space()),
            || build_from_gen(SpillPolicy::Bounded(budget.clone()), &entries),
        );

        let stats = candidate.spill_stats();
        // Hard write budget invariant.
        prop_assert!(
            stats.bytes_written <= budget.max_write_bytes,
            "wrote {} > cap {}",
            stats.bytes_written,
            budget.max_write_bytes
        );
        // Below-threshold scans write zero bytes.
        if (candidate.storage_bytes().used as u64) < budget.min_spill_bytes {
            prop_assert_eq!(stats.bytes_written, 0);
        }

        assert_trees_equal(candidate.root(), oracle.root());

        // Copy-on-write mutation via `reorder` must stay identical and write 0 extra bytes.
        let written_before = candidate.spill_stats().bytes_written;
        reorder(&mut candidate, Metric::Files);
        reorder(&mut oracle, Metric::Files);
        prop_assert_eq!(candidate.spill_stats().bytes_written, written_before);
        assert_trees_equal(candidate.root(), oracle.root());
    }
}

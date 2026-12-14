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
    let mut plan = fault::Plan::fail_open();
    plan.space = Some(ample_space());
    let failed_open = fault::with(plan, || {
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
fn directory_packed_reads_stage1_staged_leaf_chunk_without_panicking() {
    use crate::classify::{Category, Reclaim};

    // Build a tree where:
    // 1. Two parent directories pack direct leaves into chunk 0.
    // 2. A heavy sibling subtree pushes > 4 MiB of packed leaves so Stage 1
    //    spills chunk 0 (`ByteChunk::Staged`).
    // 3. Both parent directories finish via `directory_packed` on slow paths
    //    that must unpack their chunk-0 blocks:
    //    - `with_solo_leaf` includes a `BuiltKind::Leaf` in `subdirs` (the
    //      `Classified::Known` solo-file reuse path in `scan.rs`).
    //    - `with_class` carries a non-default `(category, reclaim)` class.
    // 4. Another heavy sibling subtree then pushes > 4 MiB MORE leaves to
    //    confirm Stage 1's file write cursor stayed at the end of the file.
    let build = |policy: SpillPolicy| {
        let mut tree = Tree::build_with_spill(policy, |b| {
            let make_packed = |prefix: &str, count: usize| {
                let mut facts = Vec::with_capacity(count);
                let mut names = Vec::with_capacity(count);
                for i in 0..count {
                    names
                        .push(format!("{prefix}_{i:06}_payload_file_name.bin"));
                    let mut f = Facts::entry(
                        NodeKind::File,
                        4096 * ((i as u64 % 17) + 1),
                    );
                    f.modified =
                        1_700_000_000 + i64::try_from(i).expect("fits i64");
                    facts.push(f);
                }
                let items = names.iter().zip(facts).map(|(n, f)| {
                    (n.as_str(), f, None::<&crate::sharing::Allocation>)
                });
                b.pack_leaves_sorted(items)
            };

            // Step 1: pack parent leaves into chunk 0 before Stage 1 spills it.
            let packed_solo = make_packed("solo_parent", 16);
            let packed_classed = make_packed("classed_parent", 16);

            // Step 2: push > 4 MiB of unique leaves so chunk 0 fills and Stage 1
            // transitions chunk 0 to `ByteChunk::Staged`.
            let mut filler_a = Vec::new();
            for d in 0..160 {
                let packed = make_packed(&format!("fill_a_{d:03}"), 1200);
                filler_a.push(b.directory_packed(
                    &format!("fill_a_{d:03}"),
                    Facts::directory(),
                    None,
                    packed,
                    Vec::new(),
                ));
            }
            let dir_fill_a =
                b.directory("filler_a", Facts::directory(), None, filler_a);

            // Step 3a: unpack chunk 0 via `BuiltKind::Leaf` in `subdirs`.
            let solo_leaf = b.leaf(
                "reused_known_leaf.dat",
                Facts::entry(NodeKind::File, 12_288),
                None,
            );
            let dir_solo = b.directory_packed(
                "with_solo_leaf",
                Facts::directory(),
                None,
                packed_solo,
                vec![solo_leaf],
            );

            // Step 3b: unpack chunk 0 via non-default directory class.
            let classed_facts = Facts {
                category: Category::Cache,
                reclaim: Some(Reclaim::BuildOutput),
                ..Facts::directory()
            };
            let dir_classed = b.directory_packed(
                "with_class",
                classed_facts,
                None,
                packed_classed,
                Vec::new(),
            );

            // Step 4: push > 4 MiB MORE leaves after reading staged chunk 0 to
            // ensure subsequent Stage 1 writes append cleanly at EOF.
            let mut filler_b = Vec::new();
            for d in 0..160 {
                let packed = make_packed(&format!("fill_b_{d:03}"), 1200);
                filler_b.push(b.directory_packed(
                    &format!("fill_b_{d:03}"),
                    Facts::directory(),
                    None,
                    packed,
                    Vec::new(),
                ));
            }
            let dir_fill_b =
                b.directory("filler_b", Facts::directory(), None, filler_b);

            b.directory(
                "root",
                Facts::directory(),
                None,
                vec![dir_fill_a, dir_solo, dir_classed, dir_fill_b],
            )
        });
        aggregate(&mut tree, Metric::Bytes);
        tree.seal_cold_buffers();
        tree
    };

    let oracle = build(SpillPolicy::Off);
    let budget = permissive_budget(1024, 128 * 1024 * 1024, false);
    let spilled = fault::with(fault::Plan::space(ample_space()), || {
        build(SpillPolicy::Bounded(budget))
    });

    assert!(
        spilled.spill_stats().nodes_spilled_bytes >= 4 * 1024 * 1024,
        "expected Stage 1 to spill at least one 4 MiB leaf chunk, got {:?}",
        spilled.spill_stats()
    );
    assert_trees_equal(spilled.root(), oracle.root());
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
    let wrapped_spilled =
        fault::with(fault::Plan::space(ample_space()), || {
            Tree::build_with_spill(
                SpillPolicy::Bounded(permissive_budget(
                    1024,
                    64 * 1024 * 1024,
                    true,
                )),
                |builder| {
                    let sub = builder.copy_named(tree.root(), "imported");
                    builder.directory(
                        "outer",
                        Facts::directory(),
                        None,
                        vec![sub],
                    )
                },
            )
        });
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
fn scan_options_serde_defaults_spill_to_auto() {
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
    assert_eq!(parsed.spill, SpillPolicy::Auto(SpillBudget::default()));

    for policy in [
        SpillPolicy::Off,
        SpillPolicy::Auto(SpillBudget::default()),
        SpillPolicy::Bounded(SpillBudget::default()),
    ] {
        let opts = crate::scan::ScanOptions {
            spill: policy,
            ..crate::scan::ScanOptions::default()
        };
        let json = serde_json::to_string(&opts).expect("serialize");
        let round_trip: crate::scan::ScanOptions =
            serde_json::from_str(&json).expect("deserialize");
        assert_eq!(round_trip.spill, opts.spill);
    }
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

    #[test]
    fn stateful_spill_model_with_mutations_and_faults_matches_oracle(
        entries in prop::collection::vec(gen_entry(), 1..80),
        min_spill in prop_oneof![Just(0u64), Just(512u64), Just(4096u64), Just(65_536u64)],
        max_write in prop_oneof![Just(0u64), Just(512u64), Just(4096u64), Just(65_536u64), Just(4 * 1024 * 1024u64)],
        free_gib in prop_oneof![Just(0u64), Just(3u64), Just(5u64), Just(10u64), Just(100u64)],
        min_free_percent in prop_oneof![Just(0u8), Just(5u8), Just(20u8)],
        max_free_divisor in prop_oneof![Just(0u64), Just(10u64)],
        spill_nodes in any::<bool>(),
        fail_after in prop_oneof![Just(None), Just(Some(0usize)), Just(Some(1024usize)), Just(Some(4096usize))],
        ops in prop::collection::vec(0_u8..7, 1..12),
    ) {
        let gib = 1024_u64 * 1024 * 1024;
        let space = SpaceInfo {
            total: 200 * gib,
            free: free_gib * gib,
            available: free_gib * gib,
            native: None,
        };
        let budget = SpillBudget {
            min_spill_bytes: min_spill,
            max_write_bytes: max_write,
            min_free_bytes: 4 * gib,
            min_free_percent,
            max_free_divisor,
            spill_sealed_nodes: spill_nodes,
            dir: None,
        };
        let mut plan = fault::Plan::space(space);
        plan.fail_write_after = fail_after;

        let mut oracle = build_from_gen(SpillPolicy::Off, &entries);
        let mut candidate = fault::with(plan.clone(), || {
            build_from_gen(SpillPolicy::Bounded(budget.clone()), &entries)
        });

        let stats = candidate.spill_stats();
        prop_assert!(stats.bytes_written <= budget.max_write_bytes);
        if space.available < budget.min_free_bytes {
            prop_assert_eq!(stats.bytes_written, 0);
            prop_assert_eq!(stats.spilled_bytes(), 0);
        }
        assert_trees_equal(candidate.root(), oracle.root());

        for op in ops {
            let written_before = candidate.spill_stats().bytes_written;
            match op {
                0 => {
                    reorder(&mut candidate, Metric::Files);
                    reorder(&mut oracle, Metric::Files);
                    prop_assert_eq!(
                        candidate.spill_stats().bytes_written,
                        written_before
                    );
                }
                1 => {
                    reorder(&mut candidate, Metric::Bytes);
                    reorder(&mut oracle, Metric::Bytes);
                    prop_assert_eq!(
                        candidate.spill_stats().bytes_written,
                        written_before
                    );
                }
                2 => {
                    aggregate(&mut candidate, Metric::Files);
                    aggregate(&mut oracle, Metric::Files);
                    prop_assert_eq!(
                        candidate.spill_stats().bytes_written,
                        written_before
                    );
                }
                3 => {
                    aggregate(&mut candidate, Metric::Bytes);
                    aggregate(&mut oracle, Metric::Bytes);
                    prop_assert_eq!(
                        candidate.spill_stats().bytes_written,
                        written_before
                    );
                }
                4 => {
                    crate::classify::classify(&mut candidate);
                    crate::classify::classify(&mut oracle);
                    prop_assert_eq!(
                        candidate.spill_stats().bytes_written,
                        written_before
                    );
                }
                5 => {
                    let cloned_cand = candidate.clone();
                    let cloned_ora = oracle.clone();
                    prop_assert_eq!(
                        cloned_cand.spill_stats(),
                        candidate.spill_stats()
                    );
                    assert_trees_equal(cloned_cand.root(), cloned_ora.root());
                }
                _ => {
                    fault::with(plan.clone(), || {
                        candidate.seal_cold_buffers();
                    });
                    prop_assert!(
                        candidate.spill_stats().bytes_written
                            <= budget.max_write_bytes
                    );
                }
            }
            assert_trees_equal(candidate.root(), oracle.root());
        }
    }
}

#[test]
fn repeated_reorder_toggles_on_spilled_tree_stay_bounded() {
    let mut oracle = build_rich_tree(SpillPolicy::Off, 80);
    let budget = permissive_budget(1024, 64 * 1024 * 1024, true);
    let mut tree = fault::with(fault::Plan::space(ample_space()), || {
        build_rich_tree(SpillPolicy::Bounded(budget), 80)
    });
    let initial_stats = tree.spill_stats();
    assert!(initial_stats.nodes_spilled_bytes > 0);
    assert!(
        initial_stats.sharings_spilled_bytes > 0,
        "Stage 2 must also spill sharing tables"
    );
    let initial_written = initial_stats.bytes_written;
    let initial_used = tree.storage_bytes().used;
    let initial_leaves_spilled = tree.store.leaves.spilled_bytes();

    super::spill::BUF_COW_COPIES.set(0);
    for step in 0..8 {
        let metric = if step % 2 == 0 {
            Metric::Files
        } else {
            Metric::Bytes
        };
        reorder(&mut tree, metric);
        reorder(&mut oracle, metric);
        assert_eq!(
            tree.spill_stats().bytes_written,
            initial_written,
            "reorder toggle {step} must never write extra bytes to disk"
        );
        assert_eq!(
            tree.storage_bytes().used,
            initial_used,
            "lazy reorder toggle {step} must perform zero leaf repacks and zero arena growth"
        );
        assert_eq!(
            tree.store.leaves.spilled_bytes(),
            initial_leaves_spilled,
            "spilled leaf chunks must remain untouched across reorder toggle {step}"
        );
        assert_trees_equal(tree.root(), oracle.root());
    }

    // `dirs` and `dir_sharings` each copy back to RAM at most once across all 8 toggles.
    assert!(
        super::spill::BUF_COW_COPIES.get() <= 2,
        "expected at most 2 one-time COW copies (dirs + dir_sharings), got {}",
        super::spill::BUF_COW_COPIES.get()
    );
}

#[test]
fn auto_policy_writes_zero_bytes_below_host_ram_watermark() {
    let gib = 1024_u64 * 1024 * 1024;
    let healthy = HostMemory {
        total_bytes: 32 * gib,
        available_bytes: 16 * gib,
        pressure: MemoryPressure::Normal,
    };
    let mut plan = fault::Plan::host_memory(healthy);
    plan.space = Some(ample_space());

    let oracle = build_rich_tree(SpillPolicy::Off, 80);
    super::spill::SCRATCH_FILE_OPENS.set(0);
    let tree = fault::with(plan, || {
        build_rich_tree(SpillPolicy::Auto(SpillBudget::default()), 80)
    });
    assert_eq!(
        super::spill::SCRATCH_FILE_OPENS.get(),
        0,
        "healthy Auto scan below watermark must open zero scratch files"
    );
    let stats = tree.spill_stats();
    assert_eq!(stats.bytes_written, 0);
    assert_eq!(stats.spilled_bytes(), 0);
    assert_eq!(stats.fallback, None);
    assert_trees_equal(tree.root(), oracle.root());
}

#[test]
fn auto_policy_activates_under_pressure_and_falls_back_cleanly_on_full_disk() {
    let gib = 1024_u64 * 1024 * 1024;
    let critical = HostMemory {
        total_bytes: 32 * gib,
        available_bytes: 256 * 1024 * 1024,
        pressure: MemoryPressure::Critical,
    };
    let oracle = build_rich_tree(SpillPolicy::Off, 80);

    // Under Critical pressure with ample scratch space, Auto spills cleanly
    // into a dedicated scratch directory and leaves 0 files behind on drop.
    let scratch = tempfile::tempdir().expect("scratch");
    let mut budget = permissive_budget(1024, 64 * 1024 * 1024, true);
    budget.dir = Some(scratch.path().to_path_buf());
    let mut plan = fault::Plan::host_memory(critical);
    plan.space = Some(ample_space());

    let spilled = fault::with(plan, || {
        build_rich_tree(SpillPolicy::Auto(budget.clone()), 80)
    });
    let stats = spilled.spill_stats();
    assert!(stats.bytes_written > 0);
    assert!(stats.spilled_bytes() > 0);
    assert_eq!(stats.fallback, None);
    assert_trees_equal(spilled.root(), oracle.root());
    drop(spilled);
    assert_eq!(
        std::fs::read_dir(scratch.path()).expect("read_dir").count(),
        0,
        "unlinked scratch files must leave zero files behind on drop"
    );

    // Under Critical pressure on a 0-bytes-free disk, Auto writes 0 bytes and
    // opens 0 files while staying byte-identical to the RAM oracle.
    let mut full_plan = fault::Plan::host_memory(critical);
    full_plan.space = Some(zero_space());
    super::spill::SCRATCH_FILE_OPENS.set(0);
    let full_tree = fault::with(full_plan, || {
        build_rich_tree(SpillPolicy::Auto(budget), 80)
    });
    assert_eq!(super::spill::SCRATCH_FILE_OPENS.get(), 0);
    assert_eq!(full_tree.spill_stats().bytes_written, 0);
    assert_eq!(full_tree.spill_stats().spilled_bytes(), 0);
    assert_eq!(
        full_tree.spill_stats().fallback,
        Some(SpillFallback::LowFreeSpace)
    );
    assert_trees_equal(full_tree.root(), oracle.root());
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn lazy_reorder_by_files_matches_aggregate_oracle_for_get_iter_and_rev(
        entries in prop::collection::vec(gen_entry(), 1..120),
    ) {
        fn check_node(actual: Node<'_>, expected: Node<'_>) {
            let ac = actual.children();
            let ec = expected.children();
            assert_eq!(ac.len(), ec.len());
            let a_fwd: Vec<_> = ac.iter().collect();
            let e_fwd: Vec<_> = ec.iter().collect();
            assert_eq!(a_fwd.len(), e_fwd.len());
            for (i, (a, e)) in a_fwd.iter().zip(&e_fwd).enumerate() {
                assert_eq!(a.name(), e.name());
                assert_eq!(a.bytes, e.bytes);
                assert_eq!(a.files, e.files);
                assert_eq!(a.kind, e.kind);
                let via_get = ac.get(i).expect("get in bounds");
                assert_eq!(via_get.id(), a.id());
                assert_eq!(via_get.name(), e.name());
                assert_eq!(via_get.bytes, e.bytes);
                assert_eq!(via_get.files, e.files);
                if a.is_dir() {
                    check_node(*a, *e);
                }
            }
            let a_rev: Vec<_> = ac.iter().rev().map(Node::name).collect();
            let e_rev: Vec<_> = ec.iter().rev().map(Node::name).collect();
            assert_eq!(a_rev, e_rev);
        }

        let mut by_reorder = build_from_gen(SpillPolicy::Off, &entries);
        let mut by_aggregate = build_from_gen(SpillPolicy::Off, &entries);
        reorder(&mut by_reorder, Metric::Files);
        aggregate(&mut by_aggregate, Metric::Files);

        check_node(by_reorder.root(), by_aggregate.root());
    }
}

#[test]
fn lazy_reorder_by_files_breaks_duplicate_name_ties_identically_for_get_and_iter()
 {
    // Reproduces the Windows aarch64 proptest case where sibling leaves share
    // the same `(files, name)` key but have distinct byte sizes: `get(i)`
    // (`select_nth_unstable_by`) and `iter()` (`sort_unstable_by`) must agree
    // on the exact `NodeId` and match `aggregate(_, Metric::Files)`.
    let mut entries = vec![
        GenEntry {
            name: "dup".into(),
            bytes: 100,
            dir_slot: 0,
            has_inode: false,
            clone_kind: 0,
        },
        GenEntry {
            name: "dup".into(),
            bytes: 99_075,
            dir_slot: 0,
            has_inode: false,
            clone_kind: 0,
        },
        GenEntry {
            name: "dup".into(),
            bytes: 86_484,
            dir_slot: 0,
            has_inode: false,
            clone_kind: 0,
        },
        GenEntry {
            name: "dup".into(),
            bytes: 42_000,
            dir_slot: 0,
            has_inode: false,
            clone_kind: 0,
        },
        GenEntry {
            name: "aaa".into(),
            bytes: 10,
            dir_slot: 0,
            has_inode: false,
            clone_kind: 0,
        },
        GenEntry {
            name: "zzz".into(),
            bytes: 99_999,
            dir_slot: 0,
            has_inode: false,
            clone_kind: 0,
        },
    ];
    for idx in 0..24u64 {
        entries.push(GenEntry {
            name: if idx % 3 == 0 {
                "dup".into()
            } else {
                format!("f-{idx:02}")
            },
            bytes: ((idx * 17_389) % 95_000) + 1,
            dir_slot: 0,
            has_inode: false,
            clone_kind: 0,
        });
    }
    let mut by_reorder = build_from_gen(SpillPolicy::Off, &entries);
    let mut by_aggregate = build_from_gen(SpillPolicy::Off, &entries);
    reorder(&mut by_reorder, Metric::Files);
    aggregate(&mut by_aggregate, Metric::Files);

    let r_dir = by_reorder.root().children().get(0).expect("bucket dir");
    let a_dir = by_aggregate.root().children().get(0).expect("bucket dir");
    let rc = r_dir.children();
    let ac = a_dir.children();
    let r_fwd: Vec<_> = rc.iter().collect();
    let a_fwd: Vec<_> = ac.iter().collect();
    assert_eq!(r_fwd.len(), a_fwd.len());
    for (i, (r, a)) in r_fwd.iter().zip(&a_fwd).enumerate() {
        assert_eq!(r.name(), a.name());
        assert_eq!(r.bytes, a.bytes);
        let via_get = rc.get(i).expect("get in bounds");
        assert_eq!(via_get.id(), r.id());
        assert_eq!(via_get.bytes, a.bytes);
    }
}

#[test]
fn lazy_leaf_cache_and_collect_page_avoid_repeated_sorts_and_invalidate_on_edit()
 {
    let mut tree = Tree::build(|builder| {
        let mut root_children = Vec::new();
        // Mixed root: 12 subdirectories + 40 direct files.
        for d in 0..12u32 {
            let mut sub_files = Vec::new();
            for f in 0..30u32 {
                let name = format!("leaf-{:02}.bin", 29 - f);
                sub_files.push(builder.leaf(
                    &name,
                    Facts::entry(NodeKind::File, u64::from((f + 1) * 1024)),
                    None,
                ));
            }
            let dir_name = format!("dir-{:02}", 11 - d);
            root_children.push(builder.directory(
                &dir_name,
                Facts::directory(),
                None,
                sub_files,
            ));
        }
        for f in 0..40u32 {
            let name = format!("root-file-{:02}.dat", 39 - f);
            root_children.push(builder.leaf(
                &name,
                Facts::entry(NodeKind::File, u64::from((f + 1) * 4096)),
                None,
            ));
        }
        builder.directory("root", Facts::directory(), None, root_children)
    });
    aggregate(&mut tree, Metric::Bytes);
    reorder(&mut tree, Metric::Files);

    // 1. Mixed directory: 52 calls to `get`, plus unfiltered and filtered
    //    `collect_page` calls, must perform at most ONE lazy leaf sort total.
    let expected_root: Vec<(usize, NodeId)> = tree
        .root()
        .children()
        .iter()
        .enumerate()
        .map(|(i, n)| (i, n.id()))
        .collect();
    LAZY_LEAF_SORTS.set(0);
    let rc = tree.root().children();
    for &(i, expected_id) in &expected_root {
        assert_eq!(rc.get(i).expect("root child").id(), expected_id);
    }
    assert_eq!(
        LAZY_LEAF_SORTS.get(),
        1,
        "repeated Children::get on a mixed reordered dir must sort only once"
    );

    let page_unfiltered: Vec<(usize, NodeId)> = rc
        .collect_page(10..35, None)
        .into_iter()
        .map(|(i, n)| (i, n.id()))
        .collect();
    assert_eq!(page_unfiltered, expected_root[10..35]);

    let filter_indices: Vec<usize> =
        (0..expected_root.len()).step_by(3).collect();
    let page_filtered: Vec<(usize, NodeId)> = rc
        .collect_page(2..12, Some(&filter_indices))
        .into_iter()
        .map(|(i, n)| (i, n.id()))
        .collect();
    let expected_filtered: Vec<(usize, NodeId)> = filter_indices[2..12]
        .iter()
        .map(|&i| expected_root[i])
        .collect();
    assert_eq!(page_filtered, expected_filtered);
    assert_eq!(
        LAZY_LEAF_SORTS.get(),
        1,
        "warm collect_page must reuse cached lazy leaf order without re-sorting"
    );

    // 2. Leaf-only subdirectory: cold `collect_page` + repeated `get` sorts
    //    exactly once.
    let sub = rc.get(0).expect("first child is a subdirectory");
    assert!(sub.is_dir());
    let expected_sub: Vec<(usize, NodeId)> = sub
        .children()
        .iter()
        .enumerate()
        .map(|(i, n)| (i, n.id()))
        .collect();
    LAZY_LEAF_SORTS.set(0);
    let sc = sub.children();
    let sub_page: Vec<(usize, NodeId)> = sc
        .collect_page(5..20, None)
        .into_iter()
        .map(|(i, n)| (i, n.id()))
        .collect();
    assert_eq!(sub_page, expected_sub[5..20]);
    for &(i, expected_id) in &expected_sub {
        assert_eq!(sc.get(i).expect("sub leaf").id(), expected_id);
    }
    assert_eq!(
        LAZY_LEAF_SORTS.get(),
        1,
        "leaf-only collect_page + repeated get must sort only once"
    );

    // 3. Editing a leaf invalidates the cache so subsequent lookups see the
    //    new ordering cleanly.
    {
        let mut root_mut = tree.root_mut();
        let mut sub_mut = root_mut.child_mut(0).expect("sub dir mut");
        let mut last_leaf = sub_mut
            .child_mut(expected_sub.len() - 1)
            .expect("last leaf mut");
        last_leaf.facts_mut().files = 999;
    }
    let updated_first = tree
        .root()
        .children()
        .get(0)
        .expect("sub")
        .children()
        .get(0)
        .expect("promoted leaf");
    assert_eq!(updated_first.files, 999);
}

#[test]
fn dir_sharings_sparse_set_mutates_in_place_without_quadratic_copies() {
    let mut sharings = DirSharings::Empty;
    let dir_count = 10_000;
    let r1 = SharingRef::from_raw(1);
    let r2 = SharingRef::from_raw(2);

    DIR_SHARING_SHIFTS.set(0);
    for dir_idx in 0..400u32 {
        sharings.set(dir_idx * 10, r1, dir_count);
    }
    assert_eq!(
        DIR_SHARING_SHIFTS.get(),
        0,
        "ascending sparse inserts must append with zero shifts"
    );
    // Repeated mutations on the same Ram Vec must not reallocate or copy the
    // whole buffer when capacity already suffices.
    let DirSharings::Sparse(ref buf) = sharings else {
        panic!("expected sparse DirSharings");
    };
    let initial_cap = buf.capacity();
    assert!(initial_cap >= 400);

    // Remove half in descending order (zero shifts) and verify exact contents.
    for dir_idx in (200..400u32).rev() {
        sharings.set(dir_idx * 10, SharingRef::NONE, dir_count);
    }
    for dir_idx in 0..200u32 {
        assert_eq!(sharings.get(dir_idx * 10), r1);
    }
    for dir_idx in 200..400u32 {
        assert_eq!(sharings.get(dir_idx * 10), SharingRef::NONE);
    }

    // Re-insert within existing capacity: buffer pointer must remain identical
    // (proving in-place Vec mutation rather than full-buffer cloning).
    let DirSharings::Sparse(ref buf) = sharings else {
        panic!("expected sparse DirSharings");
    };
    let ptr_before = buf.as_slice().as_ptr();
    for dir_idx in 200..300u32 {
        sharings.set(dir_idx * 10, r2, dir_count);
    }
    let DirSharings::Sparse(ref buf) = sharings else {
        panic!("expected sparse DirSharings");
    };
    assert_eq!(
        buf.as_slice().as_ptr(),
        ptr_before,
        "sparse inserts within capacity must mutate in place without cloning the buffer"
    );
    for dir_idx in 200..300u32 {
        assert_eq!(sharings.get(dir_idx * 10), r2);
    }

    // Dense promotion at >= 50% occupancy uses Buf::filled and preserves all entries.
    let small_dir_count = 1024;
    let mut promo = DirSharings::Empty;
    for dir_idx in 0..512u32 {
        promo.set(dir_idx * 2, r1, small_dir_count);
    }
    assert!(matches!(promo, DirSharings::Dense(_)));
    for dir_idx in 0..512u32 {
        assert_eq!(promo.get(dir_idx * 2), r1);
        assert_eq!(promo.get(dir_idx * 2 + 1), SharingRef::NONE);
    }
}

#[test]
fn collect_page_scaling_stays_linear_for_sorted_and_warm_lazy_mixed_dirs() {
    use super::leaves::LEAF_DECODES;

    // Mixed directory with 200 subdirectories and 1,000 direct leaves.
    let mut tree = Tree::build(|builder| {
        let mut root_children = Vec::with_capacity(1200);
        for d in 0..200u32 {
            let f = builder.leaf(
                "sub.bin",
                Facts::entry(NodeKind::File, u64::from((d + 1) * 4096)),
                None,
            );
            root_children.push(builder.directory(
                &format!("dir-{d:03}"),
                Facts::directory(),
                None,
                vec![f],
            ));
        }
        for f in 0..1000u32 {
            root_children.push(builder.leaf(
                &format!("file-{f:04}.dat"),
                Facts::entry(NodeKind::File, u64::from((f + 1) * 1024)),
                None,
            ));
        }
        builder.directory("root", Facts::directory(), None, root_children)
    });
    aggregate(&mut tree, Metric::Bytes);

    // 1. Sorted mixed directory (`ByBytes`), unfiltered page `0..k` at k = 50, 100, 200:
    //    must stay O(k), NOT O(k^2) from calling `iter().nth(i)` in a loop.
    let expected_bytes: Vec<(usize, NodeId)> = tree
        .root()
        .children()
        .iter()
        .enumerate()
        .map(|(i, n)| (i, n.id()))
        .collect();
    let rc = tree.root().children();
    for k in [50usize, 100, 200] {
        LEAF_DECODES.set(0);
        let page: Vec<(usize, NodeId)> = rc
            .collect_page(0..k, None)
            .into_iter()
            .map(|(i, n)| (i, n.id()))
            .collect();
        let decodes = LEAF_DECODES.get();
        assert_eq!(page, expected_bytes[0..k]);
        assert!(
            decodes <= (k as u64) + 2,
            "sorted mixed collect_page(0..{k}) must be linear O(k), got {decodes} leaf decodes"
        );
    }

    // 2. Sorted mixed directory at a deep page (`start = 500 >= SKIP_STRIDE`):
    //    must seek once and stream forward, not re-seek 100 times.
    LEAF_DECODES.set(0);
    let deep_page: Vec<(usize, NodeId)> = rc
        .collect_page(500..600, None)
        .into_iter()
        .map(|(i, n)| (i, n.id()))
        .collect();
    let deep_decodes = LEAF_DECODES.get();
    assert_eq!(deep_page, expected_bytes[500..600]);
    assert!(
        deep_decodes <= 3_000,
        "deep sorted collect_page(500..600) must seek once + stream forward, got {deep_decodes} decodes"
    );

    // 3. Warm lazily-reordered (`Metric::Files`) mixed directory with 100
    //    filtered indices: must never decode more than O(leaf_len) leaves
    //    (pre-fix did ~80,000+ decodes via per-index binary search `leaf_at`).
    reorder(&mut tree, Metric::Files);
    let expected_files: Vec<(usize, NodeId)> = tree
        .root()
        .children()
        .iter()
        .enumerate()
        .map(|(i, n)| (i, n.id()))
        .collect();
    let rc_files = tree.root().children();
    // Prime the lazy_leaf_cache.
    let _ = rc_files.get(0);
    let filtered: Vec<usize> = (0..expected_files.len()).step_by(10).collect();
    LAZY_LEAF_SORTS.set(0);
    LEAF_DECODES.set(0);
    let warm_filtered: Vec<(usize, NodeId)> = rc_files
        .collect_page(0..100, Some(&filtered))
        .into_iter()
        .map(|(i, n)| (i, n.id()))
        .collect();
    let warm_sorts = LAZY_LEAF_SORTS.get();
    let warm_decodes = LEAF_DECODES.get();
    let expected_filtered: Vec<(usize, NodeId)> = filtered[0..100]
        .iter()
        .map(|&i| expected_files[i])
        .collect();
    assert_eq!(warm_filtered, expected_filtered);
    assert_eq!(warm_sorts, 0, "warm filtered collect_page must not re-sort");
    assert!(
        warm_decodes <= 1_100,
        "warm filtered collect_page(100) on 1000-leaf dir must decode at most ~leaf_len leaves, got {warm_decodes}"
    );
}

#[test]
fn snapshot_round_trips_lazily_reordered_and_stage2_spilled_tree() {
    use super::snapshot::{
        SnapshotMeta, SnapshotOptions, load_snapshot, save_snapshot,
    };

    let mut oracle = build_rich_tree(SpillPolicy::Off, 50);
    let budget = permissive_budget(1024, 64 * 1024 * 1024, true);
    let mut spilled = fault::with(fault::Plan::space(ample_space()), || {
        build_rich_tree(SpillPolicy::Bounded(budget), 50)
    });
    assert!(spilled.spill_stats().spilled_bytes() > 0);

    // Lazily reorder both to Metric::Files (leaf blocks stay in Bytes order).
    reorder(&mut oracle, Metric::Files);
    reorder(&mut spilled, Metric::Files);

    let dir = tempfile::tempdir().expect("snapshot dir");
    let snap_path = dir.path().join("lazy-files.pwrdisk");
    let meta = SnapshotMeta {
        root: PathBuf::from("/fixtures/lazy"),
        path_style: crate::path_style::PathStyle::Native,
        options: SnapshotOptions {
            apparent_size: false,
            apfs_clone_metadata: true,
            follow_links: false,
            include_hidden: true,
            one_filesystem: true,
            max_depth: None,
            dedup_hardlinks: true,
            metric: Metric::Files,
        },
        scanned_at: 1_700_000_000,
        scan_elapsed_ms: Some(100),
        unreadable: 0,
    };
    save_snapshot(&spilled, &meta, &snap_path, None).expect("save snapshot");
    let loaded = load_snapshot(&snap_path).expect("load snapshot");

    // Verify full tree equality, `get`, `iter`, `rev`, `collect_page`, and
    // treemap layout on the loaded snapshot match the oracle identically.
    assert_trees_equal(loaded.tree.root(), oracle.root());
    let lc = loaded.tree.root().children();
    let oc = oracle.root().children();
    for i in 0..oc.len() {
        let l = lc.get(i).expect("loaded get");
        let o = oc.get(i).expect("oracle get");
        assert_eq!(l.name(), o.name());
        assert_eq!(l.bytes, o.bytes);
        assert_eq!(l.files, o.files);
    }
    let l_page: Vec<_> = lc
        .collect_page(0..oc.len().min(25), None)
        .into_iter()
        .map(|(i, n)| (i, n.name().to_owned(), n.bytes, n.files))
        .collect();
    let o_page: Vec<_> = oc
        .collect_page(0..oc.len().min(25), None)
        .into_iter()
        .map(|(i, n)| (i, n.name().to_owned(), n.bytes, n.files))
        .collect();
    assert_eq!(l_page, o_page);
    let l_rev: Vec<_> = lc.iter().rev().map(Node::name).collect();
    let o_rev: Vec<_> = oc.iter().rev().map(Node::name).collect();
    assert_eq!(l_rev, o_rev);
}

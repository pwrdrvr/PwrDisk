//! Round-trip, differential oracle, adversarial corruption, cache retention,
//! and macOS anonymous-slab footprint tests for unified compact snapshots.

use std::fs;
use std::io;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use proptest::prelude::*;

use super::snapshot::{
    CachePolicy, SNAPSHOT_EXTENSION, SnapshotCache, SnapshotMeta,
    SnapshotOptions, cache_dir_from, estimate_snapshot_bytes, load_snapshot,
    read_snapshot_header, save_snapshot,
};
use super::spill::{
    CONTAINER_FLAG_PERSISTENT, ContainerHeader, FIXED_HEADER_LEN, fault,
};
use super::*;
use crate::classify::{Category, Reclaim};
use crate::path_style::PathStyle;
use crate::sharing::{Allocation, CloneInfo, Estimate, Sharing};
use crate::space::{NativeSpace, SpaceInfo};
use crate::tree::{Metric, NodeKind, aggregate, reorder};
use crate::treemap::{LayoutOptions, Rect, layout};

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

fn assert_nodes_equal(actual: Node<'_>, expected: Node<'_>) {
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
        assert_nodes_equal(left, right);
    }
}

fn sample_meta(root: &str) -> SnapshotMeta {
    SnapshotMeta {
        root: PathBuf::from(root),
        path_style: PathStyle::Native,
        options: SnapshotOptions {
            apparent_size: false,
            apfs_clone_metadata: true,
            follow_links: false,
            include_hidden: true,
            one_filesystem: true,
            max_depth: Some(64),
            dedup_hardlinks: true,
            metric: Metric::Bytes,
        },
        scanned_at: 1_796_400_000,
        scan_elapsed_ms: Some(1234),
        unreadable: 3,
    }
}

/// Build a tree exercising every `Store` table, tier, and overflow map:
/// `SharedClone`, `PartialClone` (known & unknown private), `Linked`, `Full`,
/// `dir_allocs`, `SharingTable` (Simple, Compact, Full), `SHARING_ALL`,
/// overflow `CompactBytes`, negative/post-2106 `CompactTime`, `wide_leaves`
/// (> 2047 with skip checkpoints), `wide_dirs` (> 1023), `large_files`,
/// `large_dirs`, `Category`/`Reclaim` overrides, `Unread`, and UTF-8 names.
fn build_exhaustive_tree(policy: SpillPolicy) -> Tree {
    let mut tree = Tree::build_with_spill(policy, |b| {
        // 1. Wide leaf directory (> 2047 leaves, exercising wide_leaves + skip checkpoints).
        let mut wide_leaf_children = Vec::with_capacity(2100);
        for i in 0..2100_u32 {
            let mut f = Facts::entry(
                if i % 97 == 0 {
                    NodeKind::Symlink
                } else if i % 101 == 0 {
                    NodeKind::Other
                } else {
                    NodeKind::File
                },
                match i % 5 {
                    0 => 0,
                    1 => 4096,
                    2 => 16 * 4096,
                    3 => (1_u64 << 42) + u64::from(i) * 7 + 3,
                    _ => u64::from(i) * 512 + 123,
                },
            );
            f.modified = match i % 4 {
                0 => 0,
                1 => 1_700_000_000 + i64::from(i),
                2 => -86_400 * i64::from(i + 1),
                _ => i64::from(u32::MAX) + 10_000 + i64::from(i),
            };
            if i % 53 == 0 {
                f.unread = Unread::Own;
            }
            if i % 37 == 0 {
                f.category = Category::Cache;
                f.reclaim = Some(Reclaim::Regenerable);
            }
            let alloc = match i % 6 {
                0 => Some(Allocation {
                    bytes: f.bytes,
                    identity: None,
                    links: 1,
                    followed: false,
                    clone: Some(CloneInfo {
                        device: 1,
                        id: u64::from(i % 16) + 1,
                        references: 3,
                        private_bytes: Some(0),
                        data_bytes: f.bytes,
                    }),
                }),
                1 => Some(Allocation {
                    bytes: f.bytes,
                    identity: None,
                    links: 1,
                    followed: false,
                    clone: Some(CloneInfo {
                        device: 1,
                        id: 500 + u64::from(i),
                        references: 2,
                        private_bytes: if i % 12 == 1 {
                            Some(f.bytes / 2)
                        } else {
                            None
                        },
                        data_bytes: f.bytes,
                    }),
                }),
                2 => {
                    f.inode =
                        NonZeroU64::new(9000 + u64::from(i)).map(|nz| (7, nz));
                    Some(Allocation {
                        bytes: f.bytes,
                        identity: Some((7, 9000 + u64::from(i))),
                        links: 3,
                        followed: false,
                        clone: None,
                    })
                }
                3 => Some(Allocation {
                    bytes: f.bytes.saturating_add(512),
                    identity: Some((99, 777 + u64::from(i))),
                    links: 2,
                    followed: false,
                    clone: Some(CloneInfo {
                        device: 1_u64 << 40,
                        id: 9999 + u64::from(i),
                        references: 4,
                        private_bytes: Some(128),
                        data_bytes: f.bytes,
                    }),
                }),
                _ => None,
            };
            let name = if i % 3 == 0 {
                "repeated-é🦀.rs".to_owned()
            } else {
                format!("leaf-{i}-日本語.bin")
            };
            wide_leaf_children.push(b.leaf(&name, f, alloc));
        }
        let mut wide_leaf_facts = Facts::directory();
        wide_leaf_facts.category = Category::Code;
        wide_leaf_facts.modified = -123_456;
        let wide_leaf_dir = b.directory(
            "wide-leaves-🦀",
            wide_leaf_facts,
            Some(Allocation {
                bytes: 0,
                identity: None,
                links: 1,
                followed: true,
                clone: None,
            }),
            wide_leaf_children,
        );

        // 2. Wide subdirectory parent (> 1023 subdirs -> exercises wide_dirs + Dense DirSharings).
        let mut wide_subdirs = Vec::with_capacity(1050);
        for i in 0..1050_u32 {
            let mut df = Facts::directory();
            df.modified = if i % 2 == 0 {
                1_750_000_000 + i64::from(i)
            } else {
                i64::from(u32::MAX) + 500 + i64::from(i)
            };
            let child = b.leaf(
                "clone.dat",
                Facts::entry(NodeKind::File, 4096),
                Some(Allocation {
                    bytes: 4096,
                    identity: None,
                    links: 1,
                    followed: false,
                    clone: Some(CloneInfo {
                        device: 1,
                        id: 10_000 + u64::from(i % 20),
                        references: 4,
                        private_bytes: if i % 3 == 0 {
                            Some(0)
                        } else {
                            Some(1024)
                        },
                        data_bytes: 4096,
                    }),
                }),
            );
            wide_subdirs.push(b.directory(
                &format!("sub-{i}"),
                df,
                None,
                vec![child],
            ));
        }
        let wide_dirs_parent =
            b.directory("wide-dirs", Facts::directory(), None, wide_subdirs);

        // 3. Directory with extreme overflow values (`large_bytes`, `large_files`, `large_dirs`).
        let mut big_facts = Facts::directory();
        big_facts.bytes = u64::MAX - 17;
        big_facts.files = 100_000;
        big_facts.dirs = 70_000;
        big_facts.modified = -999_999_999;
        big_facts.unread = Unread::Below;
        big_facts.category = Category::VirtualMachine;
        big_facts.reclaim = Some(Reclaim::BuildOutput);
        let big_dir = b.directory("extreme-overflow", big_facts, None, vec![]);

        b.directory(
            "root",
            Facts::directory(),
            None,
            vec![wide_leaf_dir, wide_dirs_parent, big_dir],
        )
    });

    aggregate(&mut tree, Metric::Bytes);
    crate::sharing::refresh(&mut tree);
    crate::classify::classify(&mut tree);

    // Attach a `Full` tier `Sharing` on a directory so all 3 SharingTable tiers
    // are exercised (overflow estimate values force `Full`).
    tree.root_mut().set_sharing(Some(Sharing {
        files: u64::from(u32::MAX) + 5,
        bytes: (1_u64 << 55) + 7,
        private_bytes: 123,
        duplicate_bytes: 456,
        unknown_files: 1_000_000_000,
        groups_truncated: true,
        estimate: Some(Estimate {
            lower: 777,
            upper: (1_u64 << 55) + 7,
            partial: true,
        }),
    }));

    tree
}

#[test]
fn exhaustive_tree_round_trips_losslessly_from_ram_and_spilled() {
    let temp = tempfile::tempdir().expect("tempdir");
    let oracle = build_exhaustive_tree(SpillPolicy::Off);
    let meta = sample_meta("/Users/tester/workspace");

    // 1. Save from an all-in-RAM tree and reload.
    let path_ram = temp.path().join("from-ram.pwrdisk");
    let written = save_snapshot(&oracle, &meta, &path_ram, None).expect("save");
    assert!(written > FIXED_HEADER_LEN as u64);

    let header = read_snapshot_header(&path_ram).expect("read header");
    assert_eq!(header.root, meta.root);
    assert_eq!(header.path_style, meta.path_style);
    assert_eq!(header.options, meta.options);
    assert_eq!(header.scanned_at, meta.scanned_at);
    assert_eq!(header.scan_elapsed_ms, meta.scan_elapsed_ms);
    assert_eq!(header.unreadable, meta.unreadable);
    assert_eq!(header.total_bytes, oracle.root().bytes);
    assert_eq!(header.total_files, oracle.root().files);
    assert_eq!(header.total_dirs, u64::from(oracle.root().dirs));

    let loaded = load_snapshot(&path_ram).expect("load");
    assert_eq!(loaded.header, header);
    assert_nodes_equal(loaded.tree.root(), oracle.root());
    assert!(
        loaded.tree.spill_stats().spilled_bytes() > 0,
        "loaded snapshot must back bulk buffers with read-only mmap"
    );

    // 2. Verify treemap layout, O(1) clone, and copy-on-write reorder parity.
    let area = Rect::new(0.0, 0.0, 1280.0, 720.0);
    let opts = LayoutOptions::default();
    let loaded_tiles =
        layout(loaded.tree.root(), &[], area, Metric::Bytes, &opts);
    let oracle_tiles = layout(oracle.root(), &[], area, Metric::Bytes, &opts);
    assert_eq!(loaded_tiles.len(), oracle_tiles.len());
    for (left, right) in loaded_tiles.iter().zip(&oracle_tiles) {
        assert_eq!(left.crumbs(), right.crumbs());
        assert_eq!(left.rect, right.rect);
        assert_eq!(left.depth, right.depth);
    }
    let mut cloned = loaded.tree.clone();
    let mut oracle_files = oracle.clone();
    reorder(&mut cloned, Metric::Files);
    reorder(&mut oracle_files, Metric::Files);
    assert_nodes_equal(cloned.root(), oracle_files.root());
    // Original loaded tree remains in Bytes order (copy-on-write on `cloned`).
    assert_nodes_equal(loaded.tree.root(), oracle.root());

    // 3. Save from a Stage 1 + Stage 2 spilled tree and reload.
    let budget = SpillBudget {
        min_spill_bytes: 1024,
        max_write_bytes: 64 * 1024 * 1024,
        min_free_bytes: 0,
        min_free_percent: 0,
        max_free_divisor: 0,
        spill_sealed_nodes: true,
        dir: None,
    };
    let mut spilled = fault::with(fault::Plan::space(ample_space()), || {
        let mut t = build_exhaustive_tree(SpillPolicy::Bounded(budget));
        t.seal_cold_buffers();
        t
    });
    assert!(spilled.spill_stats().spilled_bytes() > 0);
    let path_spilled = temp.path().join("from-spilled.pwrdisk");
    save_snapshot(&spilled, &meta, &path_spilled, None).expect("save spilled");
    let loaded_spilled = load_snapshot(&path_spilled).expect("load spilled");
    assert_nodes_equal(loaded_spilled.tree.root(), oracle.root());
    // Ensure mutating a loaded snapshot does not mutate the original mapping.
    reorder(&mut spilled, Metric::Files);
    assert_nodes_equal(loaded_spilled.tree.root(), oracle.root());
}

#[test]
fn solo_leaf_root_and_custom_order_round_trip() {
    let temp = tempfile::tempdir().expect("tempdir");

    // 1. Solo file-root tree with inode + allocation.
    let mut leaf_facts = Facts::entry(NodeKind::File, 12_345);
    leaf_facts.inode = NonZeroU64::new(42).map(|nz| (3, nz));
    leaf_facts.modified = -10;
    let solo = Tree::build(|b| {
        b.leaf(
            "single.bin",
            leaf_facts,
            Some(Allocation {
                bytes: 12_345,
                identity: Some((3, 42)),
                links: 2,
                followed: false,
                clone: None,
            }),
        )
    });
    let path = temp.path().join("solo.pwrdisk");
    let meta = sample_meta("/tmp/single.bin");
    save_snapshot(&solo, &meta, &path, None).expect("save solo");
    let loaded = load_snapshot(&path).expect("load solo");
    assert_nodes_equal(loaded.tree.root(), solo.root());

    // 2. Unaggregated tree with interleaved custom_order (dir, file, dir, file).
    let custom = Tree::build(|b| {
        let d1 = b.directory("d1", Facts::directory(), None, vec![]);
        let f1 = b.leaf("f1", Facts::entry(NodeKind::File, 10), None);
        let d2 = b.directory("d2", Facts::directory(), None, vec![]);
        let f2 = b.leaf("f2", Facts::entry(NodeKind::File, 20), None);
        b.directory("root", Facts::directory(), None, vec![d1, f1, d2, f2])
    });
    let path2 = temp.path().join("custom.pwrdisk");
    save_snapshot(&custom, &meta, &path2, None).expect("save custom");
    let loaded2 = load_snapshot(&path2).expect("load custom");
    assert_nodes_equal(loaded2.tree.root(), custom.root());
}

/// Recompute `meta_crc32`, `payload_crc32`, and `header_crc32` on a raw
/// snapshot byte buffer so adversarial tests bypass checksums and directly
/// exercise structural load-time validation!
fn forge_checksums(buf: &mut [u8]) {
    assert!(buf.len() >= FIXED_HEADER_LEN);
    let file_len = buf.len() as u64;
    buf[24..32].copy_from_slice(&file_len.to_le_bytes());
    let meta_off = u64::from_le_bytes(buf[32..40].try_into().unwrap()) as usize;
    let meta_len = u64::from_le_bytes(buf[40..48].try_into().unwrap()) as usize;
    let meta_crc = if meta_off + meta_len <= buf.len() {
        crc32fast::hash(&buf[meta_off..meta_off + meta_len])
    } else {
        0
    };
    let payload_crc = crc32fast::hash(&buf[FIXED_HEADER_LEN..]);
    buf[80..84].copy_from_slice(&payload_crc.to_le_bytes());
    buf[84..88].copy_from_slice(&meta_crc.to_le_bytes());
    let mut header_hasher = crc32fast::Hasher::new();
    header_hasher.update(&buf[0..20]);
    header_hasher.update(&[0_u8; 4]);
    header_hasher.update(&buf[24..FIXED_HEADER_LEN]);
    let header_crc = header_hasher.finalize();
    buf[20..24].copy_from_slice(&header_crc.to_le_bytes());
}

fn load_bytes(
    dir: &Path,
    name: &str,
    bytes: &[u8],
) -> io::Result<super::snapshot::LoadedSnapshot> {
    let path = dir.join(name);
    fs::write(&path, bytes)?;
    load_snapshot(&path)
}

#[test]
fn truncated_and_checksum_corrupted_files_return_clean_io_error() {
    type Mutator = fn(&mut [u8]);
    let temp = tempfile::tempdir().expect("tempdir");
    let tree = build_exhaustive_tree(SpillPolicy::Off);
    let meta = sample_meta("/root");
    let valid_path = temp.path().join("valid.pwrdisk");
    save_snapshot(&tree, &meta, &valid_path, None).expect("save");
    let valid = fs::read(&valid_path).expect("read");

    // Truncations at critical offsets.
    for cut in [
        0usize,
        1,
        7,
        8,
        50,
        FIXED_HEADER_LEN - 1,
        FIXED_HEADER_LEN,
        FIXED_HEADER_LEN + 10,
        valid.len() / 2,
        valid.len() - 1,
    ] {
        let err = load_bytes(temp.path(), "trunc.pwrdisk", &valid[..cut])
            .expect_err(&format!("expected error for cut={cut}"));
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // Single-byte flip in header, metadata, bulk payload, and section table.
    for pos in [
        0usize,
        8,
        12,
        13,
        24,
        FIXED_HEADER_LEN + 2,
        valid.len() / 2,
        valid.len() - 4,
    ] {
        let mut bad = valid.clone();
        bad[pos] ^= 0x55;
        let err = load_bytes(temp.path(), "flip.pwrdisk", &bad)
            .expect_err(&format!("expected error for flip at {pos}"));
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // Wrong version, endianness, flags, and ABI sizes even with forged CRCs.
    let cases: [(&str, Mutator); 5] = [
        ("bad-version", |b| {
            b[8..12].copy_from_slice(&99_u32.to_le_bytes());
        }),
        ("bad-endian", |b| {
            b[12] ^= 1;
        }),
        ("ephemeral-flag", |b| {
            b[13] = 0;
        }),
        ("unknown-flag", |b| {
            b[13] = CONTAINER_FLAG_PERSISTENT | 0x80;
        }),
        ("bad-dir-slot-size", |b| {
            b[14] = 32;
        }),
    ];
    for (label, mutate) in cases {
        let mut bad = valid.clone();
        mutate(&mut bad);
        forge_checksums(&mut bad);
        let err = load_bytes(temp.path(), &format!("{label}.pwrdisk"), &bad)
            .expect_err(label);
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}

#[test]
fn forged_crc_structural_corruption_is_rejected_without_ub_or_panic() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut tree = Tree::build(|b| {
        let f1 = b.leaf("alpha.txt", Facts::entry(NodeKind::File, 4096), None);
        let f2 = b.leaf("alpha.txt", Facts::entry(NodeKind::File, 8192), None);
        let sub = b.directory(
            "unique-dir-name",
            Facts::directory(),
            None,
            vec![f1, f2],
        );
        b.directory("root", Facts::directory(), None, vec![sub])
    });
    aggregate(&mut tree, Metric::Bytes);

    let meta = sample_meta("/root");
    let valid_path = temp.path().join("base.pwrdisk");
    save_snapshot(&tree, &meta, &valid_path, None).expect("save");
    let valid = fs::read(&valid_path).expect("read");
    let hdr = ContainerHeader::decode(&valid).expect("header");
    let sec_off = hdr.sections_offset as usize;
    let sec_len = hdr.sections_len as usize;
    let sections =
        super::spill::SectionTable::decode(&valid[sec_off..sec_off + sec_len])
            .expect("sections");

    // 1. Corrupt UTF-8 inside `dir_inline_strings` chunk with forged CRCs.
    assert!(!sections.inline_str_chunks.is_empty());
    {
        let mut bad = valid.clone();
        let off = sections.inline_str_chunks[0].offset as usize;
        bad[off] = 0xFF;
        bad[off + 1] = 0xFE;
        forge_checksums(&mut bad);
        let err = load_bytes(temp.path(), "bad-utf8-inline.pwrdisk", &bad)
            .expect_err("invalid UTF-8 in dir_inline must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // 2. Corrupt UTF-8 inside `dict_strings` chunk with forged CRCs.
    assert!(!sections.dict_str_chunks.is_empty());
    {
        let mut bad = valid.clone();
        let off = sections.dict_str_chunks[0].offset as usize;
        bad[off] = 0xFF;
        forge_checksums(&mut bad);
        let err = load_bytes(temp.path(), "bad-utf8-dict.pwrdisk", &bad)
            .expect_err("invalid UTF-8 in dict_strings must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // 3. Corrupt `DirSlot` bytes to overflow index out of bounds (tag 0b11, payload 999).
    {
        let mut bad = valid.clone();
        let dir0 = sections.dirs.offset as usize;
        // `DirSlot` layout: name (0..4), bytes (4..8).
        let bogus_bytes = (3_u32 << 30) | 0x3E7;
        bad[dir0 + 4..dir0 + 8].copy_from_slice(&bogus_bytes.to_le_bytes());
        forge_checksums(&mut bad);
        let err = load_bytes(temp.path(), "bad-compact-bytes.pwrdisk", &bad)
            .expect_err("out-of-bounds CompactBytes overflow must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // 4. Introduce a cycle in `DirSlot`: make dir 1 point back to dir 0 (`first_dir=0, dir_len=1`).
    {
        let mut bad = valid.clone();
        let dir1 = sections.dirs.offset as usize + size_of::<DirSlot>();
        // `first_dir` at bytes 16..20, `meta` at 24..28 (low 10 bits = dir_len).
        bad[dir1 + 16..dir1 + 20].copy_from_slice(&0_u32.to_le_bytes());
        let mut meta_word =
            u32::from_le_bytes(bad[dir1 + 24..dir1 + 28].try_into().unwrap());
        meta_word = (meta_word & !0x3FF) | 1;
        bad[dir1 + 24..dir1 + 28].copy_from_slice(&meta_word.to_le_bytes());
        forge_checksums(&mut bad);
        let err = load_bytes(temp.path(), "cycle.pwrdisk", &bad)
            .expect_err("cyclic directory graph must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // 5. Corrupt `DirSlot::leaf_loc` on dir 1 to point out of bounds.
    {
        let mut bad = valid.clone();
        let dir1 = sections.dirs.offset as usize + size_of::<DirSlot>();
        // `leaf_loc` at bytes 20..24.
        bad[dir1 + 20..dir1 + 24]
            .copy_from_slice(&(0x7FFF_FFFF_u32).to_le_bytes());
        forge_checksums(&mut bad);
        let err = load_bytes(temp.path(), "bad-leaf-loc.pwrdisk", &bad)
            .expect_err("out-of-bounds leaf_loc must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // 6. Corrupt `DirSlot::modified` to `CompactTime::OVERFLOW` with no `large_modified` entry.
    {
        let mut bad = valid.clone();
        let dir0 = sections.dirs.offset as usize;
        // `modified` at bytes 12..16.
        bad[dir0 + 12..dir0 + 16].copy_from_slice(&u32::MAX.to_le_bytes());
        forge_checksums(&mut bad);
        let err = load_bytes(temp.path(), "bad-modified.pwrdisk", &bad)
            .expect_err("missing large_modified must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // 7. Corrupt packed leaf block bytes with forged CRCs.
    assert!(!sections.leaves_chunks.is_empty());
    {
        let mut bad = valid;
        let off = sections.leaves_chunks[0].offset as usize;
        let len = sections.leaves_chunks[0].len as usize;
        for b in &mut bad[off..off + len] {
            *b = 0xFF;
        }
        forge_checksums(&mut bad);
        let err = load_bytes(temp.path(), "bad-leaf-block.pwrdisk", &bad)
            .expect_err("corrupted packed leaf block must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn random_trees_round_trip_losslessly(
        dirs in prop::collection::vec(
            (
                "[a-zA-Z0-9._é🦀]{1,18}",
                prop::collection::vec(
                    (
                        "[a-zA-Z0-9._é🦀]{1,18}",
                        prop_oneof![
                            Just(0_u64),
                            Just(4096_u64),
                            (1_u64..1000).prop_map(|n| n * 4096),
                            any::<u64>(),
                        ],
                        prop_oneof![
                            Just(0_i64),
                            1_600_000_000_i64..1_800_000_000,
                            any::<i64>(),
                        ],
                        prop::bool::ANY,
                        prop::bool::ANY,
                    ),
                    0..12,
                ),
            ),
            1..20,
        ),
        metric_files in prop::bool::ANY,
        posix_style in prop::bool::ANY,
    ) {
        let mut tree = Tree::build(|b| {
            let mut subdirs = Vec::with_capacity(dirs.len());
            for (d_idx, (dname, files)) in dirs.iter().enumerate() {
                let mut children = Vec::with_capacity(files.len());
                for (f_idx, (fname, size, mtime, is_clone, has_inode)) in
                    files.iter().enumerate()
                {
                    let mut facts = Facts::entry(NodeKind::File, *size);
                    facts.modified = *mtime;
                    let alloc = if *is_clone && !*has_inode {
                        Some(Allocation {
                            bytes: *size,
                            identity: None,
                            links: 1,
                            followed: false,
                            clone: Some(CloneInfo {
                                device: 1,
                                id: ((d_idx * 31 + f_idx) as u64 % 5) + 1,
                                references: 3,
                                private_bytes: Some(0),
                                data_bytes: *size,
                            }),
                        })
                    } else if *has_inode {
                        let ino = (d_idx as u64 * 100 + f_idx as u64) + 1;
                        facts.inode = NonZeroU64::new(ino).map(|nz| (2, nz));
                        Some(Allocation {
                            bytes: *size,
                            identity: Some((2, ino)),
                            links: 2,
                            followed: false,
                            clone: None,
                        })
                    } else {
                        None
                    };
                    children.push(b.leaf(fname, facts, alloc));
                }
                subdirs.push(b.directory(dname, Facts::directory(), None, children));
            }
            b.directory("root", Facts::directory(), None, subdirs)
        });
        let metric = if metric_files { Metric::Files } else { Metric::Bytes };
        aggregate(&mut tree, metric);
        crate::sharing::refresh(&mut tree);
        let style = if posix_style { PathStyle::Posix } else { PathStyle::Native };
        crate::classify::classify(&mut tree);

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("prop.pwrdisk");
        let mut meta = sample_meta("/root");
        meta.path_style = style;
        meta.options.metric = metric;

        save_snapshot(&tree, &meta, &path, None).expect("save");
        let loaded = load_snapshot(&path).expect("load");
        prop_assert_eq!(loaded.header.path_style, style);
        prop_assert_eq!(loaded.header.options.metric, metric);
        assert_nodes_equal(loaded.tree.root(), tree.root());
    }

    #[test]
    fn fuzzed_snapshot_bytes_never_panic(
        mutations in prop::collection::vec((0_usize..1000, any::<u8>()), 1..24),
        forge in prop::bool::ANY,
        truncate_pct in 0_usize..=100,
    ) {
        let mut tree = Tree::build(|b| {
            let f = b.leaf("file.txt", Facts::entry(NodeKind::File, 4096), None);
            b.directory("root", Facts::directory(), None, vec![f])
        });
        aggregate(&mut tree, Metric::Bytes);
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("base.pwrdisk");
        save_snapshot(&tree, &sample_meta("/root"), &path, None).expect("save");
        let mut bytes = fs::read(&path).expect("read");
        let cut = bytes.len() * truncate_pct / 100;
        bytes.truncate(cut);
        for (pos, val) in mutations {
            if !bytes.is_empty() {
                let idx = pos % bytes.len();
                bytes[idx] = val;
            }
        }
        if forge && bytes.len() >= FIXED_HEADER_LEN {
            forge_checksums(&mut bytes);
        }
        let fuzzed = temp.path().join("fuzzed.pwrdisk");
        fs::write(&fuzzed, &bytes).expect("write");
        // Must either load a valid traversable tree or return a clean Err.
        if let Ok(loaded) = load_snapshot(&fuzzed) {
            let _ = loaded.tree.root().name();
            for child in loaded.tree.root().children() {
                let _ = child.name();
                let _ = child.bytes;
            }
        }
        let _ = read_snapshot_header(&fuzzed);
    }
}

#[test]
fn cache_dir_paths_match_platform_conventions() {
    let dir = cache_dir_from(
        Some(PathBuf::from("/Users/alice")),
        Some(PathBuf::from("/custom/xdg")),
        Some(PathBuf::from("C:\\Users\\alice\\AppData\\Local")),
    )
    .expect("cache dir");
    if cfg!(target_os = "macos") {
        assert_eq!(
            dir,
            PathBuf::from(
                "/Users/alice/Library/Caches/com.pwrdrvr.pwrdisk/snapshots"
            )
        );
    } else if cfg!(windows) {
        assert_eq!(
            dir,
            PathBuf::from(
                "C:\\Users\\alice\\AppData\\Local\\PwrDisk\\Cache\\snapshots"
            )
        );
    } else {
        assert_eq!(dir, PathBuf::from("/custom/xdg/pwrdisk/snapshots"));
        let fallback = cache_dir_from(
            Some(PathBuf::from("/home/alice")),
            Some(PathBuf::from("relative/ignored")),
            None,
        )
        .expect("fallback");
        assert_eq!(
            fallback,
            PathBuf::from("/home/alice/.cache/pwrdisk/snapshots")
        );
    }
}

#[test]
fn snapshot_cache_enforces_permissions_free_space_retention_and_clear() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cache_dir = temp.path().join("snapshots");
    let cache = SnapshotCache::new(cache_dir.clone());

    let mut tree = Tree::build(|b| {
        let f = b.leaf("a.bin", Facts::entry(NodeKind::File, 4096), None);
        b.directory("root", Facts::directory(), None, vec![f])
    });
    aggregate(&mut tree, Metric::Bytes);

    let policy = CachePolicy {
        max_total_bytes: 16 * 1024 * 1024,
        max_snapshots: 2,
        max_age_secs: 3600,
        budget: SpillBudget {
            min_spill_bytes: 0,
            max_write_bytes: 16 * 1024 * 1024,
            min_free_bytes: 4 * 1024 * 1024 * 1024,
            min_free_percent: 5,
            max_free_divisor: 10,
            spill_sealed_nodes: true,
            dir: None,
        },
    };

    // 1. Full disk (zero bytes free): refuses without creating cache_dir or any file!
    let err = fault::with(fault::Plan::space(zero_space()), || {
        cache.save_for_root(
            &tree,
            &sample_meta("/root-a"),
            &policy,
            1_796_400_100,
        )
    })
    .expect_err("zero free space must refuse snapshot write");
    assert_eq!(err.kind(), io::ErrorKind::StorageFull);
    assert!(
        !cache_dir.exists(),
        "full disk must not create cache directory or files"
    );

    // 2. macOS Finder purgeable-aware capacity allows save when raw < 5% but
    //    Finder reclaimable available is above floor.
    let gib = 1024_u64 * 1024 * 1024;
    let purgeable_ok = SpaceInfo {
        total: 1000 * gib,
        free: 20 * gib,
        available: 20 * gib,
        native: Some(NativeSpace {
            used: None,
            available: Some(120 * gib),
        }),
    };
    let mut meta_a = sample_meta("/root-a");
    meta_a.scanned_at = 1_000;
    let saved_a = fault::with(fault::Plan::space(purgeable_ok), || {
        cache.save_for_root(&tree, &meta_a, &policy, 1_100)
    })
    .expect("purgeable-aware headroom allows save");
    assert_eq!(
        saved_a.extension().and_then(|e| e.to_str()),
        Some(SNAPSHOT_EXTENSION)
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let dir_mode = fs::metadata(&cache_dir).unwrap().permissions().mode();
        assert_eq!(dir_mode & 0o777, 0o700, "cache dir must be 0700");
        let file_mode = fs::metadata(&saved_a).unwrap().permissions().mode();
        assert_eq!(file_mode & 0o777, 0o600, "snapshot file must be 0600");
    }

    // 3. Retention cap `max_snapshots = 2` evicts oldest when 3rd root is saved.
    let mut meta_b = sample_meta("/root-b");
    meta_b.scanned_at = 2_000;
    let mut meta_c = sample_meta("/root-c");
    meta_c.scanned_at = 3_000;
    fault::with(fault::Plan::space(ample_space()), || {
        cache
            .save_for_root(&tree, &meta_b, &policy, 2_100)
            .expect("save b");
        cache
            .save_for_root(&tree, &meta_c, &policy, 3_100)
            .expect("save c");
    });
    let listed = cache.list();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].header.root, PathBuf::from("/root-c"));
    assert_eq!(listed[1].header.root, PathBuf::from("/root-b"));
    assert!(!saved_a.exists(), "oldest root-a should have been evicted");

    // 4. Expiration check on `find_for_root`.
    assert!(
        cache
            .find_for_root(Path::new("/root-c"), PathStyle::Native, 3_500, 3600)
            .is_some()
    );
    assert!(
        cache
            .find_for_root(
                Path::new("/root-c"),
                PathStyle::Native,
                10_000,
                3600
            )
            .is_none(),
        "expired snapshot must not be returned"
    );

    // 5. `clear()` removes only snapshots and temp files, preserving unrelated files.
    let unrelated = cache_dir.join("keep-me.txt");
    fs::write(&unrelated, "hello").expect("write unrelated");
    let (count, bytes) = cache.summary();
    assert_eq!(count, 2);
    assert!(bytes > 0);
    let cleared = cache.clear().expect("clear");
    assert_eq!(cleared.removed_files, 2);
    assert_eq!(cleared.removed_bytes, bytes);
    assert_eq!(cache.summary(), (0, 0));
    assert!(unrelated.exists(), "unrelated files must not be deleted");
    assert!(estimate_snapshot_bytes(&tree, &meta_c) > 0);
}

#[cfg(unix)]
#[test]
fn save_snapshot_preserves_existing_parent_dir_permissions() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let shared_dir = temp.path().join("shared");
    fs::create_dir(&shared_dir).expect("create dir");
    fs::set_permissions(&shared_dir, fs::Permissions::from_mode(0o755))
        .expect("chmod 0755");

    let tree = build_exhaustive_tree(SpillPolicy::Off);
    let meta = sample_meta("/root");
    let dest = shared_dir.join("export.pwrdisk");
    save_snapshot(&tree, &meta, &dest, None).expect("save snapshot");

    let dir_mode = fs::metadata(&shared_dir).unwrap().permissions().mode();
    assert_eq!(
        dir_mode & 0o777,
        0o755,
        "save_snapshot must not chmod arbitrary user-chosen parent directories"
    );
    let file_mode = fs::metadata(&dest).unwrap().permissions().mode();
    assert_eq!(file_mode & 0o777, 0o600, "snapshot file itself stays 0600");
}

#[test]
fn prune_for_incoming_preserves_active_temp_files_and_cleans_stale_ones() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cache_dir = temp.path().join("cache");
    fs::create_dir_all(&cache_dir).expect("create cache dir");
    let cache = SnapshotCache::new(cache_dir.clone());
    let tree = build_exhaustive_tree(SpillPolicy::Off);

    let now_time = std::time::SystemTime::now();
    let now_unix = i64::try_from(
        now_time
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after epoch")
            .as_secs(),
    )
    .expect("fits i64");

    // Active temp file written just now by a concurrent save.
    let active_tmp = cache_dir.join(".writing-active.tmp");
    fs::write(&active_tmp, b"in-flight").expect("write active tmp");

    // Stale temp file left behind by a crash 2 hours ago.
    let stale_tmp = cache_dir.join(".writing-crashed.tmp");
    let stale_file = fs::File::create(&stale_tmp).expect("create stale tmp");
    let two_hours_ago = now_time
        .checked_sub(std::time::Duration::from_hours(2))
        .expect("subtract 2h");
    stale_file.set_modified(two_hours_ago).expect("set mtime");
    drop(stale_file);

    let mut meta = sample_meta("/root-concurrent");
    meta.scanned_at = now_unix;
    let policy = CachePolicy::default();
    fault::with(fault::Plan::space(ample_space()), || {
        cache
            .save_for_root(&tree, &meta, &policy, now_unix)
            .expect("save root");
    });

    assert!(
        active_tmp.exists(),
        "prune_for_incoming must not unlink active .writing-*.tmp files"
    );
    assert!(
        !stale_tmp.exists(),
        "prune_for_incoming should still clean stale crashed .writing-*.tmp files"
    );
    assert!(
        cache
            .invalidate_root(Path::new("/root-concurrent"), PathStyle::Native)
            .expect("invalidate existing"),
        "invalidate_root must remove the cached snapshot for that root"
    );
    assert!(
        !cache
            .invalidate_root(Path::new("/root-concurrent"), PathStyle::Native)
            .expect("invalidate missing"),
        "second invalidate_root is a clean no-op"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn macos_anon_slabs_and_buf_release_phys_footprint_without_malloc_env() {
    use super::compact::{ChunkedBytes, ChunkedStrings};
    use super::spill::Buf;

    #[allow(
        unsafe_code,
        reason = "proc_pid_rusage reads this process's phys_footprint"
    )]
    fn phys_footprint_bytes() -> u64 {
        let mut info = std::mem::MaybeUninit::<libc::rusage_info_v4>::zeroed();
        let rc = unsafe {
            libc::proc_pid_rusage(
                libc::getpid(),
                libc::RUSAGE_INFO_V4,
                info.as_mut_ptr().cast(),
            )
        };
        assert_eq!(rc, 0, "proc_pid_rusage failed");
        unsafe { info.assume_init().ri_phys_footprint }
    }

    let before = phys_footprint_bytes();

    // Allocate > 48 MiB across 4 MiB ChunkedBytes slabs, 4 MiB ChunkedStrings
    // slabs, and a > 16 MiB Buf<u32> (all bypassing MallocLargeCache).
    let mut leaves = ChunkedBytes::default();
    let block = vec![0xAB_u8; 64 * 1024];
    for _ in 0..512 {
        // ~32 MiB across 8+ 4 MiB slabs.
        let _ = leaves.push(&block);
    }
    let mut strings = ChunkedStrings::default();
    let long_name = "x".repeat(4000);
    for _ in 0..3200 {
        // ~12.8 MiB across 3+ 4 MiB slabs.
        let _ = strings.push(&long_name);
    }
    let mut big_buf: Buf<u32> = Buf::default();
    big_buf.reserve_quarter(4 * 1024 * 1024); // 16 MiB AnonVec<u32>
    for i in 0..(4 * 1024 * 1024_u32) {
        big_buf.push(i);
    }

    let peak = phys_footprint_bytes();
    assert!(
        peak > before + 40 * 1024 * 1024,
        "expected footprint to rise by >40 MiB (before={before}, peak={peak})"
    );

    drop(leaves);
    drop(strings);
    drop(big_buf);

    let after = phys_footprint_bytes();
    let reclaimed = peak.saturating_sub(after);
    assert!(
        reclaimed >= 40 * 1024 * 1024,
        "expected immediate phys_footprint drop >= 40 MiB without MallocLargeCache=0 \
         (before={before}, peak={peak}, after={after}, reclaimed={reclaimed})"
    );
}

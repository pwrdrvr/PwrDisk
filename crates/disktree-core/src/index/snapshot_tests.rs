//! Round-trip, differential oracle, adversarial corruption, cache retention,
//! and macOS anonymous-slab footprint tests for unified compact snapshots.

use std::fs;
use std::io;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use proptest::prelude::*;

use super::snapshot::{
    CachePolicy, SNAPSHOT_EXTENSION, SnapshotCache, SnapshotMeta,
    SnapshotOptions, cache_dir_from, cache_file_name, estimate_snapshot_bytes,
    load_snapshot, read_snapshot_header, save_snapshot,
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
    let meta_off = u64::from_le_bytes(buf[32..40].try_into().unwrap());
    let meta_len = u64::from_le_bytes(buf[40..48].try_into().unwrap());
    let meta_crc = usize::try_from(meta_off)
        .ok()
        .zip(usize::try_from(meta_len).ok())
        .and_then(|(off, len)| {
            off.checked_add(len).and_then(|end| buf.get(off..end))
        })
        .map_or(0, crc32fast::hash);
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

fn assert_fuzzed_snapshot_bytes_never_panic(
    mutations: &[(usize, u8)],
    forge: bool,
    truncate_pct: usize,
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
    for &(pos, val) in mutations {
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

#[test]
fn fuzzed_snapshot_overflowing_meta_span_never_panics() {
    // Regression input from `fuzzed_snapshot_bytes_never_panic`: high bytes of
    // `meta_offset` (byte 39) and `meta_len` (byte 47) sum past `usize::MAX`.
    assert_fuzzed_snapshot_bytes_never_panic(&[(39, 55), (47, 201)], true, 1);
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
        assert_fuzzed_snapshot_bytes_never_panic(&mutations, forge, truncate_pct);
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

// ── Model-based bug hunt & counted-work scaling audit tests ────────────────

#[test]
fn cache_path_normalization_matches_path_style_same() {
    let equivalents = [
        ("/tmp/pwrdisk-proj", "/tmp/pwrdisk-proj/"),
        ("/tmp/pwrdisk-proj", "/tmp//pwrdisk-proj/."),
        ("/tmp/pwrdisk-proj/", "/tmp/./pwrdisk-proj//"),
        ("/", "///"),
    ];
    for (left, right) in equivalents {
        let lp = Path::new(left);
        let rp = Path::new(right);
        assert!(
            PathStyle::Native.same(lp, rp),
            "expected PathStyle::Native.same({left:?}, {right:?})"
        );
        assert_eq!(
            cache_file_name(lp, PathStyle::Native),
            cache_file_name(rp, PathStyle::Native),
            "cache_file_name must agree with PathStyle::Native.same for {left:?} vs {right:?}"
        );
    }

    // End-to-end cache lookup & invalidation across trailing-slash spelling.
    let temp = tempfile::tempdir().expect("tempdir");
    let cache = SnapshotCache::new(temp.path().join("cache"));
    let mut tree = Tree::build(|b| {
        let f = b.leaf("a.bin", Facts::entry(NodeKind::File, 4096), None);
        b.directory("root", Facts::directory(), None, vec![f])
    });
    aggregate(&mut tree, Metric::Bytes);

    let meta = sample_meta("/tmp/pwrdisk-proj/");
    let policy = CachePolicy::default();
    fault::with(fault::Plan::space(ample_space()), || {
        cache
            .save_for_root(&tree, &meta, &policy, meta.scanned_at + 10)
            .expect("save with trailing slash");
    });

    assert!(
        cache
            .find_for_root(
                Path::new("/tmp/pwrdisk-proj"),
                PathStyle::Native,
                meta.scanned_at + 20,
                3600,
            )
            .is_some(),
        "find_for_root without trailing slash must find snapshot cached with trailing slash"
    );
    assert!(
        cache
            .invalidate_root(Path::new("/tmp/pwrdisk-proj"), PathStyle::Native)
            .expect("invalidate"),
        "invalidate_root without trailing slash must remove snapshot cached with trailing slash"
    );
    assert_eq!(cache.summary(), (0, 0));
}

#[test]
fn forged_snapshot_validation_rejects_broken_invariants() {
    use super::leaves::{
        BLOCK_HAS_CLASS_OVERRIDE, BLOCK_HAS_EXTRA, BLOCK_HAS_INODES,
        BLOCK_HAS_LEAF_SHARING, BLOCK_HAS_UNREAD, EncodedName, ExtraBounds,
        LeafCursor, LeafRecord, ParentClass, encode_block, validate_block,
    };

    let temp = tempfile::tempdir().expect("tempdir");

    // 1. Forged leaf block omitting required header summary flags must fail
    //    `validate_block`.
    {
        let mut f_inode = Facts::entry(NodeKind::File, 4096);
        f_inode.inode = NonZeroU64::new(42).map(|nz| (1, nz));
        let mut f_cls = Facts::entry(NodeKind::File, 4096);
        f_cls.category = Category::Cache;
        let mut f_unread = Facts::entry(NodeKind::File, 4096);
        f_unread.unread = Unread::Own;
        let f_extra = Facts::entry(NodeKind::File, 4096);

        let bounds = ExtraBounds {
            shared: 1,
            clones: 0,
            links: 0,
            full: 0,
            both: 1,
        };
        let cases: [(&str, LeafRecord<'_>, u8); 5] = [
            (
                "missing BLOCK_HAS_INODES",
                LeafRecord {
                    name: EncodedName::Inline("a"),
                    facts: f_inode,
                    extra: Extra::NONE,
                },
                BLOCK_HAS_INODES,
            ),
            (
                "missing BLOCK_HAS_CLASS_OVERRIDE",
                LeafRecord {
                    name: EncodedName::Inline("b"),
                    facts: f_cls,
                    extra: Extra::NONE,
                },
                BLOCK_HAS_CLASS_OVERRIDE,
            ),
            (
                "missing BLOCK_HAS_UNREAD",
                LeafRecord {
                    name: EncodedName::Inline("c"),
                    facts: f_unread,
                    extra: Extra::NONE,
                },
                BLOCK_HAS_UNREAD,
            ),
            (
                "missing BLOCK_HAS_EXTRA",
                LeafRecord {
                    name: EncodedName::Inline("d"),
                    facts: f_extra,
                    extra: Extra::new(records::SHARED, 0),
                },
                BLOCK_HAS_EXTRA,
            ),
            (
                "missing BLOCK_HAS_LEAF_SHARING",
                LeafRecord {
                    name: EncodedName::Inline("e"),
                    facts: f_extra,
                    extra: Extra::new(Extra::SHARING, 0),
                },
                BLOCK_HAS_LEAF_SHARING,
            ),
        ];
        for (label, rec, flag_bit) in cases {
            let mut buf = Vec::new();
            encode_block(&[rec], ParentClass::DEFAULT, 0, &mut buf);
            assert_ne!(buf[0] & flag_bit, 0, "encoder must set {label}");
            validate_block(&buf, 1, 0, bounds).expect("valid block");
            buf[0] &= !flag_bit;
            assert!(
                validate_block(&buf, 1, 0, bounds).is_err(),
                "validate_block must reject forged block with {label}"
            );
        }
    }

    // 2. `sum_totals` must saturate rather than panic on extreme `EXT_FILES` /
    //    `EXT_DIRS` sums in a valid leaf block.
    {
        let mut r1 = Facts::entry(NodeKind::File, 4096);
        r1.files = u64::MAX;
        r1.dirs = u32::MAX;
        let mut r2 = Facts::entry(NodeKind::File, 4096);
        r2.files = 5;
        r2.dirs = 7;
        let recs = [
            LeafRecord {
                name: EncodedName::Inline("x"),
                facts: r1,
                extra: Extra::NONE,
            },
            LeafRecord {
                name: EncodedName::Inline("y"),
                facts: r2,
                extra: Extra::NONE,
            },
        ];
        let mut buf = Vec::new();
        encode_block(&recs, ParentClass::DEFAULT, 0, &mut buf);
        let bounds = ExtraBounds {
            shared: 0,
            clones: 0,
            links: 0,
            full: 0,
            both: 0,
        };
        validate_block(&buf, 2, 0, bounds).expect("valid extreme block");
        let (bytes, files, dirs, _, _) = LeafCursor::sum_totals(&buf, 2);
        assert_eq!(bytes, 8192);
        assert_eq!(files, u64::MAX);
        assert_eq!(dirs, u32::MAX);
    }

    // 3. Forged non-preorder `DirSlot` graph (acyclic: dir 0 -> dir 2 -> dir 1)
    //    would panic in `reorder` / `dir_runs` if accepted by `validate_store`.
    {
        let mut tree = Tree::build(|b| {
            let f = b.leaf("f.txt", Facts::entry(NodeKind::File, 4096), None);
            let sub_a = b.directory("a", Facts::directory(), None, vec![f]);
            let sub_b = b.directory("b", Facts::directory(), None, vec![]);
            b.directory("root", Facts::directory(), None, vec![sub_a, sub_b])
        });
        aggregate(&mut tree, Metric::Bytes);
        let base_path = temp.path().join("non-preorder-base.pwrdisk");
        save_snapshot(&tree, &sample_meta("/root"), &base_path, None)
            .expect("save base");
        let mut bad = fs::read(&base_path).expect("read");
        let hdr = ContainerHeader::decode(&bad).expect("hdr");
        let sections = super::spill::SectionTable::decode(
            &bad[hdr.sections_offset as usize
                ..(hdr.sections_offset + hdr.sections_len) as usize],
        )
        .expect("sections");
        let d0 = sections.dirs.offset as usize;
        let d1 = d0 + size_of::<DirSlot>();
        let d2 = d0 + 2 * size_of::<DirSlot>();
        // Set dir 0 -> first_dir = 2, dir_len = 1.
        bad[d0 + 16..d0 + 20].copy_from_slice(&2_u32.to_le_bytes());
        let m0 =
            (u32::from_le_bytes(bad[d0 + 24..d0 + 28].try_into().unwrap())
                & !0x3FF)
                | 1;
        bad[d0 + 24..d0 + 28].copy_from_slice(&m0.to_le_bytes());
        // Set dir 2 -> first_dir = 1, dir_len = 1 (backward jump!).
        bad[d2 + 16..d2 + 20].copy_from_slice(&1_u32.to_le_bytes());
        let m2 =
            (u32::from_le_bytes(bad[d2 + 24..d2 + 28].try_into().unwrap())
                & !0x3FF)
                | 1;
        bad[d2 + 24..d2 + 28].copy_from_slice(&m2.to_le_bytes());
        // Set dir 1 -> dir_len = 0.
        let m1 = u32::from_le_bytes(bad[d1 + 24..d1 + 28].try_into().unwrap())
            & !0x3FF;
        bad[d1 + 24..d1 + 28].copy_from_slice(&m1.to_le_bytes());
        forge_checksums(&mut bad);
        let err = load_bytes(temp.path(), "non-preorder.pwrdisk", &bad)
            .expect_err("non-preorder directory layout must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // 4. Forged `store.root != 0` must be rejected so `reorder_compact` never
    //    treats a non-root slot as the root.
    {
        let mut tree = Tree::build(|b| {
            let sub = b.directory("sub", Facts::directory(), None, vec![]);
            b.directory("root", Facts::directory(), None, vec![sub])
        });
        aggregate(&mut tree, Metric::Bytes);
        let base_path = temp.path().join("bad-root-base.pwrdisk");
        save_snapshot(&tree, &sample_meta("/root"), &base_path, None)
            .expect("save");
        let mut bad = fs::read(&base_path).expect("read");
        let hdr = ContainerHeader::decode(&bad).expect("hdr");
        let trailer_off = hdr.trailer_offset as usize;
        // First 4 bytes of trailer are `store.root`.
        bad[trailer_off..trailer_off + 4].copy_from_slice(&1_u32.to_le_bytes());
        forge_checksums(&mut bad);
        let err = load_bytes(temp.path(), "nonzero-root.pwrdisk", &bad)
            .expect_err("non-zero store.root must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // 5. Forged `custom_order` containing duplicate ChildPos entries must be
    //    rejected.
    {
        let mut tree = Tree::build(|b| {
            let f = b.leaf("f.txt", Facts::entry(NodeKind::File, 4096), None);
            let sub = b.directory("sub", Facts::directory(), None, vec![]);
            // Building leaf before dir creates a `custom_order` entry for root.
            b.directory("root", Facts::directory(), None, vec![f, sub])
        });
        // Ensure custom_order exists on root before saving.
        tree.store
            .custom_order
            .insert(0, vec![ChildPos::Dir(0), ChildPos::Dir(0)]);
        let bad_path = temp.path().join("dup-custom-order.pwrdisk");
        save_snapshot(&tree, &sample_meta("/root"), &bad_path, None)
            .expect("save dup custom_order");
        let err = load_snapshot(&bad_path)
            .expect_err("duplicate custom_order entry must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // 6. Forged leaf block with skip table where leaf data ends right at
    //    `data_end` (missing final leaf): `validate_block` must not read the
    //    skip table as a leaf tag.
    {
        let recs: Vec<LeafRecord<'_>> = (0..257_u32)
            .map(|_| LeafRecord {
                name: EncodedName::Inline("a"),
                facts: Facts::entry(NodeKind::File, 4096),
                extra: Extra::NONE,
            })
            .collect();
        let mut buf = Vec::new();
        encode_block(&recs, ParentClass::DEFAULT, 0, &mut buf);
        let bounds = ExtraBounds {
            shared: 0,
            clones: 0,
            links: 0,
            full: 0,
            both: 0,
        };
        validate_block(&buf, 257, 0, bounds).expect("valid 257-leaf block");
        // Drop the 257th leaf (3 bytes: tag + inline len 1 + 'a') while keeping
        // the 4-byte skip checkpoint table intact -> `pos == data_end` on leaf 256.
        let skip = buf.split_off(buf.len() - 4);
        buf.truncate(buf.len() - 3);
        buf.extend_from_slice(&skip);
        assert!(
            validate_block(&buf, 257, 0, bounds).is_err(),
            "truncated leaf block at skip-table boundary must be rejected"
        );
    }
}

#[test]
fn estimate_snapshot_bytes_upper_bounds_actual_file_size() {
    let temp = tempfile::tempdir().expect("tempdir");

    // Populate `leaves.slot_cap` heavily and use JSON-escaped root path chars.
    let mut tree = Tree::build(|b| {
        let mut dirs = Vec::with_capacity(200);
        for d in 0..200_u32 {
            let mut leaves = Vec::with_capacity(4);
            for l in 0..4_u32 {
                let mut f =
                    Facts::entry(NodeKind::File, u64::from(l + 1) * 4096);
                // Distinct large timestamps before reorder -> smaller deltas after.
                f.modified = 1_700_000_000 + i64::from((3 - l) * 50_000);
                f.category = Category::Cache;
                leaves.push(b.leaf(&format!("f-{d}-{l}.dat"), f, None));
            }
            dirs.push(b.directory(
                &format!("d-{d}"),
                Facts::directory(),
                None,
                leaves,
            ));
        }
        b.directory("root", Facts::directory(), None, dirs)
    });
    aggregate(&mut tree, Metric::Bytes);
    // Re-insert synthetic slot_cap entries mimicking many shrunk leaf repacks.
    let first_loc = tree.store.dirs[1].leaf_loc;
    let first_len = tree.store.leaves.get(first_loc).len() as u32;
    let mut tree_with_caps = tree;
    // Create 1500 distinct valid slot_cap entries by building 1500 dirs and
    // repacking each leaf block smaller.
    let mut cap_tree = Tree::build(|b| {
        let mut dirs = Vec::with_capacity(1500);
        for d in 0..1500_u32 {
            let mut f1 = Facts::entry(NodeKind::File, 4096);
            f1.category = Category::Cache;
            let mut f2 = Facts::entry(NodeKind::File, 8192);
            f2.category = Category::Code;
            dirs.push(b.directory(
                &format!("dir-{d}"),
                Facts::directory(),
                None,
                vec![b.leaf("a.txt", f1, None), b.leaf("b.txt", f2, None)],
            ));
        }
        b.directory("root", Facts::directory(), None, dirs)
    });
    aggregate(&mut cap_tree, Metric::Bytes);
    crate::classify::classify(&mut cap_tree);
    let _ = (first_loc, first_len, &mut tree_with_caps);

    // Path containing characters that expand 6x when JSON-escaped (`\u0001`),
    // plus a tree with enough `slot_cap` entries to exceed the fixed alignment
    // slack if `slot_cap` is omitted from `estimate_snapshot_bytes`.
    let escaped_root = format!("/tmp/{}", "\x01\"\\".repeat(200));
    let meta = sample_meta(&escaped_root);
    let mut big_cap_tree = build_exhaustive_tree(SpillPolicy::Off);
    let first_loc = big_cap_tree.store.dirs[1].leaf_loc;
    let first_len = big_cap_tree.store.leaves.get(first_loc).len() as u32;
    let mut synthetic_caps = FxHashMap::default();
    for offset in 0..40_000_u32 {
        synthetic_caps.insert(BlockLoc(offset), first_len.min(1));
    }
    let old_leaves = &big_cap_tree.store.leaves;
    let chunks = old_leaves.chunks().to_vec();
    let overflow = old_leaves.overflow().to_vec();
    big_cap_tree.store.leaves =
        ChunkedBytes::from_parts(chunks, overflow, synthetic_caps);
    for (label, t) in [
        ("repacked", &cap_tree),
        ("exhaustive", &build_exhaustive_tree(SpillPolicy::Off)),
        ("many-slot-caps", &big_cap_tree),
    ] {
        let path = temp.path().join(format!("{label}.pwrdisk"));
        let estimated = estimate_snapshot_bytes(t, &meta);
        let written = save_snapshot(t, &meta, &path, None).expect("save");
        assert!(
            written <= estimated,
            "{label}: actual written bytes ({written}) exceeded estimate_snapshot_bytes ({estimated})"
        );
    }
}

#[test]
fn loaded_snapshot_supports_resave_reorder_and_deep_chains() {
    let temp = tempfile::tempdir().expect("tempdir");

    // 1. Re-saving an mmap-loaded snapshot and reordering it in-place must
    //    preserve full lossless fidelity.
    let mut original = build_exhaustive_tree(SpillPolicy::Off);
    aggregate(&mut original, Metric::Bytes);
    crate::sharing::refresh(&mut original);
    crate::classify::classify(&mut original);
    let meta = sample_meta("/exhaustive");

    let path1 = temp.path().join("first.pwrdisk");
    save_snapshot(&original, &meta, &path1, None).expect("save first");
    let mut loaded1 = load_snapshot(&path1).expect("load first");

    let path2 = temp.path().join("resaved.pwrdisk");
    save_snapshot(&loaded1.tree, &meta, &path2, None).expect("resave mmap");
    let loaded2 = load_snapshot(&path2).expect("load resaved");
    assert_nodes_equal(loaded2.tree.root(), original.root());

    // Reorder the mmap-loaded tree to Metric::Files (as clicking Files in the
    // toolbar does) and compare against reordering the RAM tree.
    let mut expected_files = original;
    reorder(&mut expected_files, Metric::Files);
    reorder(&mut loaded1.tree, Metric::Files);
    assert_nodes_equal(loaded1.tree.root(), expected_files.root());

    // 2. Deep directory chain (`depth = 2_000`) saves, loads, validates, and
    //    traverses without stack overflow.
    let depth = 2_000_usize;
    let deep = Tree::build(|b| {
        let mut cur =
            b.leaf("bottom.bin", Facts::entry(NodeKind::File, 4096), None);
        for level in (0..depth).rev() {
            cur = b.directory(
                &format!("d{level}"),
                Facts::directory(),
                None,
                vec![cur],
            );
        }
        cur
    });
    let deep_path = temp.path().join("deep.pwrdisk");
    save_snapshot(&deep, &sample_meta("/deep"), &deep_path, None)
        .expect("save deep");
    let loaded_deep = load_snapshot(&deep_path).expect("load deep");
    // Iterative walk to the bottom leaf.
    let mut node = loaded_deep.tree.root();
    let mut steps = 0usize;
    while let Some(child) = node.children().iter().next() {
        node = child;
        steps += 1;
    }
    assert_eq!(steps, depth);
    assert_eq!(node.name(), "bottom.bin");
    assert_eq!(node.bytes, 4096);
}

#[derive(Clone, Debug)]
enum CacheOp {
    Save {
        root_idx: usize,
        trailing_slash: bool,
        scanned_at_delta: i64,
        max_snapshots: usize,
        space_ok: bool,
    },
    Find {
        root_idx: usize,
        trailing_slash: bool,
        max_age: u64,
    },
    Invalidate {
        root_idx: usize,
        trailing_slash: bool,
    },
    AdvanceClock(i64),
    InjectCorrupt(usize),
    InjectTemp {
        id: usize,
        stale: bool,
    },
    Clear,
}

fn arb_cache_op() -> impl Strategy<Value = CacheOp> {
    prop_oneof![
        4 => (0_usize..5, prop::bool::ANY, -500_i64..500, 1_usize..=4, prop::bool::ANY)
            .prop_map(|(root_idx, trailing_slash, scanned_at_delta, max_snapshots, space_ok)| {
                CacheOp::Save {
                    root_idx,
                    trailing_slash,
                    scanned_at_delta,
                    max_snapshots,
                    space_ok,
                }
            }),
        3 => (0_usize..5, prop::bool::ANY, prop_oneof![Just(0_u64), Just(600_u64), Just(3600_u64)])
            .prop_map(|(root_idx, trailing_slash, max_age)| CacheOp::Find {
                root_idx,
                trailing_slash,
                max_age,
            }),
        2 => (0_usize..5, prop::bool::ANY)
            .prop_map(|(root_idx, trailing_slash)| CacheOp::Invalidate {
                root_idx,
                trailing_slash,
            }),
        2 => (-300_i64..4_000).prop_map(CacheOp::AdvanceClock),
        1 => (0_usize..3).prop_map(CacheOp::InjectCorrupt),
        1 => (0_usize..3, prop::bool::ANY).prop_map(|(id, stale)| CacheOp::InjectTemp { id, stale }),
        1 => Just(CacheOp::Clear),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn stateful_snapshot_cache_model_matches_oracle(
        ops in prop::collection::vec(arb_cache_op(), 1..20),
    ) {
        use std::collections::BTreeMap;

        let temp = tempfile::tempdir().expect("tempdir");
        let cache_dir = temp.path().join("cache");
        let cache = SnapshotCache::new(cache_dir.clone());
        let unrelated = cache_dir.join("keep-unrelated.txt");

        let mut tree = Tree::build(|b| {
            let f = b.leaf("item.dat", Facts::entry(NodeKind::File, 4096), None);
            b.directory("root", Facts::directory(), None, vec![f])
        });
        aggregate(&mut tree, Metric::Bytes);

        // Model maps canonical root index -> (scanned_at, path, bytes).
        let mut model: BTreeMap<usize, (i64, PathBuf, u64)> = BTreeMap::new();
        let mut active_temps: Vec<PathBuf> = Vec::new();
        let mut clock = 1_796_400_000_i64;
        let real_now = std::time::SystemTime::now();
        let real_now_unix = i64::try_from(
            real_now
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();

        let root_path = |idx: usize, trailing: bool| -> PathBuf {
            if trailing {
                PathBuf::from(format!("/model/root-{idx}/"))
            } else {
                PathBuf::from(format!("/model/root-{idx}"))
            }
        };

        let is_exp = |scanned_at: i64, now: i64, max_age: u64| -> bool {
            if max_age == 0 || scanned_at <= 0 || now <= scanned_at {
                false
            } else {
                now.saturating_sub(scanned_at).unsigned_abs() > max_age
            }
        };

        for op in ops {
            match op {
                CacheOp::Save {
                    root_idx,
                    trailing_slash,
                    scanned_at_delta,
                    max_snapshots,
                    space_ok,
                } => {
                    let rpath = root_path(root_idx, trailing_slash);
                    let mut meta = sample_meta(rpath.to_str().unwrap());
                    meta.scanned_at = (clock + scanned_at_delta).max(1);
                    let policy = CachePolicy {
                        max_total_bytes: 16 * 1024 * 1024,
                        max_snapshots,
                        max_age_secs: 3600,
                        budget: SpillBudget::default(),
                    };
                    let space = if space_ok { ample_space() } else { zero_space() };
                    let res = fault::with(fault::Plan::space(space), || {
                        cache.save_for_root(&tree, &meta, &policy, clock)
                    });
                    if space_ok {
                        let saved_path = res.expect("save_for_root");
                        let saved_len = fs::metadata(&saved_path).unwrap().len();
                        // Ensure unrelated file survives once dir exists.
                        if !unrelated.exists() {
                            fs::write(&unrelated, b"keep").unwrap();
                        }
                        // Mirror eviction in model:
                        // 1. Remove expired entries.
                        model.retain(|&idx, (ts, _, _)| {
                            idx == root_idx || !is_exp(*ts, clock, policy.max_age_secs)
                        });
                        // 2. Evict oldest other roots until count < max_snapshots.
                        let mut others: Vec<(i64, PathBuf, usize)> = model
                            .iter()
                            .filter(|&(&idx, _)| idx != root_idx)
                            .map(|(&idx, (ts, p, _))| (*ts, p.clone(), idx))
                            .collect();
                        others.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                        let mut kept_count = others.len();
                        for (_, _, evict_idx) in others {
                            if kept_count < policy.max_snapshots {
                                break;
                            }
                            model.remove(&evict_idx);
                            kept_count -= 1;
                        }
                        model.insert(root_idx, (meta.scanned_at, saved_path, saved_len));
                        prop_assert!(model.len() <= policy.max_snapshots);
                        let listed = cache.list();
                        prop_assert_eq!(listed.len(), model.len());
                        // Active temp files must still exist!
                        for tmp in &active_temps {
                            prop_assert!(
                                tmp.exists(),
                                "active temp file {:?} must survive prune_for_incoming",
                                tmp
                            );
                        }
                    } else {
                        prop_assert!(res.is_err());
                    }
                }
                CacheOp::Find {
                    root_idx,
                    trailing_slash,
                    max_age,
                } => {
                    let rpath = root_path(root_idx, trailing_slash);
                    let got = cache.find_for_root(
                        &rpath,
                        PathStyle::Native,
                        clock,
                        max_age,
                    );
                    let expected_ts = model
                        .get(&root_idx)
                        .filter(|(ts, _, _)| !is_exp(*ts, clock, max_age))
                        .map(|(ts, _, _)| *ts);
                    prop_assert_eq!(got.map(|c| c.header.scanned_at), expected_ts);
                }
                CacheOp::Invalidate {
                    root_idx,
                    trailing_slash,
                } => {
                    let rpath = root_path(root_idx, trailing_slash);
                    let removed = cache
                        .invalidate_root(&rpath, PathStyle::Native)
                        .expect("invalidate");
                    let had = model.remove(&root_idx).is_some();
                    prop_assert_eq!(removed, had);
                }
                CacheOp::AdvanceClock(delta) => {
                    clock = (clock + delta).max(10_000);
                }
                CacheOp::InjectCorrupt(id) => {
                    if cache_dir.is_dir() {
                        let corrupt = cache_dir.join(format!("corrupt-{id}.{SNAPSHOT_EXTENSION}"));
                        fs::write(&corrupt, b"not-a-valid-snapshot").unwrap();
                    }
                }
                CacheOp::InjectTemp { id, stale } => {
                    if cache_dir.is_dir() {
                        let tmp = cache_dir.join(format!(".writing-model-{id}.tmp"));
                        let f = fs::File::create(&tmp).unwrap();
                        if stale {
                            let old = real_now
                                .checked_sub(std::time::Duration::from_hours(4))
                                .unwrap();
                            f.set_modified(old).unwrap();
                            active_temps.retain(|p| p != &tmp);
                        } else {
                            // Ensure `clock` isn't artificially >1h ahead of mtime.
                            if clock <= real_now_unix + 3000 {
                                active_temps.push(tmp);
                            }
                        }
                    }
                }
                CacheOp::Clear => {
                    let report = cache.clear().expect("clear");
                    prop_assert!(report.removed_files >= model.len());
                    model.clear();
                    active_temps.clear();
                    prop_assert_eq!(cache.summary(), (0, 0));
                }
            }
            if unrelated.exists() {
                prop_assert!(unrelated.is_file());
            }
        }
    }
}

#[test]
fn scaling_audit_snapshot_save_load_and_cache_work_bounds() {
    let temp = tempfile::tempdir().expect("tempdir");

    // 1. Wide fan-out (1 dir with n = 1_000, 2_000, 4_000 leaves).
    let mut wide_sizes = Vec::new();
    for &n in &[1_000_u32, 2_000, 4_000] {
        let mut tree = Tree::build(|b| {
            let mut leaves = Vec::with_capacity(n as usize);
            for i in 0..n {
                leaves.push(b.leaf(
                    &format!("file-{i:06}.bin"),
                    Facts::entry(NodeKind::File, u64::from(i % 16) * 4096),
                    None,
                ));
            }
            b.directory("wide", Facts::directory(), None, leaves)
        });
        aggregate(&mut tree, Metric::Bytes);
        let meta = sample_meta("/wide");
        let path = temp.path().join(format!("wide-{n}.pwrdisk"));
        let est = estimate_snapshot_bytes(&tree, &meta);
        let written =
            save_snapshot(&tree, &meta, &path, None).expect("save wide");
        assert!(written <= est, "wide-{n}: written {written} > est {est}");
        let loaded = load_snapshot(&path).expect("load wide");
        assert_eq!(loaded.tree.root().children().len(), n as usize);
        wide_sizes.push(written);
    }
    // Check linear byte growth across 4x leaf count (subtracting fixed alignment overhead).
    let wide_growth = wide_sizes[2] as f64 / wide_sizes[0] as f64;
    assert!(
        wide_growth <= 5.0,
        "wide fan-out snapshot size grew super-linearly: {wide_sizes:?} (ratio {wide_growth:.2})"
    );

    // 2. Deep directory chain (n = 250, 500, 1_000 nested dirs).
    let mut deep_sizes = Vec::new();
    for &n in &[250_usize, 500, 1_000] {
        let mut tree = Tree::build(|b| {
            let mut cur =
                b.leaf("leaf.dat", Facts::entry(NodeKind::File, 4096), None);
            for d in (0..n).rev() {
                cur = b.directory(
                    &format!("lvl-{d}"),
                    Facts::directory(),
                    None,
                    vec![cur],
                );
            }
            cur
        });
        aggregate(&mut tree, Metric::Bytes);
        let meta = sample_meta("/deep");
        let path = temp.path().join(format!("deep-{n}.pwrdisk"));
        let est = estimate_snapshot_bytes(&tree, &meta);
        let written =
            save_snapshot(&tree, &meta, &path, None).expect("save deep");
        assert!(written <= est, "deep-{n}: written {written} > est {est}");
        let loaded = load_snapshot(&path).expect("load deep");
        assert_eq!(loaded.header.total_dirs, n as u64);
        deep_sizes.push(written);
    }
    let deep_growth = deep_sizes[2] as f64 / deep_sizes[0] as f64;
    assert!(
        deep_growth <= 5.0,
        "deep chain snapshot size grew super-linearly: {deep_sizes:?} (ratio {deep_growth:.2})"
    );

    // 3. Sharing sparse->dense transition (n = 500, 1_000, 2_000 dirs with clones).
    let mut share_sizes = Vec::new();
    for &n in &[500_u32, 1_000, 2_000] {
        let mut tree = Tree::build(|b| {
            let mut subdirs = Vec::with_capacity(n as usize);
            for i in 0..n {
                let leaf = b.leaf(
                    "clone.dat",
                    Facts::entry(NodeKind::File, 4096),
                    Some(Allocation {
                        bytes: 4096,
                        identity: None,
                        links: 1,
                        followed: false,
                        clone: Some(CloneInfo {
                            device: 1,
                            id: u64::from(i % 10) + 1,
                            references: 3,
                            private_bytes: Some(if i % 2 == 0 {
                                0
                            } else {
                                1024
                            }),
                            data_bytes: 4096,
                        }),
                    }),
                );
                subdirs.push(b.directory(
                    &format!("sub-{i}"),
                    Facts::directory(),
                    None,
                    vec![leaf],
                ));
            }
            b.directory("root", Facts::directory(), None, subdirs)
        });
        aggregate(&mut tree, Metric::Bytes);
        crate::sharing::refresh(&mut tree);
        let meta = sample_meta("/share");
        let path = temp.path().join(format!("share-{n}.pwrdisk"));
        let est = estimate_snapshot_bytes(&tree, &meta);
        let written =
            save_snapshot(&tree, &meta, &path, None).expect("save share");
        assert!(written <= est, "share-{n}: written {written} > est {est}");
        let loaded = load_snapshot(&path).expect("load share");
        assert_eq!(loaded.tree.root().children().len(), n as usize);
        share_sizes.push(written);
    }
    let share_growth = share_sizes[2] as f64 / share_sizes[0] as f64;
    assert!(
        share_growth <= 5.0,
        "sharing snapshot size grew super-linearly: {share_sizes:?} (ratio {share_growth:.2})"
    );

    // 4. SnapshotCache O(1) header lookup and O(k) listing across k = 4, 8, 16 roots.
    let cache_dir = temp.path().join("scale-cache");
    let cache = SnapshotCache::new(cache_dir);
    let mut small = Tree::build(|b| {
        let f = b.leaf("a.dat", Facts::entry(NodeKind::File, 4096), None);
        b.directory("root", Facts::directory(), None, vec![f])
    });
    aggregate(&mut small, Metric::Bytes);
    let policy = CachePolicy {
        max_snapshots: 32,
        max_total_bytes: 256 * 1024 * 1024,
        ..CachePolicy::default()
    };
    for &k in &[4_u32, 8, 16] {
        for i in 0..k {
            let mut m = sample_meta(&format!("/scale/root-{i}"));
            m.scanned_at = 1_796_400_000 + i64::from(i);
            fault::with(fault::Plan::space(ample_space()), || {
                cache
                    .save_for_root(&small, &m, &policy, 1_796_400_100)
                    .expect("save cache entry");
            });
        }
        assert_eq!(cache.summary().0, k as usize);
        assert_eq!(cache.list().len(), k as usize);
        assert!(
            cache
                .find_for_root(
                    Path::new("/scale/root-0"),
                    PathStyle::Native,
                    1_796_400_100,
                    3600,
                )
                .is_some()
        );
    }
}

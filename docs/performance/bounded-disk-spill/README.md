# Bounded-Write Ephemeral Disk Spill

This note documents:

1. How **diskhound** spills scans to disk, its measured and estimated I/O and
   memory costs, and the failure modes to avoid.
2. A **two-stage, bounded-write ephemeral spill design** for PwrDisk that
   degrades transparently to all-in-RAM on a full disk (zero bytes free) and
   stays orthogonal to in-RAM node compaction.
3. Prototype implementation details and benchmark measurements on macOS.

---

## 1. Reference Study: diskhound

`diskhound` (Electron/TypeScript UI + Rust native scanner) was studied read-only
to understand how an existing disk-usage explorer offloads large scans to disk
and where its write amplification and latency come from.

### What it writes, in what format, and how much

Per scan, diskhound writes into Electron's `userData` directory on the boot
volume (plus `os.tmpdir()` for full diffs):

| Artifact | Format | How written | Measured / estimated size |
| --- | --- | --- | --- |
| Scan index (`<id>.ndjson.gz`) | Gzip level 1 NDJSON, **full absolute path repeated on every file and directory line** | Streamed via 1 MiB `BufWriter`; Unix sorts lines in 16 MiB RAM chunks so gzip's 32 KiB window catches shared prefixes | 625k files: 112 MB raw (179 B/file) → 14.6 MB gz sorted (23.4 B/file) vs 24.5 MB unsorted (39 B/file). 7M files: ~330 MB gz (~47 B/file). **At 51.5M entries (43.8M files / 7.7M dirs): ~8.5–9.2 GB raw → ~1.2–2.4 GiB gz.** |
| Folder-tree sidecar (`<id>.folder-tree.ndjson.gz`) | Gzip level 1 NDJSON, one line per parent directory (`{"k":"<parent>","d":[["<fullChildPath>",size,count],...],"f":[["<name>",size,mtime],...]}`), files capped at 200/parent | Written at scan end in **unsorted HashMap / parallel-shard order**, repeating full paths for parents and child dirs, defeating gzip prefix sharing | 7M files: ~50 MB gz. **42M-file `/` scan (8.7M parents): 995 MB gz (3.7 GB raw NDJSON, ~114 B/dir gz).** |
| Scan snapshots (`scan-<id>.json` + `last-scan.json`) | Uncompressed JSON | Written twice (identical copies) plus `scan-history-index.json`, `disk-baselines.json`, `settings.json`, `<id>.dev-artifacts.json` | ~5.6 MB uncompressed per scan for the two snapshots. |
| Auto-warmed full-diff external sort (`os.tmpdir()`) | Deflated binary run files (120k-record chunks) | Runs automatically after every scan whose totals changed, sorting both old and new indexes | Measured 0.49 GiB for a 20.5M-file pair (~17–20 B/file per side; previously 12.7 GiB as JSONL). **At 43.8M-file pair: ~1.5–1.75 GiB temp writes.** |

**Total write volume for one whole-disk scan (~43.8M files / 7.7M dirs) +
auto-warmed diff:** roughly **3.6–5.2 GiB** (**~70–100 MiB per million
entries**).

**Retention and incremental rewrites:**

- History retains **7 scans per root** (`DEFAULT_MAX_HISTORY_PER_ROOT = 7`, down
  from 20). For a 42M-file root, 7 persisted scan indexes + sidecars occupy
  **~17 GiB on the boot volume**.
- On Windows USN incremental rescans, even a 4-file delta rewrites the entire
  ~330 MB `.ndjson.gz` index from scratch.

### What it keeps in RAM vs reads back

- **During scan (Rust native scanner):** Writing the `.ndjson.gz` index does
  *not* avoid holding the tree in RAM. `directory_totals` (`HashMap<String,
  DirectoryHotspot>`) stores every directory's full absolute path twice (map key
  and struct field), and `folder_tree_files` (`HashMap<String, Vec<(String, u64,
  u64)>>`) holds up to 200 (soft cap 400) file tuples per directory — because
  most folders have fewer than 200 files, roughly 90%+ of all files remain in
  RAM. When writing the folder-tree sidecar at scan end, the scanner re-keys and
  clones both maps simultaneously (`dirs_by_parent`,
  `files_by_parent_normalized`, `all_parents`), pushing estimated native peak
  RAM to **~10–12 GiB** on a 51.5M-entry whole-disk scan — higher than PwrDisk's
  all-in-RAM peak (4.65–5.60 GiB).
- **After scan (Electron):** Electron shares one 4 GiB V8 pointer-compression
  heap cage across main and workers. Loading a 995 MB sidecar required ~8.9 GiB
  of V8 heap and crashed Electron ~20 seconds after launch, forcing a paged
  fallback.
- **Read-back penalty:** Because gzipped NDJSON has no byte-offset index, paged
  folder expansion must **gunzip and linearly scan the entire 995 MB (3.7 GB
  raw, 8.7M lines) sidecar on every cache miss (~6 s per click)**. Search
  likewise gunzips and `JSON.parse`s the entire `.ndjson.gz` index per query.

### Full-disk (`ENOSPC`) behavior

- Creating the index file at scan start (`IndexWriter::create`) fails fatally
  and exits with status 1 when the disk has zero bytes free.
- Mid-scan `ENOSPC` terminates the background writer thread; the scanner catches
  `BrokenPipe`, sets `index_writer = None`, silently drops clone-group
  accounting, and leaves truncated `pending-*.ndjson.gz` /
  `pending-*.folder-tree.ndjson.gz` files orphaned on the full disk.

### Lessons for PwrDisk (what to avoid)

1. **Never make disk writes mandatory for scanning or browsing.** A full disk is
   the primary reason a user opens PwrDisk.
2. **Never repeat full paths or serialize JSON/NDJSON.** PwrDisk's compact tree
   layout (PR #190) already stores directories in 28-byte `DirSlot`s, packed
   variable-width leaf blocks in 4 MiB `ChunkedBytes` arenas, and deduplicated
   repeated names in `NameDict` (~14–16 B/entry total).
3. **Never write compressed formats that require full-file gunzip scans to read
   back.** Read-only `mmap` of exact flat buffers gives O(1) random access and
   lets the OS page cache handle residency and eviction.
4. **Never persist multi-gigabyte scan history on the boot volume by default.**
   Unlinked ephemeral files avoid APFS snapshot pinning and crash residue.

---

## 2. PwrDisk Bounded-Write Spill Design

### Compact storage anatomy (post-PR #190)

PwrDisk stores a scanned tree in compact, flat, index-addressed buffers
(`crates/disktree-core/src/index.rs`, `index/compact.rs`, `index/leaves.rs`,
`index/names.rs`, `index/records.rs`, `index/sharings.rs`):

- `leaves: ChunkedBytes` — variable-width packed leaf blocks (LEB128 sizes,
  delta mtimes, 2–3 B dictionary IDs, inline singleton names, skip checkpoints)
  in fixed 4 MiB chunks: **~400–440 MiB** on a ~49.1M-entry whole disk (41.66M
  files / 7.45M dirs).
- `dirs: Buf<DirSlot>` — 28 B/dir (zero struct padding): **~199 MiB** at 7.45M
  directories.
- `names: NameDict` — `strings: ChunkedStrings` (interned repeated names),
  `dir_inline: ChunkedStrings` (singleton dir names), and `ids: Buf<u32>`:
  **~62.5 MiB** on a whole disk.
- `allocations: Records` (`SharedClone` 16 B interned, `PartialClone` 24 B,
  `Linked` 16 B, `Full` 96 B) + `sharings: SharingTable` + `dir_sharings`:
  **~50–90 MiB** delta when APFS clone accounting is enabled.

Total resting storage is **~698 MiB** (clones off) to **~781 MiB** (clones on)
on a 49.1M-entry whole disk. Spilling writes these exact compact buffers
verbatim (1.00× write amplification, zero re-encoding), so **both Stage 1 and
Stage 2 fit easily inside the default 2 GiB write cap** (~682–740 MiB total,
~14–15 MiB per million entries).

### Two-stage ephemeral spill architecture

Both stages use **sequential `write_all` appends** (`1.00×` write amplification,
no `fsync`, never `PROT_WRITE` `mmap` so `ENOSPC` can never trigger `SIGBUS`),
then seal and map **read-only (`PROT_READ | MAP_SHARED` on Unix; `PAGE_READONLY`
/ `FILE_MAP_READ` on Windows)**.

1. **Stage 1 — Streaming completed 4 MiB leaf chunks during `walk_tree` (`ChunkSpillWriter` → `ChunkedBytes`)**
   - Starts in RAM; creates no file and writes **0 bytes** while accumulated
     leaf bytes stay below `min_spill_bytes` (default **32 MiB**).
   - Once past the threshold (and after checking the free-space floor), opens an
     unlinked scratch file and writes each completed **4 MiB** leaf chunk
     sequentially as it fills, dropping the chunk's `Vec<u8>` immediately and
     purging the allocator cache every 32 MiB.
   - Packed leaf blocks are **never read** during `walk_tree` or `relayout`;
     at `Tree::finish()`, the unlinked Stage 1 file is mapped read-only for
     `aggregate`, `classify_at`, `sharing::refresh`, and browsing.
   - If `classify_at` or `reorder` updates a rare leaf block inside a spilled
     chunk, `ChunkedBytes::replace` appends the updated block to a small in-RAM
     tail chunk without mutating the read-only mapping (**0 extra disk writes**).
   - Reduces **both peak scan memory and steady-state memory** by the bulk of
     the leaf arena (the single largest buffer in the compact layout).
2. **Stage 2 — Sealed cold buffers after `finish_tree` (`seal_stage2`)**
   - After `relayout`, `aggregate`, `sharing::refresh`, and `classify_at`, the
     tree is immutable during normal treemap browsing, zooming, marking, and MCP
     reads.
   - If `spill_sealed_nodes` is enabled and the remaining write budget +
     free-space floor can fit them, `seal_cold_buffers()` writes `dirs`
     (`DirSlot`), any unspilled `leaves` tail chunks, `names` (`strings`,
     `dir_inline`, and `ids`), `PartialClone`, and `SharedClone` once
     sequentially into a single unlinked Stage 2 file with `64 KiB` region
     alignment (multiple of 4 KiB x86 pages, 16 KiB Apple Silicon pages, and 64
     KiB Windows allocation granularity), maps it read-only, swaps each buffer
     to its spilled mapping, drops the RAM buffers, and calls
     `release_allocator_cache()`.
   - **Soundness:** `DirSlot` (28 bytes), `SharedClone` (16 bytes),
     `PartialClone` (24 bytes), `u32`, and `u8` are integer-only types with
     compile-time zero-padding assertions (`write_zero_pad_pod`); string chunks
     contain exclusively valid UTF-8 `&str` bytes written by this process.
   - **Copy-on-write and `Tree::clone`:** `Tree::clone` becomes O(1) (`Arc::clone`)
     for every spilled buffer and chunk. If a tree is later mutated (for example
     `reorder` on a Bytes ↔ Files toggle), `Buf::make_mut_slice` copies `dirs`
     lazily back to RAM once without writing a single extra byte to disk, while
     unchanged `leaves` and `names` chunks stay mapped read-only.
   - **Why `dirs` is not spilled during `walk_tree`:** `relayout`, `aggregate`,
     and `classify_at` perform parallel in-place permutations and updates across
     `dirs`. Spilling `dirs` before finalization would either require read-write
     `mmap` (`SIGBUS` risk on `ENOSPC`) or external multi-pass sorting with
     3–4× write amplification.

### Smart, default-on write budget & host-RAM activation

`SpillPolicy::Auto(SpillBudget::default())` is the default: normal scans that
fit comfortably in RAM write **0 bytes** and never open a scratch file, while
large scans or scans under OS memory pressure automatically activate Stage 1
and Stage 2 spilling inside five explicit guardrails:

| Parameter | Default | Justification |
| --- | --- | --- |
| `min_spill_bytes` | **64 MiB** | Hard lower floor even under critical OS memory pressure (and deterministic trigger in `SpillPolicy::Bounded`). Under `Normal` pressure, `Auto` uses host-RAM watermarks (`min(total/32, 1 GiB, avail/4)` for Stage 1 leaves; `min(total/16, 2 GiB, avail/3)` for Stage 2 total tree) so normal 1 TB scans stay 100% in RAM (**0 bytes written**). |
| `max_write_bytes` | **16 GiB** | Hard per-scan ceiling across Stage 1 + Stage 2 — sized for 20 TB-scale drives (~4.6–6 GiB spilled with ~3× headroom) while live free-space guardrails scale the effective cap down on tighter disks. |
| `min_free_bytes` | **4 GiB** | Hard free-space floor; a full or nearly full disk immediately falls back to RAM without creating a file. |
| `min_free_percent` | **5%** | Prevents writing onto a large volume that is already >95% full. On macOS, evaluated against Finder's available capacity including purgeable space (`kCFURLVolumeAvailableCapacityForImportantUsageKey`), sharing the per-volume 1-minute CacheDelete refresh budget with a conservative mid-scan carry-forward. |
| `max_free_divisor` | **10** | Never allocates more than 10% of currently available free space (`available / 10`). |

### Where it writes and why

- Self-configures a local, real-disk ephemeral scratch directory automatically:
  tries `std::env::temp_dir()`, then platform fallbacks (`/var/tmp` and
  `XDG_CACHE_HOME` / `~/.cache` on Linux; `/tmp` and `~/Library/Caches` on
  macOS) when earlier candidates live on RAM-backed or remote filesystems.
- **RAM-backed & remote mount exclusion:**
  - Linux checks `/proc/self/mounts` (`tmpfs`, `ramfs`, `devtmpfs`, `zram`,
    plus `nfs`/`smb`/`cifs`/`sshfs`/etc.) and skips straight to `/var/tmp`.
  - macOS checks `statfs` (`MNT_LOCAL` and filesystem type).
  - Windows checks `GetDriveTypeW` (rejecting RAM disks, network drives, and
    removable/CD-ROM drives).
- **Immediately unlinked (`tempfile::tempfile_in`):**
  - Unix: `O_CREAT | O_EXCL` + immediate `unlink()`, and the writable fd is
    closed right after `mmap(PROT_READ)`. A crash or `SIGKILL` leaks **zero**
    files; unlinked inodes are not pinned by APFS local Time Machine snapshots;
    private filenames never appear under a predictable path.
  - Windows: `FILE_SHARE_NONE | FILE_ATTRIBUTE_TEMPORARY |
    FILE_FLAG_DELETE_ON_CLOSE`.

### Ephemeral scratch file vs persistent scan cache (`disktree 1.5.0`)

Spill files stay **strictly ephemeral scratch files deleted on drop/exit**,
rather than doubling as an on-disk scan cache:

1. **Full-disk & APFS snapshot conflict:** Persisting multi-gigabyte caches on
   the volume being cleaned consumes space the user is trying to reclaim and
   gets pinned for up to 24 hours by APFS local snapshots.
2. **Privacy at rest:** A persistent cache leaves every filename on the disk
   readable on disk after PwrDisk exits.
3. **Removal safety & staleness (invariants 11 & 12):** A persistent cache must
   never become the actionable tree without fresh verification, and cache
   invalidation adds substantial surface area. PwrDisk already persists compact
   usage reports (`usage_report.rs`) for cross-run history.
4. **Layout independence:** Ephemeral same-process mappings carry zero on-disk
   schema/versioning burden. A future opt-in persistent snapshot format can
   build directly on these same compact buffers by adding a versioned header,
   load-time validation, and a trailer for the remaining ~3–6% side/overflow
   tables.

### Full-disk (zero bytes free) & `ENOSPC` fallback

- **Zero bytes free (`available == 0`):** `effective_write_cap` fails
  immediately with `SpillFallback::LowFreeSpace` before any file is opened — 0
  files created, 0 bytes written, identical tree to `SpillPolicy::Off`.
- **Mid-scan `ENOSPC` or shrinking free space (checked every 32 MiB):** Stage 1
  recovers the already-committed prefix from the open unlinked fd back into RAM
  and closes the fd immediately, releasing **100% of scratch disk blocks** while
  continuing the scan in RAM with zero error.
- **Stage 2 `ENOSPC`:** Drops the unlinked Stage 2 file immediately and leaves
  the in-RAM `nodes` and clone `Vec`s untouched.
- **Invariants preserved:** Totals remain derived in `finish_tree`, marks remain
  keyed by absolute path, every path/mark/removal/MCP API works identically, and
  no partial or provisional tree can ever become the actionable tree (invariant
  11).

### macOS allocator behavior (`MallocLargeCache`)

During macOS benchmarking, we observed that Apple `libmalloc`'s
`MallocLargeCache` (enabled by default) retains freed large allocations inside
the process's `ri_phys_footprint` instead of unmapping them immediately:

- A direct `libmalloc` probe confirmed that `malloc_zone_pressure_relief(NULL, 0)`
  releases `0.0 MiB` from a freed 200 MiB allocation cached in `MallocLargeCache`
  until OS memory pressure triggers reclamation.
- An earlier attempt backed growable buffers with custom anonymous `mmap`
  (`AnonVec`), which regressed peak memory by +858 MiB and added 10–21% runtime
  on pre-compaction growable buffers because macOS has no `mremap`.
- `SpillPolicy::Bounded` keeps standard `Vec` / `String` during scans and calls
  `crate::macos::release_unused_memory()` (`malloc_zone_pressure_relief(NULL, 0)`)
  on macOS (and `malloc_trim(0)` on glibc Linux) every 32 MiB of dropped Stage 1
  chunks and after Stage 2. Because PR #190's compact `dirs` (~199 MiB) and
  4 MiB chunks sit below `MallocLargeCache`'s ~400–512 MiB cap, default macOS
  runs hold ~408–519 MiB in `MallocLargeCache` until OS memory pressure, while
  running with `MallocLargeCache=0` drops steady `ri_phys_footprint` immediately
  to **57.5 MiB** (-93.9%) on `/` and **17.2 MiB** (-90.4%) on worktrees.

---

## 3. Prototype Measurements (on PR #190 compact storage)

Measured on macOS (Apple M5 Max, 18 cores, 64 GiB, APFS) under a dedicated
full-machine 18-CPU checkout using `crates/disktree-core/examples/scan_bench.rs`
under `/usr/bin/time -l` (plus `proc_pid_rusage` for `ri_phys_footprint`,
`ri_lifetime_max_phys_footprint`, and `ri_diskio_byteswritten`) and
`crates/disktree-core/examples/tree_memory.rs`. Every sample runs in a fresh
process.

### Whole-disk `/` measurements (~49.1M entries: 41.66M files / 7.45M dirs)

Real ~2.65 TB APFS startup volume (logical compact tree storage **697.5 MiB**
with clone accounting off, **781.4 MiB** with APFS clone accounting on). Both
Stage 1 and Stage 2 fit well inside the default **2 GiB** `max_write_bytes` cap
(`fallback=None`).

#### Whole disk `/` — clone accounting off (`BENCH_NOCLONE=1`)

| Mode | Scan time | Steady `phys_footprint` | Peak `phys_footprint` | VFS writes (`diskio_written`) | Spilled / Storage | Block outputs | Free tree |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `Off` (default) | 130.4 s | **857.6 MiB** | **857.6 MiB** | **0.0 MiB** | 0 / 697.5 MiB | 0 | 0.006 s |
| `Bounded` — Stage 1 (`leaves`) | 135.0 s (+3.5%) | **434.4 MiB** (-49.3%) | **461.9 MiB** (**-46.1%**) | **382.5 MiB** (7.8 MiB/M) | 398.4 / 715.7 MiB (55.7%) | 0 | 0.008 s |
| `Bounded` — Two-stage (default `2 GiB` cap) | 133.0 s (+2.0%) | **408.1 MiB** (-52.4%) | **459.0 MiB** (**-46.5%**) | **681.8 MiB** (13.9 MiB/M) | **691.9 / 712.3 MiB (97.1%)** | 0 | 0.009 s |

#### Whole disk `/` — default macOS scan (APFS clone accounting on)

| Mode | Scan time | Steady `phys_footprint` | Peak `phys_footprint` | VFS writes (`diskio_written`) | Spilled / Storage | Block outputs | Free tree |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `Off` (default) | 162.2 s | **946.8 MiB** | **1,021.1 MiB** | **0.0 MiB** | 0 / 781.4 MiB | 0 | 0.008 s |
| `Bounded` — Stage 1 (`leaves`) | **160.6 s** (-0.9%) | **445.5 MiB** (-52.9%) | **573.6 MiB** (**-43.8%**) | **416.2 MiB** (8.5 MiB/M) | 439.7 / 806.2 MiB (54.5%) | 0 | 0.007 s |
| `Bounded` — Two-stage (default `2 GiB` cap) | **160.5 s** (-1.0%) | **519.2 MiB** (-45.2%) | **596.3 MiB** (**-41.6%**) | **740.1 MiB** (15.1 MiB/M) | **758.9 / 807.7 MiB (94.0%)** | 0 | 0.010 s |
| `Bounded` — Two-stage (`MallocLargeCache=0`) | **159.5 s** (-1.7%) | **57.5 MiB** (**-93.9%**) | **499.5 MiB** (**-51.1%**) | **729.4 MiB** (14.9 MiB/M) | **758.0 / 806.8 MiB (94.0%)** | 0 | 0.010 s |

*(Spill breakdown on clones-on `/` two-stage: `677.6 MiB` `dirs` + `leaves`,
`62.5 MiB` `names`, `18.8 MiB` `allocations` = `758.9 MiB` of `807.7 MiB`; the
remaining ~49 MiB is `SharingTable`, `DirSharings`, and sparse overflow maps.
`/usr/bin/time -l` reported `0 block output operations` across all runs because
short-lived unlinked spill files stayed in the OS buffer cache and were unlinked
before SSD writeback, while `ri_diskio_byteswritten` recorded every VFS byte
written.)*

### Agent worktrees (~16.3M entries: 14.33M files / 2.01M dirs)

#### `scan_bench`

| Mode | Scan time | Steady `phys_footprint` | Peak `phys_footprint` | VFS writes (`diskio_written`) | Spilled / Storage | Block outputs | Free tree |
| --- | --- | --- | --- | --- | --- | --- | --- |
| No clones — `Off` | 41.3 s | **178.6 MiB** | **178.6 MiB** | 0.0 MiB | 0 / 147.8 MiB | 0 | 0.000 s |
| No clones — `Stage 1` (`leaves`) | 44.4 s (+7.7%) | **94.4 MiB** (-47.1%) | **94.4 MiB** (-47.1%) | 87.9 MiB | 87.9 / 153.6 MiB | 0 | 0.001 s |
| No clones — `Two-stage` | 44.0 s (+6.5%) | 98.2 MiB (-45.0%) | 98.2 MiB (-45.0%) | 145.0 MiB | 152.2 / 153.5 MiB (99.2%) | 0 | 0.002 s |
| No clones — `Two-stage` (`MallocLargeCache=0`) | 59.0 s | **17.2 MiB** (**-90.4%**) | **83.0 MiB** (**-53.5%**) | 136.4 MiB | 152.1 / 153.4 MiB (99.2%) | 0 | 0.004 s |
| Clones ON — `Off` | 51.1 s | **256.3 MiB** | **260.9 MiB** | 0.0 MiB | 0 / 180.9 MiB | 0 | 0.000 s |
| Clones ON — `Stage 1` (`leaves`) | 51.2 s (+0.1%) | **139.6 MiB** (-45.5%) | **152.8 MiB** (-41.4%) | 97.9 MiB | 105.6 / 186.7 MiB | 0 | 0.001 s |
| Clones ON — `Two-stage` | 65.3 s | 142.1 MiB (-44.6%) | 184.5 MiB (-29.3%) | 170.8 MiB | 174.7 / 186.7 MiB (93.6%) | 0 | 0.005 s |

#### `tree_memory` — scan + `clone` + `reorder(Files)` + `aggregate` + `classify` + drop (clones ON)

| Mode | Scan time | Post-scan footprint (peak) | Post-`clone`+`reorder` footprint (peak) | `copy` | `reorder` | `aggregate` | `drop` (scanned tree) | Major/minor drop faults |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `Off` | 57.1 s | 262 MiB (264 MiB) | 496 MiB (629 MiB) | 0.01 s | 0.60 s | 1.50 s | 0.002 s | 0 / 0 |
| `Bounded` (`stage1`) | 54.0 s | 149 MiB (158 MiB) | 350 MiB (444 MiB, -29.4%) | 0.01 s | 0.58 s | 1.57 s | 0.001 s | 0 / 0 |
| `Bounded` (`two-stage`) | **52.8 s** | **121 MiB** (160 MiB) | **259 MiB** (**343 MiB**, **-45.5%**) | **0.00 s** | **0.57 s** | 1.79 s | 0.002 s | 0 / 0 |

### Fallback and correctness verification

Covered by unit, fault-injection, and 128-case `proptest` differential tests in
`crates/disktree-core/src/index/spill.rs` and `spill_tests.rs`:

- Zero bytes free (`available == 0`), below `min_free_bytes`, and below
  `min_free_percent` → 0 files created, 0 bytes written, identical tree to `Off`
  (including an end-to-end `scan::scan` test).
- macOS Finder/reclaimable capacity (`native.available` including purgeable
  space) and conservative mid-scan carry-forward during CacheDelete's 1-minute
  refresh cooldown → verified by unit and `proptest` bounds tests.
- Mid-scan `ENOSPC` during Stage 1 streaming → lossless rollback to RAM, unlinked
  fd closed (`names_spilled_bytes == 0`), exact oracle parity.
- Stage 2 `ENOSPC` during `seal_cold_buffers` → keeps `nodes` and clone tables in
  RAM, closes Stage 2 unlinked file, exact oracle parity.
- Open failure, missing scratch directory, and Linux `tmpfs`/`ramfs` mount
  detection → clean fallback with 0 bytes written.
- Tight `max_write_bytes` → hard invariant `bytes_written <= max_write_bytes`,
  record-boundary `[prefix | tail]` split, exact oracle parity.
- `Tree::clone`, `reorder` (copy-on-write writing 0 extra bytes),
  `Builder::copy_named` (`absorb`), and `treemap::layout` parity against the
  in-RAM oracle.

### Post-merge verification on final PR #188 + PR #190 HEAD (`3bc8813`)

Re-measured after PR #188's final review and model-hunt fixes under a dedicated
full-machine 18-CPU checkout (default macOS scan, APFS clone accounting on):

#### Whole disk `/` (~43.27M entries: 36.54M files / 6.73M dirs)

| Mode | Scan time | Steady `phys_footprint` | Peak `phys_footprint` | VFS writes (`diskio_written`) | Spilled / Storage | Block outputs |
| --- | --- | --- | --- | --- | --- | --- |
| `Off` (default) | 197.8 s | **769.7 MiB** | **957.0 MiB** | **0.0 MiB** | 0 / 722.8 MiB | 0 |
| `Bounded` — Stage 1 (`leaves`) | **166.0 s** | **481.0 MiB** (-37.5%) | **558.2 MiB** (**-41.7%**) | **371.0 MiB** (8.6 MiB/M) | 403.7 / 746.8 MiB (54.1%) | 0 |
| `Bounded` — Two-stage (default `2 GiB` cap) | **175.2 s** | **567.9 MiB** (-26.2%) | **577.8 MiB** (**-39.6%**) | **680.0 MiB** (15.7 MiB/M) | **705.0 / 750.5 MiB (93.9%)** | 0 |

*(Two-stage breakdown on `/`: `623.9 MiB` `dirs` + `leaves`, `62.3 MiB` `names`,
`18.7 MiB` `allocations`, `fallback=None` — ~34% of the 2 GiB cap even when raw
`df` free space was 12 GiB because macOS Finder reclaimable headroom was used.)*

#### Agent worktrees (~14.19M entries: 12.43M files / 1.75M dirs, clones ON)

- **`scan_bench`:** `Off` **193.0 MiB** steady / **198.5 MiB** peak (`44.6 s`) →
  `Stage 1` **119.7 MiB** (-38.0%) / **119.7 MiB** (-39.7%, `87.7 MiB` written) →
  `Two-stage` **110.1 MiB** (-43.0%) / **113.5 MiB** (-42.8%, `147.1 MiB`
  written, `151.1 / 161.9 MiB` = 93.3% spilled) → `Two-stage (MallocLargeCache=0)`
  **22.8 MiB** steady (**-88.2%**) / **91.7 MiB** peak (**-53.8%**); `0` block
  outputs across all runs.
- **`tree_memory` (`clone` + `reorder(Files)` + `aggregate` + `classify`):**
  `Off` post-scan `209 MiB` / post-reorder peak **534 MiB** → `Stage 1`
  `110 MiB` / **373 MiB** (-30.1%) → `Two-stage` `107 MiB` / **300 MiB**
  (**-43.8%**, `147 MiB` written, `0` extra writes during `clone`/`reorder`,
  `0` major drop faults).

---

## 4. 20 TB-Scale Architecture & Benchmarks

### 20 TB-scale cliffs resolved

- **16 GiB inline spillable leaf chunks:** 8-byte-aligned `BlockLoc` offsets
  expand inline `ChunkedBytes` capacity from 512 chunks (2 GiB) to **4,096
  chunks (16 GiB)** while keeping `DirSlot` at 28 bytes and `BlockLoc` at 4
  bytes (`CONTAINER_VERSION` bumped 1 → 2).
- **Lazy leaf sorting on `reorder(Metric::Files)`:** `reorder_compact` no
  longer eagerly unpacks and repacks every multi-leaf directory into RAM;
  `Children::get` / `Children::iter` lazily sort only the visited directory's
  direct leaves on demand when its packed block lacks `BLOCK_SORTED_FILES`.
- **Expanded Stage 2 & dedup tables:** Stage 2 also spills `Records::links`,
  `SharingTable::simple`, `SharingTable::compact`, and `DirSharings`;
  `Records::REUSED` raised to 16M (`1 << 24`) for 20 TB APFS clone group counts;
  `NameDict::intern_dir` uses `try_push_inline` so overflow never leaks;
  `visited_dirs`, `clone_cache`, and single-root `Seen` clear early; `relayout`'s
  permutation buffer uses `Buf::filled` (`AnonVec` on macOS).

### Measured 1 TB real drive + 20 TB-shaped synthetic benchmarks (Apple M2 Max, 32 GiB RAM, 12 CPUs)

- **Real 1 TB APFS drive (`/` — 994.66 GB, 12.14M files, 2.31M dirs) under default `SpillPolicy::Auto`:**
  `76.20 s`, `416.8 MiB` steady / `428.2 MiB` peak, **`0.00 MiB` spilled / `0.00 MiB` written** (`fallback=None`).
- **20 TB-shaped synthetic stress benchmark (`46.01M` dirs, `246.53M` files = `292.55M` entries, 20.1M allocations, 6.0M sharings):**

| Mode | Wall time | Peak footprint | Steady footprint | Post-`reorder(Files)` peak / steady | Spilled / written (write amp) | Treemap root / zoom2 | `reorder(Files)` | Drop / leftover files |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `Off` (RAM only) | `132.70 s` | `5,853.8 MiB` | `4,682.7 MiB` | `6,166.3 / 5,325.1 MiB` | `0 / 0 MiB` | `14.8 / 13.9 ms` | `2.01 s` (`0 MiB` I/O) | `0.104 s` / `0` |
| **`Auto` (default)** | **`137.45 s` (+3.6%)** | **`3,004.4 MiB` (-48.7%)** | **`67.5 MiB` (-98.6%)** | **`3,004.4 / 1,990.5 MiB`** | **`4,593.3 / 4,593.7 MiB` (`1.000×`)** | **`18.2 / 11.3 ms`** | **`2.11 s` (`0 MiB` I/O)** | **`0.150 s` / `0`** |

---

## 5. Observability, CLI & Environment Overrides

Disk spilling is self-configuring and automatic by default with **no manual
spill-directory or budget controls in `Settings › General`**:

- **Observability:**
  - `Settings › Diagnostics` reports privacy-safe spill status (`Auto (kept in
    RAM)`, `Auto (4.5 GiB spilled, 4.5 GiB written)`, `Off`, etc.) — never a
    scratch directory path.
  - Scan completion logs in `main.log` include the same privacy-safe summary.
- **CLI flags (`pwrdisk` and `pwrdisk report`):**
  - `--disk-spill` / `--disk-spill=bounded`: force deterministic bounded spill.
  - `--disk-spill=auto`: select automatic memory-pressure / watermark spill.
  - `--no-disk-spill` / `--disk-spill=off`: force all-in-RAM for this launch.
  - `--spill-dir DIR`: explicit local scratch directory override.
  - Preserved across `restart_as_administrator` (`restart_args`).
- **Environment variables (optional power-user / test overrides):**
  - `PWRDISK_SPILL=auto|bounded|off`, `PWRDISK_SPILL_DIR`,
    `PWRDISK_SPILL_MAX_MB`, `PWRDISK_SPILL_MIN_MB`.
- **Privacy & SSH safety:**
  - `RemoteScan` strips `ScanOptions::spill` to `Off` on the SSH wire request
    so local scratch paths never leave the client, while applying the client's
    local spill policy when building the received tree.

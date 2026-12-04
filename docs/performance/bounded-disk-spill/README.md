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
2. **Never repeat full paths or serialize JSON/NDJSON.** PwrDisk already stores
   single-component names once (~20 B/entry) in a flat UTF-8 buffer and
   index-addressed 64-byte `Slot`s.
3. **Never write compressed formats that require full-file gunzip scans to read
   back.** Read-only `mmap` of exact flat buffers gives O(1) random access and
   lets the OS page cache handle residency and eviction.
4. **Never persist multi-gigabyte scan history on the boot volume by default.**
   Unlinked ephemeral files avoid APFS snapshot pinning and crash residue.

---

## 2. PwrDisk Bounded-Write Spill Design

### Baseline memory anatomy & coordination with in-RAM compaction

PwrDisk v0.27.1 holds a scanned tree in a small set of flat, index-addressed
buffers (`crates/disktree-core/src/index.rs`, `index/records.rs`):

- `nodes: Vec<Slot>` — 64 B/node (zero struct padding): ~3.07 GiB at 51.5M
  entries (43.8M files / 7.7M dirs).
- `names: String` — length-prefixed single-component UTF-8 (~20 B/node):
  **~1.03 GiB** at 51.5M entries.
- `allocations: Records` (`SharedClone` 16 B interned, `PartialClone` 24 B,
  `Linked` 16 B, `Full` 96 B) + `sharings: Vec<Sharing>` + `both`: ~0.95 GiB
  delta when APFS clone accounting is enabled.

A complementary effort is shrinking the in-RAM `Slot` and side-table layout by
~80%. Notice that **entry names are incompressible UTF-8 entropy**: once `Slot`
shrinks from 64 B toward ~12–16 B, `names` (~20 B/node) grows from ~22% of the
tree to **55–65% of total tree memory**. Spilling at the buffer abstraction
layer (`NamesBuf` and `Buf<T: SpillPod>`) stays 100% orthogonal to whatever
in-RAM record layout lands, and immediately carries the new smaller `Slot`s into
Stage 2 as well.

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

### Explicit write budget & justification

`SpillPolicy::Off` is the default (zero writes, zero behavior change).
`SpillPolicy::Bounded(SpillBudget)` enforces five explicit guardrails:

| Parameter | Default | Justification |
| --- | --- | --- |
| `min_spill_bytes` | **32 MiB** | Small/medium scans (~< 1.5M entries) stay 100% in RAM and write **0 bytes**. |
| `max_write_bytes` | **2 GiB** | Hard per-scan ceiling across Stage 1 + Stage 2. At ~20–25 MiB per 1M entries for `names`, Stage 1 fits a 51.5M-entry whole-disk scan (~1.03 GiB) with ~1 GiB to spare; Stage 2 fits today's 17.7M-entry worktrees (~1.5 GiB total) and will also fit a 51.5M-entry `/` scan (~1.8 GiB total) once in-RAM compaction shrinks `Slot` by ~80%. Compared to typical NVMe TBW ratings (300–1,200 TBW), a 2 GiB worst-case cap is < 0.0007% of drive endurance per whole-disk scan and 2–3× smaller than diskhound's single-scan writes. |
| `min_free_bytes` | **4 GiB** | Hard free-space floor; a full or nearly full disk immediately falls back to RAM without creating a file. |
| `min_free_percent` | **5%** | Prevents writing onto a large volume that is already >95% full. On macOS, evaluated against Finder's available capacity including purgeable space (`kCFURLVolumeAvailableCapacityForImportantUsageKey`), sharing the per-volume 1-minute CacheDelete refresh budget with a conservative mid-scan carry-forward. |
| `max_free_divisor` | **10** | Never allocates more than 10% of currently available free space (`available / 10`). |

### Where it writes and why

- Defaults to `std::env::temp_dir()` (overridable via `SpillBudget::dir` for
  operators who want to point scratch space at a secondary internal drive).
- **Linux `tmpfs`/`ramfs` exclusion:** checks `/proc/self/mounts`
  (`is_memory_backed_mount`) and refuses to "spill" onto a RAM-backed filesystem
  (which would copy RAM into RAM while paying syscall overhead), falling back
  with `SpillFallback::MemoryBackedFs`.
- **Never auto-selects removable or network volumes:** an unplugged USB drive or
  dropped SMB/NFS mount under an active `mmap` raises `SIGBUS`.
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
   schema/versioning burden while the sister thread compacts `Slot`.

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

### macOS allocator discovery (`malloc_zone_pressure_relief`)

During macOS benchmarking, we observed that Apple `libmalloc`'s
`MallocLargeCache` (enabled by default) retains freed multi-hundred-MiB `Vec`s
inside the process's `ri_phys_footprint` instead of unmapping them immediately:
dropping a 123 MiB `Vec<Slot>` after Stage 2 left `ri_phys_footprint` unchanged
at 176 MiB until `MallocLargeCache=0` dropped it to 5.9 MiB.

An initial attempt backed spillable growable buffers with custom anonymous
`mmap` buffers (`AnonVec`). On the 50M-entry whole-disk scan, that regressed
peak memory by +858 MiB and added 10–21% runtime whenever a buffer grew or fell
back to RAM, because macOS has no `mremap` (so doubling 2 GiB → 4 GiB had to
duplicate and copy the entire buffer in physical RAM).

Instead, `SpillPolicy::Bounded` keeps standard `Vec` / `String` during scans
(preserving `libmalloc`'s zero-copy VM remapping and zero-overhead `LowFreeSpace`
fallback) and calls `malloc_zone_pressure_relief(NULL, 0)` on macOS (and
`malloc_trim(0)` on glibc Linux) after shrinking the initial Stage 1 staging
buffer or dropping spilled Stage 2 `Vec`s. On the 50.2M-entry whole-disk scan,
that immediately returns >3.1 GiB to the OS (`4,685 → 471 MiB` steady
footprint) with zero fallback peak regression.

---

## 3. Prototype Measurements

Measured on macOS (Apple Silicon, APFS, default allocator) using
`crates/disktree-core/examples/scan_bench.rs` under `/usr/bin/time -l` (plus
`proc_pid_rusage` for `ri_phys_footprint`, `ri_lifetime_max_phys_footprint`, and
`ri_diskio_byteswritten`) and `crates/disktree-core/examples/tree_memory.rs`.

Workload: a synthetic **2,000,000-file / 10,101-directory** APFS-cloned tree
(100 clones of 20,000 files; logical tree storage **174.4 MiB**: 51.7 MiB packed
names, 122.7 MiB `nodes`, 0.3 MiB interned `SharedClone` records). Three rotated
fresh-process rounds per mode after one dentry warmup pass.

### `scan_bench` — clone accounting off (`BENCH_NOCLONE=1`, median of 3 runs)

| Mode | Scan time | Steady `phys_footprint` | Peak `phys_footprint` | Logical writes (`diskio_written`) | Write amp | Free tree |
| --- | --- | --- | --- | --- | --- | --- |
| `Off` (default) | 2.81 s | **192.1 MiB** | **192.2 MiB** | **0.0 MiB** | — | 0.000 s |
| `Bounded` — Stage 1 (`names` only) | 2.86 s (+1.8%) | **137.5 MiB** (-28.4%) | **160.7 MiB** (-16.4%) | **51.7 MiB** (25.7 MiB/M entries) | **1.00×** | 0.002 s |
| `Bounded` — Two-stage (`names + nodes`) | 2.93 s (+4.3%) | **14.8 MiB** (**-92.3%**) | **160.5 MiB** (-16.5%) | **174.4 MiB** (86.8 MiB/M entries) | **1.00×** | 0.003 s |

### `scan_bench` — default macOS scan (APFS clone accounting on, median of 3 runs)

| Mode | Scan time | Steady `phys_footprint` | Peak `phys_footprint` | Logical writes (`diskio_written`) | Write amp | Free tree |
| --- | --- | --- | --- | --- | --- | --- |
| `Off` (default) | 7.23 s | **265.2 MiB** | **265.3 MiB** | **0.0 MiB** | — | 0.000 s |
| `Bounded` — Stage 1 (`names` only) | 7.05 s (-2.5%) | **211.2 MiB** (-20.4%) | **211.2 MiB** (-20.4%) | **51.7 MiB** (25.7 MiB/M entries) | **1.00×** | 0.002 s |
| `Bounded` — Two-stage (`names + nodes`) | 7.37 s (+1.9%) | **88.6 MiB** (**-66.6%**) | **211.7 MiB** (-20.2%) | **174.7 MiB** (87.0 MiB/M entries) | **1.00×** | 0.002 s |

*(The remaining ~73 MiB in `clones-on` two-stage is temporary APFS
`clone_cache` / `sharing::refresh` allocator working set retained in
`MallocLargeCache`; all 174.7 MiB of tree buffers are spilled. `/usr/bin/time -l`
reported `0 block output operations` across all runs because short-lived
unlinked spill files stayed in the OS buffer cache and were unlinked before SSD
writeback, while `ri_diskio_byteswritten` recorded every VFS byte written.)*

### `tree_memory` — scan + `clone` + `reorder(Files)` + `aggregate` + `classify` + drop (clones on)

| Mode | Post-scan footprint | Post-`clone`+`reorder` footprint | `copy` | `reorder` | `drop` (scanned tree) | Major/minor drop faults |
| --- | --- | --- | --- | --- | --- | --- |
| `Off` | 272 MiB | 455 MiB | 0.01 s | 0.00 s | 0.000 s | 0 / 0 |
| `Bounded` (`names`) | 206 MiB (-24%) | 356 MiB (-22%) | 0.01 s | 0.00 s | 0.003 s | 0 / 0 |
| `Bounded` (`two-stage`) | 80 MiB (-71%) | 240 MiB (-47%) | 0.00 s | 0.01 s | 0.003 s | 0 / 0 |

### Whole-disk `/` measurements (Apple Silicon, APFS, ~50.2M entries)

Measured in fresh processes on a real ~2.65 TB APFS startup volume
(**42.6M–42.9M files, 7.58M–7.61M directories**; logical tree storage
**4.20 GiB** with clone accounting off, **4.51 GiB** with APFS clone accounting
on) using `scan_bench` under `/usr/bin/time -l`.

#### Whole disk `/` — clone accounting off (`BENCH_NOCLONE=1`)

| Mode | Scan time | Steady `phys_footprint` | Peak `phys_footprint` | VFS writes (`diskio_written`) | Spill breakdown | Write amp | Block outputs | Free tree |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `Off` (default) | 147.7 s | **4,685.1 MiB** | **4,685.1 MiB** | **0.0 MiB** | — | — | 0 | 0.05 s |
| `Bounded` (default `2 GiB` cap) | 158.9 s (+7.6%) | **3,648.8 MiB** (-22.1%) | **3,649.2 MiB** (-22.1%) | **993.9 MiB** (19.8 MiB/M) | Stage 1 names `1,004.0 MiB`; nodes skipped (`BudgetReached`) | **1.00×** | 0 | 0.10 s |
| `Bounded` (`6 GiB` cap, full two-stage) | 153.9 s (+4.2%) | **471.2 MiB** (**-89.9%**) | **3,653.1 MiB** (-22.0%) | **4,171.4 MiB** (83.1 MiB/M) | Stage 1 names `1,004.0 MiB` + Stage 2 nodes `3,180.3 MiB` (`None`) | **1.00×** | 0 | 0.08 s |

#### Whole disk `/` — default macOS scan (APFS clone accounting on)

| Mode | Scan time | Steady `phys_footprint` | Peak `phys_footprint` | VFS writes (`diskio_written`) | Spill breakdown | Write amp | Block outputs | Free tree |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `Off` (default) | 184.8 s | **5,598.4 MiB** | **5,598.4 MiB** | **0.0 MiB** | — | — | 0 | 0.06 s |
| `Bounded` (default `2 GiB` cap) | 191.6 s (+3.7%) | **4,609.1 MiB** (-17.7%) | **4,609.1 MiB** (-17.7%) | **1,013.9 MiB** (20.2 MiB/M) | Stage 1 names `1,004.2 MiB` + allocs `23.6 MiB`; nodes skipped (`BudgetReached`) | **1.00×** | 0 | 0.09 s |

*(With today's 64-byte `Slot`, the default `2 GiB` cap cuts whole-disk peak and
steady footprint by ~1.0 GiB while writing ~20 MiB per million entries — over
10× less than diskhound. Once the complementary ~80% in-RAM compaction shrinks
`nodes` from ~3.18 GiB to ~0.7–0.8 GiB, both Stage 1 and Stage 2 fit inside the
default `2 GiB` cap, delivering the ~90% steady-footprint reduction with ≤ 2 GiB
worst-case writes.)*

### Projected scaling to 17.7M- and 51.5M-entry trees (under the 2 GiB cap)

| Tree | Entries | Today `Off` peak (no clones) | Two-stage today (`Slot` = 64 B) | Two-stage after ~80% `Slot` compaction (`Slot` ≈ 16 B) |
| --- | --- | --- | --- | --- |
| Agent worktrees | 17.7M | 1.55 GiB | Stage 1 + 2 both fit (~1.48 GiB written): peak ~1.2 GiB, steady **< 0.1 GiB** | Stage 1 + 2 (~0.65 GiB written): peak ~0.35 GiB, steady **< 0.05 GiB** |
| Whole disk `/` | 51.5M | 4.65 GiB | Stage 1 spills ~1.03 GiB `names` (Stage 2 skips 3.1 GiB `nodes` via 2 GiB cap): peak & steady **~3.6 GiB** (-22%) | Stage 1 (~1.03 GiB) + Stage 2 (~0.80 GiB) both fit (~1.83 GiB ≤ 2 GiB): peak **~0.9 GiB**, steady **< 0.1 GiB** |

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

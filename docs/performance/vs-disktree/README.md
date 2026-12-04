# PwrDisk and disktree, measured side by side

What the README's comparison table rests on. Measured 2026-12-03 on an
Apple M5 Max (18 cores, 64 GiB, APFS), macOS 27.2: PwrDisk `cbe4edf`
(v0.27.1) and `bf7c6b3` (v0.18.0) against disktree `9b18b27`, the commit
PwrDisk forked from. disktree's `main` has since rewritten its scanner
(`73bdbb3`, "release 1.5.0", not yet a GitHub release); see
[disktree 1.5.0](#disktree-150) below.

## How

One small program, compiled against each tree's `disktree-core`, scans a
path with `ScanOptions::default()`, then times dropping the tree. It is the
same source in every tree. `/usr/bin/time -l` gives the process's peak
memory footprint and the CPU time spent in the program (user) and in
the kernel on its behalf (system). Every run is a fresh process.

```rust
use std::time::Instant;
fn main() -> std::io::Result<()> {
    let root = std::path::PathBuf::from(std::env::args_os().nth(1).unwrap());
    let mut options = disktree_core::scan::ScanOptions::default();
    // PwrDisk only: BENCH_NOCLONE=1 turns off APFS clone accounting.
    if std::env::var_os("BENCH_NOCLONE").is_some() {
        options.apfs_clone_metadata = false;
    }
    let t = Instant::now();
    let tree = disktree_core::scan::scan(&root, options)?;
    let scan = t.elapsed().as_secs_f64();
    let t = Instant::now();
    drop(tree);
    println!("scan_s={scan:.2} free_s={:.3}", t.elapsed().as_secs_f64());
    Ok(())
}
```

Each tree was scanned three times per build, the order of the builds
rotated each round. A run started only with no compiler or other scan
running and the CPU at least 75% idle, and none overlapped one. The disk is
in use, so file counts drift by a few hundred between runs; the builds are
compared only within this one session. The trees have grown since the
first comparison (2026-11-05), so these numbers do not line up with it.

## The whole disk: 44 million files

`/`, as either app's "whole disk" scans it: about 43.8 million files and
7.7 million directories.

| build | scan | peak memory | free the tree | CPU, user / system |
| --- | --- | --- | --- | --- |
| disktree | 138.3 / 138.2 / 140.6 s | 6.37 GiB | 1.32–1.37 s | 40 / 1,492–1,497 s |
| PwrDisk 0.27, clone accounting off | 137.7 / 139.0 / 136.9 s | **4.65 GiB** | **0.04 s** | 46 / 986–998 s |
| PwrDisk 0.27, default (clone accounting on) | 166.9 / 164.7 / 167.6 s | 5.60 GiB | **0.04 s** | 61–62 / 1,188–1,206 s |
| PwrDisk 0.18, default | 176.2 / 171.3 / 169.5 s | 5.59–5.61 GiB | 0.04–0.06 s | 65–66 / 1,241–1,270 s |

## Agent worktrees: 15 million files

A directory of agent git worktrees: about 15.5 million files and 2.2
million directories. Most files are APFS clones.

| build | scan | peak memory | free the tree | CPU, user / system |
| --- | --- | --- | --- | --- |
| disktree | 42.3 / 42.4 / 42.3 s | 2.19 GiB | 0.43–0.57 s | 12 / 465–466 s |
| PwrDisk 0.27, clone accounting off | 40.7 / 41.5 / 41.4 s | **1.55 GiB** | **0.000 s** | 14 / 296–301 s |
| PwrDisk 0.27, default (clone accounting on) | 49.7 / 49.3 / 49.6 s | 2.03 GiB | **0.000 s** | 20–21 / 364–366 s |
| PwrDisk 0.18, default | 51.9 / 52.2 / 52.3 s | 2.02–2.05 GiB | **0.000 s** | 21 / 387–390 s |

## A medium tree: 2 million files

A folder of git checkouts: about 2.06 million files and 363,000
directories.

| build | scan | peak memory | free the tree |
| --- | --- | --- | --- |
| disktree | 6.2 / 5.9 / 6.4 s | 0.34 GiB | 0.06–0.07 s |
| PwrDisk 0.27, clone accounting off | 6.6 / 6.4 / 6.3 s | 0.35 GiB | 0.000 s |
| PwrDisk 0.27, default | 8.0 / 8.1 / 7.8 s | 0.50–0.51 GiB | 0.000 s |
| PwrDisk 0.18, default | 8.5 / 7.8 / 8.3 s | 0.50–0.52 GiB | 0.000 s |

## What it shows

- **The tree itself costs 27–29% less on large scans.** With clone
  accounting off, PwrDisk peaks at 4.65 GiB against disktree's 6.37 GiB
  for the whole disk, and 1.55 against 2.19 GiB for the worktrees. PwrDisk
  holds a scan in a handful of index-addressed buffers instead of one heap
  allocation per node ([#68](https://github.com/pwrdrvr/PwrDisk/pull/68),
  [#73](https://github.com/pwrdrvr/PwrDisk/pull/73)). On the medium tree
  the two are level.
- **Freeing is instant.** disktree takes 1.3 s to free a whole-disk scan in
  an idle process, and does it on the main thread when the app quits. In
  the app, where a long-open scan has been compressed or paged out, that
  has stretched to 15 s with "Application Not Responding"
  ([#57](https://github.com/pwrdrvr/PwrDisk/pull/57)). PwrDisk's tree is
  eight buffers, freed in about 40 ms, and Quit leaves it to the operating
  system.
- **Without clone accounting, scans take as long.** Within 2% of
  disktree's on the whole disk and 2–4% faster on the worktrees, with
  about a third less time in the kernel.
- **APFS clone accounting costs time on macOS.** PwrDisk reads which bytes
  a clone shares and which are its own, so a marked clone is never
  credited with space that removing it would not return. disktree does not
  read clone sharing, so it counts a clone's full size as reclaimable. That
  work makes a whole-disk scan 1.2× as long as disktree's and the
  worktrees 1.17×, down from 1.22–1.27× and 1.23× in v0.18 on the same
  trees today. It still peaks 12% under disktree on the whole disk and 7%
  under it on the worktrees. It is on by default on macOS; Linux and
  Windows do not have it.

## disktree 1.5.0

disktree's `main` replaced its scanner with a new `disktree-scanner` crate
after PwrDisk forked. It keeps scans in an on-disk cache, so a scan it has
seen before shows at once and refreshes in the background. PwrDisk does not
cache scans; it saves usage reports instead. Its numbers come from a
variant of the program above, a cold scan with no cache
(`Scanner::new(StorageMode::InMemory, …)` and `scan_blocking`).

On macOS that build is quadratic in the names it scans: the medium tree
took 203 / 222 / 243 s at 0.40–0.44 GiB. Building the tree adds each
directory in a way that drops the name index and each file in a way that
rebuilds it. [tobi/disktree#138](https://github.com/tobi/disktree/pull/138)
fixes it. With that fix, one run per tree:

| tree | scan | peak memory |
| --- | --- | --- |
| whole disk | 161.3 s | 8.71 GiB |
| agent worktrees | 48.5 s | 2.54 GiB |
| medium tree (two runs) | 6.0 / 6.4 s | 0.43–0.44 GiB |

Those are single runs of an unmerged patch, so they are not in the tables
above.

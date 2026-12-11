# macOS capacity query budget

On macOS 27, CoreFoundation's
`kCFURLVolumeAvailableCapacityForImportantUsageKey` reaches
`CacheDeleteCopyAvailableSpaceForVolume`. One query produced roughly 120
unified log lines in the reported trace. PwrDisk calls the public URL
resource API through a single probe in `macos/capacity.rs`.

| Operation | Probe calls per mounted volume | Projected log lines |
| --- | ---: | ---: |
| Startup in the source chooser | 0 | 0 |
| Startup with a local root, scan or rescan | At most 1 per 60 seconds (primed in background) | ~120 at the call limit |
| Live meter refresh | At most 1 across all samples in 60 seconds | ~120 per minute at the call limit |
| Finished removal (`Screen::Done`) | 1 fresh probe for the affected volume | ~120 once per completed removal |
| CLI usage reports and standalone MCP | At most 1 per 60 seconds | ~120 at the call limit |
| Cache-only reads, removal guards and raw measurements | 0 | 0 |
| Regular test suite | 0 | 0 |
| Opt-in native integration test | 1 | ~120 |

The scan and meter share a per-process cache keyed by normalized mount point
and filesystem UUID (`/` normalizes to `/System/Volumes/Data` on the startup
volume group so `/` and paths under Data share one budget entry). Volumes
without a usable UUID still show raw free space. An in-flight query reserves
its volume's budget without holding the cache lock while continuing to serve
reconciled reads from any previous sample. A successful or unavailable
estimate consumes the same 60-second budget. The fast ticker measures raw
free space on every tick and reconciles it against the cached purgeable
estimate: routine writes shift available space down by the same delta instead
of dropping the estimate on 4 KiB drift, while raw free-space gains never add
cached purgeable bytes a second time. While a scan or removal is running, the
ticker uses only the cached estimate; finishing a removal invalidates its
volume entry so Done reads the new split once.

Tests never reach CacheDelete. The app, MCP, link and scan crates turn on
`disktree-core`'s `test-support` feature through their dev-dependencies,
which release builds never build, and core's own tests have it as well. With it, the probe
answers as macOS does without an estimate, and counts any query that gets
past it (`space::test_support::purgeable_system_queries`), which a
`disktree-app` test holds at zero after saving a snapshot. Tests that need
an estimate in the cache leave one with
`space::test_support::seed_purgeable_estimate`.

Window harnesses and screenshots never show a purgeable estimate. Their
meter (`crates/disktree-app/src/meter.rs`) reads raw counters and volume
usage, and drops any estimate a seed or another caller left in the shared
cache. That cache expires on the wall clock, so a harness that read it
could change its layout partway through a test.

The capacity unit tests count calls at the probe boundary using a fake
that exercises the production sampler. The native integration test is
ignored by default and uses one query. A workspace build turns
`test-support` on for it, so run it on its own with

```sh
cargo test -p disktree-core --test pwrdisk_capacity -- --ignored
```

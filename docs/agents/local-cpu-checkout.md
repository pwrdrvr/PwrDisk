# Local CPU checkout

Rust builds, the test suite and scan benchmarks can each fill every core on
a machine. When several agents share one, they slow each other down and
skew any timing taken there. PwrAgent Resources hands out CPU checkouts:
advisory reservations that let agents queue for the cores they need instead
of overcommitting the machine.

**If the PwrAgent Resources tools (`resource_checkout_*`) are not
available,** skip the checkout steps and continue with parallelism limits
that fit the host, using the same caps below. Benchmarks still need a quiet
machine: if nothing can reserve one, say so with the results.

## When to check out

Reserve before the workloads below, and before any work the operator asks
you to reserve. Reading code, `git`, `gh`, `cargo fmt`, `cargo metadata`,
editing docs and other lightweight inspection need no checkout.

Run `resource_checkout_discover` on the host that will run the work. On a
counted resource, cap each budget below at the discovered
`sharing.capacity` and lower the command's parallelism to match. On an
exclusive resource, request a checkout only for a budget above 33% of the
host's logical CPUs, and always for a benchmark.

## Budgets

PwrDisk's commands do not read the grant. Apply the cap yourself, in the
environment of the command you run, as the next section describes.

* **Benchmarks: the whole machine.** Before any benchmark, check out every
  CPU: the full discovered `sharing.capacity` of a counted resource, or an
  exclusive checkout. A benchmark never runs beside another benchmark, a
  test run or a build. This covers `scripts/bench-scan-workers.py`, the
  `disktree-core` examples that time or weigh a scan (`scan_bench`,
  `scan_workers`, `tree_memory`, `scan_accounting`, `profile_remote`), any
  full-disk or large-tree scan taken for its time or memory, and the timed
  repetitions behind tables under `docs/performance/`. Build the release
  examples inside the same checkout, before the timed runs start. Do not set
  the caps below on the measured process: the benchmark measures the
  machine as PwrDisk would use it.
* **Uncapped heavy work: all but two CPUs**, with a minimum of one and no
  more than the discovered capacity (for example 16 of 18, or 12 of 14).
  This covers `cargo xtask lint`, `cargo xtask test`, `make build`,
  `make bundle`, `make lint`, `make test`, `make ci`, `cargo build
  --release`, full-workspace `cargo build`, `cargo clippy` and `cargo test`,
  and the first build in a fresh worktree or after a dependency, toolchain,
  feature or profile change, even when the command is a focused test: that
  build compiles every dependency.
* **Focused tests and targeted checks: 4 CPUs.** One crate or one test
  filter on an already built target directory, such as
  `cargo test -p disktree-core scan::` or `cargo clippy -p disktree-mcp`.
  Do not inflate a sequence of focused commands into an uncapped checkout;
  keep the budget at 4 CPUs and run them one after another.
* **Headed macOS E2E VM: the VM's vCPU count**, on the machine hosting the
  VM, as the lab reports it at run time. Request the checkout before
  starting or acquiring the VM or submitting a job, including jobs that
  build PwrDisk in the guest. Estimate from startup through your job and any
  shutdown run for your request, and release once that cleanup ends,
  including after a failed launch. Status checks and fetching artifacts
  already collected need no checkout. Keep lab names, hosts and sizes out
  of this repository, as [the desktop checks](verification.md#desktop-checks)
  require.

## Capping Rust parallelism

Set the budget, `N` below, in the environment so that it reaches the
`cargo` processes `cargo xtask` and `make` start for you:

```sh
# Heavy work: N is the heavy grant, such as 16 of 18.
N=16
CARGO_BUILD_JOBS=$N cargo xtask lint
CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N RAYON_NUM_THREADS=$N \
    cargo xtask test

# A focused test on a built target directory: N is 4.
N=4
CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N RAYON_NUM_THREADS=$N \
    cargo test -p disktree-core scan::
```

* **`CARGO_BUILD_JOBS`** (or `-j N` on a direct `cargo` call) sets the
  number of jobserver tokens. Each `rustc` draws extra LLVM codegen and
  ThinLTO workers from the same jobserver, and so do build scripts that
  compile C through the `cc` crate, so this one setting keeps the whole
  compile within `N`.
* **Leave `codegen-units` and `RUSTFLAGS` alone.** The jobserver already
  bounds codegen threads, the release profile already sets
  `codegen-units = 1`, and changing either one changes every crate's
  fingerprint, so the next build recompiles the whole dependency graph.
  Do not use nightly `-Z threads`.
* **`RUST_TEST_THREADS`** (or `-- --test-threads=N`) caps how many tests a
  test binary runs at once, doctests included.
* **`RAYON_NUM_THREADS`** sizes rayon's global pool, which also sizes the
  scanner's shared walk pool in tests. Tests that ask for a fixed worker
  count still get it. Never set it for a benchmark. Test threads can each
  drive that pool, so a scan-heavy test binary can briefly keep about
  twice `N` threads busy; for a long scan-heavy filter, halve
  `RUST_TEST_THREADS`.
* Linkers run outside the jobserver and use several threads for a moment.
  Under the heavy budget, the two spare CPUs absorb them; a focused run
  accepts that short overrun.

## Reserving capacity

1. **Request.** Send `resource_checkout_action` with `kind: "request"`,
   the discovered `resourceId`, a short `purpose`, an `expectedDurationMs`
   that covers the run, and an `idempotencyKey`. Set `units` to the CPU
   count on a counted resource; omit it on an exclusive one. Keep
   `expectedDurationMs` close to the run's real length: the grant ends at
   that deadline. When discovery reports the resource's `queueOrder` as
   `backfill`, a later request that fits starts ahead of a larger one only
   if its deadline cannot delay the larger one, so an honest short estimate
   starts sooner than a generous one. A `fifo` resource grants in order.
2. **Hold one checkout per resource at a time.** While you hold part of the
   pool, a request for more is refused unless it can start at once, and a
   second queued request is refused. Release first, then request the total
   the next command needs. Holding slots while waiting for more can stall
   the whole queue until your deadline.
3. **Wait for the grant; never poll.** Start only once the request is
   granted. If it queues, call `resource_checkout_wait` with the
   `resourceId`, the original request's `idempotencyKey` and a
   `continuation` that says what to run once granted,
   then end the turn; PwrAgent starts a turn when the grant arrives. Never
   sleep, loop or poll `resource_checkout_status` for a grant. Cancel a
   queued request you no longer need with `kind: "cancel_request"` and its
   `queueEntryId`.
4. **Watch the deadline.** Check the grant's `deadlineAt` with
   `resource_checkout_status` and leave time to stop the command and its
   child processes. If the run needs longer, send `kind: "extend"` with the
   resource ID, allocation ID, generation and a new idempotency key while
   the grant is active, and confirm the new deadline before relying on it.
   If you cannot extend, stop the workload before the current deadline.
5. **Release, even on failure.** After the workload exits, whether it
   passed, failed or was stopped, send `kind: "release"` with the resource
   ID, the granted `allocationId` and `generation`, and a separate
   idempotency key. Check that the request's status is `ended`. If a tool
   call's result is unknown, check its receipt or retry with the same key.

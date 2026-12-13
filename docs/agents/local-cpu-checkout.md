# Local CPU checkout

Rust builds, `cargo xtask lint` (clippy), `cargo xtask licenses` (`cargo-about`),
the test suite, packaging, and scan benchmarks can each saturate every core on a
machine and burn several GiB of RAM across parallel `rustc` workers, Rayon
thread pools, Tokio test runtimes, and linkers. When several agents share one
workstation, uncapped parallelism slows every thread down and risks memory
pressure or skewed timings. PwrAgent Resources (`resource_checkout_*`) hands out
advisory CPU reservations so heavy work queues cleanly instead of overcommitting
the host.

**If the PwrAgent Resources tools (`resource_checkout_*`) are not available,**
skip the checkout steps and continue with parallelism limits that fit the host,
using the same caps below (default `4` CPUs on a shared machine). Benchmarks
still need a quiet machine: if nothing can reserve one, say so with the results.

## Automatic enforcement in `cargo xtask`

Outside CI (`CI` unset, `"0"`, or `"false"`), `cargo xtask` automatically
resolves your local CPU budget and populates any unset variable among
`CARGO_BUILD_JOBS`, `RUST_TEST_THREADS`, `RAYON_NUM_THREADS`, and
`TOKIO_WORKER_THREADS` for every child `cargo` command it spawns — including
`cargo xtask lint`, `cargo xtask test`, `cargo xtask licenses`,
`cargo xtask bundle`, and `cargo xtask portable`. This covers `cargo-about` and
`cargo-deny`, which embed Rayon and ignore `CARGO_BUILD_JOBS`.

Resolution order (matching PwrAgent's `machine-cpu-budgets` file contract):

1. Explicit `PWRAGENT_CPU_BUDGET=<N>` in the environment.
2. Active PwrAgent machine-CPU grant in
   `<pwragentRoot>/runtime/machine-cpu-budgets/*.json` (where `<pwragentRoot>`
   is `$PWRAGENT_HOME` or `~/.pwragent`), matched by `PWRAGENT_THREAD_ID` (and
   optional `PWRAGENT_BACKEND`), or by the deepest matching workspace path in
   `directories` when `PWRAGENT_THREAD_ID` is unset.
3. Local fallback of **`4` CPUs** (capped at host logical CPUs).

Explicit per-variable overrides (`CARGO_BUILD_JOBS`, `RUST_TEST_THREADS`,
`RAYON_NUM_THREADS`, `TOKIO_WORKER_THREADS`) in the caller's environment are
always preserved. In CI, automatic capping is disabled so CI runners keep their
full allocation.

Direct `cargo` and `make` invocations outside `cargo xtask` do **not** read the
grant file — always pass the env vars below on direct commands.

## When to check out

Reserve before the workloads below, and before any work the operator asks you to
reserve. Reading code, `git`, `gh`, `cargo fmt --check`, `cargo metadata`,
editing docs and other lightweight inspection need no checkout.

Run `resource_checkout_discover` on the host that will run the work. On a
counted resource, cap each budget below at the discovered `sharing.capacity` and
lower the command's parallelism to match. On an exclusive resource, request a
checkout only for a budget above 33% of the host's logical CPUs, and always for
a benchmark.

## Budgets

* **Benchmarks: the whole machine.** Before any benchmark, check out every CPU:
  the full discovered `sharing.capacity` of a counted resource, or an exclusive
  checkout. A benchmark never runs beside another benchmark, a test run or a
  build. This covers `scripts/bench-scan-workers.py`, the `disktree-core`
  examples that time or weigh a scan (`scan_bench`, `scan_workers`,
  `tree_memory`, `scan_accounting`, `profile_remote`), any full-disk or
  large-tree scan taken for its time or memory, and the timed repetitions behind
  tables under `docs/performance/`. Build the release examples inside the same
  checkout, before the timed runs start. Do not set the caps below on the
  measured process: the benchmark measures the machine as PwrDisk would use it.
* **Heavy workspace work: `min(8, max(1, capacity - 2))` CPUs** (**`8` CPUs** on
  an 18-core host; never grab `capacity - 2` = 16 of 18 on a shared box). This
  covers `cargo xtask lint`, `cargo xtask test`, `cargo xtask licenses`,
  `make build`, `make bundle`, `make lint`, `make test`, `make ci`,
  `cargo build --release`, full-workspace `cargo build`, `cargo clippy` and
  `cargo test`, and the first build in a fresh worktree or after a dependency,
  toolchain, feature or profile change, even when the command is a focused test:
  that build compiles every dependency.
  * *Why `8` instead of 12–16 on an 18-core host:* measured uncontested runs
    show cold `cargo check` averages ~7 busy cores even at 18 jobs (12 → 18 jobs
    saves ~5% wall time while spiking RSS +19% and sys time +14%), `cargo-about`
    regresses in wall time past 12 threads while cutting total CPU time 10–17%
    and peak RSS 33–55% at 8–4 threads, and `cargo-deny` averages ~1 core.
    Capping heavy work at `8` lets two heavy threads coexist on an 18-core host
    with 2 spare cores left for linkers and the OS.
* **Focused tests and targeted checks (warm `target/`): `4` CPUs**
  (`min(4, capacity)`). One crate or one test filter on an already built target
  directory, such as `cargo test -p disktree-core scan::`,
  `cargo test -p xtask`, or `cargo clippy -p disktree-mcp`. Do not inflate a
  sequence of focused commands into a heavy checkout; keep the budget at `4`
  CPUs and run them one after another.
* **Headed macOS E2E VM: the VM's vCPU count**, on the machine hosting the VM,
  as the lab reports it at run time. Request the checkout before starting or
  acquiring the VM or submitting a job, including jobs that build PwrDisk in the
  guest. Estimate from startup through your job and any shutdown run for your
  request, and release once that cleanup ends, including after a failed launch.
  Status checks and fetching artifacts already collected need no checkout. Keep
  lab names, hosts and sizes out of this repository, as
  [the desktop checks](verification.md#desktop-checks) require.

## Capping Rust parallelism

Pass the granted CPU count `N` in the command environment so it reaches every
tool `cargo`, `cargo xtask`, and `make` spawn (including Rayon tools such as
`cargo-about` and `cargo-deny`, which ignore `CARGO_BUILD_JOBS`):

```sh
# Heavy work: N = min(8, max(1, capacity - 2)), e.g. 8 on an 18-core host.
N=8
RUSTC_WRAPPER=$(command -v sccache || true) \
CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N \
    cargo xtask lint
RUSTC_WRAPPER=$(command -v sccache || true) \
CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N \
    cargo xtask licenses --check
RUSTC_WRAPPER=$(command -v sccache || true) \
CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N \
    cargo xtask test

# A focused check or test on a warm target directory: N = 4.
N=4
RUSTC_WRAPPER=$(command -v sccache || true) \
CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N \
    cargo test -p disktree-core scan::
```

* **`CARGO_BUILD_JOBS`** (or `-j N` on a direct `cargo` call) sets the number
  of jobserver tokens. Each `rustc` draws extra LLVM codegen and ThinLTO workers
  from the same jobserver, and so do build scripts that compile C through the
  `cc` crate, so this setting keeps compilation within `N`.
* **Leave `codegen-units` and `RUSTFLAGS` alone.** The jobserver already bounds
  codegen threads, the release profile already sets `codegen-units = 1`, and
  changing either one changes every crate's fingerprint, so the next build
  recompiles the whole dependency graph. Do not use nightly `-Z threads`.
* **`RUST_TEST_THREADS`** (or `-- --test-threads=N`) caps how many tests a test
  binary runs at once, doctests included.
* **`RAYON_NUM_THREADS`** sizes Rayon's global pool. This is essential for
  `cargo-about` and `cargo-deny` (which embed Rayon and ignore
  `CARGO_BUILD_JOBS`, otherwise spinning up one thread per logical core) and
  also sizes the scanner's shared walk pool in tests. Tests that ask for a fixed
  worker count still get it. Never set it for a benchmark. Test threads can each
  drive that pool, so a scan-heavy test binary can briefly keep about twice `N`
  threads busy; for a long scan-heavy filter, halve `RUST_TEST_THREADS`.
* **`TOKIO_WORKER_THREADS`** caps multi-threaded Tokio runtimes in tests and
  tools so they do not multiply across every host core.
* **`RUSTC_WRAPPER=$(command -v sccache || true)`** shares compiled dependency
  artifacts across worktrees when `sccache` is installed, without sharing a
  mutable `CARGO_TARGET_DIR`.
* Linkers run outside the jobserver and use several threads for a moment. Under
  the heavy budget, the spare CPUs absorb them; a focused run accepts that short
  overrun.

## Worktree and build cache hygiene

* Reuse warm worktrees across consecutive tasks instead of creating a fresh
  worktree that recompiles the full dependency graph from scratch.
* Prefer `RUSTC_WRAPPER=sccache` over pointing concurrent worktrees at one
  mutable `CARGO_TARGET_DIR` (Cargo's `.cargo-lock` serializes concurrent
  writers).
* Prune stale `target/` directories on idle worktrees so disk usage stays
  bounded.

## Reserving capacity

1. **Request.** Send `resource_checkout_action` with `kind: "request"`, the
   discovered `resourceId`, a short `purpose`, an `expectedDurationMs` that
   covers the run, and an `idempotencyKey`. Set `units` to the CPU count on a
   counted resource; omit it on an exclusive one. Keep `expectedDurationMs`
   close to the run's real length: the grant ends at that deadline. When
   discovery reports the resource's `queueOrder` as `backfill`, a later request
   that fits starts ahead of a larger one only if its deadline cannot delay the
   larger one, so an honest short estimate starts sooner than a generous one. A
   `fifo` resource grants in order.
2. **Hold one checkout per resource at a time.** While you hold part of the
   pool, a request for more is refused unless it can start at once, and a second
   queued request is refused. Release first, then request the total the next
   command needs. Holding slots while waiting for more can stall the whole queue
   until your deadline.
3. **Wait for the grant; never poll.** Start only once the request is granted.
   If it queues, call `resource_checkout_wait` with the `resourceId`, the
   original request's `idempotencyKey` and a `continuation` that says what to
   run once granted, then end the turn; PwrAgent starts a turn when the grant
   arrives. Never sleep, loop or poll `resource_checkout_status` for a grant.
   Cancel a queued request you no longer need with `kind: "cancel_request"` and
   its `queueEntryId`.
4. **Watch the deadline.** Check the grant's `deadlineAt` with
   `resource_checkout_status` and leave time to stop the command and its child
   processes. If the run needs longer, send `kind: "extend"` with the resource
   ID, allocation ID, generation and a new idempotency key while the grant is
   active, and confirm the new deadline before relying on it. If you cannot
   extend, stop the workload before the current deadline.
5. **Release, even on failure.** After the workload exits, whether it passed,
   failed or was stopped, send `kind: "release"` with the resource ID, the
   granted `allocationId` and `generation`, and a separate idempotency key.
   Check that the request's status is `ended`. If a tool call's result is
   unknown, check its receipt or retry with the same key.

---
name: pwrdisk-scaling-audit
description: Find quadratic work and fanout in PwrDisk with counted-work probes and model-based tests. Use when scan, window, or MCP cost may grow with entries, directory depth and fan-out, marks, clone groups, volumes, or agent calls.
---

# PwrDisk scaling audit

Trace the normal entry point through the work it triggers. State what grows,
the unit of work to count, and the expected bound across the full action or
sequence. A linear scan of a growing collection on every update can become
quadratic over the sequence.

| Path | Dimensions and counters |
| --- | --- |
| Scan and derived totals | Vary entries, directory depth and fan-out, worker budget, and hardlink aliases. Count listings, entry visits, directory completions, notifications, and aggregate passes. Include a chain and a wide tree with the same entry count. |
| Marks and removal review | Vary marks, nesting, and repeated mark, rescan, or Review actions. Count path lookups, ancestor checks, compaction, refusal checks, and plan rebuilds. Start with the test counters in `marks.rs`. |
| Volume attribution and capacity | Vary volumes and marks per volume independently. Count mount lookups, capacity reads, and targets visited across projection, preview, and worker planning. Keep guard decisions in the correctness oracle. |
| Treemap and live overview | Vary sibling fan-out, visible depth, progress publications, and zoom or hover events. Count tiles, layout passes, labels, and summary entries copied. Check that progress stays bounded and never drives actionable reads. |
| APFS sharing | Vary entries, clone groups, members per group, and selected members. Count allocation visits, group lookups, and repeated subtree walks across aggregate and reclaim queries. |
| Git probes | Vary discovered repositories, queued requests, and refreshes. Count admission, process starts, and active or retained queue entries. Include unchanged, invalidated, and overlapping requests. |
| MCP | Vary agent calls, response size, entries, and marks independently. Count tree walks, request and response bytes, window round trips, and recomputations over repeated calls. Use a stand-in window and contrived data. |

## Run two probes on the same path

1. Generate valid operations with the [model-based bug hunt](../model-based-bug-hunt/SKILL.md).
   Compare the result with an independent oracle and count expensive work
   where it occurs. Include cold, warm, and invalidated cases where applicable.
2. Replay matched inputs at `n`, `2n`, and `4n`. Vary interacting dimensions
   independently before growing both. Hold fixture shape, platform, settings,
   and delivery order steady within a series. Prefer counts to wall-clock
   thresholds. Use timings or profiles for opaque work and report the
   conditions and spread. Keep scratch output in `.local/`.

disktree 1.5.0's `StringPool::push_raw` discarded the index that the next
`intern` rebuilt. Alternating directory and file insertion multiplied work
by directories × names. PwrDisk's upstream marking work traced mark and
Review costs through path resolution and queue processing.
[disktree #138](https://github.com/tobi/disktree/pull/138) ·
[Fix quadratic marking, path resolution, and removal review (#105)](https://github.com/tobi/disktree/pull/105)

Keep a small regression with a correctness oracle and a deterministic work
bound for every reproduced cliff. Confirm it fails before changing production
code, then repeat the same count series after the fix. Keep instrumentation
local to the owning path. Give the workload, cache state, before and after
counts, and named regression in the fix PR. For paths that stayed within
bounds, report the workload and count exercised.

Use `disktree-core` temporary trees, the [headless window harness](../../../crates/disktree-app/src/tests.rs),
and [stand-in window MCP tests](../../../crates/disktree-mcp/src/confirmation_tests.rs)
as appropriate. Follow the [verification guide](../../../docs/agents/verification.md),
including `cargo xtask lint` and `cargo xtask test`. Leave the operator's
desktop and scan data alone.

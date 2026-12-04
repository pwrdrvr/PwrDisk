---
name: model-based-bug-hunt
description: Investigate PwrDisk bugs with property, model, and oracle tests. Use for scanner and accounting invariants, path identity, safety limits, treemap geometry, or state that changes across scans, window actions, and MCP calls.
---

# Model-based bug hunting

Read the [testing policy](../../../docs/property-model-oracle-testing.md) for
fixture design, replay, and CI budgets. Take the rule from the relevant
[PwrDisk invariant](../../../docs/agents/invariant-details.md) or product
contract. Read the removal rules before designing removal fixtures.

1. State the promise and write the smallest property, model, or oracle that
   exercises it. Confirm the intended assertion fails on the pre-fix code
   before editing production code.
2. Exercise the entry point that owns the behavior and the consumer that
   shows it. Generate valid filesystem shapes, commands, or delivery orders.
   Include stale replies, cancellation, repeated operations, and boundary
   values where the real path permits them. Put those choices in the input
   so proptest can shrink the entire scenario.
3. Compare with an independent answer after each relevant transition. Use
   fresh fixtures per replay. Wait for explicit completion signals or drain
   the harness at a bounded point. Document permitted intermediate results
   and constrain impossible inputs at generation.
4. Search more cases locally with `PROPTEST_CASES`. Record the minimized
   input, pin it as a named test, and keep CI runs within the testing policy.
   Keep bulk logs and exploratory probes in `.local/`.
5. Confirm each pinned case fails at the intended assertion before the fix
   and passes after it. Run `cargo xtask lint` and `cargo xtask test`. Report
   the sequence, first disagreement, boundaries modeled, and workload for
   paths where the hunt found no defect.

| Area | Model or oracle |
| --- | --- |
| Scan completion | Replay listing and child completion through `PendingDir`. Its `+1` sentinel holds the directory until the listing and all child tasks finish. Compare deep and wide temporary trees across worker budgets with a slow filesystem walk. |
| Derived totals | Check `tree::aggregate` by summing each directory's children. For hardlink de-duplication, compare combined bytes with a filesystem walk keyed by `(device, inode)`. In an unchanged group with nonzero measured bytes, exactly one scanned alias carries the full charge. Any scanned alias may win, so sibling totals can differ across worker budgets. Include aliases outside the scan root. |
| Marks | Replay add, remove, nested marks, disappearance, and rescan. Model marks by absolute path, then resolve against the replacement tree and compare `Marks::refresh`. |
| Removal and capacity | Drive `removal.rs`, `mark_guard.rs`, Review, and worker checks with protected identities, independent volume limits, and changed selections. Judge protection by filesystem identity and compare preview and worker decisions. Keep removal fixtures within their owned scratch tree. |
| Volume projections | Compare `space.rs` attribution with independently assigned mount sources and capacities. Deliver stale and current readings across source changes. |
| Treemap | Resolve absolute crumbs from the scan root after descent. Check the merged tail's membership and weight, then apply the zoom transform to compare painting and hit-testing. |
| APFS sharing | Compare `sharing.rs` with valid clone-group fixtures and the existing macOS clone oracle. Check aggregate bounds and what survives when a selected member disappears. |
| Git probe queue | Model enqueue, completion, invalidation, expiry, and cancellation in `git_store.rs`. Check admission bounds, deduplication, and visible status after each step. |
| Live overview | Deliver a bounded progress snapshot, cancellation, and a completed scan. Check that path lookup, marks, and MCP still use the actionable tree required by invariant 11. |

Use `disktree-core` tests with real temporary trees for filesystem oracles.
Use the [headless window harness](../../../crates/disktree-app/src/tests.rs)
for UI state and the [MCP tool tests](../../../crates/disktree-mcp/src/confirmation_tests.rs)
with a stand-in window for agent requests. Follow the
[repository verification guide](../../../docs/agents/verification.md).
Leave the operator's app and MCP link alone and keep scan paths private.

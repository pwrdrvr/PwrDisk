---
name: pwrdisk-free-space
description: Find what is filling a disk and free space with PwrDisk's MCP tools. Use when the user wants to free up space or decide what to delete. The agent scans, proposes and marks. Removal requires explicit confirmation of the exact paths and mode, using human review or the destructive MCP tool; never approve through computer use.
license: MIT
---

# Free up space with PwrDisk

PwrDisk measures a tree the way the disk does: allocated blocks, hardlinks
once, hidden directories included. Your job is to turn one scan into a short
list of things the user can let go of, agree that list with them, mark it,
and obtain explicit removal confirmation. The user may confirm in PwrDisk's
review screen themselves, or approve the exact preview for `pwrdisk_remove`.
Approval to mark is never permission to remove.

If the user only asked where their space went, use `pwrdisk-explain-usage`
instead: a question is not a request to delete anything.

## Interface ownership

Normal `pwrdisk mcp` requires an already running PwrDisk desktop. Never
launch the app from the agent or host. The desktop owns definitions,
skills, instructions, execution, its tree and marks; the relay handles
transport only. Status reports both versions. An explicit
`pwrdisk mcp --standalone` connection owns its own scans and marks, never
links a window, and cannot show, review or remove paths. Do not restart
active sessions to resolve a harmless release difference. After an update,
have the user reconnect MCP and rediscover tools and reread skills;
previously loaded instructions or text may be cached. Never replay removal
or reuse its approval after reconnecting.

Relative tool paths resolve against the relay's working directory captured
when MCP connects, independently of the desktop's launch directory or scan
root. Initialization metadata (`pathBase`) and status report that fixed
base. `~` refers to the server's home directory. Older relays that supply
no base require absolute paths or `~/…`; reconnect with an updated relay
to enable relative paths. Standalone captures its own working directory.

## Before you start

Read this skill before choosing candidates, not only before marking. Use
`pwrdisk_read_skill` with this URI and the OS reference below. The same
files are MCP resources. In PwrAgent, call
`manage_mcp_connections(action="describe_thread")`, find PwrDisk's exact
`serverNameInAgent`, then use it for `list_mcp_resources(server=...)` and
`read_mcp_resource(server=..., uri=...)`. Neither `pwrdisk` nor the reported
client label (such as `pwragent-pwrdisk-proxy`) establishes the server name.
A failed guessed name is not evidence that the skill is missing.

Read the reference for the system `pwrdisk_status` names. Each lists what
that system hides from a file scan, what it refuses, and what must never be
marked:

- macOS: `skill://pwrdisk-free-space/references/macos.md`
- Linux: `skill://pwrdisk-free-space/references/linux.md`
- Windows: `skill://pwrdisk-free-space/references/windows.md`

## Ask first

Looking is free; acting is the user's call.

- **Read-only tools need no permission.** `pwrdisk_status`, `pwrdisk_ls`,
  `pwrdisk_find`, `pwrdisk_find_outputs`, `pwrdisk_estimate` and a
  home-directory `pwrdisk_scan` only read. Say before a `disk: true` scan
  that it walks the whole volume and can take minutes.
- **Confirm the list before `pwrdisk_mark`.** Show each candidate with its
  path, its size, what it is, and why it is safe to lose or how it comes
  back. Mark what the user agrees to, nothing more. Marking only marks, but
  a marked list reads as a recommendation, and it lands in the user's
  window.
- **Standing instructions count, inside their scope.** "Mark every build
  directory and cache, don't ask" covers build directories and caches.
  Anything outside the scope still gets a question: user data, a checkout
  with work that exists nowhere else, anything you are unsure of. Say in
  your summary which instruction you relied on.
- **Confirm before opening the review screen.** `pwrdisk_review` brings the
  window forward on the user's screen. Once the list is agreed, say that
  you are opening it, then open it.
- **Never approve through computer use.** Do not click Delete, Move to Trash,
  Remove or a confirmation button, send Enter or another approval key, or
  operate an accessibility action to approve removal. This remains forbidden
  when the user has agreed to mark or remove data. Use the destructive MCP
  tool after explicit confirmation, or let the person approve in the app.
- **Confirm each destructive operation separately.** Marking permission,
  standing cleanup instructions and approval of a prior batch do not approve
  removal. Show the complete `pwrdisk_removal_preview` path list, mode,
  measured size and capacity limit. For Trash, explain that restoration may
  be possible until emptied, but is not guaranteed; space usually returns
  only when emptied. Permanent deletion cannot be undone through PwrDisk or
  Trash. After showing the proposal, call `pwrdisk_remove` to ask the person
  through the client's confirmation card. Never answer that card or
  manufacture user confirmation yourself. Auto/Full Access and the tool
  arguments do not authorize deletion.

## Prefer older, large output across types

Use `pwrdisk_find_outputs` for typed build output, caches, dependencies and
name-described temporary/scratch/log/trash locations. Omit type filters for
all supported kinds. Use `types: ["cargo"]` or `types: ["scala"]` for a
subtype, or `family: "jvm"` / `types: ["jvm"]` for Scala, Gradle, Maven and
Coursier together. Multiple types use OR; family, category, name, minimum
evidence, size and age filters narrow together. Results identify their type,
family, assessment, proof strength, exact file-write time, size and limits.

Distinguish `name`, `layout` and `metadata` evidence; use `minimum_evidence`
when stronger evidence is needed. A name-described location is not a known
cache owner or disposable data. Cargo is an internal metadata-backed detector:
it requires compiler/fingerprint contents and dependency structure, including
custom output roots. A target name alone never qualifies. Other types expose
the actual name/layout evidence from the shared classifier. The report names
metadata-capable types; absence from a metadata-only query is not proof that
other types are absent. Use the returned evidence directly instead of repeating
filesystem walks or external identity/age checks for facts already established.

Start with large older candidates, for example `min_bytes: 1073741824`,
`older_than_days: 30`, `order: "oldest"`. Fetch all pages with `next_offset`.
If insufficient for the goal, relax the age cutoff (for example 7 days, then
omit it) and explain the expanded range. Recent writes can be automated and
do not establish active human work. `order: "largest"` compares sizes instead.
Age is newest scanned **file mtime beneath the root**, not directory mtime,
access time or proof of inactivity. Unknown ages sort last and fail age filters.

Types can overlap: a generic cache location may contain Cargo or Scala output.
Keep the typed children visible. `covered_by` identifies an enclosing match;
`matching_listed_bytes` counts the union once. Per-type totals may overlap and
must not be added. Pass all selected paths to the full-list estimate and check
retention before promising recovery. Check scan settings, timestamps,
unreadable counts, truncation and exclusions before claiming coverage, even
when a filter returns zero rows. Identity does not prove all untracked files
are generated or safe to lose. Existing source-checkout, supported-owner,
marking and removal-confirmation rules still apply.

## Never

- **Never delete with a shell command**: no `rm`, `Remove-Item`, `del`,
  `find -delete`, `trash`, or emptying the Trash or Recycle Bin. That holds
  even for paths the user agreed to. Use only the confirmed MCP removal
  workflow, or hand off to the human review screen. Never use a shell or UI
  automation as a fallback around an expired preview, refusal or limit.
- **Never run a tool's own clean command without asking.** `docker system
  prune`, `cargo clean`, `pnpm store prune`, `brew cleanup`, `xcrun simctl
  delete`, `paccache -r` and the like delete things too. Name the command,
  say what it removes, offer its dry-run form if it has one, and let the
  user run it or approve it.
- **Never raise privileges on your own**: no `sudo`, no "Run as
  administrator", no Full Disk Access for the agent. If a part of the disk
  is unreadable, say so and say what would read it.
- **Never change system settings** to win space: snapshots, swap,
  hibernation, restore points, the Spotlight index. Explain them, give the
  read-only command that shows them, and leave the change to the user.

## Ground rules

- **Separate detection from cleanup advice.** An artifact's `kind` names
  what was recognized; `evidence` describes a name convention or tool
  layout. `disposition: detected` is inventory, not a suggestion to remove
  it. `suggested` means a relatively lower-risk candidate for review,
  still subject to local edits, active owners, rebuild/reinstall costs and
  the user's confirmation. Neither size nor age makes data disposable.
  Use only the recognized subtree: a Cargo manifest does not establish
  that all of `target`, `build` or `dist` is generated output.
- **VM data belongs to its owner app.** Disk images can contain unique
  work. Review and consolidate snapshots through the VM app; never offer
  individual snapshot-chain files as generic cache cleanup. For saved
  memory or suspend state, suggest resuming the VM and shutting it down
  normally so its owner releases the state. Checkpoints may retain memory.
  These are detections, and listed bytes are not guaranteed savings.
- **Check retention before promising recovery.** On macOS call
  `pwrdisk_retention` for a path on each selected volume before proposing
  a recovery amount. It lists local Time Machine snapshots without changing
  them; other snapshots, open files and concurrent writes remain unmeasured.
  Failed, unsupported or unrecognized checks mean unknown, never zero.
  Snapshot presence is a plausible retention mechanism, not proof of the
  exact bytes held. Even an empty list cannot guarantee immediate recovery.
  Report that uncertainty upfront, including for mostly private selections.
- **Keep five different metrics separate.** Apparent logical size is known
  only if measured in that mode. An ALLOCATED scan reports allocation,
  including shared/repeated clone blocks; never relabel it apparent size.
  Private allocation is the scan's estimate of unshared bytes. Reclaim
  bounds evaluate the whole selected union before retention. Observed
  recovery is the signed before/after available-space delta on the measured
  volume, which concurrent writes affect too. A negative delta is a loss of
  available space, not "0 B freed". Do not subtract private from reported
  allocation to explain all missing recovery.
- **Estimate before marking.** For a hypothetical path list use
  `pwrdisk_estimate` without changing the cart. Evaluate the whole set;
  never sum directory reclaim estimates or mark worktrees temporarily.
  Allocation includes internal clone duplicates. Check bounds, scan and
  metadata completeness, unavailable values and volume attribution.
  Retained clone-holder directories are inspection leads, not removal
  recommendations. Agree each added path separately; a larger estimated
  saving does not establish that a worktree is disposable. See the macOS
  reference for bounded peer discovery and unresolved references.
- **Keep browsing stationary.** `pwrdisk_ls` and `pwrdisk_find` never move
  the window. Call `pwrdisk_show` only if the user asks to see a directory
  or explicitly asks the window to follow along. Do not enable following
  merely because you are investigating. Opening the marked list for review
  is a separate, explicitly announced action.
- **Respect the capacity limit.** Settings > Safety controls the maximum
  per-operation measured bytes on each volume, 5% by default, for both
  Trash and permanent deletion. The app re-measures before removing anything
  and refuses an operation with unknown capacity or unreadable selection.
  Do not raise the setting, split a selection into batches, or retry an
  ambiguous result to evade the guard. Ask the user how to proceed.
  Past the limit a linked window takes the marks as a request: results
  and `pwrdisk_status` say it is awaiting human approval, with its size
  and the limit, and no preview is made. Only the person can approve
  that exact selection and mode, in the window's Review, which
  `pwrdisk_review` opens; tell them it is waiting and wait. Agents keep
  the 5% default even when the window's limit is off.
- **The guards are not your safety net.** `pwrdisk_mark` refuses the home
  directory, mount points, the scanned root, system trees and a user
  profile, and says why. Anything else it will mark. You decide what to
  propose.
- **Prefer the owning tool for tool-owned data.** Package stores, container
  images, simulators, toolchains, game libraries and build caches have their
  own clean commands. Offer them first; marking the directory is still fine
  when the user wants the space now and agrees.
- **Check before proposing a checkout.** For a git repository or worktree,
  run `git status --short`, `git stash list` and `git log --branches
  --not --remotes --oneline`. Work that exists nowhere else is the user's
  call, and you say so with the list.
- **Synced folders are not local copies.** Removing a file from iCloud
  Drive, OneDrive, Dropbox or Google Drive removes it from the cloud and
  from every device. Ask every time, and mention the provider's own "free up
  space" or "remove download" instead.
- **Sizes are allocated bytes.** A sparse disk image or VM disk shows what
  it occupies, not its nominal size. Clones and hardlinks share blocks, and
  an allocated size counts a clone's shared blocks in full, so it can be
  more than the entry takes on disk; its private part is what it holds
  alone. The platform reference says how.
- **Trash frees nothing until it is emptied.** The review screen moves marks
  to the Trash or Recycle Bin by default. Tell the user the space comes back
  when they empty it. Emptying it is theirs to do.
- **Say what you cannot see.** `pwrdisk_scan` compares the scan's total with
  the volume's used space. A big gap is space files do not explain:
  snapshots, other volumes sharing the container, swap, deleted files still
  held open. Deleting files will not fix that part. Name the likely cause
  and the read-only command that confirms it; the platform reference lists
  them.
- **This computer only.** The tools measure and mark the machine
  `pwrdisk mcp` runs on. If `pwrdisk_status` says the window is on an SSH
  host, it is not followed; ask the user to choose This computer in it.
  PwrDisk does not remove files over SSH.
- **Connecting keeps the window where it is.** Only an explicit scan
  changes its root; show requires the user's request. Standalone marks
  never migrate to a desktop connection.

## Procedure

1. **Measure the gap.** `pwrdisk_status` shows the volumes, their free
   space, whether a PwrDisk window is open, and the system. When a window
   is linked its tree is what every tool reads: you and the user look at
   the same numbers, and a path outside its root needs a `pwrdisk_scan`
   from higher up, which the window follows. Ask what the user wants: a number, or
   whatever is safe.
2. **Scan.** `pwrdisk_scan` with no path scans the home directory in a few
   seconds; `disk: true` scans the whole volume. With a window open it does
   the scanning and shows the result. The result lists the top level,
   largest first, and *worth a look*: the biggest directories that could
   plausibly go.
3. **Walk and compare physical candidates.** Allocation-sorted tools show
   large listings, not the largest likely savings. Where clones share
   blocks (macOS), `pwrdisk_find` and `pwrdisk_ls` take `by: "private"`
   to rank by what each entry holds alone, and `pwrdisk_find` takes
   `min_private_bytes`: start there to find space one removal can free,
   instead of listings that are mostly shared clone blocks. Pass a bounded explicit
   candidate path list to `pwrdisk_rank` (`by: "private"` or
   `"reclaim_lower"`) to compare scan-derived physical figures; null is
   unavailable and distinct from measured zero. The returned union is not
   the sum of candidate rows. Ranking establishes neither ownership nor
   cleanup method; check both before proposing anything. Never delete a
   worktree merely to unlock a clone group.
   Continue with `pwrdisk_ls` on the largest directories, a few
   levels down, until a directory clearly belongs to one project or one
   tool. Leave the displayed directory unchanged. Use `pwrdisk_show` only
   when the user asks to see a path or has requested following.
4. **Sweep.** `pwrdisk_find` with `reclaimable: true` lists every cache,
   build directory and verified package store at once. These are cleanup
   candidates, not removal eligibility or guaranteed savings. Read reported
   guard refusals; never bypass them. Caches PwrDisk can clean with their
   owner's command (npm, npx, uv, pip, Cypress, Playwright) go through
   `owner_cleanup`; every other candidate, cache-like or not, is an
   ordinary `trash` or `permanent` removal the user agrees and confirms.
   pnpm installations include executables, global tools and `.tools`; do not
   treat them as disposable stores or assume prune has directory-local scope.
   `kind: "file"` with
   `min_bytes` finds huge files. `older_than_days` finds what nobody has
   touched. `name` matches part of a name.
5. **Classify each candidate**, in one line each:
   - *regenerable*: caches and build output; the six owners above go
     through `owner_cleanup`, the rest are ordinary removals;
   - *tool-owned*: stores, images, simulators, toolchains; offer the
     tool's command;
   - *user data*: media, downloads, archives, documents, VM disks, synced
     files; the user decides each one;
   - *hands-off*: anything the OS or an app owns; never propose it.
6. **Propose.** Give the user the list, grouped by class, with sizes and the
   total, and anything you checked (unpushed work, a sync provider). Wait
   for their answer unless a standing instruction covers it.
7. **Mark.** `pwrdisk_mark` with the agreed paths. Read the plan it
   returns: what is kept back and why, what is covered by another mark, and
   the projected free space, which counts only bytes on the measured
   volume. Tell the user about anything kept back.
8. **Confirm removal or hand it over.** To let the person remove in the
   app, announce `pwrdisk_review`, open it, and stop; never approve through
   computer use. For requested MCP removal, call `pwrdisk_removal_preview`
   with `owner_cleanup` for caches of those six owners (otherwise explicit
   `trash` or `permanent`). A cache cleanup is decided per path:
   the first preview lists one proposal per marked path; show every owner,
   version, executable, argument list, environment override, selected path,
   actual whole-cache scope, effects, limitations and recoverability, and
   every unavailable reason. The user chooses `skip`, `owner` or
   `delete_files` for each path; never choose for them, and recommend the
   owner's command where it is offered. Preview again with those `decisions` (and
   `delete_files_mode` when any path deletes files); its confirmation text
   names each intent, and owner approval never approves deleting files.
   Every mode may return preparing while inspection runs on a worker;
   retry only the read-only preview. Exports contain marked paths, never
   expanded owner scopes; a refused raw script is not a deletion fallback.
   A cache its installed owner would clean, under or inside a marked path,
   holds it to `owner_cleanup`; a cache name, tag or stray copy never does.
   Inside an `owner_cleanup`, an unknown, unsupported, unavailable or failed
   owner never falls back to raw deletion.
   Show every returned actual-scope path and
   the consequences, then call
   `pwrdisk_remove` to request human confirmation through the MCP client with the exact preview ID, ordered paths, mode and required
   confirmation text. The preview expires after five minutes and is single
   use. Any refusal, changed selection, changed scan or expiration requires
   a new preview and fresh user confirmation, after checking outcome.
   A cancelled MCP form describes the form, not native UI removal. If the
   exact previewed selection finished or is running, do not replay it or
   request another preview. Read status and reconcile failures or unreached
   paths with the user. An unavailable outcome is not permission to retry.
   A tool response saying the
   operation started is not proof it completed; never retry it automatically.
9. **Report.** `pwrdisk_status` reports completed and failed removals and
   measured freed space. Report that figure, not a projection. Trash is not
   guaranteed recoverable and does not guarantee an immediate space saving.
   Cache cleanup always rescans and reports each path's result (succeeded,
   failed with a reason, cancelled, skipped, not reached) separately from
   scope allocation and observed free-space change. Success need not
   remove the cache root or free its listed allocation; APFS snapshots/clones,
   hardlinks and open files can retain blocks. Never alter snapshots.
   Raw removal does not rescan unless `pwrdisk_remove` is given `rescan: true`,
   so the next batch can be found at once. Until a rescan, listings keep
   the scan's sizes but say "removed since the scan" on what went, and
   "N of it removed since the scan" on a directory that lost part of
   itself; subtract that before reporting what is left. The window refuses
   to mark removed paths again, so leave them out. Its removals since the scan are listed as
   reported (a clone in every place), private (the scan's estimate of what
   was theirs alone) and observed (the measured free-space change); report
   the observed total first. Sharing figures stay the scan's until a
   rescan.

MCP removal also requires interactive confirmation from the client (form
elicitation with an empty schema and an explicit Accept or Decline decision).
PwrAgent can show this as messaging buttons; no checkbox or typed form field
is required. The card names the request ID and the complete operation. Only
the person may answer it. An agent-supplied confirmation value does not
establish human consent. Do not retry automatically after cancellation,
expiry or reconnect: inspect status, then obtain a fresh preview and approval.
Selected filesystem objects and their resolved parents are rechecked before
execution; directory contents remain live, not snapshotted. If the client cannot ask the user, use human review in PwrDisk;
never approve its buttons or confirmation keys through computer use.

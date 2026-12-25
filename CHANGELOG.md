# Changelog

Each release's notes are its `## vX.Y.Z` section here: `cargo xtask
release-check` refuses a tag without one, and release.yml publishes the
section as the GitHub release's notes and as the notes Velopack shows beside
an update. Keep new entries under Unreleased until the version is cut.

## Unreleased

## v0.34.0

- Permanent removal on macOS and Linux - When removal reaches a read-only
  folder you own inside a marked selection, PwrDisk pauses and shows the
  full path and what has already been removed. Choose Stop or explicitly
  allow removal of the read-only folders.

## v0.33.0

- Review and removal - Keep Trash and Permanent available for folders that
  contain stray copies of tool caches. Review routes a selection to Cache
  cleanup only when a supported tool confirms it would clean that cache.
- Cache cleanup - Check each tool once across all marked paths and identify
  the right cache to clean when caches are nested.

## v0.32.1

- Review and removal - Let cache inspection finish for large Trash and
  Permanent selections, including those with more than two million entries.
  Leaving Review cancels an inspection in progress. Recognized caches still
  route to Cache cleanup, and removal rechecks the selection before starting.

## v0.32.0

- Scan memory - PwrDisk now automatically spills scan data to temporary
  storage when memory is tight. Scans stay in memory when there is enough
  room, without configuring a scratch folder.
- Path navigation - Press Command+L on macOS or Ctrl+L on Windows and
  Linux to type or paste a path into the trail. Paths already in the
  scanned tree open without rescanning.
- Permanent removal - See progress by files and folders as they are
  removed. PwrDisk clears independent subfolders in parallel using the
  selected Power Efficiency setting.
- Linux downloads - Install on Fedora with RPM packages or on Arch with
  pacman packages. Both formats are available for x64 and ARM64 alongside
  the existing Debian packages and portable archives.

## v0.31.0

- macOS scans - Scan APFS volumes with less CPU time and finish large
  scans sooner. Headless local MCP scans now follow your saved Power
  Efficiency setting.
- Logs - Drag across line numbers to select whole lines, or select and
  copy text directly. Selecting text pauses Live so it stays in view.
- Linux updates - Check for Updates and Settings explain how to install
  updates manually.
- Debian and Ubuntu - After switching from a per-user install to the
  Debian package, run `pwrdisk-migrate-local` to back up the old binary
  and launcher and keep menu entries working. The command preserves
  customized launchers.

## v0.30.0

- Review and removal - Cache checks finish faster on large marked selections
  on macOS and Linux, reducing the wait when opening Review or starting a
  confirmed removal. A benchmark on a 1.49-million-entry selection cut
  inspection time from 27 seconds to 2.7 seconds.

## v0.29.0

- Scan cache - Reopen recent local scans at startup or when switching
  roots. PwrDisk shows the snapshot's age, offers a fresh scan, and warns
  when you mark files or open Review from cached results. Removal still
  checks the live filesystem before proceeding. Manage the cache in
  Settings or launch with `--fresh` to bypass it.
- Scan snapshots - Save and reopen local scan trees with File › Save
  Scan Snapshot or Open Scan Snapshot. Browse the treemap and file list
  without rescanning. MCP status identifies cached and live results.
- Disk spill - Enable bounded scratch storage in Settings › General ›
  Memory, or use `--disk-spill` and `--spill-dir` for one launch. Spill is
  off by default and falls back to memory when scratch space runs low.
  For SSH scans, spill runs on the client and keeps its scratch path local.

## v0.28.1

- macOS capacity - Keep the Finder-style Available estimate visible as
  files are written, and refresh it after a removal. Show free space and
  purgeable storage separately in the disk meter, Usage History, usage
  reports and agent output.
- Scan storage - Add an experimental disk spill option to disktree-core
  and its benchmark tools. It limits writes and falls back to memory
  when scratch space runs low. Desktop scans keep using memory by default.

## v0.28.0

- Scan memory - Store large scan trees more compactly while keeping every
  file and its details. In a whole-disk APFS benchmark with 50 million
  entries and clone accounting enabled, peak memory fell from 5.47 GiB
  to 1.13 GiB and median scan time fell from 175 to 165 seconds.
- Debian and Ubuntu - Install PwrDisk with APT using the new amd64 and
  arm64 `.deb` packages. The release also includes the Linux tarballs
  for per-user installs.
- Treemap - Lay out folders with many children by ranking only the tiles
  that will be shown. Keep the side panel steady when crossing a narrow
  gutter between tiles, while clicks and keyboard actions update it
  immediately.
- Review and marks - Reduce repeated work when updating space estimates
  and attributing many marked paths to their volumes. Batch unmarking
  through MCP now updates the mark list in one pass.
- Git status - Keep the number of simultaneous checkout probes bounded
  when scans reset or earlier probes are still shutting down.

## v0.27.1

- Size wording - Rename On disk to Allocated: every file's allocation,
  with APFS clone blocks counted in full. Under Private, show the extra
  shared bytes instead of calling the clone-inflated total on disk.
  Use `--sizes allocated|private|apparent`; the older `on-disk` option and
  saved choices still work.
- Private sizes - Make hover cards, selection percentages, legend chips,
  search and filter totals follow the Private choice consistently.
  Marks, Review and removal limits still count the whole allocation,
  with estimated savings shown separately.
- Worth a look - Under Private, choose suggestions, rank them and apply
  the 64 MiB minimum by what each holds alone. A folder of clones with
  little or no private allocation no longer crowds out larger private
  candidates. Linked agents keep receiving allocation-based suggestions.

## v0.27.0

- Scan chooser - Show the five most recent local roots first, with when
  they were scanned, and leave out roots whose disks are not mounted.
  On macOS, hide system, automount and Time Machine backup mounts from
  the offered list; enter a hidden path in Directory to scan it.
- Scrolling - Show a scrollbar wherever content overflows, including
  lists, menus, Review and auxiliary windows. Add edge fades to the side
  panel so content beyond its visible area is easier to find.
- Menus and keyboard - Keep the Mark anyway menu visible beside its
  button, move focus into it and the legend's +N menu, and keep Tab
  inside the focused popover. Escape closes either menu and returns to
  its button. Cycle a legend chip once per key press and restore usable
  focus when a control disappears.
- Menu actions - Fix a macOS hang when Rescan or another main-window
  menu action is invoked with missing focus or from an auxiliary window.
- Missing removal targets - Label vanished marks Already gone in Review
  and exclude them from action counts and space estimates. Skip targets
  or children that disappear before removal, while retaining the guards
  on the remaining selection and requiring new confirmation for a
  replacement path.
- Agent requests - Let over-limit marks wait for a person in Review,
  showing the selection's size and each disk's share. Agents cannot
  preview or approve their removal; the person must confirm the exact
  selection and mode, even with relaxed Safety settings. Changing the
  agent's request clears any entered approval.
- macOS capacity - Limit native Available queries to at most one per
  mounted volume per minute across scan completion and the live meter,
  reducing CacheDelete log traffic. Raw free space still updates on each
  tick; chooser, report, MCP and removal readings make no such queries.

## v0.26.0

- Save scan reports - Add a remembered Save a usage report option to the
  local scan chooser, enabled by default. A completed chooser scan saves
  one report and refreshes an open Usage History window. Use File > Save
  Usage Report to save other completed local scans; rescan first if files
  have been removed. Stopped, failed and SSH scans save no report.
- Scan chooser - Double-click a listed root to start scanning it. A single
  click still selects it, and the Directory text field keeps its behavior.
- macOS capacity - Headline the OS Available estimate when valid, with
  Free now and Purgeable beneath it, across Explore, Review and Done.
  Fall back to Free when the estimate is missing or invalid. The physical
  bar, removal guards and measured recovery still use raw free space;
  projections avoid counting already purgeable bytes twice.

## v0.25.0

- Private sizes - Choose On disk, Private or Apparent from the Sizes menu.
  For local macOS scans with APFS clone metadata, Private sizes tiles by
  what each file or folder holds alone, without rescanning. Show both
  private and on-disk figures where they differ and there is room.
- Private ranking - Rank the List view, keyboard tile traversal and
  breadcrumb sibling menu by private size when Private is selected. MCP
  listings and searches accept `by: "private"`, and searches can filter
  with `min_private_bytes`. Shared or unknown clone allocation is left out
  of private size; removal guards and the free-space meter keep their rules.
- Remembered Sizes - Save On disk or Private for the next launch and carry
  the active choice through Restart as Administrator. Apparent remains a
  per-launch scan choice. Use `--sizes on-disk|private|apparent` to override
  the saved choice for one launch.
- Usage reports - Preserve a folder's own read errors separately from its
  children's. Comparisons now keep a missing path's size unknown when the
  folder's own listing may have hidden it, even if a kept subfolder also
  had read errors.

## v0.24.1

- Usage reports - Save a compact folder-level record with `pwrdisk report`
  and compare two with `pwrdisk report-diff`. Keep folders above a chosen
  threshold, plus the root, without listing individual files. Use `--save`
  to keep reports in PwrDisk's private reports folder.
- Usage History - Open File > Usage History to browse saved reports and
  compare Before and After. Show each folder's own change without counting
  it again under parents, alongside free-space changes and what the listing
  cannot explain. Folders kept in only one report are described as below
  the threshold or absent, rather than assumed new or deleted.
- Hover cards - Place treemap cards using their measured size so long paths
  and wrapped details stay inside the window. Keep control tooltips clear
  of the client-side border and resize ring on Linux and Windows.

## v0.24.0

- MCP skills - Make skill discovery return complete results with cache
  metadata, so clients supporting the MCP Skills extension can load and
  verify the bundled skills. Plain resources and the read-skill tool remain
  available to other clients.
- Scroll and pinch zoom - Make zoom follow input travel rather than event
  count, so a light trackpad swipe no longer races through directories.
  Stop when the directory under the pointer fills the view, then show a
  progress bar and destination hint as you push further to open it.
- Gesture navigation - Open or leave at most one level per scroll gesture.
  Momentum can zoom but cannot trigger a level change; reversing or pausing
  clears the push. Scrolling over a file with nothing to open no longer
  magnifies it like a page.
- Panning - Drag to pan a zoomed view, with movement clamped to the layout.
  A drag on the selection no longer opens it accidentally. Shift-scroll
  pans both ways; the keyboard hint now says that hjkl selects tiles.
- Treemap labels - Keep descenders visible in slim directory bands and
  leave padding before the right edge of long names. Draw hover, selection
  and marked rings above labels so text cannot cover them.

## v0.23.1

- Treemap navigation - Open the clicked directory directly, however deep its
  tile is drawn, instead of opening one intermediate level at a time. A file
  opens its containing directory and remains selected; a double- or
  triple-click still opens at most once.
- Navigation motion - Grow the clicked tile to fill the window while its
  neighbours slide off the edges. Match both width and height, and give
  larger zooms more time in either direction. Reduced Motion still lands
  immediately.

## v0.23.0

- Desktop MCP - Make the running desktop own MCP tools, skills, reports and
  execution, so they match the desktop installation. `pwrdisk mcp` now
  requires an already running desktop and never launches it. For independent
  scans and marks without a window, use `pwrdisk mcp --standalone`.
- MCP connections - Report desktop and relay versions separately and resolve
  relative tool paths from the connecting command's working directory.
  Keep removal previews isolated between clients. After upgrading, restart
  the MCP connection with the updated executable and reload its tools and
  skills; desktop exit ends the connection without replaying calls.
- Free-space meter - Show space writable now as Free, with Used and Free
  adding up to Total before rounding. Show native allocation and capacity
  including reclaimable space separately, keeping Explore and Review
  projections consistent and Marked visible in short windows.
- Removal guards - Allow ordinary directories reached through a scan-root
  alias on another volume when they are not mount points. Compare each
  directory with its resolved parent while preserving mount protections
  and treating a selected symlink as the link itself.

## v0.22.0

- Size units - Choose and save Platform default, Decimal or Binary in
  Settings > General. Platform default uses decimal units on macOS and
  binary units on Windows and Linux; the choice applies throughout the
  window, exported prompts and MCP reports.
- macOS disk accounting - Include Data-only files in whole-disk scans
  without counting mapped aliases twice. Label readable file allocation
  Scanned, separately from the OS disk meter's Used and Available figures.
  Available includes purgeable space; recovery projections avoid counting
  that space again.
- Messaging approval - Approve concrete MCP removal proposals through
  supported clients' human confirmation controls, including PwrAgent
  messaging. Each proposal names its paths, action, expiry and limits;
  unsupported clients can use native Review. A linked local window and
  explicit human approval remain required.
- Removal previews - Reject MCP removal when a selected object, its parent
  or scan root has been replaced since the preview. Expired, cancelled or
  replayed approvals cannot start a new write; changed selections require
  a fresh proposal and approval.

## v0.21.0

- APFS reclaim estimates - Use measured private allocation for the reclaim
  lower bound projected onto the disk meter. Shared clone data contributes
  only to the possible upper bound, with a partial estimate even when every
  known reference to a clone ID is selected. Modified clones can retain
  shared blocks under a different ID, including outside the scanned root;
  selecting the known group no longer promises those blocks will be freed.
- Agent ranking - Keep measured private allocation available to MCP ranking
  when only shared-extent relationships are uncertain. Missing metadata,
  incomplete scans and inconsistent observations still prevent a known
  private-byte ranking value. Tile weights and hardlink accounting stay
  unchanged.
- macOS preflight - Use bulk directory metadata for cache inspection to
  reduce per-file work on large selections. Preserve deep-path support,
  relocated-cache recognition, mount boundaries, symlink handling and
  inspection limits; capacity remeasurement keeps the scanner's accounting.
- Window restoration - Grow saved windows to the requested minimum size,
  capped by the destination display, before fitting them on screen. Frames
  saved on a scaled laptop or with a tiny size now restore at a usable size
  when the display has room.

## v0.20.0

- Output inventory - Add read-only `pwrdisk_find_outputs` for build output,
  installed dependencies, caches and temporary, scratch, log and Trash
  locations. Filter by type or language family, evidence, size and newest
  file-write age; sort oldest first or largest first. Cargo output requires
  metadata and Git tracking checks rather than a directory name alone.
- Inventory context - Keep nested output types visible, identify enclosing
  matches and count overlapping listed bytes once. Report evidence strength,
  scan limitations and inspection bounds. A result identifies output rather
  than proving it is safe to delete or promising recovered space. Linked
  queries preserve the window's navigation, marks and removal previews.
- Protected paths - Protect shared system containers such as /Applications
  as a whole while eligible individual contents remain removable. Expand
  Unix system-state and Windows installation, boot and volume-metadata
  protections. Marking, Review and the worker share the same guards.
- Root aliases - Apply system, home, profile and mount protections through
  symlinked scan roots and macOS Data-volume aliases. One-filesystem scans
  respect nested mounts under those spellings. Removing a selected symlink
  still unlinks the entry without following its destination.
- Deep paths - Inspect and remeasure deeply nested Unix trees without
  failing solely because their full paths exceed the OS lookup limit.
  Relocated-cache detection, unreadable-directory refusals, mount boundaries
  and non-followed descendant symlinks retain their checks.
- Capacity checks - Share the scanner's accounting with the removal
  recheck, including hardlink de-duplication across the selection and the
  chosen size policy. Check reviewed and fresh totals separately against
  each disk's ceiling, avoiding double charges from changed walk order.
  APFS clone savings remain separate from the capacity budget.
- Preflight status - Show Checking selection before dispatching removal.
  A refused preflight leaves rows waiting and reports that no selected
  paths were removed. Label the signed measurement Free-space change;
  other volume activity can make it negative.
- Nested removals - Preserve all previously removed scanned bytes when a
  later removal absorbs an enclosing directory. Remaining marks, MCP
  listings and searches, and Worth a look totals now agree without double
  discounts; each run still reports only its own removal.
- Review inspection - Inspect marked trees for relocated supported caches
  in the background before enabling raw-removal confirmation. Show the
  refusal and route to Cache cleanup before the worker runs; unrelated
  marks can still be removed after the affected mark is cleared.
- Classification - Distinguish Temporary, Diagnostic logs and Trash from
  caches, including scans started inside those locations. Preserve Git,
  VM and protected-store ownership, and accept all core category filters
  in MCP find.
- Compatibility - The window link now uses protocol version 10. Update
  and restart both the PwrDisk window and MCP process together.

## v0.19.0

- Cleanup routing - Send paths to Cache cleanup only when PwrDisk
  positively recognizes a cache whose owner has a supported cleanup
  command. Cargo build output, virtual environments, generic cache names,
  bare cache tags and caches for pnpm, Homebrew or Puppeteer use ordinary
  Trash or Permanent removal, with the usual guards, limits and consent.
- Cache recognition - Keep supported owners' cache roots and contained
  caches in the cleanup flow, including relocated layouts and wrappers.
  Recognize pnpm's independent store and metadata locations, Playwright's
  npm environment aliases and Puppeteer's home cache for owner proposals,
  without probing unsupported owners or adding cleanup commands for them.
- Active-use checks - Check the running process's executable image as well
  as its arguments before cache cleanup, so a native owner cannot escape
  detection by changing its command-line name. Detection remains best
  effort; stop owning tools before approval.
- Development screenshots - Add opt-in offscreen macOS rendering of the
  real app views with contrived fixtures, scripted scenarios and native
  text. The renderer does not open an on-screen window or send OS input,
  and it is unavailable in release builds.

## v0.18.0

- Cache cleanup - Check owners in Review to prepare a proposal for each
  marked cache. Choose Skip (the default), the owner's exact command, or
  Delete files per path. Ordinary Trash and Permanent removal now refuse
  recognized caches, including caches inside a selected parent.
- Owner commands - On macOS and Linux, support verified versions of npm,
  npx, uv, pip/pip3 and Cypress. Preview the executable, version, arguments,
  configured root, effects and full scope, including unselected siblings.
  Recheck before running; a missing, unsupported, failed or cancelled
  command never falls back to deleting files.
- Playwright - Add owner cleanup for the installed JavaScript CLI versions
  1.64.0 and 1.64.1. The preview names the configured browser cache and
  explains that uninstalling all managed browser versions affects other
  projects sharing it. Owner commands for pnpm, Homebrew and Puppeteer
  remain unavailable; Windows supports cache inspection only.
- Direct cache deletion - Delete files acts only on the selected path and
  requires its own disclosure and consent, separate from owner approval.
  Choose Trash or permanent deletion for the run. This action is available
  on macOS and Linux; unknown caches are never labelled disposable.
- Cleanup safety - Charge each owner's whole scope against the capacity
  limit, reject conflicting overlapping choices, and refuse paths whose
  owners are in use, including versioned pip launchers and uvx. Active-use
  detection is best effort; stop owning tools before approval. Exports
  retain only marked paths and cannot become raw cache-deletion scripts.
- Cleanup results - Report each step's success, failure, cancellation or
  skipped state, keeping scope allocation separate from observed volume
  change. Stop cancels the active owner command; failed steps do not prevent
  later steps from running. Cache cleanup always rescans, including after
  partial failure, without treating a retained cache root as deleted.
- Agent cleanup - MCP previews return per-path proposals before consent.
  Decided previews bind every path's action and deletion mode to a
  single-use confirmation; approving owner commands cannot approve direct
  file deletion. Status reports retain per-path cleanup results.
- APFS scans - Reduce clone-accounting memory and repeated metadata work,
  share identical clone records, and avoid private-extent walks for freshly
  confirmed fully shared clones. Modified clones and incomplete metadata
  keep the conservative queries and estimates.
- Scan performance - Relayout indexed trees in parallel without a second
  node array, reduce shared-store locking, and discover artifact roots in
  parallel. Tune the default macOS worker count to reduce APFS contention
  while preserving explicit worker budgets.
- Hardlink estimates - Keep partial-estimate flags independent of directory
  merge order, including conflicting link counts, clone facts or allocation
  observations. Inconsistent observations remain marked partial.
- Legend and tooltips - Use the only pill, or `o` on a focused legend chip,
  to switch a kind or age filter to that chip alone. Normal clicks still
  combine or cycle chips. Delay tooltips and position them clear of the
  pointer so they do not cover nearby controls.
- Compatibility - The window link now uses protocol version 9. Update
  and restart both the PwrDisk window and MCP process together.

## v0.17.0

- Artifact assessments - Distinguish Detected artifacts from Suggested for
  review cleanup candidates in the inspector and MCP reports, with the
  identification evidence and guidance shown before marking. Recognize
  more developer dependency and build-cache layouts without treating whole
  tool homes or generic build folders as disposable.
- VM and Git data - Identify virtual disks, checkpoints, saved VM memory,
  Git metadata and worktrees without recommending their removal. VM and
  Git contents also prevent enclosing directories from being suggested as
  a whole. Review warns when marked VM data may hold unique work.
- Protected folders - Refuse protected paths before they can be marked.
  Protect the profiles folder and each home directory directly beneath it
  on macOS, Linux and Windows, including Linux's linked `/home` spelling.
  Contents inside a home remain eligible under the other removal guards.
- Removal limits - Require Mark anyway to mark beyond the configured
  capacity limit. Review defaults to a second, typed confirmation naming
  each affected disk and its share. Each disk is held to its own confirmed
  share; growth beyond it is refused. Settings > Safety offers a checkbox
  or no second step instead of typing, and an Off choice for the window.
- Agent limits - Agents cannot use the person's over-limit override. They
  retain the default 5% limit when the window's limit is Off, both at the
  preview and when the removal worker remeasures the selection.
- Removal outcomes - A worker that cannot start now finishes with every
  item marked failed. MCP reconciles a preview's exact native-UI removal
  outcome before issuing another request, including cancellation or errors
  in an outstanding confirmation form. Observed volume changes retain
  their sign rather than reporting a decrease in free space as zero.
- Agent planning - Add read-only `pwrdisk_rank` to compare up to 50 explicit
  candidates, `pwrdisk_retention` for a bounded macOS Time Machine snapshot
  presence check, and `pwrdisk_read_skill` for embedded guidance. Snapshot
  presence does not quantify retained bytes or guarantee recovered space.
- Agents settings - Put connection status, copyable MCP setup commands and
  the first prompt in Settings > Agents (MCP), also reachable from Help >
  Connect an AI Agent (MCP) and the connected-agent indicator.
- Notices - Show transient notices as timed toasts, keep errors until
  dismissed, and offer Undo after Unmark all. Copy buttons confirm in place.
  Toasts, floating menus and list controls no longer activate content
  underneath the pointer. Scan headings no longer clip letter descenders.
- Side panel - Pin section headers while their rows scroll. Short or
  zoomed windows fold secondary selection figures and empty sections,
  keeping assessments, marking actions and the disk meter accessible.
- Legend - Show each filter chip's size across the whole scan and keep the
  legend on one row. Empty, tiny or overflowing kinds move into a +N menu;
  active filters remain visible. Rename Reclaimable to Suggested to match
  the distinction between identification and cleanup assessment.
- Compatibility - The window link now uses protocol version 7. Update
  and restart both the PwrDisk window and MCP process together.

## v0.16.0

- Removal progress - Keep the complete approved list available from the
  start of removal through Done. Each row shows whether it is waiting,
  being removed, in trash, removed, failed or not reached after Stop, with
  failures explained beside the affected item.
- Following removal - Follow the item being processed automatically.
  Scroll it out of view to pause following; use Follow the removal or
  scroll back to resume. Large lists draw only the rows in view.
- Removal totals - Show running progress, listed bytes, private-byte
  estimates, observed free-space change and the disk meter beside the
  list. Keep the final results and the ledger of removals since the scan
  available on Done; moving to trash explains why space is not yet freed.
- Review rows - Show each item's category or reclaim reason and its parent
  folder consistently across Review, Removing and Done. Deep paths shorten
  in the middle to fit one line; tooltips and accessible names retain the
  complete path. Narrow windows move the progress sidebar below the list.
- Git status - Check selected checkouts promptly and hovered checkouts
  only after a pause, with at most two checks at once and a five-second
  limit. Keep cached answers while refreshing, cancel checks on a rescan
  or source change, and stop periodic refreshes while the window is in the
  background. Slow checkouts report too large to check.
- Git inspection - Avoid checkout-defined hooks, filters and network
  access when inspecting repositories. Checkouts with their own filters
  report changes unknown, and macOS does not prompt to install developer
  tools merely because a checkout was selected.
- Responsiveness - Stop rereading checkout metadata and saved Safety
  settings on every frame. Run Git checks on separate threads so they do
  not occupy the app's shared background workers.

## v0.15.0

- Large scans - Use less memory for file names and allocation records,
  classify large trees in parallel, and quit without waiting for every
  file record to be freed on the main thread.
- APFS sharing - Show private and shared bytes per entry in the inspector,
  hover cards, List view and MCP reports. Reclaim estimates account for
  the selected set together, including clones, and distinguish known
  savings from uncertain bounds without changing treemap weights.
- Agent estimates - Add read-only `pwrdisk_estimate` for up to 200 paths,
  with accepted, covered and refused paths, per-volume reclaim bounds,
  and bounded discovery of other clone holders. Estimates do not mark
  paths or authorize removal.
- List view - Switch between Treemap and List from the title strip or
  Cmd/Ctrl+1 and Cmd/Ctrl+2. Browse the complete file list with paging,
  keyboard navigation and accessible names. Less-used toolbar controls
  move into an overflow menu when space is tight.
- Legend filters - Cycle category, age and Reclaimable chips through only,
  hidden and shown. Filters apply to Treemap, List and search, with partial
  folder sizes and an explicit empty result. Marking a partly shown folder
  still marks the whole folder; the inspector explains this.
- Marked totals - Keep the combined marked size, reclaim estimate and
  Review button visible above the Disk meter, with marked paths first in
  the side panel.
- Treemap navigation - A click selects; clicking the selection opens one
  level toward it. Double-clicks no longer skip through multiple levels.
  Improve tile contrast, strike marked names and underline search matches
  without adding prefixes to file names.
- Removal - Keep the scan snapshot by default instead of starting a full
  rescan after every removal. Removed entries stay greyed out and cannot
  be marked again until a rescan. Choose Move & rescan or Delete & rescan
  when a fresh tree is wanted; MCP removal also accepts `rescan`.
- Freed space - Keep a ledger of removals since the scan, separating listed
  bytes, private-byte estimates and the measured free-space change. MCP
  status exposes the ledger, and listings and searches identify entries
  removed since the scan.
- Removal checks - Allow entries inside macOS `/tmp` and `/var/tmp` while
  keeping the temporary-directory roots and other system paths protected.
  Fix Windows volume-capacity checks for individual files. Confirmation,
  capacity limits and the other removal guards still apply.
- Keyboard and accessibility - Improve focus traversal, modal containment,
  source and scan status, Review summaries, document reading and Logs
  selection. Expose text and search values to native accessibility APIs.
  Help, Settings and readers reflow through 200% interface zoom, and
  directory navigation honors Reduce motion.
- Window placement - Remember the main window's position and size,
  keep restored windows on screen, and open macOS windows on the active
  display. Improve Settings organization, About build information and
  platform-specific dialog button placement.
- Updates - Show checking and download progress, keep a downloaded update
  ready across later checks, and offer Restart from a persistent title-strip
  chip. Restart runs once in the background and saves the window position.
- SSH and volumes - Preserve POSIX paths for Unix SSH hosts on Windows,
  omit Linux kernel pseudo-filesystems from source discovery, and handle
  escaped mount sources consistently. Searches retain matching nested
  empty directories.
- Compatibility - The window link now uses protocol version 6. Update
  and restart both the PwrDisk window and MCP process together.

## v0.14.0

- Removal safety - Settings > Safety adds a per-operation limit, defaulting
  to 5% of each volume's capacity, for both manual and MCP removal. The
  complete selection is re-measured before removal; oversized, unreadable
  or unknown-capacity selections are refused.
- AI-assisted removal - Preview the marked paths, size and trash/permanent
  mode before confirming removal through the MCP client's interactive
  form. Confirmation is expiring and single-use; changed marks, mode or
  safety settings require a new preview. Clients without form support
  use human Review instead. Removal requires a linked local window, and
  Trash never falls back to permanent deletion.
- Agent browsing - Listing never moves the window, including requests
  from older clients that pass `show`. Navigation uses an explicit
  `pwrdisk_show` request when the user asks to follow or open a path.
- Cleanup candidates - Recognize verified pnpm package stores without
  classifying the executable, global tools or the whole installation as
  disposable. Unknown aggregates retain their own category, and legacy
  Google Drive folders are recognized as synced data.
- Scan context - Linked MCP status reports allocated/apparent size,
  hidden-entry inclusion and unreadable counts. macOS reports explain
  APFS sharing and distinguish listed bytes from potential savings;
  cleanup searches explain removal eligibility without adding marks.
- Compatibility - The window link now uses protocol version 3. Update
  and restart both the PwrDisk window and MCP process together.

## v0.13.0

- Downloads - Add stable filenames for the universal macOS DMG and both
  Linux tarballs so the README's download buttons keep working across
  releases. Versioned downloads remain available.
- Documentation - Put downloads, installation and a quick tour first in
  the README, with detailed usage and build instructions in separate
  guides.
- Third-Party Notices - Include the socket2 attribution required by the
  Windows agent-window link and refresh notices for this release.

## v0.12.0

The first PwrDisk release, continuing from disktree 0.11.0 with local and
SSH exploration, AI-assisted review, and signed installers.

- PwrDisk - The app, binary and bundle are PwrDisk (`pwrdisk`,
  `com.pwrdrvr.pwrdisk`), a maintained fork of tobi/disktree. A Power
  Efficiency preset saved by disktree is still read until PwrDisk saves one.
- macOS - A drag-to-install DMG with a universal app (Apple silicon and
  Intel), signed with a Developer ID, notarized and stapled.
- Windows - `PwrDisk-win-Setup.exe`, a per-user MSI and a portable zip for
  x64, and the same for ARM64 (`PwrDisk-win-arm64-*`), signed through Azure
  Artifact Signing. Setup installs to your profile without administrator
  rights and adds a Start menu shortcut.
- Sources and SSH - Choose a local volume or an SSH host and root before
  scanning. Explore remote disks with live scan progress and treemap
  previews, then export a cleanup plan; remote scans are read-only.
- AI agents - `pwrdisk mcp` lets an agent inspect disk usage and mark an
  agreed cleanup list. Marks appear in the open window on macOS, Linux
  and Windows, and the agent can open Review for you. Only a person can
  confirm removal. Embedded skills explain each system's storage and
  cleanup cautions.
- Scan progress - Whole-drive scans show estimated byte coverage and
  average files per second, followed by an explicit finalizing state.
  Progress scrolls in short windows while the free-space meter stays
  visible. Folder and filtered scans keep counts when no compatible
  total is available.
- APFS space estimates - Show clone sharing separately from treemap
  sizes and estimate what the marked set can reclaim together. Retained
  clones and hardlinks reduce projected savings; the volume meter uses
  the conservative estimate and reports measured free space after removal.
- macOS service stores - Show measured Spotlight-index and FSEvents
  usage when readable, label partial results, and keep those stores
  protected from raw removal. Unreadable service stores do not produce
  repeated Full Disk Access hints.
- Explore and Review - Custom window chrome and faster marking, path
  lookup and review keep large cleanup queues responsive.
- Updates - Copies installed from the DMG, Setup.exe or the MSI check
  GitHub Releases at startup and every six hours, and download a newer
  release in the background. Shift-U (or PwrDisk › Check for Updates… on
  macOS) opens Settings › Updates; Restart to update installs a download
  at once, and otherwise it installs when PwrDisk quits. Pick Stable or
  Beta, Latest or Prerelease there; a copy follows the channel its version
  implies until you do.
- Settings and Help - Shared menus, separate Updates, Diagnostics and
  About panes, and offline Changelog, License and Third-Party Notices
  windows make support information easier to find. Copy Diagnostics Info
  omits scanned paths, SSH hosts and volume names.
- Logs - A live viewer adds wrapped lines, search with Filter and
  Highlight modes, context rows, line selection, and marks for copying
  just one action's output. Following pauses while you read, and display
  preferences persist. Logs record counts and durations, never scanned
  paths.
- Linux - The tarball and `install.sh` are unchanged. Linux copies do not
  update themselves; download the next release.

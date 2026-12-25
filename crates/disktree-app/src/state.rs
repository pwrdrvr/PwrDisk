//! Application state and every mutation the UI can perform.
//!
//! The screens in [`crate::views`] are pure functions of this state; all the
//! decisions — what is selected, what a mark means, what a key does, when to
//! re-scan — live here so they can be reasoned about in one place.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use disktree_core::access::file_table_readable;
use disktree_core::filter::{Keep, Matches, filter_with, find_ignoring_case};
use disktree_core::insights::{Candidate, Weighing, worth_a_look};
use disktree_core::path_style::PathStyle;
use disktree_core::removal::{
    Plan, ReadOnlyDecision, ReadOnlyPolicy, RemovalEvent, RemovalHandle,
    RemovalMode, Target, TrashBackend, detect_trash_backend, plan,
    plan_for_review,
};
use disktree_core::scan::{Known, ScanHandle, ScanOptions, ScanSnapshot};
use disktree_core::space::{
    SpaceInfo, device_for, invalidate_display_space_cache,
    space_info as raw_space_info, volume_root_for,
};
use disktree_core::tree::{Metric, Node, Tree, path_of};
use disktree_core::treemap::{
    LayoutOptions, Rect, Tile, TileKind, hit, layout_filtered,
};
use gpui_kit::base::input::{InputEvent, InputState};
use gpui_kit::{
    AppContext as _, Context, Entity, FocusHandle, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, NavigationDirection, Pixels, Point, Render,
    ScrollWheelEvent, Size, Window, px, size,
};
use gpui_omarchy::{ActiveTheme as _, Status};
use rustc_hash::FxHashSet;

use crate::git_store::{self, Ask, GitProbe, GitStore, Wanted};

use crate::marks::{Marks, is_hidden};
use crate::treemap_view::{Mosaic, TileDeco};

// Harnesses read real raw counters on fixtures, never a purgeable estimate.
use crate::meter::{read as space_info, refresh as refresh_meter};

/// What a tile's colour says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorMode {
    /// The kind of data it is.
    #[default]
    Kind,
    /// How long since anything in it was written.
    Age,
}

/// A trail crumb's sibling menu, open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrumbMenu {
    /// Crumbs of the directory whose children are listed.
    pub parent: Vec<usize>,
    /// The listed child the crumb stands for.
    pub current: usize,
    /// The row the arrow keys are on, as an index into [`Disktree::siblings`].
    pub highlighted: usize,
}

/// One row of a sibling menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sibling {
    /// Index among the parent's children.
    pub index: usize,
    pub name: String,
    pub value: u64,
    pub category: disktree_core::classify::Category,
    pub is_dir: bool,
}

/// Rows a sibling menu lists; the rest are counted.
pub const SIBLING_ROWS: usize = 24;

/// One step of the trail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Crumb {
    /// A directory above the scanned root: going there scans only what is
    /// new at that level.
    Above(PathBuf),
    /// A directory in the tree, by crumbs from the scanned root.
    Tree(Vec<usize>),
}

/// The side panel's width in rem: default and limits. In rem, so interface
/// zoom scales it with everything it holds.
pub const PANEL_REMS: f32 = 23.0;
pub const PANEL_MIN_REMS: f32 = 17.0;
pub const PANEL_MAX_REMS: f32 = 44.0;

/// The panel width, in rem, for its left edge at `pointer_x` in a window
/// `viewport` pixels wide: between its limits, and never so wide that the
/// mosaic is squeezed below the panel's own minimum.
pub fn panel_width(pointer_x: f32, viewport: f32, rem: f32) -> f32 {
    let width = (viewport - pointer_x) / rem;
    let max =
        (viewport / rem - PANEL_MIN_REMS).clamp(PANEL_MIN_REMS, PANEL_MAX_REMS);
    width.clamp(PANEL_MIN_REMS, max)
}

/// How many "worth a look" findings the panel lists, and how many once
/// "Show more" is asked for: the rest of what the scan found plausible.
pub const INSIGHT_LIMIT: usize = 6;
pub const INSIGHT_MORE: usize = 30;

/// The most levels drawn at once. The depth hint's click wraps here, so
/// it has to be the same number the keys stop at.
const DEPTH_LIMIT: u32 = 6;

/// The menu bar's Undo, as each system spells it; `u` works everywhere.
pub const UNDO_KEYS: &str = if cfg!(target_os = "macos") {
    "\u{2318}Z"
} else {
    "Ctrl+Z"
};

/// Who started a removal, which decides the limit its worker is held to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Remover {
    /// The window's limit, raised only by Review's confirmation.
    Person,
    /// The agent limit, which nothing in the window raises.
    Agent,
}

/// Which screen the app is showing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Screen {
    /// Walk the treemap and mark what should go.
    #[default]
    Explore,
    /// Review every marked path and choose how to remove them.
    Review,
    /// A removal is running.
    Running,
    /// The removal finished; show what happened.
    Done,
}

/// The treemap view transform: `screen = (base - origin) * scale`.
///
/// All viewport geometry stays in the base space of an unzoomed layout, so pan
/// and zoom never require a re-layout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub scale: f32,
    pub origin_x: f32,
    pub origin_y: f32,
}

impl Default for View {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl View {
    pub const IDENTITY: Self = Self {
        scale: 1.0,
        origin_x: 0.0,
        origin_y: 0.0,
    };
    pub const MIN_SCALE: f32 = 1.0;
    /// Past this, zooming again descends into whatever is under the cursor
    /// instead of magnifying further: the continuous "keep zooming and you are
    /// inside" gesture, with a breadcrumb to walk back out.
    pub const MAX_SCALE: f32 = 5.0;

    pub fn project(&self, rect: Rect) -> Rect {
        Rect::new(
            (rect.x - self.origin_x) * self.scale,
            (rect.y - self.origin_y) * self.scale,
            rect.w * self.scale,
            rect.h * self.scale,
        )
    }

    /// Viewport point to base-space point.
    pub fn unproject(&self, x: f32, y: f32) -> (f32, f32) {
        (
            x / self.scale + self.origin_x,
            y / self.scale + self.origin_y,
        )
    }

    /// Zoom by `factor` toward `(x, y)` and no further than `ceiling`.
    ///
    /// The base point under `(x, y)` stays put, which is what makes a wheel
    /// zoom feel pointed at the tile rather than at the window.
    pub fn zoomed_at(&self, x: f32, y: f32, factor: f32, ceiling: f32) -> Self {
        let scale = (self.scale * factor).clamp(Self::MIN_SCALE, ceiling);
        let (base_x, base_y) = self.unproject(x, y);
        Self {
            scale,
            origin_x: base_x - x / scale,
            origin_y: base_y - y / scale,
        }
    }

    /// The scale at which `rect` exactly fits the viewport.
    pub fn fit_scale(rect: Rect, area: Size<Pixels>) -> f32 {
        let width = area.width.as_f32().max(1.0);
        let height = area.height.as_f32().max(1.0);
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return Self::MIN_SCALE;
        }
        (width / rect.w).min(height / rect.h)
    }

    /// The region of the base layout the viewport currently shows.
    pub fn visible_base(&self, area: Size<Pixels>) -> Rect {
        let width = area.width.as_f32().max(1.0);
        let height = area.height.as_f32().max(1.0);
        Rect::new(
            self.origin_x,
            self.origin_y,
            width / self.scale,
            height / self.scale,
        )
    }

    /// Keep the viewport inside the layout: no empty margins, ever.
    pub fn clamped(self, area: Size<Pixels>) -> Self {
        let width = area.width.as_f32();
        let height = area.height.as_f32();
        let max_x = (width - width / self.scale).max(0.0);
        let max_y = (height - height / self.scale).max(0.0);
        Self {
            scale: self.scale,
            origin_x: self.origin_x.clamp(0.0, max_x),
            origin_y: self.origin_y.clamp(0.0, max_y),
        }
    }
}

/// A left press on a zoomed mosaic. Past [`DRAG_SLOP`] it pans the view;
/// released before that, it was a click.
#[derive(Clone, Debug)]
struct Drag {
    start: Point<Pixels>,
    origin: (f32, f32),
    moved: bool,
    /// The selection, pressed again: it opens on release, unless the press
    /// became a drag. Opening on the press would change the level under a
    /// hand that meant to pan.
    open: Option<Vec<usize>>,
}

/// How far a press may wander, in pixels, and still be a click.
const DRAG_SLOP: f32 = 4.0;

/// How long the pointer rests in the gutter between an open directory's
/// children before the panel describes that directory. A pointer going
/// from one child to the next crosses the gutter in a few milliseconds,
/// and a slow one in a few tens, so the panel goes from tile to tile
/// without flashing the parent between them. Tiles and name bands are
/// described at once; only the gutter waits.
pub const HOVER_SETTLE: Duration = Duration::from_millis(80);

/// What the push bar is pushing toward, for the status bar and the mosaic.
#[derive(Clone, Debug, PartialEq)]
pub struct PushCue {
    pub edge: crate::wheel::Edge,
    /// How full the bar is, `0..=1`.
    pub progress: f32,
    /// Where the directory being opened is drawn, in base space.
    pub ring: Option<Rect>,
}

/// A layout transition: the region the user is looking at, and where that same
/// region lands in the layout being switched to.
///
/// Every descending or ascending move is one region of the tree changing
/// address. Each tile is drawn from where that region *was* to where it *is*,
/// so the tiles inside the directory that is being entered grow into place.
/// That is what makes "zoom in and descend" read as one motion: the newly
/// visible level is always larger than it was a moment ago, never smaller.
///
/// Width and height map separately. A tile is rarely the viewport's shape,
/// and a single scale would start the new level as a box that over- or
/// underfills the tile that was clicked, which reads as something other than
/// that tile growing.
#[derive(Clone, Debug)]
pub struct LayoutTransition {
    /// The region in the old frame, in viewport coordinates.
    src: Rect,
    /// The same region in the new frame, in viewport coordinates.
    dst: Rect,
    started: Instant,
    duration: Duration,
    /// The level being left, as it was on screen, when the new one grows
    /// out of one of its tiles. It is drawn behind the new level and pushed
    /// out by the same motion, so the neighbours of the tile slide off the
    /// edges instead of vanishing on the first frame. The entered tile and
    /// everything inside it are left out: the new level covers that region.
    outgoing: Vec<Tile>,
}

/// The shortest and longest a transition runs, and how much longer each
/// doubling of scale makes it. Long enough to see which tile became the
/// window; short enough that the next click never waits on it.
const TRANSITION_BASE_MS: f32 = 170.0;
const TRANSITION_PER_DOUBLING_MS: f32 = 55.0;
const TRANSITION_MAX_DOUBLINGS: f32 = 4.0;

impl LayoutTransition {
    fn new(src: Rect, dst: Rect) -> Self {
        // How far the camera travels, the same going in as coming out: the
        // linear scale between the two regions, as a number of doublings.
        let area = |rect: Rect| (rect.w * rect.h).max(1.0);
        let factor = (area(src) / area(dst)).sqrt();
        let doublings = factor
            .max(factor.recip())
            .log2()
            .clamp(0.0, TRANSITION_MAX_DOUBLINGS);
        let millis =
            doublings.mul_add(TRANSITION_PER_DOUBLING_MS, TRANSITION_BASE_MS);
        Self {
            src,
            dst,
            started: Instant::now(),
            duration: Duration::from_secs_f32(millis / 1000.0),
            outgoing: Vec::new(),
        }
    }

    /// How much smaller the region was than it is, per axis.
    fn scale(&self) -> (f32, f32) {
        let ratio = |from: f32, to: f32| if to > 0.0 { from / to } else { 1.0 };
        (ratio(self.src.w, self.dst.w), ratio(self.src.h, self.dst.h))
    }

    /// Where a rectangle in the new layout was, before the switch.
    fn origin_of(&self, rect: Rect) -> Rect {
        let (sx, sy) = self.scale();
        Rect::new(
            (rect.x - self.dst.x).mul_add(sx, self.src.x),
            (rect.y - self.dst.y).mul_add(sy, self.src.y),
            rect.w * sx,
            rect.h * sy,
        )
    }

    /// Where a rectangle of the old frame goes: the inverse of `origin_of`,
    /// so the level left behind moves exactly with the one growing over it.
    fn destination_of(&self, rect: Rect) -> Rect {
        let (sx, sy) = self.scale();
        let (sx, sy) = (sx.max(f32::EPSILON), sy.max(f32::EPSILON));
        Rect::new(
            (rect.x - self.src.x) / sx + self.dst.x,
            (rect.y - self.src.y) / sy + self.dst.y,
            rect.w / sx,
            rect.h / sy,
        )
    }

    /// The eased progress at this instant, or `None` once it has finished.
    fn progress(&self) -> Option<f32> {
        let elapsed =
            self.started.elapsed().as_secs_f32() / self.duration.as_secs_f32();
        (elapsed < 1.0).then(|| 1.0 - (1.0 - elapsed).powi(3))
    }

    /// The rectangle to draw at this instant, and whether the transition is
    /// still running.
    fn sample(&self, rect: Rect) -> (Rect, bool) {
        match self.progress() {
            Some(eased) => (lerp_rect(self.origin_of(rect), rect, eased), true),
            None => (rect, false),
        }
    }

    /// The tiles of the level being left, where they are at this instant.
    /// Those already pushed wholly out of `area` are dropped.
    fn outgoing_now(&self, area: Rect) -> Vec<Tile> {
        let Some(eased) = self.progress() else {
            return Vec::new();
        };
        let place =
            |rect: Rect| lerp_rect(rect, self.destination_of(rect), eased);
        self.outgoing
            .iter()
            .filter_map(|tile| {
                let rect = place(tile.rect);
                let inside = rect.x < area.right()
                    && rect.right() > area.x
                    && rect.y < area.bottom()
                    && rect.bottom() > area.y;
                inside.then(|| Tile {
                    rect,
                    header: tile.header.map(place),
                    ..tile.clone()
                })
            })
            .collect()
    }
}

/// `from` moved `eased` of the way to `to`, each edge in a straight line.
fn lerp_rect(from: Rect, to: Rect, eased: f32) -> Rect {
    let lerp = |a: f32, b: f32| (b - a).mul_add(eased, a);
    Rect::new(
        lerp(from.x, to.x),
        lerp(from.y, to.y),
        lerp(from.w, to.w),
        lerp(from.h, to.h),
    )
}

/// Layout for one (crumbs, area, options) combination.
struct LayoutCache {
    key: LayoutKey,
    tiles: Vec<Tile>,
}

#[derive(Clone, PartialEq)]
struct LayoutKey {
    crumbs: Vec<usize>,
    width: f32,
    height: f32,
    options: LayoutOptions,
    /// Bumped whenever the applied filter changes.
    filter: u64,
}

/// Directories left behind and come back from, for `<` and `>`.
///
/// Kept as absolute paths, not crumbs: a re-scan or a widening renumbers the
/// tree, and crumbs would then silently point at other directories.
#[derive(Clone, Debug, Default)]
pub struct History {
    pub back: Vec<PathBuf>,
    pub forward: Vec<PathBuf>,
}

/// How many directories back is remembered. Far more than anyone clicks
/// through, and small enough that pruning after a scan costs nothing.
const HISTORY_DEPTH: usize = 100;

/// Scan-derived display estimates; never cached removal authorization.
#[derive(Default)]
struct AccountingCache {
    tree: Weak<Tree>,
    root: PathBuf,
    // Total and scanned-volume subsets only: bounded by the current marks.
    estimates: Vec<(Vec<PathBuf>, disktree_core::sharing::Estimate)>,
}

/// The List view's order of one directory under private weights. Ranking
/// sorts every child, too much to repeat on each frame of a directory of
/// millions, so it is kept until the tree or the directory changes.
#[derive(Default)]
struct ListRank {
    tree: Weak<Tree>,
    crumbs: Vec<usize>,
    /// `None`: the tree's own order already is the rank.
    order: Option<Rc<[usize]>>,
}

/// What the scan made of each marked path, for Review's rows. Resolving a
/// path indexes every directory it passes through, which is too much to
/// repeat on every frame of a list of marks; this keeps the answer until
/// the tree changes. Bounded by the paths marked against one tree.
#[derive(Default)]
struct KindCache {
    tree: Weak<Tree>,
    root: PathBuf,
    kinds: rustc_hash::FxHashMap<
        PathBuf,
        (
            disktree_core::classify::Category,
            Option<disktree_core::classify::Reclaim>,
        ),
    >,
}

/// A paused permanent removal asking whether to restore owner write
/// permission on owned read-only directories inside the selected target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadOnlyPrompt {
    /// The marked target being removed.
    pub target: PathBuf,
    /// The first read-only directory encountered inside `target` (or `target`
    /// itself).
    pub path: PathBuf,
}

/// Everything the app knows and everything it can do.
pub struct Disktree {
    /// The directory the tree was scanned from.
    pub root_path: PathBuf,
    pub remote: Option<String>,
    pub(crate) remote_disk: bool,
    pub remote_scan: Option<disktree_core::remote::RemoteScan>,
    pub remote_progress: disktree_core::remote_progress::Progress,
    pub scan_preview: Option<Arc<disktree_core::scan_preview::Preview>>,
    pub(crate) preview_updated: Option<Instant>,
    remote_platform: String,
    pub remote_identity: Option<disktree_core::identity::HostIdentity>,
    pub home: Option<PathBuf>,
    pub options: ScanOptions,
    pub power_choice: Option<crate::power::PowerEfficiency>,
    pub power_settings_path: Option<PathBuf>,
    /// Where the Sizes choice is remembered; `None` keeps it to this
    /// session.
    pub sizes_settings_path: Option<PathBuf>,
    /// The chooser's "Save a usage report": on unless turned off.
    pub save_report: bool,
    /// Where that choice is remembered; `None` keeps it to this session.
    pub report_settings_path: Option<PathBuf>,
    /// Where reports are saved; `None` hides the checkbox and saves none.
    pub reports_dir: Option<PathBuf>,
    /// The scan the chooser started, by epoch, when it is to leave a
    /// report as it lands.
    pub(crate) report_wanted: Option<u64>,
    /// What only the start of the local scan in flight knows.
    pub(crate) report_started: Option<crate::scan_report::Started>,
    /// The finished local scan whose tree is on screen, as a report
    /// needs it, and whether it has left one.
    pub(crate) report_landed: Option<crate::scan_report::Landed>,
    /// The scan epoch whose initial background capacity refresh has not yet
    /// returned, so a fast cold-start scan waits for it before auto-saving a
    /// Usage History report.
    pub(crate) space_refresh_in_flight: Option<u64>,
    /// Per-root scan snapshot cache (on by default).
    pub cache_snapshots: bool,
    /// Where the scan-cache choice is remembered; `None` keeps it session-only.
    pub snapshot_settings_path: Option<PathBuf>,
    /// OS user cache directory for per-root scan snapshots (`0700`/`0600`).
    pub snapshots_dir: Option<PathBuf>,
    /// Set while the displayed tree comes from a saved or cached snapshot.
    pub snapshot_origin: Option<crate::snapshot_store::SnapshotOrigin>,
    /// Monotonic counter invalidating stale background snapshot opens.
    pub(crate) snapshot_open_seq: u64,
    /// Whether the staleness warning toast was already shown for this snapshot.
    pub(crate) cached_mark_warned: bool,
    pub removal_settings_dir: Option<PathBuf>,
    /// The Power Efficiency menu, when open: the row the arrow keys are on,
    /// as an index into [`crate::power::PowerEfficiency::ALL`].
    pub power_menu: Option<usize>,
    /// The Sizes menu, open, with the highlighted row's index in
    /// [`crate::toolbar::Sizes::ALL`].
    pub sizes_menu: Option<usize>,
    /// The pointer is over the Sizes button: a press there is the
    /// button's, not one outside the open menu.
    pub sizes_hover: bool,
    /// The pointer is on the menu's button. A press there is the button's
    /// to toggle, not a press outside the menu that closes it first.
    pub power_hover: bool,
    /// The ⋮ menu, when open: the row the arrow keys are on, as an index
    /// into [`crate::toolbar::BarFit::more_items`].
    pub more_menu: Option<usize>,
    /// The pointer is on ⋮, as [`Self::power_hover`] is for its button.
    pub more_hover: bool,
    /// How much of the explore bar fit when it was last drawn, which says
    /// what ⋮ holds.
    pub bar_fit: crate::toolbar::BarFit,
    pub cpu_threads: usize,
    pub tree: Option<Arc<Tree>>,
    pub scan: Option<ScanHandle>,
    pub scan_epoch: u64,
    pub progress: ScanSnapshot,
    /// Sampled progress is announced at most once every two seconds. Errors
    /// and phase changes bypass this cache; sampled paths are never announced.
    pub accessible_progress: Option<(Instant, String)>,
    pub scan_error: Option<String>,

    pub screen: Screen,
    /// Path from the scanned root to the directory currently drawn.
    pub crumbs: Vec<usize>,
    pub selected: Option<Vec<usize>>,
    /// A bounded, semantic alternative to the painted mosaic.
    pub file_list: bool,
    pub file_page: usize,
    pub file_scroll: gpui_kit::ScrollHandle,
    pub file_focus: FocusHandle,
    restore_file_focus: bool,
    pub review_page: usize,
    pub review_scroll: gpui_kit::ScrollHandle,
    /// The side panel's lists, measured to pin their headers.
    pub panel_scroll: gpui_kit::ScrollHandle,
    /// The other scroll areas of this window, each tracked so its bar
    /// (`scroll_bar::bar`) can read and move it.
    pub volume_scroll: gpui_kit::ScrollHandle,
    pub picker_scroll: gpui_kit::ScrollHandle,
    pub crumb_scroll: gpui_kit::ScrollHandle,
    pub marked_scroll: gpui_kit::ScrollHandle,
    pub summary_scroll: gpui_kit::ScrollHandle,
    pub run_summary_scroll: gpui_kit::ScrollHandle,
    pub confirm_scroll: gpui_kit::ScrollHandle,
    /// Their sections' bounds as last laid out: a change asks for one more
    /// frame, so the pinned header follows the new layout.
    pub panel_layout: std::rc::Rc<
        std::cell::RefCell<Vec<gpui_kit::Bounds<gpui_kit::Pixels>>>,
    >,
    pub hovered: Option<Vec<usize>>,
    pub history: History,
    /// The history button under the pointer, `true` for `<`: its card is
    /// drawn below it for as long as it is.
    pub history_hover: Option<bool>,
    /// The pointer moved more recently than the keyboard navigated. Then the
    /// tile under the pointer is what Space, X and Enter act on; after an
    /// arrow or n it is the keyboard selection again.
    pub pointer_active: bool,
    /// A press of the click sequence under way (a double or triple click)
    /// already opened a level. Its later presses land on the level it
    /// opened, so they are ignored rather than opening another.
    click_opened: bool,
    /// A left press on a zoomed mosaic, which pans if it moves.
    drag: Option<Drag>,
    /// The wheel, trackpad or pinch gesture under way on the mosaic.
    wheel: crate::wheel::Gesture,
    /// The directory a push into the zoom's limit would open, and the level
    /// it was measured at. A push only counts toward the same target on the
    /// same level; navigating any other way leaves it behind.
    push_target: Option<Vec<usize>>,
    push_level: Vec<usize>,
    /// Empties the push bar once the input pauses; replaced, not stacked.
    push_expiry: Option<gpui_kit::Task<()>>,
    pub view: View,
    /// The in-flight layout transition, if a level was just entered or left.
    pub transition: Option<LayoutTransition>,
    pub layout_options: LayoutOptions,
    cache: Option<LayoutCache>,
    accounting: RefCell<AccountingCache>,
    kinds: RefCell<KindCache>,
    list_rank: RefCell<ListRank>,

    /// Mouse position in treemap-local pixels, for hit-testing and the tooltip.
    pub pointer: Option<Point<Pixels>>,
    /// The treemap area in window space, recorded while painting.
    pub treemap_origin: Rc<Cell<Point<Pixels>>>,
    pub treemap_size: Rc<Cell<Size<Pixels>>>,

    pub marks: Marks,
    /// Paths removed since the scan. They stay in the tree, drawn as
    /// removed, until the next scan, and cannot be marked again.
    pub removed: Marks,
    /// What Unmark all took, so one key or ⌘Z can put it back. Dropped
    /// wherever the marks stop meaning this machine's paths.
    pub unmarked: Option<Vec<Target>>,
    /// The review footer's Export menu is open.
    pub export_menu_open: bool,
    /// Whether it was open when the press that may close it began, so
    /// pressing its button toggles instead of reopening.
    pub export_menu_was_open: bool,
    pub removal_mode: RemovalMode,
    pub raw_inspection: Option<crate::raw_inspection::RawInspection>,
    pub cleanup_review: Option<crate::cleanup::Review>,
    pub cleanup_results: Vec<disktree_core::cleanup::Report>,
    /// What each step of the running cleanup does, in run-list order.
    pub cleanup_actions: Vec<disktree_core::cleanup::Action>,
    /// Where owners are looked for instead of PwrDisk's PATH, by Review's
    /// checks and the removal worker. Only tests set it, so they find
    /// fixture executables and nothing else.
    pub cleanup_path: Option<String>,
    pub trash_backend: TrashBackend,
    /// The permanent-deletion alert dialog is open. Trash needs no dialog: it
    /// is reversible, so it commits directly.
    pub confirm_open: bool,
    pub(crate) confirm_plan: Option<Plan>,
    pub(crate) review_paths: Option<Vec<PathBuf>>,
    /// Focus owner for the alert dialog while it is open.
    pub confirm_focus: FocusHandle,
    pub overlay_return: Option<FocusHandle>,
    pub app_menu_index: usize,
    pub menu_scroll: gpui_kit::ScrollHandle,
    pub help_scroll: gpui_kit::ScrollHandle,
    pub source_roots_focus: FocusHandle,
    /// Focus to move on the next occasion a window is in hand. Key handling
    /// has no window, and opening or closing the dialog must move focus.
    pub focus_request: Option<FocusTarget>,
    /// What the titlebar says, so it is only set when it changes. The strip
    /// paints no title, but the Window menu, Mission Control, the taskbar
    /// and Waybar still read it.
    window_title: String,
    /// The left button went down on the title strip and has not moved yet:
    /// the first motion starts a window move.
    pub strip_drag: bool,
    /// A window frame to draw instead of asking the platform. The
    /// window-harness tests pin one per layout: their window has no
    /// compositor to ask.
    pub chrome_pin: Option<crate::chrome::Frame>,
    /// How far the content sits inside the window, from this frame's
    /// [`crate::chrome::Frame`]: what turns a pointer position into one in
    /// the root's coordinates.
    pub content_edges: gpui_kit::Edges<Pixels>,
    /// The window's `rem` in pixels, read each frame. The mosaic is laid out
    /// in pixels, so its header band and label thresholds are scaled by this
    /// to follow interface zoom like the rest of the interface.
    pub rem: f32,
    pub run: Option<RemovalHandle>,
    /// Permanent removal paused at an owned read-only directory, waiting for
    /// the person to choose Stop (default) or Remove read-only directories.
    pub read_only_prompt: Option<ReadOnlyPrompt>,
    /// Stop was asked for: the removal ends after the current item.
    pub stop_requested: bool,
    pub run_epoch: u64,
    /// Every target of the latest run and what happened to it: what
    /// Removing and Done draw, and the run's only record of its outcome.
    pub run_list: crate::run_list::RunList,
    pub run_scroll: gpui_kit::UniformListScrollHandle,
    /// Free bytes on the scanned volume as the latest run started, for
    /// what it has freed so far.
    pub run_free_before: Option<u64>,
    /// The worker has finished the batch preflight and may touch targets.
    pub run_checked: bool,
    pub space: Option<SpaceInfo>,
    /// Free space before the removal, for the honest "what did it actually
    /// free" number rather than the sum of what was marked.
    pub space_baseline: Option<SpaceInfo>,
    /// Rescan once the running removal finishes: Remove & rescan.
    pub rescan_after_removal: bool,
    /// What each removal since the last scan freed.
    pub ledger: crate::ledger::Ledger,
    /// Scans that finished and replaced the tree. What the ledger is
    /// counted against: `scan_epoch` also moves when a scan starts or is
    /// cancelled, and a cancelled widening keeps the tree it had.
    pub scans_done: u64,
    /// The running removal as it started.
    run_start: Option<crate::ledger::Start>,
    /// Toasts over the lower left of the screen's content: the updater's
    /// answers and the window's notices, which run out.
    pub toasts: crate::toasts::Toasts,
    /// Wakes when the next toast runs out.
    pub toast_timer: Option<gpui_kit::Task<()>>,
    /// What the updater has said as of its last change: the live card, the
    /// ready release and whether it was put away.
    pub update_watch: crate::toasts::UpdateWatch,

    pub find: String,
    pub find_open: bool,
    /// What the find text matches in the directory on screen, recomputed
    /// on every keystroke. While typing it only dims what does not match.
    pub matches: Option<Arc<Matches>>,
    /// Enter was pressed: the mosaic lays out only the matches.
    pub filter_applied: bool,
    /// Bumped whenever what the mosaic lays out may have changed: a search
    /// or the legend.
    pub filter_epoch: u64,
    /// The legend's chips: what kinds, ages and reclaimable space to show.
    pub legend: crate::legend::LegendFilter,
    /// What the legend keeps, from the scanned root down. Laid out in
    /// place of the tree whenever no search is applied.
    pub legend_matches: Option<Arc<Matches>>,
    /// Bumped per legend change; only the newest result is kept.
    pub legend_epoch: u64,
    /// The legend's filter is being worked out off the UI thread.
    pub legend_pending: bool,
    /// What each legend chip would keep of the whole scan, for the sizes
    /// beside the chips and which of them fit on the row. Worked out off
    /// the UI thread once per tree, not per filter.
    pub legend_shares: Option<Arc<disktree_core::filter::Shares>>,
    /// Bumped per tree; only the newest shares are kept.
    pub(crate) shares_epoch: u64,
    /// The legend's "+N" menu: the chips the row has no room for.
    pub legend_menu_open: bool,
    /// The "+N" menu's container. Its chips are tab stops, so Tab can
    /// land in it, and [`Disktree::tab_scope`] then keeps Tab there.
    pub legend_menu_focus: FocusHandle,
    /// The "+N" button, where Escape in its menu, or a chip chosen there
    /// by key, returns focus, as a menu returns focus to its button.
    pub legend_more_focus: FocusHandle,
    /// The first chip in the "+N" menu, which takes focus as it opens:
    /// drawn last, the menu's chips would otherwise come after the rest
    /// of the window in its tab order.
    pub legend_menu_first_focus: FocusHandle,
    /// The pointer is over the "+N" button, whose own press toggles the
    /// menu; a press anywhere else closes it.
    pub legend_more_hover: bool,
    /// The legend chip under the pointer, which shows its "only" pill.
    pub legend_hover: Option<crate::legend::ChipId>,
    /// Bumped per keystroke; only the newest search's result is kept.
    find_epoch: u64,
    /// A search is running off the UI thread.
    pub finding: bool,
    /// Enter was pressed before the search finished: apply on arrival.
    apply_pending: bool,
    pub show_help: bool,
    /// Off macOS, the strip's menu: the menu bar's template as one
    /// dropdown (`app_menu::menus`), since there is no global menu bar.
    pub app_menu_open: bool,
    pub show_selection: bool,
    /// A short panel folds the selection's figures into one summary line;
    /// this is whether the person has opened it. It stays open for the
    /// session, whatever is selected, so it is not undone by every arrow.
    pub selection_details: bool,
    pub focus: FocusHandle,
    /// The app is quitting: what this window holds is left to the system,
    /// which takes a process's memory back whole when it exits.
    quitting: bool,
    _on_quit: gpui_kit::Subscription,
    /// Settings › Safety saved: read the policy again before the next
    /// mark is judged.
    _on_safety: gpui_kit::Subscription,
    _on_snapshot_setting: gpui_kit::Subscription,
    /// Moves focus off a control that stopped being drawn (see
    /// [`Disktree::refocus_lost`]). Registered on the first frame, the
    /// first place a window is at hand.
    on_focus_lost: Option<gpui_kit::Subscription>,
    /// A trail crumb's sibling menu, when open.
    pub crumb_menu: Option<CrumbMenu>,
    /// The path field in the title strip, built the first time it is opened.
    pub path_input: Option<Entity<InputState>>,
    /// The trail is a text field just now: see [`Self::open_path_bar`].
    pub path_open: bool,

    pub color_mode: ColorMode,
    /// The largest things worth clearing, recomputed when a scan lands,
    /// chosen and ranked as sizes read now.
    pub insights: Vec<Candidate>,
    /// "Worth a look" lists up to [`INSIGHT_MORE`] findings instead of the
    /// default [`INSIGHT_LIMIT`].
    pub insights_all: bool,
    /// Whether expanding "Worth a look" shows more surviving findings than
    /// the default short list under the current weighing.
    pub insights_has_more: bool,
    /// The same, always chosen and ranked by allocated bytes: what a linked
    /// agent is told, whatever Sizes the window shows.
    pub agent_insights: Vec<Candidate>,
    /// What git knows about the checkouts looked at, and which to ask
    /// next: see `git_store`.
    pub git: GitStore,
    /// Runs one probe, off the UI thread. Tests count calls with a fake.
    pub git_probe: GitProbe,
    /// Draws again when a dwell, a token or a stale answer comes due, so
    /// a pointer resting still is still answered.
    git_wake: Option<(Instant, gpui_kit::Task<()>)>,
    /// When the pointer came to the tile it is on: a hover asks git only
    /// once it has stayed `git_store::DWELL`.
    hover_since: Option<Instant>,
    /// The hovered tile the panel describes: the tile under the pointer,
    /// except while the pointer is in a directory's gutter, between its
    /// children, for less than [`HOVER_SETTLE`]. Then the panel keeps
    /// describing the last one, so crossing from one child to the next
    /// does not flash the parent.
    panel_hover: Option<Vec<usize>>,
    /// Hands `hovered` to `panel_hover` when the pointer has rested.
    /// Replacing it drops the old timer, which cancels it.
    hover_settle: Option<gpui_kit::Task<()>>,
    /// Whether the directory the panel describes is a checkout, by path.
    /// Finding out is a `stat`, and the panel draws on every frame, so it
    /// is asked again only when the selection or the tree changes.
    pub(crate) checkout: Option<(PathBuf, bool)>,
    /// The device the scanned volume is mounted from.
    pub device: Option<String>,
    /// Whether macOS lets this process read everything: asked once, since a
    /// grant only takes effect after a relaunch. `None` off macOS.
    pub full_disk_access: Option<bool>,
    /// Whether disktree runs as an administrator, which lets a whole drive
    /// be read from its file table instead of walked. `None` off Windows.
    pub administrator: Option<bool>,
    /// Whether the root is a whole NTFS drive, which an administrator reads
    /// from its file table. Follows the root; `false` off Windows.
    pub file_table: bool,
    /// A restart as administrator was asked for and not yet declined, so a
    /// second click does not raise a second prompt.
    pub restarting: bool,
    /// The top of the disk the scanned root lives on: what "Whole disk"
    /// scans. Follows the root when a folder is opened.
    pub disk_root: Option<PathBuf>,
    /// The volume picker: open, what it listed, and which row the keys are
    /// on. `None` when closed; empty when no volume besides the current one
    /// could be read.
    pub volumes_open: bool,
    pub volumes_loading: bool,
    pub awaiting_root: bool,
    pub volumes_source: Option<String>,
    /// The chooser's source switch is on SSH host: the host field shows,
    /// and nothing is listed until Connect.
    pub picker_ssh: bool,
    pub volumes_error: Option<String>,
    pub picker_error: Option<String>,
    pub picker_host: Option<Entity<InputState>>,
    pub picker_path: Option<Entity<InputState>>,
    /// Settings › Safety as last read; see [`Self::policy`].
    pub safety_policy: RefCell<Option<crate::safety::Policy>>,
    /// The guards' answer for the last path asked about.
    pub refusal_cache: RefCell<crate::mark_guard::RefusalCache>,
    /// The path whose Mark ▾ menu is open, which holds Mark anyway. Kept
    /// by path so a menu never stays open over another selection.
    pub mark_menu: Option<PathBuf>,
    /// Where the over-limit Mark and its chevron were last drawn, which
    /// the menu floats from (`views::over_limit_mark`).
    pub mark_menu_anchor: std::rc::Rc<
        std::cell::Cell<Option<gpui_kit::Bounds<gpui_kit::Pixels>>>,
    >,
    /// The chevron that opens the Mark menu, the menu, and its first
    /// button: opening moves focus to Mark anyway, Tab stays inside the
    /// menu, and Escape returns to the chevron.
    pub mark_more_focus: FocusHandle,
    pub mark_menu_focus: FocusHandle,
    pub mark_anyway_focus: FocusHandle,
    /// Review's field for the over-limit phrase, made when first shown.
    pub over_phrase: Option<Entity<InputState>>,
    /// The shares and mode the over-limit box was ticked for: a tick says
    /// "20% of this disk, to the trash", and means nothing once any of it
    /// changes.
    pub over_ticked: Option<crate::mark_guard::Ticked>,
    /// The phrase field holds text typed for a selection an agent has
    /// changed since: it confirms nothing, and is emptied at the next
    /// frame.
    pub over_phrase_stale: bool,
    /// How Review finds the disk a marked path is on. A field so a test
    /// can stand in two disks where its fixture has one.
    pub disk_probe: crate::mark_guard::DiskProbe,
    /// The probe's answers for Review's frames; see
    /// [`Self::removal_gate`].
    pub disk_cache: RefCell<crate::mark_guard::DiskCache>,
    /// Paths an agent marked. A selection holding any of them is the
    /// agent's request: past the limit Review always asks the person, even
    /// with Settings › Safety's limit Off or asking nothing more, since
    /// the person never pressed Mark anyway for it. Never pruned, so an
    /// undone Unmark all still reads as the agent's.
    pub agent_marked: std::collections::HashSet<PathBuf>,
    roots_job: Option<disktree_core::remote::RemoteRoots>,
    volume_epoch: u64,
    pub volumes: Vec<disktree_core::space::Volume>,
    /// How many of `volumes` are recent roots; the rule is drawn after
    /// them.
    pub volumes_recent: usize,
    pub volume_highlight: usize,
    /// The roots this computer scanned last, newest first.
    pub recent_roots: Vec<crate::recent_roots::Recent>,
    /// Where they are remembered; `None` keeps them to this session.
    pub recent_roots_path: Option<PathBuf>,
    /// The side panel's width, in rem; dragged from its left edge.
    pub panel_rems: f32,
    pub scan_started: Option<Instant>,
    /// Where the scan in flight is rooted. Differs from `root_path` while
    /// widening, when the old tree stays on screen until the wider one lands.
    pub scan_root: PathBuf,
    pub scan_elapsed: Option<Duration>,
    /// Unix seconds when the tree landed: the "now" ages are measured from.
    pub scanned_at: i64,
    /// The agent link, once a listener is attached; see [`crate::agent`].
    pub agent: Option<crate::agent::AgentLink>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartMode {
    Choose,
    Open { fresh: bool },
}

impl Disktree {
    #[cfg(any(test, all(feature = "screenshots", target_os = "macos")))]
    pub fn new(
        root_path: PathBuf,
        options: ScanOptions,
        depth: u32,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::open(root_path, options, depth, None, false, cx)
    }

    pub fn open(
        root_path: PathBuf,
        options: ScanOptions,
        depth: u32,
        remote: Option<String>,
        remote_disk: bool,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::build(
            root_path,
            options,
            depth,
            remote,
            remote_disk,
            StartMode::Open { fresh: false },
            cx,
        )
    }

    /// Open `root_path` bypassing any cached snapshot on launch (`--fresh`).
    pub fn open_fresh(
        root_path: PathBuf,
        options: ScanOptions,
        depth: u32,
        remote: Option<String>,
        remote_disk: bool,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::build(
            root_path,
            options,
            depth,
            remote,
            remote_disk,
            StartMode::Open { fresh: true },
            cx,
        )
    }

    /// Startup without a scan: discovering roots is not consent to walk one.
    pub fn choose(
        options: ScanOptions,
        depth: u32,
        remote: Option<String>,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::build(
            PathBuf::new(),
            options,
            depth,
            remote,
            false,
            StartMode::Choose,
            cx,
        )
    }

    fn build(
        root_path: PathBuf,
        options: ScanOptions,
        depth: u32,
        remote: Option<String>,
        remote_disk: bool,
        mode: StartMode,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let start = !matches!(mode, StartMode::Choose);
        let local = remote.is_none();
        let home = if local { std::env::home_dir() } else { None };
        let space = if local && start {
            space_info(&root_path).ok()
        } else {
            None
        };
        let trash_backend = detect_trash_backend();
        // As with Sizes below: no test or screenshot run may read or
        // write the developer's own choice.
        let report_settings_path = if cfg!(any(test, feature = "screenshots")) {
            None
        } else {
            crate::scan_report::settings_path()
        };
        // The same for the chooser's recent roots.
        let recent_roots_path = if cfg!(any(test, feature = "screenshots")) {
            None
        } else {
            crate::recent_roots::settings_path()
        };
        let snapshot_settings_path = if cfg!(any(test, feature = "screenshots"))
        {
            None
        } else {
            crate::snapshot_store::settings_path()
        };
        let snapshots_dir = if cfg!(any(test, feature = "screenshots")) {
            None
        } else {
            disktree_core::snapshot::default_cache_dir()
        };
        let cache_snapshots =
            snapshot_settings_path.as_deref().is_none_or(|path| {
                crate::snapshot_store::load(path).unwrap_or(true)
            });
        let mut tree = Self {
            root_path,
            remote,
            remote_disk,
            remote_scan: None,
            scan_preview: None,
            preview_updated: None,
            remote_progress: disktree_core::remote_progress::Progress::default(
            ),
            remote_platform: String::new(),
            remote_identity: None,
            home,
            options,
            power_choice: None,
            power_settings_path: crate::power::settings_path(),
            // Window tests and screenshot scenarios choose sizes freely,
            // and none may write the developer's own setting; a test that
            // checks saving sets a path of its own. Gated here rather than
            // in the screenshot harness, which also renders baselines that
            // have no such field.
            sizes_settings_path: if cfg!(any(test, feature = "screenshots")) {
                None
            } else {
                crate::toolbar::sizes_settings_path()
            },
            save_report: report_settings_path.as_deref().is_none_or(|path| {
                crate::scan_report::load(path).unwrap_or(true)
            }),
            report_settings_path,
            // A test names its own folder. A screenshot run draws the
            // chooser's checkbox, so it gets the folder its invented
            // reports already use, on the image built for the pictures;
            // its harness cannot set one, since it also renders
            // baselines that have no such field.
            reports_dir: if cfg!(test) {
                None
            } else if cfg!(feature = "screenshots") {
                Some(PathBuf::from("/Volumes/Fixtures/usage-reports"))
            } else {
                crate::usage_history::reports_dir()
            },
            report_wanted: None,
            report_started: None,
            report_landed: None,
            space_refresh_in_flight: None,
            cache_snapshots,
            snapshot_settings_path,
            snapshots_dir,
            snapshot_origin: None,
            snapshot_open_seq: 0,
            cached_mark_warned: false,
            removal_settings_dir: crate::updater::settings_dir(),
            power_menu: None,
            sizes_menu: None,
            sizes_hover: false,
            power_hover: false,
            more_menu: None,
            more_hover: false,
            bar_fit: crate::toolbar::BarFit::default(),
            cpu_threads: crate::power::cpu_threads(),
            tree: None,
            scan: None,
            scan_epoch: 0,
            progress: ScanSnapshot::default(),
            accessible_progress: None,
            scan_error: None,
            screen: Screen::Explore,
            crumbs: Vec::new(),
            selected: None,
            hovered: None,
            history: History::default(),
            history_hover: None,
            pointer_active: false,
            click_opened: false,
            drag: None,
            wheel: crate::wheel::Gesture::default(),
            push_target: None,
            push_level: Vec::new(),
            push_expiry: None,
            view: View::default(),
            transition: None,
            file_list: false,
            file_page: 0,
            file_scroll: gpui_kit::ScrollHandle::new(),
            // Explicit handles own tab metadata; element styles do not override it.
            file_focus: cx.focus_handle().tab_stop(true),
            restore_file_focus: false,
            review_page: 0,
            review_scroll: gpui_kit::ScrollHandle::new(),
            panel_scroll: gpui_kit::ScrollHandle::new(),
            volume_scroll: gpui_kit::ScrollHandle::new(),
            picker_scroll: gpui_kit::ScrollHandle::new(),
            crumb_scroll: gpui_kit::ScrollHandle::new(),
            marked_scroll: gpui_kit::ScrollHandle::new(),
            summary_scroll: gpui_kit::ScrollHandle::new(),
            run_summary_scroll: gpui_kit::ScrollHandle::new(),
            confirm_scroll: gpui_kit::ScrollHandle::new(),
            panel_layout: std::rc::Rc::default(),
            layout_options: LayoutOptions {
                max_depth: depth.clamp(1, DEPTH_LIMIT),
                ..LayoutOptions::default()
            },
            cache: None,
            accounting: RefCell::new(AccountingCache::default()),
            kinds: RefCell::new(KindCache::default()),
            list_rank: RefCell::new(ListRank::default()),
            pointer: None,
            treemap_origin: Rc::new(Cell::new(Point::new(px(0.), px(0.)))),
            treemap_size: Rc::new(Cell::new(size(px(0.), px(0.)))),
            marks: Marks::default(),
            removed: Marks::default(),
            unmarked: None,
            export_menu_open: false,
            export_menu_was_open: false,
            // Reversible by default whenever this machine has a trash: the
            // permanent path stays one choice away, behind a dialog.
            removal_mode: if trash_backend.is_available() {
                RemovalMode::Trash
            } else {
                RemovalMode::Permanent
            },
            trash_backend,
            raw_inspection: None,
            cleanup_review: None,
            cleanup_results: vec![],
            cleanup_actions: vec![],
            // No test asks this machine's real tools about their caches.
            cleanup_path: cfg!(test).then(String::new),
            confirm_open: false,
            confirm_plan: None,
            review_paths: None,
            confirm_focus: cx.focus_handle(),
            overlay_return: None,
            app_menu_index: 0,
            menu_scroll: gpui_kit::ScrollHandle::new(),
            help_scroll: gpui_kit::ScrollHandle::new(),
            source_roots_focus: cx.focus_handle().tab_stop(true),
            focus_request: None,
            window_title: String::new(),
            strip_drag: false,
            chrome_pin: None,
            content_edges: gpui_kit::Edges::default(),
            rem: crate::ui::BASE_REM,
            run: None,
            read_only_prompt: None,
            stop_requested: false,
            run_epoch: 0,
            run_list: crate::run_list::RunList::default(),
            run_scroll: gpui_kit::UniformListScrollHandle::new(),
            run_free_before: None,
            run_checked: false,
            space,
            space_baseline: None,
            rescan_after_removal: false,
            ledger: crate::ledger::Ledger::default(),
            scans_done: 0,
            run_start: None,
            toasts: crate::toasts::Toasts::default(),
            toast_timer: None,
            update_watch: crate::toasts::UpdateWatch::default(),
            find: String::new(),
            find_open: false,
            matches: None,
            filter_applied: false,
            filter_epoch: 0,
            legend: crate::legend::LegendFilter::default(),
            legend_matches: None,
            legend_epoch: 0,
            legend_pending: false,
            legend_shares: None,
            shares_epoch: 0,
            legend_menu_open: false,
            legend_menu_focus: cx.focus_handle(),
            legend_more_focus: cx.focus_handle().tab_stop(true),
            legend_menu_first_focus: cx.focus_handle().tab_stop(true),
            legend_more_hover: false,
            legend_hover: None,
            find_epoch: 0,
            finding: false,
            apply_pending: false,
            show_help: false,
            app_menu_open: false,
            show_selection: true,
            selection_details: false,
            focus: cx.focus_handle(),
            crumb_menu: None,
            path_input: None,
            path_open: false,
            color_mode: ColorMode::Kind,
            insights: Vec::new(),
            insights_all: false,
            insights_has_more: false,
            agent_insights: Vec::new(),
            git: GitStore::new(cx.background_executor().now()),
            git_probe: default_git_probe(),
            git_wake: None,
            hover_since: None,
            panel_hover: None,
            hover_settle: None,
            checkout: None,
            device: None,
            full_disk_access: None,
            administrator: disktree_core::access::administrator(),
            file_table: false,
            restarting: false,
            disk_root: None,
            volumes_open: false,
            volumes_loading: false,
            awaiting_root: !start,
            volumes_source: None,
            picker_ssh: false,
            volumes_error: None,
            picker_error: None,
            picker_host: None,
            picker_path: None,
            safety_policy: RefCell::new(None),
            refusal_cache: RefCell::new(None),
            mark_menu: None,
            mark_menu_anchor: std::rc::Rc::default(),
            mark_more_focus: cx.focus_handle().tab_stop(true),
            mark_menu_focus: cx.focus_handle(),
            mark_anyway_focus: cx.focus_handle().tab_stop(true),
            over_phrase: None,
            over_ticked: None,
            over_phrase_stale: false,
            disk_probe: crate::mark_guard::disk_of,
            disk_cache: RefCell::default(),
            agent_marked: std::collections::HashSet::new(),
            roots_job: None,
            volume_epoch: 0,
            volumes: Vec::new(),
            volumes_recent: 0,
            volume_highlight: 0,
            recent_roots: recent_roots_path
                .as_deref()
                .map_or_default(crate::recent_roots::load),
            recent_roots_path,
            panel_rems: PANEL_REMS,
            scan_started: None,
            scan_root: PathBuf::new(),
            scan_elapsed: None,
            scanned_at: now_seconds(),
            agent: None,
            quitting: false,
            // GPUI runs quit hooks before it drops the windows, so the flag
            // is set by the time `Drop` reads it.
            _on_quit: cx.on_app_quit(|this, _| {
                this.quitting = true;
                std::future::ready(())
            }),
            _on_safety: cx.observe_global::<crate::safety::Saved>(
                |this, cx| {
                    this.safety_policy.replace(None);
                    cx.notify();
                },
            ),
            _on_snapshot_setting: cx
                .observe_global::<crate::snapshot_store::Saved>(|this, cx| {
                    this.reload_snapshot_cache_setting();
                    cx.notify();
                }),
            on_focus_lost: None,
        };
        if local && start {
            tree.device = device_for(&tree.root_path);
            tree.full_disk_access = tree
                .home
                .as_deref()
                .and_then(disktree_core::access::full_disk_access);
            // The disk of what is on screen, as `set_root` keeps it: `disktree
            // /Volumes/Ext` then `g` measures that drive, like opening it with ⌘O.
            tree.disk_root = volume_root_for(&tree.root_path);
            tree.file_table = file_table_readable(&tree.root_path);
            disktree_core::removal::prime_mount_points();
        }
        match mode {
            StartMode::Open { fresh } => {
                let root = tree.root_path.clone();
                if !(local && !fresh && tree.try_rehydrate_cached(&root, cx)) {
                    tree.start_scan(cx);
                }
            }
            StartMode::Choose => {
                tree.open_volumes(cx);
            }
        }
        Self::start_space_ticker(cx);
        tree
    }

    /// Build a view over a tree that is already known.
    ///
    /// Mirrors [`Self::new`] without starting a walk, so a test can hand the
    /// screens a tree it already has instead of waiting on a real one. A
    /// feature that opens an archived scan would use this too.
    #[cfg(any(test, all(feature = "screenshots", target_os = "macos")))]
    pub fn with_tree(
        root_path: PathBuf,
        tree: Tree,
        options: ScanOptions,
        depth: u32,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let mut app = Self::new(root_path, options, depth, cx);
        // `new` started a walk; this tree stands in for its result.
        if let Some(scan) = app.scan.take() {
            scan.cancel();
        }
        app.scan_epoch += 1;
        app.marks.refresh(
            &app.root_path,
            tree.root(),
            app.options.metric,
            app.path_style(),
        );
        app.tree = Some(Arc::new(tree));
        app.report_landed();
        app.cache = None;
        app.refresh_insights();
        app.refresh_shares(cx);
        app.refresh_legend(cx);
        app.select_largest(cx);
        app
    }

    /// Scan a different root from scratch (rehydrating from the opt-in cache
    /// first if enabled and a fresh cached snapshot exists). Marks are kept; a
    /// mark outside the new root is shown as kept back, never removed.
    pub fn set_root(&mut self, root: PathBuf, cx: &mut Context<'_, Self>) {
        if self.path_open {
            self.close_path_bar(cx);
        }
        // Accepting a new source removes its originating chooser control.
        self.overlay_return = None;
        if self.remote.is_none() && self.try_rehydrate_cached(&root, cx) {
            return;
        }
        self.set_root_live(root, cx);
    }

    /// Scan `root` live from disk, bypassing any cached snapshot.
    pub fn set_root_live(&mut self, root: PathBuf, cx: &mut Context<'_, Self>) {
        if self.path_open {
            self.close_path_bar(cx);
        }
        self.overlay_return = None;
        if self.remote.is_some() {
            self.root_path = root;
            self.remote_disk = false;
            self.start_scan(cx);
            return;
        }
        self.space = space_info(&root).ok();
        self.device = device_for(&root);
        // "Whole disk" means the disk of what is on screen, which a new root
        // can change: an external drive has its own.
        self.disk_root =
            volume_root_for(&root).or_else(|| self.disk_root.take());
        self.file_table = file_table_readable(&root);
        self.root_path = root;
        self.screen = Screen::Explore;
        self.start_scan(cx);
    }

    /// Replace the active tree with a validated snapshot and refresh derived
    /// panels while keeping `self.scanned_at` set to the snapshot's timestamp.
    pub(crate) fn replace_tree_from_snapshot(
        &mut self,
        tree: Arc<Tree>,
        cx: &mut Context<'_, Self>,
    ) {
        discard(self.tree.replace(tree));
        self.cache = None;
        self.scans_done += 1;
        self.rebuild_insights();
        self.refresh_shares(cx);
        self.refresh_legend(cx);
        self.keep_selection_valid();
        self.prune_history();
        self.select_largest(cx);
    }

    /// Go up to `above`, a directory containing the scanned root.
    ///
    /// Memoized: the tree already measured is handed to the walk and reused
    /// where it is reached, so only what is new at the wider level is read,
    /// and the current view stays on screen until the wider tree lands.
    pub fn widen_to(&mut self, above: PathBuf, cx: &mut Context<'_, Self>) {
        if self.path_open {
            self.close_path_bar(cx);
        }
        if self.remote.is_some() || self.snapshot_origin.is_some() {
            self.set_root_live(above, cx);
            return;
        }
        let Some(tree) = self.tree.clone() else {
            self.set_root(above, cx);
            return;
        };
        let root_simplified = dunce::simplified(&self.root_path);
        let above_simplified = dunce::simplified(&above);
        if !root_simplified.starts_with(above_simplified)
            || root_simplified == above_simplified
        {
            return;
        }
        // The worker's root changes immediately, even within a sampled report.
        self.accessible_progress = None;
        if let Some(scan) = &self.scan {
            scan.cancel();
        }
        self.scan_epoch += 1;
        let epoch = self.scan_epoch;
        self.progress = ScanSnapshot::default();
        self.scan_error = None;
        self.scan_started = Some(Instant::now());
        self.scan_elapsed = None;
        self.scan_root.clone_from(&above);
        self.report_started = Some(crate::scan_report::Started::now(&above));
        self.remember();
        let known = Known {
            path: dunce::simplified(&self.root_path).to_path_buf(),
            tree,
        };
        self.raw_inspection = None;
        self.scan = Some(ScanHandle::spawn_with(
            above,
            self.options.clone(),
            Some(known),
        ));
        Self::poll_scan(epoch, cx);
        cx.notify();
    }

    /// `V`: list every volume and let the scan move to one. The in-flight walk
    /// is left alone until a volume is picked; picking calls [`set_root`],
    /// which cancels it.
    pub fn open_volumes(&mut self, cx: &mut Context<'_, Self>) {
        if self.run.is_some() || self.screen != Screen::Explore {
            return;
        }
        self.volumes_open = true;
        self.path_open = false;
        self.picker_host = None;
        self.picker_path = None;
        self.picker_ssh = self.remote.is_some();
        self.focus_request = Some(FocusTarget::Dialog);
        self.load_volume_source(self.remote.clone(), cx);
    }

    pub fn load_volume_source(
        &mut self,
        host: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.volumes_open {
            return;
        }
        self.volume_epoch += 1;
        let epoch = self.volume_epoch;
        self.roots_job = None;
        self.volumes_source.clone_from(&host);
        self.volumes.clear();
        self.volumes_recent = 0;
        self.volume_highlight = 0;
        self.volumes_error = None;
        self.picker_error = None;
        self.volumes_loading = true;
        if let Some(host) = host {
            match disktree_core::remote::RemoteRoots::discover(&host) {
                Ok(job) => {
                    self.roots_job = Some(job);
                    cx.spawn(async move |this, cx| {
                        loop {
                            cx.background_executor()
                                .timer(Duration::from_millis(110))
                                .await;
                            let keep = this
                                .update(cx, |this, cx| {
                                    this.poll_roots_once(epoch, cx)
                                })
                                .unwrap_or(false);
                            if !keep {
                                break;
                            }
                        }
                    })
                    .detach();
                }
                Err(error) => {
                    self.finish_volume_listing(Err(error), &[], cx);
                }
            }
        } else {
            let recents = self.recent_roots.clone();
            let task = cx.background_executor().spawn(async move {
                // An unplugged disk's recent root is left out by its
                // volume's mount point, from the mount table: discovery
                // probes no mount, recent or not.
                let mounted = disktree_core::space::mount_points().ok();
                let present =
                    crate::recent_roots::present(&recents, mounted.as_deref());
                (
                    disktree_core::space::volume_roots()
                        .map(|volumes| (volumes, std::env::home_dir())),
                    present,
                )
            });
            cx.spawn(async move |this, cx| {
                let (result, present) = task.await;
                let _ = this.update(cx, |this, cx| {
                    if this.volumes_open && this.volume_epoch == epoch {
                        this.finish_volume_listing(result, &present, cx);
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    pub(crate) fn poll_roots_once(
        &mut self,
        epoch: u64,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.volumes_open || self.volume_epoch != epoch {
            return false;
        }
        let Some(result) = self
            .roots_job
            .as_ref()
            .and_then(disktree_core::remote::RemoteJob::poll)
        else {
            return self.roots_job.is_some();
        };
        self.roots_job = None;
        self.finish_volume_listing(
            result.map(|roots| (roots.volumes, roots.home)),
            &[],
            cx,
        );
        false
    }

    pub(crate) fn finish_volume_listing(
        &mut self,
        result: std::io::Result<(
            Vec<disktree_core::space::Volume>,
            Option<PathBuf>,
        )>,
        present: &[PathBuf],
        cx: &mut Context<'_, Self>,
    ) {
        self.volumes_loading = false;
        // A path typed while the list loaded keeps its row selected.
        let typed = self
            .picker_path
            .as_ref()
            .is_some_and(|input| !input.read(cx).value().is_empty());
        match result {
            Ok((mut volumes, home)) => {
                by_name(&mut volumes);
                if let Some(home) = home {
                    if let Some(index) =
                        volumes.iter().position(|volume| volume.point == home)
                    {
                        let entry = volumes.remove(index);
                        volumes.insert(0, entry);
                    } else {
                        volumes.insert(
                            0,
                            disktree_core::space::Volume {
                                point: home,
                                device: Some("Home directory".into()),
                                space: None,
                            },
                        );
                    }
                }
                // Recent roots are this computer's alone.
                if self.volumes_source.is_none() {
                    (volumes, self.volumes_recent) =
                        crate::recent_roots::arrange(
                            &self.recent_roots,
                            volumes,
                            |path| present.iter().any(|known| known == path),
                            chrono::Local::now().date_naive(),
                        );
                }
                self.volumes = volumes;
                if typed {
                    self.volume_highlight = self.volumes.len();
                }
            }
            Err(error) => self.volumes_error = Some(error.to_string()),
        }
        cx.notify();
    }

    pub fn prepare_picker_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.picker_host.is_none() {
            let value = self.volumes_source.clone().unwrap_or_default();
            let host = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("SSH alias or user@host")
                    .default_value(value)
            });
            cx.subscribe(&host, |this, _, event, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.connect_picker(cx);
                }
                cx.notify();
            })
            .detach();
            self.picker_host = Some(host);
        }
        if self.picker_path.is_none() {
            let path = cx.new(|cx| {
                InputState::new(window, cx).placeholder("/absolute/path")
            });
            cx.subscribe(&path, |this, _, event, cx| match event {
                InputEvent::PressEnter { .. } => this.choose_picker_path(cx),
                // Typing or clicking in the Directory row selects it, so
                // Scan and Enter act on what was just typed.
                InputEvent::Change | InputEvent::Focus => {
                    this.volume_highlight = this.volumes.len();
                    cx.notify();
                }
                InputEvent::Blur => {}
            })
            .detach();
            self.picker_path = Some(path);
        }
    }

    pub fn picker_source_matches(&self, cx: &Context<'_, Self>) -> bool {
        self.picker_host.as_ref().is_none_or(|input| {
            input.read(cx).value().trim()
                == self.volumes_source.as_deref().unwrap_or_default()
        })
    }

    pub fn choose_local_source(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.picker_ssh = false;
        if let Some(host) = self.picker_host.clone() {
            host.update(cx, |host, cx| host.set_value("", window, cx));
        }
        // This computer's list is already there unless a host replaced it.
        if self.volumes_source.is_some() || self.volumes_error.is_some() {
            self.load_volume_source(None, cx);
        }
        cx.notify();
    }

    /// The source switch's SSH side: show the host field and put the
    /// cursor in it. Nothing is listed until Connect.
    pub fn choose_ssh_source(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.picker_ssh = true;
        if let Some(host) = &self.picker_host {
            let focus = gpui_kit::Focusable::focus_handle(host.read(cx), cx);
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    /// The Directory row's Choose…: the system's folder picker, and a scan
    /// of what it returns, through the same checks as a typed path.
    pub fn browse_picker_path(&self, cx: &Context<'_, Self>) {
        if self.volumes_source.is_some() {
            return;
        }
        let chosen = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Scan".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.choose_source_root(path, cx);
            });
        })
        .detach();
    }

    pub fn connect_picker(&mut self, cx: &mut Context<'_, Self>) {
        let host = self
            .picker_host
            .as_ref()
            .map_or_default(|input| input.read(cx).value().trim().to_owned());
        self.load_volume_source(Some(host), cx);
    }

    pub fn choose_picker_path(&mut self, cx: &mut Context<'_, Self>) {
        let path = self
            .picker_path
            .as_ref()
            .map(|input| PathBuf::from(input.read(cx).value().as_str()));
        if let Some(path) = path {
            self.choose_source_root(path, cx);
        }
    }

    pub fn choose_source_root(
        &mut self,
        mut path: PathBuf,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.volumes_open
            || self.volumes_loading
            || self.volumes_error.is_some()
        {
            return;
        }
        if !self.picker_source_matches(cx) {
            self.picker_error = Some(
                "Connect SSH or choose This computer before scanning.".into(),
            );
            cx.notify();
            return;
        }
        let absolute = if self.volumes_source.is_some() {
            disktree_core::remote::is_remote_absolute(&path)
        } else {
            path.is_absolute()
        };
        if !absolute {
            self.picker_error =
                Some("Enter an absolute directory path.".into());
            cx.notify();
            return;
        }
        if self.volumes_source.is_none() {
            match dunce::canonicalize(&path) {
                Ok(root) if root.is_dir() => path = root,
                _ => {
                    self.picker_error =
                        Some("Cannot open that local directory.".into());
                    cx.notify();
                    return;
                }
            }
        }
        self.picker_error = None;
        if self.remote != self.volumes_source {
            // Absolute paths only identify marks within one machine.
            self.marks.clear();
            self.removed.clear();
            self.unmarked = None;
            self.history = History::default();
            self.remote_identity = None;
            self.remote_platform.clear();
            self.git.clear();
            self.checkout = None;
            self.space = None;
            self.space_baseline = None;
            self.disk_root = None;
            self.device = None;
            self.full_disk_access = None;
            self.file_table = false;
            self.home = if self.volumes_source.is_none() {
                std::env::home_dir()
            } else {
                None
            };
        }
        self.remote.clone_from(&self.volumes_source);
        if self.remote.is_some() {
            self.options.follow_links = false;
            self.options.one_filesystem = true;
        }
        self.awaiting_root = false;
        self.close_volumes(cx);
        if self.remote.is_none() {
            self.remember_root(&path, cx);
        }
        self.set_root(path, cx);
        self.arm_report();
    }

    /// Put a root the person chose at the top of the chooser's recent
    /// roots. Said only when it could not be saved.
    pub fn remember_root(&mut self, path: &Path, cx: &mut Context<'_, Self>) {
        // Open Folder canonicalizes with std, which spells a Windows drive
        // `\\?\C:\`; the chooser's rows and its Directory row use `C:\`.
        let path = dunce::simplified(path).to_path_buf();
        let volume = volume_root_for(&path);
        crate::recent_roots::record(
            &mut self.recent_roots,
            path,
            volume,
            chrono::Utc::now().timestamp(),
        );
        if let Some(saved) = self.recent_roots_path.as_deref()
            && let Err(error) =
                crate::recent_roots::save(saved, &self.recent_roots)
        {
            self.say_until_closed(
                format!("Recent roots could not be saved: {error}"),
                Status::Warning,
                cx,
            );
        }
    }

    /// Closing cancels discovery, not the scan already on screen.
    pub fn close_volumes(&mut self, cx: &mut Context<'_, Self>) {
        self.volume_epoch += 1;
        self.roots_job = None;
        self.volumes_loading = false;
        self.volumes_open = false;
        self.focus_request = Some(FocusTarget::Root);
        cx.notify();
    }

    /// Scan the highlighted row: a listed mount, or the Directory row
    /// after them.
    pub fn choose_volume(&mut self, cx: &mut Context<'_, Self>) {
        if self.volume_highlight >= self.volumes.len() {
            self.choose_picker_path(cx);
            return;
        }
        if let Some(point) = self
            .volumes
            .get(self.volume_highlight)
            .map(|volume| volume.point.clone())
        {
            self.choose_source_root(point, cx);
        }
    }

    /// Move the highlight in the open picker, wrapping at the ends.
    pub fn move_volume_highlight(
        &mut self,
        step: i32,
        cx: &mut Context<'_, Self>,
    ) {
        // The Directory row follows the mounts.
        let len = self.volumes.len() + 1;
        let at = self.volume_highlight.min(len - 1);
        // Picker steps are ±1, but wrap either way without casting the length
        // down to a narrower type.
        let next = match step.signum() {
            1 => (at + 1) % len,
            -1 => at.checked_sub(1).unwrap_or(len - 1),
            _ => at,
        };
        self.volume_highlight = next;
        cx.notify();
    }

    /// `g`: the whole disk. Widens when the disk is above the scanned root,
    /// and goes to its top when it already is the root.
    pub fn go_to_disk(&mut self, cx: &mut Context<'_, Self>) {
        let Some(disk) = self.disk_root.clone() else {
            return;
        };
        if self.path_style().same(&disk, &self.root_path) {
            self.go_to(Vec::new(), cx);
        } else {
            self.widen_to(disk, cx);
        }
    }

    /// Whether the scanned root is itself a volume: there is nothing above
    /// it to widen to, so the only way on from its crumb is another volume.
    pub fn root_is_a_volume(&self) -> bool {
        if self.root_path.as_os_str().is_empty() {
            return false;
        }
        let style = self.path_style();
        style.parent(&self.root_path).is_none()
            || self.disk_root.as_deref().is_some_and(|disk| {
                !disk.as_os_str().is_empty()
                    && (style.same(disk, &self.root_path)
                        || (style.is_absolute(disk)
                            == style.is_absolute(&self.root_path)
                            && style
                                .relative(disk, &self.root_path)
                                .is_some_and(|rest| rest.is_empty())
                            && style
                                .relative(&self.root_path, disk)
                                .is_some_and(|rest| rest.is_empty())))
            })
    }

    /// Recompute "worth a look" from the tree on screen.
    fn refresh_insights(&mut self) {
        self.scanned_at = now_seconds();
        self.rebuild_insights();
    }

    /// "Show more" in Worth a look, and "Show less" to put the short list back.
    pub fn toggle_insights(&mut self, cx: &mut Context<'_, Self>) {
        self.insights_all = !self.insights_all;
        self.rebuild_insights();
        cx.notify();
    }

    /// Work "worth a look" out again from the tree as of the scan, chosen
    /// and ranked largest first as sizes read now: by what each holds
    /// alone under private weights, as the rows then show it, so one that
    /// holds too little alone gives its place to the next. Chosen and
    /// ranked before what a removal since took is discounted, so a row a
    /// removal shrinks keeps its place. A linked agent's list is chosen
    /// by allocated bytes alone, so it does not follow the Sizes choice or
    /// the UI's Show more toggle.
    pub fn rebuild_insights(&mut self) {
        let look = |weighing, cap| {
            self.tree.as_deref().map_or_else(Vec::new, |tree| {
                worth_a_look(tree.root(), self.scanned_at, cap, weighing)
            })
        };
        let weighing = if self.private_weights() {
            Weighing::Private
        } else {
            Weighing::Allocated
        };
        let candidates = look(weighing, INSIGHT_MORE);
        // `worth_a_look` runs the same walk and stable sort regardless of
        // `cap` and only truncates at the end, so a single discount pass
        // produces both the collapsed top `INSIGHT_LIMIT` and the expanded
        // list, and reuses the walk for `agent_insights` under allocated
        // weights.
        let (collapsed, expanded, agent_insights) = {
            let mut resolver = (!self.removed.is_empty())
                .then_some(self.tree.as_deref())
                .flatten()
                .map(|tree| {
                    crate::marks::Resolver::new(
                        &self.root_path,
                        tree.root(),
                        self.path_style(),
                    )
                });
            let (collapsed, expanded) =
                self.discount_insights(candidates, resolver.as_mut());
            let agent = if self.private_weights() {
                self.discount_insights(
                    look(Weighing::Allocated, INSIGHT_LIMIT),
                    resolver.as_mut(),
                )
                .1
            } else {
                collapsed.clone()
            };
            (collapsed, expanded, agent)
        };
        self.insights_has_more = expanded.len() > collapsed.len();
        self.insights = if self.insights_all {
            expanded
        } else {
            collapsed
        };
        self.agent_insights = agent_insights;
    }

    /// Drop suggestions a removal since the scan already took, and take
    /// what went out of those it took part of, in one pass that splits the
    /// surviving `INSIGHT_LIMIT` prefix from the full expanded list.
    fn discount_insights(
        &self,
        candidates: Vec<Candidate>,
        resolver: Option<&mut crate::marks::Resolver<'_>>,
    ) -> (Vec<Candidate>, Vec<Candidate>) {
        if self.removed.is_empty() {
            let collapsed =
                candidates.iter().take(INSIGHT_LIMIT).cloned().collect();
            return (collapsed, candidates);
        }
        let Some(resolver) = resolver else {
            return (Vec::new(), Vec::new());
        };
        let style = self.path_style();
        let mut collapsed = Vec::new();
        let mut expanded = Vec::with_capacity(candidates.len());
        for (index, mut candidate) in candidates.into_iter().enumerate() {
            let Some(path) = self.path_at(&candidate.crumbs) else {
                continue;
            };
            if self.was_removed(&path) {
                continue;
            }
            let mut removed_bytes = 0_u64;
            let mut removed_private = 0_u64;
            for (removed_path, bytes) in
                self.removed.below_entries(&path, style)
            {
                removed_bytes = removed_bytes.saturating_add(bytes);
                if let Some((_, node)) = resolver.resolve(removed_path) {
                    removed_private =
                        removed_private.saturating_add(node.private_bytes());
                }
            }
            candidate.bytes = candidate.bytes.saturating_sub(removed_bytes);
            // The removed entries are still in the scanned tree, with what
            // each held alone: that, not their allocation, leaves the
            // private part. Never more than what is left.
            candidate.private = candidate
                .private
                .saturating_sub(removed_private)
                .min(candidate.bytes);
            if candidate.bytes == 0 {
                continue;
            }
            if index < INSIGHT_LIMIT {
                collapsed.push(candidate.clone());
            }
            expanded.push(candidate);
        }
        (collapsed, expanded)
    }

    /// Whether `path` is the top of a checkout, going to the disk only
    /// when it is not the path asked about last.
    pub fn checkout_at(&mut self, path: &Path) -> bool {
        if let Some((known, checkout)) = &self.checkout
            && known == path
        {
            return *checkout;
        }
        let checkout = crate::git::is_checkout(path);
        self.checkout = Some((path.to_path_buf(), checkout));
        checkout
    }

    /// What [`Self::checkout_at`] last found for `path`, without asking:
    /// for drawing code, which only reads the window's state.
    pub fn known_checkout(&self, path: &Path) -> bool {
        matches!(&self.checkout, Some((known, true)) if known == path)
    }

    /// The panel shows the checkout at `path`: say so to the git store,
    /// and start what it lets run. A selection asks at once; a hover only
    /// once the pointer has rested on it for `git_store::DWELL`.
    ///
    /// While the window is not `active` a known answer is left as it is,
    /// stale or not, and nothing is set to wake for it: a checkout left
    /// selected behind other windows would otherwise be walked by git every
    /// `FRESH_FOR`. Activation draws the window again, which refreshes it.
    pub fn want_git(
        &mut self,
        path: &Path,
        active: bool,
        cx: &Context<'_, Self>,
    ) {
        if self.remote.is_some() || (!active && self.git.answered(path)) {
            return;
        }
        let now = cx.background_executor().now();
        let hovering = self.pointer_active
            && self.hovered.is_some()
            && self.hovered != self.selected;
        let ask = if hovering {
            let settled = self.hover_since.unwrap_or(now) + git_store::DWELL;
            if now < settled {
                self.wake_git(settled, cx);
                return;
            }
            Ask::Dwell
        } else {
            Ask::Direct
        };
        match self.git.want(path, ask, now) {
            Wanted::Refused { retry_at } => self.wake_git(retry_at, cx),
            // Only the selection refreshes, so only it wakes for that.
            Wanted::Answered { stale_at } if ask == Ask::Direct => {
                self.wake_git(stale_at, cx);
            }
            Wanted::Answered { .. } | Wanted::Pending => {}
        }
        self.run_git(cx);
    }

    /// Start every probe the store lets run now.
    fn run_git(&mut self, cx: &Context<'_, Self>) {
        let now = cx.background_executor().now();
        for job in self.git.next_jobs(now) {
            let answer = (self.git_probe)(&job.path, &job.cancel);
            cx.spawn(async move |this, cx| {
                let answer =
                    answer.recv().await.unwrap_or(git_store::Probe::Unreadable);
                let _ = this.update(cx, |this, cx| {
                    let now = cx.background_executor().now();
                    if this.git.finish(&job, answer, now) {
                        // A visible checkout's wish may have expired while
                        // a cancelled job held the slot. Let the panel ask again.
                        cx.notify();
                    }
                    this.run_git(cx);
                });
            })
            .detach();
        }
    }

    /// Draw again at `at`, unless a wake already comes sooner.
    fn wake_git(&mut self, at: Instant, cx: &Context<'_, Self>) {
        if self.git_wake.as_ref().is_some_and(|(due, _)| *due <= at) {
            return;
        }
        let wait = at.saturating_duration_since(cx.background_executor().now());
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                this.git_wake = None;
                cx.notify();
            });
        });
        self.git_wake = Some((at, task));
    }

    /// Select the largest entry of the current root, so the selection line, the
    /// tooltip and the mark key all have something to act on from the first
    /// frame. The largest entry is also the answer to "what is eating my disk"
    /// most of the time.
    fn select_largest(&mut self, cx: &mut Context<'_, Self>) {
        if self.selected.is_some() {
            return;
        }
        if let Some(index) = self.current().and_then(Node::largest_child) {
            self.selected = Some(vec![index]);
            cx.notify();
        }
    }

    // ── scanning ────────────────────────────────────────────────────────

    /// Stop the walk in progress. A partial tree is never shown as if it
    /// were the whole one: a first scan leaves the panel saying it stopped,
    /// and a widening scan leaves the tree it started from on screen.
    pub fn cancel_scan(&mut self, cx: &mut Context<'_, Self>) {
        self.accessible_progress = None;
        self.scan_preview = None;
        if self.remote_scan.take().is_some() {
            self.scan_epoch += 1;
            self.progress.cancelled = true;
            self.progress.finished = true;
            self.scan_elapsed = self.scan_started.map(|t| t.elapsed());
            cx.notify();
            return;
        }
        let Some(scan) = self.scan.take() else {
            return;
        };
        scan.cancel();
        // The poller stops at its next tick instead of taking the result.
        self.scan_epoch += 1;
        self.progress = scan.progress.snapshot();
        self.progress.cancelled = true;
        self.progress.finished = true;
        self.scan_elapsed = self.scan_started.map(|started| started.elapsed());
        self.scan_root.clone_from(&self.root_path);
        cx.notify();
    }

    /// One line in the diagnostic log for a scan that ended: its kind, the
    /// files and the time, or that it failed. Never the root or the error's
    /// text, which can name a path.
    fn log_scan_outcome(&self, kind: &str) {
        let elapsed = self
            .scan_started
            .map_or(0.0, |started| started.elapsed().as_secs_f64());
        match (&self.scan_error, &self.tree) {
            (Some(_), _) => log::warn!(
                target: "pwrdisk::scan",
                "{kind} scan failed after {elapsed:.1} s"
            ),
            (None, Some(tree)) => {
                let spill = crate::spill::summary(
                    &self.options.spill,
                    Some((tree.spill_policy(), tree.spill_stats())),
                );
                log::info!(
                    target: "pwrdisk::scan",
                    "{kind} scan finished: {} files in {elapsed:.1} s \
                     (disk spill: {spill})",
                    tree.root().files
                );
            }
            (None, None) => {}
        }
    }

    /// Changing resource policy leaves the current scan and result intact;
    /// rescan, navigation to a new root and restart use the new fixed budget.
    pub fn set_power_efficiency(
        &mut self,
        preset: crate::power::PowerEfficiency,
        cx: &mut Context<'_, Self>,
    ) {
        self.power_menu = None;
        // Not offered here: it would run the same workers as the preset
        // below it, under a name that promises more.
        if !preset.available(self.cpu_threads) {
            cx.notify();
            return;
        }
        self.options.threads = preset.policy(self.cpu_threads);
        self.power_choice = Some(preset);
        let label = preset.label(self.cpu_threads);
        let (message, status) = match self.power_settings_path.as_deref() {
            Some(path) => match crate::power::save(path, preset) {
                Ok(()) => (
                    format!("{label} from the next scan; r rescans now"),
                    Status::Success,
                ),
                Err(error) => (
                    format!(
                        "{label} from the next scan, but it could not be \
                         saved: {error}"
                    ),
                    Status::Warning,
                ),
            },
            None => (
                format!(
                    "{label} from the next scan; no settings directory to \
                     save it in"
                ),
                Status::Warning,
            ),
        };
        // A preference that was not saved is a failure to read later.
        if status == Status::Success {
            self.say(message, status, cx);
        } else {
            self.say_until_closed(message, status, cx);
        }
    }

    /// The review screen, once something is marked; until then the notice
    /// says how to mark.
    pub fn open_review(&mut self, cx: &mut Context<'_, Self>) {
        if self.marks.is_empty() {
            self.say(
                "mark something first: space marks the selected tile",
                Status::Warning,
                cx,
            );
        } else {
            self.path_open = false;
            self.reread_disks();
            self.screen = Screen::Review;
            self.review_paths = None;
            self.prepare_raw_inspection(cx);
            self.route_inspected_caches(cx);
            self.focus_request = Some(FocusTarget::Root);
        }
        cx.notify();
    }

    pub(crate) fn leave_review(&mut self, cx: &mut Context<'_, Self>) {
        self.cancel_pending_raw_inspection();
        self.screen = Screen::Explore;
        self.focus_request = Some(FocusTarget::Root);
        cx.notify();
    }

    /// Whether Restart to update may exit now: never while a removal runs,
    /// which an exit would stop partway through the marked list.
    pub const fn can_restart_to_update(&self) -> bool {
        self.run.is_none()
    }

    /// Install the downloaded release and start again, from the toast,
    /// the strip's chip or Settings. Refused while a removal runs, which
    /// the notice then says. Velopack exits the process without the quit
    /// hooks, so the window's frame is saved here first. A restart that
    /// fails comes back through the updater's state (`toasts.rs`).
    pub fn restart_to_update(&mut self, cx: &mut Context<'_, Self>) {
        if !self.can_restart_to_update() {
            self.say(
                "Restart to update once the removal has finished",
                Status::Warning,
                cx,
            );
            cx.notify();
            return;
        }
        crate::window_frame::save();
        crate::updater::restart_in_background();
    }

    /// Open the Power Efficiency menu on the current preset, or close it.
    pub fn toggle_power_menu(&mut self, cx: &mut Context<'_, Self>) {
        use crate::power::PowerEfficiency;
        self.path_open = false;
        self.sizes_menu = None;
        self.power_menu = if self.power_menu.is_some() {
            None
        } else {
            // On the current preset, or the nearest one below it that this
            // machine offers: a custom count starts from Balanced.
            let current = self.power_choice.unwrap_or_default() as usize;
            (0..=current)
                .rev()
                .find(|&index| {
                    PowerEfficiency::ALL[index].available(self.cpu_threads)
                })
                .or(Some(0))
        };
        cx.notify();
    }

    /// Keys while the Power Efficiency menu is open, as the sibling menu
    /// takes them. The arrows step over presets this machine cannot offer.
    fn on_power_key(&mut self, key: &str, cx: &mut Context<'_, Self>) -> bool {
        use crate::power::PowerEfficiency;
        let Some(highlighted) = self.power_menu else {
            return false;
        };
        let cpus = self.cpu_threads;
        let offered: Vec<usize> = (0..PowerEfficiency::ALL.len())
            .filter(|&index| PowerEfficiency::ALL[index].available(cpus))
            .collect();
        let step = |forward: bool| {
            let next = if forward {
                offered.iter().find(|&&index| index > highlighted)
            } else {
                offered.iter().rev().find(|&&index| index < highlighted)
            };
            next.copied().unwrap_or(highlighted)
        };
        match key {
            "down" | "j" => self.power_menu = Some(step(true)),
            "up" | "k" => self.power_menu = Some(step(false)),
            "home" => self.power_menu = offered.first().copied(),
            "end" => self.power_menu = offered.last().copied(),
            "enter" | "space" => {
                self.set_power_efficiency(
                    PowerEfficiency::ALL[highlighted],
                    cx,
                );
            }
            "escape" => self.power_menu = None,
            _ => {
                self.power_menu = None;
                cx.notify();
                return false;
            }
        }
        cx.notify();
        true
    }

    /// `i`, the Hidden files checkbox and its ⋮ row: rescan with or without
    /// hidden entries.
    pub fn toggle_hidden(&mut self, cx: &mut Context<'_, Self>) {
        self.options.include_hidden = !self.options.include_hidden;
        self.start_scan(cx);
    }

    /// Start a fresh scan, abandoning any walk still in progress.
    pub fn start_scan(&mut self, cx: &mut Context<'_, Self>) {
        if self.path_open {
            self.close_path_bar(cx);
        }
        self.accessible_progress = None;
        if self.awaiting_root {
            self.open_volumes(cx);
            return;
        }
        if let Some(scan) = self.scan.take() {
            scan.cancel();
        }
        self.scan_epoch += 1;
        let epoch = self.scan_epoch;
        // Only the chooser arms a report, after this returns.
        self.report_wanted = None;
        self.report_started = None;
        // The tree it was of is discarded below.
        self.report_landed = None;
        self.snapshot_origin = None;
        self.cached_mark_warned = false;
        self.progress = ScanSnapshot::default();
        self.scan_error = None;
        self.remote_progress =
            disktree_core::remote_progress::Progress::default();
        self.scan_preview = None;
        self.preview_updated = None;
        // A new scan starts at its root; where it was is one `<` away.
        if !self.crumbs.is_empty() {
            self.remember();
        }
        discard(self.tree.take());
        // Its crumbs were the old tree's; the new one gets its own.
        self.legend_matches = None;
        self.legend_epoch += 1;
        self.file_page = 0;
        self.crumbs.clear();
        self.selected = None;
        self.clear_hover();
        self.view = View::default();
        self.cache = None;
        self.insights.clear();
        self.insights_all = false;
        self.insights_has_more = false;
        self.agent_insights.clear();
        self.git.clear();
        // Every new tree arrives through here, removal's rescan included.
        self.checkout = None;
        self.clear_filter();
        self.scan_started = Some(Instant::now());
        self.scan_elapsed = None;
        self.scan_root.clone_from(&self.root_path);
        self.remote_scan = None;
        if let Some(host) = &self.remote {
            let request = disktree_core::remote::Request {
                root: (!self.root_path.as_os_str().is_empty())
                    .then(|| self.root_path.clone()),
                disk: self.remote_disk,
                options: self.options.clone(),
            };
            match disktree_core::remote::RemoteScan::spawn(host, &request) {
                Ok(scan) => {
                    self.remote_scan = Some(scan);
                    Self::poll_scan(epoch, cx);
                }
                Err(error) => self.scan_error = Some(error.to_string()),
            }
            cx.notify();
            return;
        }
        // Free space before the walk, which a report sets beside the
        // space after it: one `statvfs`.
        self.report_started =
            Some(crate::scan_report::Started::now(&self.root_path));
        self.raw_inspection = None;
        self.scan = Some(ScanHandle::spawn(
            self.root_path.clone(),
            self.options.clone(),
        ));
        self.refresh_space_in_background(epoch, cx);
        Self::poll_scan(epoch, cx);
        cx.notify();
    }

    /// Prime or refresh the live meter off the UI thread for the active local
    /// scan or finished removal without blocking rendering.
    fn refresh_space_in_background(
        &mut self,
        epoch: u64,
        cx: &Context<'_, Self>,
    ) {
        if self.remote.is_some()
            || self.awaiting_root
            || self.root_path.as_os_str().is_empty()
        {
            return;
        }
        self.space_refresh_in_flight = Some(epoch);
        let path = self.root_path.clone();
        let sample_path = path.clone();
        cx.spawn(async move |this, cx| {
            let fresh = cx
                .background_executor()
                .spawn(async move { refresh_meter(&sample_path).ok() })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.finish_space_refresh(&path, epoch, fresh, cx);
            });
        })
        .detach();
    }

    /// Complete a background space refresh, updating the landed report and
    /// flushing any Usage History auto-save that waited on it.
    pub(crate) fn finish_space_refresh(
        &mut self,
        path: &Path,
        epoch: u64,
        fresh: Option<SpaceInfo>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.space_refresh_in_flight == Some(epoch) {
            self.space_refresh_in_flight = None;
        }
        self.apply_space_sample(path, epoch, fresh, cx);
        self.save_pending_report(cx);
    }

    fn poll_scan(epoch: u64, cx: &Context<'_, Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(110))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| this.poll_scan_once(epoch, cx))
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn update_remote_identity(
        &mut self,
        identity: Option<disktree_core::identity::HostIdentity>,
        cx: &mut Context<'_, Self>,
    ) {
        // A stable SSH alias can be repointed to a different machine.
        // Old marks must not acquire that machine's freshly captured guard.
        if self.remote_identity != identity {
            self.unmarked = None;
            self.removed.clear();
        }
        if self.remote_identity != identity && !self.marks.is_empty() {
            self.marks.clear();
            self.say_until_closed(
                "Remote identity changed; previous marks were cleared.",
                Status::Warning,
                cx,
            );
        }
        self.remote_identity = identity;
    }

    /// Drain the scan channel once. Returns whether the poller should keep
    /// ticking. Driven by the poll task above, and by the tests, which cannot
    /// wait on the test clock while a real worker thread walks a directory.
    pub(crate) fn poll_scan_once(
        &mut self,
        epoch: u64,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if epoch != self.scan_epoch {
            return false;
        }
        if let Some(scan) = &self.remote_scan {
            let outcome = scan.poll();
            self.remote_progress = scan.progress();
            self.scan_preview.clone_from(&self.remote_progress.preview);
            self.progress.files = self.remote_progress.files;
            self.progress.dirs = self.remote_progress.dirs;
            self.progress.bytes = self.remote_progress.bytes;
            self.progress.errors = self.remote_progress.errors;
            let Some(outcome) = outcome else {
                cx.notify();
                return true;
            };
            match outcome {
                Ok(snapshot) => {
                    self.root_path = snapshot.header.root;
                    self.home = snapshot.header.home;
                    self.disk_root = snapshot.header.disk_root;
                    self.space = snapshot.header.space;
                    self.remote_platform = snapshot.header.platform;
                    self.update_remote_identity(snapshot.header.identity, cx);
                    self.device = self.remote.as_ref().map(|host| {
                        format!("{host} · read-only · space at scan")
                    });
                    let node = snapshot.tree;
                    self.marks.refresh(
                        &self.root_path,
                        node.root(),
                        self.options.metric,
                        self.path_style(),
                    );
                    self.tree = Some(Arc::new(node));
                    self.scans_done += 1;
                    self.removed.clear();
                    self.refresh_insights();
                    self.refresh_shares(cx);
                    self.refresh_legend(cx);
                    self.select_largest(cx);
                    self.scan_elapsed = self.scan_started.map(|t| t.elapsed());
                }
                Err(error) => {
                    self.scan_error = Some(error.to_string());
                }
            }
            self.log_scan_outcome("SSH");
            self.remote_scan = None;
            self.scan_preview = None;
            self.progress.finished = true;
            cx.notify();
            return false;
        }
        let Some(scan) = &self.scan else {
            return false;
        };
        self.progress = scan.progress.snapshot();
        if self
            .preview_updated
            .is_none_or(|at| at.elapsed().as_secs() >= 1)
        {
            let preview = scan.progress.preview();
            if !preview.entries.is_empty() {
                self.scan_preview = Some(Arc::new(preview));
                self.preview_updated = Some(Instant::now());
            }
        }
        let Some(outcome) = scan.poll() else {
            cx.notify();
            return true;
        };
        match outcome {
            Ok(node) => {
                // A widening scan lands on a new root: move the view up to it,
                // with the directory it came from selected.
                let came_from = (self.scan_root != self.root_path)
                    .then(|| self.root_path.clone());
                if came_from.is_some() {
                    self.clear_filter();
                    self.root_path.clone_from(&self.scan_root);
                    self.device = device_for(&self.root_path);
                    self.file_table = file_table_readable(&self.root_path);
                }
                self.space = refresh_meter(&self.root_path).ok();
                let metric = self.options.metric;
                self.marks.refresh(
                    &self.root_path,
                    node.root(),
                    metric,
                    self.path_style(),
                );
                discard(self.tree.replace(Arc::new(node)));
                self.snapshot_origin = None;
                self.cached_mark_warned = false;
                self.report_landed();
                self.scans_done += 1;
                self.removed.clear();
                self.cache = None;
                self.refresh_insights();
                self.refresh_shares(cx);
                self.refresh_legend(cx);
                self.scan_elapsed =
                    self.scan_started.map(|started| started.elapsed());
                if let Some(from) = came_from {
                    let crumbs = self.crumbs_for_path(&from);
                    self.crumbs.clear();
                    self.view = View::default();
                    self.transition = None;
                    self.forget_hover();
                    self.selected = crumbs.and_then(|crumbs| {
                        crumbs.first().map(|&top| vec![top])
                    });
                }
                self.keep_selection_valid();
                self.prune_history();
                self.select_largest(cx);
                self.finish_pending_show(cx);
            }
            Err(error) => {
                self.report_wanted = None;
                self.report_started = None;
                self.scan_error = Some(error.to_string());
            }
        }
        self.log_scan_outcome("local");
        self.scan = None;
        self.scan_preview = None;
        self.progress.finished = true;
        // After the walk is put away: a report is of a finished scan. A
        // failed one cleared the request above.
        self.save_pending_report(cx);
        self.maybe_cache_landed_scan(cx);
        cx.notify();
        false
    }

    fn keep_selection_valid(&mut self) {
        let Some(tree) = &self.tree else {
            return;
        };
        if tree.root().resolve(&self.crumbs).is_none() {
            self.crumbs.clear();
        }
        if let Some(selected) = self.selected.clone()
            && tree.root().resolve(&selected).is_none()
        {
            self.selected = None;
        }
    }

    /// Space changes under us all the time; poll it so the meter is live
    /// without repainting when nothing moved.
    fn start_space_ticker(cx: &Context<'_, Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                let interval = this
                    .update(cx, |this, _| {
                        if this.screen == Screen::Running {
                            Duration::from_millis(150)
                        } else {
                            Duration::from_millis(1200)
                        }
                    })
                    .unwrap_or(Duration::from_millis(1200));
                cx.background_executor().timer(interval).await;
                let request = this.update(cx, |this, _| {
                    (this.remote.is_none()
                        && !this.awaiting_root
                        && this.tree.is_some())
                    .then(|| {
                        let refresh = this.screen != Screen::Running
                            && !this.is_indexing();
                        (this.root_path.clone(), this.scan_epoch, refresh)
                    })
                });
                let Ok(request) = request else { break };
                let Some((path, epoch, refresh)) = request else {
                    continue;
                };
                let sample_path = path.clone();
                let fresh = cx
                    .background_executor()
                    .spawn(async move {
                        if refresh {
                            refresh_meter(&sample_path).ok()
                        } else {
                            space_info(&sample_path).ok()
                        }
                    })
                    .await;
                if this
                    .update(cx, |this, cx| {
                        this.apply_space_sample(&path, epoch, fresh, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    /// A delayed OS query belongs only to the source and scan it sampled.
    pub(crate) fn apply_space_sample(
        &mut self,
        path: &Path,
        epoch: u64,
        fresh: Option<SpaceInfo>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.remote.is_none()
            && !self.awaiting_root
            && (self.tree.is_some() || self.scan.is_some())
            && self.root_path == path
            && self.scan_epoch == epoch
        {
            if self.removed.is_empty()
                && !self.is_indexing()
                && fresh.is_some_and(|space| {
                    space.reclaimable_available().is_some()
                })
                && let Some(landed) = self.report_landed.as_mut()
                && !landed.written
                && landed
                    .ended
                    .space_after
                    .is_none_or(|space| space.reclaimable_available().is_none())
            {
                landed.ended.space_after = fresh;
            }
            if fresh != self.space {
                self.space = fresh;
                cx.notify();
            }
        }
    }

    // ── navigation ──────────────────────────────────────────────────────

    pub const fn is_indexing(&self) -> bool {
        self.scan.is_some() || self.remote_scan.is_some()
    }

    /// Byte coverage is an estimate: clones, hardlinks, snapshots and access
    /// errors prevent it from measuring how much enumeration time remains.
    pub fn scan_fraction(&self) -> Option<f32> {
        if !self.is_indexing()
            || self.options.apparent_size
            || !self.options.one_filesystem
            || !self.options.include_hidden
            || self.options.follow_links
            || self.options.max_depth.is_some()
            || self.scan_finalizing()
        {
            return None;
        }
        let used = if self.remote.is_some() {
            self.remote_progress.volume_used
        } else {
            self.progress.volume_used
        }?;
        (used > 0).then(|| {
            (self.progress.bytes as f64 / used as f64).clamp(0.0, 0.99) as f32
        })
    }

    pub fn scan_finalizing(&self) -> bool {
        if self.remote.is_some() {
            self.remote_progress.stage
                == disktree_core::remote_progress::Stage::Finalizing
        } else {
            self.progress.finalizing
        }
    }

    pub fn tree(&self) -> Option<Node<'_>> {
        self.tree.as_deref().map(Tree::root)
    }

    /// The node the treemap is currently rooted at.
    pub fn current(&self) -> Option<Node<'_>> {
        self.tree
            .as_ref()
            .and_then(|tree| tree.root().resolve(&self.crumbs))
    }

    pub fn node_at(&self, crumbs: &[usize]) -> Option<Node<'_>> {
        self.tree
            .as_ref()
            .and_then(|tree| tree.root().resolve(crumbs))
    }

    pub fn path_at(&self, crumbs: &[usize]) -> Option<PathBuf> {
        let tree = self.tree.as_ref()?;
        Some(path_of(
            &self.root_path,
            tree.root(),
            crumbs,
            self.path_style(),
        ))
    }

    /// The path rules of the machine on screen: an SSH host is Unix, so its
    /// paths are POSIX on every client.
    pub const fn path_style(&self) -> PathStyle {
        PathStyle::of(self.remote.is_some())
    }

    /// `path` shortened under the scanned machine's home, in its separators.
    pub fn display_path(&self, path: &Path) -> String {
        crate::marks::display_path(
            path,
            self.home.as_deref(),
            self.path_style(),
        )
    }

    /// Path of the directory currently drawn.
    pub fn current_path(&self) -> PathBuf {
        self.path_at(&self.crumbs)
            .unwrap_or_else(|| self.root_path.clone())
    }

    /// Breadcrumb labels from the scanned root to the current directory.
    /// The trail, from `/`: the directories above the scanned root, which
    /// widen the scan, then the root and the path into the tree.
    pub fn breadcrumbs(&self) -> Vec<(String, Crumb)> {
        let style = self.path_style();
        let mut trail: Vec<(String, Crumb)> = style
            .ancestors(&self.root_path)
            .skip(1)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|path| {
                (crumb_label(path, style), Crumb::Above(path.to_path_buf()))
            })
            .collect();
        trail.push((
            crumb_label(&self.root_path, style),
            Crumb::Tree(Vec::new()),
        ));
        let Some(tree) = &self.tree else {
            return trail;
        };
        let mut crumbs: Vec<usize> = Vec::new();
        let mut node = tree.root();
        for &index in &self.crumbs {
            let Some(child) = node.child(index) else {
                break;
            };
            node = child;
            crumbs.push(index);
            trail.push((node.name().to_string(), Crumb::Tree(crumbs.clone())));
        }
        trail
    }

    /// The children of `parent`, largest first, for a sibling menu, and how
    /// many more there are beyond [`SIBLING_ROWS`].
    pub fn siblings(&self, parent: &[usize]) -> (Vec<Sibling>, usize) {
        let metric = self.options.metric;
        let private = self.private_weights();
        let Some(node) = self.node_at(parent) else {
            return (Vec::new(), 0);
        };
        let mut rows: Vec<Sibling> = node
            .children()
            .iter()
            .enumerate()
            .map(|(index, child)| Sibling {
                index,
                name: child.name().to_string(),
                // Ranked and shown by what sizes the tiles, so the menu's
                // first row is the largest tile.
                value: if private {
                    child.private_bytes()
                } else {
                    child.value(metric)
                },
                category: child.category,
                is_dir: child.is_dir(),
            })
            .collect();
        // Stable: ties keep the tree's order, as `private_rank`'s do.
        rows.sort_by_key(|row| std::cmp::Reverse(row.value));
        let more = rows.len().saturating_sub(SIBLING_ROWS);
        rows.truncate(SIBLING_ROWS);
        (rows, more)
    }

    /// The current directory's children in the List view's order under
    /// private weights, or `None` for the tree's own order: no private
    /// weights, or a directory they do not reorder.
    pub fn private_list_rank(&self) -> Option<Rc<[usize]>> {
        let mut cached = self.list_rank.borrow_mut();
        if !self.private_weights() {
            // Let go of a large directory's order once it is not shown.
            if cached.order.is_some() {
                *cached = ListRank::default();
            }
            return None;
        }
        let tree = self.tree.as_ref()?;
        if cached.tree.as_ptr() != Arc::as_ptr(tree)
            || cached.crumbs != self.crumbs
        {
            *cached = ListRank {
                tree: Arc::downgrade(tree),
                crumbs: self.crumbs.clone(),
                order: tree
                    .root()
                    .resolve(&self.crumbs)
                    .and_then(disktree_core::treemap::private_rank)
                    .map(Rc::from),
            };
        }
        cached.order.clone()
    }

    /// Open the sibling menu for the crumb at `crumbs` (not the root).
    pub fn open_crumb_menu(
        &mut self,
        crumbs: &[usize],
        cx: &mut Context<'_, Self>,
    ) {
        let Some((&current, parent)) = crumbs.split_last() else {
            return;
        };
        let (rows, _) = self.siblings(parent);
        let highlighted = rows
            .iter()
            .position(|row| row.index == current)
            .unwrap_or(0);
        self.path_open = false;
        self.crumb_menu = Some(CrumbMenu {
            parent: parent.to_vec(),
            current,
            highlighted,
        });
        cx.notify();
    }

    /// Go to a sibling: into it when it is a directory, beside it (selected)
    /// when it is a file.
    pub fn choose_sibling(
        &mut self,
        parent: &[usize],
        index: usize,
        cx: &mut Context<'_, Self>,
    ) {
        self.crumb_menu = None;
        let mut crumbs = parent.to_vec();
        crumbs.push(index);
        if self.node_at(&crumbs).is_some_and(Node::is_dir) {
            self.go_to(crumbs, cx);
        } else {
            self.reveal(crumbs, cx);
        }
    }

    /// Keys while a sibling menu is open: it owns the arrows, Enter and
    /// Escape, and any other key closes it before acting.
    fn on_menu_key(&mut self, key: &str, cx: &mut Context<'_, Self>) -> bool {
        let Some(menu) = self.crumb_menu.clone() else {
            return false;
        };
        let (rows, _) = self.siblings(&menu.parent);
        let last = rows.len().saturating_sub(1);
        match key {
            "down" | "j" => {
                self.set_highlight((menu.highlighted + 1).min(last));
            }
            "up" | "k" => {
                self.set_highlight(menu.highlighted.saturating_sub(1));
            }
            "home" => self.set_highlight(0),
            "end" => self.set_highlight(last),
            "enter" | "space" | "right" | "l" => {
                if let Some(row) = rows.get(menu.highlighted) {
                    self.choose_sibling(&menu.parent, row.index, cx);
                }
            }
            "escape" | "left" | "h" => self.crumb_menu = None,
            _ => {
                self.crumb_menu = None;
                cx.notify();
                return false;
            }
        }
        cx.notify();
        true
    }

    const fn set_highlight(&mut self, row: usize) {
        if let Some(menu) = &mut self.crumb_menu {
            menu.highlighted = row;
        }
    }

    /// Descend into the selected tile, or into the largest child of the
    /// current root when nothing is selected.
    pub fn descend(&mut self, cx: &mut Context<'_, Self>) {
        let target = match self.selected.clone() {
            // Enter what is selected, however deep: a directory opens itself,
            // a file opens the directory holding it.
            Some(selected) if selected.len() > self.crumbs.len() => {
                if self.node_at(&selected).is_some_and(Node::is_dir) {
                    selected
                } else {
                    selected[..selected.len() - 1].to_vec()
                }
            }
            // Nothing below the root is selected: the largest entry.
            _ => match self.current().and_then(Node::largest_child) {
                Some(index) => {
                    let mut crumbs = self.crumbs.clone();
                    crumbs.push(index);
                    crumbs
                }
                None => return,
            },
        };
        let from = self.tile_body(&target).map(|rect| self.view.project(rect));
        self.enter(target, from, cx);
    }

    /// What a click on `crumbs` opens: the tile itself when it is a
    /// directory with something in it, else the nearest directory holding
    /// it, however deep it is drawn. The click aims at that tile; opening
    /// one level toward it instead painted levels nobody aimed at and moved
    /// the view under the pointer. Nothing, when that is the directory
    /// already on screen.
    pub fn click_target(&self, crumbs: &[usize]) -> Option<Vec<usize>> {
        let depth = self.crumbs.len();
        if crumbs.len() <= depth || !crumbs.starts_with(&self.crumbs) {
            return None;
        }
        (depth + 1..=crumbs.len())
            .rev()
            .map(|length| &crumbs[..length])
            .find(|target| {
                self.node_at(target).is_some_and(|node| {
                    node.is_dir() && !node.children().is_empty()
                })
            })
            .map(<[usize]>::to_vec)
    }

    /// Whether a click on the hovered tile would open a level: it is the
    /// selection, and something holds it. The pointer says so.
    pub fn click_opens_hovered(&self) -> bool {
        self.hovered.as_deref().is_some_and(|hovered| {
            self.selected.as_deref() == Some(hovered)
                && self.click_target(hovered).is_some()
        })
    }

    /// Open what a click on `crumbs` opens, keeping `crumbs` selected when
    /// it lies deeper (a file opens the folder holding it). Returns whether
    /// anything opened.
    pub(crate) fn open_toward(
        &mut self,
        crumbs: &[usize],
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(target) = self.click_target(crumbs) else {
            return false;
        };
        let from = self.tile_body(&target).map(|rect| self.view.project(rect));
        self.enter(target, from, cx);
        if crumbs.len() > self.crumbs.len() && crumbs.starts_with(&self.crumbs)
        {
            self.selected = Some(crumbs.to_vec());
        }
        true
    }

    /// Go inside one child of the current root, so that it fills the viewport.
    ///
    /// `from` is where the child was on screen, when the caller knows it.
    /// Make `target` — any directory below the current root — the root.
    ///
    /// `from` is where that directory's contents were on screen, so the
    /// transition grows them from exactly there into the full viewport.
    fn enter(
        &mut self,
        target: Vec<usize>,
        from: Option<Rect>,
        cx: &mut Context<'_, Self>,
    ) {
        if target.len() <= self.crumbs.len()
            || !target.starts_with(&self.crumbs)
        {
            return;
        }
        let Some(node) = self.node_at(&target) else {
            return;
        };
        if !node.is_dir() || node.children().is_empty() {
            return;
        }
        if self.path_open {
            self.close_path_bar(cx);
        }
        let motion = !prefers_reduced_motion(cx);
        // Only a level that grows out of one of its tiles has neighbours to
        // push aside; without `from` the new level simply lands.
        let outgoing = if motion && from.is_some() {
            self.take_drawn_outside(&target)
        } else {
            Vec::new()
        };
        self.remember();
        self.file_page = 0;
        self.selected = Some(target.clone());
        self.crumbs = target;
        self.forget_hover();
        self.cache = None;
        let area = self.treemap_size.get();
        let src = from.unwrap_or_else(|| self.view.visible_base(area));
        self.view = View::IDENTITY;
        let dst = Rect::new(
            0.0,
            0.0,
            area.width.as_f32().max(1.0),
            area.height.as_f32().max(1.0),
        );
        self.transition = motion.then(|| LayoutTransition {
            outgoing,
            ..LayoutTransition::new(src, dst)
        });
        cx.notify();
    }

    /// The tiles on screen now, where they are drawn this instant (mid-zoom
    /// included), in viewport coordinates, except `target` and what is drawn
    /// inside it: the level a transition into `target` pushes aside. Takes
    /// the layout cache, which entering drops anyway.
    fn take_drawn_outside(&mut self, target: &[usize]) -> Vec<Tile> {
        let Some(cache) = self
            .cache
            .take()
            .filter(|cache| cache.key.crumbs == self.crumbs)
        else {
            return Vec::new();
        };
        let view = self.view;
        let drawn = |rect: Rect| view.project(self.animated_rect(rect));
        cache
            .tiles
            .into_iter()
            .filter(|tile| !tile.crumbs().starts_with(target))
            .map(|tile| Tile {
                rect: drawn(tile.rect),
                header: tile.header.map(drawn),
                ..tile
            })
            .collect()
    }

    /// Where a drawn directory's contents sit: its tile below the name band.
    /// This, not the whole tile, is the region its children occupy, so it is
    /// what a transition into or out of it has to map.
    pub fn tile_body(&mut self, crumbs: &[usize]) -> Option<Rect> {
        let tile =
            self.layout()?.iter().find(|tile| tile.crumbs() == crumbs)?;
        Some(match tile.header {
            Some(header) => Rect::new(
                tile.rect.x,
                header.bottom(),
                tile.rect.w,
                tile.rect.bottom() - header.bottom(),
            ),
            None => tile.rect,
        })
    }

    /// The deepest drawn directory under a viewport point that has contents
    /// to show: what zooming at that point is zooming into.
    fn zoom_target(&mut self, x: f32, y: f32) -> Option<Vec<usize>> {
        let hovered = self.tile_at(x, y)?;
        let root = self.crumbs.len();
        (root + 1..=hovered.len())
            .rev()
            .map(|length| hovered[..length].to_vec())
            .find(|crumbs| {
                self.node_at(crumbs).is_some_and(|node| {
                    node.is_dir() && !node.children().is_empty()
                }) && self.tile_body(crumbs).is_some()
            })
    }

    /// Ascend to the parent directory, keeping the directory we came from in
    /// view so the motion reads as zooming out.
    pub fn ascend(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(parent_crumbs) = self.parent_crumbs() {
            self.ascend_to(parent_crumbs, cx);
        }
    }

    /// Make `ancestor`, a directory above the current root, the root.
    ///
    /// The directory we leave shrinks back into its tile when that tile is
    /// drawn at the new level; from further up it is too small to track, and
    /// the new level simply lands.
    fn ascend_to(&mut self, ancestor: Vec<usize>, cx: &mut Context<'_, Self>) {
        if self.path_open {
            self.close_path_bar(cx);
        }
        self.remember();
        self.file_page = 0;
        // The region we are looking at now, and where it sits in the layout
        // we are going back to.
        let area = self.treemap_size.get();
        let child_crumbs = self.crumbs.clone();
        let src = self.view.visible_base(area);
        self.crumbs.clone_from(&ancestor);
        self.forget_hover();
        self.cache = None;
        self.selected = Some(ancestor);
        self.view = View::IDENTITY;
        self.transition = if prefers_reduced_motion(cx) {
            None
        } else {
            self.tile_body(&child_crumbs)
                .filter(|rect| rect.w > 1.0 && rect.h > 1.0)
                .map(|dst| LayoutTransition::new(src, dst))
        };
        cx.notify();
    }

    /// The crumbs of the parent of the current root, if any.
    pub fn parent_crumbs(&self) -> Option<Vec<usize>> {
        if self.crumbs.is_empty() {
            None
        } else {
            Some(self.crumbs[..self.crumbs.len() - 1].to_vec())
        }
    }

    /// Jump straight to a crumb from the breadcrumb bar.
    ///
    /// A jump can skip several levels, so there is no single region to move:
    /// it lands immediately, the way selecting a folder does.
    pub fn go_to(&mut self, crumbs: Vec<usize>, cx: &mut Context<'_, Self>) {
        self.crumb_menu = None;
        if self.path_open {
            self.close_path_bar(cx);
        }
        // A reveal in the directory on screen goes nowhere.
        if crumbs != self.crumbs {
            self.remember();
            self.file_page = 0;
        }
        self.crumbs.clone_from(&crumbs);
        self.selected = Some(crumbs);
        self.forget_hover();
        self.view = View::IDENTITY;
        self.transition = None;
        self.cache = None;
        cx.notify();
    }

    /// Note the directory on screen as one to come back to, before leaving
    /// it. A new departure ends whatever was ahead, as in a browser.
    fn remember(&mut self) {
        if self.tree.is_none() {
            return;
        }
        let here = self.current_path();
        if self
            .history
            .back
            .last()
            .is_none_or(|last| !self.path_style().same(last, &here))
        {
            self.history.back.push(here);
        }
        if self.history.back.len() > HISTORY_DEPTH {
            self.history.back.remove(0);
        }
        self.history.forward.clear();
    }

    /// Drop what a new tree no longer holds: a removed directory, or one
    /// outside a new root. What is left always resolves, so `<` and `>` are
    /// enabled exactly when they would go somewhere.
    fn prune_history(&mut self) {
        let mut history = std::mem::take(&mut self.history);
        history
            .back
            .retain(|path| self.crumbs_for_path(path).is_some());
        history
            .forward
            .retain(|path| self.crumbs_for_path(path).is_some());
        self.history = history;
    }

    /// Whether `<` would go anywhere: what drives its button's disabled state.
    pub fn can_go_back(&self) -> bool {
        self.history_target(true).is_some()
    }

    /// Whether `>` would go anywhere.
    pub fn can_go_forward(&self) -> bool {
        self.history_target(false).is_some()
    }

    /// `<`: the directory on screen before this one.
    pub fn go_back(&mut self, cx: &mut Context<'_, Self>) {
        self.step_history(true, cx);
    }

    /// `>`: undo a `<`.
    pub fn go_forward(&mut self, cx: &mut Context<'_, Self>) {
        self.step_history(false, cx);
    }

    /// Where `<` (or `>`) would go, and its place on that stack: the newest
    /// entry that is somewhere else. An entry can be where we already are,
    /// after a widening that was superseded; it is skipped rather than spend
    /// a click on nothing. Every other entry resolves, being pruned whenever
    /// a tree lands.
    pub fn history_target(&self, back: bool) -> Option<(usize, Vec<usize>)> {
        self.tree.as_ref()?;
        let stack = if back {
            &self.history.back
        } else {
            &self.history.forward
        };
        stack.iter().enumerate().rev().find_map(|(at, path)| {
            self.crumbs_for_path(path)
                .filter(|crumbs| *crumbs != self.crumbs)
                .map(|crumbs| (at, crumbs))
        })
    }

    fn step_history(&mut self, back: bool, cx: &mut Context<'_, Self>) {
        let Some((at, target)) = self.history_target(back) else {
            return;
        };
        if self.path_open {
            self.close_path_bar(cx);
        }
        let here = self.current_path();
        let mut history = std::mem::take(&mut self.history);
        let (from, to) = if back {
            (&mut history.back, &mut history.forward)
        } else {
            (&mut history.forward, &mut history.back)
        };
        from.truncate(at);
        to.push(here);
        // The move is an ordinary one, animation and all; it records itself
        // like any other, so the stacks are put back afterwards.
        self.travel(target, cx);
        self.history = history;
        cx.notify();
    }

    /// Go to `target` with the motion that fits: grow into a directory
    /// below, shrink back out to one above, or land on one beside.
    fn travel(&mut self, target: Vec<usize>, cx: &mut Context<'_, Self>) {
        let enterable = self
            .node_at(&target)
            .is_some_and(|node| node.is_dir() && !node.children().is_empty());
        if target.len() > self.crumbs.len()
            && target.starts_with(&self.crumbs)
            && enterable
        {
            let from =
                self.tile_body(&target).map(|rect| self.view.project(rect));
            self.enter(target, from, cx);
        } else if target.len() < self.crumbs.len()
            && self.crumbs.starts_with(&target)
        {
            self.ascend_to(target, cx);
        } else {
            self.go_to(target, cx);
        }
    }

    /// Show `crumbs` in its directory, selected: what a "worth a look" row
    /// or a found name does.
    pub fn reveal(&mut self, crumbs: Vec<usize>, cx: &mut Context<'_, Self>) {
        let parent = crumbs[..crumbs.len().saturating_sub(1)].to_vec();
        self.go_to(parent, cx);
        self.selected = Some(crumbs);
        self.pointer_active = false;
        cx.notify();
    }

    /// Select the tile at `crumbs` without changing the root.
    pub fn select(
        &mut self,
        crumbs: Option<Vec<usize>>,
        cx: &mut Context<'_, Self>,
    ) {
        self.selected = crumbs;
        cx.notify();
    }

    /// Move the selection geometrically, falling back to the parent at an edge.
    /// The tile a key acts on: under the pointer if the pointer moved last,
    /// otherwise the keyboard selection.
    pub fn action_target(&self) -> Option<Vec<usize>> {
        if self.pointer_active {
            self.hovered.clone().or_else(|| self.selected.clone())
        } else {
            self.selected.clone()
        }
    }

    /// The tile the panel describes: like [`Self::action_target`], but a
    /// pointer in the gutter between children counts only once it has
    /// rested there, so crossing between two tiles does not flash their
    /// parent.
    pub fn panel_target(&self) -> Option<Vec<usize>> {
        if self.pointer_active {
            self.panel_hover.clone().or_else(|| self.selected.clone())
        } else {
            self.selected.clone()
        }
    }

    /// Restart the wait before the panel describes the hovered gutter.
    fn settle_hover_later(&mut self, cx: &Context<'_, Self>) {
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_SETTLE).await;
            let _ = this.update(cx, |this, cx| {
                this.hover_settle = None;
                if this.panel_hover != this.hovered {
                    this.panel_hover = this.hovered.clone();
                    cx.notify();
                }
            });
        });
        self.hover_settle = Some(task);
    }

    /// Let the panel describe the hovered tile now: the pointer is on it,
    /// not passing through a gutter, or a click or a key chose it.
    fn settle_hover_now(&mut self) {
        self.hover_settle = None;
        self.panel_hover = self.hovered.clone();
    }

    /// No tile is hovered, and the panel stops describing one.
    fn clear_hover(&mut self) {
        self.hovered = None;
        self.hover_settle = None;
        self.panel_hover = None;
    }

    /// Make the pointed-at tile the selection before a key acts, so marking,
    /// opening and arrow movement all start from what the user is looking at.
    fn adopt_pointer_target(&mut self) {
        if self.pointer_active
            && let Some(hovered) = self.hovered.clone()
        {
            self.selected = Some(hovered);
            self.settle_hover_now();
        }
    }

    /// After the layout changes under a still pointer, its hover is stale
    /// until the pointer moves again.
    pub(crate) fn forget_hover(&mut self) {
        self.clear_hover();
        self.pointer_active = false;
    }

    pub fn move_selection(
        &mut self,
        direction: Direction,
        cx: &mut Context<'_, Self>,
    ) {
        self.pointer_active = false;
        let area = self.treemap_size.get();
        let _ = area;
        let Some(tiles) = self.layout().map(<[Tile]>::to_vec) else {
            return;
        };
        let Some(current) = self.selected.clone() else {
            if let Some(first) = tiles.first() {
                let crumbs = first.crumbs().to_vec();
                self.select(Some(crumbs), cx);
            }
            return;
        };
        let Some(from) = tiles
            .iter()
            .find(|tile| tile.crumbs() == current.as_slice())
            .map(|tile| self.view.project(tile.rect))
        else {
            return;
        };

        // Same-depth neighbours only: stepping into a child by arrow key would
        // make the depth of the selection impossible to predict.
        let depth = current.len();
        let mut best: Option<(f32, Vec<usize>)> = None;
        for tile in &tiles {
            let crumbs = tile.crumbs();
            if crumbs.len() != depth || crumbs == current.as_slice() {
                continue;
            }
            let rect = self.view.project(tile.rect);
            let Some(gap) = direction.gap(&from, &rect) else {
                continue;
            };
            let offset = direction.offset(&from, &rect);
            let score = offset.mul_add(2.5, gap);
            if best.as_ref().is_none_or(|(existing, _)| score < *existing) {
                best = Some((score, crumbs.to_vec()));
            }
        }

        if let Some((_, crumbs)) = best {
            self.select(Some(crumbs), cx);
        } else if direction.is_backwards()
            && let Some(parent) = self.parent_crumbs()
        {
            self.select(Some(parent), cx);
        }
    }

    /// Select the next sibling by rank, which is next-largest by the active
    /// metric, or by private size under private weights. Scanning a
    /// directory for space is exactly this walk.
    pub fn cycle_sibling(&mut self, step: isize, cx: &mut Context<'_, Self>) {
        if self.file_list {
            self.file_step(step, cx);
            return;
        }
        self.pointer_active = false;
        let siblings = self.ranked_siblings();
        if siblings.is_empty() {
            return;
        }
        let current = self.selected.as_ref().and_then(|selected| {
            siblings
                .iter()
                .position(|crumbs| crumbs.as_slice() == selected.as_slice())
        });
        let next = match current {
            Some(index) => {
                let len = siblings.len().cast_signed();
                (((index.cast_signed() + step) % len + len) % len) as usize
            }
            None if step >= 0 => 0,
            None => siblings.len() - 1,
        };
        self.select(Some(siblings[next].clone()), cx);
    }

    fn ranked_siblings(&self) -> Vec<Vec<usize>> {
        let parent = self.selected.as_ref().map_or_else(
            || self.crumbs.clone(),
            |selected| {
                if selected.len() <= self.crumbs.len() {
                    self.crumbs.clone()
                } else {
                    selected[..selected.len() - 1].to_vec()
                }
            },
        );
        let Some(node) = self.node_at(&parent) else {
            return Vec::new();
        };
        // The current directory's rank is the List view's, already kept.
        let order: Option<Rc<[usize]>> = if parent == self.crumbs {
            self.private_list_rank()
        } else {
            self.private_weights()
                .then(|| disktree_core::treemap::private_rank(node))
                .flatten()
                .map(Rc::from)
        };
        order
            .map_or_else(
                || (0..node.children().len()).collect(),
                |order| order.to_vec(),
            )
            .into_iter()
            .map(|index| {
                let mut crumbs = parent.clone();
                crumbs.push(index);
                crumbs
            })
            .collect()
    }

    /// Mark or unmark the current selection.
    pub fn toggle_mark_selected(&mut self, cx: &mut Context<'_, Self>) {
        let Some(crumbs) = self.selected.clone() else {
            return;
        };
        if crumbs.is_empty() {
            self.say(
                "the scanned root cannot be removed; open a directory first",
                Status::Warning,
                cx,
            );
            cx.notify();
            return;
        }
        self.toggle_mark(&crumbs, cx);
    }

    /// Mark or unmark the node at `crumbs`.
    ///
    /// A mark covers everything beneath it, since removing a directory takes
    /// its contents with it: marking a directory absorbs the marks already
    /// inside it, and a path inside a marked directory cannot be marked or
    /// kept on its own — it says which mark it goes with instead.
    pub fn toggle_mark(
        &mut self,
        crumbs: &[usize],
        cx: &mut Context<'_, Self>,
    ) {
        self.toggle_mark_checked(crumbs, false, cx);
    }

    /// [`Self::toggle_mark`], with `anyway` for the inspector's Mark
    /// anyway: a new mark past the limit is made only with it, and a
    /// protected path never is.
    pub fn toggle_mark_checked(
        &mut self,
        crumbs: &[usize],
        anyway: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(target) = self.target_at(crumbs) else {
            return;
        };
        self.clear_notice(cx);
        if self.was_removed(&target.path) {
            self.say(
                format!(
                    "{} was removed; rescan to see the disk as it is now",
                    self.display_path(&target.path)
                ),
                Status::Warning,
                cx,
            );
            cx.notify();
            return;
        }
        if !self.marks.contains(&target.path, self.path_style())
            && let Some(ancestor) = self.marked_ancestor(&target.path)
        {
            self.say(
                format!(
                    "{} goes with the marked {}; unmark that to keep it",
                    self.display_path(&target.path),
                    self.display_path(&ancestor)
                ),
                Status::Warning,
                cx,
            );
            cx.notify();
            return;
        }
        if !self.marks.contains(&target.path, self.path_style()) {
            // Judged afresh: the inspector's cached answer may predate a
            // mount or a link changing under the path.
            self.refusal_cache.replace(None);
            let check = self.mark_check(&target);
            let refused = match check {
                crate::mark_guard::MarkCheck::OverLimit(_) => !anyway,
                crate::mark_guard::MarkCheck::Protected(_) => true,
                crate::mark_guard::MarkCheck::Allowed => false,
            };
            if refused {
                if let Some(notice) = self.mark_refusal_notice(&target, &check)
                {
                    self.warn(notice, cx);
                }
                return;
            }
        }
        let path = target.path.clone();
        let style = self.path_style();
        self.raw_inspection = None;
        if self.marks.toggle(target, self.path_style()) {
            // The person's own mark now, whoever marked it before.
            self.agent_marked.remove(&path);
            self.space_baseline = self.space_baseline.or(self.space);
            let inside = self.marks.absorb(&path, style);
            if inside > 0 {
                self.say(
                    format!(
                        "{} now covers {} mark{} inside it",
                        self.display_path(&path),
                        inside,
                        if inside == 1 { "" } else { "s" }
                    ),
                    Status::Neutral,
                    cx,
                );
            }
            if !self.cached_mark_warned
                && let Some(warning) = self.snapshot_staleness_warning()
            {
                self.cached_mark_warned = true;
                self.say(warning, Status::Warning, cx);
            }
        }
        cx.notify();
    }

    /// The marked directory `path` is inside, if any; never `path` itself.
    pub fn marked_ancestor(&self, path: &Path) -> Option<PathBuf> {
        self.marks
            .ancestor(path, self.path_style())
            .map(Path::to_path_buf)
    }

    pub fn target_at(&self, crumbs: &[usize]) -> Option<Target> {
        let node = self.node_at(crumbs)?;
        let path = self.path_at(crumbs)?;
        // A directory part of which was removed frees only the rest.
        let bytes = node
            .bytes
            .saturating_sub(self.removed.below(&path, self.path_style()));
        Some(Target {
            hidden: is_hidden(&path, self.path_style()),
            path,
            bytes,
            is_dir: node.is_dir(),
        })
    }

    pub fn unmark(&mut self, path: &Path, cx: &mut Context<'_, Self>) {
        self.raw_inspection = None;
        self.marks.remove(path, self.path_style());
        cx.notify();
    }

    /// Review's Unmark all, or `!`. Marks live only in memory, so what goes
    /// is kept for [`Self::undo_unmark`] rather than asked about first.
    pub fn clear_marks(&mut self, cx: &mut Context<'_, Self>) {
        if self.marks.is_empty() {
            return;
        }
        let taken = self.marks.items().to_vec();
        let count = taken.len();
        self.raw_inspection = None;
        self.marks.clear();
        self.unmarked = Some(taken);
        // Export and Unmark all are disabled now; neither may keep focus.
        self.focus_request = Some(FocusTarget::Root);
        // Undo on the card as well as on the keys: the card is where the
        // eye is when the list empties.
        self.show_toast(
            crate::toasts::Toast {
                actions: vec![crate::toasts::Action::Undo],
                ..crate::toasts::notice(
                    format!("Unmarked {count} \u{b7} u or {UNDO_KEYS} to undo"),
                    Status::Neutral,
                )
            },
            cx,
        );
    }

    /// Put back what Unmark all took. Marks made since stay; a path that
    /// is marked again, or now goes with a marked directory, is skipped.
    /// Only where marks are edited: during a removal they are the running
    /// list's, and are cleared when it ends.
    pub fn undo_unmark(&mut self, cx: &mut Context<'_, Self>) {
        if !matches!(self.screen, Screen::Explore | Screen::Review) {
            return;
        }
        let Some(taken) = self.unmarked.take() else {
            return;
        };
        let style = self.path_style();
        let mut restored = 0;
        for target in taken {
            if self.marks.contains(&target.path, style)
                || self.marks.ancestor(&target.path, style).is_some()
            {
                continue;
            }
            let path = target.path.clone();
            self.marks.toggle(target, style);
            self.marks.absorb(&path, style);
            restored += 1;
        }
        if restored > 0 {
            self.raw_inspection = None;
        }
        self.say(
            if restored == 0 {
                "Nothing to put back: those paths are marked again".into()
            } else {
                format!("Marked {restored} again")
            },
            Status::Neutral,
            cx,
        );
        cx.notify();
    }

    /// The Removing screen's Stop, or Escape: the worker finishes the item
    /// in hand and starts no other.
    pub fn stop_removal(&mut self, cx: &mut Context<'_, Self>) {
        let Some(run) = &self.run else {
            return;
        };
        run.cancel();
        if self.read_only_prompt.take().is_some() {
            self.focus_request = Some(FocusTarget::Root);
        }
        self.stop_requested = true;
        self.say(
            if self.removal_mode == RemovalMode::OwnerCleanup {
                "cancelling the current step; an owner command may have partly cleaned its cache"
            } else {
                "stopping after the current item"
            },
            Status::Warning,
            cx,
        );
        cx.notify();
    }

    /// Answer the read-only directory prompt during permanent removal.
    pub fn respond_read_only(
        &mut self,
        decision: ReadOnlyDecision,
        cx: &mut Context<'_, Self>,
    ) {
        if self.read_only_prompt.take().is_none() {
            return;
        }
        if decision == ReadOnlyDecision::Stop {
            self.stop_requested = true;
        }
        if let Some(run) = &self.run {
            run.respond_read_only(decision);
        }
        self.focus_request = Some(FocusTarget::Root);
        cx.notify();
    }

    /// The plan the review screen shows and the removal runs.
    pub fn plan(&self) -> Plan {
        if self.remote.is_none()
            && self.removal_mode == RemovalMode::OwnerCleanup
            && let Ok(approved) = self.cleanup_approved()
        {
            return approved.plan.clone();
        }
        self.plan_selection(self.removal_mode != RemovalMode::OwnerCleanup)
    }

    /// Only marked paths: owner execution scopes must never widen exports.
    pub(crate) fn selection_plan(&self) -> Plan {
        self.plan_selection(false)
    }

    fn plan_selection(&self, omit_missing: bool) -> Plan {
        #[cfg(test)]
        crate::marks::work::PLANS.set(crate::marks::work::PLANS.get() + 1);
        if self.remote.is_some() {
            // Never judge remote paths against this machine's filesystem.
            // This is an export selection, not an executable removal plan.
            let mut selection = Plan::default();
            selection.targets = self
                .marks
                .items()
                .iter()
                .filter(|target| {
                    self.path_style().is_below(&target.path, &self.root_path)
                })
                .cloned()
                .collect();
            selection.root.clone_from(&self.root_path);
            // Remote volume attribution is unknown; never infer it from
            // this computer's mounts or project an unmeasured saving.
            return selection;
        }
        let build = if omit_missing { plan_for_review } else { plan };
        let mut plan = build(self.marks.items(), &self.root_path);
        plan.scan_options = self.options.clone();
        if let Some(tree) = &self.tree {
            let mut cached = self.accounting.borrow_mut();
            if !cached.tree.ptr_eq(&Arc::downgrade(tree))
                || cached.root != self.root_path
            {
                *cached = AccountingCache {
                    tree: Arc::downgrade(tree),
                    root: self.root_path.clone(),
                    estimates: Vec::new(),
                };
            }
            let mut resolver = crate::marks::Resolver::new(
                &self.root_path,
                tree.root(),
                PathStyle::Native,
            );
            let mut next = Vec::new();
            plan.estimate_selection(|targets| {
                let paths: Vec<_> =
                    targets.iter().map(|target| target.path.clone()).collect();
                let value = cached
                    .estimates
                    .iter()
                    .find(|(old, _)| *old == paths)
                    .map_or_else(
                        || {
                            let nodes: Vec<_> = targets
                                .iter()
                                .filter_map(|target| {
                                    resolver
                                        .resolve(&target.path)
                                        .map(|(_, node)| node)
                                })
                                .collect();
                            if let [node] = nodes.as_slice() {
                                node.sharing().estimate.unwrap_or(
                                    disktree_core::sharing::Estimate {
                                        lower: node.bytes,
                                        upper: node.bytes,
                                        partial: false,
                                    },
                                )
                            } else {
                                disktree_core::sharing::estimate(nodes)
                            }
                        },
                        |(_, value)| *value,
                    );
                next.push((paths, value));
                value
            });
            cached.estimates = next;
        }
        plan
    }

    // ── layout and hit-testing ──────────────────────────────────────────

    /// Resolve everything the mosaic needs for this frame.
    ///
    /// Runs once per render, before the paint callbacks: painting then only has
    /// to draw, and the marked/hidden/selected state of every tile is decided
    /// here, where the tree and the marks are both at hand.
    pub fn prepare(&mut self) -> Mosaic {
        #[cfg(test)]
        crate::marks::work::FRAMES.set(crate::marks::work::FRAMES.get() + 1);
        let metric = self.options.metric;
        let private_sizes = self.sizes() == crate::toolbar::Sizes::Private;
        let view = self.view;
        let hovered = self.hovered.clone();
        let selected = self.selected.clone();

        let style = self.path_style();
        let marked = self.tree.as_ref().map_or_else(
            || Arc::new(FxHashSet::default()),
            |tree| self.marks.crumbs(&self.root_path, tree, metric, style),
        );
        let removed = self.tree.as_ref().map_or_else(
            || Arc::new(FxHashSet::default()),
            |tree| self.removed.crumbs(&self.root_path, tree, metric, style),
        );

        let Some(current) = self.layout().map(<[Tile]>::to_vec) else {
            return Mosaic {
                view,
                ..Mosaic::default()
            };
        };
        // Every tile where it is drawn this frame. Mid-transition that is on
        // its way from where it was, behind it the level being left as it is
        // pushed aside, painted first so the new level covers it.
        let area = self.treemap_size.get();
        let viewport = Rect::new(
            0.0,
            0.0,
            area.width.as_f32().max(1.0),
            area.height.as_f32().max(1.0),
        );
        let mut tiles = self
            .transition
            .as_ref()
            .map_or_default(|transition| transition.outgoing_now(viewport));
        let leaving = tiles.len();
        tiles.extend(current.into_iter().map(|tile| Tile {
            rect: self.animated_rect(tile.rect),
            header: tile.header.map(|header| self.animated_rect(header)),
            ..tile
        }));

        // Hue comes from the node's kind; lightness from its depth in this
        // view, so the first level always reads as the first level.
        let age = self.color_mode == ColorMode::Age;
        let now = self.scanned_at;
        let mut decorations = Vec::with_capacity(tiles.len());
        let mut labels = Vec::new();
        // Names of the level being left, kept apart so they never take the
        // new level's share of the label budget.
        let mut leaving_labels = Vec::new();
        for (index, tile) in tiles.iter().enumerate() {
            let sink = if index < leaving {
                &mut leaving_labels
            } else {
                &mut labels
            };
            #[cfg(test)]
            crate::marks::work::TILES.set(crate::marks::work::TILES.get() + 1);
            let crumbs = tile.crumbs();
            let node = match &tile.kind {
                TileKind::Node { crumbs } => self.node_at(crumbs),
                TileKind::Others { .. } => None,
            };
            let category = node.map_or_else(Default::default, |n| n.category);
            let age_bucket = (age && node.is_some_and(|n| n.modified > 0))
                .then(|| {
                    let days =
                        (now - node.map_or(now, |n| n.modified)) / 86_400;
                    crate::palette::age_bucket(days)
                });
            // A search being typed dims what it does not match; otherwise
            // the legend says which folders hold more than is shown.
            let keep = self
                .matches
                .as_deref()
                .or(self.legend_matches.as_deref())
                .map(|matches| match node {
                    Some(node) => matches.keep_at(crumbs, node),
                    None => matches.keep(crumbs),
                });
            let filtered = match keep {
                None | Some(Some(Keep::Whole)) => Filtered::Shown,
                Some(Some(Keep::Partial { .. })) => Filtered::Holds,
                Some(None) => Filtered::Out,
            };
            // A partly shown folder is laid out by what passed, so its label
            // says that and what it holds in all: "48G of 196G".
            let partial =
                self.layout_filter().and_then(|matches| {
                    match matches.keep(crumbs) {
                        Some(Keep::Partial { bytes, files }) => {
                            Some((bytes, files))
                        }
                        _ => None,
                    }
                });
            let is_marked = marked.contains(crumbs);
            // Everything inside a marked directory goes with it, so it is
            // drawn marked too.
            let is_covered = !marked.is_empty()
                && (1..crumbs.len())
                    .any(|length| marked.contains(&crumbs[..length]));
            // Removed since the scan, itself or with a directory holding it.
            let is_removed = !removed.is_empty()
                && (1..=crumbs.len())
                    .any(|length| removed.contains(&crumbs[..length]));
            let decoration = TileDeco {
                rect: tile.rect,
                depth: tile.depth,
                category,
                age_bucket,
                reclaimable: node.is_some_and(|n| n.reclaim.is_some()),
                filtered,
                unreadable: node.is_some_and(|n| n.read_error()),
                marked: is_marked,
                covered: is_covered,
                removed: is_removed,
                hovered: hovered.as_deref() == Some(crumbs),
                selected: selected.as_deref() == Some(crumbs),
            };
            decorations.push(decoration.clone());

            // Labels are chosen in screen space: zooming in makes room for more
            // of them, which is the point of zooming in.
            let screen = view.project(tile.header.unwrap_or(tile.rect));
            if screen.w < LABEL_MIN_W_REMS * self.rem
                || screen.h < LABEL_MIN_H_REMS * self.rem
            {
                continue;
            }
            match &tile.kind {
                TileKind::Node { .. } => {
                    let Some(node) = node else {
                        continue;
                    };
                    // State is said without colour, and without spending
                    // the label's width on it: a marked name, and every name
                    // inside it, is struck through, and a name the find text
                    // matches has the matching part underlined. Words would
                    // repeat on every tile in a mark or a search and push
                    // narrow names out of their tiles. Only "unreadable",
                    // which is rare, keeps a prefix.
                    let unreadable = if node.read_error() { "! " } else { "" };
                    // A filtered tile says how much of it is shown, in the
                    // figure it is weighted by: with private weights, the
                    // share of its private bytes the layout gave it.
                    let (size_text, detail_text) = partial.map_or_else(
                        || {
                            crate::widgets::tile_values(
                                node,
                                metric,
                                private_sizes,
                            )
                        },
                        |(bytes, files)| {
                            let text = if private_sizes
                                && metric == Metric::Bytes
                            {
                                crate::widgets::short_private_share(node, bytes)
                            } else {
                                crate::widgets::short_share(
                                    node, bytes, files, metric,
                                )
                            };
                            (text, String::new())
                        },
                    );
                    // A tile the filter left out holds no match: skip the
                    // search for it.
                    let found = self
                        .matches
                        .as_deref()
                        .filter(|_| filtered != Filtered::Out)
                        .and_then(|matches| {
                            find_ignoring_case(node.name(), &matches.needle)
                        })
                        .map(|range| {
                            range.start + unreadable.len()
                                ..range.end + unreadable.len()
                        });
                    sink.push(Label {
                        text: format!("{unreadable}{}", node.name()),
                        found,
                        rect: tile.rect,
                        header: tile.header,
                        depth: tile.depth,
                        dim: filtered == Filtered::Out || is_removed,
                        marked: is_marked || is_covered,
                        size_text,
                        detail_text,
                        decoration,
                    });
                }
                TileKind::Others { count, .. } => sink.push(Label {
                    text: format!("+{count} more"),
                    found: None,
                    rect: tile.rect,
                    header: None,
                    depth: tile.depth,
                    dim: self.matches.is_some(),
                    marked: false,
                    size_text: String::new(),
                    detail_text: String::new(),
                    decoration,
                }),
            }
        }

        let by_area = |left: &Label, right: &Label| {
            let left_area = left.rect.w * left.rect.h;
            let right_area = right.rect.w * right.rect.h;
            right_area.total_cmp(&left_area)
        };
        labels.sort_by(by_area);
        labels.truncate(MAX_LABELS);
        // The level being left gets what the new one leaves of the budget,
        // and goes first: it is painted under the new level.
        leaving_labels.sort_by(by_area);
        leaving_labels.truncate(MAX_LABELS - labels.len());
        leaving_labels.append(&mut labels);
        let labels = leaving_labels;

        Mosaic {
            tiles: decorations,
            labels,
            view,
            push: self.push_cue(),
        }
    }

    /// Whether the node at `crumbs` is marked, or inside a marked directory
    /// and so removed with it. The trail strikes such a crumb, as the
    /// mosaic strikes such a tile's name.
    pub fn goes_with_a_mark(&self, crumbs: &[usize]) -> bool {
        let style = self.path_style();
        self.path_at(crumbs).is_some_and(|path| {
            self.marks.contains(&path, style)
                || self.marks.ancestor(&path, style).is_some()
        })
    }

    /// Crumbs for an absolute path, if the tree still contains it.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "a marked path may have been removed from the tree already"
    )]
    pub fn crumbs_for_path(&self, path: &Path) -> Option<Vec<usize>> {
        // The path is relative to the scanned root, so the walk starts there,
        // not at the directory currently drawn.
        // Names are split by the scanned machine's rules, so a Unix host's
        // `a\b` stays one name on a Windows client.
        let style = self.path_style();
        let relative = match style {
            PathStyle::Native => style.relative(
                dunce::simplified(&self.root_path),
                dunce::simplified(path),
            ),
            PathStyle::Posix => style.relative(&self.root_path, path),
        }?;
        let tree = self.tree.clone()?;
        let mut node = tree.root();
        let mut crumbs = Vec::new();
        for name in relative {
            let (index, child) =
                node.children().iter().enumerate().find(|(_, child)| {
                    #[cfg(test)]
                    crate::marks::work::step();
                    child.name() == name
                })?;
            crumbs.push(index);
            node = child;
        }
        Some(crumbs)
    }

    /// Tiles for the current root and viewport size, computed once per change.
    pub fn layout(&mut self) -> Option<&[Tile]> {
        // A 17 px band at the default rem, scaled so zoom keeps the band's
        // relationship to the label inside it.
        self.layout_options.header = HEADER_REMS * self.rem;
        self.layout_options.header_inner = HEADER_INNER_REMS * self.rem;
        // A filter is about the directory it was typed in: above it, it
        // would hide everything beside that directory, so it lapses.
        if self
            .matches
            .as_ref()
            .is_some_and(|matches| !self.crumbs.starts_with(&matches.base))
        {
            self.clear_filter();
        }
        let area = self.treemap_size.get();
        let key = LayoutKey {
            crumbs: self.crumbs.clone(),
            width: area.width.as_f32().round(),
            height: area.height.as_f32().round(),
            options: self.layout_options.clone(),
            filter: self.filter_epoch,
        };
        if key.width < 1.0 || key.height < 1.0 {
            return None;
        }
        let stale = self.cache.as_ref().is_none_or(|cache| cache.key != key);
        if stale {
            let tree = self.tree.clone()?;
            let node = tree.root().resolve(&self.crumbs)?;
            let rect = Rect::new(0.0, 0.0, key.width, key.height);
            let filter = self.layout_filter();
            let tiles = layout_filtered(
                node,
                &key.crumbs,
                rect,
                self.options.metric,
                &key.options,
                filter,
            );
            self.cache = Some(LayoutCache { key, tiles });
        }
        self.cache.as_ref().map(|cache| cache.tiles.as_slice())
    }

    /// What the mosaic lays out instead of the whole tree: an applied
    /// search, which already keeps to the legend, or else the legend.
    pub fn layout_filter(&self) -> Option<&Matches> {
        if self.filter_applied {
            self.matches.as_deref()
        } else {
            self.legend_matches.as_deref()
        }
    }

    /// Base-space rect of the tile at `crumbs`, if it is currently drawn.
    #[cfg(test)]
    pub fn tile_rect(&mut self, crumbs: &[usize]) -> Option<Rect> {
        self.layout()?
            .iter()
            .find(|tile| tile.crumbs() == crumbs)
            .map(|tile| tile.rect)
    }

    /// The deepest tile under a viewport point.
    pub fn tile_at(&mut self, x: f32, y: f32) -> Option<Vec<usize>> {
        let (base_x, base_y) = self.view.unproject(x, y);
        let tiles = self.layout()?;
        hit(tiles, base_x, base_y).map(|tile| tile.crumbs().to_vec())
    }

    /// Whether the point is in a gutter: on an open directory, which has a
    /// name band, but on neither its band nor any of its children. No
    /// tile at all counts too, since only a gap is there.
    #[cfg(test)]
    pub fn in_gutter(&mut self, x: f32, y: f32) -> bool {
        self.hover_at(x, y).1
    }

    /// The tile under the point, as [`Self::tile_at`] finds it, and
    /// whether the point is in a gutter, as [`Self::in_gutter`] says, from
    /// one hit test.
    fn hover_at(&mut self, x: f32, y: f32) -> (Option<Vec<usize>>, bool) {
        let (base_x, base_y) = self.view.unproject(x, y);
        let Some(tiles) = self.layout() else {
            return (None, true);
        };
        match hit(tiles, base_x, base_y) {
            Some(tile) => (
                Some(tile.crumbs().to_vec()),
                tile.header
                    .is_some_and(|band| !band.contains(base_x, base_y)),
            ),
            None => (None, true),
        }
    }

    // ── view ────────────────────────────────────────────────────────────

    /// Magnify toward a point, as `=` and `-` do: no further than
    /// [`View::MAX_SCALE`], and never through a level.
    pub fn zoom_at(
        &mut self,
        x: f32,
        y: f32,
        factor: f32,
        cx: &mut Context<'_, Self>,
    ) {
        let area = self.treemap_size.get();
        self.wheel.reset();
        self.view = self
            .view
            .zoomed_at(x, y, factor, View::MAX_SCALE)
            .clamped(area);
        cx.notify();
    }

    /// Zoom by a wheel, trackpad or pinch gesture, `doublings` of travel
    /// toward `(x, y)` (positive in). See [`crate::wheel`].
    ///
    /// Zooming in stops where the deepest directory under the pointer
    /// exactly fits the viewport, so at the moment a push opens it its
    /// contents are already as large as they will be and entering makes them
    /// grow rather than shrink. With no directory there, nothing magnifies.
    pub fn wheel_zoom(
        &mut self,
        x: f32,
        y: f32,
        doublings: f32,
        phase: crate::wheel::Phase,
        cx: &mut Context<'_, Self>,
    ) {
        use crate::wheel::{Edge, Room};
        let area = self.treemap_size.get();
        let target = self.zoom_target(x, y);
        let body = target.as_ref().and_then(|crumbs| self.tile_body(crumbs));
        let scale = self.view.scale;
        let ceiling = body
            .map_or(View::MIN_SCALE, |rect| View::fit_scale(rect, area))
            .clamp(View::MIN_SCALE, View::MAX_SCALE)
            // Magnified past it by the keys: hold there, never snap back.
            .max(scale);
        let room = Room {
            zoom_in: (ceiling / scale).log2(),
            zoom_out: (scale / View::MIN_SCALE).log2(),
            can_open: target.is_some(),
            can_leave: !self.crumbs.is_empty(),
        };
        if self.push_target != target || self.push_level != self.crumbs {
            self.wheel.drop_push();
            self.push_target.clone_from(&target);
            self.push_level.clone_from(&self.crumbs);
        }
        let cue = self.wheel.cue();
        let now = cx.background_executor().now();
        let outcome = self.wheel.feed(doublings, phase, now, room);

        if outcome.zoom != 0.0 {
            self.view = self
                .view
                .zoomed_at(x, y, outcome.zoom.exp2(), ceiling)
                .clamped(area);
        }
        match outcome.cross {
            Some(Edge::In) => {
                if let Some(target) = target {
                    let from = body.map(|rect| self.view.project(rect));
                    self.enter(target, from, cx);
                }
            }
            Some(Edge::Out) => self.ascend(cx),
            None => {}
        }
        if self.wheel.cue().is_some() {
            self.expire_push_later(cx);
        }
        // A sideways swipe or a swallowed event changes nothing to draw.
        if outcome.zoom != 0.0
            || outcome.cross.is_some()
            || self.wheel.cue() != cue
        {
            cx.notify();
        }
    }

    /// Empty the push bar once the input pauses. Each event restarts the
    /// wait: dropping the previous task cancels it.
    fn expire_push_later(&mut self, cx: &Context<'_, Self>) {
        self.push_expiry = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(crate::wheel::GESTURE_GAP)
                .await;
            let _ = this.update(cx, |this, cx| {
                let now = cx.background_executor().now();
                if this.wheel.expire(now) {
                    cx.notify();
                }
            });
        }));
    }

    /// The directory a full push bar would open or go up to.
    fn push_destination(
        &self,
    ) -> Option<(crate::wheel::Edge, f32, Vec<usize>)> {
        use crate::wheel::Edge;
        let (edge, progress) = self.wheel.cue()?;
        if self.push_level != self.crumbs {
            return None;
        }
        let crumbs = match edge {
            Edge::In => self.push_target.clone()?,
            Edge::Out => self.parent_crumbs()?,
        };
        Some((edge, progress, crumbs))
    }

    /// The push bar's state, when one is showing.
    pub fn push_cue(&mut self) -> Option<PushCue> {
        use crate::wheel::Edge;
        let (edge, progress, crumbs) = self.push_destination()?;
        let ring = match edge {
            Edge::In => self.tile_body(&crumbs),
            Edge::Out => None,
        };
        Some(PushCue {
            edge,
            progress,
            ring,
        })
    }

    /// What the status bar says while a push is under way.
    pub fn push_hint(&self) -> Option<String> {
        use crate::wheel::Edge;
        let (edge, _, crumbs) = self.push_destination()?;
        let name = if crumbs.is_empty() {
            crumb_label(&self.root_path, self.path_style())
        } else {
            self.node_at(&crumbs)?.name().to_string()
        };
        Some(match edge {
            Edge::In => format!("scroll to open {name}"),
            Edge::Out => format!("scroll to go up to {name}"),
        })
    }

    pub fn reset_view(&mut self, cx: &mut Context<'_, Self>) {
        self.view = View::default();
        cx.notify();
    }

    /// Change how many levels are drawn, which is the other meaning of zoom in
    /// a treemap: seeing further in without changing what is on screen.
    pub fn adjust_depth(&mut self, step: i32, cx: &mut Context<'_, Self>) {
        let depth = (self.layout_options.max_depth.cast_signed() + step)
            .clamp(1, DEPTH_LIMIT.cast_signed()) as u32;
        self.layout_options.max_depth = depth;
        self.cache = None;
        cx.notify();
    }

    pub fn toggle_metric(&mut self, cx: &mut Context<'_, Self>) {
        // Children are ordered by the metric, so every crumb moves. Keep the
        // paths and find them again in the reordered tree.
        let directory = self.current_path();
        let selected = self.selected.as_deref().and_then(|c| self.path_at(c));
        self.options.metric = self.options.metric.toggled();
        if let Some(tree) = self.tree.take() {
            // The window is usually the tree's only owner, and then it is
            // reordered where it lies. A copy of 20 million nodes took 0.8
            // to 0.9 s and briefly held the whole tree twice, 3.2 GiB more
            // on such a scan, where reordering took 0.1 to 0.2 s. A find or
            // a widening walk still reading it gets its own copy, as before.
            // Either way it becomes a new `Arc`, so a removal preview bound
            // to the old order lapses as it did.
            let mut tree = Arc::try_unwrap(tree).unwrap_or_else(|shared| {
                let copy = (*shared).clone();
                // The other reader may let go first; then this is the last
                // reference, and it must not be freed on this thread.
                discard(Some(shared));
                copy
            });
            // Totals and sharing do not depend on the metric; only the order
            // of children does.
            disktree_core::tree::reorder(&mut tree, self.options.metric);
            self.tree = Some(Arc::new(tree));
            let metric = self.options.metric;
            let style = self.path_style();
            self.marks.refresh(
                &self.root_path,
                self.tree.as_ref().unwrap().root(),
                metric,
                style,
            );
            self.marks.discount(&self.removed, style);
        }
        self.crumbs = self.crumbs_for_path(&directory).unwrap_or_default();
        self.selected = selected.and_then(|path| self.crumbs_for_path(&path));
        self.forget_hover();
        self.crumb_menu = None;
        self.transition = None;
        self.refresh_insights();
        self.refresh_shares(cx);
        // Every crumb moved, so the legend's result points at other
        // children now; drop it rather than lay it out until the new one
        // comes back.
        self.legend_matches = None;
        self.refresh_legend(cx);
        self.clear_filter();
        self.cache = None;
        cx.notify();
    }

    /// The Size | Files | Age choice: what areas measure, and what colour
    /// says. Age keeps areas by size, since age has no area of its own.
    pub fn set_mode(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        let (metric, color) = match index {
            1 => (Metric::Files, ColorMode::Kind),
            2 => (Metric::Bytes, ColorMode::Age),
            _ => (Metric::Bytes, ColorMode::Kind),
        };
        self.color_mode = color;
        if self.options.metric != metric {
            self.toggle_metric(cx);
        }
        cx.notify();
    }

    /// The Size | Files | Age choice currently on.
    pub const fn mode_index(&self) -> usize {
        match (self.color_mode, self.options.metric) {
            (ColorMode::Age, _) => 2,
            (ColorMode::Kind, Metric::Files) => 1,
            (ColorMode::Kind, Metric::Bytes) => 0,
        }
    }

    // ── removal ─────────────────────────────────────────────────────────

    /// The review screen's commit: move to the trash at once, or ask first for
    /// a permanent deletion, which cannot be undone. `rescan` is Remove &
    /// rescan; without it the tree drops what went and stays.
    pub fn commit(&mut self, rescan: bool, cx: &mut Context<'_, Self>) {
        // A cleanup is checked, then decided, before anything else: until
        // then there is nothing to confirm.
        if self.removal_mode == RemovalMode::OwnerCleanup
            && self.remote.is_none()
        {
            if self.cleanup_ready().is_err() {
                self.prepare_cleanup(cx);
                return;
            }
            if let Err(reason) = self.cleanup_approved() {
                self.say(reason, Status::Warning, cx);
                cx.notify();
                return;
            }
        }
        let plan = self.plan();
        if self.remote.is_some() || plan.is_empty() {
            return;
        }
        if self.removal_mode != RemovalMode::OwnerCleanup
            && (!self.raw_removal_reviewed(&plan.targets, cx)
                || !self.review_scope_allows(&plan, cx))
        {
            return;
        }
        // Past the limit the second confirmation comes first, before the
        // permanent dialog asks about recoverability; `begin_removal`
        // checks it again on the way to the worker.
        if let Err(notice) = self.removal_limit(&plan, cx) {
            self.warn(notice, cx);
            return;
        }
        self.rescan_after_removal = rescan;
        match self.removal_mode {
            RemovalMode::Trash => self.begin_removal(cx),
            RemovalMode::Permanent | RemovalMode::OwnerCleanup => {
                self.confirm_plan = (self.removal_mode
                    == RemovalMode::Permanent)
                    .then_some(plan);
                self.confirm_open = true;
                self.path_open = false;
                self.focus_request = Some(FocusTarget::Dialog);
                cx.notify();
            }
        }
    }

    /// The alert dialog's `Delete`.
    pub fn confirm_delete(&mut self, cx: &mut Context<'_, Self>) {
        self.overlay_return = None;
        self.confirm_open = false;
        self.focus_request = Some(FocusTarget::Root);
        self.begin_removal(cx);
        self.confirm_plan = None;
    }

    /// The alert dialog's `Cancel`, or Escape.
    pub fn cancel_delete(&mut self, cx: &mut Context<'_, Self>) {
        self.confirm_plan = None;
        self.confirm_open = false;
        self.focus_request = Some(FocusTarget::Root);
        cx.notify();
    }

    /// A redraw can expose a new selection for another action, but a click
    /// or keypress cannot silently add a path to what was presented.
    fn review_scope_allows(
        &mut self,
        plan: &Plan,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let added = if let Some(confirmed) = &self.confirm_plan {
            plan.targets.iter().any(|target| {
                confirmed
                    .targets
                    .binary_search_by(|item| item.path.cmp(&target.path))
                    .is_err()
            })
        } else {
            self.screen == Screen::Review
                && self.review_paths.as_ref().is_some_and(|shown| {
                    plan.targets.iter().any(|target| {
                        shown.binary_search(&target.path).is_err()
                    })
                })
        };
        if added {
            self.warn(
                "The removal selection changed. Review it and confirm again."
                    .into(),
                cx,
            );
        }
        !added
    }

    /// Move focus if something asked for it. Called wherever a window is in
    /// hand: the key listener and the click listeners.
    pub fn apply_focus(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let navigation_visible = self.screen == Screen::Explore
            && !self.awaiting_root
            && self.tree.is_some();
        let list_visible = self.file_list && navigation_visible;
        // Both navigation views leave the focus tree during a rescan. Their
        // persistent parent must own Escape until navigation is available.
        if !navigation_visible && self.file_focus.is_focused(window) {
            self.restore_file_focus = true;
            window.focus(&self.focus, cx);
        }
        if self.screen != Screen::Explore {
            self.restore_file_focus = false;
        } else if navigation_visible
            && std::mem::take(&mut self.restore_file_focus)
            && self.focus.is_focused(window)
            && self.focus_request.is_none()
        {
            window.focus(&self.file_focus, cx);
        }
        match self.focus_request.take() {
            Some(FocusTarget::Root) => {
                let target = self.overlay_return.take().unwrap_or_else(|| {
                    if list_visible {
                        self.file_focus.clone()
                    } else {
                        self.focus.clone()
                    }
                });
                window.focus(&target, cx);
            }
            Some(FocusTarget::Dialog) => {
                if self.overlay_return.is_none() {
                    let focused = window.focused(cx);
                    // Opening a dialog closes `path_open`, which unmounts
                    // `path_input`; never record it as the return target.
                    let is_path_input =
                        self.path_input.as_ref().is_some_and(|input| {
                            focused.as_ref()
                                == Some(&gpui_kit::Focusable::focus_handle(
                                    input.read(cx),
                                    cx,
                                ))
                        });
                    if !is_path_input {
                        self.overlay_return = focused;
                    }
                }
                window.focus(&self.confirm_focus, cx);
            }
            None => {}
        }
    }

    /// Focus was on a control the last frame no longer draws: a menu row
    /// after its menu closed, "+N" once every chip fits, a toolbar button
    /// folded into ⋮, a chip that moved between the row and "+N". GPUI
    /// keeps focus on such a handle, where no key reaches but the root's,
    /// which ignores most of them, so the keyboard seemed dead until
    /// Escape. Focus goes where Escape would have sent it: the open
    /// dialog or app menu, else the page.
    fn refocus_lost(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.has_modal() || self.app_menu_open {
            window.focus(&self.confirm_focus, cx);
        } else {
            self.focus_request = Some(FocusTarget::Root);
            self.apply_focus(window, cx);
        }
        // Drawn during the frame that lost it, the new focus shows on
        // the next.
        cx.notify();
    }

    /// `ctrl =`, `ctrl -` and `ctrl 0`: interface zoom. Changes the window's
    /// `rem`, which every size in this app is expressed in, so hierarchy and
    /// spacing keep their proportions at every step.
    pub fn zoom_interface(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if crate::ui::zoom_interface(event, window, cx) {
            self.cache = None;
            true
        } else {
            false
        }
    }

    /// Start the person's removal of what is marked, held to the window's
    /// limit or to the shares Review confirmed past it.
    pub fn begin_removal(&mut self, cx: &mut Context<'_, Self>) {
        self.start_removal(None, cx);
    }

    /// Start an agent's confirmed removal, held to the agent limit
    /// whatever the window's limit and Review's confirmation say. A cache
    /// cleanup runs the agent's confirmed decisions, never the window's.
    pub(crate) fn begin_agent_removal(
        &mut self,
        confirmed: crate::agent_removal::ValidatedRemoval,
        cx: &mut Context<'_, Self>,
    ) {
        self.start_removal(Some(confirmed), cx);
    }

    fn start_removal(
        &mut self,
        confirmed: Option<crate::agent_removal::ValidatedRemoval>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.remote.is_some() {
            return;
        }
        let (by, agent_cleanup, scope, correlation) = match confirmed {
            Some(confirmed) => {
                let (cleanup, scope, selection) = confirmed.into_parts();
                (Remover::Agent, cleanup, Some(scope), Some(selection))
            }
            None => (Remover::Person, None, None, None),
        };
        let mut cleanup = if self.removal_mode == RemovalMode::OwnerCleanup {
            let approved = match by {
                Remover::Person => self.cleanup_approved().cloned(),
                Remover::Agent => agent_cleanup.ok_or_else(|| {
                    "Cache cleanup needs confirmed decisions".to_string()
                }),
            };
            match approved {
                Ok(approved) => Some(approved),
                Err(reason) => {
                    self.say(reason, Status::Warning, cx);
                    cx.notify();
                    return;
                }
            }
        } else {
            None
        };
        // Deleting files directly is its own intent: in the window it needs
        // its own tick in the confirmation, whatever else was confirmed.
        if by == Remover::Person
            && cleanup
                .as_ref()
                .is_some_and(|approved| approved.file_steps() > 0)
            && !self.cleanup_files_ticked()
        {
            self.say(
                "Tick \u{201c}Delete these files myself\u{201d} to delete files without their owner",
                Status::Warning,
                cx,
            );
            cx.notify();
            return;
        }
        let mut plan = cleanup.as_ref().map_or_else(
            || match by {
                Remover::Person => self.plan(),
                Remover::Agent => self.selection_plan(),
            },
            |approved| approved.plan.clone(),
        );
        if let Some(scope) = scope {
            if let Err(reason) = plan.bind_approval(scope) {
                self.say(reason, Status::Warning, cx);
                cx.notify();
                return;
            }
            if let Some(approved) = &mut cleanup {
                approved.plan = plan.clone();
            }
        }
        if plan.is_empty() {
            self.say("nothing is marked", Status::Warning, cx);
            cx.notify();
            return;
        }
        plan.owner_path.clone_from(&self.cleanup_path);
        let limit = match by {
            Remover::Person => self.removal_limit(&plan, cx),
            Remover::Agent => self.agent_removal_limit(&plan),
        };
        let limit = match limit {
            Ok(limit) => limit,
            Err(reason) => {
                self.say_until_closed(reason, Status::Warning, cx);
                cx.notify();
                return;
            }
        };
        if by == Remover::Person
            && cleanup.is_none()
            && !self.raw_removal_reviewed(&plan.targets, cx)
        {
            return;
        }
        if by == Remover::Person
            && cleanup.is_none()
            && !self.review_scope_allows(&plan, cx)
        {
            return;
        }
        // This window quits once the prompt is answered yes, and quitting
        // would stop a permanent delete halfway.
        if self.restarting {
            self.say(
                "not while restarting as administrator",
                Status::Warning,
                cx,
            );
            cx.notify();
            return;
        }
        // The window's decisions are consumed: a retry needs a new check
        // and new consent, even when a command fails.
        if by == Remover::Person && cleanup.is_some() {
            self.cleanup_review = None;
        }
        // Measured now rather than read from the ticker, which can be a
        // second old: the observed figure is only as good as its baseline.
        let before = raw_space_info(&self.root_path).ok().or(self.space);
        self.space_baseline = before.or(self.space_baseline);
        self.ledger.begin(self.scans_done);
        self.run_start = Some(crate::ledger::Start {
            mode: self.removal_mode,
            before: before.map(|space| space.available),
            started: std::time::SystemTime::now(),
        });
        self.raw_inspection = None;
        self.run_epoch += 1;
        let epoch = self.run_epoch;
        self.run_list =
            crate::run_list::RunList::new(self.run_items(&plan.targets));
        self.track_agent_removal(correlation);
        self.run_scroll = gpui_kit::UniformListScrollHandle::new();
        self.run_free_before = before.map(|space| space.available);
        self.run_checked = false;
        self.cleanup_results.clear();
        self.cleanup_actions =
            cleanup.as_ref().map_or_else(Vec::new, |approved| {
                (0..approved.steps.len())
                    .map(|index| approved.action(index))
                    .collect()
            });
        self.stop_requested = false;
        self.read_only_prompt = None;
        // A confirmation is for this removal only: the next one past the
        // limit asks again, even for the same share and mode.
        self.over_phrase = None;
        self.over_ticked = None;
        self.screen = Screen::Running;
        // Only an interactive person-initiated removal may ask to restore
        // permissions on owned read-only directories; an MCP agent removal
        // stops at the first read-only directory without escalating.
        let read_only = if by == Remover::Person {
            ReadOnlyPolicy::Ask
        } else {
            ReadOnlyPolicy::Stop
        };
        self.run = Some(if let Some(approved) = cleanup {
            disktree_core::removal::spawn_cleanup_with_policy(
                approved, limit, read_only,
            )
        } else {
            disktree_core::removal::spawn_limited_with_policy(
                plan,
                self.removal_mode,
                limit,
                read_only,
            )
        });
        Self::poll_removal(epoch, cx);
        cx.notify();
    }

    fn poll_removal(epoch: u64, cx: &Context<'_, Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| this.poll_removal_once(epoch, cx))
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// Drain the removal channel once. Returns whether the run should keep
    /// being polled. Driven by the poll task above, and by the tests, which
    /// cannot wait on the test clock while a real worker thread runs.
    pub(crate) fn poll_removal_once(
        &mut self,
        epoch: u64,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if epoch != self.run_epoch {
            return false;
        }
        if self.run.is_none() {
            return false;
        }
        let mut finished = false;
        // Only a report, the end, or a change in following redraws: the
        // tick itself changes nothing on screen.
        let mut changed = self.update_follow();
        let Some(run) = &self.run else {
            return false;
        };
        while let Some(event) = run.poll() {
            changed = true;
            match event {
                RemovalEvent::Cleanup(report) => {
                    self.cleanup_results.push(report);
                }
                // The list was built from the plan, so it already holds
                // the total the worker announces.
                RemovalEvent::Start { .. } => self.run_checked = true,
                RemovalEvent::Progress { entries } => {
                    self.run_list.note_progress(entries);
                }
                // Stop was pressed as the worker reached it: that answers
                // the question, and the worker already has the answer.
                RemovalEvent::ReadOnlyDir { .. } if self.stop_requested => {}
                RemovalEvent::ReadOnlyDir { target, path } => {
                    // It opens by itself, over whatever is open. Those
                    // share its focus handle, so they close first.
                    self.show_help = false;
                    self.app_menu_open = false;
                    self.confirm_scroll.set_offset(gpui_kit::Point::default());
                    self.read_only_prompt =
                        Some(ReadOnlyPrompt { target, path });
                    self.focus_request = Some(FocusTarget::Dialog);
                }
                RemovalEvent::Item { path, outcome, .. } => {
                    if self.read_only_prompt.take().is_some() {
                        self.focus_request = Some(FocusTarget::Root);
                    }
                    if self.run_list.settle(&path, &outcome).is_some() {
                        self.scroll_to_focus();
                    }
                }
                RemovalEvent::Done {
                    removed,
                    bytes,
                    failed,
                } => {
                    // Counts only: the paths removed are the user's.
                    log::info!(
                        target: "pwrdisk::removal",
                        "removal finished: {removed} removed, {bytes} bytes, \
                         {failed} failed"
                    );
                    // The worker's own tally, kept only to check the list:
                    // a report the list could not place would show here.
                    let totals = self.run_list.totals();
                    if (
                        totals.removed as u64,
                        totals.reported_done,
                        totals.failed_all(),
                    ) != (removed, bytes, failed)
                    {
                        log::warn!(
                            target: "pwrdisk::removal",
                            "the run's list counts {} removed, {} bytes, \
                             {} failed; the worker counted otherwise",
                            totals.removed,
                            totals.reported_done,
                            totals.failed_all()
                        );
                    }
                    finished = true;
                }
            }
        }
        if finished {
            self.run = None;
            self.read_only_prompt = None;
            let removed = self.record_cohort();
            self.record_removal();
            self.marks.clear();
            self.unmarked = None;
            self.screen = Screen::Done;
            // A finished removal can change raw free blocks and purgeable
            // storage at once; drop the cached estimate so Done asks the OS
            // afresh instead of waiting out the 60-second ticker budget.
            invalidate_display_space_cache(&self.root_path);
            // What went stays drawn, as removed, until a scan: a rescan
            // of a whole disk takes minutes and is asked for, never implied.
            if !removed.is_empty()
                || self.removal_mode == RemovalMode::OwnerCleanup
            {
                self.invalidate_cached_snapshot();
            }
            if self.removal_mode == RemovalMode::OwnerCleanup {
                // Owner success does not mean the cache directory vanished.
                // Partial failure can change it too. A fresh tree is required.
                self.rescan_after_removal = true;
            } else {
                self.note_removed(removed);
            }
            if std::mem::take(&mut self.rescan_after_removal) {
                self.start_scan(cx);
            } else {
                self.refresh_space_in_background(self.scan_epoch, cx);
            }
        }
        self.update_agent_removal(finished);
        if changed {
            cx.notify();
        }
        !finished
    }

    /// Whether a scroll by hand paused following, or one back to the item
    /// in hand resumed it: following goes on while that row is in view,
    /// as the live log does near its end.
    /// Returns whether following changed.
    pub fn update_follow(&mut self) -> bool {
        let was = self.run_list.follow;
        let place = crate::run_view::focus_place(self);
        if std::mem::take(&mut self.run_list.scrolled_by_hand) {
            if let Some(place) = place {
                self.run_list.follow = place == std::cmp::Ordering::Equal;
            }
        } else if place == Some(std::cmp::Ordering::Equal) {
            self.run_list.follow = true;
        }
        self.run_list.follow != was
    }

    /// The pill's click: follow the item in hand again, from here. A wheel
    /// turn not yet read by a poll is part of what the click answers.
    pub fn follow_removal(&mut self) {
        self.run_list.follow = true;
        self.run_list.scrolled_by_hand = false;
        self.scroll_to_focus();
    }

    /// Bring the item in hand into view, while following.
    pub fn scroll_to_focus(&self) {
        if self.run_list.follow
            && let Some(focus) = self.run_list.focus()
        {
            // The least movement that shows it, as the log scrolls.
            self.run_scroll
                .scroll_to_item(focus, gpui_kit::ScrollStrategy::Nearest);
        }
    }

    /// What the scan made of each path, for Review's rows: its kind and
    /// why it can be had back, default where the tree does not have it.
    pub fn kinds_of<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> Vec<(
        disktree_core::classify::Category,
        Option<disktree_core::classify::Reclaim>,
    )> {
        let Some(tree) = &self.tree else {
            return paths.into_iter().map(|_| Default::default()).collect();
        };
        let mut cached = self.kinds.borrow_mut();
        if !cached.tree.ptr_eq(&Arc::downgrade(tree))
            || cached.root != self.root_path
        {
            *cached = KindCache {
                tree: Arc::downgrade(tree),
                root: self.root_path.clone(),
                kinds: rustc_hash::FxHashMap::default(),
            };
        }
        // Built only on a miss: a page already seen costs a hash lookup
        // per row.
        let mut resolver = None;
        paths
            .into_iter()
            .map(|path| {
                if let Some(kind) = cached.kinds.get(path) {
                    return *kind;
                }
                let resolver = resolver.get_or_insert_with(|| {
                    crate::marks::Resolver::new(
                        &self.root_path,
                        tree.root(),
                        self.path_style(),
                    )
                });
                let kind = resolver
                    .resolve(path)
                    .map_or_else(Default::default, |(_, node)| {
                        (node.category, node.reclaim)
                    });
                cached.kinds.insert(path.to_path_buf(), kind);
                kind
            })
            .collect()
    }

    /// Add the run that just finished to the ledger. Returns what it
    /// removed.
    fn record_cohort(&mut self) -> Vec<disktree_core::removal::Target> {
        let Some(start) = self.run_start.take() else {
            return Vec::new();
        };
        let removed: Vec<_> = self.run_list.removed().cloned().collect();
        let private = if start.mode == RemovalMode::OwnerCleanup {
            None
        } else {
            self.private_estimate(&removed)
        };
        let totals = self.run_list.totals();
        self.ledger.push(crate::ledger::Cohort {
            mode: start.mode,
            removed: totals.removed as u64,
            failed: totals.failed_all(),
            reported: totals.reported_done,
            private,
            before: start.before,
            after: raw_space_info(&self.root_path)
                .ok()
                .map(|space| space.available),
            started: start.started,
            finished: std::time::SystemTime::now(),
        });
        removed
    }

    /// Keep what a removal took, so the tree shows it as gone and it is
    /// never marked again before a scan.
    pub(crate) fn note_removed(
        &mut self,
        removed: Vec<disktree_core::removal::Target>,
    ) {
        let style = self.path_style();
        for mut target in removed {
            if self.was_removed(&target.path) {
                continue;
            }
            // The run reports only what remained. Preserve the scan's full
            // size before absorbing records of earlier removals inside it.
            target.bytes = target
                .bytes
                .saturating_add(self.removed.below(&target.path, style));
            let path = target.path.clone();
            self.removed.toggle(target, style);
            self.removed.absorb(&path, style);
        }
        // Existing candidates may already be discounted by earlier removals.
        // Rebuild from the scan before applying the cumulative ledger once.
        self.refresh_insights();
    }

    /// Whether `path` was removed since the scan, itself or with a
    /// directory holding it.
    pub fn was_removed(&self, path: &Path) -> bool {
        let style = self.path_style();
        self.removed.contains(path, style)
            || self.removed.ancestor(path, style).is_some()
    }

    /// Whether the scan can say what is private: not in an apparent-size
    /// scan, nor on macOS without clone metadata.
    const fn private_known(&self) -> bool {
        !(self.options.apparent_size
            || (cfg!(target_os = "macos") && !self.options.apfs_clone_metadata))
    }

    /// The run's list as it starts: each target with what the scan says it
    /// is and what it holds alone. A target the tree no longer has keeps
    /// its marked size and no kind.
    fn run_items(
        &self,
        targets: &[disktree_core::removal::Target],
    ) -> Vec<crate::run_list::Item> {
        let private_known = self.private_known()
            && self.removal_mode != RemovalMode::OwnerCleanup;
        let mut resolver = self.tree.as_ref().map(|tree| {
            crate::marks::Resolver::new(
                &self.root_path,
                tree.root(),
                self.path_style(),
            )
        });
        targets
            .iter()
            .map(|target| {
                let node = resolver
                    .as_mut()
                    .and_then(|resolver| resolver.resolve(&target.path))
                    .map(|(_, node)| node);
                crate::run_list::Item {
                    target: target.clone(),
                    category: node.map_or_default(|node| node.category),
                    reclaim: node.and_then(|node| node.reclaim),
                    // As `private_estimate` reads one node, and never more
                    // than was reported for it.
                    private: node.filter(|_| private_known).map(|node| {
                        node.sharing()
                            .estimate
                            .map_or(node.bytes, |estimate| estimate.lower)
                            .min(target.bytes)
                    }),
                    entries: node.map(|node| node.files + u64::from(node.dirs)),
                    partial: 0,
                    status: crate::run_list::Status::Waiting,
                }
            })
            .collect()
    }

    /// What the scan saw as only these targets', estimated as review does,
    /// from the tree they were removed from. Unknown where review's is.
    fn private_estimate(
        &self,
        targets: &[disktree_core::removal::Target],
    ) -> Option<u64> {
        if !self.private_known() {
            return None;
        }
        let tree = self.tree.as_ref()?;
        let mut resolver = crate::marks::Resolver::new(
            &self.root_path,
            tree.root(),
            PathStyle::Native,
        );
        let nodes: Vec<_> = targets
            .iter()
            .filter_map(|target| {
                resolver.resolve(&target.path).map(|(_, node)| node)
            })
            .collect();
        let estimate = match nodes.as_slice() {
            [] => 0,
            [node] => node
                .sharing()
                .estimate
                .map_or(node.bytes, |estimate| estimate.lower),
            _ => disktree_core::sharing::estimate(nodes).lower,
        };
        // The scan's figures still hold what an earlier removal took from
        // inside these targets; their reported bytes already leave it out,
        // and nothing private can exceed what is reported.
        let reported = targets.iter().map(|target| target.bytes).sum();
        Some(estimate.min(reported))
    }

    /// Descend to a path found by the search field.
    /// Recompute what the find text matches in the directory on screen.
    ///
    /// Off the UI thread: a whole disk is millions of names, a few hundred
    /// milliseconds to search, and typing must not wait for it. Each
    /// keystroke supersedes the search before it.
    pub fn refresh_matches(&mut self, cx: &Context<'_, Self>) {
        self.find_epoch += 1;
        let epoch = self.find_epoch;
        let needle = self.find.clone();
        let Some(tree) =
            self.tree.clone().filter(|_| !needle.trim().is_empty())
        else {
            self.matches = None;
            self.filter_applied = false;
            self.finding = false;
            self.filter_epoch += 1;
            return;
        };
        self.finding = true;
        let base = self.crumbs.clone();
        let rule = self.legend_rule();
        let task = cx.background_executor().spawn(async move {
            tree.root().resolve(&base).and_then(|node| {
                filter_with(node, &base, &needle, rule.as_ref())
            })
        });
        cx.spawn(async move |this, cx| {
            let found = task.await;
            let _ = this.update(cx, |this, cx| {
                if epoch != this.find_epoch {
                    return;
                }
                this.finding = false;
                this.matches = found.map(Arc::new);
                this.filter_epoch += 1;
                if std::mem::take(&mut this.apply_pending) {
                    this.apply_filter(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Enter in the find field: lay out only the matches, with the largest
    /// selected so Space marks it.
    pub fn apply_filter(&mut self, cx: &mut Context<'_, Self>) {
        self.find_open = false;
        if self.finding {
            self.apply_pending = true;
            return;
        }
        let Some(matches) = self.matches.clone() else {
            return;
        };
        if matches.count == 0 {
            self.say(
                format!("nothing here matches {}", matches.needle),
                Status::Warning,
                cx,
            );
            cx.notify();
            return;
        }
        self.filter_applied = true;
        self.filter_epoch += 1;
        self.view = View::IDENTITY;
        self.transition = None;
        self.forget_hover();
        self.pointer_active = false;
        let tree = self.tree.clone();
        self.selected = matches
            .keep
            .iter()
            .filter(|(_, keep)| **keep == Keep::Whole)
            .filter_map(|(crumbs, _)| {
                let node = tree.as_deref()?.root().resolve(crumbs)?;
                Some((node.bytes, crumbs))
            })
            .max_by_key(|(bytes, _)| *bytes)
            .map(|(_, crumbs)| crumbs.clone());
        self.clear_notice(cx);
        cx.notify();
    }

    /// Drop the find text and the filter with it.
    pub fn clear_filter(&mut self) {
        self.find_epoch += 1;
        self.finding = false;
        self.apply_pending = false;
        self.find.clear();
        self.find_open = false;
        self.matches = None;
        self.filter_applied = false;
        self.filter_epoch += 1;
    }

    // ── the path field ──────────────────────────────────────────────────

    /// Click the empty part beside the trail, or `ctrl l` / `⌘L`: the trail
    /// becomes a text field holding the path on screen, selected. Copy it from
    /// there, or type or paste another over it and press Enter to go there, as
    /// a file manager's address bar does.
    pub fn open_path_bar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.can_start_over() || self.awaiting_root || self.app_menu_open {
            return;
        }
        let input = if let Some(input) = self.path_input.clone() {
            input
        } else {
            let input = cx.new(|cx| InputState::new(window, cx));
            cx.subscribe_in(&input, window, Self::on_path_event)
                .detach();
            self.path_input = Some(input.clone());
            input
        };
        let current = self.current_path();
        let shown = if self.remote.is_none() {
            dunce::simplified(&current).display().to_string()
        } else {
            current.display().to_string()
        };
        input.update(cx, |state, cx| {
            state.set_value(shown, window, cx);
            state.select_all(window, cx);
            state.focus(window, cx);
        });
        // Cancel any pending focus return so the next frame's `apply_focus`
        // does not steal focus back from `path_input` and blur it closed.
        self.focus_request = None;
        self.path_open = true;
        self.find_open = false;
        self.crumb_menu = None;
        self.power_menu = None;
        self.sizes_menu = None;
        self.more_menu = None;
        self.mark_menu = None;
        self.legend_menu_open = false;
        self.export_menu_open = false;
        cx.notify();
    }

    /// Put the trail back and return the keyboard to the treemap or file list.
    pub fn close_path_bar(&mut self, cx: &mut Context<'_, Self>) {
        self.path_open = false;
        self.focus_request = Some(FocusTarget::Root);
        cx.notify();
    }

    fn on_path_event(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            InputEvent::PressEnter { .. } if self.path_open => {
                let typed = input.read(cx).value().to_string();
                // A path that cannot be used leaves the field open, with
                // the reason in a notice, so it can be corrected in place.
                if self.go_to_path(&typed, cx) {
                    self.close_path_bar(cx);
                    self.apply_focus(window, cx);
                }
            }
            // The keyboard went elsewhere, to a click on the mosaic say:
            // the field has nothing left to do.
            InputEvent::Blur if self.path_open => {
                self.path_open = false;
                cx.notify();
            }
            _ => {}
        }
    }

    /// Go to a path that was typed or pasted. Inside the scanned tree that
    /// is a step within it; above the root it widens the scan, reusing what
    /// is measured; anywhere else it is scanned from scratch. A file names
    /// the directory it is in. Returns whether there was somewhere to go.
    pub fn go_to_path(
        &mut self,
        typed: &str,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.can_start_over() || self.awaiting_root {
            return false;
        }
        // "Copy as path" in File Explorer wraps the path in quotes.
        let typed = strip_typed_path_quotes(typed);
        let (directory, within) = match self.resolve_typed_directory(typed) {
            Ok(resolved) => resolved,
            Err(why) => {
                self.say(why, Status::Warning, cx);
                cx.notify();
                return false;
            }
        };
        self.clear_notice(cx);
        let root_for_match = if self.remote.is_none() {
            dunce::simplified(&self.root_path)
        } else {
            self.root_path.as_path()
        };
        match resolve_path_target(
            self.path_style(),
            root_for_match,
            directory,
            within,
        ) {
            PathTarget::Within(crumbs) => self.go_to(crumbs, cx),
            PathTarget::Widen(directory) => self.widen_to(directory, cx),
            PathTarget::SwitchRoot(directory) => {
                // Elsewhere, or inside the root but not in the tree: hidden
                // while hidden entries are skipped, or made since the scan.
                if self.remote.is_none() {
                    self.remember_root(&directory, cx);
                }
                self.set_root(directory, cx);
            }
        }
        true
    }

    fn within_crumbs(&self, path: &Path) -> Option<Vec<usize>> {
        self.crumbs_for_path(path).map(|mut crumbs| {
            // Remote and snapshot paths are checked against the tree without
            // probing local disk, so a file crumb steps to its parent.
            if self.node_at(&crumbs).is_some_and(|node| !node.is_dir()) {
                crumbs.pop();
            }
            crumbs
        })
    }

    /// The directory a typed path names (and its in-tree crumbs when already
    /// present), or why it names none.
    fn resolve_typed_directory(
        &self,
        typed: &str,
    ) -> Result<(PathBuf, Option<Vec<usize>>), String> {
        let windows_local = self.remote.is_none() && cfg!(windows);
        let not_full = || not_full_path_message(typed, windows_local);
        if self.remote.is_some() {
            // Another machine's path is never looked up here, where the
            // same path may be something else; the tree, or the scan over
            // SSH, says whether it is there.
            let directory =
                normalize_remote_path(typed).ok_or_else(not_full)?;
            let within = self.within_crumbs(&directory);
            return Ok((directory, within));
        }
        let home = self.home.clone().or_else(std::env::home_dir);
        let parsed = typed_path_with(typed, home.as_deref(), cfg!(windows));
        if self.snapshot_origin.is_some() {
            // Resolve inside an opened snapshot before touching local disk so
            // symlink-rooted snapshots, deleted paths, or local disk mutations
            // stay inside the snapshot in a single tree pass.
            let candidate = match self.path_style() {
                PathStyle::Posix => normalize_remote_path(typed),
                PathStyle::Native => parsed
                    .as_deref()
                    .map(normalize_lexical_native)
                    .or_else(|| normalize_remote_path(typed))
                    .or_else(|| Some(PathBuf::from(typed))),
            };
            if let Some(candidate) = candidate
                && let Some(within) = self.within_crumbs(&candidate)
            {
                return Ok((candidate, Some(within)));
            }
        }
        let Some(path) = parsed else {
            return Err(not_full());
        };
        // Canonical, like a root from the command line, so the tree's own
        // paths and this one can be compared.
        let Ok(real) = dunce::canonicalize(&path) else {
            return Err(format!("{} cannot be read", path.display()));
        };
        let directory = if real.is_dir() {
            real
        } else {
            real.parent()
                .map_or_else(|| real.clone(), Path::to_path_buf)
        };
        let within = self.within_crumbs(&directory);
        Ok((directory, within))
    }

    /// The key that needs the window: `ctrl l` / `⌘L` for the path field.
    /// Only where Explore has the keyboard, so it does not fire under a
    /// dialog, a menu, the filter, or before a root has been chosen.
    pub fn on_window_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let quiet = self.can_start_over()
            && !self.awaiting_root
            && !self.path_open
            && !self.find_open
            && !self.app_menu_open
            && self.crumb_menu.is_none()
            && self.power_menu.is_none()
            && self.sizes_menu.is_none()
            && self.more_menu.is_none()
            && self.mark_menu.is_none()
            && !self.legend_menu_open
            && !self.export_menu_open;
        if !quiet {
            return false;
        }
        let modifiers = &event.keystroke.modifiers;
        let chord = modifiers.control || modifiers.platform;
        // The address bar's key in browsers and file managers.
        if event.keystroke.key == "l"
            && chord
            && !modifiers.shift
            && !modifiers.alt
        {
            self.open_path_bar(window, cx);
            return true;
        }
        false
    }

    // ── input ───────────────────────────────────────────────────────────

    /// Handle a key press.
    pub fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<'_, Self>,
    ) {
        self.dispatch_key(event, cx);
    }

    /// Whether a menu command may replace the tree: where `r` would, not
    /// behind the confirmation, and not under the review list or a removal
    /// that is still running.
    pub fn can_start_over(&self) -> bool {
        self.screen == Screen::Explore
            && !self.confirm_open
            && !self.volumes_open
            && !self.show_help
    }

    pub const fn has_modal(&self) -> bool {
        self.confirm_open
            || self.volumes_open
            || self.show_help
            || self.read_only_prompt.is_some()
    }

    /// The popover Tab and Shift-Tab keep focus inside, if any.
    ///
    /// GPUI paints a popover (`deferred`) after the rest of the window,
    /// so its stops come last in the window's tab order and Tab from its
    /// last stop walks into the page under it. One rule covers every
    /// popover: the top open one that is modal, or that holds focus.
    /// A modal one pulls focus in from wherever it is; any other keeps
    /// Tab only once focus is inside it, so an open menu does not trap a
    /// keyboard that is working elsewhere.
    ///
    /// The list is derived from what is open, not a stack kept beside
    /// it: popovers open and close from many places, and a stack would
    /// go stale the first time one of them forgot it.
    pub fn tab_scope(
        &self,
        window: &Window,
        cx: &gpui_kit::App,
    ) -> Option<FocusHandle> {
        // Top first. The dialogs and the app menu share `confirm_focus`,
        // and either one is drawn over the menus below it.
        let popovers = [
            (
                self.has_modal() || self.app_menu_open,
                true,
                &self.confirm_focus,
            ),
            (self.mark_menu.is_some(), false, &self.mark_menu_focus),
            (self.legend_menu_open, false, &self.legend_menu_focus),
        ];
        popovers
            .into_iter()
            .find(|(open, modal, focus)| {
                *open && (*modal || focus.contains_focused(window, cx))
            })
            .map(|(_, _, focus)| focus.clone())
    }

    pub fn open_help(&mut self, cx: &mut Context<'_, Self>) {
        if !self.has_modal() {
            // A modal must not leave another keyboard owner behind it.
            self.crumb_menu = None;
            self.path_open = false;
            self.power_menu = None;
            self.sizes_menu = None;
            self.more_menu = None;
            self.app_menu_open = false;
            self.export_menu_open = false;
            self.show_help = true;
            self.focus_request = Some(FocusTarget::Dialog);
            cx.notify();
        }
    }

    pub fn close_help(&mut self, cx: &mut Context<'_, Self>) {
        self.show_help = false;
        self.focus_request = Some(FocusTarget::Root);
        cx.notify();
    }

    pub fn toggle_app_menu(&mut self, cx: &mut Context<'_, Self>) {
        if self.has_modal() {
            return;
        }
        self.app_menu_open = !self.app_menu_open;
        if self.app_menu_open {
            self.path_open = false;
        }
        self.app_menu_index = 0;
        self.focus_request = Some(if self.app_menu_open {
            FocusTarget::Dialog
        } else {
            FocusTarget::Root
        });
        cx.notify();
    }

    /// Ask for a directory and scan it: an app opened from the Dock has no
    /// command line to name one.
    pub fn open_folder(&self, cx: &Context<'_, Self>) {
        if self.remote.is_some() {
            return;
        }
        let chosen = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Scan".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            // Canonical, like a root from the command line, so a later
            // widening or typed path recognises this tree without a Windows
            // verbatim `\\?\` prefix mismatch.
            let path = dunce::canonicalize(&path).unwrap_or(path);
            // The panel does not block the window: the review list or a
            // removal may have started while it was open.
            let _ = this.update(cx, |this, cx| {
                if this.can_start_over() {
                    this.remember_root(&path, cx);
                    this.set_root(path, cx);
                }
            });
        })
        .detach();
    }

    /// Save marked paths, one per line, without widening to owner scopes.
    pub fn save_delete_list(&mut self, cx: &mut Context<'_, Self>) {
        self.save_export(false, cx);
    }

    pub fn save_delete_script(&mut self, cx: &mut Context<'_, Self>) {
        self.save_export(true, cx);
    }

    fn save_export(&mut self, script: bool, cx: &mut Context<'_, Self>) {
        let (list, count) = match self.export_text(script) {
            Ok(export) => export,
            Err(reason) => {
                self.say(reason, Status::Warning, cx);
                cx.notify();
                return;
            }
        };
        let directory =
            std::env::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let filename = if script {
            "pwrdisk-delete.sh"
        } else {
            "pwrdisk-delete-list.txt"
        };
        let chosen = cx.prompt_for_new_path(&directory, Some(filename));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else {
                return;
            };
            let (message, status) = match std::fs::write(&path, list) {
                Ok(()) => (
                    format!(
                        "saved {count} {} to {}",
                        if count == 1 { "path" } else { "paths" },
                        path.display()
                    ),
                    Status::Success,
                ),
                Err(error) => (
                    format!("could not save {}: {error}", path.display()),
                    Status::Error,
                ),
            };
            let _ = this.update(cx, |this, cx| {
                this.say(message, status, cx);
            });
        })
        .detach();
    }

    /// Both save and copy use this boundary before opening a prompt or
    /// changing the clipboard. A raw script cannot stand in for an owner.
    pub(crate) fn export_text(
        &self,
        script: bool,
    ) -> Result<(String, usize), String> {
        let plan = self.selection_plan();
        if plan.is_empty() {
            return Err("nothing selected for export".into());
        }
        if !script {
            return Ok((
                disktree_core::export::delete_list(&plan.targets),
                plan.targets.len(),
            ));
        }
        // Review's inspection asked the owners. Before it finishes, only
        // the cheap hint is known, and a script waits on the safe side.
        let holds_cache = || {
            self.raw_inspection_found_cache(&plan.targets)
                .unwrap_or_else(|| {
                    plan.targets.iter().any(|target| {
                        disktree_core::cleanup::inspection_reason(&target.path)
                            .is_some()
                    })
                })
        };
        if self.removal_mode == RemovalMode::OwnerCleanup
            || (self.remote.is_none() && holds_cache())
        {
            return Err("Cache selections require owner cleanup or inspection; a raw deletion script cannot replace owner cleanup".into());
        }
        let identity = if self.remote.is_some() {
            self.remote_identity.clone()
        } else {
            disktree_core::identity::HostIdentity::current()
        };
        let text = disktree_core::export::delete_script_for(
            &plan.targets,
            &self.root_path,
            self.remote.as_deref(),
            identity.as_ref(),
        );
        Ok((text, plan.targets.len()))
    }

    pub fn copy_delete_script(&mut self, cx: &mut Context<'_, Self>) {
        match self.export_text(true) {
            Ok((script, _)) => {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                    script,
                ));
                self.say(
                    "copied delete script; previews by default, checks host before deletion",
                    Status::Success,
                    cx,
                );
            }
            Err(reason) => self.say(reason, Status::Warning, cx),
        }
        cx.notify();
    }

    /// Copy instructions for a coding agent to free the space by removing
    /// the marked paths, after checking each path.
    pub fn copy_agent_prompt(&mut self, cx: &mut Context<'_, Self>) {
        let plan = self.selection_plan();
        if plan.is_empty() {
            self.say("nothing to copy", Status::Warning, cx);
            cx.notify();
            return;
        }
        let mut prompt = if self.remote.is_some() {
            disktree_core::export::agent_prompt_for(
                &plan.targets,
                &self.root_path,
                self.space,
                &self.remote_platform,
                self.remote_identity.as_ref(),
            )
        } else {
            disktree_core::export::agent_prompt(
                &plan.targets,
                &self.root_path,
                self.space,
            )
        };
        if let Some(host) = &self.remote {
            prompt = format!(
                "The scan is from remote SSH host {host} ({}), NOT this \
                 computer. All paths below belong to that server. Connect \
                 via SSH; verify the host and paths before acting. \
                 Free space is a snapshot, not live.\n\n{prompt}",
                self.remote_platform
            );
        }
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(prompt));
        let count = plan.targets.len();
        self.say(
            format!(
                "copied a prompt for your agent: {count} {}, {}",
                if count == 1 { "path" } else { "paths" },
                disktree_core::size::human_bytes(plan.bytes())
            ),
            Status::Success,
            cx,
        );
        cx.notify();
    }

    /// Show the tile a key acts on in Finder (or the file manager), selected.
    pub fn reveal_target(&mut self, cx: &mut Context<'_, Self>) {
        if self.remote.is_some() {
            return;
        }
        let crumbs =
            self.action_target().unwrap_or_else(|| self.crumbs.clone());
        let Some(path) = self.path_at(&crumbs) else {
            return;
        };
        // GPUI's reveal cannot report failure, so check what it can't.
        if std::fs::symlink_metadata(&path).is_err() {
            self.say(
                format!("{} is no longer on disk", self.display_path(&path)),
                Status::Warning,
                cx,
            );
            cx.notify();
            return;
        }
        cx.reveal_path(&path);
    }

    /// Every binding, in reading order of the hint bar, so the keys and the
    /// documented list cannot drift apart.
    fn dispatch_key(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<'_, Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let control = event.keystroke.modifiers.control;
        let shift = event.keystroke.modifiers.shift;
        let alt = event.keystroke.modifiers.alt;

        // The alert dialog owns Enter and Escape while it is open; a key that
        // bubbles up to here must not also act on the screen behind it.
        if self.confirm_open || self.read_only_prompt.is_some() {
            return;
        }

        // So does the path field: what is typed there is text, not
        // commands. Escape arrives here once the field has no use for it.
        if self.path_open {
            if key == "escape" {
                self.close_path_bar(cx);
            }
            return;
        }

        // The volume picker owns its keys while open: arrows move, Enter
        // picks, Escape closes, and nothing behind it acts.
        if self.volumes_open {
            match key {
                "escape" => self.close_volumes(cx),
                "enter" => self.choose_volume(cx),
                "up" | "k" if !control => {
                    self.move_volume_highlight(-1, cx);
                }
                "down" | "j" if !control => {
                    self.move_volume_highlight(1, cx);
                }
                _ => {}
            }
            return;
        }

        // ⌘ chords belong to the menu bar (⌘Q, ⌘W, ⌘R) or to the system.
        // Read as plain letters they would act twice or by surprise: ⌘D
        // would re-scan with apparent sizes, ⌘H would hide *and* toggle.
        // Zoom (⌘= ⌘- ⌘0) is handled before this, with a window in hand.
        if event.keystroke.modifiers.platform {
            return;
        }

        // The Mark menu closes before Escape does anything else.
        if self.mark_menu.is_some() && key == "escape" {
            self.mark_menu = None;
            cx.notify();
            return;
        }
        // The legend's "+N" menu closes before Escape clears the legend.
        if self.legend_menu_open
            && key == "escape"
            && self.screen == Screen::Explore
        {
            self.legend_menu_open = false;
            cx.notify();
            return;
        }
        if self.crumb_menu.is_some() && self.on_menu_key(key, cx) {
            return;
        }
        if self.power_menu.is_some() && self.on_power_key(key, cx) {
            return;
        }
        if self.sizes_menu.is_some() && self.on_sizes_key(key, cx) {
            return;
        }
        if self.more_menu.is_some() && self.on_more_key(key, cx) {
            return;
        }

        if self.app_menu_open {
            if key == "escape" {
                self.app_menu_open = false;
                self.focus_request = Some(FocusTarget::Root);
                cx.notify();
            }
            return;
        }

        if self.show_help {
            if matches!(key, "escape" | "?" | "/" | "q") {
                self.close_help(cx);
            }
            return;
        }
        // The search field takes the keyboard while it is open. It is a field
        // of three keys on purpose: no editor state to keep in sync with the
        // tree, and Escape always means "give the keyboard back".
        if self.screen == Screen::Explore && self.find_open {
            match key {
                "escape" => self.clear_filter(),
                "enter" => self.apply_filter(cx),
                "backspace" => {
                    self.find.pop();
                    self.refresh_matches(cx);
                }
                _ => {
                    // Some platforms report only `key` for a character and
                    // leave `key_char` empty; a one-character key is a
                    // character either way.
                    let typed = event
                        .keystroke
                        .key_char
                        .as_deref()
                        .unwrap_or(event.keystroke.key.as_str());
                    if !control && typed.chars().count() == 1 {
                        self.find.push_str(typed);
                        self.refresh_matches(cx);
                    }
                }
            }
            cx.notify();
            return;
        }

        match self.screen {
            // Alt-arrows are history in every browser and file manager.
            Screen::Explore if alt && key == "left" => self.go_back(cx),
            Screen::Explore if alt && key == "right" => self.go_forward(cx),
            Screen::Explore => self.on_explore_key(key, control, shift, cx),
            // No review key is a Ctrl chord, and Edit's rows replay those
            // (Select All is ctrl-a), so a chord must not act as its letter.
            Screen::Review if !control => self.on_review_key(key, shift, cx),
            Screen::Review => {}
            Screen::Running => {
                if key == "escape" {
                    self.stop_removal(cx);
                }
            }
            Screen::Done => {
                if matches!(key, "escape" | "enter") {
                    self.screen = Screen::Explore;
                    cx.notify();
                }
            }
        }
    }

    /// A click on a key hint does what the key would.
    pub fn press(&mut self, key: &str, cx: &mut Context<'_, Self>) {
        // What owns the keyboard owns it against a click behind it, too.
        if self.confirm_open
            || self.read_only_prompt.is_some()
            || self.volumes_open
            || self.app_menu_open
            || self.path_open
        {
            return;
        }
        if key == "?" {
            if self.show_help {
                self.close_help(cx);
            } else {
                self.open_help(cx);
            }
            return;
        }
        if self.show_help {
            return;
        }
        match self.screen {
            // Clicking Filter toggles the inline filter input; clicking any
            // other Explore hint closes it so subsequent keys are not trapped.
            Screen::Explore if key == "/" => {
                self.find_open = !self.find_open;
                cx.notify();
            }
            // The hint names both keys and a click can only be one: it
            // draws one level more, and past the deepest starts over.
            Screen::Explore if key == "[ ]" => {
                self.find_open = false;
                let step = if self.layout_options.max_depth >= DEPTH_LIMIT {
                    1 - DEPTH_LIMIT.cast_signed()
                } else {
                    1
                };
                self.adjust_depth(step, cx);
            }
            Screen::Explore => {
                self.find_open = false;
                self.on_explore_key(key, false, false, cx);
            }
            Screen::Review if key == "shift+enter" => {
                self.on_review_key("enter", true, cx);
            }
            Screen::Review => self.on_review_key(key, false, cx),
            Screen::Running | Screen::Done => {}
        }
    }

    fn on_explore_key(
        &mut self,
        key: &str,
        control: bool,
        shift: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if self.file_list && !control {
            match key {
                "n" => self.file_step(if shift { -1 } else { 1 }, cx),
                "up" | "k" => self.file_step(-1, cx),
                "down" | "j" => self.file_step(1, cx),
                "pageup" => self.file_step(-100, cx),
                "pagedown" => self.file_step(100, cx),
                "right" | "l" => self.descend(cx),
                "left" | "h" => self.ascend(cx),
                _ => self.on_file_shared_key(key, control, shift, cx),
            }
            return;
        }
        self.on_file_shared_key(key, control, shift, cx);
    }

    fn on_file_shared_key(
        &mut self,
        key: &str,
        control: bool,
        shift: bool,
        cx: &mut Context<'_, Self>,
    ) {
        // Keys that act on "the current tile" start from the pointer when it
        // moved last.
        if matches!(
            key,
            "space"
                | "x"
                | "enter"
                | "n"
                | "left"
                | "right"
                | "up"
                | "down"
                | "h"
                | "j"
                | "k"
                | "l"
        ) {
            self.adopt_pointer_target();
        }
        match key {
            "/" | "s" if !control => {
                self.find_open = true;
                cx.notify();
            }
            "enter" => self.descend(cx),
            "right" | "l" if !control => {
                self.move_selection(Direction::Right, cx);
            }
            "left" | "h" if !control => {
                self.move_selection(Direction::Left, cx);
            }
            "up" | "k" if !control => self.move_selection(Direction::Up, cx),
            "down" | "j" if !control => {
                self.move_selection(Direction::Down, cx);
            }
            // Shift-U, not `u`: plain `u` goes up a level, as backspace.
            // Updates is Settings › Updates now, in its own window.
            "u" if shift && !control => cx.defer(|cx| {
                crate::settings::open(crate::settings::Pane::Updates, cx);
            }),
            "backspace" | "u" if !control => self.ascend(cx),
            // A filter is the first thing Escape takes away.
            "escape" if self.matches.is_some() => self.clear_filter(),
            "escape" if self.scan.is_some() || self.remote_scan.is_some() => {
                self.cancel_scan(cx);
            }
            // Then the legend's, before Escape goes back to moving around.
            "escape" if self.legend.is_active() => {
                self.clear_legend(None, cx);
            }
            "escape" => {
                if self.selected.is_some() {
                    self.selected = None;
                } else {
                    self.ascend(cx);
                }
                cx.notify();
            }
            "space" => self.toggle_mark_selected(cx),
            "x" if !control => self.toggle_mark_selected(cx),
            "n" if !control => {
                self.cycle_sibling(if shift { -1 } else { 1 }, cx);
            }
            "c" if !control => self.open_review(cx),
            "[" => self.adjust_depth(-1, cx),
            "]" => self.adjust_depth(1, cx),
            "-" => {
                self.zoom_at(
                    self.half_width(),
                    self.half_height(),
                    1.0 / 1.25,
                    cx,
                );
            }
            "=" | "+" => {
                self.zoom_at(self.half_width(), self.half_height(), 1.25, cx);
            }
            "0" => self.reset_view(cx),
            "t" if !control => {
                self.set_mode((self.mode_index() + 1) % 3, cx);
            }
            "r" if !control => self.start_scan(cx),
            "g" if !control => self.go_to_disk(cx),
            "v" if !control && !shift => self.open_volumes(cx),
            "i" if !control => self.toggle_hidden(cx),
            "d" if !control => self.cycle_sizes(cx),
            "p" if !control => {
                self.show_selection = !self.show_selection;
                cx.notify();
            }
            "o" if !control => self.reveal_target(cx),
            "?" => {
                self.open_help(cx);
            }
            // A bare letter quitting is Omarchy's habit, kept there; macOS
            // and Windows quit with ⌘Q and Alt+F4, and q would throw away
            // marks by surprise.
            "q" if !control
                && crate::chrome::Platform::current()
                    == crate::chrome::Platform::Linux =>
            {
                cx.quit();
            }
            _ => {}
        }
    }

    fn on_review_key(
        &mut self,
        key: &str,
        shift: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if self.remote.is_some() && matches!(key, "m" | "p" | "enter") {
            return;
        }
        // The open Export menu shows each row's key: those keys run the
        // row and close it, as a click would; Escape only closes it.
        if self.export_menu_open {
            let row = matches!(key, "s" | "a" | "e" | "y");
            if row || key == "escape" {
                self.export_menu_open = false;
                self.focus_request = Some(FocusTarget::Root);
                cx.notify();
            }
            if !row {
                return;
            }
        }
        if key == "e" {
            self.save_delete_script(cx);
            return;
        }
        match key {
            "escape" => self.leave_review(cx),
            "enter" => self.commit(shift, cx),
            "!" => self.clear_marks(cx),
            "u" => self.undo_unmark(cx),
            "p" => {
                self.removal_mode = RemovalMode::Permanent;
                cx.notify();
            }
            "m" if self.trash_backend.is_available() => {
                self.removal_mode = RemovalMode::Trash;
                cx.notify();
            }
            "s" => self.save_delete_list(cx),
            "a" => self.copy_agent_prompt(cx),
            "y" => self.copy_delete_script(cx),
            "?" => {
                self.open_help(cx);
            }
            _ => {}
        }
    }

    fn half_width(&self) -> f32 {
        self.treemap_size.get().width.as_f32() / 2.0
    }

    fn half_height(&self) -> f32 {
        self.treemap_size.get().height.as_f32() / 2.0
    }

    /// Mouse moved over the treemap.
    pub fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        cx: &mut Context<'_, Self>,
    ) {
        let origin = self.treemap_origin.get();
        let local = Point::new(
            event.position.x - origin.x,
            event.position.y - origin.y,
        );
        if let Some(drag) = &mut self.drag {
            if event.pressed_button == Some(MouseButton::Left) {
                let dx = (event.position.x - drag.start.x).as_f32();
                let dy = (event.position.y - drag.start.y).as_f32();
                if drag.moved || dx.hypot(dy) > DRAG_SLOP {
                    drag.moved = true;
                    let (origin_x, origin_y) = drag.origin;
                    let area = self.treemap_size.get();
                    self.view = View {
                        origin_x: origin_x - dx / self.view.scale,
                        origin_y: origin_y - dy / self.view.scale,
                        ..self.view
                    }
                    .clamped(area);
                    // No hover card while the hand is busy.
                    self.clear_hover();
                    cx.notify();
                    return;
                }
            } else {
                // Released where the mosaic never heard it.
                self.drag = None;
            }
        }
        // Moves are delivered here even when the pointer is elsewhere in the
        // window. Outside the mosaic there is nothing to hover, and a stale
        // tooltip would cover whatever the pointer went to — the panel's
        // resize handle, for one.
        let area = self.treemap_size.get();
        let inside = local.x >= px(0.)
            && local.y >= px(0.)
            && local.x < area.width
            && local.y < area.height;
        if !inside {
            if self.pointer.is_some() || self.hovered.is_some() {
                self.on_mouse_leave(cx);
            }
            return;
        }
        self.pointer = Some(local);
        // After the keyboard took over, the hover the panel last described
        // is stale: a gutter starts again from the selection, never from it.
        if !self.pointer_active {
            self.hover_settle = None;
            self.panel_hover = None;
        }
        self.pointer_active = true;
        let previous = self.hovered.clone();
        let (x, y) = (local.x.as_f32(), local.y.as_f32());
        let (hovered, gutter) = self.hover_at(x, y);
        self.hovered = hovered;
        if self.hovered != previous {
            self.hover_since = Some(cx.background_executor().now());
        }
        // On a tile or a name band the panel follows at once. In a gutter
        // it waits, counted from when the pointer reached that tile, and a
        // tile reached before then takes over without the parent showing.
        if !gutter {
            self.settle_hover_now();
        } else if self.hovered != previous
            || (self.hover_settle.is_none() && self.panel_hover != self.hovered)
        {
            self.settle_hover_later(cx);
        }
        // The cursor tooltip is positioned from `pointer`, so a move *within*
        // one tile still has to repaint — otherwise the tooltip sticks where
        // the tile was first entered until the hover target changes.
        if self.hovered != previous || self.hovered.is_some() {
            cx.notify();
        }
    }

    pub fn on_mouse_leave(&mut self, cx: &mut Context<'_, Self>) {
        self.pointer = None;
        self.pointer_active = false;
        // The panel may show a hover still settling in a gap, with no
        // tile hovered: it goes back to the selection, so draw again.
        let shown = self.hovered.is_some() || self.panel_hover.is_some();
        self.clear_hover();
        if shown {
            cx.notify();
        }
    }

    /// Click: select, then act on a repeat click, like a file manager.
    pub fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        cx: &mut Context<'_, Self>,
    ) {
        let origin = self.treemap_origin.get();
        let x = (event.position.x - origin.x).as_f32();
        let y = (event.position.y - origin.y).as_f32();
        let crumbs = self.tile_at(x, y);
        // The panel describes what was clicked at once, not after a rest.
        self.settle_hover_now();

        match event.button {
            // A later press of a double or triple click. One gesture opens
            // at most once: once a press of it has opened, the view has
            // changed under the pointer, and acting on what is there now
            // would open something nobody aimed at.
            MouseButton::Left if event.click_count >= 2 => {
                if self.click_opened {
                    return;
                }
                if let Some(crumbs) = crumbs {
                    self.select(Some(crumbs.clone()), cx);
                    self.click_opened = self.open_toward(&crumbs, cx);
                }
            }
            MouseButton::Left
                if event.modifiers.control || event.modifiers.platform =>
            {
                if let Some(crumbs) = crumbs {
                    self.toggle_mark(&crumbs, cx);
                }
            }
            MouseButton::Left => {
                self.click_opened = false;
                // Zoomed in, a press may be the start of a pan.
                let zoomed = self.view.scale > View::MIN_SCALE + 0.01;
                self.drag = zoomed.then_some(Drag {
                    start: event.position,
                    origin: (self.view.origin_x, self.view.origin_y),
                    moved: false,
                    open: None,
                });
                // A second click on the selection opens it, like a file
                // manager, without needing a double click.
                if let Some(crumbs) = crumbs
                    .as_ref()
                    .filter(|crumbs| self.selected.as_ref() == Some(*crumbs))
                {
                    let crumbs = crumbs.clone();
                    if let Some(drag) = &mut self.drag {
                        drag.open = Some(crumbs);
                        return;
                    }
                    self.click_opened = self.open_toward(&crumbs, cx);
                    if self.click_opened {
                        return;
                    }
                }
                self.select(crumbs, cx);
            }
            MouseButton::Middle => {
                if let Some(crumbs) = crumbs {
                    self.toggle_mark(&crumbs, cx);
                }
            }
            // What `o` does, for the tile under the pointer: select it, then
            // show it in Finder, File Explorer or the file manager.
            MouseButton::Right => {
                if let Some(crumbs) = crumbs {
                    self.select(Some(crumbs), cx);
                    self.reveal_target(cx);
                }
            }
            // Buttons 8 and 9. gpui-pre maps them on X11, Wayland and
            // Windows; a mouse with no side buttons never sends them, and
            // then the header `<` / `>` and alt-arrows are the whole story.
            MouseButton::Navigate(NavigationDirection::Back)
                if self.screen == Screen::Explore =>
            {
                self.go_back(cx);
            }
            MouseButton::Navigate(NavigationDirection::Forward)
                if self.screen == Screen::Explore =>
            {
                self.go_forward(cx);
            }
            // Side buttons off the explore screen.
            MouseButton::Navigate(_) => {}
        }
    }

    pub fn on_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        cx: &mut Context<'_, Self>,
    ) {
        let origin = self.treemap_origin.get();
        let x = (event.position.x - origin.x).as_f32();
        let y = (event.position.y - origin.y).as_f32();
        if event.modifiers.shift {
            // Pan instead of zoom, for looking around a magnified view.
            // macOS turns a shifted wheel sideways, so both axes count.
            let delta = event.delta.pixel_delta(px(40.));
            self.pan_by(delta.x.as_f32(), delta.y.as_f32(), cx);
            return;
        }
        let doublings = crate::wheel::doublings(event.delta);
        self.wheel_zoom(x, y, doublings, event.touch_phase.into(), cx);
    }

    /// A trackpad pinch: the same gesture as the wheel.
    pub fn on_pinch(
        &mut self,
        event: &gpui_kit::PinchEvent,
        cx: &mut Context<'_, Self>,
    ) {
        let origin = self.treemap_origin.get();
        let x = (event.position.x - origin.x).as_f32();
        let y = (event.position.y - origin.y).as_f32();
        let doublings = crate::wheel::pinch_doublings(event.delta);
        self.wheel_zoom(x, y, doublings, event.phase.into(), cx);
    }

    /// Move the view by a viewport distance, inside the layout.
    fn pan_by(&mut self, dx: f32, dy: f32, cx: &mut Context<'_, Self>) {
        let area = self.treemap_size.get();
        let view = View {
            origin_x: self.view.origin_x - dx / self.view.scale,
            origin_y: self.view.origin_y - dy / self.view.scale,
            ..self.view
        }
        .clamped(area);
        if view != self.view {
            self.view = view;
            cx.notify();
        }
    }

    /// A press is being dragged across a zoomed mosaic.
    pub fn dragging(&self) -> bool {
        self.drag.as_ref().is_some_and(|drag| drag.moved)
    }

    /// The left button came up: a press that never moved was a click, and
    /// opens what it deferred.
    pub fn on_mouse_up(&mut self, cx: &mut Context<'_, Self>) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        if drag.moved {
            cx.notify();
        } else if let Some(crumbs) = drag.open {
            self.click_opened = self.open_toward(&crumbs, cx);
        }
    }

    /// Advance the layout transition, if one is running.
    pub fn tick_transition(&mut self, window: &Window, cx: &mut gpui_kit::App) {
        let Some(transition) = &self.transition else {
            return;
        };
        // Asked only mid-flight: the answer is a platform call, and no other
        // frame has motion to drop.
        if prefers_reduced_motion(cx) {
            self.transition = None;
            return;
        }
        let (_, running) = transition.sample(Rect::default());
        if running {
            window.request_animation_frame();
        } else {
            self.transition = None;
        }
    }

    /// A tile's rectangle for this frame: mid-transition it is on its way from
    /// where it was to where it is.
    fn animated_rect(&self, rect: Rect) -> Rect {
        match &self.transition {
            Some(transition) => transition.sample(rect).0,
            None => rect,
        }
    }
}

/// Base 0.6.6 follows Linux portal changes, but reads macOS/Windows only
/// when asked. Re-sample before a transition starts and on each of its
/// frames so a running app honors an OS toggle too. Base preserves explicit
/// application overrides.
pub fn prefers_reduced_motion(cx: &mut gpui_kit::App) -> bool {
    gpui_kit::base::apply_system_reduce_motion(cx);
    cx.reduce_motion()
}

/// A direction for geometric selection movement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    const fn is_backwards(self) -> bool {
        matches!(self, Self::Left | Self::Up)
    }

    /// Distance from `from` to `rect` along the axis, if `rect` lies that way.
    fn gap(self, from: &Rect, rect: &Rect) -> Option<f32> {
        let epsilon = 0.5;
        match self {
            Self::Right => {
                let gap = rect.x - from.right();
                (gap >= -epsilon).then_some(gap.max(0.0))
            }
            Self::Left => {
                let gap = from.x - rect.right();
                (gap >= -epsilon).then_some(gap.max(0.0))
            }
            Self::Down => {
                let gap = rect.y - from.bottom();
                (gap >= -epsilon).then_some(gap.max(0.0))
            }
            Self::Up => {
                let gap = from.y - rect.bottom();
                (gap >= -epsilon).then_some(gap.max(0.0))
            }
        }
    }

    /// How far off the direction's axis `rect` sits, so the nearest tile in the
    /// direction wins rather than any tile in that half-plane.
    fn offset(self, from: &Rect, rect: &Rect) -> f32 {
        let overlap =
            |a_start: f32, a_end: f32, b_start: f32, b_end: f32| -> f32 {
                (a_end.min(b_end) - a_start.max(b_start)).max(0.0)
            };
        match self {
            Self::Left | Self::Right => {
                let shared =
                    overlap(from.y, from.bottom(), rect.y, rect.bottom());
                (from.h.min(rect.h) - shared).max(0.0)
            }
            Self::Up | Self::Down => {
                let shared =
                    overlap(from.x, from.right(), rect.x, rect.right());
                (from.w.min(rect.w) - shared).max(0.0)
            }
        }
    }
}

/// A tile's label, resolved for painting.
#[derive(Clone, Debug)]
pub struct Label {
    pub text: String,
    /// The bytes of `text` the find text matched: underlined, so a match
    /// reads as one without its colour.
    pub found: Option<Range<usize>>,
    /// Base-space rectangle; the view transform is applied while painting.
    pub rect: Rect,
    /// The band this label belongs in, when its tile reserved one. A parent's
    /// name goes in its own band, never over its children.
    pub header: Option<Rect>,
    /// Nesting depth in this view: the first level is set in bold.
    pub depth: u32,
    /// Filtered out while typing: drawn quietly.
    pub dim: bool,
    /// Marked, or inside a mark: struck through, in the marked ink.
    pub marked: bool,
    pub size_text: String,
    /// The other byte figure, under the value where there is room: private
    /// beside an allocated size, or the shared part beside a private one.
    /// Empty when
    /// it would say nothing new; see [`crate::widgets::tile_values`].
    pub detail_text: String,
    /// The exact fill state is needed for contrast after filtering/marking.
    pub decoration: TileDeco,
}

/// How many labels one frame will shape.
const MAX_LABELS: usize = 150;

/// Height of a top-level directory's name band, in rem.
const HEADER_REMS: f32 = 1.375;

/// Height of the slim label row a deeper open directory keeps, in rem.
const HEADER_INNER_REMS: f32 = 1.0;

/// A trail step's label: the directory's own name, or `/` for the root.
fn crumb_label(path: &Path, style: PathStyle) -> String {
    style.file_name(path).map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

impl Disktree {
    /// Start again as an administrator on the root this window is headed
    /// for, with the same options, and close this window once the prompt is
    /// accepted.
    /// Declined, nothing changes. Not while a removal runs: quitting would
    /// stop a permanent delete halfway.
    pub fn restart_as_administrator(&mut self, cx: &mut Context<'_, Self>) {
        if self.remote.is_some() || self.restarting || self.run.is_some() {
            return;
        }
        self.restarting = true;
        cx.notify();
        // While a widening scan runs, the wider root is where this window
        // ends up, and the drive the offer is about: reopening the folder
        // still on screen would walk it again. `scan_root` equals
        // `root_path` for any other scan, and is stale once none runs.
        let root = if self.scan.is_some() {
            &self.scan_root
        } else {
            &self.root_path
        };
        let mut args = restart_args(
            &self.options,
            self.layout_options.private,
            self.layout_options.max_depth,
            root,
        );
        if let Some(preset) = self.power_choice {
            args.extend(["--power-efficiency".into(), preset.key().into()]);
        }
        // Off the UI thread: the prompt runs its own message loop, which
        // would re-enter this window while it is still being handled.
        let restart = cx.background_executor().spawn(async move {
            disktree_core::access::restart_as_administrator(&args)
        });
        cx.spawn(async move |this, cx| {
            let outcome = restart.await;
            let _ = this.update(cx, |this, cx| match outcome {
                Ok(()) => cx.quit(),
                Err(error) => {
                    this.restarting = false;
                    this.say_until_closed(
                        format!("still not an administrator: {error}"),
                        Status::Warning,
                        cx,
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

/// The command line that reopens `root` with `options`, the Sizes choice
/// (`private` weights unless `options` measures apparent sizes) and
/// `depth`, in the flags `parse_args` reads.
///
/// The Sizes choice is passed even though it is also remembered: the
/// elevated process may read another account's settings, and a choice
/// that could not be saved must still come back.
pub fn restart_args(
    options: &ScanOptions,
    private: bool,
    depth: u32,
    root: &Path,
) -> Vec<std::ffi::OsString> {
    use crate::toolbar::Sizes;
    let sizes = if options.apparent_size {
        Sizes::Apparent
    } else if private {
        Sizes::Private
    } else {
        Sizes::Allocated
    };
    let mut args: Vec<std::ffi::OsString> =
        vec!["--sizes".into(), sizes.flag().into()];
    for (on, flag) in [
        (options.follow_links, "--follow-links"),
        (!options.include_hidden, "--no-hidden"),
        (!options.one_filesystem, "--cross-filesystems"),
        (options.metric == Metric::Files, "--metric"),
    ] {
        if on {
            args.push(flag.into());
        }
    }
    if options.metric == Metric::Files {
        args.push("files".into());
    }
    args.push("--scan-threads".into());
    args.push(options.threads.max_threads.to_string().into());
    args.push(if options.threads.adaptive {
        "--adaptive-threads".into()
    } else {
        "--fixed-threads".into()
    });
    args.push("--thread-throughput-percent".into());
    args.push(
        format!("{:.0}", options.threads.retained_throughput * 100.0).into(),
    );
    args.push("--thread-system-cpu-percent".into());
    args.push(
        format!(
            "{:.0}",
            options.threads.system_cpu_limit.unwrap_or(0.0) * 100.0
        )
        .into(),
    );
    match &options.spill {
        disktree_core::tree::SpillPolicy::Off => {
            args.push("--no-disk-spill".into());
        }
        disktree_core::tree::SpillPolicy::Auto(budget) => {
            match &budget.dir {
                Some(dir) if dir.is_dir() => {
                    args.push("--disk-spill=auto".into());
                    args.push("--spill-dir".into());
                    args.push(dir.as_os_str().to_owned());
                }
                // If an explicit scratch folder override is unavailable (for
                // example an unmounted external volume), stay in RAM rather
                // than failing CLI validation or spilling to boot temp.
                Some(_) => {
                    args.push("--no-disk-spill".into());
                }
                None => {
                    args.push("--disk-spill=auto".into());
                }
            }
        }
        disktree_core::tree::SpillPolicy::Bounded(budget) => {
            match &budget.dir {
                Some(dir) if dir.is_dir() => {
                    args.push("--disk-spill".into());
                    args.push("--spill-dir".into());
                    args.push(dir.as_os_str().to_owned());
                }
                Some(_) => {
                    args.push("--no-disk-spill".into());
                }
                None => {
                    args.push("--disk-spill".into());
                }
            }
        }
    }
    args.push("--depth".into());
    args.push(depth.to_string().into());
    args.push(root.as_os_str().to_owned());
    args
}

/// Order the picker's volumes by name, as a file manager lists drives: a
/// volume is found where its letter or name says, not in whatever order the
/// system enumerates them. Without regard to case, so `/Volumes/archive` is
/// not sent below every capital.
fn by_name(volumes: &mut [disktree_core::space::Volume]) {
    volumes.sort_by_cached_key(|volume| {
        (
            volume.point.to_string_lossy().to_lowercase(),
            volume.point.clone(),
        )
    });
}

/// Trim surrounding whitespace and paired File Explorer `"Copy as path"`
/// quotes, preserving unmatched quotes that may belong to a POSIX filename.
fn strip_typed_path_quotes(typed: &str) -> &str {
    let trimmed = typed.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .map_or(trimmed, str::trim)
}

/// Warning text when the typed path is empty or relative.
fn not_full_path_message(typed: &str, windows_local: bool) -> String {
    if windows_local {
        if typed.is_empty() {
            r"Enter a full path: start from a drive such as C:\".into()
        } else {
            format!(
                r"{typed} is not a full path: start from a drive such as C:\"
            )
        }
    } else if typed.is_empty() {
        "Enter a full path: start from /".into()
    } else {
        format!("{typed} is not a full path: start from /")
    }
}

/// Normalize a typed POSIX path for a remote SSH host without touching the
/// local filesystem. Repeated slashes, `.` segments, and `..` segments
/// (clamped at `"/"`) are collapsed in a single pass while preserving `"/"`
/// and literal foreign characters such as `\` and `:`.
fn normalize_remote_path(typed: &str) -> Option<PathBuf> {
    if !typed.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in typed.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    if parts.is_empty() {
        return Some(PathBuf::from("/"));
    }
    let mut out = String::with_capacity(typed.len());
    for part in parts {
        out.push('/');
        out.push_str(part);
    }
    Some(PathBuf::from(out))
}

/// Lexically collapse `.` and `..` in an absolute native path without probing
/// local disk (used for in-snapshot lookups where the filesystem may have
/// changed or disappeared since capture).
fn normalize_lexical_native(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut out = PathBuf::new();
    let mut depth = 0usize;
    for comp in dunce::simplified(path).components() {
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if depth > 0 {
                    out.pop();
                    depth -= 1;
                }
            }
            Component::Normal(part) => {
                out.push(part);
                depth += 1;
            }
        }
    }
    out
}

/// Expand a leading `~` or `~/` (and `~\` on Windows) against `home`,
/// never allowing repeated leading separators or a drive prefix in the suffix
/// to replace `home` via `Path::join`.
fn expand_tilde_with(raw: &str, home: Option<&Path>, windows: bool) -> PathBuf {
    let Some(home) = home else {
        return PathBuf::from(raw);
    };
    if raw == "~" {
        return home.to_path_buf();
    }
    let rest = if windows {
        raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
    } else {
        raw.strip_prefix("~/")
    };
    let Some(rest) = rest else {
        return PathBuf::from(raw);
    };
    let trimmed = if windows {
        rest.trim_start_matches(['/', '\\'])
    } else {
        rest.trim_start_matches('/')
    };
    if trimmed.is_empty() {
        return home.to_path_buf();
    }
    let has_drive_prefix = windows
        && trimmed.as_bytes().get(1) == Some(&b':')
        && trimmed.as_bytes()[0].is_ascii_alphabetic();
    let rest_path = Path::new(trimmed);
    if has_drive_prefix || rest_path.has_root() {
        return PathBuf::from(raw);
    }
    home.join(rest_path)
}

fn is_bare_windows_drive(typed: &str) -> bool {
    typed.len() == 2
        && typed.ends_with(':')
        && typed.starts_with(|letter: char| letter.is_ascii_alphabetic())
}

#[cfg(not(windows))]
fn is_windows_absolute(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let drive_root = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let unc = raw.starts_with("\\\\") || raw.starts_with("//");
    drive_root || unc
}

/// What was typed in the path field, as a path to look for: `~` is the home
/// directory, and on Windows a bare drive letter is that drive's root. `None`
/// for a relative path, which has no directory here to be relative to.
fn typed_path_with(
    typed: &str,
    home: Option<&Path>,
    windows: bool,
) -> Option<PathBuf> {
    // `D:` alone means "the current directory on D" to Windows, which a
    // window does not have; the drive is what was meant.
    if windows && is_bare_windows_drive(typed) {
        return Some(PathBuf::from(format!("{typed}\\")));
    }
    let path = expand_tilde_with(typed, home, windows);
    let absolute = if windows == cfg!(windows) {
        path.is_absolute()
    } else if windows {
        #[cfg(not(windows))]
        {
            path.to_str().is_some_and(is_windows_absolute)
        }
        #[cfg(windows)]
        {
            path.is_absolute()
        }
    } else {
        PathStyle::Posix.is_absolute(&path)
    };
    absolute.then_some(path)
}

/// How [`Disktree::go_to_path`] acts once a typed path names a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PathTarget {
    /// Inside the already-scanned tree: navigate without rescanning.
    Within(Vec<usize>),
    /// Strictly above the scanned root: widen and reuse the measured subtree.
    Widen(PathBuf),
    /// Elsewhere, or absent from the scanned tree: switch root and scan.
    SwitchRoot(PathBuf),
}

fn resolve_path_target(
    style: PathStyle,
    root_path: &Path,
    directory: PathBuf,
    within: Option<Vec<usize>>,
) -> PathTarget {
    if let Some(crumbs) = within {
        PathTarget::Within(crumbs)
    } else if style.is_below(root_path, &directory) {
        PathTarget::Widen(directory)
    } else {
        PathTarget::SwitchRoot(directory)
    }
}

/// Now, in Unix seconds.
pub fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

/// Closing the window or quitting drops the app, and with it the tree.
/// Freed in place, a home directory's tens of millions of nodes held the
/// main thread for seconds after Quit, long enough for macOS to call the
/// app not responding. On quit nothing is freed at all: the process is
/// about to exit and the system takes its memory back without walking
/// the nodes. A window closed while the app stays hands them to a
/// background thread. The find results (an entry per match and ancestor)
/// and a finished scan not yet taken from its channel can be as large,
/// so they go with the tree.
impl Drop for Disktree {
    fn drop(&mut self) {
        let held = (self.tree.take(), self.matches.take(), self.scan.take());
        if self.quitting {
            std::mem::forget(held);
        } else {
            discard(Some(held));
        }
    }
}

/// Git, on a thread of its own per probe.
#[cfg(not(test))]
fn default_git_probe() -> GitProbe {
    Arc::new(|path, cancel| {
        crate::git::probe_on_thread(
            path,
            git_store::PROBE_LIMIT,
            cancel.clone(),
        )
    })
}

/// In the window tests, an answer at once and no git: a probe's own thread
/// would wake GPUI's deterministic test executor from outside it. Tests
/// that count probes put in their own (`tests::count_probes`); `git.rs`
/// tests the real one.
#[cfg(test)]
fn default_git_probe() -> GitProbe {
    Arc::new(|_, _| git_store::ready(git_store::Probe::Unreadable))
}

/// Let go of a tree, or anything holding one, off the UI thread: freeing
/// a disk's millions of nodes takes from a good part of a second to many,
/// and nothing waits on it.
fn discard<T: Send + 'static>(held: Option<T>) {
    if let Some(held) = held {
        #[cfg(test)]
        crate::marks::work::DISCARDED
            .set(crate::marks::work::DISCARDED.get() + 1);
        // When no thread can be made, the closure is dropped here instead,
        // and the tree is freed in place rather than taking the window down.
        let _ = std::thread::Builder::new().spawn(move || drop(held));
    }
}

/// Smallest tile, in rem, that gets a label: below this a name cannot be read.
const LABEL_MIN_W_REMS: f32 = 3.375;
const LABEL_MIN_H_REMS: f32 = 0.9375;

/// How a tile stands against the find text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filtered {
    /// It matches, is inside a match, or nothing is being found.
    Shown,
    /// It holds matches: its fill steps back, its name stays readable.
    Holds,
    /// Nothing in it matches.
    Out,
}

/// Where keyboard focus should go once a window is available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusTarget {
    /// The treemap and screens, which own every key binding.
    Root,
    /// The permanent-deletion alert dialog.
    Dialog,
}

impl Render for Disktree {
    fn render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> impl gpui_kit::IntoElement {
        #[cfg(test)]
        crate::marks::work::RENDERS.set(crate::marks::work::RENDERS.get() + 1);
        if self.on_focus_lost.is_none() {
            self.on_focus_lost =
                Some(cx.on_focus_lost(window, Self::refocus_lost));
        }
        if crate::ui::sync_scale(window, cx) {
            self.cache = None;
        }
        self.rem = window.rem_size().as_f32();
        self.tick_transition(window, cx);
        // The titlebar names the directory on screen, however it got there:
        // a key, a click, a rescan or a folder chosen from the menu.
        let title = if self.awaiting_root {
            "PwrDisk · Choose a source".into()
        } else {
            format!(
                "PwrDisk{} · {}",
                self.remote.as_ref().map_or_else(String::new, |host| {
                    format!(" · {host} · read-only")
                }),
                self.display_path(&self.current_path())
            )
        };
        if title != self.window_title {
            window.set_window_title(&title);
            self.window_title = title;
        }
        let frame = self
            .chrome_pin
            .clone()
            .unwrap_or_else(|| crate::chrome::Frame::detect(window, cx));
        self.content_edges = frame.content_edges();
        let root = crate::views::root(self, &frame, window, cx);
        let theme = cx.omarchy().clone();
        crate::chrome::client_frame(&frame, root, window, &theme)
    }
}

#[cfg(test)]
mod removal_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> View {
        View {
            scale: 2.0,
            origin_x: 100.0,
            origin_y: 50.0,
        }
    }

    #[test]
    fn projecting_and_unprojecting_are_inverses() {
        let view = view();
        let (x, y) = view.unproject(400.0, 300.0);
        let rect = Rect::new(x, y, 10.0, 10.0);
        let screen = view.project(rect);
        assert!((screen.x - 400.0).abs() < 0.001);
        assert!((screen.y - 300.0).abs() < 0.001);
        assert!((screen.w - 20.0).abs() < 0.001);
    }

    #[test]
    fn zooming_keeps_the_point_under_the_cursor_still() {
        let view = View::IDENTITY;
        let (before_x, before_y) = view.unproject(300.0, 200.0);
        let zoomed = view.zoomed_at(300.0, 200.0, 2.0, View::MAX_SCALE);
        let rect = Rect::new(before_x, before_y, 1.0, 1.0);
        let screen = zoomed.project(rect);
        assert!((screen.x - 300.0).abs() < 0.01, "{screen:?}");
        assert!((screen.y - 200.0).abs() < 0.01, "{screen:?}");
    }

    #[test]
    fn clamping_never_leaves_a_margin() {
        let area = size(px(800.), px(600.));
        let clamped = View {
            scale: 2.0,
            origin_x: -500.0,
            origin_y: 900.0,
        }
        .clamped(area);
        assert!(clamped.origin_x.abs() < f32::EPSILON);
        assert!((clamped.origin_y - 300.0).abs() < f32::EPSILON);

        let identity = View {
            scale: 1.0,
            origin_x: 40.0,
            origin_y: 40.0,
        }
        .clamped(area);
        assert!(identity.origin_x.abs() < f32::EPSILON);
        assert!(identity.origin_y.abs() < f32::EPSILON);
    }

    #[test]
    fn a_transition_starts_where_the_region_was_and_ends_where_it_is() {
        // A region that occupied the whole viewport, landing in the top-left
        // quarter of the new layout: everything inside it must start twice as
        // large and centred where it was.
        let transition = LayoutTransition::new(
            Rect::new(0.0, 0.0, 800.0, 600.0),
            Rect::new(0.0, 0.0, 400.0, 300.0),
        );
        // A tile inside the destination, at the far corner.
        let tile = Rect::new(200.0, 150.0, 200.0, 150.0);
        let (_, running) = transition.sample(tile);
        assert!(running, "the transition is in flight");
        let origin = transition.origin_of(tile);
        assert!((origin.x - 400.0).abs() < 0.001, "{origin:?}");
        assert!((origin.y - 300.0).abs() < 0.001, "{origin:?}");
        assert!((origin.w - 400.0).abs() < 0.001, "{origin:?}");
        assert!((origin.h - 300.0).abs() < 0.001, "{origin:?}");

        let finished = LayoutTransition {
            started: Instant::now()
                .checked_sub(Duration::from_millis(500))
                .expect("a moment on a running machine"),
            ..transition
        };
        let (end, running) = finished.sample(tile);
        assert!(!running);
        assert_eq!(end, tile, "it ends exactly at the real layout");
    }

    #[test]
    fn a_transition_grows_a_tile_that_is_being_entered() {
        // Entering a child: the child's region becomes the viewport, so
        // everything inside it gets bigger, never smaller.
        let transition = LayoutTransition::new(
            Rect::new(100.0, 100.0, 200.0, 200.0),
            Rect::new(0.0, 0.0, 800.0, 600.0),
        );
        let tile = Rect::new(400.0, 300.0, 100.0, 100.0);
        let origin = transition.origin_of(tile);
        assert!(origin.w < tile.w, "it starts smaller: {origin:?}");
        assert!(
            origin.x > 100.0 && origin.x < 300.0,
            "and where the child was: {origin:?}"
        );
    }

    #[test]
    fn a_transition_starts_exactly_on_the_tile_it_grows_out_of() {
        // A tall tile entered into a wide viewport: the new level must start
        // as that tile, not as a box of the viewport's shape at its top.
        let tile = Rect::new(2.0, 26.0, 160.0, 192.0);
        let viewport = Rect::new(0.0, 0.0, 360.0, 220.0);
        let start = LayoutTransition::new(tile, viewport).origin_of(viewport);
        for (got, want) in [
            (start.x, tile.x),
            (start.y, tile.y),
            (start.w, tile.w),
            (start.h, tile.h),
        ] {
            assert!((got - want).abs() < 0.001, "{start:?} is not {tile:?}");
        }
    }

    #[test]
    fn a_smaller_tile_takes_longer_to_fill_the_window() {
        let viewport = Rect::new(0.0, 0.0, 800.0, 600.0);
        let duration =
            |from: Rect| LayoutTransition::new(from, viewport).duration;
        let small = duration(Rect::new(10.0, 10.0, 40.0, 30.0));
        let large = duration(Rect::new(0.0, 0.0, 600.0, 450.0));
        assert!(small > large, "{small:?} is not longer than {large:?}");
        // How far the camera travels decides it, not which way.
        let out =
            LayoutTransition::new(viewport, Rect::new(10.0, 10.0, 40.0, 30.0))
                .duration;
        assert_eq!(small, out);
        // And never so long that the next click waits on it.
        assert!(
            duration(Rect::new(0.0, 0.0, 1.0, 1.0))
                <= Duration::from_millis(400)
        );
    }

    proptest::proptest! {
        /// The level being left and the level entered are one camera move:
        /// at every instant the region being entered is where the old frame
        /// puts it, so the neighbours stay flush against it, and pushing a
        /// rectangle out undoes pulling it in.
        #[test]
        fn the_level_left_moves_with_the_level_entered(
            x in 0.0_f32..700.0,
            y in 0.0_f32..500.0,
            w in 4.0_f32..800.0,
            h in 4.0_f32..600.0,
            eased in 0.0_f32..=1.0,
            probe in (0.0_f32..800.0, 0.0_f32..600.0, 1.0_f32..400.0, 1.0_f32..300.0),
        ) {
            let viewport = Rect::new(0.0, 0.0, 800.0, 600.0);
            let tile = Rect::new(x, y, w.min(800.0 - x), h.min(600.0 - y));
            let transition = LayoutTransition::new(tile, viewport);
            let near = |a: Rect, b: Rect| {
                let tolerance = 0.01 * (1.0 + b.w.max(b.h));
                (a.x - b.x).abs() < tolerance
                    && (a.y - b.y).abs() < tolerance
                    && (a.w - b.w).abs() < tolerance
                    && (a.h - b.h).abs() < tolerance
            };
            let pushed = lerp_rect(tile, transition.destination_of(tile), eased);
            let grown =
                lerp_rect(transition.origin_of(viewport), viewport, eased);
            proptest::prop_assert!(near(pushed, grown), "{pushed:?} vs {grown:?}");
            let probe = Rect::new(probe.0, probe.1, probe.2, probe.3);
            let back = transition.origin_of(transition.destination_of(probe));
            proptest::prop_assert!(near(back, probe), "{back:?} vs {probe:?}");
        }
    }

    #[test]
    fn directions_only_see_gaps_on_their_own_side() {
        let from = Rect::new(100.0, 100.0, 50.0, 50.0);
        let right = Rect::new(200.0, 100.0, 50.0, 50.0);
        let left = Rect::new(0.0, 100.0, 50.0, 50.0);
        assert!(Direction::Right.gap(&from, &right).is_some());
        assert!(Direction::Right.gap(&from, &left).is_none());
        assert!(Direction::Left.gap(&from, &left).is_some());
        assert!(Direction::Down.gap(&from, &right).is_none());
        assert_eq!(Direction::Right.gap(&from, &right), Some(50.0));
        // Aligned neighbours have no perpendicular offset; stacked ones do.
        assert!(Direction::Right.offset(&from, &right).abs() < f32::EPSILON);
        assert!(
            Direction::Right
                .offset(&from, &Rect::new(200.0, 160.0, 20.0, 20.0))
                > 0.0
        );
    }

    proptest::proptest! {
        /// Volume sorting is independent of the OS enumeration order and
        /// compares mount points without regard to case.
        #[test]
        fn volume_sorting_is_case_insensitive_and_order_independent(
            names in proptest::collection::vec("[A-Za-z0-9_/-]{1,12}", 0..16),
        ) {
            let make = |items: &[String]| {
                items
                    .iter()
                    .map(|name| disktree_core::space::Volume {
                        point: PathBuf::from(name),
                        device: None,
                        space: None,
                    })
                    .collect::<Vec<_>>()
            };
            let mut forward = make(&names);
            let mut reversed_names = names;
            reversed_names.reverse();
            let mut backward = make(&reversed_names);
            by_name(&mut forward);
            by_name(&mut backward);
            let points = |list: &[disktree_core::space::Volume]| {
                list.iter().map(|v| v.point.clone()).collect::<Vec<_>>()
            };
            proptest::prop_assert_eq!(points(&forward), points(&backward));
            for pair in forward.windows(2) {
                let left = pair[0].point.to_string_lossy().to_lowercase();
                let right = pair[1].point.to_string_lossy().to_lowercase();
                proptest::prop_assert!(
                    (left, &pair[0].point) <= (right, &pair[1].point)
                );
            }
        }
    }

    #[test]
    fn bare_windows_drive_and_tilde_examples() {
        let home = Path::new("/Users/tester");
        assert_eq!(
            typed_path_with("~", Some(home), false),
            Some(home.to_path_buf())
        );
        assert_eq!(
            typed_path_with("~/docs/notes", Some(home), false),
            Some(home.join("docs/notes"))
        );
        assert_eq!(typed_path_with(r"~\docs", Some(home), false), None);
        assert_eq!(typed_path_with("~other/docs", Some(home), false), None);
        assert_eq!(typed_path_with("relative/dir", Some(home), false), None);
        assert_eq!(typed_path_with("", Some(home), false), None);

        let win_home = Path::new(r"C:\Users\tester");
        assert_eq!(
            typed_path_with("D:", Some(win_home), true),
            Some(PathBuf::from(r"D:\"))
        );
        assert_eq!(
            typed_path_with("c:", Some(win_home), true),
            Some(PathBuf::from(r"c:\"))
        );
        assert_eq!(typed_path_with("1:", Some(win_home), true), None);
        assert_eq!(typed_path_with("D:rel", Some(win_home), true), None);
        assert_eq!(typed_path_with(r"\Users", Some(win_home), true), None);
        assert_eq!(
            typed_path_with(r"\\server\share", Some(win_home), true),
            Some(PathBuf::from(r"\\server\share"))
        );
        assert_eq!(
            typed_path_with("~/Downloads", Some(win_home), true),
            Some(win_home.join("Downloads"))
        );
        assert_eq!(
            typed_path_with(r"~\Downloads", Some(win_home), true),
            Some(win_home.join("Downloads"))
        );

        assert_eq!(normalize_remote_path("/"), Some(PathBuf::from("/")));
        assert_eq!(normalize_remote_path("///"), Some(PathBuf::from("/")));
        assert_eq!(
            normalize_remote_path("/var/log/"),
            Some(PathBuf::from("/var/log"))
        );
        assert_eq!(
            normalize_remote_path("//var///log//"),
            Some(PathBuf::from("/var/log"))
        );
        assert_eq!(
            normalize_remote_path(r"/srv/a\b/c:d"),
            Some(PathBuf::from(r"/srv/a\b/c:d"))
        );
        assert_eq!(
            normalize_remote_path(r"//srv//a\b///c:d/"),
            Some(PathBuf::from(r"/srv/a\b/c:d"))
        );
        assert_eq!(normalize_remote_path("~/logs"), None);
        assert_eq!(normalize_remote_path(r"C:\Users"), None);
        assert_eq!(normalize_remote_path("keep"), None);
        assert_eq!(normalize_remote_path(""), None);

        // Paired quotes are stripped; unmatched quotes stay intact for POSIX.
        assert_eq!(strip_typed_path_quotes(r#"  "/tmp/dir"  "#), "/tmp/dir");
        assert_eq!(strip_typed_path_quotes(r#""""#), "");
        assert_eq!(strip_typed_path_quotes(r#"/tmp/foo""#), r#"/tmp/foo""#);
        assert_eq!(strip_typed_path_quotes(r#""/tmp/foo"#), r#""/tmp/foo"#);

        // Windows local warning guides toward a drive root, not `/`.
        assert!(not_full_path_message("rel", true).contains(r"C:\"));
        assert!(!not_full_path_message("rel", true).contains("start from /"));
        assert!(not_full_path_message("", true).contains(r"C:\"));
        assert!(not_full_path_message("rel", false).contains("start from /"));
        assert!(not_full_path_message("", false).contains("start from /"));
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            failure_persistence: None,
            cases: 256,
            ..proptest::prelude::ProptestConfig::default()
        })]

        #[test]
        fn typed_path_and_remote_path_rules_hold(
            letter in "[A-Za-z]",
            seg in "[A-Za-z0-9_.-]{1,12}",
            sub in "[A-Za-z0-9_.-]{1,12}",
            slashes in 0usize..4,
            spaces in 0usize..3,
            quoted in proptest::bool::ANY,
        ) {
            // Dot segments are exercised by the lexical oracle test below.
            proptest::prop_assume!(
                seg != "." && seg != ".." && sub != "." && sub != ".."
            );
            let bare = format!("{letter}:");
            proptest::prop_assert_eq!(
                typed_path_with(&bare, None, true),
                Some(PathBuf::from(format!("{letter}:\\")))
            );
            // Drive-relative paths are never treated as absolute on Windows.
            let drive_rel = format!("{letter}:{seg}");
            proptest::prop_assert_eq!(typed_path_with(&drive_rel, None, true), None);
            // Bare drive letters are relative on Unix.
            proptest::prop_assert_eq!(typed_path_with(&bare, None, false), None);

            // Quote and whitespace stripping is idempotent and recovers the path.
            let raw_posix = format!("/{seg}/{sub}");
            let pad = " ".repeat(spaces);
            let wrapped = if quoted {
                format!("{pad}\"{raw_posix}\"{pad}")
            } else {
                format!("{pad}{raw_posix}{pad}")
            };
            let stripped = strip_typed_path_quotes(&wrapped);
            proptest::prop_assert_eq!(stripped, raw_posix.as_str());
            proptest::prop_assert_eq!(strip_typed_path_quotes(stripped), stripped);

            // Tilde expands only `~`, `~/`, and `~\`, never `~user`.
            let home = PathBuf::from(format!("/home/{seg}"));
            proptest::prop_assert_eq!(
                typed_path_with(&format!("~/{sub}"), Some(&home), false),
                Some(home.join(&sub))
            );
            proptest::prop_assert_eq!(
                typed_path_with(&format!("~{sub}/x"), Some(&home), false),
                None
            );

            // Unmatched trailing or leading quotes are preserved verbatim.
            let trailing_quote = format!("/{seg}/{sub}\"");
            proptest::prop_assert_eq!(
                strip_typed_path_quotes(&trailing_quote),
                trailing_quote.as_str()
            );

            // Remote POSIX normalization collapses repeated slashes and strips trailing slashes.
            let repeated = format!(
                "{}{seg}{}{sub}{}",
                "/".repeat(slashes + 1),
                "/".repeat(slashes + 1),
                "/".repeat(slashes)
            );
            let normalized = normalize_remote_path(&repeated);
            proptest::prop_assert_eq!(
                normalized,
                Some(PathBuf::from(format!("/{seg}/{sub}")))
            );
            proptest::prop_assert_eq!(normalize_remote_path(&format!("{seg}/{sub}")), None);
            proptest::prop_assert_eq!(normalize_remote_path(&format!("~/{sub}")), None);
        }

        #[test]
        fn resolve_path_target_partitions_within_widen_and_switch(
            top in "[a-z]{1,6}",
            mid in "[a-z]{1,6}",
            leaf in "[a-z]{1,6}",
            sibling in "[a-z]{1,6}",
            extra in "[a-z]{1,4}",
        ) {
            proptest::prop_assume!(sibling != mid);
            let root = PathBuf::from(format!("/{top}/{mid}"));
            let ancestor = PathBuf::from(format!("/{top}"));
            let inside = PathBuf::from(format!("/{top}/{mid}/{leaf}"));
            let outside = PathBuf::from(format!("/{top}/{sibling}"));
            // Prefix-sharing directory name must never be mistaken for an ancestor.
            let prefix_lookalike = PathBuf::from(format!("/{top}{extra}"));

            // 1. Inside tree -> Within without scanning.
            proptest::prop_assert_eq!(
                resolve_path_target(
                    PathStyle::Posix,
                    &root,
                    inside.clone(),
                    Some(vec![0]),
                ),
                PathTarget::Within(vec![0])
            );
            // 2. Strict ancestor above root -> Widen.
            proptest::prop_assert_eq!(
                resolve_path_target(PathStyle::Posix, &root, ancestor.clone(), None),
                PathTarget::Widen(ancestor)
            );
            proptest::prop_assert_eq!(
                resolve_path_target(PathStyle::Posix, &root, PathBuf::from("/"), None),
                PathTarget::Widen(PathBuf::from("/"))
            );
            // 3. Outside, prefix-lookalike, or missing child inside root -> SwitchRoot.
            proptest::prop_assert_eq!(
                resolve_path_target(PathStyle::Posix, &root, outside.clone(), None),
                PathTarget::SwitchRoot(outside)
            );
            proptest::prop_assert_eq!(
                resolve_path_target(
                    PathStyle::Posix,
                    &root,
                    prefix_lookalike.clone(),
                    None,
                ),
                PathTarget::SwitchRoot(prefix_lookalike)
            );
            proptest::prop_assert_eq!(
                resolve_path_target(PathStyle::Posix, &root, inside.clone(), None),
                PathTarget::SwitchRoot(inside)
            );
        }

        #[test]
        fn tilde_expansion_never_escapes_home_property(
            leading_slashes in 1usize..5,
            seg in "[a-zA-Z0-9._-]{0,8}",
            windows in proptest::bool::ANY,
        ) {
            let home = if windows {
                PathBuf::from(r"C:\Users\alice")
            } else {
                PathBuf::from("/Users/alice")
            };
            let sep = if windows { "\\" } else { "/" };
            let raw = format!("~{}{seg}", sep.repeat(leading_slashes));
            let expanded = expand_tilde_with(&raw, Some(&home), windows);
            let expected = if seg.is_empty() {
                home
            } else {
                home.join(&seg)
            };
            proptest::prop_assert_eq!(
                expanded,
                expected,
                "tilde expansion must stay inside home for {:?}",
                raw
            );
        }

        #[test]
        fn remote_path_normalization_matches_posix_lexical_oracle(
            tokens in proptest::collection::vec(
                proptest::prop_oneof![
                    proptest::strategy::Just(String::new()),
                    proptest::strategy::Just(".".to_owned()),
                    proptest::strategy::Just("..".to_owned()),
                    proptest::strategy::Just("..hidden".to_owned()),
                    proptest::strategy::Just(r"a\b".to_owned()),
                    "[a-z]{1,6}",
                ],
                0..14,
            ),
        ) {
            let typed = format!("/{}", tokens.join("/"));
            // Independent lexical POSIX oracle.
            let mut oracle: Vec<&str> = Vec::new();
            for part in typed.split('/') {
                match part {
                    "" | "." => {}
                    ".." => {
                        oracle.pop();
                    }
                    name => oracle.push(name),
                }
            }
            let expected = if oracle.is_empty() {
                PathBuf::from("/")
            } else {
                PathBuf::from(format!("/{}", oracle.join("/")))
            };
            let actual = normalize_remote_path(&typed);
            proptest::prop_assert_eq!(actual.as_ref(), Some(&expected));
            // Idempotence and canonical form invariants.
            let norm_str = expected.to_str().expect("utf8");
            proptest::prop_assert_eq!(
                normalize_remote_path(norm_str),
                Some(expected.clone())
            );
            proptest::prop_assert!(!norm_str.contains("//"));
            proptest::prop_assert!(norm_str == "/" || !norm_str.ends_with('/'));
        }
    }

    #[test]
    fn tilde_double_slash_stays_in_home() {
        let home = PathBuf::from("/Users/alice");
        assert_eq!(expand_tilde_with("~//", Some(&home), false), home);
        assert_eq!(
            expand_tilde_with("~//Downloads", Some(&home), false),
            home.join("Downloads")
        );
        // On POSIX, `~\sub` is a relative name, not home expansion.
        assert_eq!(typed_path_with(r"~\Downloads", Some(&home), false), None);
        // On Windows, a drive prefix after `~/` must not escape home.
        let win_home = PathBuf::from(r"C:\Users\alice");
        assert_eq!(
            typed_path_with(r"~\C:\Windows", Some(&win_home), true),
            None
        );
    }

    #[test]
    fn remote_path_collapses_dot_and_dotdot() {
        assert_eq!(
            normalize_remote_path("/srv/./app//"),
            Some(PathBuf::from("/srv/app"))
        );
        assert_eq!(
            normalize_remote_path("/srv/app/.."),
            Some(PathBuf::from("/srv"))
        );
        assert_eq!(
            normalize_remote_path("/../../srv/a/../b"),
            Some(PathBuf::from("/srv/b"))
        );
        assert_eq!(normalize_remote_path("/.."), Some(PathBuf::from("/")));
    }
}

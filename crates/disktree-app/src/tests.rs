//! End-to-end tests through the real window harness.
//!
//! These drive the application the way a person does — draw a frame, press
//! keys, type — so they catch what unit tests on the state cannot: a screen
//! that panics while painting, a binding that never fires, a removal that
//! reports success without removing anything.

use std::path::{Path, PathBuf};

use disktree_core::path_style::PathStyle;
use disktree_core::removal::RemovalMode;
use disktree_core::scan::{ScanOptions, scan};
use disktree_core::space::{SpaceInfo, Volume};
use disktree_core::treemap::Tile;
use gpui_kit::{
    Bounds, Context, Entity, Pixels, Point, TestAppContext, VisualTestContext,
    px,
};
use gpui_omarchy::Theme;

use crate::state::{Disktree, Screen};

/// Native filesystem callbacks cannot run on GPUI's deterministic scheduler.
///
/// `gpui_omarchy::init` watches `$HOME` even without an Omarchy theme. Its
/// callback wakes the deterministic executor from a foreign thread. The
/// control initializers are private in gpui-omarchy 0.1.3, so mirror their
/// bindings here and apply a fixed theme without creating a watcher at all.
fn init(cx: &mut gpui_kit::App) {
    use gpui_kit::base::actions::{Cancel, Confirm, SelectLeft, SelectRight};
    use gpui_kit::{KeyBinding, NoAction};
    use gpui_omarchy::focus::{Next, Previous};

    gpui_kit::base::init(cx);
    cx.bind_keys([
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-c"
            } else {
                "ctrl-c"
            },
            gpui_kit::base::input::Copy,
            Some("OmarchyFocusScope"),
        ),
        KeyBinding::new("tab", Next, Some("OmarchyFocusScope")),
        KeyBinding::new("shift-tab", Previous, Some("OmarchyFocusScope")),
        KeyBinding::new("left", SelectLeft, Some("OmarchyOptionGroup")),
        KeyBinding::new("h", SelectLeft, Some("OmarchyOptionGroup")),
        KeyBinding::new("right", SelectRight, Some("OmarchyOptionGroup")),
        KeyBinding::new("l", SelectRight, Some("OmarchyOptionGroup")),
        KeyBinding::new(
            "enter",
            Confirm { secondary: false },
            Some("OmarchyOptionGroup"),
        ),
        KeyBinding::new(
            "space",
            Confirm { secondary: false },
            Some("OmarchyOptionGroup"),
        ),
        KeyBinding::new("enter", NoAction, Some("OmarchyPopoverContent")),
        KeyBinding::new("space", NoAction, Some("OmarchyPopoverContent")),
        KeyBinding::new(
            "enter",
            Confirm { secondary: false },
            Some("OmarchyDatePicker"),
        ),
        KeyBinding::new(
            "space",
            Confirm { secondary: false },
            Some("OmarchyDatePicker"),
        ),
        KeyBinding::new("escape", Cancel, Some("OmarchyDatePicker")),
    ]);
    Theme::tokyo_night().apply(cx);
}

// macOS's default TMPDIR is protected system state under /private/var.
fn removable_tempdir() -> tempfile::TempDir {
    tempfile::tempdir_in(std::env::current_dir().expect("cwd"))
        .expect("removable fixture")
}

/// A directory for the sockets a test binds. A Unix socket path must fit
/// in `sun_path` (104 bytes on macOS, 108 on Linux), and a fixture beside a
/// deep checkout is already close before `.mcp` is appended to name the
/// MCP stream, so sockets never live in the fixture. Windows pipes are
/// named after this directory and take no path.
fn socket_dir() -> tempfile::TempDir {
    let parent = if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    tempfile::tempdir_in(parent).expect("socket directory")
}

/// A small tree on disk: two directories, a nested file, and a hidden one.
///
/// The hidden directory holds the largest file, which is both the common case
/// in a home directory and the one the ranking has to get right.
fn fixture() -> tempfile::TempDir {
    let temp = removable_tempdir();
    let root = temp.path();
    for (path, bytes) in [
        ("keep/notes.txt", 1_000_usize),
        ("junk/blob.bin", 200_000),
        ("junk/deeper/more.bin", 100_000),
        (".cache/blob.bin", 300_000),
    ] {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(&file, vec![b'x'; bytes]).expect("write");
    }
    temp
}

/// A harness's meter never shows a purgeable estimate, even after another
/// caller in the binary leaves one in the per-process cache. That cache
/// fills on the wall clock, so the disk panel grew a row partway through
/// `control_tooltips_never_leave_the_content` when the binary ran in
/// parallel on a busy machine. Raw counters and the volume's used figure
/// still come from the disk.
#[test]
fn harness_meters_ignore_cached_purgeable_estimates() {
    use disktree_core::space::display_space_info;
    use disktree_core::space::test_support::seed_purgeable_estimate;
    let temp = fixture();
    // 1 GB above raw free fits under capacity on any disk that can run the
    // suite. A finished removal elsewhere in the binary drops the volume's
    // entry, so seed again until a read sees the estimate; ten tries outlast
    // the few removal tests.
    let mut seeded = false;
    let leaked = (0..10).any(|_| {
        if !seed_purgeable_estimate(temp.path(), 1_000_000_000) {
            return false;
        }
        seeded = true;
        let cached = display_space_info(temp.path()).expect("space");
        let meter = crate::meter::read(temp.path()).expect("space");
        let shown = cached.reclaimable_available().is_some();
        for space in [meter, crate::meter::refresh(temp.path()).expect("space")]
        {
            assert_eq!(
                space.native.and_then(|native| native.available),
                None,
                "{space:?} after {cached:?}"
            );
            assert_eq!(
                space.native.and_then(|native| native.used).is_some(),
                cached.native.and_then(|native| native.used).is_some(),
                "{space:?} keeps the volume's used figure"
            );
            assert!(space.total > 0 && space.available <= space.total);
        }
        shown
    });
    // Only macOS caches an estimate, and only on a volume with an identity.
    if seeded {
        assert!(leaked, "the seeded estimate was never read back");
    } else {
        eprintln!("no purgeable cache for the fixture's volume to seed");
    }
}

/// Saving a snapshot checks its spill budget against macOS's purgeable
/// estimate. A test never sends that query to `CacheDelete`: each one writes
/// about 120 log lines, and its answer lands in a cache that every test in
/// the binary reads.
#[gpui_kit::test]
fn snapshot_saves_never_ask_cachedelete_in_tests(cx: &mut TestAppContext) {
    use disktree_core::path_style::PathStyle;
    use disktree_core::snapshot::{
        SnapshotMeta, SnapshotOptions, save_snapshot,
    };
    use disktree_core::space::test_support::purgeable_system_queries;
    use disktree_core::tree::SpillBudget;
    cx.update(init);
    let temp = fixture();
    let saved = tempfile::tempdir().expect("tempdir");
    let path = saved.path().join("fixture.pwrdisk");
    let (view, cx) = view_over(temp.path(), cx);
    // With nothing cached for the volume, the check asks for an estimate,
    // unless another test seeds it first. Either way the count below covers
    // every query this process has made.
    disktree_core::space::invalidate_display_space_cache(saved.path());
    // No floor, so the save does not depend on how full this disk is; the
    // check still measures the volume first.
    let budget = SpillBudget {
        min_free_bytes: 0,
        min_free_percent: 0,
        max_free_divisor: 0,
        ..SpillBudget::default()
    };
    read(&view, cx, |app| {
        let meta = SnapshotMeta {
            root: temp.path().to_path_buf(),
            path_style: PathStyle::Native,
            options: SnapshotOptions::from(&app.options),
            scanned_at: crate::state::now_seconds(),
            scan_elapsed_ms: None,
            unreadable: 0,
        };
        let tree = app.tree.as_ref().expect("scanned tree");
        save_snapshot(tree, &meta, &path, Some(&budget)).expect("save");
    });
    assert_eq!(
        purgeable_system_queries(),
        0,
        "a test in this binary asked CacheDelete"
    );
}

// Exhaust the delayed-query model: any source transition invalidates the
// result, even if the old worker completes after a newer scan has started.
#[gpui_kit::test]
fn delayed_space_queries_obey_the_source_epoch_model(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let sampled = temp.path().to_path_buf();
    for transitions in 0_u8..32 {
        update(&view, cx, |app, cx| {
            app.root_path = if transitions & 1 == 0 {
                sampled.clone()
            } else {
                sampled.join("new-source")
            };
            app.scan_epoch = u64::from(transitions & 2 != 0);
            app.remote = (transitions & 4 != 0).then(|| "fixture-host".into());
            app.awaiting_root = transitions & 8 != 0;
            let tree =
                (transitions & 16 != 0).then(|| app.tree.take()).flatten();
            let old = SpaceInfo {
                total: 100,
                free: 10,
                available: 10,
                native: None,
            };
            let fresh = SpaceInfo {
                free: 20,
                available: 20,
                ..old
            };
            app.space = Some(old);
            app.apply_space_sample(&sampled, 0, Some(fresh), cx);
            assert_eq!(
                app.space,
                Some(if transitions == 0 { fresh } else { old }),
                "source transition mask {transitions}"
            );
            if tree.is_some() {
                app.tree = tree;
            }
        });
    }
}

#[gpui_kit::test]
fn disk_accounting_explanation_renders_for_local_sources(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    let note = cx.debug_bounds("disk-accounting").expect("accounting note");
    cx.simulate_mouse_move(note.center(), None, gpui_kit::Modifiers::default());
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    draw(cx);
    assert!(cx.debug_bounds("app-tooltip-surface").is_some());
    update(&view, cx, |app, cx| {
        app.root_path = PathBuf::from("/");
        app.disk_root = Some(PathBuf::from("/"));
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("disk-accounting").is_some());
    update(&view, cx, |app, cx| {
        app.remote = Some("fixture-host".into());
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("disk-accounting").is_none());
}

#[gpui_kit::test]
fn artifact_assessments_render_and_vm_data_stays_out_of_cleanup_filters(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    for path in [
        "target/debug/deps/libapp.rlib",
        "guest.utm/cache/state",
        "guest.vmss",
    ] {
        let path = temp.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).unwrap();
        std::fs::write(path, vec![b'x'; 200_000]).unwrap();
    }
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    for (path, shown, absent) in [
        (
            "target/debug/deps",
            "artifact-suggested",
            "artifact-detected",
        ),
        ("guest.utm", "artifact-detected", "artifact-suggested"),
        ("guest.vmss", "artifact-detected", "artifact-suggested"),
    ] {
        update(&view, cx, |app, cx| {
            let (crumbs, _) =
                app.tree().unwrap().descend(Path::new(path)).unwrap();
            app.selected = Some(crumbs);
            app.hovered = None;
            app.pointer_active = false;
            app.show_selection = true;
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds(shown).is_some(), "{path}");
        assert!(cx.debug_bounds(absent).is_none(), "{path}");
        // The status is a chip of its own, not a run of caption text.
        let status: &'static str =
            Box::leak(format!("{shown}-status").into_boxed_str());
        assert!(cx.debug_bounds(status).is_some(), "{path}");
    }
    click_on(cx, "legend-reclaimable");
    cx.run_until_parked();
    let drawn = laid_out(&view, cx);
    assert!(drawn.iter().any(|name| name == "deps"), "{drawn:?}");
    assert!(
        !drawn.iter().any(|name| name.starts_with("guest")),
        "{drawn:?}"
    );
    assert!(read(&view, cx, |app| app.marks.is_empty()));
}

/// Review repeats the VM caution where removal is approved, and only on
/// VM data: a suggested build cache carries its kind alone.
#[gpui_kit::test]
fn review_cautions_on_marked_vm_data_only(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    for path in ["target/debug/deps/libapp.rlib", "guest.vmss"] {
        let path = temp.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).unwrap();
        std::fs::write(path, vec![b'x'; 200_000]).unwrap();
    }
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    let vm = temp.path().join("guest.vmss");
    mark_paths(
        &view,
        cx,
        &[temp.path().join("target/debug/deps"), vm.clone()],
    );
    update(&view, cx, |app, cx| {
        app.screen = Screen::Review;
        cx.notify();
    });
    draw(cx);
    let at = read(&view, cx, |app| {
        app.marks.items().iter().position(|item| item.path == vm)
    })
    .expect("the VM file is marked");
    let caution = |index: usize| -> &'static str {
        Box::leak(format!("review-caution-{index}").into_boxed_str())
    };
    assert!(cx.debug_bounds(caution(at)).is_some(), "VM row cautions");
    assert!(cx.debug_bounds(caution(1 - at)).is_none(), "cache row");
    // A reminder, not a gate: both stay in the plan.
    assert_eq!(read(&view, cx, |app| app.plan().targets.len()), 2);
}

#[gpui_kit::test]
fn artifact_guidance_scrolls_above_the_pinned_free_space_meter(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let output = temp.path().join("target/debug/deps");
    std::fs::create_dir_all(&output).unwrap();
    std::fs::write(output.join("libapp.rlib"), vec![b'x'; 200_000]).unwrap();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let (crumbs, _) = app
            .tree()
            .unwrap()
            .descend(Path::new("target/debug/deps"))
            .unwrap();
        app.selected = Some(crumbs);
        app.hovered = None;
        app.pointer_active = false;
        app.show_selection = true;
        app.space = Some(SpaceInfo {
            total: 1000,
            free: 350,
            available: 350,
            native: None,
        });
        cx.notify();
    });
    for (width, height, rem) in
        [(1200., 600., 16.), (1400., 600., 24.), (1440., 900., 16.)]
    {
        cx.simulate_resize(gpui_kit::size(px(width), px(height)));
        cx.update(|window, _| window.set_rem_size(px(rem)));
        draw(cx);
        draw(cx);
        let disk = cx.debug_bounds("disk-section").unwrap();
        assert!(disk.bottom() <= px(height), "{disk:?}");
        assert!(disk.size.height >= px(rem * 4.0), "{disk:?}");
        let scroll = cx.debug_bounds("side-panel-scroll").unwrap();
        assert!(scroll.size.height > px(0.), "{scroll:?}");
        assert!(scroll.bottom() <= disk.origin.y, "{scroll:?}, {disk:?}");
        let guidance = cx.debug_bounds("artifact-suggested").unwrap();
        // Scroll just far enough to read the final guidance line without
        // moving the meter, even when the selection exceeds the viewport.
        let distance = (guidance.bottom() - scroll.bottom()).max(px(0.));
        cx.simulate_event(gpui_kit::ScrollWheelEvent {
            position: scroll.center(),
            delta: gpui_kit::ScrollDelta::Pixels(Point::new(px(0.), -distance)),
            modifiers: gpui_kit::Modifiers::none(),
            touch_phase: gpui_kit::TouchPhase::Moved,
        });
        draw(cx);
        let scrolled = cx.debug_bounds("artifact-suggested").unwrap();
        assert!(scrolled.bottom() <= scroll.bottom(), "{scrolled:?}");
        assert!(scrolled.bottom() > scroll.origin.y, "{scrolled:?}");
        assert_eq!(disk, cx.debug_bounds("disk-section").unwrap());
    }
}

/// Apparent sizes, so the assertions are about the tree and not about how the
/// filesystem rounds a small file up to a block.
fn options() -> ScanOptions {
    ScanOptions {
        apparent_size: true,
        ..ScanOptions::default()
    }
}

type Window = VisualTestContext;

/// Open a window over a real scan of `root`, without the background walk.
fn view_over<'a>(
    root: &Path,
    cx: &'a mut TestAppContext,
) -> (Entity<Disktree>, &'a mut Window) {
    let tree = scan(root, options()).expect("scan the fixture");
    let root_path = root.to_path_buf();
    let (view, cx) = cx.add_window_view(move |_, cx| {
        let mut app =
            Disktree::with_tree(root_path.clone(), tree, options(), 3, cx);
        app.removal_settings_dir = None;
        app
    });
    let focus = view.read_with(cx, |app, _| app.focus.clone());
    cx.update(|window, cx| window.focus(&focus, cx));
    (view, cx)
}

/// The fixture as an SSH session holds it. Remote paths are POSIX on every
/// client, so the root must be `/`-rooted: the temporary directory itself on
/// Unix, which keeps "nothing on disk changed" checks meaningful, and a Unix
/// path on Windows, whose temporary directory is `C:\…`.
fn remote_view_over<'a>(
    temp: &Path,
    cx: &'a mut TestAppContext,
) -> (Entity<Disktree>, &'a mut Window, PathBuf) {
    let root = if cfg!(unix) {
        temp.to_path_buf()
    } else {
        PathBuf::from("/srv/fixture")
    };
    let tree = scan(temp, options()).expect("scan the fixture");
    let root_path = root.clone();
    let (view, cx) = cx.add_window_view(move |_, cx| {
        Disktree::with_tree(root_path.clone(), tree, options(), 3, cx)
    });
    let focus = view.read_with(cx, |app, _| app.focus.clone());
    cx.update(|window, cx| window.focus(&focus, cx));
    (view, cx, root)
}

/// Complete the read-only cache preflight before exercising a native run.
fn inspect_raw(view: &Entity<Disktree>, cx: &mut Window) {
    update(view, cx, |app, cx| app.prepare_raw_inspection(cx));
    cx.run_until_parked();
}

fn draw(cx: &mut Window) {
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
}

#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn private_service_stores_draw_unavailable_and_partial_figures(
    cx: &mut TestAppContext,
) {
    use disktree_core::macos_services::{Usage, usage};
    use disktree_core::tree::{
        Draft, Metric, NodeKind, Tree, Unread, aggregate,
    };
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    assert!(cx.debug_bounds("macos-services").is_none());
    update(&view, cx, |app, cx| {
        // Replace the fixture's tree without starting a real system scan.
        let mut history = Draft::directory(".fseventsd");
        history.unread = Unread::Own;
        let mut index = Draft::directory(".Spotlight-V100");
        index
            .children
            .push(Draft::entry("store", NodeKind::File, 8192));
        index.unread = Unread::Own;
        let mut data = Draft::directory("Data");
        data.children = vec![history, index];
        let mut volumes = Draft::directory("Volumes");
        volumes.children.push(data);
        let mut system = Draft::directory("System");
        system.children.push(volumes);
        let mut root = Draft::directory("/");
        root.children.push(system);
        let mut root = Tree::from(root);
        aggregate(&mut root, Metric::Bytes);
        disktree_core::classify::classify(&mut root);
        app.tree = Some(std::sync::Arc::new(root));
        app.root_path = PathBuf::from("/");
        app.selected = None;
        app.hovered = None;
        app.options = ScanOptions::default();
        app.progress.errors = 2;
        app.progress.service_errors = 2;
        app.full_disk_access = Some(false);
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("macos-services").is_some());
    assert!(cx.debug_bounds("privacy-hint").is_none());
    read(&view, cx, |app| {
        let tree = app.tree().expect("fixture tree");
        let data = Path::new(disktree_core::space::MACOS_DATA_VOLUME);
        assert_eq!(
            usage(&app.root_path, tree, &app.options, &data.join(".fseventsd")),
            Usage::Unavailable
        );
        assert_eq!(
            usage(
                &app.root_path,
                tree,
                &app.options,
                &data.join(".Spotlight-V100")
            ),
            Usage::Incomplete(8192)
        );
    });
    update(&view, cx, |app, cx| {
        app.remote = Some("fixture-host".into());
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("macos-services").is_none());
    update(&view, cx, |app, cx| {
        app.remote = None;
        app.selected = app.tree().and_then(|tree| {
            tree.find(".Spotlight-V100").map(|(crumbs, _)| crumbs)
        });
        cx.notify();
    });
    draw(cx);
    // The guards refuse a service store, so it is never offered: the
    // inspector says why, and Space marks nothing and says so.
    assert!(cx.debug_bounds("mark-guard").is_some());
    press(cx, "space");
    assert!(read(&view, cx, |app| app.marks.is_empty()));
    assert!(read(&view, cx, |app| {
        app.notice()
            .is_some_and(|(notice, _)| notice.contains("macOS manages"))
    }));
}

#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn unreadable_service_stores_stay_quiet_without_hiding_other_privacy_errors(
    cx: &mut TestAppContext,
) {
    use disktree_core::tree::{Draft, Tree, Unread};
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let mut tree = Draft::directory(".fseventsd");
        tree.unread = Unread::Own;
        app.tree = Some(std::sync::Arc::new(Tree::from(tree)));
        app.root_path = PathBuf::from("/System/Volumes/Data/.fseventsd");
        app.selected = None;
        app.hovered = None;
        app.progress.errors = 1;
        app.progress.service_errors = 1;
        cx.notify();
    });
    for access in [None, Some(false), Some(true)] {
        update(&view, cx, |app, cx| {
            app.full_disk_access = access;
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("macos-services").is_none());
        assert!(cx.debug_bounds("privacy-hint").is_none());
    }
    update(&view, cx, |app, cx| {
        app.full_disk_access = Some(false);
        app.progress.errors += 1;
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("privacy-hint").is_some());
    assert!(cx.debug_bounds("macos-services").is_none());
}

fn press(cx: &mut Window, keys: &str) {
    cx.simulate_keystrokes(keys);
    draw(cx);
}

fn update<R>(
    view: &Entity<Disktree>,
    cx: &mut Window,
    f: impl FnOnce(&mut Disktree, &mut Context<'_, Disktree>) -> R,
) -> R {
    view.update(cx, f)
}

fn read<R>(
    view: &Entity<Disktree>,
    cx: &Window,
    f: impl FnOnce(&Disktree) -> R,
) -> R {
    view.read_with(cx, |app, _| f(app))
}

#[gpui_kit::test]
fn remote_indexing_draws_live_activity_and_the_sampled_directory(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, _| {
        app.tree = None;
        app.remote = Some("fixture-only".into());
        app.scan = Some(disktree_core::scan::ScanHandle::spawn(
            temp.path().into(),
            options(),
        ));
        app.scan_started = Some(std::time::Instant::now());
        app.progress.files = 1234;
        app.progress.bytes = 123_456;
        app.remote_progress.stage =
            disktree_core::remote_progress::Stage::Indexing;
        app.remote_progress.directory = Some(temp.path().join("junk/deeper"));
    });
    draw(cx);
    assert!(cx.debug_bounds("indexing-progress").is_some());
    assert!(cx.debug_bounds("scan-directory").is_some());
    update(&view, cx, |app, _| {
        app.scan_error = Some("fixture scan failed".into());
    });
    draw(cx);
    assert!(cx.debug_bounds("scan-error").is_some());
    assert!(cx.debug_bounds("scan-reading").is_none());
}

#[gpui_kit::test]
fn loading_values_and_paths_do_not_move_the_sidebar(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, _| {
        app.tree = None;
        app.scan = Some(disktree_core::scan::ScanHandle::spawn(
            temp.path().into(),
            options(),
        ));
        app.scan_preview =
            Some(std::sync::Arc::new(disktree_core::scan_preview::Preview {
                entries: vec![disktree_core::scan_preview::Entry {
                    name: "junk".into(),
                    bytes: 100,
                    files: 1,
                }],
                directory: Some(temp.path().join("short")),
            }));
    });
    draw(cx);
    draw(cx);
    let panel = cx.debug_bounds("indexing-progress").unwrap();
    let files = cx.debug_bounds("indexing-files").unwrap();
    let path = cx.debug_bounds("scan-directory").unwrap();
    assert!(cx.debug_bounds("scan-preview").is_some());
    assert!(cx.debug_bounds("scan-reading").is_none());
    update(&view, cx, |app, _| {
        app.options.apparent_size = false;
        app.progress.volume_used = Some(1000);
        app.progress.files = 99_999_999;
        app.progress.bytes = u64::MAX / 2;
        app.remote = Some("fixture-only".into());
        app.remote_progress.volume_used = Some(1000);
        app.remote_progress.directory = Some(PathBuf::from(
            "/a/very/long/directory/whose/text/must/not/move/the/layout",
        ));
    });
    draw(cx);
    assert_eq!(panel, cx.debug_bounds("indexing-progress").unwrap());
    assert_eq!(files, cx.debug_bounds("indexing-files").unwrap());
    assert_eq!(path, cx.debug_bounds("scan-directory").unwrap());
    update(&view, cx, |app, _| {
        app.remote = None;
        app.progress.finalizing = true;
    });
    draw(cx);
    assert_eq!(panel, cx.debug_bounds("indexing-progress").unwrap());
    let preview = cx.debug_bounds("scan-preview").unwrap();
    cx.simulate_click(preview.center(), gpui_kit::Modifiers::none());
    press(cx, "space");
    read(&view, cx, |app| {
        assert!(app.marks.is_empty());
        assert!(app.tree.is_none());
    });
    update(&view, cx, Disktree::cancel_scan);
    draw(cx);
    assert!(cx.debug_bounds("scan-preview").is_none());
    assert!(read(&view, cx, |app| app.scan_preview.is_none()));
}

#[gpui_kit::test]
fn scan_percentage_is_bounded_and_rejects_incompatible_totals(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, _| {
        app.scan = Some(disktree_core::scan::ScanHandle::spawn(
            temp.path().into(),
            options(),
        ));
        app.options.apparent_size = false;
        app.progress.volume_used = Some(1000);
        for (bytes, expected) in [(0, 0.0), (450, 0.45), (2000, 0.99)] {
            app.progress.bytes = bytes;
            assert!((app.scan_fraction().unwrap() - expected).abs() < 0.001);
        }
        let allocated = app.options.clone();
        for incompatible in [
            ScanOptions {
                apparent_size: true,
                ..allocated.clone()
            },
            ScanOptions {
                one_filesystem: false,
                ..allocated.clone()
            },
            ScanOptions {
                include_hidden: false,
                ..allocated.clone()
            },
            ScanOptions {
                follow_links: true,
                ..allocated.clone()
            },
            ScanOptions {
                max_depth: Some(1),
                ..allocated.clone()
            },
        ] {
            app.options = incompatible;
            assert!(app.scan_fraction().is_none());
        }
        app.options = allocated;
        app.progress.finalizing = true;
        assert!(app.scan_fraction().is_none());
        app.progress.finalizing = false;
        app.progress.volume_used = None;
        assert!(app.scan_fraction().is_none());
        app.remote = Some("fixture-only".into());
        app.remote_progress.volume_used = Some(1000);
        assert!((app.scan_fraction().unwrap() - 0.99).abs() < 0.001);
        app.remote_progress.stage =
            disktree_core::remote_progress::Stage::Finalizing;
        assert!(app.scan_fraction().is_none());
        app.remote = None;
        app.scan = None;
        app.progress.volume_used = Some(1000);
        assert!(app.scan_fraction().is_none());
    });
}

#[gpui_kit::test]
fn indexing_keeps_free_space_visible_in_short_zoomed_windows(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, _| {
        app.tree = None;
        app.scan = Some(disktree_core::scan::ScanHandle::spawn(
            temp.path().into(),
            options(),
        ));
        app.options.apparent_size = false;
        app.progress.volume_used = Some(1000);
        app.progress.bytes = 650;
        app.space = Some(SpaceInfo {
            total: 1000,
            free: 350,
            available: 350,
            native: None,
        });
    });
    for (width, height, rem) in
        [(1200., 700., 20.), (1400., 600., 24.), (1440., 900., 16.)]
    {
        cx.simulate_resize(gpui_kit::size(px(width), px(height)));
        cx.update(|window, _| window.set_rem_size(px(rem)));
        draw(cx);
        draw(cx);
        let disk = cx.debug_bounds("disk-section").unwrap();
        assert!(
            disk.bottom() <= px(height),
            "{width}×{height}, {rem}: {disk:?}"
        );
        assert!(disk.size.height >= px(rem * 4.0), "{disk:?}");
        let scroll = cx.debug_bounds("side-panel-scroll").unwrap();
        assert!(scroll.bottom() <= disk.origin.y, "{scroll:?}, {disk:?}");
        let progress = cx.debug_bounds("indexing-progress").unwrap();
        cx.simulate_event(gpui_kit::ScrollWheelEvent {
            position: scroll.center(),
            delta: gpui_kit::ScrollDelta::Pixels(Point::new(
                px(0.),
                px(-1000.),
            )),
            modifiers: gpui_kit::Modifiers::none(),
            touch_phase: gpui_kit::TouchPhase::Moved,
        });
        draw(cx);
        let scrolled = cx.debug_bounds("indexing-progress").unwrap();
        if progress.bottom() > scroll.bottom() {
            assert!(scrolled.origin.y < progress.origin.y);
        }
        // The stop button is the last progress row; it must be reachable.
        assert!(
            scrolled.bottom() <= scroll.bottom(),
            "{width}×{height}, rem {rem}: {scrolled:?}, viewport {scroll:?}"
        );
        assert!(scrolled.bottom() > scroll.origin.y, "{scrolled:?}");
        assert_eq!(disk, cx.debug_bounds("disk-section").unwrap());
        update(&view, cx, |app, _| app.progress.finalizing = true);
        draw(cx);
        assert_eq!(disk, cx.debug_bounds("disk-section").unwrap());
        update(&view, cx, |app, _| app.progress.finalizing = false);
    }
}

#[gpui_kit::test]
fn narrow_indexing_keeps_a_preview_and_compact_progress_in_bounds(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, _| {
        app.tree = None;
        app.scan = Some(disktree_core::scan::ScanHandle::spawn(
            temp.path().into(),
            options(),
        ));
        app.scan_preview =
            Some(std::sync::Arc::new(disktree_core::scan_preview::Preview {
                entries: vec![disktree_core::scan_preview::Entry {
                    name: "junk".into(),
                    bytes: 100,
                    files: 1,
                }],
                directory: None,
            }));
    });
    cx.simulate_resize(gpui_kit::size(px(900.), px(600.)));
    cx.update(|window, _| window.set_rem_size(px(28.)));
    draw(cx);
    draw(cx);
    let compact = cx.debug_bounds("indexing-compact").unwrap();
    assert!(compact.origin.x >= px(0.) && compact.right() <= px(900.));
    assert!(compact.origin.y >= px(0.) && compact.bottom() <= px(600.));
    let preview = cx.debug_bounds("scan-preview").unwrap();
    assert!(preview.size.height > px(50.), "{preview:?}");
    assert!(preview.bottom() <= compact.origin.y, "{preview:?}");
}

#[gpui_kit::test]
fn startup_chooser_never_scans_before_explicit_acceptance(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let (view, cx) =
        cx.add_window_view(|_, cx| Disktree::choose(options(), 3, None, cx));
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds("choose-root-idle").is_some());
    assert!(cx.debug_bounds("source-switch").is_some());
    read(&view, cx, |app| {
        assert!(app.awaiting_root);
        assert_eq!(app.scan_epoch, 0);
        assert!(app.scan.is_none() && app.remote_scan.is_none());
    });
    press(cx, "escape");
    assert!(!read(&view, cx, |app| app.volumes_open));
    press(cx, "r");
    assert!(read(&view, cx, |app| app.volumes_open
        && app.awaiting_root
        && app.scan.is_none()));
}

#[gpui_kit::test]
fn title_brand_opens_source_picker(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let brand = cx.debug_bounds("strip-brand").expect("title brand");
    cx.simulate_click(brand.center(), gpui_kit::Modifiers::none());
    draw(cx);
    assert!(read(&view, cx, |app| app.volumes_open));
    assert!(cx.debug_bounds("source-picker").is_some());
}

#[gpui_kit::test]
fn entering_a_directory_scans_only_that_explicit_root(cx: &mut TestAppContext) {
    cx.update(init);
    let selected = fixture();
    let other = fixture();
    let (view, cx) =
        cx.add_window_view(|_, cx| Disktree::choose(options(), 3, None, cx));
    cx.run_until_parked();
    update(&view, cx, |app, _| {
        app.volumes = vec![Volume {
            point: other.path().into(),
            device: None,
            space: None,
        }];
        app.volumes_loading = false;
    });
    draw(cx);
    let input = cx.debug_bounds("source-path").expect("path editor");
    cx.simulate_click(input.center(), gpui_kit::Modifiers::none());
    cx.simulate_input(selected.path().to_str().unwrap());
    assert_eq!(
        update(&view, cx, |app, cx| app
            .picker_path
            .as_ref()
            .unwrap()
            .read(cx)
            .value()
            .to_string()),
        selected.path().to_str().unwrap()
    );
    press(cx, "enter");
    assert_eq!(
        read(&view, cx, |app| app.root_path.clone()),
        dunce::canonicalize(selected.path()).unwrap()
    );
    assert!(!read(&view, cx, |app| app.awaiting_root || app.volumes_open));
    finish_scan(&view, cx);
}

#[gpui_kit::test]
fn invalid_ssh_input_does_not_start_a_scan_or_change_the_source(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let (view, cx) =
        cx.add_window_view(|_, cx| Disktree::choose(options(), 3, None, cx));
    cx.run_until_parked();
    draw(cx);
    choose_ssh(cx);
    let input = cx.debug_bounds("source-host").expect("host editor");
    cx.simulate_click(input.center(), gpui_kit::Modifiers::none());
    cx.simulate_input("invalid host");
    press(cx, "enter");
    read(&view, cx, |app| {
        assert!(app.volumes_error.is_some());
        assert!(app.remote.is_none());
        assert!(app.scan.is_none() && app.remote_scan.is_none());
        assert_eq!(app.scan_epoch, 0);
    });
    press(cx, "escape");
    assert!(!read(&view, cx, |app| app.volumes_open));
}

#[gpui_kit::test]
fn switching_from_remote_to_local_clears_machine_specific_marks(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let target = fixture();
    let (view, cx, root) = remote_view_over(temp.path(), cx);
    let junk = PathStyle::Posix.join(&root, "junk");
    update(&view, cx, |app, cx| {
        app.remote = Some("old-source".into());
        app.remote_identity = Some(disktree_core::identity::HostIdentity {
            hostname: "old-source".into(),
            machine_id: None,
        });
        let crumbs = app.crumbs_for_path(&junk).unwrap();
        app.select(Some(crumbs), cx);
        app.toggle_mark_selected(cx);
        assert!(!app.marks.is_empty());
        app.volumes_open = true;
        app.volumes_source = None;
        app.choose_source_root(target.path().to_path_buf(), cx);
        assert!(app.remote.is_none() && app.remote_identity.is_none());
        assert!(app.marks.is_empty());
        assert!(app.tree.is_none());
    });
    finish_scan(&view, cx);
}

#[gpui_kit::test]
fn chooser_fits_a_small_window_at_large_interface_zoom(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let (_, cx) =
        cx.add_window_view(|_, cx| Disktree::choose(options(), 3, None, cx));
    cx.run_until_parked();
    cx.simulate_resize(gpui_kit::size(px(900.), px(600.)));
    for rem in [16., 28., 32.] {
        cx.update(|window, _| window.set_rem_size(px(rem)));
        draw(cx);
        let bounds = cx
            .debug_bounds("source-picker")
            .expect("scrollable chooser");
        assert!(bounds.size.width > px(200.), "{bounds:?}");
        assert!(
            bounds.origin.x >= px(0.) && bounds.right() <= px(900.),
            "{bounds:?}"
        );
        assert!(
            bounds.origin.y >= px(0.) && bounds.bottom() <= px(600.),
            "{bounds:?}"
        );
    }
}

#[gpui_kit::test]
fn editing_a_host_never_retargets_an_existing_scan(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, Disktree::open_volumes);
    cx.run_until_parked();
    draw(cx);
    let before = read(&view, cx, |app| app.scan_epoch);
    choose_ssh(cx);
    let input = cx.debug_bounds("source-host").unwrap();
    cx.simulate_click(input.center(), gpui_kit::Modifiers::none());
    cx.simulate_input("new-host-not-connected");
    update(&view, cx, |app, cx| {
        app.choose_source_root(temp.path().into(), cx);
        assert!(app.picker_error.is_some());
        assert!(app.remote.is_none());
        assert_eq!(app.scan_epoch, before);
        assert!(app.tree.is_some());
    });
    press(cx, "escape");
    assert!(!read(&view, cx, |app| app.volumes_open));
}

#[gpui_kit::test]
fn a_directory_error_can_be_corrected_without_reconnecting(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) =
        cx.add_window_view(|_, cx| Disktree::choose(options(), 3, None, cx));
    cx.run_until_parked();
    update(&view, cx, |app, cx| {
        app.choose_source_root(PathBuf::from("relative"), cx);
        assert!(app.picker_error.is_some());
        assert!(app.awaiting_root);
        app.choose_source_root(temp.path().into(), cx);
        assert!(app.picker_error.is_none());
        assert!(!app.awaiting_root);
    });
    finish_scan(&view, cx);
}

#[gpui_kit::test]
fn stale_local_discovery_cannot_overwrite_a_new_source_error(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let (view, cx) =
        cx.add_window_view(|_, cx| Disktree::choose(options(), 3, None, cx));
    // The old discovery is still queued. The new host fails validation
    // without any network connection; only its error may remain.
    update(&view, cx, |app, cx| {
        app.load_volume_source(Some("-invalid".into()), cx);
    });
    cx.run_until_parked();
    draw(cx);
    read(&view, cx, |app| {
        assert_eq!(app.volumes_source.as_deref(), Some("-invalid"));
        assert!(app.volumes_error.is_some());
        assert!(app.volumes.is_empty());
        assert!(app.remote.is_none());
    });
    update(&view, cx, |app, cx| {
        app.close_volumes(cx);
        assert!(!app.poll_roots_once(1, cx));
    });
}

#[gpui_kit::test]
fn remote_root_acceptance_never_stats_the_path_locally(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    // A Unix host sends a POSIX root on every client. Its absence here
    // proves that accepting it skips local directory validation.
    let remote_root = if cfg!(unix) {
        temp.path().join("only-on-the-remote-host")
    } else {
        PathBuf::from("/srv/pwrdisk-fixture/only-on-the-remote-host")
    };
    assert!(
        PathStyle::Posix.is_absolute(&remote_root) && !remote_root.exists()
    );
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let crumbs = app.crumbs_for_path(&temp.path().join("junk")).unwrap();
        app.select(Some(crumbs), cx);
        app.toggle_mark_selected(cx);
        app.volumes_open = true;
        // An intentionally invalid SSH destination ensures acceptance cannot
        // contact any machine. The listing is a decoded fixture, not a walk.
        app.volumes_source = Some("-test-fixture".into());
        app.finish_volume_listing(
            Ok((
                vec![Volume {
                    point: remote_root.clone(),
                    device: Some("/dev/remote-disk".into()),
                    space: None,
                }],
                None,
            )),
            &[],
            cx,
        );
    });
    draw(cx);
    update(&view, cx, |app, cx| {
        app.choose_volume(cx);
        assert_eq!(app.remote.as_deref(), Some("-test-fixture"));
        assert_eq!(app.root_path, remote_root);
        assert!(app.picker_error.is_none());
        assert!(app.marks.is_empty() && app.remote_identity.is_none());
        assert!(
            app.tree.is_none()
                && app.scan.is_none()
                && app.remote_scan.is_none()
        );
        assert!(
            app.scan_error
                .as_ref()
                .is_some_and(|error| error.contains("invalid SSH"))
        );
    });
}

#[gpui_kit::test]
fn repointing_an_ssh_alias_never_reuses_old_machine_marks(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx, root) = remote_view_over(temp.path(), cx);
    let junk = PathStyle::Posix.join(&root, "junk");
    update(&view, cx, |app, cx| {
        let old = disktree_core::identity::HostIdentity {
            hostname: "same-name".into(),
            machine_id: Some("machine-a".into()),
        };
        app.remote = Some("stable-alias".into());
        app.update_remote_identity(Some(old.clone()), cx);
        let crumbs = app.crumbs_for_path(&junk).unwrap();
        app.select(Some(crumbs), cx);
        app.toggle_mark_selected(cx);
        app.update_remote_identity(Some(old.clone()), cx);
        assert!(!app.marks.is_empty(), "same machine keeps its marks");
        app.update_remote_identity(
            Some(disktree_core::identity::HostIdentity {
                hostname: old.hostname,
                machine_id: Some("machine-b".into()),
            }),
            cx,
        );
        assert!(app.marks.is_empty(), "same alias is not proof of identity");
        app.toggle_mark_selected(cx);
        assert!(!app.marks.is_empty());
        app.update_remote_identity(None, cx);
        assert!(app.marks.is_empty(), "lost identity also fails closed");
    });
}

#[gpui_kit::test]
fn remote_review_never_deletes_even_through_direct_actions(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx, root) = remote_view_over(temp.path(), cx);
    let junk = PathStyle::Posix.join(&root, "junk");
    update(&view, cx, |app, cx| {
        app.remote = Some("dev".into());
        let crumbs = app.crumbs_for_path(&junk).unwrap();
        app.select(Some(crumbs), cx);
        app.toggle_mark_selected(cx);
        app.screen = Screen::Review;
    });
    draw(cx);
    press(cx, "enter");
    press(cx, "p");
    press(cx, "m");
    update(&view, cx, |app, cx| {
        app.commit(false, cx);
        app.confirm_delete(cx);
        app.begin_removal(cx);
        assert!(!app.confirm_open);
        assert!(app.run.is_none());
        assert_eq!(app.screen, Screen::Review);
        let selection = app.plan();
        assert_eq!(selection.targets.len(), 1);
        assert!(selection.bytes() > 0);
        assert_eq!(selection.reclaim(), 0);
        assert_eq!(selection.foreign(), 0);
        assert_eq!(selection.unattributed(), selection.bytes());
        app.open_volumes(cx);
        app.restart_as_administrator(cx);
        assert!(!app.volumes_open);
        assert!(!app.restarting);
    });
    draw(cx);
    assert!(temp.path().join("junk/blob.bin").exists());
    assert!(temp.path().join("keep/notes.txt").exists());
}

/// A scan that failed or was stopped leaves no walk and no tree, so "Worth
/// a look" must not go on waiting for one that is not coming.
#[gpui_kit::test]
fn a_scan_that_ended_without_a_tree_is_not_waited_for(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let saved_tree = read(&view, cx, |app| app.tree.clone());

    update(&view, cx, |app, _| {
        app.tree = None;
        app.insights.clear();
        app.scan = Some(disktree_core::scan::ScanHandle::spawn(
            temp.path().into(),
            options(),
        ));
    });
    draw(cx);
    assert!(cx.debug_bounds("insights-waiting").is_some());
    assert!(cx.debug_bounds("insights-unscanned").is_none());
    assert!(cx.debug_bounds("insights-none").is_none());

    // Failed scan with no tree.
    update(&view, cx, |app, _| {
        if let Some(scan) = app.scan.take() {
            scan.cancel();
        }
        app.scan_error = Some("fixture scan failed".into());
    });
    draw(cx);
    assert!(cx.debug_bounds("scan-error").is_some(), "it says so");
    assert!(cx.debug_bounds("insights-waiting").is_none());
    assert!(
        cx.debug_bounds("insights-unscanned").is_some(),
        "no scan is left to wait for"
    );

    // Stopped/cancelled scan with no tree.
    update(&view, cx, |app, _| {
        app.scan_error = None;
        app.progress.cancelled = true;
    });
    draw(cx);
    assert!(cx.debug_bounds("insights-waiting").is_none());
    assert!(
        cx.debug_bounds("insights-unscanned").is_some(),
        "stopped scan with no tree is not waited for"
    );

    // Completed scan with a tree and no suggestions.
    update(&view, cx, |app, _| {
        app.progress.cancelled = false;
        app.tree = saved_tree;
        app.insights.clear();
    });
    draw(cx);
    assert!(cx.debug_bounds("insights-none").is_some());
    assert!(cx.debug_bounds("insights-waiting").is_none());
    assert!(cx.debug_bounds("insights-unscanned").is_none());
}

#[gpui_kit::test]
fn a_failed_remote_scan_stops_showing_the_reading_screen(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, _| {
        app.tree = None;
        app.scan = None;
        app.remote = Some("dev".into());
        app.scan_error =
            Some("SSH dev: Permission denied (publickey,password).".into());
    });
    draw(cx);
    assert!(cx.debug_bounds("scan-error").is_some());
    assert!(cx.debug_bounds("scan-reading").is_none());
}

#[gpui_kit::test]
fn the_window_draws_a_treemap_with_tiles(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let bounds: Bounds<Pixels> =
        cx.debug_bounds("disktree-root").expect("root element");
    assert!(bounds.size.width > px(0.) && bounds.size.height > px(0.));

    let (size, tiles) = update(&view, cx, |app, _| {
        (
            app.treemap_size.get(),
            app.layout().map_or_default(<[Tile]>::len),
        )
    });
    assert!(size.width > px(0.), "treemap width {size:?}");
    assert!(size.height > px(0.), "treemap height {size:?}");
    assert!(tiles >= 3, "tiles laid out: {tiles}");
}

#[gpui_kit::test]
fn the_first_scan_shows_what_it_is_doing_then_the_treemap(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let root = temp.path().to_path_buf();
    // Through the real constructor, so this is the path every first run takes.
    let (view, cx) =
        cx.add_window_view(move |_, cx| Disktree::new(root, options(), 3, cx));
    draw(cx);

    // Nothing is known yet, so the viewport counts the walk instead of showing
    // an empty mosaic.
    assert!(read(&view, cx, |app| app.tree().is_none()));
    assert!(cx.debug_bounds("disktree-root").is_some());

    finish_scan(&view, cx);
    draw(cx);

    let (tiles, selected, hidden_present) = update(&view, cx, |app, _| {
        (
            app.layout().map_or_default(<[Tile]>::len),
            app.selected.is_some(),
            app.tree().is_some_and(|tree| {
                tree.children().iter().any(|c| c.name().starts_with('.'))
            }),
        )
    });
    assert!(tiles >= 3, "tiles after the scan: {tiles}");
    assert!(
        selected,
        "the largest entry is selected for the selection line"
    );
    assert!(hidden_present, "hidden directories are part of the tree");
}

#[gpui_kit::test]
fn keys_walk_the_tree_and_mark_what_is_selected(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    // Largest first: .cache holds the biggest file.
    let (selected, name) = read(&view, cx, |app| {
        (
            app.selected.clone(),
            app.node_at(&[0]).map(|node| node.name().to_string()),
        )
    });
    assert_eq!(selected, Some(vec![0]));
    assert_eq!(name.as_deref(), Some(".cache"));

    press(cx, "space");
    let (marks, bytes) =
        read(&view, cx, |app| (app.marks.len(), app.plan().bytes()));
    assert_eq!(marks, 1);
    assert_eq!(bytes, 300_000, "the whole hidden directory");

    // Enter descends, Escape comes back out.
    press(cx, "enter");
    assert!(!read(&view, cx, |app| app.crumbs.is_empty()));
    press(cx, "escape");
    press(cx, "escape");
    assert!(read(&view, cx, |app| app.crumbs.is_empty()));

    // Space twice more leaves the mark as it was.
    press(cx, "space");
    press(cx, "space");
    let marks = read(&view, cx, |app| app.marks.items().to_vec());
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].bytes, 300_000);
}

#[gpui_kit::test]
fn a_permanent_deletion_asks_in_an_alert_dialog_then_removes(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    // Mark "junk" directly, which is what clicking its tile would do, and
    // choose the permanent path: the trash path would reach the real trash.
    update(&view, cx, |app, cx| {
        app.removal_mode = RemovalMode::Permanent;
        let junk = app
            .tree()
            .and_then(|tree| {
                tree.children()
                    .iter()
                    .position(|child| child.name() == "junk")
                    .map(|index| vec![index])
            })
            .expect("the junk directory");
        app.select(Some(junk.clone()), cx);
        app.toggle_mark(&junk, cx);
        assert_eq!(app.plan().bytes(), 300_000);
    });

    press(cx, "c");
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Review);

    // Enter on the review screen opens the alert dialog; nothing is deleted.
    press(cx, "enter");
    assert!(read(&view, cx, |app| app.confirm_open));
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Review);
    assert!(
        temp.path().join("junk").exists(),
        "nothing has happened yet"
    );

    // Enter in the dialog is its confirm action.
    press(cx, "enter");
    assert!(!read(&view, cx, |app| app.confirm_open));
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Running);

    // The removal runs on a real worker thread, so the test drives the same
    // poll the UI's ticker drives rather than waiting on the test clock.
    let epoch = read(&view, cx, |app| app.run_epoch);
    let mut finished = false;
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        finished = update(&view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            app.screen == Screen::Done
        });
        if finished {
            break;
        }
    }
    assert!(finished, "the removal finished");
    draw(cx);

    let summary = read(&view, cx, |app| app.run_list.totals());
    assert_eq!(summary.removed, 1, "{summary:?}");
    assert_eq!(summary.failed, 0, "{summary:?}");
    assert!(
        read(&view, cx, |app| app.marks.is_empty()),
        "the list clears after the run"
    );
    assert!(!temp.path().join("junk").exists(), "junk is gone");
    assert!(
        temp.path().join("keep/notes.txt").exists(),
        "an unmarked directory is untouched"
    );
    assert!(
        temp.path().join(".cache/blob.bin").exists(),
        "an unmarked hidden directory is untouched"
    );
}

/// A path missing at confirmation contributes no allocation or authority
/// even if another process recreates it while the dialog is open.
#[gpui_kit::test]
fn review_omits_gone_marks_and_requires_consent_for_replacements(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let gone = temp.path().join("junk");
    let present = temp.path().join("keep");

    update(&view, cx, |app, cx| {
        for name in ["junk", "keep"] {
            let crumbs = child_crumbs(app, &[], name);
            app.toggle_mark(&crumbs, cx);
        }
        app.removal_mode = RemovalMode::Permanent;
        app.open_review(cx);
    });
    cx.run_until_parked();
    std::fs::remove_dir_all(&gone).unwrap();
    update(&view, cx, |app, cx| {
        let plan = app.plan();
        assert_eq!(plan.targets.len(), 1);
        assert_eq!(plan.targets[0].path, present);
        assert_eq!(plan.blocked.len(), 1);
        assert_eq!(plan.blocked[0].path, gone);
        assert_eq!(plan.blocked[0].reason, "Already gone");
        assert_eq!(plan.bytes(), 1_000);
        app.commit(false, cx);
        assert!(app.confirm_open, "{:?}", app.notice());
    });

    std::fs::create_dir(&gone).unwrap();
    std::fs::write(gone.join("replacement"), b"preserve me").unwrap();
    update(&view, cx, |app, cx| {
        app.confirm_delete(cx);
        assert!(app.run.is_none());
        assert_eq!(app.screen, Screen::Review);
    });
    assert_eq!(
        std::fs::read(gone.join("replacement")).unwrap(),
        b"preserve me"
    );
    assert!(present.join("notes.txt").is_file());
}

/// The permanent dialog keeps the scope it presented. The immediate
/// Trash action must likewise reject additions to the rendered Review.
#[gpui_kit::test]
fn removal_buttons_use_the_presented_review_scope(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let gone = temp.path().join("junk");
    let moved = temp.path().join("moved");

    update(&view, cx, |app, cx| {
        for name in ["junk", "keep"] {
            let crumbs = child_crumbs(app, &[], name);
            app.toggle_mark(&crumbs, cx);
        }
        app.removal_mode = RemovalMode::Permanent;
        app.open_review(cx);
    });
    cx.run_until_parked();
    draw(cx);
    update(&view, cx, |app, cx| app.commit(false, cx));
    std::fs::rename(&gone, &moved).unwrap();
    draw(cx);
    read(&view, cx, |app| {
        assert_eq!(app.plan().targets.len(), 1);
        assert_eq!(app.confirm_plan.as_ref().unwrap().targets.len(), 2);
    });
    update(&view, cx, |app, cx| {
        app.cancel_delete(cx);
        app.removal_mode = RemovalMode::Trash;
    });
    draw(cx);
    std::fs::rename(&moved, &gone).unwrap();
    update(&view, cx, |app, cx| {
        // Run the activation without ever using the host Trash, even if
        // the scope check regresses.
        app.restarting = true;
        app.commit(false, cx);
        let (notice, _) = app.notice().expect("selection change notice");
        assert!(notice.contains("selection changed"), "{notice}");
        assert!(app.run.is_none());
    });
}

#[gpui_kit::test]
fn missing_cache_marks_do_not_route_review_and_can_still_be_exported(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let payload = npm_cache(temp.path());
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        for path in [&payload, &temp.path().join("keep")] {
            let crumbs = app.crumbs_for_path(path).expect("scanned item");
            app.toggle_mark(&crumbs, cx);
        }
        app.removal_mode = RemovalMode::Permanent;
    });
    std::fs::remove_file(&payload).unwrap();
    update(&view, cx, Disktree::open_review);
    cx.run_until_parked();
    draw(cx);
    update(&view, cx, |app, cx| {
        assert_eq!(app.removal_mode, RemovalMode::Permanent);
        assert_eq!(app.plan().targets.len(), 1);
        assert!(app.raw_inspection_hint().is_none());
        app.unmark(&temp.path().join("keep"), cx);
        assert!(app.plan().is_empty());
        assert_eq!(app.export_text(false).unwrap().1, 1);
    });
    draw(cx);
    click_on(cx, "export");
    assert!(read(&view, cx, |app| app.export_menu_open));
}

/// A subdivided directory keeps a band at the top for its own name, and its
/// children start below it. That is what makes the inner tiles selectable: the
/// parent's name never covers them.
#[gpui_kit::test]
fn a_parents_name_gets_its_own_band_above_its_children(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let (band, lowest_child_top, bands_in_mosaic) =
        update(&view, cx, |app, _| {
            let tiles = app.layout().map_or_default(<[Tile]>::to_vec);
            let parent = tiles
                .iter()
                .find(|tile| tile.crumbs() == [1])
                .expect("the junk directory");
            let band = parent
                .header
                .expect("junk is subdivided, so it keeps a band");
            let children_top = tiles
                .iter()
                .filter(|tile| {
                    tile.crumbs().starts_with(&[1]) && tile.crumbs().len() > 1
                })
                .map(|tile| tile.rect.y)
                .fold(f32::INFINITY, f32::min);
            let mosaic = app.prepare();
            let bands_in_mosaic = mosaic
                .labels
                .iter()
                .filter(|label| label.header.is_some())
                .count();
            (band, children_top, bands_in_mosaic)
        });

    assert!(
        lowest_child_top >= band.bottom() - f32::EPSILON,
        "children start at {} but the band ends at {}",
        lowest_child_top,
        band.bottom()
    );
    assert!(
        band.h >= 8.0,
        "a band has to be tall enough to read: {}",
        band.h
    );
    assert!(
        bands_in_mosaic >= 1,
        "the parent's own label is placed in a band"
    );
}

#[gpui_kit::test]
fn hovering_reports_the_tile_under_the_pointer(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let (origin, biggest, centre) = update(&view, cx, |app, _| {
        // A leaf tile, so "the deepest tile under the pointer" is unambiguous.
        let biggest = app
            .layout()
            .and_then(|tiles| {
                tiles
                    .iter()
                    .filter(|tile| {
                        let crumbs = tile.crumbs();
                        !tiles.iter().any(|other| {
                            other.crumbs().len() > crumbs.len()
                                && other.crumbs().starts_with(crumbs)
                        })
                    })
                    .max_by(|left, right| {
                        left.rect.area().total_cmp(&right.rect.area())
                    })
                    .map(|tile| tile.crumbs().to_vec())
            })
            .expect("a tile to hover");
        let rect = app.tile_rect(&biggest).expect("a rectangle");
        let screen = app.view.project(rect);
        (
            app.treemap_origin.get(),
            biggest,
            (screen.x + screen.w / 2.0, screen.y + screen.h / 2.0),
        )
    });

    let (x, y) = centre;
    cx.simulate_mouse_move(
        Point::new(origin.x + px(x), origin.y + px(y)),
        None,
        gpui_kit::Modifiers::default(),
    );
    draw(cx);

    let hovered = read(&view, cx, |app| app.hovered.clone());
    assert_eq!(hovered.as_deref(), Some(biggest.as_slice()));
}

/// Press the left button over the drawn tile for `path`, as the
/// `count`th press of a click sequence, and draw the frame after it.
fn press_on(
    view: &Entity<Disktree>,
    cx: &mut Window,
    path: &Path,
    count: usize,
) {
    let at = update(view, cx, |app, _| {
        let crumbs = app.crumbs_for_path(path).expect("a path in the tree");
        let rect = app.tile_rect(&crumbs).expect("the tile is drawn");
        let screen = app.view.project(rect);
        let (x, y) = (screen.x + screen.w / 2.0, screen.y + screen.h / 2.0);
        assert_eq!(
            app.tile_at(x, y),
            Some(crumbs),
            "the press lands on that tile"
        );
        let origin = app.treemap_origin.get();
        Point::new(origin.x + px(x), origin.y + px(y))
    });
    cx.simulate_event(gpui_kit::MouseDownEvent {
        button: gpui_kit::MouseButton::Left,
        position: at,
        modifiers: gpui_kit::Modifiers::none(),
        click_count: count,
        first_mouse: false,
    });
    cx.simulate_event(gpui_kit::MouseUpEvent {
        button: gpui_kit::MouseButton::Left,
        position: at,
        modifiers: gpui_kit::Modifiers::none(),
        click_count: count,
    });
    draw(cx);
}

/// Where the window is and what is selected, as paths.
fn place(view: &Entity<Disktree>, cx: &Window) -> (PathBuf, Option<PathBuf>) {
    read(view, cx, |app| {
        (
            app.current_path(),
            app.selected
                .as_deref()
                .and_then(|crumbs| app.path_at(crumbs)),
        )
    })
}

#[gpui_kit::test]
fn a_double_click_on_a_nested_tile_opens_it(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let more = temp.path().join("junk/deeper/more.bin");

    // Press 1 selects the deepest tile under the pointer and opens nothing.
    press_on(&view, cx, &more, 1);
    assert_eq!(
        place(&view, cx),
        (temp.path().to_path_buf(), Some(more.clone()))
    );

    // Press 2 opens what was clicked: a file opens the folder holding it,
    // two levels down, with the file still selected.
    press_on(&view, cx, &more, 2);
    assert_eq!(
        place(&view, cx),
        (temp.path().join("junk/deeper"), Some(more.clone())),
        "straight to the clicked tile's folder"
    );

    // A triple click is still the same gesture.
    press_on(&view, cx, &more, 3);
    assert_eq!(place(&view, cx).0, temp.path().join("junk/deeper"));

    // A new click on the selection has nothing further to open.
    press_on(&view, cx, &more, 1);
    assert_eq!(
        place(&view, cx),
        (temp.path().join("junk/deeper"), Some(more))
    );
}

#[gpui_kit::test]
fn a_double_click_on_the_selection_opens_once(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let more = temp.path().join("junk/deeper/more.bin");

    // Click once: it is selected, and the hover card says what a second
    // click does.
    press_on(&view, cx, &more, 1);
    let opens = update(&view, cx, |app, _| {
        app.hovered = app.selected.clone();
        app.click_opens_hovered()
    });
    assert!(opens, "a click on the selection opens");

    // Then double-click it. Press 1 opens it; press 2 lands on what press 1
    // opened and used to open whatever was under it there.
    press_on(&view, cx, &more, 1);
    assert_eq!(place(&view, cx).0, temp.path().join("junk/deeper"));
    let opened = read(&view, cx, |app| app.crumbs.clone());
    cx.simulate_event(gpui_kit::MouseDownEvent {
        button: gpui_kit::MouseButton::Left,
        position: read(&view, cx, |app| {
            let origin = app.treemap_origin.get();
            let size = app.treemap_size.get();
            Point::new(
                origin.x + size.width / 2.0,
                origin.y + size.height / 2.0,
            )
        }),
        modifiers: gpui_kit::Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });
    draw(cx);
    assert_eq!(
        read(&view, cx, |app| app.crumbs.clone()),
        opened,
        "the second press of the gesture is ignored"
    );
}

/// The rule, for every tile a click can land on: an opening click shows the
/// clicked tile when it is a directory with something in it, else the
/// nearest folder holding it, however deep it is drawn. The filesystem is
/// the oracle, not the layout.
#[gpui_kit::test]
fn an_opening_click_shows_the_tile_that_was_clicked(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    // Deep enough that the default depth draws `deep/a/b` as a leaf.
    for (path, bytes) in [
        ("deep/a/b/c/one.bin", 400_000_usize),
        ("deep/a/b/two.bin", 50_000),
    ] {
        let file = temp.path().join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(&file, vec![b'x'; bytes]).expect("write");
    }
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    // Every drawn tile whose own centre a press lands on.
    let clickable: Vec<PathBuf> = update(&view, cx, |app, _| {
        let tiles: Vec<Vec<usize>> = app
            .layout()
            .expect("a layout")
            .iter()
            .filter(|tile| {
                matches!(
                    tile.kind,
                    disktree_core::treemap::TileKind::Node { .. }
                )
            })
            .map(|tile| tile.crumbs().to_vec())
            .collect();
        let mut paths = Vec::new();
        for crumbs in tiles {
            let Some(rect) = app.tile_rect(&crumbs) else {
                continue;
            };
            let screen = app.view.project(rect);
            let centre = (screen.x + screen.w / 2.0, screen.y + screen.h / 2.0);
            if app.tile_at(centre.0, centre.1).as_ref() == Some(&crumbs) {
                paths.extend(app.path_at(&crumbs));
            }
        }
        paths
    });
    assert!(
        clickable.iter().any(|path| path.ends_with("deep/a/b")),
        "a directory is drawn as a leaf: {clickable:?}"
    );

    let opens = |path: &Path| {
        path.ancestors()
            .take_while(|ancestor| *ancestor != temp.path())
            .find(|ancestor| {
                std::fs::read_dir(ancestor)
                    .is_ok_and(|mut entries| entries.next().is_some())
            })
            .map_or_else(|| temp.path().to_path_buf(), Path::to_path_buf)
    };
    for path in clickable {
        update(&view, cx, |app, cx| app.go_to(Vec::new(), cx));
        draw(cx);
        press_on(&view, cx, &path, 1);
        press_on(&view, cx, &path, 1);
        assert_eq!(
            place(&view, cx),
            (opens(&path), Some(path.clone())),
            "an opening click on {path:?}"
        );
    }
}

/// Mid-zoom the level being left never costs the new level a name: every
/// name the settled frame shows is drawn, after (so over) the old level's.
#[gpui_kit::test]
fn the_level_left_never_takes_the_new_levels_names(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    // A neighbour smaller than the folder entered, but still labelled: by
    // area alone its name would sort among the new level's.
    std::fs::write(temp.path().join("small.bin"), vec![b'x'; 60_000])
        .expect("write");
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    cx.update(|_, cx| cx.set_reduce_motion(false));
    let more = temp.path().join("junk/deeper/more.bin");
    update(&view, cx, |app, cx| {
        let crumbs = app.crumbs_for_path(&more).expect("in the tree");
        app.select(Some(crumbs), cx);
        app.descend(cx);
        let texts = |labels: Vec<crate::state::Label>| -> Vec<String> {
            labels.into_iter().map(|label| label.text).collect()
        };
        assert!(app.transition.is_some(), "with motion");
        let mid = texts(app.prepare().labels);
        app.transition = None;
        let settled = texts(app.prepare().labels);
        assert!(!settled.is_empty());
        assert!(
            mid.len() > settled.len(),
            "the old level is labelled too: {mid:?}"
        );
        assert!(
            mid.ends_with(&settled),
            "the new level's names, last: {mid:?} vs {settled:?}"
        );
    });
}

/// Going in is one camera move: on its first frame the level being left is
/// still drawn around the tile that grows out of it, rather than vanishing.
#[gpui_kit::test]
fn the_level_left_is_drawn_while_the_clicked_tile_grows(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    cx.update(|_, cx| cx.set_reduce_motion(false));
    let deeper = temp.path().join("junk/deeper");
    let more = deeper.join("more.bin");
    press_on(&view, cx, &more, 1);
    update(&view, cx, |app, cx| {
        let crumbs = app.crumbs_for_path(&more).expect("in the tree");
        assert!(app.open_toward(&crumbs, cx), "it opens");
        assert_eq!(app.current_path(), deeper);
        assert!(app.transition.is_some(), "with motion");
        let drawn = app.prepare().tiles.len();
        let laid_out = app.layout().expect("a layout").len();
        assert!(
            drawn > laid_out,
            "the old level's {} tiles are drawn behind the new one",
            drawn - laid_out
        );
    });
}

#[gpui_kit::test]
fn a_click_on_a_file_at_the_top_selects_it_and_opens_nothing(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    std::fs::write(temp.path().join("top.bin"), vec![b'x'; 150_000])
        .expect("write");
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let top = temp.path().join("top.bin");
    press_on(&view, cx, &top, 1);
    press_on(&view, cx, &top, 2);
    press_on(&view, cx, &top, 1);
    assert_eq!(place(&view, cx), (temp.path().to_path_buf(), Some(top)));
}

#[gpui_kit::test]
fn right_click_opens_a_directory_and_reveals_a_file(cx: &mut TestAppContext) {
    use crate::state::FileManagerAction;

    cx.update(init);
    let temp = removable_tempdir();
    let root = temp.path();
    let dir = root.join("folder");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("inner.bin"), vec![b'a'; 200_000]).expect("write");
    let file = root.join("standalone.bin");
    std::fs::write(&file, vec![b'b'; 200_000]).expect("write");

    let (view, cx) = view_over(root, cx);
    update(&view, cx, |app, _| {
        app.recorded_file_manager = Some(Vec::new());
    });
    draw(cx);

    let (dir_crumbs, dir_point, file_crumbs, file_point) =
        update(&view, cx, |app, _| {
            let dir_crumbs = app.crumbs_for_path(&dir).expect("dir crumbs");
            let file_crumbs = app.crumbs_for_path(&file).expect("file crumbs");
            let origin = app.treemap_origin.get();
            let dir_tile = app
                .layout()
                .expect("layout")
                .iter()
                .find(|tile| tile.crumbs() == dir_crumbs.as_slice())
                .expect("dir tile");
            // Click the directory header band so hit testing lands on the
            // directory tile itself rather than its child file.
            let band = dir_tile.header.expect("dir header");
            let screen = app.view.project(band);
            let dir_point = Point::new(
                origin.x + px(screen.x + screen.w / 2.0),
                origin.y + px(screen.y + screen.h / 2.0),
            );
            let file_rect = app.tile_rect(&file_crumbs).expect("file rect");
            let screen = app.view.project(file_rect);
            let file_point = Point::new(
                origin.x + px(screen.x + screen.w / 2.0),
                origin.y + px(screen.y + screen.h / 2.0),
            );
            (dir_crumbs, dir_point, file_crumbs, file_point)
        });

    // Right-clicking a directory opens it directly in the file manager.
    cx.simulate_mouse_down(
        dir_point,
        gpui_kit::MouseButton::Right,
        gpui_kit::Modifiers::none(),
    );
    cx.simulate_mouse_up(
        dir_point,
        gpui_kit::MouseButton::Right,
        gpui_kit::Modifiers::none(),
    );
    draw(cx);
    let (selected, actions) = update(&view, cx, |app, _| {
        (
            app.selected.clone(),
            app.recorded_file_manager
                .as_mut()
                .map(std::mem::take)
                .unwrap_or_default(),
        )
    });
    assert_eq!(selected, Some(dir_crumbs));
    assert_eq!(actions, vec![FileManagerAction::OpenDirectory(dir.clone())]);

    // Pressing `o` on the same directory still reveals it in its parent.
    press(cx, "o");
    let actions = update(&view, cx, |app, _| {
        app.recorded_file_manager
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    });
    assert_eq!(actions, vec![FileManagerAction::Reveal(dir)]);

    // Right-clicking a file reveals it selected in its parent, never opening
    // (which would execute it).
    cx.simulate_mouse_down(
        file_point,
        gpui_kit::MouseButton::Right,
        gpui_kit::Modifiers::none(),
    );
    cx.simulate_mouse_up(
        file_point,
        gpui_kit::MouseButton::Right,
        gpui_kit::Modifiers::none(),
    );
    draw(cx);
    let (selected, actions) = update(&view, cx, |app, _| {
        (
            app.selected.clone(),
            app.recorded_file_manager
                .as_mut()
                .map(std::mem::take)
                .unwrap_or_default(),
        )
    });
    assert_eq!(selected, Some(file_crumbs));
    assert_eq!(actions, vec![FileManagerAction::Reveal(file)]);
}

#[gpui_kit::test]
fn right_click_selects_the_tile_and_opens_it(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let (at, target, path) = update(&view, cx, |app, _| {
        let biggest = app
            .layout()
            .and_then(|tiles| {
                tiles
                    .iter()
                    .max_by(|left, right| {
                        left.rect.area().total_cmp(&right.rect.area())
                    })
                    .map(|tile| tile.crumbs().to_vec())
            })
            .expect("a tile");
        let rect = app.tile_rect(&biggest).expect("a rectangle");
        let screen = app.view.project(rect);
        let (x, y) = (screen.x + screen.w / 2.0, screen.y + screen.h / 2.0);
        // The deepest tile there, which is what a click resolves to.
        let target = app.tile_at(x, y).expect("a tile under the pointer");
        let path = app.path_at(&target).expect("a path");
        let origin = app.treemap_origin.get();
        (Point::new(origin.x + px(x), origin.y + px(y)), target, path)
    });

    // The test platform cannot open a file manager, so take the path away
    // first: the click then reports it instead of reaching the platform.
    if path.is_dir() {
        std::fs::remove_dir_all(&path).expect("remove");
    } else {
        std::fs::remove_file(&path).expect("remove");
    }

    cx.simulate_mouse_down(
        at,
        gpui_kit::MouseButton::Right,
        gpui_kit::Modifiers::none(),
    );
    cx.simulate_mouse_up(
        at,
        gpui_kit::MouseButton::Right,
        gpui_kit::Modifiers::none(),
    );
    draw(cx);

    let (selected, notice) = read(&view, cx, |app| {
        (app.selected.clone(), app.notice().map(|(text, _)| text))
    });
    assert_eq!(selected, Some(target), "the clicked tile is selected");
    assert!(
        notice.is_some_and(|text| text.contains("no longer on disk")),
        "the click reached the file manager step"
    );
}

/// Property oracle: `open_target` opens only a local, still-present plain
/// directory (`symlink_metadata(&path).is_dir()` and, on macOS, not a file
/// package such as `.app` or `.rtfd`). Files, every kind of symlink
/// (including symlinks to directories and dangling symlinks), and macOS
/// packages are revealed in their parent so nothing is ever executed or
/// launched and links are never followed. `reveal_target` always reveals
/// present local paths. Neither acts on a remote scan or a missing path.
#[gpui_kit::test]
fn open_target_only_opens_local_real_directories(cx: &mut TestAppContext) {
    use crate::state::FileManagerAction;
    use proptest::prelude::*;
    use proptest::test_runner::{Config, TestRunner};

    #[derive(Clone, Copy, Debug)]
    enum Kind {
        Dir,
        File,
        #[cfg(target_os = "macos")]
        AppBundle,
        #[cfg(target_os = "macos")]
        Package,
        #[cfg(unix)]
        SymlinkToDir,
        #[cfg(unix)]
        SymlinkToFile,
        #[cfg(unix)]
        DanglingSymlink,
        RemovedDir,
        RemovedFile,
    }

    cx.update(init);
    let temp = removable_tempdir();
    let root = temp.path();

    let dir = root.join("real_dir");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("inside.bin"), vec![b'd'; 4096]).expect("write");

    let file = root.join("script.sh");
    std::fs::write(&file, b"#!/bin/sh\necho never\n").expect("write");

    #[cfg(target_os = "macos")]
    let (app_bundle, rtfd_package) = {
        let app_bundle = root.join("Demo.app");
        let contents = app_bundle.join("Contents");
        std::fs::create_dir_all(&contents).expect("mkdir app");
        std::fs::write(
            contents.join("Info.plist"),
            b"<?xml version=\"1.0\"?><plist version=\"1.0\"><dict/></plist>",
        )
        .expect("write plist");
        let rtfd_package = root.join("Notes.rtfd");
        std::fs::create_dir_all(&rtfd_package).expect("mkdir rtfd");
        std::fs::write(rtfd_package.join("TXT.rtf"), b"{\\rtf1 hi}")
            .expect("write rtf");
        (app_bundle, rtfd_package)
    };

    let removed_dir = root.join("gone_dir");
    std::fs::create_dir_all(&removed_dir).expect("mkdir");
    std::fs::write(removed_dir.join("old.bin"), vec![b'g'; 4096])
        .expect("write");

    let removed_file = root.join("gone.bin");
    std::fs::write(&removed_file, vec![b'f'; 4096]).expect("write");

    #[cfg(unix)]
    let (link_to_dir, link_to_file, dangling_link) = {
        use std::os::unix::fs::symlink;
        let link_to_dir = root.join("link_to_dir");
        symlink(&dir, &link_to_dir).expect("symlink dir");
        let link_to_file = root.join("link_to_file");
        symlink(&file, &link_to_file).expect("symlink file");
        let dangling_link = root.join("dangling_link");
        symlink(root.join("does_not_exist"), &dangling_link)
            .expect("dangling symlink");
        (link_to_dir, link_to_file, dangling_link)
    };

    let (view, cx) = view_over(root, cx);
    std::fs::remove_dir_all(&removed_dir).expect("remove dir");
    std::fs::remove_file(&removed_file).expect("remove file");

    let path_for = |kind: Kind| -> PathBuf {
        match kind {
            Kind::Dir => dir.clone(),
            Kind::File => file.clone(),
            #[cfg(target_os = "macos")]
            Kind::AppBundle => app_bundle.clone(),
            #[cfg(target_os = "macos")]
            Kind::Package => rtfd_package.clone(),
            #[cfg(unix)]
            Kind::SymlinkToDir => link_to_dir.clone(),
            #[cfg(unix)]
            Kind::SymlinkToFile => link_to_file.clone(),
            #[cfg(unix)]
            Kind::DanglingSymlink => dangling_link.clone(),
            Kind::RemovedDir => removed_dir.clone(),
            Kind::RemovedFile => removed_file.clone(),
        }
    };

    #[cfg(target_os = "macos")]
    let kinds = prop::sample::select(vec![
        Kind::Dir,
        Kind::File,
        Kind::AppBundle,
        Kind::Package,
        Kind::SymlinkToDir,
        Kind::SymlinkToFile,
        Kind::DanglingSymlink,
        Kind::RemovedDir,
        Kind::RemovedFile,
    ]);
    #[cfg(all(unix, not(target_os = "macos")))]
    let kinds = prop::sample::select(vec![
        Kind::Dir,
        Kind::File,
        Kind::SymlinkToDir,
        Kind::SymlinkToFile,
        Kind::DanglingSymlink,
        Kind::RemovedDir,
        Kind::RemovedFile,
    ]);
    #[cfg(not(unix))]
    let kinds = prop::sample::select(vec![
        Kind::Dir,
        Kind::File,
        Kind::RemovedDir,
        Kind::RemovedFile,
    ]);

    let cx = std::cell::RefCell::new(cx);
    let mut runner = TestRunner::new(Config {
        cases: 64,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(
            &(kinds, any::<bool>(), any::<bool>()),
            |(kind, remote, use_open)| {
                let target = path_for(kind);
                let mut cx = cx.borrow_mut();
                let (crumbs_found, actions, notice) =
                    update(&view, &mut cx, |app, cx| {
                        // Resolve crumbs under the local native path style
                        // before toggling `remote`: on Windows, a remote scan
                        // switches `path_style()` to POSIX, which does not
                        // split `\` separators in local temp paths.
                        app.remote = None;
                        let Some(crumbs) = app.crumbs_for_path(&target) else {
                            return (false, Vec::new(), None);
                        };
                        app.remote = remote.then(|| "dev".into());
                        app.recorded_file_manager = Some(Vec::new());
                        app.clear_notice(cx);
                        app.select(Some(crumbs), cx);
                        if use_open {
                            app.open_target(cx);
                        } else {
                            app.reveal_target(cx);
                        }
                        let actions = app
                            .recorded_file_manager
                            .as_mut()
                            .map(std::mem::take)
                            .unwrap_or_default();
                        let notice = app.notice().map(|(text, _)| text);
                        (true, actions, notice)
                    });
                prop_assert!(crumbs_found, "target missing from scanned tree");

                if remote {
                    prop_assert!(actions.is_empty());
                    prop_assert!(notice.is_none());
                    return Ok(());
                }

                // Filesystem oracle via symlink_metadata (never follows links)
                // and explicit non-package classification on macOS.
                if let Ok(meta) = std::fs::symlink_metadata(&target) {
                    #[cfg(target_os = "macos")]
                    let is_package =
                        matches!(kind, Kind::AppBundle | Kind::Package);
                    #[cfg(not(target_os = "macos"))]
                    let is_package = false;
                    let expected = if use_open && meta.is_dir() && !is_package {
                        FileManagerAction::OpenDirectory(target)
                    } else {
                        FileManagerAction::Reveal(target)
                    };
                    prop_assert_eq!(actions, vec![expected]);
                    prop_assert!(notice.is_none());
                } else {
                    prop_assert!(actions.is_empty());
                    let missing_notice = notice
                        .as_deref()
                        .is_some_and(|text| text.contains("no longer on disk"));
                    prop_assert!(missing_notice, "notice: {notice:?}");
                }
                Ok(())
            },
        )
        .expect("file manager dispatch invariant");
}

#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn right_click_reveals_macos_app_bundle_instead_of_launching_it(
    cx: &mut TestAppContext,
) {
    use crate::state::FileManagerAction;

    cx.update(init);
    let temp = removable_tempdir();
    let root = temp.path();
    let app_bundle = root.join("Sample.app");
    let contents = app_bundle.join("Contents/MacOS");
    std::fs::create_dir_all(&contents).expect("mkdir app");
    std::fs::write(contents.join("Sample"), vec![b'x'; 200_000])
        .expect("write bin");

    let (view, cx) = view_over(root, cx);
    update(&view, cx, |app, _| {
        app.recorded_file_manager = Some(Vec::new());
    });
    draw(cx);

    let (bundle_crumbs, bundle_point) = update(&view, cx, |app, _| {
        let crumbs = app.crumbs_for_path(&app_bundle).expect("bundle crumbs");
        let tile = app
            .layout()
            .expect("layout")
            .iter()
            .find(|tile| tile.crumbs() == crumbs.as_slice())
            .expect("bundle tile");
        let band = tile.header.expect("bundle header");
        let screen = app.view.project(band);
        let origin = app.treemap_origin.get();
        let point = Point::new(
            origin.x + px(screen.x + screen.w / 2.0),
            origin.y + px(screen.y + screen.h / 2.0),
        );
        (crumbs, point)
    });

    cx.simulate_mouse_down(
        bundle_point,
        gpui_kit::MouseButton::Right,
        gpui_kit::Modifiers::none(),
    );
    cx.simulate_mouse_up(
        bundle_point,
        gpui_kit::MouseButton::Right,
        gpui_kit::Modifiers::none(),
    );
    draw(cx);

    let (selected, actions) = update(&view, cx, |app, _| {
        (
            app.selected.clone(),
            app.recorded_file_manager
                .as_mut()
                .map(std::mem::take)
                .unwrap_or_default(),
        )
    });
    assert_eq!(selected, Some(bundle_crumbs));
    assert_eq!(actions, vec![FileManagerAction::Reveal(app_bundle)]);
}

/// Regression + model test: right-clicking Tile B while `pointer_active` still
/// holds a stale `hovered = Some(Tile A)` (for example, clicking an unfocused
/// window or clicking after a layout shift without an intervening mouse move)
/// must select, describe, and open/reveal Tile B, never stale Tile A.
#[gpui_kit::test]
fn right_click_acts_on_clicked_tile_despite_stale_hover(
    cx: &mut TestAppContext,
) {
    use crate::state::FileManagerAction;
    use proptest::prelude::*;
    use proptest::test_runner::{Config, TestRunner};

    #[derive(Clone, Copy, Debug)]
    enum Step {
        HoverDir,
        HoverFile,
        MouseLeave,
        RightClickDir,
        RightClickFile,
        PressO,
    }

    cx.update(init);
    let temp = removable_tempdir();
    let root = temp.path();
    let dir = root.join("folder");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("inner.bin"), vec![b'a'; 200_000]).expect("write");
    let file = root.join("standalone.bin");
    std::fs::write(&file, vec![b'b'; 200_000]).expect("write");

    let (view, cx) = view_over(root, cx);
    update(&view, cx, |app, _| {
        app.recorded_file_manager = Some(Vec::new());
    });
    draw(cx);

    let (dir_crumbs, dir_point, file_crumbs, file_point) =
        update(&view, cx, |app, _| {
            let dir_crumbs = app.crumbs_for_path(&dir).expect("dir crumbs");
            let file_crumbs = app.crumbs_for_path(&file).expect("file crumbs");
            let origin = app.treemap_origin.get();
            let dir_tile = app
                .layout()
                .expect("layout")
                .iter()
                .find(|tile| tile.crumbs() == dir_crumbs.as_slice())
                .expect("dir tile");
            let band = dir_tile.header.expect("dir header");
            let screen = app.view.project(band);
            let dir_point = Point::new(
                origin.x + px(screen.x + screen.w / 2.0),
                origin.y + px(screen.y + screen.h / 2.0),
            );
            let file_rect = app.tile_rect(&file_crumbs).expect("file rect");
            let screen = app.view.project(file_rect);
            let file_point = Point::new(
                origin.x + px(screen.x + screen.w / 2.0),
                origin.y + px(screen.y + screen.h / 2.0),
            );
            (dir_crumbs, dir_point, file_crumbs, file_point)
        });

    // Pinned counterexample: hover dir, then right-click file directly without
    // an intervening mouse move. Must reveal file, not open stale hovered dir.
    cx.simulate_mouse_move(dir_point, None, gpui_kit::Modifiers::none());
    draw(cx);
    cx.simulate_mouse_down(
        file_point,
        gpui_kit::MouseButton::Right,
        gpui_kit::Modifiers::none(),
    );
    cx.simulate_mouse_up(
        file_point,
        gpui_kit::MouseButton::Right,
        gpui_kit::Modifiers::none(),
    );
    draw(cx);
    let (selected, panel, actions) = update(&view, cx, |app, _| {
        (
            app.selected.clone(),
            app.panel_target(),
            app.recorded_file_manager
                .as_mut()
                .map(std::mem::take)
                .unwrap_or_default(),
        )
    });
    assert_eq!(selected, Some(file_crumbs.clone()));
    assert_eq!(panel, Some(file_crumbs.clone()));
    assert_eq!(actions, vec![FileManagerAction::Reveal(file.clone())]);

    // Model-based sequence test over arbitrary hover/leave/right-click/`o`
    // interleavings.
    let step_strategy = prop::sample::select(vec![
        Step::HoverDir,
        Step::HoverFile,
        Step::MouseLeave,
        Step::RightClickDir,
        Step::RightClickFile,
        Step::PressO,
    ]);
    let cx = std::cell::RefCell::new(cx);
    let mut runner = TestRunner::new(Config {
        cases: 48,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&prop::collection::vec(step_strategy, 1..12), |steps| {
            let mut cx = cx.borrow_mut();
            // Reset baseline state for each sequence.
            update(&view, &mut cx, |app, cx| {
                app.forget_hover();
                app.select(Some(dir_crumbs.clone()), cx);
                app.recorded_file_manager = Some(Vec::new());
            });
            let mut model_selected = dir_crumbs.clone();
            let mut model_hovered: Option<Vec<usize>> = None;
            let mut model_pointer_active = false;

            for step in steps {
                let expected_action = match step {
                    Step::HoverDir => {
                        cx.simulate_mouse_move(
                            dir_point,
                            None,
                            gpui_kit::Modifiers::none(),
                        );
                        model_pointer_active = true;
                        model_hovered = Some(dir_crumbs.clone());
                        None
                    }
                    Step::HoverFile => {
                        cx.simulate_mouse_move(
                            file_point,
                            None,
                            gpui_kit::Modifiers::none(),
                        );
                        model_pointer_active = true;
                        model_hovered = Some(file_crumbs.clone());
                        None
                    }
                    Step::MouseLeave => {
                        update(&view, &mut cx, |app, cx| {
                            app.on_mouse_leave(cx);
                        });
                        model_pointer_active = false;
                        model_hovered = None;
                        None
                    }
                    Step::RightClickDir => {
                        cx.simulate_mouse_down(
                            dir_point,
                            gpui_kit::MouseButton::Right,
                            gpui_kit::Modifiers::none(),
                        );
                        cx.simulate_mouse_up(
                            dir_point,
                            gpui_kit::MouseButton::Right,
                            gpui_kit::Modifiers::none(),
                        );
                        model_selected.clone_from(&dir_crumbs);
                        if model_pointer_active {
                            model_hovered = Some(dir_crumbs.clone());
                        }
                        Some(FileManagerAction::OpenDirectory(dir.clone()))
                    }
                    Step::RightClickFile => {
                        cx.simulate_mouse_down(
                            file_point,
                            gpui_kit::MouseButton::Right,
                            gpui_kit::Modifiers::none(),
                        );
                        cx.simulate_mouse_up(
                            file_point,
                            gpui_kit::MouseButton::Right,
                            gpui_kit::Modifiers::none(),
                        );
                        model_selected.clone_from(&file_crumbs);
                        if model_pointer_active {
                            model_hovered = Some(file_crumbs.clone());
                        }
                        Some(FileManagerAction::Reveal(file.clone()))
                    }
                    Step::PressO => {
                        let target = if model_pointer_active {
                            model_hovered.as_ref().unwrap_or(&model_selected)
                        } else {
                            &model_selected
                        };
                        let path = if target == &dir_crumbs {
                            dir.clone()
                        } else {
                            file.clone()
                        };
                        // `o` acts on the current `action_target` first; GPUI
                        // then flips to keyboard modality on `KeyDown`,
                        // suppressing hover on repaint and firing
                        // `on_mouse_leave` if the pointer was hovering.
                        press(&mut cx, "o");
                        model_pointer_active = false;
                        model_hovered = None;
                        Some(FileManagerAction::Reveal(path))
                    }
                };
                let (selected, panel, pointer_active, hovered, actions) =
                    update(&view, &mut cx, |app, _| {
                        (
                            app.selected.clone(),
                            app.panel_target(),
                            app.pointer_active,
                            app.hovered.clone(),
                            app.recorded_file_manager
                                .as_mut()
                                .map(std::mem::take)
                                .unwrap_or_default(),
                        )
                    });
                let expected_panel = if model_pointer_active {
                    model_hovered
                        .clone()
                        .unwrap_or_else(|| model_selected.clone())
                } else {
                    model_selected.clone()
                };
                prop_assert_eq!(selected, Some(model_selected.clone()));
                prop_assert_eq!(
                    panel,
                    Some(expected_panel),
                    "step={:?} pointer_active={} hovered={:?}",
                    step,
                    pointer_active,
                    hovered,
                );
                prop_assert_eq!(
                    actions,
                    expected_action.into_iter().collect::<Vec<_>>()
                );
            }
            Ok(())
        })
        .expect("right-click and hover model");
}

/// Scaling probe: file-manager dispatch (`open_target` / `reveal_target`) does
/// strictly O(1) stat and package queries per invocation regardless of sibling
/// fan-out (`n`, `2n`, `4n`) or directory chain depth (`d`, `2d`, `4d`), and
/// `reveal_target` (`o`) never invokes the macOS package query at all.
#[gpui_kit::test]
fn file_manager_actions_scale_constantly_and_reveal_skips_package_probe(
    cx: &mut TestAppContext,
) {
    use crate::state::{FileManagerAction, file_manager_work};

    cx.update(init);

    // Wide trees at n, 2n, 4n siblings + deep chains at d, 2d, 4d.
    for (siblings, depth) in [(8_usize, 4_usize), (16, 8), (32, 16)] {
        let temp = removable_tempdir();
        let root = temp.path();
        for i in 0..siblings {
            let dir = root.join(format!("sib_{i:02}"));
            std::fs::create_dir_all(&dir).expect("mkdir sibling");
            std::fs::write(dir.join("data.bin"), vec![b's'; 4096])
                .expect("write");
        }
        let mut deep = root.to_path_buf();
        for level in 0..depth {
            deep = deep.join(format!("lvl_{level:02}"));
        }
        std::fs::create_dir_all(&deep).expect("mkdir deep");
        let deep_file = deep.join("leaf.bin");
        std::fs::write(&deep_file, vec![b'l'; 4096]).expect("write leaf");

        let (view, cx) = view_over(root, cx);
        let dir_crumbs = read(&view, cx, |app| {
            app.crumbs_for_path(&deep).expect("deep dir crumbs")
        });
        let file_crumbs = read(&view, cx, |app| {
            app.crumbs_for_path(&deep_file).expect("deep file crumbs")
        });

        let calls = 8_usize;
        // 1. `reveal_target` (`o`) on a directory: 1 stat/call, 0 package
        // queries/call (never needs package classification).
        file_manager_work::reset();
        let actions = update(&view, cx, |app, cx| {
            app.recorded_file_manager = Some(Vec::new());
            app.select(Some(dir_crumbs.clone()), cx);
            for _ in 0..calls {
                app.reveal_target(cx);
            }
            app.recorded_file_manager.take().unwrap_or_default()
        });
        assert_eq!(actions.len(), calls);
        assert!(
            actions
                .iter()
                .all(|a| *a == FileManagerAction::Reveal(deep.clone()))
        );
        assert_eq!(
            file_manager_work::stats(),
            calls,
            "reveal_target stats at siblings={siblings}, depth={depth}"
        );
        assert_eq!(
            file_manager_work::package_queries(),
            0,
            "reveal_target must not run macOS package queries"
        );

        // 2. `open_target` (right-click) on a file: 1 stat/call, 0 package
        // queries/call.
        file_manager_work::reset();
        let actions = update(&view, cx, |app, cx| {
            app.recorded_file_manager = Some(Vec::new());
            app.select(Some(file_crumbs.clone()), cx);
            for _ in 0..calls {
                app.open_target(cx);
            }
            app.recorded_file_manager.take().unwrap_or_default()
        });
        assert_eq!(actions.len(), calls);
        assert!(
            actions
                .iter()
                .all(|a| *a == FileManagerAction::Reveal(deep_file.clone()))
        );
        assert_eq!(file_manager_work::stats(), calls);
        assert_eq!(file_manager_work::package_queries(), 0);

        // 3. `open_target` (right-click) on a directory: 1 stat/call and at
        // most 1 package query/call (1 on macOS, 0 elsewhere), O(1) across
        // tree size and depth.
        file_manager_work::reset();
        let actions = update(&view, cx, |app, cx| {
            app.recorded_file_manager = Some(Vec::new());
            app.select(Some(dir_crumbs.clone()), cx);
            for _ in 0..calls {
                app.open_target(cx);
            }
            app.recorded_file_manager.take().unwrap_or_default()
        });
        assert_eq!(actions.len(), calls);
        assert!(
            actions
                .iter()
                .all(|a| *a == FileManagerAction::OpenDirectory(deep.clone()))
        );
        assert_eq!(file_manager_work::stats(), calls);
        let expected_pkg = if cfg!(target_os = "macos") { calls } else { 0 };
        assert_eq!(file_manager_work::package_queries(), expected_pkg);

        // 4. Remote scan: 0 stats, 0 package queries, 0 actions.
        file_manager_work::reset();
        let actions = update(&view, cx, |app, cx| {
            app.remote = Some("dev".into());
            app.recorded_file_manager = Some(Vec::new());
            app.select(Some(dir_crumbs), cx);
            for _ in 0..calls {
                app.open_target(cx);
                app.reveal_target(cx);
            }
            app.recorded_file_manager.take().unwrap_or_default()
        });
        assert!(actions.is_empty());
        assert_eq!(file_manager_work::stats(), 0);
        assert_eq!(file_manager_work::package_queries(), 0);
    }
}

/// Edge-case macOS package oracle: empty `.app`, uppercase `.APP`, `.workflow`,
/// `.bundle`, unreadable (`chmod 000`) `.app`, and symlinked `/tmp` vs
/// `/private/tmp` ancestor spellings must all reveal in Finder rather than
/// launch, while a plain folder nested inside a `.app` opens as a directory.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn macos_package_edge_cases_never_launch_on_right_click(
    cx: &mut TestAppContext,
) {
    use crate::state::FileManagerAction;
    use std::os::unix::fs::PermissionsExt as _;

    cx.update(init);
    // Create fixture under `/tmp` (symlink to `/private/tmp` on macOS) so we
    // can check both spellings of the exact same `.app` bundle.
    let temp = tempfile::tempdir_in("/tmp").expect("tmp fixture");
    let raw_root = temp.path().to_path_buf();
    let canonical_root =
        std::fs::canonicalize(&raw_root).expect("canonical tmp");

    let bare_app = raw_root.join("Bare.app");
    std::fs::create_dir_all(&bare_app).expect("bare app");

    let upper_app = raw_root.join("UPPER.APP");
    std::fs::create_dir_all(&upper_app).expect("upper app");

    let workflow = raw_root.join("Auto.workflow");
    std::fs::create_dir_all(workflow.join("Contents")).expect("workflow");

    let bundle = raw_root.join("Plugin.bundle");
    std::fs::create_dir_all(bundle.join("Contents")).expect("bundle");

    let full_app = raw_root.join("Full.app");
    let nested_resources = full_app.join("Contents/Resources");
    std::fs::create_dir_all(&nested_resources).expect("nested resources");
    std::fs::write(nested_resources.join("data.bin"), vec![b'r'; 4096])
        .expect("write resource");

    let locked_app = raw_root.join("Locked.app");
    std::fs::create_dir_all(&locked_app).expect("locked app");

    // Check both the symlinked `/tmp/...` spelling and the canonical
    // `/private/tmp/...` spelling.
    for root in [&raw_root, &canonical_root] {
        let (view, cx) = view_over(root, cx);
        let locked = root.join("Locked.app");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o0))
            .expect("chmod 000");

        let cases = [
            (root.join("Bare.app"), false),
            (root.join("UPPER.APP"), false),
            (root.join("Auto.workflow"), false),
            (root.join("Plugin.bundle"), false),
            (root.join("Full.app"), false),
            (locked.clone(), false),
            (root.join("Full.app/Contents/Resources"), true),
        ];

        for (target, expect_open) in cases {
            let actions = update(&view, cx, |app, cx| {
                app.recorded_file_manager = Some(Vec::new());
                let crumbs =
                    app.crumbs_for_path(&target).expect("target in tree");
                app.select(Some(crumbs), cx);
                app.open_target(cx);
                app.recorded_file_manager.take().unwrap_or_default()
            });
            let expected = if expect_open {
                FileManagerAction::OpenDirectory(target.clone())
            } else {
                FileManagerAction::Reveal(target.clone())
            };
            assert_eq!(
                actions,
                vec![expected],
                "root={} target={}",
                root.display(),
                target.display()
            );
        }

        // Restore permissions so tempdir cleanup succeeds cleanly.
        std::fs::set_permissions(
            &locked,
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("restore perms");
    }
}

/// Stateful model test for `worth_head` across scan lifecycles: starting a
/// scan, cancelling, failing, widening (keeping an existing tree while
/// indexing), completing with or without suggestions, and awaiting a root.
#[gpui_kit::test]
fn worth_head_state_machine_matches_scan_model(cx: &mut TestAppContext) {
    use proptest::prelude::*;
    use proptest::test_runner::{Config, TestRunner};

    #[derive(Clone, Copy, Debug)]
    enum Op {
        StartScan,
        CancelScan,
        FailScan,
        WidenStart,
        CompleteNoInsights,
        CompleteWithInsights,
        AwaitRoot,
    }

    cx.update(init);
    let temp = fixture();
    let root = temp.path().to_path_buf();
    let (view, cx) = view_over(&root, cx);
    let saved_tree = read(&view, cx, |app| app.tree.clone()).expect("tree");
    let cache_crumbs = read(&view, cx, |app| {
        app.crumbs_for_path(&root.join(".cache")).expect(".cache")
    });
    let saved_insights = vec![disktree_core::insights::Candidate {
        crumbs: cache_crumbs,
        bytes: 128 * 1024 * 1024,
        private: 128 * 1024 * 1024,
        finding: disktree_core::insights::Finding::StaleExperiments {
            count: 1,
        },
    }];

    let op_strategy = prop::sample::select(vec![
        Op::StartScan,
        Op::CancelScan,
        Op::FailScan,
        Op::WidenStart,
        Op::CompleteNoInsights,
        Op::CompleteWithInsights,
        Op::AwaitRoot,
    ]);

    let cx = std::cell::RefCell::new(cx);
    let mut runner = TestRunner::new(Config {
        cases: 40,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&prop::collection::vec(op_strategy, 1..10), |ops| {
            let mut cx = cx.borrow_mut();
            let mut has_tree = true;
            let mut is_indexing = false;
            let mut has_insights = true;
            let mut awaiting_root = false;

            update(&view, &mut cx, |app, _| {
                if let Some(scan) = app.scan.take() {
                    scan.cancel();
                }
                app.remote_scan = None;
                app.tree = Some(saved_tree.clone());
                app.insights.clone_from(&saved_insights);
                app.scan_error = None;
                app.progress.cancelled = false;
                app.awaiting_root = false;
            });

            for op in ops {
                update(&view, &mut cx, |app, cx| match op {
                    Op::StartScan => {
                        if let Some(scan) = app.scan.take() {
                            scan.cancel();
                        }
                        app.tree = None;
                        app.insights.clear();
                        app.scan_error = None;
                        app.progress.cancelled = false;
                        app.awaiting_root = false;
                        app.scan =
                            Some(disktree_core::scan::ScanHandle::spawn(
                                root.clone(),
                                options(),
                            ));
                        has_tree = false;
                        is_indexing = true;
                        has_insights = false;
                        awaiting_root = false;
                    }
                    Op::CancelScan => {
                        app.cancel_scan(cx);
                        is_indexing = false;
                    }
                    Op::FailScan => {
                        if let Some(scan) = app.scan.take() {
                            scan.cancel();
                        }
                        app.remote_scan = None;
                        app.scan_error = Some("simulated scan error".into());
                        is_indexing = false;
                    }
                    Op::WidenStart => {
                        // Widening keeps an existing tree on screen while a
                        // new scan runs in the background.
                        if let Some(scan) = app.scan.take() {
                            scan.cancel();
                        }
                        app.scan_error = None;
                        app.progress.cancelled = false;
                        app.awaiting_root = false;
                        app.scan =
                            Some(disktree_core::scan::ScanHandle::spawn(
                                root.clone(),
                                options(),
                            ));
                        is_indexing = true;
                        awaiting_root = false;
                    }
                    Op::CompleteNoInsights => {
                        if let Some(scan) = app.scan.take() {
                            scan.cancel();
                        }
                        app.scan_error = None;
                        app.progress.cancelled = false;
                        app.awaiting_root = false;
                        app.tree = Some(saved_tree.clone());
                        app.insights.clear();
                        has_tree = true;
                        is_indexing = false;
                        has_insights = false;
                        awaiting_root = false;
                    }
                    Op::CompleteWithInsights => {
                        if let Some(scan) = app.scan.take() {
                            scan.cancel();
                        }
                        app.scan_error = None;
                        app.progress.cancelled = false;
                        app.awaiting_root = false;
                        app.tree = Some(saved_tree.clone());
                        app.insights.clone_from(&saved_insights);
                        has_tree = true;
                        is_indexing = false;
                        has_insights = true;
                        awaiting_root = false;
                    }
                    Op::AwaitRoot => {
                        if let Some(scan) = app.scan.take() {
                            scan.cancel();
                        }
                        app.tree = None;
                        app.insights.clear();
                        app.scan_error = None;
                        app.progress.cancelled = false;
                        app.awaiting_root = true;
                        has_tree = false;
                        is_indexing = false;
                        has_insights = false;
                        awaiting_root = true;
                    }
                });
                draw(&mut cx);

                let none = cx.debug_bounds("insights-none").is_some();
                let waiting = cx.debug_bounds("insights-waiting").is_some();
                let unscanned = cx.debug_bounds("insights-unscanned").is_some();

                if awaiting_root {
                    // The idle source-chooser screen has no side panel yet.
                    prop_assert!(cx.debug_bounds("choose-root-idle").is_some());
                    prop_assert!(!none && !waiting && !unscanned);
                } else if has_insights {
                    prop_assert!(!none && !waiting && !unscanned);
                } else if has_tree {
                    prop_assert!(none && !waiting && !unscanned);
                } else if is_indexing {
                    prop_assert!(!none && waiting && !unscanned);
                } else {
                    prop_assert!(!none && !waiting && unscanned);
                }
            }

            // Ensure no background scan handle outlives the test iteration.
            update(&view, &mut cx, |app, _| {
                if let Some(scan) = app.scan.take() {
                    scan.cancel();
                }
            });
            Ok(())
        })
        .expect("worth_head state machine model");
}

#[gpui_kit::test]
fn find_field_never_draws_over_the_legend(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (_view, cx) = view_over(temp.path(), cx);
    draw(cx);
    press(cx, "/");
    // Matches bring the longest hint, "enter shows only these".
    cx.simulate_input("BLOB");
    cx.run_until_parked();
    // The minimum window width up to a wide one, at 100%, 150% and 200%.
    for width in [900., 1100., 1440.] {
        for rem in [16., 24., 32.] {
            cx.simulate_resize(gpui_kit::size(px(width), px(900.)));
            cx.update(|window, _| window.set_rem_size(px(rem)));
            draw(cx);
            let at = format!("{width}x900 at rem {rem}");
            let field = cx.debug_bounds("find-field").expect("find drawn");
            let legend = cx.debug_bounds("legend").expect("legend drawn");
            // Half a pixel for rounding where two edges meet. The field
            // clips what it holds, so its own bounds are what is drawn.
            // The legend has its own row under the field's.
            assert!(
                field.bottom() <= legend.top() + px(0.5)
                    || field.right() <= legend.left() + px(0.5),
                "{at}: field {field:?} overlaps legend {legend:?}"
            );
            assert!(
                field.right() <= px(width) + px(0.5),
                "{at}: the field stays in the window: {field:?}"
            );
        }
    }
    // Where the overlap was seen, and narrower: the whole hint reads, and
    // the legend, on its own row now, is still drawn.
    for width in [1000., 1440.] {
        cx.simulate_resize(gpui_kit::size(px(width), px(900.)));
        cx.update(|window, _| window.set_rem_size(px(16.)));
        draw(cx);
        let hint = cx.debug_bounds("find-hint").expect("hint drawn");
        let field = cx.debug_bounds("find-field").expect("find drawn");
        let legend = cx.debug_bounds("legend").expect("legend drawn");
        assert!(
            hint.size.width > px(100.)
                && hint.right() <= field.right() + px(0.5),
            "{width}: the whole hint fits in the field: {hint:?} {field:?}"
        );
        assert!(legend.size.width > px(0.), "{width}: legend {legend:?}");
    }
}

#[gpui_kit::test]
fn typing_filters_live_and_enter_shows_only_the_matches(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let names_drawn = |view: &Entity<Disktree>, cx: &mut Window| {
        update(view, cx, |app, _| {
            let tiles = app.layout().map_or_default(<[Tile]>::to_vec);
            tiles
                .iter()
                .filter_map(|tile| app.node_at(tile.crumbs()))
                .map(|node| node.name().to_string())
                .collect::<Vec<_>>()
        })
    };

    press(cx, "/");
    cx.simulate_input("BLOB");
    // The search runs off the UI thread; let it land.
    cx.run_until_parked();
    draw(cx);
    // Live: two matches, nothing hidden yet, the rest only dimmed.
    let (count, applied, keep_filtered) = read(&view, cx, |app| {
        let matches = app.matches.as_deref().expect("matching as it is typed");
        let keep = app.tree().and_then(|tree| {
            tree.children()
                .iter()
                .position(|child| child.name() == "keep")
        });
        (
            matches.count,
            app.filter_applied,
            keep.is_some_and(|index| matches.keep(&[index]).is_none()),
        )
    });
    assert_eq!(count, 2, "junk/blob.bin and .cache/blob.bin");
    assert!(!applied);
    assert!(keep_filtered, "keep holds no blob");
    // Dimmed, not hidden: a non-match is still drawn while typing.
    assert!(names_drawn(&view, cx).contains(&"deeper".to_string()));
    // A match says so without colour (WCAG 1.4.1): the part of its name the
    // find text matched is underlined, whatever case it was typed in. A
    // non-match keeps its plain name, with no word added to every tile.
    let mosaic = update(&view, cx, |app, _| app.prepare());
    let matched: Vec<_> = mosaic
        .labels
        .iter()
        .filter_map(|label| Some((label, label.found.clone()?)))
        .collect();
    assert!(!matched.is_empty(), "a blob is labelled");
    for (label, found) in &matched {
        assert_eq!(label.text, "blob.bin");
        assert_eq!(&label.text[found.clone()], "blob");
    }
    let unmatched: Vec<_> = mosaic
        .labels
        .iter()
        .filter(|label| label.found.is_none())
        .map(|label| label.text.as_str())
        .collect();
    assert!(
        unmatched.iter().all(|text| !text.starts_with('[')),
        "{unmatched:?}"
    );

    // Enter: only the matches, and the largest selected for marking.
    press(cx, "enter");
    let drawn = names_drawn(&view, cx);
    assert!(read(&view, cx, |app| app.filter_applied));
    assert!(
        !drawn.iter().any(|name| name == "keep" || name == "deeper"),
        "{drawn:?}"
    );
    assert_eq!(
        drawn.iter().filter(|name| *name == "blob.bin").count(),
        2,
        "{drawn:?}"
    );
    let selected = read(&view, cx, |app| {
        app.selected
            .as_deref()
            .and_then(|crumbs| app.path_at(crumbs))
    });
    assert_eq!(selected, Some(temp.path().join(".cache/blob.bin")));

    // Escape gives everything back.
    press(cx, "escape");
    assert!(read(&view, cx, |app| app.matches.is_none()
        && !app.filter_applied));
    assert!(names_drawn(&view, cx).contains(&"deeper".to_string()));
}

#[gpui_kit::test]
fn the_help_overlay_opens_and_closes(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    press(cx, "?");
    assert!(read(&view, cx, |app| app.show_help));
    press(cx, "escape");
    assert!(!read(&view, cx, |app| app.show_help));
}

/// No dialog draws the treemap's hover card behind it.
#[gpui_kit::test]
fn the_tooltip_hides_under_an_overlay(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let origin = read(&view, cx, |app| app.treemap_origin.get());
    let at = origin + Point::new(px(40.), px(40.));
    cx.simulate_mouse_move(at, None, gpui_kit::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("cursor-tooltip").is_some(), "a tooltip");

    // The overlays' backdrop takes the mouse, so the treemap drops its
    // hover; the volumes and delete dialogs leave it, and rely on the rule.
    let dialogs: [OpenOverlay; 2] =
        [|app| app.show_help = true, |app| app.volumes_open = true];
    for open in dialogs {
        update(&view, cx, |app, cx| {
            open(app);
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("cursor-tooltip").is_none(), "hidden");
        update(&view, cx, |app, cx| {
            app.show_help = false;
            app.volumes_open = false;
            cx.notify();
        });
        cx.simulate_mouse_move(at, None, gpui_kit::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("cursor-tooltip").is_some(), "back");
    }
}

/// Help › Connect an AI Agent (MCP)… opens Settings › Agents (MCP), and
/// leaves the main window as it was.
#[gpui_kit::test]
fn the_menu_opens_settings_agents(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    cx.dispatch_action(crate::app_menu::ConnectAgent);
    cx.run_until_parked();
    assert_eq!(settings_pane(cx), Some(crate::settings::Pane::Agents));
    assert!(read(&view, cx, |app| !app.has_modal()));
}

/// The pane Settings shows, if it is open.
fn settings_pane(cx: &mut VisualTestContext) -> Option<crate::settings::Pane> {
    cx.update(|_, cx| {
        crate::aux_window::find::<crate::settings::SettingsWindow>(cx, |_| true)
            .and_then(|handle| handle.read(cx).ok().map(|view| view.pane))
    })
}

/// Count entries into the app-level path and cut off a repeat. The old
/// forwarding loop drains effects synchronously, so a GPUI timer cannot
/// stop it once dispatch starts.
fn count_menu_fallbacks<A: gpui_kit::Action>(
    cx: &mut gpui_kit::App,
    attempts: &std::rc::Rc<std::cell::Cell<u32>>,
    limit: u32,
) {
    let attempts = attempts.clone();
    cx.on_action(move |_: &A, cx| {
        attempts.set(attempts.get() + 1);
        if attempts.get() <= limit {
            cx.propagate();
        }
    });
}

fn dispatch_menu_action(cx: &mut Window, action: Box<dyn gpui_kit::Action>) {
    // Use the same app entry point as the native menu once the harness
    // releases its mutable borrow of the main window.
    cx.update(|_, cx| cx.defer(move |cx| cx.dispatch_action(action.as_ref())));
}

/// As [`dispatch_menu_action`], with the main window's focus first moved
/// to `missing`, or cleared, in the same step. Done any earlier, the next
/// frame's focus-lost listener would put focus back on the page and the
/// action would never need the fallback under test.
fn dispatch_menu_action_with_focus(
    cx: &mut Window,
    missing: Option<gpui_kit::FocusHandle>,
    action: Box<dyn gpui_kit::Action>,
) {
    let main = cx.update(|window, _| window.window_handle());
    cx.update(|_, cx| {
        cx.defer(move |cx| {
            main.update(cx, |_, window, cx| match &missing {
                Some(missing) => window.focus(missing, cx),
                None => window.blur(cx),
            })
            .expect("the main window");
            cx.dispatch_action(action.as_ref());
        });
    });
}

type MenuRoot = gpui_kit::Stateful<gpui_kit::Div>;

struct MenuDelivery {
    probes: Vec<fn(MenuRoot) -> MenuRoot>,
    received: Vec<&'static str>,
}

impl gpui_kit::Global for MenuDelivery {}

/// Observe delivery at the actual main-window root in the capture phase.
/// The normal listeners still decide whether to consume the action.
pub fn watch_main_menu_delivery(
    root: MenuRoot,
    cx: &gpui_kit::App,
) -> MenuRoot {
    let Some(delivery) = cx.try_global::<MenuDelivery>() else {
        return root;
    };
    delivery.probes.iter().fold(root, |root, probe| probe(root))
}

fn capture_menu_delivery<A: gpui_kit::Action>(root: MenuRoot) -> MenuRoot {
    use gpui_kit::InteractiveElement as _;

    root.capture_action(|action: &A, _, cx| {
        cx.global_mut::<MenuDelivery>().received.push(action.name());
    })
}

#[gpui_kit::test]
fn menu_actions_reach_the_main_window_with_missing_focus(
    cx: &mut TestAppContext,
) {
    use crate::app_menu as menu;

    cx.update(init);
    let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
    let actions = cx.update(|cx| {
        menu::install(cx);
        macro_rules! watch {
            ($($action:ident),+ $(,)?) => {{
                $(count_menu_fallbacks::<menu::$action>(cx, &attempts, 1);)+
                cx.set_global(MenuDelivery {
                    probes: vec![$(capture_menu_delivery::<menu::$action>),+],
                    received: Vec::new(),
                });
                let actions: Vec<Box<dyn gpui_kit::Action>> =
                    vec![$(Box::new(menu::$action)),+];
                actions
            }};
        }
        watch![
            Rescan,
            SaveUsageReport,
            OpenFolder,
            ChooseSource,
            ShowInFinder,
            GoBack,
            GoForward,
            ShowExplore,
            ShowReview,
            ShowTreemap,
            ShowFileList,
            ShowKeyboardShortcuts,
            ConnectAgent,
        ]
    });
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let focus = read(&view, cx, |app| app.focus.clone());
    let stale = cx.update(|_, cx| cx.focus_handle());
    let mut failures = Vec::new();
    for (focus_state, missing) in [("unfocused", None), ("stale", Some(&stale))]
    {
        for action in &actions {
            // Review and its help overlay allow the root listeners to
            // consume actions without starting scans or opening Finder.
            update(&view, cx, |app, state| {
                app.screen = Screen::Review;
                app.show_help = true;
                state.notify();
            });
            draw(cx);
            cx.update(|window, cx| {
                window.activate_window();
                if let Some(missing) = missing {
                    window.focus(missing, cx);
                } else {
                    window.blur(cx);
                }
                assert_eq!(window.focused(cx).as_ref(), missing);
                assert!(!window.is_action_available(action.as_ref(), cx));
                assert!(window.is_action_available_in(action.as_ref(), &focus));
            });
            attempts.set(0);
            dispatch_menu_action_with_focus(
                cx,
                missing.cloned(),
                action.boxed_clone(),
            );
            let received = cx.update(|_, cx| {
                std::mem::take(&mut cx.global_mut::<MenuDelivery>().received)
            });
            if received != [action.name()] || attempts.get() != 1 {
                failures.push((
                    action.name(),
                    focus_state,
                    received,
                    attempts.get(),
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "unexpected root deliveries or fallback counts: {failures:?}"
    );
}

#[gpui_kit::test]
fn menu_rescan_starts_once_from_the_unfocused_main_and_auxiliary_windows(
    cx: &mut TestAppContext,
) {
    use crate::app_menu::Rescan;

    cx.update(init);
    let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
    cx.update(|cx| {
        crate::app_menu::install(cx);
        count_menu_fallbacks::<Rescan>(cx, &attempts, 1);
    });
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let windows = cx.update(|window, cx| {
        window.blur(cx);
        assert!(window.focused(cx).is_none());
        [
            ("main", window.window_handle()),
            (
                "Settings",
                crate::settings::open_window(
                    crate::settings::Pane::General,
                    cx,
                )
                .expect("Settings")
                .into(),
            ),
            (
                "Help",
                crate::doc_window::open_window(
                    crate::doc_window::Doc::Changelog,
                    cx,
                )
                .expect("Help document")
                .into(),
            ),
            (
                "Logs",
                crate::logs_window::open_window(None, None, cx)
                    .expect("Logs")
                    .into(),
            ),
        ]
    });

    let mut failures = Vec::new();
    for (source, handle) in windows {
        cx.update(|_, cx| {
            cx.defer(move |cx| {
                handle
                    .update(cx, |_, window, cx| {
                        window.draw(cx).clear(cx);
                        window.activate_window();
                    })
                    .expect("activate the source window");
                assert_eq!(cx.active_window(), Some(handle));
            });
        });
        let epoch = read(&view, cx, |app| app.scan_epoch);
        attempts.set(0);
        if source == "main" {
            // Unfocused, as at the start, though drawing it since has
            // put focus back on the page.
            dispatch_menu_action_with_focus(cx, None, Box::new(Rescan));
        } else {
            dispatch_menu_action(cx, Box::new(Rescan));
        }
        if attempts.get() != 1
            || read(&view, cx, |app| app.scan_epoch) != epoch + 1
        {
            failures.push(source);
        } else {
            draw(cx);
            assert!(
                cx.debug_bounds("indexing-progress").is_some(),
                "Rescan from {source} shows indexing progress"
            );
            finish_scan(&view, cx);
        }
    }
    assert!(failures.is_empty(), "Rescan failed from {failures:?}");
}

#[gpui_kit::test]
fn menu_rescan_keeps_escape_available_with_or_without_child_focus(
    cx: &mut TestAppContext,
) {
    use crate::app_menu::Rescan;

    cx.update(init);
    let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
    cx.update(|cx| {
        crate::app_menu::install(cx);
        count_menu_fallbacks::<Rescan>(cx, &attempts, 1);
    });
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let root = read(&view, cx, |app| app.focus.clone());
    draw(cx);
    press(cx, "tab");
    let (child, stale, logs) = cx.update(|window, cx| {
        let child = window.focused(cx).expect("a focused child");
        assert_ne!(child, root);
        assert!(root.contains_focused(window, cx));
        let logs =
            crate::logs_window::open_window(None, None, cx).expect("Logs");
        (child, cx.focus_handle(), logs)
    });

    let mut failures = Vec::new();
    for (name, focus, expected) in [
        ("child", Some(&child), &child),
        ("unfocused", None, &root),
        ("stale", Some(&stale), &root),
    ] {
        cx.update(|window, cx| {
            if let Some(focus) = focus {
                window.focus(focus, cx);
            } else {
                window.blur(cx);
            }
            assert_eq!(window.focused(cx).as_ref(), focus);
            logs.update(cx, |_, window, _| window.activate_window())
                .expect("activate Logs");
        });
        attempts.set(0);
        dispatch_menu_action(cx, Box::new(Rescan));
        assert_eq!(attempts.get(), 1, "{name} forwards once");
        draw(cx);
        assert!(cx.debug_bounds("indexing-progress").is_some(), "{name}");
        let focus_correct = cx.update(|window, _| expected.is_focused(window));
        press(cx, "escape");
        let cancelled = read(&view, cx, |app| {
            app.scan.is_none() && app.progress.cancelled
        });
        if !focus_correct || !cancelled {
            failures.push((name, focus_correct, cancelled));
        }
        if read(&view, cx, |app| app.scan.is_some()) {
            finish_scan(&view, cx);
        }
    }
    assert!(
        failures.is_empty(),
        "unexpected focus or scan cancellation: {failures:?}"
    );
}

#[gpui_kit::test]
fn unhandled_menu_action_is_forwarded_at_most_once(cx: &mut TestAppContext) {
    #[derive(Clone, Debug, Default, Eq, PartialEq, gpui_kit::Action)]
    #[action(namespace = menu_forwarding_test)]
    struct UnhandledMenuAction;
    cx.update(init);
    let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
    cx.update(|cx| {
        crate::app_menu::forward_to_main::<UnhandledMenuAction>(cx);
        count_menu_fallbacks::<UnhandledMenuAction>(cx, &attempts, 2);
    });
    let temp = fixture();
    let (_, cx) = view_over(temp.path(), cx);
    draw(cx);
    cx.update(gpui_kit::Window::blur);
    dispatch_menu_action(cx, Box::new(UnhandledMenuAction));
    // One app dispatch and one unhandled dispatch from the main window.
    assert_eq!(attempts.get(), 2);
}

/// Opens one overlay, for the cases of `overlays_fit_a_short_window`.
type OpenOverlay = fn(&mut Disktree);

/// A window shorter than an overlay keeps the card, and its Done, inside
/// the window: the list scrolls instead of spilling past the bottom.
#[gpui_kit::test]
fn overlays_fit_a_short_window(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(900.), px(420.)));
    let cases: [(&str, OpenOverlay); 1] =
        [("help-overlay", |app| app.show_help = true)];
    for (card, open) in cases {
        update(&view, cx, |app, cx| {
            app.show_help = false;
            open(app);
            cx.notify();
        });
        draw(cx);
        draw(cx);
        let window = cx.update(|window, _| window.viewport_size());
        let bounds = cx.debug_bounds(card).expect("card drawn");
        let done = cx.debug_bounds("overlay-done").expect("Done drawn");
        assert!(
            bounds.bottom() <= window.height,
            "{card} ends at {:?}, past {:?}",
            bounds.bottom(),
            window.height
        );
        assert!(done.bottom() <= bounds.bottom(), "{card}: Done inside");
    }
}

#[gpui_kit::test]
fn audit_help_contains_navigation_and_restores_keyboard_operation(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    press(cx, "n");
    let selected = read(&view, cx, |app| app.selected.clone());
    let root = read(&view, cx, |app| app.crumbs.clone());
    press(cx, "?");
    for key in ["right", "enter", "space", "c", "tab", "shift-tab"] {
        press(cx, key);
    }
    read(&view, cx, |app| {
        assert!(app.show_help);
        assert_eq!(app.selected, selected);
        assert_eq!(app.crumbs, root);
        assert!(app.marks.is_empty());
        assert_eq!(app.screen, Screen::Explore);
    });
    press(cx, "escape");
    let focus = read(&view, cx, |app| app.focus.clone());
    assert!(cx.update(|window, _| focus.is_focused(window)));
    press(cx, "space");
    assert_eq!(read(&view, cx, |app| app.marks.len()), 1);
}

#[gpui_kit::test]
fn audit_source_picker_contains_shortcuts_and_restores_focus(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let root = read(&view, cx, |app| app.root_path.clone());
    let epoch = read(&view, cx, |app| app.scan_epoch);
    press(cx, "v");
    for key in ["space", "c", "/", "r", "tab", "shift-tab"] {
        press(cx, key);
    }
    read(&view, cx, |app| {
        assert!(app.volumes_open);
        assert_eq!(app.screen, Screen::Explore);
        assert_eq!(app.root_path, root);
        assert_eq!(app.scan_epoch, epoch);
        assert!(app.marks.is_empty());
        assert!(!app.find_open);
    });
    press(cx, "escape");
    let focus = read(&view, cx, |app| app.focus.clone());
    assert!(cx.update(|window, _| focus.is_focused(window)));
    press(cx, "tab");
    assert!(read(&view, cx, |app| app.selected.is_some()));
}

#[gpui_kit::test]
fn audit_confirmation_contains_shortcuts_and_cancel_restores_review(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.removal_mode = RemovalMode::Permanent;
        let junk = app.tree().unwrap().find("junk").unwrap().0;
        app.select(Some(junk.clone()), cx);
        app.toggle_mark(&junk, cx);
    });
    press(cx, "c");
    // Only the harness opens this dialog; no confirmation action is sent.
    press(cx, "enter");
    for key in ["c", "r", "p", "m", "!", "tab", "shift-tab"] {
        press(cx, key);
    }
    read(&view, cx, |app| {
        assert!(app.confirm_open);
        assert_eq!(app.screen, Screen::Review);
        assert_eq!(app.removal_mode, RemovalMode::Permanent);
        assert_eq!(app.marks.len(), 1);
        assert!(app.run.is_none());
    });
    let dialog = read(&view, cx, |app| app.confirm_focus.clone());
    assert!(cx.update(|window, cx| dialog.contains_focused(window, cx)));
    press(cx, "escape");
    let focus = read(&view, cx, |app| app.focus.clone());
    assert!(cx.update(|window, _| focus.is_focused(window)));
    assert!(!read(&view, cx, |app| app.confirm_open));
    assert!(temp.path().join("junk/blob.bin").exists());
    assert!(temp.path().join("keep/notes.txt").exists());
}

/// Settings › Updates draws, keeps the panel's keys and saves the channel
/// picked. A test binary is no Velopack install, so it offers no restart;
/// nothing reaches the network.
#[gpui_kit::test]
fn settings_updates_picks_a_channel_and_keeps_the_keys(
    cx: &mut TestAppContext,
) {
    use crate::settings::{Pane, SettingsWindow};
    use crate::update_channel::{Slot, UpdateSettings};

    cx.update(init);
    let saved_in = tempfile::TempDir::new().expect("tempdir");
    let (view, cx) = cx.add_window_view(|window, cx| {
        let view = SettingsWindow::new(Pane::Updates, cx);
        window.focus(&cx.focus_handle(), cx);
        view
    });
    let root = cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.updates_dir = Some(saved_in.path().to_path_buf());
            cx.focus_handle()
        })
    });
    drop(root);
    draw(cx);
    let focus = cx.update(|window, cx| {
        let _ = window;
        view.read(cx).pane
    });
    assert_eq!(focus, Pane::Updates);
    assert!(cx.debug_bounds(crate::settings::ROOT_ID).is_some());
    assert!(cx.debug_bounds("update-slot-3").is_some());
    assert!(cx.debug_bounds(crate::settings::CHECK_ID).is_some());
    assert!(
        cx.debug_bounds(crate::settings::RESTART_ID).is_none(),
        "nothing is downloaded, so there is nothing to restart into"
    );

    // The keys, as the in-window panel had them, once the pane has focus.
    let slot = cx.debug_bounds("update-slot-0").expect("first row");
    cx.simulate_click(slot.center(), gpui_kit::Modifiers::none());
    draw(cx);
    // Latest sits beside Prerelease in the grid.
    press(cx, "right");
    press(cx, "enter");
    assert_eq!(
        crate::updater::selection().resolve("0.12.0"),
        Slot::STABLE_PRERELEASE
    );
    let saved =
        std::fs::read_to_string(saved_in.path().join("update-channel.json"))
            .expect("the pick is saved");
    assert!(saved.contains("\"prerelease\""), "{saved}");

    // Ctrl+PageDown walks the panes; every one draws. Safety saves only in the fixture.
    press(cx, "ctrl-pagedown");
    // One control of six equal segments, 1 5 10 25 50 100: 10% is third.
    let limits = cx.debug_bounds("safety-limit").expect("the limit control");
    cx.simulate_click(
        gpui_kit::point(
            limits.origin.x + limits.size.width * 2.5 / 6.,
            limits.center().y,
        ),
        gpui_kit::Modifiers::none(),
    );
    draw(cx);
    assert_eq!(
        crate::safety::load(Some(saved_in.path()))
            .expect("saved limit")
            .percent(),
        10
    );
    press(cx, "ctrl-pagedown");
    assert_eq!(
        view.read_with(cx, |settings, _| settings.pane),
        Pane::Agents
    );
    assert!(cx.debug_bounds("agents-status").is_some());
    press(cx, "ctrl-pagedown");
    assert!(
        cx.debug_bounds(crate::settings::COPY_DIAGNOSTICS_ID)
            .is_some()
    );
    press(cx, "ctrl-pagedown");
    assert_eq!(view.read_with(cx, |settings, _| settings.pane), Pane::About);
    // The header leads the pane, and its Copy build info sits at the
    // right of the same card.
    let header = cx
        .debug_bounds(crate::settings::ABOUT_HEADER_ID)
        .expect("About's header");
    let copy = cx
        .debug_bounds(crate::settings::COPY_BUILD_ID)
        .expect("Copy build info");
    assert!(header.contains(&copy.center()), "{header:?} {copy:?}");
    assert!(copy.center().x > header.center().x, "{header:?} {copy:?}");
    let line = cx
        .debug_bounds(crate::settings::ABOUT_BUILD_LINE_ID)
        .expect("the build line");
    assert!(header.contains(&line.center()), "{header:?} {line:?}");
    assert!(line.right() < copy.left(), "{line:?} {copy:?}");
    let notices = cx.debug_bounds("about-notices").expect("the notices");
    assert!(header.bottom() < notices.top(), "{header:?} {notices:?}");

    // The selection is process-wide; leave the default for other tests.
    let _ = crate::updater::set_selection(UpdateSettings::default(), None);
}

/// Settings › Safety reads the saved limit when the pane opens and after
/// a pick is saved, not on every frame, and shows the pick once saved.
#[gpui_kit::test]
fn settings_safety_reads_the_limit_once_and_shows_a_saved_pick(
    cx: &mut TestAppContext,
) {
    use crate::settings::{Pane, SettingsWindow, work};
    use disktree_core::removal_limit::Limit;

    cx.update(init);
    let saved_in = tempfile::TempDir::new().expect("tempdir");
    crate::safety::save(
        Some(saved_in.path()),
        Limit::new(25).expect("a limit"),
    )
    .expect("save the starting limit");
    let (view, cx) = cx.add_window_view(|window, cx| {
        let view = SettingsWindow::new(Pane::Updates, cx);
        window.focus(&cx.focus_handle(), cx);
        view
    });
    cx.update(|_, cx| {
        view.update(cx, |view, _| {
            view.updates_dir = Some(saved_in.path().to_path_buf());
        });
    });
    let shown = |cx: &mut Window| {
        view.read_with(cx, |view, _| {
            view.safety
                .as_ref()
                .ok()
                .and_then(|policy| policy.limit.map(Limit::percent))
        })
    };
    draw(cx);
    work::SAFETY_LOADS.set(0);
    click_on(cx, Pane::Safety.nav_id());
    assert_eq!(view.read_with(cx, |view, _| view.pane), Pane::Safety);
    for _ in 0..5 {
        draw(cx);
    }
    assert_eq!(shown(cx), Some(25));
    assert_eq!(work::SAFETY_LOADS.get(), 1, "opening the pane reads it");

    // 1 5 10 25 50 100: 10% is the third segment.
    let limits = cx.debug_bounds("safety-limit").expect("the limit control");
    cx.simulate_click(
        gpui_kit::point(
            limits.origin.x + limits.size.width * 2.5 / 6.,
            limits.center().y,
        ),
        gpui_kit::Modifiers::none(),
    );
    for _ in 0..5 {
        draw(cx);
    }
    assert_eq!(shown(cx), Some(10), "the pane shows the pick once saved");
    assert_eq!(work::SAFETY_LOADS.get(), 2, "and read it back once");
    assert_eq!(
        crate::safety::load(Some(saved_in.path()))
            .expect("saved limit")
            .percent(),
        10
    );
}

/// Three checkouts side by side: each a worktree's `.git` file and some
/// data, largest first, so the first is selected when the window opens.
fn checkouts() -> tempfile::TempDir {
    let temp = removable_tempdir();
    for (name, bytes) in
        [("alpha", 300_000), ("beta", 200_000), ("gamma", 100_000)]
    {
        let dir = temp.path().join(name);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join(".git"), "gitdir: elsewhere").expect("write");
        std::fs::write(dir.join("data.bin"), vec![b'x'; bytes]).expect("write");
    }
    temp
}

/// Give the window a probe that counts its runs and gives `answer` for
/// every checkout, in place of git. Anything the real one started is
/// forgotten.
fn count_probes(
    view: &Entity<Disktree>,
    cx: &mut Window,
    answer: crate::git_store::Probe,
) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let runs = Arc::new(AtomicUsize::new(0));
    update(view, cx, |app, _| {
        let counter = runs.clone();
        app.git_probe = Arc::new(move |_, _| {
            counter.fetch_add(1, Ordering::SeqCst);
            crate::git_store::ready(answer.clone())
        });
        app.git.clear();
    });
    cx.run_until_parked();
    runs
}

fn clean_checkout() -> crate::git::GitState {
    crate::git::GitState {
        changed: Some(0),
        unpushed: Some(0),
        ..crate::git::GitState::default()
    }
}

/// Move the pointer onto the drawn tile for the directory `path`: onto its
/// name band when it has children, where no child tile is.
fn hover_on(view: &Entity<Disktree>, cx: &mut Window, path: &Path) {
    let at = update(view, cx, |app, _| {
        let crumbs = app.crumbs_for_path(path).expect("a path in the tree");
        let tile = app
            .layout()
            .and_then(|tiles| {
                tiles.iter().find(|tile| tile.crumbs() == crumbs).cloned()
            })
            .expect("the tile is drawn");
        let screen = app.view.project(tile.header.unwrap_or(tile.rect));
        let (x, y) = (screen.x + screen.w / 2.0, screen.y + screen.h / 2.0);
        assert_eq!(app.tile_at(x, y), Some(crumbs), "the pointer is on it");
        let origin = app.treemap_origin.get();
        Point::new(origin.x + px(x), origin.y + px(y))
    });
    cx.simulate_mouse_move(at, None, gpui_kit::Modifiers::default());
    draw(cx);
}

/// A point in the gutter of the open directory `path`: on its tile, off
/// its name band and off every child, so the pointer is on the directory
/// only because it is between children.
fn gutter_of(
    view: &Entity<Disktree>,
    cx: &mut Window,
    path: &Path,
) -> Point<Pixels> {
    update(view, cx, |app, _| {
        let crumbs = app.crumbs_for_path(path).expect("a path in the tree");
        let tile = app
            .layout()
            .and_then(|tiles| {
                tiles.iter().find(|tile| tile.crumbs() == crumbs).cloned()
            })
            .expect("the tile is drawn");
        assert!(tile.header.is_some(), "the directory is drawn open");
        let screen = app.view.project(tile.rect);
        // Half-pixel steps: gutters are a pixel or two wide.
        let steps = |from: f32, length: f32| {
            (0..(length * 2.0) as usize)
                .map(move |step| from + step as f32 / 2.0)
        };
        let (x, y) = steps(screen.y, screen.h)
            .flat_map(|y| steps(screen.x, screen.w).map(move |x| (x, y)))
            .find(|&(x, y)| {
                app.tile_at(x, y).as_deref() == Some(crumbs.as_slice())
                    && app.in_gutter(x, y)
            })
            .expect("a gutter between the children");
        let origin = app.treemap_origin.get();
        Point::new(origin.x + px(x), origin.y + px(y))
    })
}

/// The panel follows the pointer onto a tile or a name band at once. In
/// the gutter between an open directory's children it keeps the last
/// tile until the pointer has rested there `HOVER_SETTLE`, so crossing
/// from one child to the next never flashes the parent. Checked against
/// that model over seeded sweeps between two tiles, their parent's band
/// and its gutter, with rests shorter and longer than the settle time.
#[gpui_kit::test]
fn the_panel_skips_a_parent_crossed_between_its_children(
    cx: &mut TestAppContext,
) {
    use crate::state::HOVER_SETTLE;
    use std::time::Duration;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1400.), px(900.)));
    draw(cx);
    let junk = temp.path().join("junk");
    // Where the pointer goes, the tile under it there, and whether that is
    // a gutter.
    let mut spots = Vec::new();
    for name in ["junk/blob.bin", "junk", "junk/deeper"] {
        let path = temp.path().join(name);
        hover_on(&view, cx, &path);
        let at = read(&view, cx, |app| app.pointer).expect("on the mosaic");
        let origin = read(&view, cx, |app| app.treemap_origin.get());
        let crumbs = read(&view, cx, |app| app.crumbs_for_path(&path));
        spots.push((
            Point::new(origin.x + at.x, origin.y + at.y),
            crumbs,
            false,
        ));
    }
    let gutter = gutter_of(&view, cx, &junk);
    spots.push((
        gutter,
        read(&view, cx, |app| app.crumbs_for_path(&junk)),
        true,
    ));
    let rests = [
        Duration::from_millis(1),
        Duration::from_millis(3),
        HOVER_SETTLE / 2,
        HOVER_SETTLE,
        HOVER_SETTLE * 2,
    ];
    // A fixed linear congruential sequence, so a failure replays.
    let mut seed = 0x2545_f491_u32;
    let mut next = |below: usize| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 16) as usize % below
    };
    for sweep in 0..32 {
        update(&view, cx, Disktree::on_mouse_leave);
        let selected = read(&view, cx, |app| app.selected.clone());
        // The model: what the panel describes, and how long the pointer
        // has been on the tile it is on.
        let mut shown: Option<Vec<usize>> = None;
        let mut on: Option<(Option<Vec<usize>>, Duration)> = None;
        for step in 0..8 {
            let (at, crumbs, gutter) = spots[next(spots.len())].clone();
            let rest = rests[next(rests.len())];
            cx.simulate_mouse_move(at, None, gpui_kit::Modifiers::default());
            cx.executor().advance_clock(rest);
            cx.run_until_parked();
            draw(cx);
            let stayed = match &on {
                Some((tile, stayed)) if *tile == crumbs => *stayed + rest,
                _ => rest,
            };
            on = Some((crumbs.clone(), stayed));
            if !gutter || stayed >= HOVER_SETTLE {
                shown = crumbs;
            }
            assert_eq!(
                read(&view, cx, Disktree::panel_target),
                shown.clone().or_else(|| selected.clone()),
                "sweep {sweep}, step {step}: rested {rest:?} at {at:?}, \
                 gutter {gutter}",
            );
        }
    }

    // Child to gutter to child, quickly: the parent never shows.
    let (blob, deeper) = (spots[0].clone(), spots[2].clone());
    let deeper_at = deeper.1.clone();
    update(&view, cx, Disktree::on_mouse_leave);
    for (at, crumbs, _) in [blob.clone(), spots[3].clone(), deeper] {
        cx.simulate_mouse_move(at, None, gpui_kit::Modifiers::default());
        cx.executor().advance_clock(Duration::from_millis(2));
        cx.run_until_parked();
        draw(cx);
        let shown = read(&view, cx, Disktree::panel_target);
        assert_ne!(shown, spots[1].1, "the parent flashed");
        if crumbs != spots[3].1 {
            assert_eq!(shown, crumbs);
        }
    }

    // A click in the gutter describes the parent at once. Nothing is
    // selected first, so the click selects rather than opens.
    press(cx, "escape");
    cx.simulate_mouse_move(blob.0, None, gpui_kit::Modifiers::default());
    draw(cx);
    cx.simulate_mouse_move(gutter, None, gpui_kit::Modifiers::default());
    cx.simulate_event(gpui_kit::MouseDownEvent {
        button: gpui_kit::MouseButton::Left,
        position: gutter,
        modifiers: gpui_kit::Modifiers::none(),
        click_count: 1,
        first_mouse: false,
    });
    assert_eq!(read(&view, cx, Disktree::panel_target), spots[3].1);
    cx.simulate_event(gpui_kit::MouseUpEvent {
        button: gpui_kit::MouseButton::Left,
        position: gutter,
        modifiers: gpui_kit::Modifiers::none(),
        click_count: 1,
    });
    draw(cx);

    // After the keyboard moves the selection, a pointer coming back to a
    // gutter starts from that selection, not from the hover the panel
    // described before the keys. A simulated keystroke also ends the
    // hover here, which a real one does not, so the keys' effect is
    // written directly: the pointer inactive, another tile selected.
    update(&view, cx, Disktree::on_mouse_leave);
    cx.simulate_mouse_move(blob.0, None, gpui_kit::Modifiers::default());
    draw(cx);
    assert_eq!(read(&view, cx, Disktree::panel_target), blob.1);
    let selected = deeper_at;
    update(&view, cx, |app, cx| {
        app.pointer_active = false;
        app.select(selected.clone(), cx);
    });
    draw(cx);
    assert_eq!(read(&view, cx, Disktree::panel_target), selected);
    cx.simulate_mouse_move(gutter, None, gpui_kit::Modifiers::default());
    draw(cx);
    assert_eq!(read(&view, cx, Disktree::panel_target), selected);

    // Leaving the mosaic from a gap with no tile, while the panel still
    // shows the last tile, draws the panel again with the selection.
    let gap = update(&view, cx, |app, _| {
        let area = app.treemap_size.get();
        let (w, h) = (area.width.as_f32(), area.height.as_f32());
        let steps = |length: f32| {
            (0..(length * 2.0) as usize).map(|step| step as f32 / 2.0)
        };
        let (x, y) = steps(h)
            .flat_map(|y| steps(w).map(move |x| (x, y)))
            .find(|&(x, y)| app.tile_at(x, y).is_none())
            .expect("a gap with no tile");
        let origin = app.treemap_origin.get();
        Point::new(origin.x + px(x), origin.y + px(y))
    });
    update(&view, cx, Disktree::on_mouse_leave);
    cx.simulate_mouse_move(blob.0, None, gpui_kit::Modifiers::default());
    cx.simulate_mouse_move(gap, None, gpui_kit::Modifiers::default());
    draw(cx);
    assert_eq!(read(&view, cx, Disktree::panel_target), blob.1);
    let notified = std::rc::Rc::new(std::cell::Cell::new(false));
    let observed = std::rc::Rc::clone(&notified);
    let _subscription =
        cx.update(|_, cx| cx.observe(&view, move |_, _| observed.set(true)));
    update(&view, cx, Disktree::on_mouse_leave);
    assert!(notified.get(), "leaving draws the panel again");
}

fn probe_runs(runs: &std::sync::atomic::AtomicUsize) -> usize {
    runs.load(std::sync::atomic::Ordering::SeqCst)
}

/// Sweeping the pointer across checkouts runs no git; resting on one runs
/// it once, and the panel shows the answer.
#[gpui_kit::test]
fn a_sweep_over_checkouts_asks_nothing_and_a_rest_asks_once(
    cx: &mut TestAppContext,
) {
    use crate::git_store::{DWELL, Probe, Shown};

    cx.update(init);
    let temp = checkouts();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1400.), px(900.)));
    // Nothing selected, so only the pointer chooses what the panel shows.
    press(cx, "escape");
    assert_eq!(read(&view, cx, |app| app.selected.clone()), None);
    let runs = count_probes(&view, cx, Probe::Known(clean_checkout()));

    for name in ["alpha", "beta", "gamma", "alpha", "beta"] {
        hover_on(&view, cx, &temp.path().join(name));
        cx.run_until_parked();
    }
    assert_eq!(probe_runs(&runs), 0, "a sweep asks nothing");

    // The pointer stays on beta.
    cx.executor().advance_clock(DWELL);
    cx.run_until_parked();
    draw(cx);
    cx.run_until_parked();
    assert_eq!(probe_runs(&runs), 1, "resting asks once");
    let beta = temp.path().join("beta");
    assert!(read(&view, cx, |app| {
        app.git.shown(&beta) == Shown::Answer(&Probe::Known(clean_checkout()))
    }));

    // Resting longer asks nothing more.
    for _ in 0..3 {
        cx.executor().advance_clock(DWELL);
        cx.run_until_parked();
        draw(cx);
        cx.run_until_parked();
    }
    assert_eq!(probe_runs(&runs), 1);
}

/// Selecting a checkout runs git once at once; selecting it again reads
/// the answer instead.
#[gpui_kit::test]
fn selecting_a_checkout_asks_once_and_then_reads_the_answer(
    cx: &mut TestAppContext,
) {
    use crate::git_store::Probe;

    cx.update(init);
    let temp = checkouts();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1400.), px(900.)));
    let runs = count_probes(&view, cx, Probe::Known(clean_checkout()));
    let alpha = temp.path().join("alpha");
    let beta = temp.path().join("beta");
    let crumbs = |path: &Path| {
        read(&view, cx, |app| app.crumbs_for_path(path)).expect("in the tree")
    };
    let (alpha_at, beta_at) = (crumbs(&alpha), crumbs(&beta));
    assert_eq!(
        read(&view, cx, |app| app.selected.clone()),
        Some(alpha_at.clone()),
        "the largest is selected"
    );

    for _ in 0..5 {
        draw(cx);
        cx.run_until_parked();
    }
    assert_eq!(probe_runs(&runs), 1, "five frames, one probe");

    let select = |at: &Vec<usize>, cx: &mut Window| {
        let at = at.clone();
        update(&view, cx, move |app, cx| {
            app.selected = Some(at);
            cx.notify();
        });
        draw(cx);
        cx.run_until_parked();
    };
    select(&beta_at, cx);
    assert_eq!(probe_runs(&runs), 2, "another checkout, another probe");
    select(&alpha_at, cx);
    draw(cx);
    cx.run_until_parked();
    assert_eq!(probe_runs(&runs), 2, "alpha's answer is remembered");
}

#[gpui_kit::test]
fn a_cancelled_probe_wakes_the_panel_after_its_replacement_expires(
    cx: &mut TestAppContext,
) {
    use crate::git_store::{Ask, Probe, Shown, Wanted, ready};
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    cx.update(init);
    let temp = checkouts();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1400.), px(900.)));
    cx.run_until_parked();

    let (release, held) = async_channel::bounded(1);
    let runs = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&runs);
    update(&view, cx, |app, _| {
        app.git.clear();
        app.git_probe = Arc::new(move |_, _| {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                held.clone()
            } else {
                ready(Probe::Known(clean_checkout()))
            }
        });
    });
    draw(cx);
    cx.run_until_parked();
    assert_eq!(probe_runs(&runs), 1);

    let notified = Rc::new(Cell::new(false));
    let observed = Rc::clone(&notified);
    let _subscription =
        cx.update(|_, cx| cx.observe(&view, move |_, _| observed.set(true)));
    let alpha = temp.path().join("alpha");
    update(&view, cx, |app, cx| {
        app.git.clear();
        // Model the last frame's direct wish at its original time, before
        // releasing the old job. A draw during clock advance would renew it.
        let asked_at = cx
            .background_executor()
            .now()
            .checked_sub(Duration::from_secs(4))
            .expect("test clock can represent the earlier wish");
        assert_eq!(
            app.git.want(&alpha, Ask::Direct, asked_at),
            Wanted::Pending
        );
        release.try_send(Probe::TimedOut).expect("old completion");
    });
    cx.run_until_parked();
    assert!(notified.get(), "the completion must wake the panel");

    // The next frame renews the still-visible wish and gets a fresh answer.
    draw(cx);
    cx.run_until_parked();
    assert_eq!(probe_runs(&runs), 2);
    read(&view, cx, |app| {
        assert_eq!(app.git.lapsed, 1);
        assert_eq!(
            app.git.shown(&alpha),
            Shown::Answer(&Probe::Known(clean_checkout()))
        );
    });
}

/// A checkout left selected is not asked again while the window is in
/// the background, however stale its answer gets; it is refreshed once
/// when the window comes back.
#[gpui_kit::test]
fn a_background_window_leaves_a_stale_answer_until_it_is_active(
    cx: &mut TestAppContext,
) {
    use crate::git_store::{FRESH_FOR, Probe};

    cx.update(init);
    let temp = checkouts();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1400.), px(900.)));
    // A test window opens in the background; bring it to the front.
    cx.update(|window, _| window.activate_window());
    let runs = count_probes(&view, cx, Probe::Known(clean_checkout()));
    draw(cx);
    cx.run_until_parked();
    assert!(cx.update(|window, _| window.is_window_active()));
    assert_eq!(probe_runs(&runs), 1, "the selection is asked about");

    cx.deactivate_window();
    for _ in 0..5 {
        cx.executor().advance_clock(FRESH_FOR);
        cx.run_until_parked();
        draw(cx);
        cx.run_until_parked();
    }
    assert_eq!(probe_runs(&runs), 1, "nobody is looking");

    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    draw(cx);
    cx.run_until_parked();
    assert_eq!(probe_runs(&runs), 2, "back in front, it is refreshed");
    draw(cx);
    cx.run_until_parked();
    assert_eq!(probe_runs(&runs), 2, "once");
}

/// A checkout git could not read within its limit is drawn as such, and
/// not asked again on the frames that follow.
#[gpui_kit::test]
fn a_timed_out_checkout_is_drawn_and_not_asked_again(cx: &mut TestAppContext) {
    use crate::git_store::{Probe, Shown};

    cx.update(init);
    let temp = checkouts();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1400.), px(900.)));
    let runs = count_probes(&view, cx, Probe::TimedOut);
    for _ in 0..5 {
        draw(cx);
        cx.run_until_parked();
    }
    assert_eq!(probe_runs(&runs), 1);
    let alpha = temp.path().join("alpha");
    assert!(read(&view, cx, |app| {
        app.git.shown(&alpha) == Shown::Answer(&Probe::TimedOut)
    }));
}

/// The side panel asks whether the selection is a checkout once per
/// selection, not on every frame it draws.
#[gpui_kit::test]
fn the_panel_checks_for_a_checkout_once_per_selection(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    // Opening the window draws its first frame, so count from before it.
    crate::git::CHECKS.set(0);
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1400.), px(900.)));
    for _ in 0..5 {
        draw(cx);
    }
    assert!(
        cx.debug_bounds("side-panel-scroll").is_some(),
        "the panel is shown"
    );
    assert_eq!(read(&view, cx, |app| app.selected.clone()), Some(vec![0]));
    assert_eq!(crate::git::CHECKS.get(), 1, "five frames, one check");

    // Another directory is another question, asked once.
    update(&view, cx, |app, cx| {
        app.selected = Some(vec![1]);
        cx.notify();
    });
    for _ in 0..5 {
        draw(cx);
    }
    let next_is_dir = read(&view, cx, |app| {
        app.node_at(&[1])
            .is_some_and(disktree_core::index::Node::is_dir)
    });
    assert!(next_is_dir, "the fixture's second entry is a directory");
    assert_eq!(crate::git::CHECKS.get(), 2);

    // With nothing selected the panel describes the scan root, which is
    // never asked about: not even its `.git`, let alone `git status`.
    std::fs::create_dir(temp.path().join(".git")).expect("mkdir .git");
    press(cx, "escape");
    for _ in 0..5 {
        draw(cx);
    }
    assert_eq!(read(&view, cx, |app| app.selected.clone()), None);
    assert_eq!(crate::git::CHECKS.get(), 2, "the root is not checked");
    // `git` fills only when a background ask finishes; let any finish.
    cx.run_until_parked();
    let root = temp.path().to_path_buf();
    assert!(
        read(&view, cx, |app| {
            app.git.shown(&root) == crate::git_store::Shown::Asking
        }),
        "no git status"
    );
}

/// Shift-U, which opened the Updates panel, opens Settings › Updates in
/// its own window now; the main window is left as it was.
#[gpui_kit::test]
fn shift_u_opens_settings_updates(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let crumbs = read(&view, cx, |app| app.crumbs.clone());
    press(cx, "shift-u");
    cx.run_until_parked();
    let settings = cx.update(|_, cx| {
        crate::aux_window::find::<crate::settings::SettingsWindow>(cx, |_| true)
            .and_then(|handle| handle.read(cx).ok().map(|view| view.pane))
    });
    assert_eq!(settings, Some(crate::settings::Pane::Updates));
    assert_eq!(read(&view, cx, |app| app.crumbs.clone()), crumbs);
}

/// Help's documents draw from what this build ships, and Copy puts the
/// whole document on the clipboard.
#[gpui_kit::test]
fn help_documents_draw_and_copy(cx: &mut TestAppContext) {
    use crate::doc_window::{Doc, DocWindow};

    cx.update(init);
    for doc in [Doc::Changelog, Doc::License, Doc::ThirdPartyNotices] {
        let (_, cx) = cx.add_window_view(move |_, cx| DocWindow::new(doc, cx));
        draw(cx);
        assert!(cx.debug_bounds("title-strip").is_some(), "{doc:?}");
        let copy = cx
            .debug_bounds(crate::doc_window::COPY_ID)
            .unwrap_or_else(|| panic!("{doc:?} has Copy"));
        cx.simulate_click(copy.center(), gpui_kit::Modifiers::none());
        draw(cx);
        let copied = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();
        assert_eq!(copied, doc.source(), "{doc:?}");
    }
}

/// A contrived `main.log` in a temporary folder, and the Logs window over
/// it at its opening size. Nothing is remembered: there is no settings
/// file.
fn logs_over<'a>(
    cx: &'a mut TestAppContext,
    text: &str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    Entity<crate::logs_window::LogsWindow>,
    &'a mut Window,
) {
    cx.update(init);
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("main.log");
    std::fs::write(&path, text).expect("write the log");
    let log = path.clone();
    let (view, cx) = cx.add_window_view(move |window, cx| {
        crate::logs_window::LogsWindow::new(Some(log), None, window, cx)
    });
    cx.simulate_resize(gpui_kit::size(
        gpui_kit::px(1120.0),
        gpui_kit::px(720.0),
    ));
    draw(cx);
    draw(cx);
    (dir, path, view, cx)
}

fn append_log(path: &std::path::Path, text: &str) {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open the log");
    std::io::Write::write_all(&mut file, text.as_bytes()).expect("append");
}

/// One poll of the file, as the window's timer runs it.
fn poll_logs(cx: &mut Window) {
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(500));
    cx.run_until_parked();
    draw(cx);
}

fn click_on(cx: &mut Window, selector: &'static str) {
    draw(cx);
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is drawn"));
    cx.simulate_click(bounds.center(), gpui_kit::Modifiers::none());
    draw(cx);
}

fn clipboard(cx: &Window) -> String {
    cx.read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default()
}

/// Logs reads the file, filters by level and by search, steps through the
/// matches, wraps long lines rather than clip them, follows lines written
/// after it opened (or counts them while paused), and copies the lines
/// picked in the gutter exactly as the file has them.
#[gpui_kit::test]
fn logs_follow_the_file_and_filter(cx: &mut TestAppContext) {
    use crate::log_view::Level;
    use crate::logs_window::{
        LIVE_ID, MARK_ID, NEXT_ID, PILL_ID, PREV_ID, SINCE_MARK_ID, WRAP_ID,
    };

    let long = format!(
        "2026-10-30T00:00:02.000-04:00 WARN  pwrdisk::updater: GitHub said \
         403 {}",
        "and kept saying so ".repeat(30)
    );
    let started =
        "2026-10-30T00:00:01.000-04:00 INFO  pwrdisk: started PwrDisk";
    let workers =
        "2026-10-30T00:00:03.000-04:00 DEBUG pwrdisk::scan: 8 workers";
    let failed = "2026-10-30T00:00:04.000-04:00 ERROR pwrdisk::scan: \
                  local scan failed after 0.2 s";
    let (_dir, path, view, cx) =
        logs_over(cx, &format!("{started}\n{long}\n{workers}\n{failed}\n"));
    let visible =
        |cx: &mut Window| cx.update(|_, cx| view.read(cx).view.visible().len());
    assert!(cx.debug_bounds("logs-count").is_some());
    // Debug starts off; its toggle shows it.
    assert_eq!(visible(cx), 3);
    click_on(cx, "logs-level-debug");
    assert_eq!(visible(cx), 4);
    click_on(cx, "logs-level-debug");

    // Wrap is on: the long line takes several rows, the short one one, and
    // its rows cover it at word boundaries within the room it has.
    let row = cx.debug_bounds("log-row-1").expect("line 1").size.height;
    let tall = cx.debug_bounds("log-row-2").expect("line 2").size.height;
    assert!(tall >= row * 3.0, "{tall:?} vs {row:?}");
    let (segments, len) = cx.update(|window, cx| {
        let logs = view.read(cx);
        let raw = logs.view.lines[1].raw().clone();
        (logs.segments(&raw, window, cx), raw.len())
    });
    assert!(segments.len() >= 3, "{segments:?}");
    assert_eq!(segments.first().map(|s| s.start), Some(0));
    assert_eq!(segments.last().map(|s| s.end), Some(len));
    assert!(segments.windows(2).all(|pair| pair[0].end == pair[1].start));
    // Off, every line is one row, and the text scrolls sideways.
    click_on(cx, WRAP_ID);
    assert!(!cx.update(|_, cx| view.read(cx).wrap));
    let unwrapped = cx.debug_bounds("log-row-2").expect("line 2").size.height;
    assert_eq!(unwrapped, row);
    let at = cx.debug_bounds("log-row-2").expect("line 2").center();
    cx.simulate_event(gpui_kit::ScrollWheelEvent {
        position: at,
        delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(
            gpui_kit::px(-120.0),
            gpui_kit::px(0.0),
        )),
        ..Default::default()
    });
    draw(cx);
    assert!(cx.update(|_, cx| view.read(cx).h_offset) > 0.0);
    click_on(cx, WRAP_ID);

    // A search filters, and Enter, Shift-Enter and the chevrons step
    // through what it found.
    let search = cx.update(|_, cx| view.read(cx).search_state());
    cx.update(|window, cx| {
        search.update(cx, |search, cx| search.focus(window, cx));
    });
    cx.simulate_input("pwrdisk");
    draw(cx);
    let active =
        |cx: &mut Window| cx.update(|_, cx| view.read(cx).view.active());
    assert!(!cx.update(|_, cx| view.read(cx).live), "a search pauses");
    assert_eq!(cx.update(|_, cx| view.read(cx).view.match_count()), 3);
    assert_eq!(active(cx), Some(1));
    cx.simulate_keystrokes("enter");
    assert_eq!(active(cx), Some(2));
    cx.simulate_keystrokes("shift-enter shift-enter");
    assert_eq!(active(cx), Some(4));
    click_on(cx, NEXT_ID);
    assert_eq!(active(cx), Some(1));
    click_on(cx, PREV_ID);
    assert_eq!(active(cx), Some(4));
    // Esc clears it, and every line is back.
    cx.update(|window, cx| {
        search.update(cx, |search, cx| search.focus(window, cx));
    });
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(!cx.update(|_, cx| view.read(cx).view.searching()));
    assert_eq!(visible(cx), 3);
    click_on(cx, LIVE_ID);
    assert!(cx.update(|_, cx| view.read(cx).live));

    // Lines picked in the gutter copy as the file has them; Select All
    // takes every line shown.
    click_on(cx, "log-number-1");
    let gutter = cx.debug_bounds("log-number-4").expect("line 4's number");
    cx.simulate_click(gutter.center(), gpui_kit::Modifiers::shift());
    draw(cx);
    assert_eq!(cx.update(|_, cx| view.read(cx).select.lines), Some((1, 4)));
    cx.simulate_keystrokes("ctrl-c");
    assert_eq!(clipboard(cx), format!("{started}\n{long}\n{failed}\n"));
    click_on(cx, "log-number-4");
    cx.simulate_keystrokes("ctrl-c");
    assert_eq!(clipboard(cx), format!("{failed}\n"));
    cx.simulate_keystrokes("ctrl-a ctrl-c");
    assert_eq!(clipboard(cx), format!("{started}\n{long}\n{failed}\n"));
    cx.simulate_keystrokes("escape");
    assert_eq!(cx.update(|_, cx| view.read(cx).select.lines), None);

    // A line written later is read on the next poll.
    let refused = "2026-10-30T00:00:05.000-04:00 ERROR pwrdisk::removal: \
                   removal finished: 0 removed, 0 bytes, 1 failed";
    append_log(&path, &format!("{refused}\n"));
    poll_logs(cx);
    assert_eq!(visible(cx), 4);
    assert_eq!(cx.update(|_, cx| view.read(cx).view.count(Level::Error)), 2);

    // Paused, new lines are counted on the pill, which follows again.
    click_on(cx, LIVE_ID);
    append_log(&path, &format!("{started}\n{refused}\n"));
    poll_logs(cx);
    assert_eq!(cx.update(|_, cx| view.read(cx).new_lines), 2);
    click_on(cx, PILL_ID);
    assert!(cx.update(|_, cx| view.read(cx).live));

    // The mark selects what came after it, and that grows with the log.
    click_on(cx, MARK_ID);
    assert!(cx.debug_bounds("log-mark").is_some());
    append_log(&path, &format!("{started}\n"));
    poll_logs(cx);
    click_on(cx, SINCE_MARK_ID);
    assert_eq!(cx.update(|_, cx| view.read(cx).select.lines), Some((8, 8)));
    append_log(&path, &format!("{refused}\n"));
    poll_logs(cx);
    assert_eq!(cx.update(|_, cx| view.read(cx).select.lines), Some((8, 9)));
    cx.simulate_keystrokes("ctrl-c");
    assert_eq!(clipboard(cx), format!("{started}\n{refused}\n"));
}

/// A rotation reads the files again, even when it leaves `main.log` empty:
/// what was shown pointed into the old file, and drawing it would index
/// past the end.
#[gpui_kit::test]
fn logs_survive_a_rotation_to_an_empty_file(cx: &mut TestAppContext) {
    let (dir, path, view, cx) = logs_over(
        cx,
        "2026-10-30T00:00:01.000-04:00 WARN  pwrdisk: one\n\
         2026-10-30T00:00:02.000-04:00 ERROR pwrdisk: two\n",
    );
    assert_eq!(cx.update(|_, cx| view.read(cx).view.visible().len()), 2);
    // Paused, with a line waiting behind the pill.
    view.update(cx, |logs, cx| logs.set_live(false, cx));
    append_log(&path, "2026-10-30T00:00:02.500-04:00 INFO  pwrdisk: more\n");
    poll_logs(cx);
    assert_eq!(cx.update(|_, cx| view.read(cx).new_lines), 1);

    std::fs::rename(&path, dir.path().join("main.old.log")).expect("rotate");
    std::fs::write(&path, "").expect("a new main.log");
    poll_logs(cx);
    // The old file's lines, from main.old.log, and nothing past them;
    // the pill counted lines of a reading that is gone.
    assert_eq!(cx.update(|_, cx| view.read(cx).view.visible().len()), 3);
    assert_eq!(cx.update(|_, cx| view.read(cx).new_lines), 0);
    view.update(cx, |logs, cx| logs.set_live(true, cx));
    // A real rotation only ever moves a main.log with lines in it: an
    // empty file swapped for another empty one may keep its inode (Linux)
    // or have none (Windows), and there is nothing to notice then.
    append_log(
        &path,
        "2026-10-30T00:00:03.000-04:00 INFO  pwrdisk: three\n",
    );
    poll_logs(cx);
    assert_eq!(cx.update(|_, cx| view.read(cx).view.visible().len()), 4);
    std::fs::write(dir.path().join("main.old.log"), "").expect("emptied");
    std::fs::write(&path, "").expect("truncated");
    poll_logs(cx);
    assert_eq!(cx.update(|_, cx| view.read(cx).view.visible().len()), 0);
    assert!(cx.debug_bounds("logs-count").is_some());
}

/// The left button pressed at `at` (`clicks` in a row), held while the
/// pointer moves, or let go.
fn log_press(
    cx: &mut Window,
    at: gpui_kit::Point<gpui_kit::Pixels>,
    clicks: usize,
    modifiers: gpui_kit::Modifiers,
) {
    cx.simulate_event(gpui_kit::MouseDownEvent {
        button: gpui_kit::MouseButton::Left,
        position: at,
        modifiers,
        click_count: clicks,
        first_mouse: false,
    });
    draw(cx);
}

fn log_drag(cx: &mut Window, at: gpui_kit::Point<gpui_kit::Pixels>) {
    cx.simulate_event(gpui_kit::MouseMoveEvent {
        position: at,
        pressed_button: Some(gpui_kit::MouseButton::Left),
        modifiers: gpui_kit::Modifiers::none(),
    });
    draw(cx);
}

fn log_release(cx: &mut Window, at: gpui_kit::Point<gpui_kit::Pixels>) {
    cx.simulate_event(gpui_kit::MouseUpEvent {
        button: gpui_kit::MouseButton::Left,
        position: at,
        modifiers: gpui_kit::Modifiers::none(),
        click_count: 1,
    });
    draw(cx);
}

fn bounds_of(
    cx: &mut Window,
    selector: &str,
) -> gpui_kit::Bounds<gpui_kit::Pixels> {
    draw(cx);
    let selector: &'static str =
        Box::leak(selector.to_owned().into_boxed_str());
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is drawn"))
}

/// A drag down or up the line numbers extends the line selection over
/// every number it passes, either way from the press, through the rows of
/// a wrapped line, leaving out the lines the levels hide; it ends wherever
/// the button comes up, and never stops the tail.
#[gpui_kit::test]
fn logs_gutter_drag_selects_lines_either_way(cx: &mut TestAppContext) {
    let line = |n: usize, level: &str, say: &str| {
        format!("2026-10-30T00:00:0{n}.000-04:00 {level} pwrdisk: {say}")
    };
    let long = line(3, "WARN ", &"wrapped and wrapped again ".repeat(20));
    let lines = [
        line(1, "INFO ", "one"),
        line(2, "INFO ", "two"),
        long,
        line(4, "INFO ", "four"),
        // Debug starts hidden.
        line(5, "DEBUG", "five"),
        line(6, "ERROR", "six"),
    ];
    let (_dir, _path, view, cx) = logs_over(cx, &(lines.join("\n") + "\n"));
    let selected =
        |cx: &mut Window| cx.update(|_, cx| view.read(cx).select.lines);
    let live = |cx: &mut Window| cx.update(|_, cx| view.read(cx).live);
    let center = |cx: &mut Window, n: usize| {
        bounds_of(cx, &format!("log-number-{n}")).center()
    };
    assert!(live(cx));

    // Down from line 1 to line 4, then back up to 2.
    let at = center(cx, 1);
    log_press(cx, at, 1, gpui_kit::Modifiers::none());
    assert_eq!(selected(cx), Some((1, 1)));
    let at = center(cx, 4);
    log_drag(cx, at);
    assert_eq!(selected(cx), Some((1, 4)));
    let at = center(cx, 2);
    log_drag(cx, at);
    assert_eq!(selected(cx), Some((1, 2)));
    log_release(cx, at);
    // Up, the pointer moves on without changing it.
    let at = center(cx, 6);
    cx.simulate_mouse_move(at, None, gpui_kit::Modifiers::none());
    draw(cx);
    assert_eq!(selected(cx), Some((1, 2)));

    // Up the gutter from the last line: the hidden Debug line is not
    // copied.
    log_press(cx, at, 1, gpui_kit::Modifiers::none());
    let at = center(cx, 1);
    log_drag(cx, at);
    log_release(cx, at);
    assert_eq!(selected(cx), Some((6, 1)));
    cx.simulate_keystrokes("ctrl-c");
    let shown: Vec<&str> = lines
        .iter()
        .filter(|line| !line.contains("DEBUG"))
        .map(String::as_str)
        .collect();
    assert_eq!(clipboard(cx), shown.join("\n") + "\n");

    // The wrapped line's gutter is as tall as its rows: the pointer over
    // its last row reaches it.
    let wrapped = bounds_of(cx, "log-number-3");
    let row = bounds_of(cx, "log-number-1").size.height;
    assert!(wrapped.size.height >= row * 3.0, "{wrapped:?}");
    let at = center(cx, 1);
    log_press(cx, at, 1, gpui_kit::Modifiers::none());
    let low = gpui_kit::point(
        wrapped.center().x,
        wrapped.bottom() - gpui_kit::px(2.0),
    );
    log_drag(cx, low);
    assert_eq!(selected(cx), Some((1, 3)));

    // Let go over the toolbar, off the lines: the drag is over, and a
    // later move with the button down (a drag that started elsewhere)
    // leaves the selection alone.
    let toolbar = bounds_of(cx, "logs-toolbar").center();
    log_release(cx, toolbar);
    let at = center(cx, 6);
    log_drag(cx, at);
    assert_eq!(selected(cx), Some((1, 3)));
    assert!(live(cx), "picking lines does not stop the tail");
    assert_eq!(cx.update(|_, cx| view.read(cx).select.text), None);
}

/// Text in a line is picked by dragging, a double-click picks a word and
/// a triple-click the line; picking pauses the tail; Copy and Command or
/// Control C take the picked text before the selected lines, cut only at
/// whole characters, also across a wrapped line's rows and either way.
#[gpui_kit::test]
fn logs_text_drag_picks_copies_and_pauses(cx: &mut TestAppContext) {
    use crate::log_view::{TextSelection, word_range};
    use crate::logs_window::{COPY_ID, LIVE_ID, WRAP_ID};
    let first = "2026-10-30T00:00:01.000-04:00 INFO  pwrdisk: Settings \
                 \u{203a} Updates \u{65e5}\u{672c}\u{8a9e} \u{1f389} \
                 caf\u{e9} done";
    let second = "2026-10-30T00:00:02.000-04:00 INFO  pwrdisk: second line";
    let long = format!(
        "2026-10-30T00:00:03.000-04:00 WARN  pwrdisk: {}",
        "\u{65e5}\u{672c} wrapped caf\u{e9} text ".repeat(16)
    );
    let (_dir, path, view, cx) =
        logs_over(cx, &format!("{first}\n{second}\n{long}\n"));
    let picked = |cx: &mut Window| cx.update(|_, cx| view.read(cx).select.text);
    let text_of = |cx: &mut Window, text: &TextSelection| {
        cx.update(|_, cx| view.read(cx).view.text_of(text))
    };
    let picked_text = |cx: &mut Window| {
        cx.update(|_, cx| {
            let logs = view.read(cx);
            logs.view.text_of(&logs.select.text.expect("picked"))
        })
    };
    let live = |cx: &mut Window| cx.update(|_, cx| view.read(cx).live);
    // Lines picked in the gutter first: picked text still copies first.
    click_on(cx, "log-number-2");
    assert!(live(cx));

    // A press at the start of line 1's text and a sweep right: every
    // step picks a run from its start, whole characters only.
    let row = bounds_of(cx, "log-text-1-0");
    let y = row.center().y;
    let left = row.left() + gpui_kit::px(1.0);
    log_press(cx, gpui_kit::point(left, y), 1, gpui_kit::Modifiers::none());
    assert!(live(cx), "a click alone does not pause");
    let mut longest = String::new();
    let mut x = left;
    while x < row.right() {
        x += gpui_kit::px(3.0);
        log_drag(cx, gpui_kit::point(x, y));
        let text = picked(cx).expect("picking");
        let copied = text_of(cx, &text);
        assert!(first.starts_with(&copied), "{copied:?}");
        assert!(copied.len() >= longest.len(), "the pick only grows");
        longest = copied;
    }
    log_release(cx, gpui_kit::point(x, y));
    assert_eq!(longest, first, "the sweep reached the line's end");
    assert!(!live(cx), "picked text stops the tail");
    cx.simulate_keystrokes("ctrl-c");
    assert_eq!(clipboard(cx), first);
    // The selection bar's Copy takes it too, and the lines stay picked.
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(String::new()));
    click_on(cx, COPY_ID);
    assert_eq!(clipboard(cx), first);
    assert_eq!(cx.update(|_, cx| view.read(cx).select.lines), Some((2, 2)));

    // New lines while picked are counted, and the pick stays on its line.
    let before = picked(cx);
    append_log(&path, &format!("{second}\n"));
    poll_logs(cx);
    assert_eq!(cx.update(|_, cx| view.read(cx).new_lines), 1);
    assert_eq!(picked(cx), before);

    // A sweep the other way, from the end back to the start: a run that
    // ends at the line's end.
    let right = row.right() - gpui_kit::px(1.0);
    log_press(
        cx,
        gpui_kit::point(right, y),
        1,
        gpui_kit::Modifiers::none(),
    );
    let mut x = right;
    while x > row.left() {
        x -= gpui_kit::px(5.0);
        log_drag(cx, gpui_kit::point(x, y));
        let copied = picked_text(cx);
        assert!(first.ends_with(&copied), "{copied:?}");
    }
    log_release(cx, gpui_kit::point(x, y));
    assert_eq!(picked_text(cx), first);

    // A double-click picks the word under the pointer; a triple-click the
    // line.
    let char_width = cx.update(|_, cx| view.read(cx).char_width);
    let word_at = first.find("pwrdisk").expect("target") + 2;
    #[allow(clippy::cast_precision_loss, reason = "a short ASCII prefix")]
    let into = gpui_kit::px(char_width * (word_at as f32 + 0.5));
    let at = gpui_kit::point(row.left() + into, y);
    log_press(cx, at, 1, gpui_kit::Modifiers::none());
    log_release(cx, at);
    log_press(cx, at, 2, gpui_kit::Modifiers::none());
    // A hand's jitter with the button still down keeps the word whole.
    log_drag(cx, gpui_kit::point(at.x + gpui_kit::px(1.0), at.y));
    log_release(cx, at);
    cx.simulate_keystrokes("ctrl-c");
    assert_eq!(clipboard(cx), &first[word_range(first, word_at)]);
    assert_eq!(clipboard(cx), "pwrdisk");
    log_press(cx, at, 3, gpui_kit::Modifiers::none());
    log_release(cx, at);
    cx.simulate_keystrokes("ctrl-c");
    assert_eq!(clipboard(cx), first);

    // Esc drops both selections; then the gutter's lines copy again.
    cx.simulate_keystrokes("escape");
    assert_eq!(picked(cx), None);
    assert!(cx.debug_bounds("logs-selection-bar").is_none());
    click_on(cx, "log-number-2");
    cx.simulate_keystrokes("ctrl-c");
    assert_eq!(clipboard(cx), format!("{second}\n"));

    // Across the wrapped line's rows: from its second row's start up into
    // its first, and from its first row down into its second.
    let (segments, raw) = cx.update(|window, cx| {
        let logs = view.read(cx);
        let raw = logs.view.lines[2].raw().clone();
        (logs.segments(&raw, window, cx), raw.to_string())
    });
    assert!(segments.len() >= 2, "{segments:?}");
    let upper = bounds_of(cx, "log-text-3-0");
    let lower = bounds_of(cx, "log-text-3-1");
    let start_of_lower =
        gpui_kit::point(lower.left() + gpui_kit::px(1.0), lower.center().y);
    log_press(cx, start_of_lower, 1, gpui_kit::Modifiers::none());
    assert_eq!(
        picked(cx).map(|text| text.anchor.offset),
        Some(segments[1].start)
    );
    log_drag(cx, upper.center());
    let copied = picked_text(cx);
    assert!(!copied.is_empty());
    assert!(raw[..segments[1].start].ends_with(&copied), "{copied:?}");
    log_drag(cx, gpui_kit::point(lower.right(), lower.center().y));
    let copied = picked_text(cx);
    assert!(raw[segments[1].start..].starts_with(&copied), "{copied:?}");
    log_release(cx, start_of_lower);
    let start_of_upper =
        gpui_kit::point(upper.left() + gpui_kit::px(1.0), upper.center().y);
    log_press(cx, start_of_upper, 1, gpui_kit::Modifiers::none());
    log_drag(cx, lower.center());
    let copied = picked_text(cx);
    assert!(copied.len() > segments[0].len(), "{copied:?}");
    assert!(raw.starts_with(&copied), "{copied:?}");
    log_release(cx, start_of_upper);

    // Unwrapped, the line is one row and picks the same way.
    click_on(cx, WRAP_ID);
    let row = bounds_of(cx, "log-text-2");
    let start = gpui_kit::point(row.left() + gpui_kit::px(1.0), row.center().y);
    log_press(cx, start, 1, gpui_kit::Modifiers::none());
    log_drag(cx, gpui_kit::point(row.right(), row.center().y));
    log_release(cx, start);
    cx.simulate_keystrokes("ctrl-c");
    assert_eq!(clipboard(cx), second);
    click_on(cx, LIVE_ID);
    assert!(live(cx));
}

/// Picked text the levels hide leaves Copy to the selected lines, and the
/// bar says what Copy takes, not "0 characters".
#[gpui_kit::test]
fn logs_hidden_picked_text_leaves_copy_to_the_lines(cx: &mut TestAppContext) {
    let warn = "2026-10-30T00:00:01.000-04:00 WARN  pwrdisk: slow disk";
    let info = "2026-10-30T00:00:02.000-04:00 INFO  pwrdisk: scan finished";
    let (_dir, _path, view, cx) = logs_over(cx, &format!("{warn}\n{info}\n"));
    click_on(cx, "log-number-1");
    let row = bounds_of(cx, "log-text-2-0");
    let y = row.center().y;
    log_press(
        cx,
        gpui_kit::point(row.left() + gpui_kit::px(1.0), y),
        3,
        gpui_kit::Modifiers::none(),
    );
    log_release(cx, row.center());
    cx.simulate_keystrokes("ctrl-c");
    assert_eq!(clipboard(cx), info);
    // Info hidden: the pick shows nothing, so the lines are copied.
    click_on(cx, "logs-level-info");
    assert!(cx.update(|_, cx| view.read(cx).select.active_text().is_some()));
    cx.simulate_keystrokes("ctrl-c");
    assert_eq!(clipboard(cx), format!("{warn}\n"));
    click_on(cx, crate::logs_window::COPY_ID);
    assert_eq!(clipboard(cx), format!("{warn}\n"));
}

/// A drag held past the lines' bottom or top scrolls them and carries the
/// selection to the lines that come into view, for line numbers and for
/// text alike; back inside the lines, or let go, the scrolling stops.
#[gpui_kit::test]
fn logs_drag_held_past_an_edge_scrolls_and_extends(cx: &mut TestAppContext) {
    let (_dir, _path, view, cx) = logs_over(cx, &invented_log(300));
    // At the top, with nothing selected.
    cx.update(|window, cx| {
        view.read(cx)
            .search_state()
            .update(cx, |search, cx| search.focus(window, cx));
    });
    draw(cx);
    press(cx, "escape");
    press(cx, "home");
    press(cx, "escape");
    let lines = |cx: &mut Window| cx.update(|_, cx| view.read(cx).select.lines);
    let tick = |cx: &mut Window, ticks: usize| {
        for _ in 0..ticks {
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(16));
            cx.run_until_parked();
            draw(cx);
        }
    };
    assert_eq!(first_log_row(cx), Some(1));
    let viewport = bounds_of(cx, "logs-viewport");
    let start = bounds_of(cx, "log-number-2").center();
    let below =
        gpui_kit::point(start.x, viewport.bottom() + gpui_kit::px(40.0));
    // Far enough past the top for the fastest step, so the way back up
    // takes few ticks.
    let above = gpui_kit::point(start.x, viewport.top() - gpui_kit::px(120.0));

    // Down the gutter and past the bottom: the lines scroll, and the
    // selection follows the line at the bottom edge.
    log_press(cx, start, 1, gpui_kit::Modifiers::none());
    log_drag(cx, below);
    let shown_before = (1..=300)
        .rev()
        .find(|n| {
            cx.debug_bounds(Box::leak(format!("log-row-{n}").into_boxed_str()))
                .is_some()
        })
        .expect("a last row");
    tick(cx, 40);
    let (anchor, end) = lines(cx).expect("lines picked");
    assert_eq!(anchor, 2);
    assert!(end > shown_before + 10, "{end} vs {shown_before}");
    assert!(first_log_row(cx).unwrap_or(1) > 1, "the list scrolled");
    // Up past the top: back over the anchor to the first line.
    log_drag(cx, above);
    for _ in 0..100 {
        if first_log_row(cx) == Some(1) && lines(cx) == Some((2, 1)) {
            break;
        }
        tick(cx, 1);
    }
    assert_eq!(lines(cx), Some((2, 1)));
    assert_eq!(first_log_row(cx), Some(1));
    // A move with the button up, off the lines, lets go as a release
    // would: holding it again past the edge scrolls nothing.
    let at_rest = lines(cx);
    cx.simulate_mouse_move(below, None, gpui_kit::Modifiers::none());
    log_drag(cx, below);
    tick(cx, 20);
    assert_eq!((lines(cx), first_log_row(cx)), (at_rest, Some(1)));
    // Let go: nothing moves any more.
    log_press(cx, start, 1, gpui_kit::Modifiers::none());
    log_drag(cx, below);
    tick(cx, 5);
    let held = lines(cx);
    log_release(cx, below);
    let row = first_log_row(cx);
    tick(cx, 30);
    assert_eq!((first_log_row(cx), lines(cx)), (row, held));

    // Text: a press in line 3 dragged past the bottom picks whole lines
    // past it, and stops once the pointer is back among the lines.
    press(cx, "home");
    press(cx, "escape");
    let text = bounds_of(cx, "log-text-3-0");
    log_press(
        cx,
        gpui_kit::point(text.left() + gpui_kit::px(1.0), text.center().y),
        1,
        gpui_kit::Modifiers::none(),
    );
    log_drag(cx, below);
    tick(cx, 40);
    let picked = cx
        .update(|_, cx| view.read(cx).select.active_text())
        .expect("text picked");
    assert!(picked.focus.number > shown_before + 10, "{picked:?}");
    assert!(!cx.update(|_, cx| view.read(cx).live), "picking pauses");
    log_drag(cx, viewport.center());
    let row = first_log_row(cx);
    tick(cx, 30);
    assert_eq!(first_log_row(cx), row, "back inside, it stops");
    log_release(cx, viewport.center());
    cx.simulate_keystrokes("ctrl-c");
    let copied = clipboard(cx);
    assert!(copied.starts_with("2026-10-31T12:00:00.000-04:00"));
    assert!(copied.lines().count() > 10, "{copied}");
}

/// Restart to update never exits while a removal runs, wherever it is
/// asked from (Settings goes through the main window): it says why.
#[gpui_kit::test]
fn restart_to_update_waits_for_a_removal(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.run = Some(disktree_core::removal::spawn(
            disktree_core::removal::Plan::default(),
            RemovalMode::Trash,
        ));
        assert!(!app.can_restart_to_update());
        app.restart_to_update(cx);
    });
    let notice = read(&view, cx, Disktree::notice);
    assert!(
        notice.is_some_and(|(text, _)| text.contains("removal")),
        "restart refused while removing"
    );
    update(&view, cx, |app, _| app.run = None);
}

/// Off macOS the strip carries the menu button, and its dropdown lists the
/// menu bar's template; Escape closes it.
#[gpui_kit::test]
fn the_strip_menu_lists_the_menus_off_macos(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    for (name, frame) in window_frames() {
        update(&view, cx, |app, cx| {
            app.chrome_pin = Some(frame.clone());
            cx.notify();
        });
        draw(cx);
        let mac = frame.platform == crate::chrome::Platform::MacOs;
        assert_eq!(
            cx.debug_bounds("app-menu-button").is_some(),
            !mac,
            "{name}"
        );
    }
    let button = cx.debug_bounds("app-menu-button").expect("menu button");
    cx.simulate_click(button.center(), gpui_kit::Modifiers::none());
    draw(cx);
    assert!(read(&view, cx, |app| app.app_menu_open));
    assert!(cx.debug_bounds("app-menu").is_some());
    // The first group's first row: File › Open Folder….
    assert!(cx.debug_bounds("app-menu-0-0").is_some());
    press(cx, "escape");
    assert!(!read(&view, cx, |app| app.app_menu_open));
    assert!(cx.debug_bounds("app-menu").is_none());
}

/// Copy Diagnostics Info writes the report, with the main window's
/// session and no path it scanned, and says so in a toast.
#[gpui_kit::test]
fn copy_diagnostics_info_names_no_scanned_path(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    // As the menu runs it: after the dispatch that asked.
    cx.update(|_, cx| cx.defer(crate::help::copy_diagnostics));
    cx.run_until_parked();
    let report = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default();
    assert!(
        report.starts_with("PwrDisk diagnostics, collected "),
        "{report}"
    );
    assert!(report.contains("\n[Session]\nScan: local"), "{report}");
    let root = temp.path().display().to_string();
    assert!(!report.contains(&root), "{report}");
    let notice = read(&view, cx, Disktree::notice);
    assert!(
        notice.is_some_and(|(text, _)| text.starts_with("Diagnostics copied")),
        "the main window says it copied"
    );
}

#[gpui_kit::test]
fn the_volume_picker_opens_moves_and_closes(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    // The picker lists volumes and draws them without panicking; Escape
    // leaves the scan where it was.
    press(cx, "v");
    assert!(read(&view, cx, |app| app.volumes_open));
    draw(cx);
    assert!(cx.debug_bounds("disktree-root").is_some());
    let before = read(&view, cx, |app| app.root_path.clone());
    press(cx, "down");
    press(cx, "up");
    press(cx, "escape");
    assert!(!read(&view, cx, |app| app.volumes_open));
    assert_eq!(read(&view, cx, |app| app.root_path.clone()), before);
}

/// Enter must reach the picker even when its dialog owns keyboard focus.
#[gpui_kit::test]
fn enter_in_the_focused_volume_picker_scans_the_selected_root(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    // Accepting a local root canonicalizes it; the checkout itself can
    // have another spelling, so compare against the resolved path.
    let target = dunce::canonicalize(temp.path().join("junk")).unwrap();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, _| {
        app.volumes = vec![disktree_core::space::Volume {
            point: target.clone(),
            device: None,
            space: None,
        }];
        app.volume_highlight = 0;
        app.volumes_open = true;
    });
    let focus = read(&view, cx, |app| app.confirm_focus.clone());
    cx.update(|window, cx| window.focus(&focus, cx));
    draw(cx);
    assert!(!read(&view, cx, Disktree::can_start_over));
    press(cx, "enter");
    assert!(!read(&view, cx, |app| app.volumes_open));
    assert_eq!(
        read(&view, cx, |app| app.root_path.clone()),
        dunce::canonicalize(target).expect("canonical selected root")
    );
    finish_scan(&view, cx);
    assert!(read(&view, cx, |app| app.tree().is_some()));
}

#[gpui_kit::test]
fn the_volume_picker_is_centred_and_ignores_clicks_outside(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    // Fixed rows, so this is about where the popup lands and not about which
    // disks the machine running the test happens to have.
    update(&view, cx, |app, cx| {
        app.volumes = vec![
            Volume {
                point: PathBuf::from("/one"),
                device: Some("/dev/one".into()),
                space: Some(SpaceInfo {
                    total: 1_000,
                    free: 500,
                    available: 400,
                    native: None,
                }),
            },
            Volume {
                point: PathBuf::from("/two"),
                device: None,
                space: None,
            },
        ];
        app.volumes_open = true;
        cx.notify();
    });
    draw(cx);

    let viewport = cx.update(|window, _| window.viewport_size());
    let rows = cx.debug_bounds("volume-rows").expect("the rows are drawn");
    let centre = rows.center();
    assert!(
        (centre.x - viewport.width / 2.0).abs() < px(4.),
        "the popup is not centred across: {centre:?} in {viewport:?}"
    );
    assert!(
        (centre.y - viewport.height / 2.0).abs() < px(150.),
        "the popup is not centred down: {centre:?} in {viewport:?}"
    );

    // A dialog keeps what was typed: a click in the corner, outside the
    // popup, closes nothing. Cancel and Escape do.
    cx.simulate_click(
        gpui_kit::point(px(4.), px(4.)),
        gpui_kit::Modifiers::none(),
    );
    draw(cx);
    assert!(
        read(&view, cx, |app| app.volumes_open),
        "clicking outside the picker leaves it open"
    );
}

#[gpui_kit::test]
fn showing_a_tile_that_is_gone_says_so_instead(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    // The selection is .cache, the largest; take it away behind the tree.
    std::fs::remove_dir_all(temp.path().join(".cache")).expect("remove");
    press(cx, "o");
    let notice = read(&view, cx, Disktree::notice);
    let (message, _) = notice.expect("a notice");
    assert!(message.contains("no longer on disk"), "{message}");
}

#[gpui_kit::test]
fn command_chords_are_not_read_as_plain_letters(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    // ⌘P and ⌘D are the menu bar's or nobody's; read as `p` and `d` they
    // would hide the selection and re-scan.
    let shown = read(&view, cx, |app| app.show_selection);
    press(cx, "cmd-p cmd-d");
    assert_eq!(read(&view, cx, |app| app.show_selection), shown);
    assert!(read(&view, cx, |app| app.options.apparent_size));
    press(cx, "p");
    assert_eq!(read(&view, cx, |app| app.show_selection), !shown);
}

#[gpui_kit::test]
fn the_treemap_zooms_with_the_wheel_and_resets(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let middle = read(&view, cx, |app| {
        let size = app.treemap_size.get();
        Point::new(size.width / 2.0, size.height / 2.0)
    });
    update(&view, cx, |app, cx| {
        app.zoom_at(middle.x.as_f32(), middle.y.as_f32(), 1.5, cx);
    });
    let zoomed = read(&view, cx, |app| app.view.scale);
    assert!(zoomed > 1.0, "scale after zooming: {zoomed}");

    press(cx, "0");
    assert!((read(&view, cx, |app| app.view.scale) - 1.0).abs() < f32::EPSILON);
}

/// Both appearances Omarchy ships must draw: the palette is derived from the
/// theme, so a light theme is a real second configuration.
#[gpui_kit::test]
fn both_appearances_draw(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    for theme in [Theme::tokyo_night(), Theme::flexoki_light()] {
        view.update(cx, |_, cx| {
            theme.clone().apply(cx);
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("disktree-root").is_some());
    }
}

/// A view built without a scan keeps working: the screens must not assume a
/// walk is in flight.
#[gpui_kit::test]
fn a_view_without_flags_or_marks_still_draws(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.screen = Screen::Review;
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("disktree-root").is_some());

    update(&view, cx, |app, cx| {
        app.screen = Screen::Running;
        cx.notify();
    });
    draw(cx);

    update(&view, cx, |app, cx| {
        app.screen = Screen::Done;
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("disktree-root").is_some());
}

/// In a short window what does not fit in the summary is reached by
/// scrolling it. Its box ended above the footer even before the fix; its
/// content painted past the box, so the wheel checks are the guard.
#[gpui_kit::test]
fn the_review_summary_fits_a_short_window(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1100.), px(420.)));
    update(&view, cx, |app, cx| {
        app.marks.toggle(
            disktree_core::removal::Target {
                path: temp.path().join("junk"),
                bytes: 300_000,
                is_dir: true,
                hidden: false,
            },
            app.path_style(),
        );
        app.screen = Screen::Review;
        cx.notify();
    });
    draw(cx);
    draw(cx);
    let summary = cx.debug_bounds("review-summary").expect("summary");
    let footer = cx.debug_bounds("review-footer").expect("footer");
    assert!(
        summary.bottom() <= footer.top(),
        "summary ends at {:?}, under the footer at {:?}",
        summary.bottom(),
        footer.top()
    );
    // The panel's end starts below its bottom edge, and the wheel brings
    // it up into view. Without scrolling it stays put and paints over the
    // footer.
    let end = cx.debug_bounds("review-summary-end").expect("summary end");
    assert!(end.bottom() > summary.bottom(), "starts out of view");
    cx.simulate_event(gpui_kit::ScrollWheelEvent {
        position: summary.center(),
        delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(
            px(0.),
            px(-2000.),
        )),
        ..Default::default()
    });
    draw(cx);
    let scrolled = cx.debug_bounds("review-summary-end").expect("summary end");
    assert!(scrolled.top() < end.top(), "{scrolled:?} did not move");
    assert!(
        scrolled.bottom() <= summary.bottom(),
        "{scrolled:?} still past {summary:?}"
    );
}

/// The removal mode is a choice with two independent channels: the key and the
/// button both have to reach the same state.
#[gpui_kit::test]
fn the_review_screen_switches_removal_mode(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.marks.toggle(
            disktree_core::removal::Target {
                path: temp.path().join("junk"),
                bytes: 300_000,
                is_dir: true,
                hidden: false,
            },
            app.path_style(),
        );
        app.screen = Screen::Review;
        cx.notify();
    });
    draw(cx);

    press(cx, "m");
    assert_eq!(read(&view, cx, |app| app.removal_mode), RemovalMode::Trash);
    // A Ctrl chord is not its letter: Edit's rows replay them (Select All
    // is ctrl-a), and ctrl-p must not choose permanent removal.
    press(cx, "ctrl-p");
    assert_eq!(read(&view, cx, |app| app.removal_mode), RemovalMode::Trash);
    press(cx, "p");
    assert_eq!(
        read(&view, cx, |app| app.removal_mode),
        RemovalMode::Permanent
    );
    press(cx, "!");
    assert!(read(&view, cx, |app| app.marks.is_empty()));
}

/// Put `paths` on the marked list, as the treemap would.
fn mark_paths(view: &Entity<Disktree>, cx: &mut Window, paths: &[PathBuf]) {
    update(view, cx, |app, cx| {
        for path in paths {
            app.marks.toggle(
                disktree_core::removal::Target {
                    path: path.clone(),
                    bytes: 1_000,
                    is_dir: true,
                    hidden: false,
                },
                app.path_style(),
            );
        }
        cx.notify();
    });
}

fn marked(view: &Entity<Disktree>, cx: &Window) -> Vec<PathBuf> {
    read(view, cx, |app| {
        app.marks
            .items()
            .iter()
            .map(|item| item.path.clone())
            .collect()
    })
}

/// Unmark all keeps what it took: `u`, or Edit › Undo, puts it back,
/// and a source switch forgets it, since the paths were that machine's.
#[gpui_kit::test]
fn unmark_all_can_be_undone(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let both = vec![temp.path().join("junk"), temp.path().join("keep")];
    mark_paths(&view, cx, &both);
    update(&view, cx, |app, cx| {
        app.screen = Screen::Review;
        cx.notify();
    });
    click_on(cx, "unmark-all");
    assert!(marked(&view, cx).is_empty());
    let notice = read(&view, cx, Disktree::notice);
    assert!(
        notice.is_some_and(|(message, _)| message.contains("to undo")),
        "the way back is said"
    );
    press(cx, "u");
    assert_eq!(marked(&view, cx), both);

    // The menu's Undo does the same, once.
    press(cx, "!");
    assert!(marked(&view, cx).is_empty());
    cx.dispatch_action(crate::app_menu::Undo);
    draw(cx);
    assert_eq!(marked(&view, cx), both);
    press(cx, "u");
    assert_eq!(marked(&view, cx), both, "nothing more to undo");

    // Keys still reach the window after a click on Export, whose button
    // Unmark all then disables: a disabled button must not keep focus.
    click_on(cx, "export");
    press(cx, "escape");
    press(cx, "!");
    assert!(marked(&view, cx).is_empty());
    press(cx, "u");
    assert_eq!(marked(&view, cx), both);

    // A mark made since stays, and a path it now covers is not re-added.
    press(cx, "!");
    mark_paths(&view, cx, &[temp.path().to_path_buf()]);
    press(cx, "u");
    assert_eq!(marked(&view, cx), vec![temp.path().to_path_buf()]);
    let notice = read(&view, cx, Disktree::notice);
    assert!(
        notice.is_some_and(|(message, _)| message.contains("Nothing to put")),
        "no count of nothing"
    );

    // During a removal the marks are the running list's: Undo leaves
    // them alone and keeps what it holds.
    press(cx, "!");
    update(&view, cx, |app, cx| {
        app.screen = Screen::Running;
        cx.notify();
    });
    cx.dispatch_action(crate::app_menu::Undo);
    draw(cx);
    assert!(marked(&view, cx).is_empty());
    assert!(read(&view, cx, |app| app.unmarked.is_some()));
}

/// The review screen's footer: Export and Unmark all on the left, Back
/// and the commit on the right, the commit in the corner except on
/// Windows, where the default comes first.
#[gpui_kit::test]
fn the_review_footer_puts_the_commit_with_back_on_the_right(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let junk = temp.path().join("junk");
    let (view, cx) = view_over(temp.path(), cx);
    mark_paths(&view, cx, std::slice::from_ref(&junk));
    update(&view, cx, |app, cx| {
        app.screen = Screen::Review;
        cx.notify();
    });
    draw(cx);
    let bounds = |cx: &mut Window, selector| {
        cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is drawn"))
    };
    let export = bounds(cx, "export");
    let unmark = bounds(cx, "unmark-all");
    let back = bounds(cx, "back");
    let commit = bounds(cx, "commit");
    assert!(export.right() <= unmark.origin.x, "{export:?} {unmark:?}");
    assert!(unmark.right() < back.origin.x.min(commit.origin.x));
    if cfg!(windows) {
        assert!(commit.right() <= back.origin.x, "{commit:?} {back:?}");
    } else {
        assert!(back.right() <= commit.origin.x, "{back:?} {commit:?}");
    }
    // One row, along the bottom.
    assert_eq!(back.center().y, commit.center().y);
    assert_eq!(export.center().y, commit.center().y);

    // Export opens a menu of the four ways to hand the list on; a row
    // runs and closes it, removing nothing.
    click_on(cx, "export");
    assert!(cx.debug_bounds("export-menu").is_some());
    press(cx, "escape");
    assert!(cx.debug_bounds("export-menu").is_none());
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Review);
    // The keys the menu shows run their row and close it.
    click_on(cx, "export");
    press(cx, "y");
    assert!(cx.debug_bounds("export-menu").is_none());
    assert!(clipboard(cx).contains(&junk.display().to_string()));
    click_on(cx, "export");
    click_on(cx, "copy-prompt");
    assert!(cx.debug_bounds("export-menu").is_none());
    assert!(
        clipboard(cx).contains(&format!("- {}", junk.display())),
        "the prompt names the path"
    );
    assert!(junk.exists(), "nothing was removed");
}

/// While a removal runs, Stop is a button; when it ends, Done is the
/// footer's right-hand button.
#[gpui_kit::test]
fn removing_shows_stop_and_done_sits_on_the_right(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let width = cx.update(|window, _| window.viewport_size().width);
    update(&view, cx, |app, cx| {
        app.screen = Screen::Running;
        cx.notify();
    });
    draw(cx);
    let stop = cx.debug_bounds("stop-removal").expect("a Stop button");
    assert!(stop.origin.x > width / 2., "{stop:?}");
    update(&view, cx, |app, cx| {
        app.screen = Screen::Done;
        cx.notify();
    });
    draw(cx);
    let done = cx.debug_bounds("continue").expect("a Done button");
    assert!(done.origin.x > width / 2., "{done:?}");
    press(cx, "enter");
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Explore);
}

/// The chooser asks, so a stray click outside it neither answers nor
/// throws away what was typed: only Cancel or Escape close it.
#[gpui_kit::test]
fn a_click_outside_the_chooser_keeps_it_open(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, Disktree::open_volumes);
    cx.run_until_parked();
    draw(cx);
    let picker = cx.debug_bounds("source-picker").expect("the chooser");
    let outside = gpui_kit::point(picker.origin.x / 2., picker.center().y);
    cx.simulate_click(outside, gpui_kit::Modifiers::none());
    draw(cx);
    assert!(read(&view, cx, |app| app.volumes_open));
    click_on(cx, "source-cancel");
    assert!(!read(&view, cx, |app| app.volumes_open));
}

/// The source switch: SSH host shows the host field, This computer hides
/// it, and the typed directory is the list's last row, which typing
/// selects so the one Scan acts on it.
#[gpui_kit::test]
fn the_chooser_switches_source_and_scans_the_selected_row(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let selected = fixture();
    let (view, cx) =
        cx.add_window_view(|_, cx| Disktree::choose(options(), 3, None, cx));
    cx.run_until_parked();
    update(&view, cx, |app, _| {
        app.volumes = vec![Volume {
            point: selected.path().join("keep"),
            device: None,
            space: None,
        }];
        app.volumes_loading = false;
    });
    draw(cx);
    assert!(cx.debug_bounds("source-host").is_none());
    choose_ssh(cx);
    assert!(read(&view, cx, |app| app.picker_ssh));
    assert!(cx.debug_bounds("source-host").is_some());
    assert!(
        cx.debug_bounds("source-path").is_none(),
        "nothing to choose from before Connect"
    );
    let switch = cx.debug_bounds("source-switch").expect("the switch");
    cx.simulate_click(
        gpui_kit::point(
            switch.origin.x + switch.size.width / 4.,
            switch.center().y,
        ),
        gpui_kit::Modifiers::none(),
    );
    draw(cx);
    assert!(!read(&view, cx, |app| app.picker_ssh));
    assert!(cx.debug_bounds("source-host").is_none());

    assert_eq!(read(&view, cx, |app| app.volume_highlight), 0);
    let input = cx.debug_bounds("source-path").expect("the Directory row");
    cx.simulate_click(input.center(), gpui_kit::Modifiers::none());
    cx.simulate_input(selected.path().to_str().unwrap());
    draw(cx);
    assert_eq!(read(&view, cx, |app| app.volume_highlight), 1);
    click_on(cx, "source-scan");
    assert_eq!(
        read(&view, cx, |app| app.root_path.clone()),
        dunce::canonicalize(selected.path()).unwrap()
    );
    finish_scan(&view, cx);
}

/// Click the chooser's SSH host segment.
fn choose_ssh(cx: &mut Window) {
    let switch = cx.debug_bounds("source-switch").expect("the switch");
    cx.simulate_click(
        gpui_kit::point(
            switch.origin.x + switch.size.width * 3. / 4.,
            switch.center().y,
        ),
        gpui_kit::Modifiers::none(),
    );
    draw(cx);
}

/// `a` on the review screen copies a prompt for an agent naming the marked
/// path, and removes nothing.
#[gpui_kit::test]
fn the_review_screen_copies_the_list_as_an_agent_prompt(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let junk = temp.path().join("junk");
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.marks.toggle(
            disktree_core::removal::Target {
                path: junk.clone(),
                bytes: 300_000,
                is_dir: true,
                hidden: false,
            },
            app.path_style(),
        );
        app.screen = Screen::Review;
        cx.notify();
    });
    draw(cx);

    press(cx, "a");
    let copied = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("a prompt on the clipboard");
    assert!(copied.contains("free up disk space"), "{copied}");
    assert!(
        copied.contains(&format!("- {}", junk.display())),
        "{copied}"
    );
    assert!(junk.exists(), "nothing was removed");
    let notice = read(&view, cx, Disktree::notice);
    assert!(
        notice.is_some_and(|(message, _)| message.contains("copied")),
        "the copy is confirmed"
    );
}

#[gpui_kit::test]
fn remote_review_copies_host_guarded_script_and_prompt(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx, root) = remote_view_over(temp.path(), cx);
    let junk = PathStyle::Posix.join(&root, "junk");
    update(&view, cx, |app, cx| {
        app.remote = Some("dev-alias".into());
        app.remote_identity = Some(disktree_core::identity::HostIdentity {
            hostname: "actual-server".into(),
            machine_id: Some("abcdefabcdefabcdefabcdefabcdefab".into()),
        });
        app.marks.toggle(
            disktree_core::removal::Target {
                path: junk.clone(),
                bytes: 300_000,
                is_dir: true,
                hidden: false,
            },
            app.path_style(),
        );
        app.screen = Screen::Review;
        cx.notify();
    });
    draw(cx);
    press(cx, "y");
    let script = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("script on clipboard");
    assert!(script.contains("actual-server"));
    assert!(script.contains("/etc/machine-id"));
    assert!(script.contains("Wrong hostname"));
    assert!(script.contains("ssh -T"));
    assert!(script.contains("PREVIEW ONLY"));
    press(cx, "a");
    let prompt = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("prompt on clipboard");
    assert!(prompt.contains("actual-server"));
    assert!(prompt.contains("abcdefabcdefabcdefabcdefabcdefab"));
    assert!(prompt.contains("MANDATORY HOST CHECK"));
    assert!(temp.path().join("junk/blob.bin").exists());
}

#[gpui_kit::test]
fn remote_history_keeps_literal_and_nested_names_separate(
    cx: &mut TestAppContext,
) {
    use disktree_core::tree::{Draft, Tree};
    cx.update(init);
    let mut root = Draft::directory("srv");
    root.children.push(Draft::directory(r"a\b"));
    let mut a = Draft::directory("a");
    a.children.push(Draft::directory("b"));
    root.children.push(a);
    root.children.push(Draft::directory("other"));
    let root = Tree::from(root);
    let (view, cx) = cx.add_window_view(move |_, cx| {
        let mut app =
            Disktree::with_tree(PathBuf::from("/srv"), root, options(), 3, cx);
        app.remote = Some("fixture".into());
        app
    });
    update(&view, cx, |app, cx| {
        for path in [r"/srv/a\b", "/srv/a/b", "/srv/other"] {
            let crumbs = app.crumbs_for_path(Path::new(path)).unwrap();
            app.go_to(crumbs, cx);
        }
        let paths: Vec<_> = app
            .history
            .back
            .iter()
            .map(|path| path.to_str().unwrap())
            .collect();
        assert_eq!(paths, ["/srv", r"/srv/a\b", "/srv/a/b"]);
        app.go_back(cx);
        assert_eq!(app.current_path().to_str(), Some("/srv/a/b"));
        app.go_back(cx);
        assert_eq!(app.current_path().to_str(), Some(r"/srv/a\b"));
    });
    draw(cx);
}

/// A Unix host's paths are POSIX on every client. A Windows client must not
/// join them with `\`, split a name such as `logs\old` or `a:b`, or export a
/// delete script that names a different file on the host.
#[gpui_kit::test]
fn remote_paths_keep_the_hosts_separators_on_every_client(
    cx: &mut TestAppContext,
) {
    use disktree_core::tree::{Draft, Metric, NodeKind, Tree, aggregate};

    cx.update(init);
    let mut root = Draft::directory("data");
    let mut logs = Draft::directory(r"logs\old");
    logs.children
        .push(Draft::entry("a:b", NodeKind::File, 4_000));
    root.children.push(logs);
    root.children
        .push(Draft::entry("notes", NodeKind::File, 1_000));
    let mut root = Tree::from(root);
    aggregate(&mut root, Metric::Bytes);
    let root_path = PathBuf::from("/srv/data");
    let (view, cx) = cx.add_window_view(move |_, cx| {
        let mut app =
            Disktree::with_tree(root_path.clone(), root, options(), 3, cx);
        app.remote = Some("dev".into());
        app
    });
    let focus = read(&view, cx, |app| app.focus.clone());
    cx.update(|window, cx| window.focus(&focus, cx));
    draw(cx);
    update(&view, cx, |app, cx| {
        let file = Path::new(r"/srv/data/logs\old/a:b");
        let crumbs = app.crumbs_for_path(file).expect("one name, not two");
        assert_eq!(app.path_at(&crumbs).as_deref(), Some(file));
        assert!(
            app.crumbs_for_path(Path::new("/srv/data/logs/old"))
                .is_none()
        );
        app.select(Some(crumbs), cx);
        app.toggle_mark_selected(cx);
        assert!(app.marks.contains(file, app.path_style()));
        let labels: Vec<_> = app
            .breadcrumbs()
            .into_iter()
            .map(|(label, _)| label)
            .collect();
        assert_eq!(labels, ["/", "srv", "data"]);
        app.home = Some(PathBuf::from("/srv"));
        assert_eq!(app.display_path(file), r"~/data/logs\old/a:b");
        app.screen = Screen::Review;
        cx.notify();
    });
    draw(cx);
    press(cx, "y");
    let script = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("script on clipboard");
    assert!(script.contains(r"'/srv/data/logs\old/a:b'"), "{script}");
    assert!(!script.contains(r"data\logs"), "{script}");
}

/// Escape in the alert dialog cancels: the dialog closes, the review screen
/// stays, and nothing on disk changes.
#[gpui_kit::test]
fn escape_in_the_delete_dialog_cancels(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.removal_mode = RemovalMode::Permanent;
        app.marks.toggle(
            disktree_core::removal::Target {
                path: temp.path().join("junk"),
                bytes: 300_000,
                is_dir: true,
                hidden: false,
            },
            app.path_style(),
        );
        app.screen = Screen::Review;
        cx.notify();
    });
    inspect_raw(&view, cx);
    draw(cx);

    press(cx, "enter");
    assert!(read(&view, cx, |app| app.confirm_open));
    press(cx, "escape");
    assert!(!read(&view, cx, |app| app.confirm_open), "Escape cancels");
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Review);
    assert!(temp.path().join("junk").exists());
    assert_eq!(
        read(&view, cx, |app| app.marks.len()),
        1,
        "the list is kept"
    );
}

/// With a trash on the machine, the reversible path is the default and
/// commits without a dialog; the permanent one is a deliberate choice.
#[gpui_kit::test]
fn the_trash_is_the_default_when_there_is_one(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let (mode, available) = read(&view, cx, |app| {
        (app.removal_mode, app.trash_backend.is_available())
    });
    if available {
        assert_eq!(mode, RemovalMode::Trash);
    } else {
        assert_eq!(mode, RemovalMode::Permanent);
    }
}

/// `ctrl =` / `ctrl -` / `ctrl 0` change the window's rem, which every size
/// in the app is expressed in, and the mosaic's header band follows it.
#[gpui_kit::test]
fn interface_zoom_scales_the_rem_and_the_header_band(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let rem =
        |cx: &mut Window| cx.update(|window, _| window.rem_size().as_f32());
    let base = rem(cx);
    let band = |view: &Entity<Disktree>, cx: &mut Window| {
        update(view, cx, |app, _| {
            app.layout();
            app.layout_options.header
        })
    };
    let base_band = band(&view, cx);

    press(cx, "ctrl-=");
    let zoomed = rem(cx);
    assert!(zoomed > base, "{zoomed} after zooming in from {base}");
    let zoomed_band = band(&view, cx);
    assert!(
        (zoomed_band / base_band - zoomed / base).abs() < 0.01,
        "the band scales with the rem: {base_band} -> {zoomed_band}"
    );

    press(cx, "ctrl--");
    press(cx, "ctrl--");
    assert!(rem(cx) < base, "zooming out goes below the default");
    press(cx, "ctrl-0");
    assert!((rem(cx) - base).abs() < 0.01, "ctrl 0 resets");
}

/// The crumbs of the directory named `name` directly inside `parent`.
fn child_crumbs(app: &Disktree, parent: &[usize], name: &str) -> Vec<usize> {
    let node = app.node_at(parent).expect("the parent");
    let index = node
        .children()
        .iter()
        .position(|child| child.name() == name)
        .unwrap_or_else(|| panic!("no {name}"));
    let mut crumbs = parent.to_vec();
    crumbs.push(index);
    crumbs
}

/// Regression: the wheel magnified toward the deepest directory under the
/// pointer, then went into the *top-level* one containing it, so the screen
/// after the descent was never the area that was zoomed into.
#[gpui_kit::test]
fn the_wheel_goes_into_the_directory_it_zoomed_into(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    // Point at the middle of junk/deeper's contents: a directory one level
    // below a top-level one.
    let (deeper, at) = update(&view, cx, |app, _| {
        let junk = child_crumbs(app, &[], "junk");
        let deeper = child_crumbs(app, &junk, "deeper");
        let body = app.tile_body(&deeper).expect("deeper is drawn");
        let origin = app.treemap_origin.get();
        let at = Point::new(
            origin.x + px(body.x + body.w / 2.0),
            origin.y + px(body.y + body.h / 2.0),
        );
        (deeper, at)
    });

    swipe(cx, at, 10.0, 120);
    assert_eq!(
        read(&view, cx, |app| app.crumbs.clone()),
        deeper,
        "descended into the pointed-at directory, not its top-level ancestor"
    );
}

/// A tree deep enough that a long swipe has levels to run through: each
/// directory holds the next and a file beside it.
fn deep_fixture() -> tempfile::TempDir {
    let temp = removable_tempdir();
    let root = temp.path();
    let mut dir = root.join("chain");
    for level in 0..6 {
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("side.bin"), vec![b'x'; 20_000])
            .expect("write");
        dir = dir.join(format!("level{level}"));
    }
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("end.bin"), vec![b'x'; 400_000]).expect("write");
    std::fs::write(root.join("loose.bin"), vec![b'x'; 300_000]).expect("write");
    temp
}

/// One trackpad swipe of `events` events of `pixels` each, a frame apart
/// and without a pause, as macOS sends it: began, moved, ended.
fn swipe(cx: &mut Window, at: Point<Pixels>, pixels: f32, events: usize) {
    for index in 0..events {
        let touch_phase = match index {
            0 => gpui_kit::TouchPhase::Started,
            _ if index + 1 == events => gpui_kit::TouchPhase::Ended,
            _ => gpui_kit::TouchPhase::Moved,
        };
        cx.simulate_event(gpui_kit::ScrollWheelEvent {
            position: at,
            delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(
                px(0.0),
                px(pixels),
            )),
            touch_phase,
            ..Default::default()
        });
        draw(cx);
    }
}

/// The centre of the drawn tile for `name` under the root, in the window.
fn centre_of(
    view: &Entity<Disktree>,
    cx: &mut Window,
    name: &str,
) -> Point<Pixels> {
    update(view, cx, |app, _| {
        let crumbs = child_crumbs(app, &[], name);
        let rect = app.tile_body(&crumbs).expect("drawn");
        let origin = app.treemap_origin.get();
        Point::new(
            origin.x + px(rect.x + rect.w / 2.0),
            origin.y + px(rect.y + rect.h / 2.0),
        )
    })
}

/// The rule a fixed step per event broke: one swipe, however long and
/// however many events carry it, changes the level at most once. Momentum
/// keeps streaming after the fingers lift, so the rest of it is ignored.
#[gpui_kit::test]
fn one_swipe_opens_one_level(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = deep_fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let at = centre_of(&view, cx, "chain");
    // 2,400 px: ten doublings, far past any ceiling, in 240 events.
    let mut levels = vec![read(&view, cx, |app| app.crumbs.clone())];
    for _ in 0..240 {
        swipe_step(cx, at, 10.0, gpui_kit::TouchPhase::Moved);
        let crumbs = read(&view, cx, |app| app.crumbs.clone());
        if levels.last() != Some(&crumbs) {
            levels.push(crumbs);
        }
    }
    assert_eq!(levels.len(), 2, "one level change: {levels:?}");
    assert!(
        (read(&view, cx, |app| app.view.scale) - 1.0).abs() < 1e-3,
        "the new level lands unmagnified, and the rest of the swipe is \
         ignored"
    );

    // After a pause, the next swipe opens the next level.
    cx.executor().advance_clock(crate::wheel::GESTURE_GAP);
    swipe(cx, at, 10.0, 240);
    let crumbs = read(&view, cx, |app| app.crumbs.clone());
    assert!(
        crumbs.len() > levels[1].len() && crumbs.starts_with(&levels[1]),
        "{crumbs:?} under {:?}",
        levels[1]
    );
}

fn swipe_step(
    cx: &mut Window,
    at: Point<Pixels>,
    pixels: f32,
    touch_phase: gpui_kit::TouchPhase,
) {
    cx.simulate_event(gpui_kit::ScrollWheelEvent {
        position: at,
        delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(
            px(0.0),
            px(pixels),
        )),
        touch_phase,
        ..Default::default()
    });
    draw(cx);
}

/// Zooming out at 1× goes up one level per swipe, never to the root.
#[gpui_kit::test]
fn one_swipe_out_goes_up_one_level(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = deep_fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let deep = update(&view, cx, |app, cx| {
        let crumbs = app
            .crumbs_for_path(&temp.path().join("chain/level0/level1/level2"))
            .expect("in the tree");
        app.go_to(crumbs.clone(), cx);
        crumbs
    });
    draw(cx);
    let at = centre_of_view(&view, cx);
    swipe(cx, at, -10.0, 240);
    assert_eq!(
        read(&view, cx, |app| app.crumbs.clone()),
        deep[..deep.len() - 1].to_vec()
    );
}

fn centre_of_view(view: &Entity<Disktree>, cx: &Window) -> Point<Pixels> {
    read(view, cx, |app| {
        let origin = app.treemap_origin.get();
        let size = app.treemap_size.get();
        Point::new(origin.x + size.width / 2.0, origin.y + size.height / 2.0)
    })
}

/// The push shows before it crosses: a bar and a status line naming the
/// directory, which a pause takes away again.
#[gpui_kit::test]
fn a_push_names_what_it_opens_and_a_pause_clears_it(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = deep_fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let at = centre_of(&view, cx, "chain");
    // Up to the ceiling and a little past it, but short of a crossing.
    let mut shown = None;
    for _ in 0..200 {
        swipe_step(cx, at, 2.0, gpui_kit::TouchPhase::Moved);
        shown = read(&view, cx, Disktree::push_hint);
        if shown.is_some() {
            break;
        }
    }
    let hint = shown.expect("a push begins at the ceiling");
    assert!(hint.starts_with("scroll to open "), "{hint}");
    assert!(
        read(&view, cx, |app| app.crumbs.is_empty()),
        "not crossed yet"
    );
    assert!(cx.debug_bounds("push-hint").is_some());

    cx.executor().advance_clock(crate::wheel::GESTURE_GAP);
    cx.run_until_parked();
    draw(cx);
    assert_eq!(read(&view, cx, Disktree::push_hint), None);
    assert!(cx.debug_bounds("push-hint").is_none());
}

/// A push counts only toward the directory it began on: moving the pointer
/// to another directory mid-push starts the bar again rather than opening
/// the new one with the old one's progress.
#[gpui_kit::test]
fn a_push_starts_over_on_another_directory(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    update(&view, cx, |app, cx| {
        let centre = |app: &mut Disktree, name: &str| {
            let crumbs = child_crumbs(app, &[], name);
            let body = app.tile_body(&crumbs).expect("drawn");
            (body.x + body.w / 2.0, body.y + body.h / 2.0)
        };
        let junk = centre(app, "junk");
        let keep = centre(app, ".cache");
        let phase = crate::wheel::Phase::Moved;
        let mut progress = 0.0;
        for _ in 0..200 {
            let at = app.view.project(disktree_core::treemap::Rect::new(
                junk.0, junk.1, 0.0, 0.0,
            ));
            app.wheel_zoom(at.x, at.y, 0.02, phase, cx);
            if let Some(cue) = app.push_cue() {
                progress = cue.progress;
                if progress > 0.5 {
                    break;
                }
            }
        }
        assert!(progress > 0.5, "the push on junk got going: {progress}");
        let at = app.view.project(disktree_core::treemap::Rect::new(
            keep.0, keep.1, 0.0, 0.0,
        ));
        app.wheel_zoom(at.x, at.y, 0.001, phase, cx);
        let after = app.push_cue().map_or(0.0, |cue| cue.progress);
        assert!(after < progress, "{after} carried over from {progress}");
        assert!(app.crumbs.is_empty());
    });
}

/// Over a file straight under the root there is nothing to zoom into, so
/// the wheel no longer magnifies the mosaic like a page.
#[gpui_kit::test]
fn the_wheel_never_magnifies_what_cannot_open(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = deep_fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let at = centre_of(&view, cx, "loose.bin");
    swipe(cx, at, 10.0, 240);
    assert!((read(&view, cx, |app| app.view.scale) - 1.0).abs() < 1e-3);
    assert!(read(&view, cx, |app| app.crumbs.is_empty()));
}

/// Zoomed in, a drag pans the view and opens nothing; a press on the
/// selection that does not move still opens it, on release.
#[gpui_kit::test]
fn a_drag_pans_a_zoomed_view(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = deep_fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let chain = update(&view, cx, |app, cx| {
        let chain = child_crumbs(app, &[], "chain");
        app.select(Some(chain.clone()), cx);
        let size = app.treemap_size.get();
        app.zoom_at(
            size.width.as_f32() / 2.0,
            size.height.as_f32() / 2.0,
            2.0,
            cx,
        );
        chain
    });
    draw(cx);
    let at = update(&view, cx, |app, _| {
        let body = app.tile_body(&chain).expect("drawn");
        let rect = app.view.project(body);
        let origin = app.treemap_origin.get();
        let size = app.treemap_size.get();
        // Somewhere on chain that is on screen.
        let x = (rect.x + rect.w / 2.0).clamp(10.0, size.width.as_f32() - 10.0);
        let y =
            (rect.y + rect.h / 2.0).clamp(10.0, size.height.as_f32() - 10.0);
        Point::new(origin.x + px(x), origin.y + px(y))
    });
    let before = read(&view, cx, |app| app.view);

    cx.simulate_mouse_down(
        at,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    let to = Point::new(at.x + px(60.), at.y + px(40.));
    cx.simulate_mouse_move(
        to,
        Some(gpui_kit::MouseButton::Left),
        gpui_kit::Modifiers::none(),
    );
    assert!(read(&view, cx, Disktree::dragging));
    cx.simulate_mouse_up(
        to,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    draw(cx);
    let after = read(&view, cx, |app| app.view);
    assert!((after.scale - before.scale).abs() < f32::EPSILON);
    assert!(
        after.origin_x < before.origin_x || after.origin_y < before.origin_y,
        "{before:?} -> {after:?}"
    );
    assert!(
        read(&view, cx, |app| app.crumbs.is_empty()),
        "nothing opened"
    );
    assert!(!read(&view, cx, Disktree::dragging));

    // The selection, pressed and released in place: it opens.
    let at = update(&view, cx, |app, _| {
        let selected = app.selected.clone().expect("a selection");
        let tile = app.tile_rect(&selected).expect("drawn");
        let rect = app.view.project(tile);
        let origin = app.treemap_origin.get();
        let size = app.treemap_size.get();
        let x = (rect.x + rect.w / 2.0).clamp(10.0, size.width.as_f32() - 10.0);
        let y =
            (rect.y + rect.h / 2.0).clamp(10.0, size.height.as_f32() - 10.0);
        Point::new(origin.x + px(x), origin.y + px(y))
    });
    cx.simulate_mouse_down(
        at,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    assert!(
        read(&view, cx, |app| app.crumbs.is_empty()),
        "a zoomed press waits to see if it is a drag"
    );
    cx.simulate_mouse_up(
        at,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    draw(cx);
    assert!(!read(&view, cx, |app| app.crumbs.is_empty()), "opened");
}

/// Regression, keyboard side: Enter on a deep selection enters that
/// directory, and on a file enters the directory holding it.
#[gpui_kit::test]
fn enter_opens_the_selected_directory_at_any_depth(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let deeper = update(&view, cx, |app, cx| {
        let junk = child_crumbs(app, &[], "junk");
        let deeper = child_crumbs(app, &junk, "deeper");
        app.select(Some(deeper.clone()), cx);
        app.descend(cx);
        deeper
    });
    assert_eq!(read(&view, cx, |app| app.crumbs.clone()), deeper);

    press(cx, "escape");
    press(cx, "escape");
    press(cx, "escape");
    let junk = update(&view, cx, |app, cx| {
        app.go_to(Vec::new(), cx);
        let junk = child_crumbs(app, &[], "junk");
        let blob = child_crumbs(app, &junk, "blob.bin");
        app.select(Some(blob), cx);
        app.descend(cx);
        junk
    });
    assert_eq!(
        read(&view, cx, |app| app.crumbs.clone()),
        junk,
        "a file opens its directory"
    );
}

/// The mark key acts on what the pointer is over when the pointer moved
/// last, and on the keyboard selection after an arrow.
#[gpui_kit::test]
fn the_mark_key_follows_the_pointer_until_the_keyboard_moves(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    // Point at junk's name band, which belongs to junk itself (its body
    // belongs to its children). junk is not the default selection, .cache.
    let (keep, origin, centre) = update(&view, cx, |app, _| {
        let keep = child_crumbs(app, &[], "junk");
        let body = app
            .layout()
            .and_then(|tiles| {
                tiles.iter().find(|tile| tile.crumbs() == keep.as_slice())
            })
            .and_then(|tile| tile.header)
            .expect("junk is drawn with a band");
        (
            keep,
            app.treemap_origin.get(),
            (body.x + body.w / 2.0, body.y + body.h / 2.0),
        )
    });
    assert_ne!(
        read(&view, cx, |app| app.selected.clone()),
        Some(keep.clone())
    );
    cx.simulate_mouse_move(
        Point::new(origin.x + px(centre.0), origin.y + px(centre.1)),
        None,
        gpui_kit::Modifiers::default(),
    );
    draw(cx);

    press(cx, "space");
    let marked = read(&view, cx, |app| app.marks.items().to_vec());
    assert_eq!(marked.len(), 1);
    assert!(
        marked[0].path.ends_with("junk"),
        "marked what the pointer is on: {:?}",
        marked[0].path
    );
    assert_eq!(read(&view, cx, |app| app.selected.clone()), Some(keep));

    // An arrow hands control back to the keyboard selection.
    press(cx, "right");
    assert!(!read(&view, cx, |app| app.pointer_active));
}

/// Regression: after descending, tiles resolved against the scanned root
/// instead of the directory drawn, so labels, hover and marks named strangers.
#[gpui_kit::test]
fn after_descending_every_tile_is_inside_the_directory_drawn(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let junk = update(&view, cx, |app, cx| {
        let junk = child_crumbs(app, &[], "junk");
        app.select(Some(junk.clone()), cx);
        app.descend(cx);
        junk
    });
    assert_eq!(read(&view, cx, |app| app.crumbs.clone()), junk);
    draw(cx);

    let (paths, labels) = update(&view, cx, |app, _| {
        // The frame once the move has landed. Mid-move the level left is
        // still drawn, sliding out around junk as it grows.
        app.transition = None;
        let tiles = app.layout().map_or_default(<[Tile]>::to_vec);
        let paths: Vec<_> = tiles
            .iter()
            .filter_map(|tile| app.path_at(tile.crumbs()))
            .collect();
        let labels: Vec<String> = app
            .prepare()
            .labels
            .into_iter()
            .map(|label| label.text)
            .collect();
        (paths, labels)
    });
    assert!(!paths.is_empty());
    let junk_path = temp.path().join("junk");
    for path in &paths {
        assert!(path.starts_with(&junk_path), "{path:?} is outside junk");
    }
    for label in &labels {
        assert!(
            ["blob.bin", "deeper", "more.bin"].contains(&label.as_str())
                || label.starts_with('+'),
            "label {label} does not belong to junk"
        );
    }

    // Space on the selection marks something inside junk, never elsewhere.
    update(&view, cx, |app, cx| {
        let blob = child_crumbs(app, &junk, "blob.bin");
        app.select(Some(blob), cx);
    });
    press(cx, "space");
    let marked = read(&view, cx, |app| app.marks.items().to_vec());
    assert_eq!(marked.len(), 1);
    assert_eq!(marked[0].path, junk_path.join("blob.bin"));
    assert_eq!(marked[0].bytes, 200_000);

    // And the mark is drawn on the right tile: its crumbs resolve here.
    let hatched = update(&view, cx, |app, _| {
        app.prepare()
            .tiles
            .iter()
            .filter(|tile| tile.marked)
            .count()
    });
    assert_eq!(hatched, 1, "exactly the marked tile is hatched");
}

/// Drive the scan the view started until its outcome has been applied.
///
/// The scan is what is waited on, not the tree: widening keeps the old tree
/// on screen while the wider root is read, so a tree being there does not
/// mean the requested scan has completed.
fn finish_scan(view: &Entity<Disktree>, cx: &mut Window) {
    // Without a scan in flight the poller reports "stopped" at once, and the
    // wait would pass without having waited for anything.
    assert!(
        read(view, cx, |app| app.scan.is_some()),
        "no scan to finish"
    );
    let epoch = read(view, cx, |app| app.scan_epoch);
    for _ in 0..600 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        let running = update(view, cx, |app, cx| app.poll_scan_once(epoch, cx));
        if !running {
            let (error, tree) = read(view, cx, |app| {
                (app.scan_error.clone(), app.tree().is_some())
            });
            assert_eq!(error, None, "the scan failed");
            assert!(tree, "the scan landed without a tree");
            return;
        }
    }
    panic!("the scan never landed");
}

#[gpui_kit::test]
fn dragging_the_panel_edge_resizes_it_within_its_limits(
    cx: &mut TestAppContext,
) {
    use crate::state::{PANEL_MAX_REMS, PANEL_MIN_REMS, panel_width};
    use gpui_kit::{Modifiers, MouseButton};

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1400.), px(900.)));
    draw(cx);
    let handle = cx.debug_bounds("panel-handle").expect("the panel is shown");
    let start = handle.center();
    let before = read(&view, cx, |app| app.panel_rems);

    // A drag starts on the first move and reports moves after it, as a real
    // pointer does in many small steps.
    let drag = |cx: &mut Window, from: Point<Pixels>, to: Point<Pixels>| {
        cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        for step in 1..=4 {
            let t = step as f32 / 4.0;
            let at = Point::new(from.x + (to.x - from.x) * t, to.y);
            cx.simulate_mouse_move(
                at,
                Some(MouseButton::Left),
                Modifiers::none(),
            );
        }
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        draw(cx);
    };

    // Wider: drag the edge 160 px to the left.
    let wider = Point::new(start.x - px(160.), start.y);
    drag(cx, start, wider);
    let after = read(&view, cx, |app| app.panel_rems);
    assert!(
        (after - before - 10.0).abs() < 0.5,
        "160 px is 10 rem: {before} -> {after}"
    );

    // The limits, for any edge position: a minimum, a maximum, and never
    // so wide that the mosaic gets less room than the panel's own minimum.
    assert!((panel_width(1390., 1400., 16.) - PANEL_MIN_REMS).abs() < 1e-3);
    assert!((panel_width(0., 3000., 16.) - PANEL_MAX_REMS).abs() < 1e-3);
    let squeezed = panel_width(0., 800., 16.);
    assert!((squeezed - (800. / 16. - PANEL_MIN_REMS)).abs() < 1e-3);
    assert!((panel_width(0., 300., 16.) - PANEL_MIN_REMS).abs() < 1e-3);
}

#[gpui_kit::test]
fn widening_reuses_the_tree_it_has_and_reads_only_the_rest(
    cx: &mut TestAppContext,
) {
    use crate::state::Crumb;

    cx.update(init);
    let temp = fixture();
    let inner = temp.path().join("junk");
    let (view, cx) = view_over(&inner, cx);
    update(&view, cx, |app, _| {
        app.disk_root = Some(temp.path().to_path_buf());
        // Stale on purpose: the wider root, a folder, must reset it.
        app.file_table = true;
    });
    let before = read(&view, cx, |app| app.tree().map(|tree| tree.files));

    // The trail runs from the top of the filesystem — "/", or a drive such
    // as "C:\" — and the scanned root sits under its parents.
    let trail = read(&view, cx, Disktree::breadcrumbs);
    let top = temp.path().ancestors().last().expect("a top");
    assert_eq!(trail[0].0, top.display().to_string());
    assert!(
        trail.contains(&(
            temp.path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            Crumb::Above(temp.path().to_path_buf())
        ))
    );

    // Written after the first scan: a memoized subtree cannot see it.
    std::fs::write(inner.join("late.bin"), vec![0_u8; 4096]).expect("write");

    press(cx, "g");
    // The old tree stays on screen while the wider one is read.
    assert!(read(&view, cx, |app| app.tree().is_some()));
    finish_scan(&view, cx);
    assert_eq!(read(&view, cx, |app| app.root_path.clone()), temp.path());
    assert!(
        !read(&view, cx, |app| app.file_table),
        "the offer follows the root it widened to"
    );
    let (reused, rest, selected) = read(&view, cx, |app| {
        let tree = app.tree().expect("the wider tree");
        let junk = tree.child_named("junk").map(|node| node.files);
        let selected = app
            .selected
            .as_deref()
            .and_then(|crumbs| app.node_at(crumbs))
            .map(|node| node.name().to_string());
        (junk, tree.child_named("keep").is_some(), selected)
    });
    assert_eq!(reused, before, "junk was reused, not walked again");
    assert!(rest, "what is outside it was walked");
    assert_eq!(selected.as_deref(), Some("junk"), "where you came from");
}

#[gpui_kit::test]
fn enter_before_the_search_lands_applies_it_when_it_does(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    press(cx, "/");
    cx.simulate_input("blob");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    draw(cx);
    let (applied, count, open) = read(&view, cx, |app| {
        (
            app.filter_applied,
            app.matches.as_deref().map(|matches| matches.count),
            app.find_open,
        )
    });
    assert!(applied, "Enter was not lost to a search in flight");
    assert_eq!(count, Some(2));
    assert!(!open);
}

#[gpui_kit::test]
fn a_crumb_lists_its_siblings_and_jumps_sideways(cx: &mut TestAppContext) {
    use gpui_kit::{Modifiers, MouseButton};

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1400.), px(900.)));
    draw(cx);
    // Into junk, so the trail ends in a crumb that has siblings.
    let junk = read(&view, cx, |app| {
        app.tree()
            .and_then(|tree| {
                tree.children().iter().position(|c| c.name() == "junk")
            })
            .expect("junk")
    });
    update(&view, cx, |app, cx| app.go_to(vec![junk], cx));
    draw(cx);

    let last = read(&view, cx, |app| app.breadcrumbs().len() - 1);
    let chevron = cx
        .debug_bounds(Box::leak(format!("crumb-{last}-menu").into_boxed_str()))
        .expect("the current crumb has a menu");
    cx.simulate_click(chevron.center(), Modifiers::none());
    draw(cx);
    assert!(
        cx.debug_bounds("sibling-menu").is_some(),
        "the menu is drawn"
    );
    let (names, highlighted) = read(&view, cx, |app| {
        let menu = app.crumb_menu.clone().expect("open");
        let (rows, _) = app.siblings(&menu.parent);
        let names: Vec<String> =
            rows.iter().map(|row| row.name.clone()).collect();
        let highlighted = names_at(&names, menu.highlighted);
        (names, highlighted)
    });
    assert!(
        names.contains(&".cache".to_string())
            && names.contains(&"keep".to_string())
    );
    assert_eq!(highlighted, "junk", "it opens on where you are");

    // Walk to .cache by name, not by rank: it and junk are close in size.
    let target = names
        .iter()
        .position(|name| name == ".cache")
        .expect("listed");
    let here = names
        .iter()
        .position(|name| name == "junk")
        .expect("listed");
    let key = if target < here { "up" } else { "down" };
    for _ in 0..target.abs_diff(here) {
        press(cx, key);
    }
    press(cx, "enter");
    let (crumbs, open) = read(&view, cx, |app| {
        (app.crumbs.clone(), app.crumb_menu.is_some())
    });
    let cache = read(&view, cx, |app| {
        app.tree()
            .and_then(|tree| {
                tree.children().iter().position(|c| c.name() == ".cache")
            })
            .expect(".cache")
    });
    assert_eq!(crumbs, vec![cache], "went sideways into .cache");
    assert!(!open);

    // A click outside closes it.
    let chevron = cx
        .debug_bounds(Box::leak(format!("crumb-{last}-menu").into_boxed_str()))
        .expect("menu chevron");
    cx.simulate_click(chevron.center(), Modifiers::none());
    draw(cx);
    assert!(read(&view, cx, |app| app.crumb_menu.is_some()));
    cx.simulate_mouse_down(
        gpui_kit::point(px(700.), px(600.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        gpui_kit::point(px(700.), px(600.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    draw(cx);
    assert!(read(&view, cx, |app| app.crumb_menu.is_none()));
}

fn names_at(names: &[String], index: usize) -> String {
    names.get(index).cloned().unwrap_or_default()
}

#[gpui_kit::test]
fn marking_a_directory_marks_everything_inside_it(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let crumbs = |view: &Entity<Disktree>, cx: &mut Window, rel: &str| {
        let path = temp.path().join(rel);
        read(view, cx, |app| app.crumbs_for_path(&path)).expect(rel)
    };
    let junk = crumbs(&view, cx, "junk");
    let deeper = crumbs(&view, cx, "junk/deeper");

    // Marked inside first, then the directory around it: one mark remains,
    // and it covers the inner one.
    update(&view, cx, |app, cx| app.toggle_mark(&deeper, cx));
    update(&view, cx, |app, cx| app.toggle_mark(&junk, cx));
    let marks = read(&view, cx, |app| {
        app.marks
            .items()
            .iter()
            .map(|item| item.path.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(
        marks,
        vec![temp.path().join("junk")],
        "the inner mark is absorbed"
    );

    // Every tile inside it is drawn marked: the ones below the mark are
    // "covered", which paints the same fill and label.
    let mosaic = update(&view, cx, |app, _| app.prepare());
    let (inside, covered) = update(&view, cx, |app, _| {
        let tiles = app.layout().map_or_default(<[Tile]>::to_vec);
        let inside: Vec<bool> = tiles
            .iter()
            .zip(&mosaic.tiles)
            .filter(|(tile, _)| {
                tile.crumbs().starts_with(&junk) && tile.crumbs() != junk
            })
            .map(|(_, deco)| deco.covered)
            .collect();
        (inside.len(), inside.iter().all(|covered| *covered))
    });
    assert!(inside >= 2, "blob.bin and deeper are drawn inside junk");
    assert!(covered, "every tile inside junk goes with it");

    // The mark is not said by colour alone (WCAG 1.4.1): its name, and every
    // name inside it, is struck through. The name itself is left whole, so
    // a narrow tile still shows it rather than a repeated word.
    let label = mosaic
        .labels
        .iter()
        .find(|label| label.text == "junk")
        .expect("junk is large enough to be labelled, under its own name");
    assert!(label.marked, "a marked name is struck through");
    assert!(label.decoration.marked, "the label paints its tile's state");
    let covered: Vec<_> = mosaic
        .labels
        .iter()
        .filter(|label| label.decoration.covered)
        .collect();
    assert!(!covered.is_empty(), "something inside junk is labelled");
    assert!(
        covered.iter().all(|label| label.marked),
        "what goes with a mark is struck through as going"
    );
    assert!(
        covered.iter().all(|label| matches!(
            &*label.text,
            "blob.bin" | "deeper" | "more.bin"
        )),
        "covered names carry no prefix: {:?}",
        covered.iter().map(|label| &label.text).collect::<Vec<_>>()
    );
    assert!(
        mosaic
            .labels
            .iter()
            .filter(
                |label| !label.decoration.marked && !label.decoration.covered
            )
            .all(|label| !label.marked),
        "nothing else is struck"
    );
    // Gone inside the mark, the trail still shows it: the crumbs for junk
    // and anything in it are struck, the rest are not.
    let keep = crumbs(&view, cx, "keep");
    read(&view, cx, |app| {
        assert!(app.goes_with_a_mark(&junk));
        assert!(app.goes_with_a_mark(&deeper));
        assert!(!app.goes_with_a_mark(&keep));
        assert!(!app.goes_with_a_mark(&[]), "the scanned root");
    });

    // Marking something inside it is refused, and says why.
    update(&view, cx, |app, cx| app.toggle_mark(&deeper, cx));
    let (count, notice) = read(&view, cx, |app| {
        (app.marks.len(), app.notice().map(|(text, _)| text))
    });
    assert_eq!(count, 1);
    assert!(notice.is_some_and(|text| text.contains("goes with the marked")));

    // Unmarking the directory unmarks everything.
    update(&view, cx, |app, cx| app.toggle_mark(&junk, cx));
    assert!(read(&view, cx, |app| app.marks.is_empty()));
}

/// `<` and `>` retrace the directories visited, are disabled when there is
/// nowhere to go, and a fresh move ends what was ahead.
#[gpui_kit::test]
fn back_and_forward_retrace_where_you_have_been(cx: &mut TestAppContext) {
    use gpui_kit::Modifiers;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1400.), px(900.)));
    draw(cx);
    let can = |view: &Entity<Disktree>, cx: &Window| {
        read(view, cx, |app| (app.can_go_back(), app.can_go_forward()))
    };
    assert_eq!(can(&view, cx), (false, false), "nowhere to go yet");

    let (junk, deeper, keep) = update(&view, cx, |app, cx| {
        let junk = child_crumbs(app, &[], "junk");
        let deeper = child_crumbs(app, &junk, "deeper");
        let keep = child_crumbs(app, &[], "keep");
        app.select(Some(deeper.clone()), cx);
        app.descend(cx);
        (junk, deeper, keep)
    });
    draw(cx);
    assert_eq!(can(&view, cx), (true, false));

    // Hovering `<` shows the card for where it goes, as hovering a tile
    // does: here, the scanned root. It hangs below the button, never on it.
    let back = cx
        .debug_bounds("history-back")
        .expect("the button is drawn");
    cx.simulate_mouse_move(back.center(), None, Modifiers::none());
    draw(cx);
    let card = cx.debug_bounds("history-tip").expect("the card is shown");
    assert!(card.top() >= back.bottom(), "{card:?} covers {back:?}");
    assert_eq!(
        read(&view, cx, |app| app.history_target(true)),
        Some((0, Vec::new()))
    );

    let click = |cx: &mut Window, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).expect("the button is drawn");
        cx.simulate_click(bounds.center(), Modifiers::none());
        draw(cx);
    };
    click(cx, "history-back");
    assert_eq!(
        read(&view, cx, |app| app.crumbs.clone()),
        Vec::<usize>::new()
    );
    assert_eq!(can(&view, cx), (false, true), "back at the start");

    click(cx, "history-forward");
    assert_eq!(read(&view, cx, |app| app.crumbs.clone()), deeper);
    assert_eq!(can(&view, cx), (true, false));

    // Up a level is a move of its own, and the keys retrace it too.
    press(cx, "backspace");
    assert_eq!(read(&view, cx, |app| app.crumbs.clone()), junk);
    press(cx, "alt-left");
    assert_eq!(read(&view, cx, |app| app.crumbs.clone()), deeper);
    press(cx, "alt-left");
    assert_eq!(
        read(&view, cx, |app| app.crumbs.clone()),
        Vec::<usize>::new()
    );
    press(cx, "alt-right");
    assert_eq!(read(&view, cx, |app| app.crumbs.clone()), deeper);

    // Going somewhere new from the middle of the history drops what was
    // ahead of it, as in a browser.
    press(cx, "alt-left");
    update(&view, cx, |app, cx| app.go_to(keep, cx));
    draw(cx);
    assert_eq!(can(&view, cx), (true, false), "the forward trail is gone");
    press(cx, "alt-left");
    assert_eq!(
        read(&view, cx, |app| app.crumbs.clone()),
        Vec::<usize>::new()
    );
}

/// Regression: children are ordered by the metric, so switching between
/// Size and Files reorders them. The directory on screen and the selection
/// are found again by path, rather than following their old positions into
/// a sibling.
#[gpui_kit::test]
fn switching_the_metric_keeps_the_directory_and_the_selection(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = removable_tempdir();
    let root = temp.path();
    // Largest by size, but fewest files: the two swap places.
    std::fs::create_dir_all(root.join("big")).expect("mkdir");
    std::fs::write(root.join("big/one.bin"), vec![b'x'; 500_000])
        .expect("write");
    std::fs::write(root.join("big/two.bin"), vec![b'x'; 1_000]).expect("write");
    for index in 0..5 {
        let file = root.join(format!("many/{index}.txt"));
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(&file, b"x").expect("write");
    }
    let (view, cx) = view_over(root, cx);
    draw(cx);

    update(&view, cx, |app, cx| {
        let big = child_crumbs(app, &[], "big");
        assert_eq!(big, vec![0], "largest first by size");
        app.go_to(big.clone(), cx);
        let one = child_crumbs(app, &big, "one.bin");
        app.select(Some(one), cx);
    });
    draw(cx);

    update(&view, cx, |app, cx| app.set_mode(1, cx));
    draw(cx);
    let (here, selected) = read(&view, cx, |app| {
        (
            app.current_path(),
            app.selected
                .as_deref()
                .and_then(|crumbs| app.path_at(crumbs)),
        )
    });
    assert_eq!(here, root.join("big"));
    assert_eq!(selected, Some(root.join("big/one.bin")));

    update(&view, cx, |app, cx| app.set_mode(0, cx));
    draw(cx);
    assert_eq!(read(&view, cx, Disktree::current_path), root.join("big"));
}

/// The size/files toggle reorders the window's tree where it lies rather
/// than copying it, yet still hands out a new tree; a tree another task is
/// reading is copied and left in its old order.
#[gpui_kit::test]
fn toggling_the_metric_reorders_without_copying_the_tree(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = removable_tempdir();
    let root = temp.path();
    std::fs::create_dir_all(root.join("big")).expect("mkdir");
    std::fs::write(root.join("big/one.bin"), vec![b'x'; 500_000])
        .expect("write");
    for index in 0..5 {
        let file = root.join(format!("many/{index}.txt"));
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(&file, b"x").expect("write");
    }
    let (view, cx) = view_over(root, cx);
    draw(cx);
    let first = |app: &Disktree| {
        app.tree
            .as_ref()
            .expect("tree")
            .root()
            .children()
            .at(0)
            .name()
            .to_string()
    };

    let (tree, children) = read(&view, cx, |app| {
        let tree = app.tree.as_ref().expect("tree");
        // Where the tree's directories live: an in-place reorder keeps it.
        (std::sync::Arc::as_ptr(tree), tree.storage_ptr())
    });
    assert_eq!(read(&view, cx, first), "big");
    update(&view, cx, Disktree::toggle_metric);
    draw(cx);
    assert_eq!(read(&view, cx, first), "many", "most files first");
    let (after, children_after) = read(&view, cx, |app| {
        let tree = app.tree.as_ref().expect("tree");
        // Where the tree's directories live: an in-place reorder keeps it.
        (std::sync::Arc::as_ptr(tree), tree.storage_ptr())
    });
    assert_eq!(children_after, children, "the nodes were not copied");
    assert_ne!(after, tree, "but the tree is a new one");

    let held = read(&view, cx, |app| app.tree.clone().expect("tree"));
    update(&view, cx, Disktree::toggle_metric);
    draw(cx);
    assert_eq!(read(&view, cx, first), "big");
    assert_eq!(
        held.root().children().at(0).name(),
        "many",
        "a reader keeps its order"
    );
}

/// Escape stops a first scan. What the walk found so far is not shown as a
/// tree, a late result is ignored, and `r` starts over.
#[gpui_kit::test]
fn escape_cancels_the_first_scan_and_r_starts_it_again(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let root = temp.path().to_path_buf();
    let (view, cx) =
        cx.add_window_view(move |_, cx| Disktree::new(root, options(), 3, cx));
    let focus = view.read_with(cx, |app, _| app.focus.clone());
    cx.update(|window, cx| window.focus(&focus, cx));
    draw(cx);
    let epoch = read(&view, cx, |app| app.scan_epoch);

    press(cx, "escape");
    let (scanning, cancelled) = read(&view, cx, |app| {
        (app.scan.is_some(), app.progress.cancelled)
    });
    assert!(!scanning, "the walk was dropped");
    assert!(cancelled, "the panel can say it stopped");
    std::thread::sleep(std::time::Duration::from_millis(50));
    let polling = update(&view, cx, |app, cx| app.poll_scan_once(epoch, cx));
    assert!(!polling, "the old poller stops");
    assert!(read(&view, cx, |app| app.tree().is_none()));
    draw(cx);

    press(cx, "r");
    finish_scan(&view, cx);
    assert!(read(&view, cx, |app| app.tree().is_some()));
}

/// Escape stops a widening scan and keeps the tree it started from.
#[gpui_kit::test]
fn escape_cancels_widening_and_keeps_the_tree_on_screen(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let inner = temp.path().join("junk");
    let (view, cx) = view_over(&inner, cx);
    update(&view, cx, |app, _| {
        app.disk_root = Some(temp.path().to_path_buf());
    });
    let before = read(&view, cx, |app| app.tree().map(|tree| tree.files));

    press(cx, "g");
    assert!(read(&view, cx, |app| app.scan.is_some()));
    press(cx, "escape");
    let (scanning, root, scan_root, files) = read(&view, cx, |app| {
        (
            app.scan.is_some(),
            app.root_path.clone(),
            app.scan_root.clone(),
            app.tree().map(|tree| tree.files),
        )
    });
    assert!(!scanning);
    assert_eq!(root, inner);
    assert_eq!(scan_root, inner, "the trail stops showing a widening");
    assert_eq!(files, before, "the tree on screen is unchanged");
}

/// The mouse's back and forward buttons retrace the same history as
/// alt-arrows and the header buttons, and only on the explore screen.
#[gpui_kit::test]
fn mouse_side_buttons_go_back_and_forward(cx: &mut TestAppContext) {
    use gpui_kit::{Modifiers, MouseButton, NavigationDirection};

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1400.), px(900.)));
    draw(cx);

    let (junk, deeper) = update(&view, cx, |app, cx| {
        let junk = child_crumbs(app, &[], "junk");
        let deeper = child_crumbs(app, &junk, "deeper");
        app.select(Some(junk.clone()), cx);
        app.descend(cx);
        app.select(Some(deeper.clone()), cx);
        app.descend(cx);
        (junk, deeper)
    });
    draw(cx);
    assert_eq!(read(&view, cx, |app| app.crumbs.clone()), deeper);

    // Over the mosaic, buttons 8 and 9 step the history, as alt-arrows do.
    let mosaic = cx.debug_bounds("treemap").expect("the mosaic is drawn");
    let at = mosaic.center();
    let press_button = |cx: &mut Window, button: MouseButton| {
        cx.simulate_mouse_move(at, None, Modifiers::none());
        cx.simulate_mouse_down(at, button, Modifiers::none());
        cx.simulate_mouse_up(at, button, Modifiers::none());
        draw(cx);
    };
    press_button(cx, MouseButton::Navigate(NavigationDirection::Back));
    assert_eq!(read(&view, cx, |app| app.crumbs.clone()), junk);
    press_button(cx, MouseButton::Navigate(NavigationDirection::Forward));
    assert_eq!(read(&view, cx, |app| app.crumbs.clone()), deeper);

    // On the review screen the same press changes nothing: the marked list
    // is not somewhere the history can take you back to.
    update(&view, cx, |app, cx| app.toggle_mark(&junk, cx));
    press(cx, "c");
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Review);
    press_button(cx, MouseButton::Navigate(NavigationDirection::Back));
    assert_eq!(read(&view, cx, |app| app.crumbs.clone()), deeper);
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Review);
}

/// The restart as administrator reopens the same root and options: every
/// flag it writes is one the command line reads back.
#[test]
fn restart_arguments_parse_back_to_the_same_scan() {
    use crate::toolbar::Sizes;
    use disktree_core::tree::{Metric, SpillBudget, SpillPolicy};
    let temp = removable_tempdir();
    let root = temp.path().join("a folder");
    std::fs::create_dir(&root).expect("mkdir");
    let root = dunce::canonicalize(&root).expect("canonical root");
    let scratch = temp.path().join("spill scratch");
    std::fs::create_dir(&scratch).expect("mkdir scratch");
    let scratch = dunce::canonicalize(&scratch).expect("canonical scratch");
    let blocks = ScanOptions {
        apparent_size: false,
        follow_links: true,
        include_hidden: false,
        one_filesystem: false,
        metric: Metric::Files,
        threads: disktree_core::scan_threads::ScanThreads {
            max_threads: 8,
            adaptive: true,
            retained_throughput: 0.85,
            system_cpu_limit: Some(0.70),
        },
        spill: SpillPolicy::Bounded(SpillBudget::default()),
        ..ScanOptions::default()
    };
    let changed = ScanOptions {
        apparent_size: true,
        spill: SpillPolicy::Bounded(SpillBudget {
            dir: Some(scratch.clone()),
            ..SpillBudget::default()
        }),
        ..blocks
    };
    let auto_dir = ScanOptions {
        spill: SpillPolicy::Auto(SpillBudget {
            dir: Some(scratch.clone()),
            ..SpillBudget::default()
        }),
        ..ScanOptions::default()
    };
    let explicit_off = ScanOptions {
        spill: SpillPolicy::Off,
        ..ScanOptions::default()
    };
    let base_bounded = SpillPolicy::Bounded(SpillBudget {
        dir: Some(scratch),
        ..SpillBudget::default()
    });
    // Private weights are a Sizes choice, not a scan option: they come
    // back on the command line too, and under apparent sizes, which have
    // no private figure, they read as Apparent.
    for (options, private, depth, sizes) in [
        (changed, false, 5, Sizes::Apparent),
        (blocks.clone(), true, 4, Sizes::Private),
        (blocks, false, 2, Sizes::Allocated),
        (auto_dir, false, 3, Sizes::Allocated),
        (explicit_off, false, 1, Sizes::Allocated),
        (ScanOptions::default(), true, 1, Sizes::Private),
        (ScanOptions::default(), false, 1, Sizes::Allocated),
    ] {
        let args = crate::state::restart_args(&options, private, depth, &root);
        let parsed = crate::parse_args_with_base(
            args.into_iter(),
            crate::power::PowerEfficiency::default(),
            base_bounded.clone(),
        )
        .expect("parses");
        assert_eq!(parsed.sizes, Some(sizes));
        assert_eq!(parsed.root, root);
        assert_eq!(parsed.depth, depth);
        let got = &parsed.options;
        assert_eq!(got.threads.max_threads, options.threads.max_threads);
        assert_eq!(got.threads.adaptive, options.threads.adaptive);
        assert!(
            (got.threads.retained_throughput
                - options.threads.retained_throughput)
                .abs()
                < f64::EPSILON
        );
        assert_eq!(
            got.threads.system_cpu_limit,
            options.threads.system_cpu_limit
        );
        assert_eq!(got.spill, options.spill);
        assert_eq!(
            (
                got.apparent_size,
                got.follow_links,
                got.include_hidden,
                got.one_filesystem,
                got.metric,
            ),
            (
                options.apparent_size,
                options.follow_links,
                options.include_hidden,
                options.one_filesystem,
                options.metric,
            )
        );
    }

    // An unavailable explicit scratch folder (for example an unmounted external
    // volume) must still launch cleanly after Restart as Administrator and
    // stay in RAM rather than failing CLI validation or spilling to boot temp.
    let unavailable = ScanOptions {
        spill: SpillPolicy::Bounded(SpillBudget {
            dir: Some(temp.path().join("unmounted-volume")),
            ..SpillBudget::default()
        }),
        ..ScanOptions::default()
    };
    let args = crate::state::restart_args(&unavailable, false, 3, &root);
    let parsed = crate::parse_args_with_base(
        args.into_iter(),
        crate::power::PowerEfficiency::default(),
        base_bounded,
    )
    .expect("unavailable scratch dir still launches");
    assert_eq!(parsed.options.spill, SpillPolicy::Off);
}

#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn apfs_clones_use_private_bytes_in_review_and_refresh(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    // The macOS system-tree guard deliberately refuses canonical /private.
    let temp = tempfile::tempdir_in(std::env::current_dir().expect("cwd"))
        .expect("tempdir in the checkout");
    let root = std::fs::canonicalize(temp.path()).expect("canonical root");
    std::fs::create_dir(root.join("copies")).expect("mkdir");
    let original = root.join("original");
    std::fs::write(&original, vec![0x5a; 8 * 1024 * 1024]).expect("write");
    assert!(
        std::process::Command::new("cp")
            .arg("-c")
            .arg(&original)
            .arg(root.join("copies/clone"))
            .status()
            .expect("cp -c")
            .success()
    );
    let options = ScanOptions::default();
    let tree = scan(&root, options.clone()).expect("scan");
    let root_for_view = root.clone();
    let (view, cx) = cx.add_window_view(move |_, cx| {
        Disktree::with_tree(root_for_view.clone(), tree, options, 3, cx)
    });
    draw(cx);
    // The window answers a listing with the clone split `pwrdisk mcp`
    // computes in process, and draws the same split for the selection.
    update(&view, cx, |app, cx| {
        let answer = app.answer_agent(
            &disktree_link::Request::Ls {
                path: root.clone(),
                limit: 10,
                by: disktree_link::Rank::Size,
            },
            cx,
        );
        let disktree_link::Response::Listing(listing) = answer else {
            panic!("{answer:?}");
        };
        let tree = app.tree().expect("tree");
        let here =
            disktree_link::Listing::of(&root, tree.bytes, &root, tree, 10);
        assert_eq!(listing, here);
        let copies = listing
            .children
            .iter()
            .find(|child| child.name == "copies")
            .and_then(|child| child.clones)
            .expect("clone facts for copies");
        assert!(copies.private <= 8 * 1024, "{copies:?}");
        assert!(copies.shared >= 8 * 1024 * 1024 - 64 * 1024, "{copies:?}");
        let node = tree
            .children()
            .iter()
            .find(|node| node.name() == "copies")
            .expect("copies");
        let split = crate::views::clone_split(node).expect("a split");
        assert!(split.contains("shared with other APFS clones"), "{split}");
    });
    // The accessible file list draws the split on its rows too.
    update(&view, cx, |app, _| app.file_list = true);
    draw(cx);
    update(&view, cx, |app, _| app.file_list = false);
    update(&view, cx, |app, cx| {
        let index = app
            .tree()
            .expect("tree")
            .children()
            .iter()
            .position(|node| node.name() == "copies")
            .expect("copies");
        app.toggle_mark(&[index], cx);
        app.screen = Screen::Review;
    });
    draw(cx);
    read(&view, cx, |app| {
        assert_eq!(app.plan().bytes(), 8 * 1024 * 1024);
        assert_eq!(app.plan().reclaimable_bytes(), 0);
        let state = app.agent_state();
        let estimate = state.estimate.expect("linked estimate");
        assert_eq!(estimate.paths, vec![root.join("copies")]);
        assert_eq!((estimate.lower, estimate.upper), (0, Some(0)));
        assert_eq!(estimate.on_volume, 0);
        // The agent hears why: the listed bytes are clone blocks.
        assert!(estimate.shared >= 8 * 1024 * 1024 - 64 * 1024);
    });
    // Remote selections are exports: local clone metadata and mount
    // attribution cannot authorize or project a remote saving.
    update(&view, cx, |app, _| {
        app.remote = Some("test-fixture".into());
        let selection = app.plan();
        assert_eq!(selection.targets.len(), 1);
        assert_eq!(selection.reclaim(), 0);
        assert_eq!(selection.unattributed(), 8 * 1024 * 1024);
        assert!(app.run.is_none());
    });
    draw(cx);
    update(&view, cx, |app, _| {
        app.remote = None;
        assert_eq!(app.plan().reclaimable_bytes(), 0);
    });
    update(&view, cx, |app, _| {
        app.removal_mode = RemovalMode::Permanent;
        app.confirm_open = true;
    });
    draw(cx);
    update(&view, cx, |app, _| app.confirm_open = false);
    // Separate marks complete the group. Changing tile weights must never
    // turn the review's byte values into file counts.
    update(&view, cx, |app, cx| {
        app.options.metric = disktree_core::tree::Metric::Files;
        let index = app
            .tree()
            .expect("tree")
            .children()
            .iter()
            .position(|node| node.name() == "original")
            .expect("original");
        app.toggle_mark(&[index], cx);
        let plan = app.plan();
        assert_eq!(plan.bytes(), 16 * 1024 * 1024);
        assert_eq!(plan.reclaimable_bytes(), 0);
        assert_eq!(plan.possible_bytes(), 8 * 1024 * 1024);
        let estimate = app.agent_state().estimate.expect("linked union");
        assert_eq!(estimate.lower, 0);
        assert_eq!(estimate.upper, Some(8 * 1024 * 1024));
    });
    draw(cx);
    crate::marks::work::reset();
    read(&view, cx, |app| {
        for _ in 0..4 {
            assert_eq!(app.plan().reclaimable_bytes(), 0);
        }
    });
    assert_eq!(
        crate::marks::work::RESOLUTION.get(),
        0,
        "warm plans must not resolve paths again"
    );
    update(&view, cx, |app, _| {
        app.marks.remove(&root.join("original"), app.path_style());
        assert_eq!(app.plan().reclaimable_bytes(), 0);
        app.options.metric = disktree_core::tree::Metric::Bytes;
    });
    // Break sharing and refresh the same absolute-path mark.
    std::fs::remove_file(root.join("copies/clone")).expect("remove clone");
    std::fs::write(root.join("copies/clone"), vec![0x31; 8 * 1024 * 1024])
        .expect("replace");
    let refreshed = scan(&root, ScanOptions::default()).expect("rescan");
    update(&view, cx, |app, _| {
        app.marks.refresh(
            &root,
            refreshed.root(),
            disktree_core::tree::Metric::Bytes,
            app.path_style(),
        );
        app.tree = Some(std::sync::Arc::new(refreshed.clone()));
    });
    assert_eq!(
        read(&view, cx, |app| app.plan().reclaimable_bytes()),
        8 * 1024 * 1024
    );
    draw(cx);
}

#[gpui_kit::test]
fn power_efficiency_menu_saves_without_discarding_the_tree(
    cx: &mut TestAppContext,
) {
    use crate::power::{self, PowerEfficiency as Power};
    use gpui_kit::Modifiers;

    cx.update(init);
    let temp = fixture();
    let config = tempfile::tempdir().expect("config");
    let path = config.path().join("power-efficiency");
    let (view, cx) = view_over(temp.path(), cx);
    // Wide enough for the gauge to sit in the bar rather than in ⋮.
    cx.simulate_resize(gpui_kit::size(px(1280.), px(800.)));
    update(&view, cx, |app, _| {
        app.power_settings_path = Some(path.clone());
        // Enough CPUs that every preset is offered, whatever runs the test.
        app.cpu_threads = 18;
    });
    let epoch = read(&view, cx, |app| app.scan_epoch);
    for preset in Power::ALL {
        draw(cx);
        let button = cx.debug_bounds("power-efficiency").expect("control");
        cx.simulate_click(button.center(), Modifiers::none());
        draw(cx);
        let choice = cx.debug_bounds(preset.key()).expect("preset");
        cx.simulate_click(choice.center(), Modifiers::none());
        draw(cx);
        assert_eq!(power::load(&path).expect("saved"), preset);
        read(&view, cx, |app| {
            assert_eq!(app.power_choice, Some(preset));
            assert_eq!(
                app.options.threads.max_threads,
                preset.threads(app.cpu_threads)
            );
            assert!(!app.options.threads.adaptive);
            assert!(app.power_menu.is_none());
            assert_eq!(app.scan_epoch, epoch);
            assert!(app.tree.is_some());
        });
    }
    // Persistence failure must not masquerade as a saved preference.
    update(&view, cx, |app, cx| {
        app.power_settings_path = Some(config.path().to_owned());
        app.set_power_efficiency(Power::Miser, cx);
    });
    assert!(read(&view, cx, |app| app.notice().as_ref().is_some_and(
        |(message, _)| message.contains("could not be saved")
    )));
    update(&view, cx, Disktree::start_scan);
    assert_eq!(read(&view, cx, |app| app.scan_epoch), epoch + 1);
}

#[gpui_kit::test]
fn the_power_menu_offers_only_what_the_cpus_can_tell_apart(
    cx: &mut TestAppContext,
) {
    use crate::power::PowerEfficiency as Power;
    use gpui_kit::Modifiers;

    cx.update(init);
    let temp = fixture();
    let config = tempfile::tempdir().expect("config");
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1280.), px(800.)));
    update(&view, cx, |app, _| {
        app.power_settings_path = Some(config.path().join("power"));
        // Aggressive and Drain My Battery would both run four workers.
        app.cpu_threads = 4;
        app.power_choice = Some(Power::Balanced);
    });
    draw(cx);
    let toggle = cx.debug_bounds("power-efficiency").expect("control");
    cx.simulate_mouse_move(toggle.center(), None, Modifiers::none());
    cx.simulate_click(toggle.center(), Modifiers::none());
    draw(cx);
    assert_eq!(read(&view, cx, |app| app.power_menu), Some(1));

    // The pointer takes the highlight, and the check stays on what is saved.
    let miser = cx.debug_bounds(Power::Miser.key()).expect("row");
    cx.simulate_mouse_move(miser.center(), None, Modifiers::none());
    draw(cx);
    assert_eq!(read(&view, cx, |app| app.power_menu), Some(0));
    let balanced = cx.debug_bounds(Power::Balanced.key()).expect("row");
    let check = cx.debug_bounds("power-check").expect("check");
    assert!(balanced.contains(&check.center()), "check on {check:?}");

    // A disabled row ignores the click and leaves the menu to be dismissed.
    let drain = cx.debug_bounds(Power::DrainMyBattery.key()).expect("row");
    cx.simulate_click(drain.center(), Modifiers::none());
    draw(cx);
    read(&view, cx, |app| {
        assert_eq!(app.power_choice, Some(Power::Balanced));
        assert!(app.notice().is_none());
    });

    // The arrows step over what is not offered, and Enter chooses.
    update(&view, cx, |app, cx| {
        app.power_menu = None;
        app.toggle_power_menu(cx);
    });
    press(cx, "down");
    assert_eq!(read(&view, cx, |app| app.power_menu), Some(1));
    press(cx, "up");
    assert_eq!(read(&view, cx, |app| app.power_menu), Some(0));
    press(cx, "enter");
    read(&view, cx, |app| {
        assert_eq!(app.power_choice, Some(Power::Miser));
        assert_eq!(app.options.threads.max_threads, 2);
        assert!(app.power_menu.is_none());
    });

    // The button closes what it opened, rather than the press outside the
    // menu closing it only for the click to open it again.
    draw(cx);
    let toggle = cx.debug_bounds("power-efficiency").expect("control");
    cx.simulate_mouse_move(toggle.center(), None, Modifiers::none());
    cx.simulate_click(toggle.center(), Modifiers::none());
    draw(cx);
    assert!(read(&view, cx, |app| app.power_menu.is_some()));
    cx.simulate_click(toggle.center(), Modifiers::none());
    draw(cx);
    assert!(read(&view, cx, |app| app.power_menu.is_none()));
}

/// Exercise prepare through actual window draws, including repeated renders.
#[gpui_kit::test]
fn marked_window_resolution_budget(cx: &mut TestAppContext) {
    use crate::marks::work;
    use disktree_core::removal::Target;
    use disktree_core::tree::{Draft, Metric, NodeKind, Tree, aggregate};

    cx.update(init);
    let mut measure = |count| {
        let temp = removable_tempdir();
        let root_path = temp.path().to_path_buf();
        let mut tree = Draft::directory("root");
        for index in 0..count {
            let mut folder = Draft::directory(format!("folder-{index:05}"));
            folder
                .children
                .push(Draft::entry("payload", NodeKind::File, 1));
            tree.children.push(folder);
        }
        let mut tree = Tree::from(tree);
        aggregate(&mut tree, Metric::Bytes);
        let (view, window) = cx.add_window_view(move |_, cx| {
            Disktree::with_tree(root_path.clone(), tree, options(), 3, cx)
        });
        update(&view, window, |app, _| {
            for index in 0..count {
                app.marks.toggle(
                    Target {
                        path: temp
                            .path()
                            .join(format!("folder-{index:05}"))
                            .join("payload"),
                        bytes: 1,
                        is_dir: false,
                        hidden: false,
                    },
                    app.path_style(),
                );
            }
        });
        work::reset();
        let start = std::time::Instant::now();
        for _ in 0..4 {
            update(&view, window, |_, cx| cx.notify());
            draw(window);
        }
        let elapsed = start.elapsed();
        let frames = work::FRAMES.get();
        let operations = work::RESOLUTION.get();
        let tiles = work::TILES.get();
        assert!(tiles > 0 && tiles <= count * 4 * frames);
        work::reset();
        let warm_start = std::time::Instant::now();
        for _ in 0..4 {
            update(&view, window, |_, cx| cx.notify());
            draw(window);
        }
        let warm_elapsed = warm_start.elapsed();
        let warm_frames = work::FRAMES.get();
        let warm_work = work::RESOLUTION.get();
        assert!(warm_frames >= 4);
        assert!(
            warm_work <= 64 * warm_frames,
            "unchanged renders must not resolve all marks: {warm_work}"
        );
        assert_eq!(
            work::TILES.get() * frames,
            tiles * warm_frames,
            "visible tile work remains linear in frame count"
        );
        eprintln!(
            "warm window M={count} prepares={warm_frames} resolution={warm_work} tiles={} wall={warm_elapsed:?}",
            work::TILES.get()
        );
        window.update(|window, _| window.remove_window());
        assert!(frames >= 4, "budget must cover actual renders: {frames}");
        assert!(operations > 0, "resolution instrumentation must run");
        eprintln!(
            "window M={count} N={} draws=4 prepares={frames} work={operations} wall={elapsed:?}",
            count * 2
        );
        (operations, frames)
    };
    let (small, small_frames) = measure(128);
    let (large, large_frames) = measure(1024);
    assert!(
        large * small_frames <= small * large_frames * 16,
        "8x marks/folders per frame: {small}/{small_frames} -> {large}/{large_frames}"
    );
    assert!(
        large <= 1024 * large_frames * 16,
        "absolute work cap: {large}"
    );
}

#[gpui_kit::test]
fn marked_tiles_follow_metric_rescan_and_mark_changes(cx: &mut TestAppContext) {
    use disktree_core::removal::Target;
    use std::sync::Arc;

    fn marked_paths(app: &mut Disktree) -> Vec<PathBuf> {
        let mosaic = app.prepare();
        let tiles = app.layout().expect("layout").to_vec();
        tiles
            .iter()
            .zip(mosaic.tiles)
            .filter_map(|(tile, deco)| {
                deco.marked.then(|| app.path_at(tile.crumbs())).flatten()
            })
            .collect()
    }

    cx.update(init);
    let temp = fixture();
    let (view, window) = view_over(temp.path(), cx);
    let junk = temp.path().join("junk");
    update(&view, window, |app, cx| {
        app.marks.toggle(
            Target {
                path: junk.clone(),
                bytes: 300_000,
                is_dir: true,
                hidden: false,
            },
            app.path_style(),
        );
        cx.notify();
    });
    draw(window);
    assert_eq!(
        update(&view, window, |app, _| marked_paths(app)),
        std::slice::from_ref(&junk)
    );
    update(&view, window, Disktree::toggle_metric);
    draw(window);
    assert_eq!(
        update(&view, window, |app, _| marked_paths(app)),
        std::slice::from_ref(&junk)
    );
    update(&view, window, |app, cx| {
        // Child lists are fixed once built: reorder through a draft.
        let mut tree = app.tree.as_ref().expect("tree").root().to_draft();
        tree.children.reverse();
        app.tree = Some(Arc::new(disktree_core::tree::Tree::from(tree)));
        cx.notify();
    });
    draw(window);
    assert_eq!(
        update(&view, window, |app, _| marked_paths(app)),
        std::slice::from_ref(&junk)
    );
    update(&view, window, |app, cx| app.unmark(&junk, cx));
    draw(window);
    assert!(update(&view, window, |app, _| marked_paths(app)).is_empty());
}

/// Opt-in latency evidence, separate from deterministic CI work budgets.
#[gpui_kit::test]
#[ignore = "manual interaction timing on synthetic temporary files"]
fn marked_interaction_timings(cx: &mut TestAppContext) {
    use crate::marks::work;
    use disktree_core::removal::Target;
    use gpui_kit::Modifiers;

    fn measure(
        view: &Entity<Disktree>,
        window: &mut Window,
        action: &str,
        repeat: usize,
        run: impl FnOnce(&mut Window),
    ) {
        let before = read(view, window, |app| app.marks.len());
        work::reset();
        let start = std::time::Instant::now();
        run(window);
        let elapsed = start.elapsed();
        let after = read(view, window, |app| app.marks.len());
        assert!(work::RENDERS.get() > 0, "must render the real screen");
        assert!(work::PLANS.get() > 0, "must include removal projections");
        assert_eq!(work::REFRESHES.get(), 0, "interaction must not rescan");
        eprintln!(
            "interaction action={action} repeat={repeat} marks={before}->{after} renders={} prepares={} plans={} refreshes={} wall={elapsed:?}",
            work::RENDERS.get(),
            work::FRAMES.get(),
            work::PLANS.get(),
            work::REFRESHES.get(),
        );
    }

    cx.update(init);
    let temp = removable_tempdir();
    // One broad directory, kept fixed while only the number of marks grows.
    // Each marked folder contains a file: descendants still make one mark.
    for index in 0..1025 {
        let folder = temp.path().join(format!("folder-{index:05}"));
        std::fs::create_dir(&folder).expect("mkdir");
        std::fs::write(folder.join("payload"), [b'x'; 64]).expect("write");
    }
    let tree = scan(temp.path(), options()).expect("scan private fixture");
    let extra_path = temp.path().join("folder-01024");
    for count in [0, 1, 8, 32, 128, 1024] {
        let root_path = temp.path().to_path_buf();
        let snapshot = tree.clone();
        let (view, window) = cx.add_window_view(move |_, cx| {
            Disktree::with_tree(root_path.clone(), snapshot, options(), 3, cx)
        });
        window.simulate_resize(gpui_kit::size(px(1400.), px(900.)));
        let focus = read(&view, window, |app| app.focus.clone());
        window.update(|window, cx| window.focus(&focus, cx));
        update(&view, window, |app, cx| {
            assert!(app.space.is_some() && app.show_selection);
            for index in 0..count {
                app.marks.toggle(
                    Target {
                        path: temp.path().join(format!("folder-{index:05}")),
                        bytes: 64,
                        is_dir: true,
                        hidden: false,
                    },
                    app.path_style(),
                );
            }
            cx.notify();
        });
        draw(window);
        for repeat in 1..=3 {
            update(&view, window, |app, cx| {
                app.pointer_active = false;
                app.hovered = None;
                app.pointer = None;
                let crumbs =
                    app.crumbs_for_path(&extra_path).expect("extra folder");
                app.select(Some(crumbs), cx);
            });
            draw(window);
            measure(&view, window, "mark-space", repeat, |window| {
                press(window, "space");
            });
            assert_eq!(read(&view, window, |app| app.marks.len()), count + 1);
            let at = update(&view, window, |app, _| {
                let tile = app
                    .layout()
                    .expect("layout")
                    .iter()
                    .find(|tile| {
                        matches!(
                            tile.kind,
                            disktree_core::treemap::TileKind::Node { .. }
                        )
                    })
                    .expect("node tile")
                    .rect;
                let rect = app.view.project(tile);
                let origin = app.treemap_origin.get();
                Point::new(
                    origin.x + px(rect.x + rect.w / 2.),
                    origin.y + px(rect.y + rect.h / 2.),
                )
            });
            measure(&view, window, "hover", repeat, |window| {
                window.simulate_mouse_move(at, None, Modifiers::none());
                draw(window);
            });
            assert!(read(&view, window, |app| app.hovered.is_some()));
            measure(&view, window, "review-c", repeat, |window| {
                press(window, "c");
            });
            assert_eq!(read(&view, window, |app| app.screen), Screen::Review);
            press(window, "escape");
            update(&view, window, |app, cx| {
                app.pointer_active = false;
                app.hovered = None;
                app.pointer = None;
                let crumbs =
                    app.crumbs_for_path(&extra_path).expect("extra folder");
                app.select(Some(crumbs), cx);
            });
            draw(window);
            press(window, "space");
            assert_eq!(read(&view, window, |app| app.marks.len()), count);
        }
        window.update(|window, _| window.remove_window());
    }
}

/// The disk root is private and empty; only the displayed tree is synthetic.
fn queue_budget_view(
    count: usize,
    cx: &mut TestAppContext,
) -> (tempfile::TempDir, Entity<Disktree>, &mut Window) {
    use disktree_core::tree::{Draft, Metric, NodeKind, Tree, aggregate};

    let temp = removable_tempdir();
    let root_path = temp.path().to_path_buf();
    let mut tree = Draft::directory("root");
    let mut parent = Draft::directory("container");
    for index in 0..count {
        parent.children.push(Draft::entry(
            format!("file-{index:05}"),
            NodeKind::File,
            1,
        ));
    }
    tree.children.push(parent);
    tree.children.push(Draft::entry("keep", NodeKind::File, 1));
    let mut tree = Tree::from(tree);
    aggregate(&mut tree, Metric::Bytes);
    let (view, window) = cx.add_window_view(move |_, cx| {
        Disktree::with_tree(root_path.clone(), tree, options(), 3, cx)
    });
    (temp, view, window)
}

#[gpui_kit::test]
fn queue_construction_budget(cx: &mut TestAppContext) {
    use crate::marks::work;

    cx.update(init);
    let mut measure = |count| {
        let (_temp, view, window) = queue_budget_view(count, cx);
        let operations = update(&view, window, |app, cx| {
            work::reset();
            let start = std::time::Instant::now();
            for index in 0..count {
                app.toggle_mark(&[0, index], cx);
            }
            assert_eq!(app.marks.len(), count);
            assert_eq!(
                work::FRAMES.get(),
                0,
                "measure insertion before rendering"
            );
            let operations = work::MARKING.get() + work::COMPACTION.get();
            assert!(operations > 0);
            eprintln!(
                "queue-construction M={count} work={operations} wall={:?}",
                start.elapsed()
            );
            operations
        });
        window.update(|window, _| window.remove_window());
        operations
    };
    let small = measure(128);
    let large = measure(1024);
    assert!(large <= small * 16, "8x marks: {small} -> {large}");
    assert!(large <= 1024 * 32, "absolute insertion budget: {large}");
}

#[gpui_kit::test]
fn parent_absorption_budget(cx: &mut TestAppContext) {
    use crate::marks::work;

    cx.update(init);
    let mut measure = |count| {
        let (temp, view, window) = queue_budget_view(count, cx);
        let operations = update(&view, window, |app, cx| {
            let keep = app.target_at(&[1]).expect("neighbour");
            app.marks.toggle(keep.clone(), app.path_style());
            for index in 0..count {
                let target = app.target_at(&[0, index]).expect("file");
                app.marks.toggle(target, app.path_style());
            }
            work::reset();
            let start = std::time::Instant::now();
            app.toggle_mark(&[0], cx);
            assert_eq!(app.marks.len(), 2);
            assert_eq!(app.marks.items()[0], keep, "neighbour stays in order");
            assert_eq!(
                app.marks.items()[1].path,
                temp.path().join("container")
            );
            assert_eq!(app.marks.items()[1].bytes, count as u64);
            let operations = work::MARKING.get() + work::COMPACTION.get();
            assert!(operations > 0);
            eprintln!(
                "parent-absorption M={count} work={operations} compactions={} wall={:?}",
                work::COMPACTION.get(),
                start.elapsed()
            );
            operations
        });
        window.update(|window, _| window.remove_window());
        operations
    };
    let small = measure(128);
    let large = measure(1024);
    assert!(large <= small * 16, "8x descendants: {small} -> {large}");
    assert!(large <= 1024 * 32, "absolute absorption budget: {large}");
}

fn review_status_work(
    count: usize,
    covered: bool,
    cx: &mut TestAppContext,
) -> (usize, usize) {
    use crate::marks::work;
    use disktree_core::removal::Target;

    let (temp, view, window) = queue_budget_view(count, cx);
    update(&view, window, |app, _| {
        if covered {
            let parent = app.target_at(&[0]).expect("parent");
            // The tree is synthetic, but Review now checks the outer mark.
            std::fs::create_dir_all(&parent.path).expect("live marked parent");
            app.marks.toggle(parent, app.path_style());
        }
        for index in 0..count {
            let target = if covered {
                app.target_at(&[0, index]).expect("file")
            } else {
                Target {
                    path: temp
                        .path()
                        .with_extension("outside")
                        .join(format!("file-{index:05}")),
                    bytes: 1,
                    is_dir: false,
                    hidden: false,
                }
            };
            app.marks.toggle(target, app.path_style());
        }
        app.screen = Screen::Review;
    });
    work::reset();
    let start = std::time::Instant::now();
    for _ in 0..4 {
        update(&view, window, |_, cx| cx.notify());
        draw(window);
    }
    let elapsed = start.elapsed();
    let frames = work::RENDERS.get();
    let operations = work::REVIEW.get();
    assert!(
        frames >= 4 && work::PLANS.get() >= 4,
        "must render and plan Review"
    );
    let rows = (count + usize::from(covered)).min(1200);
    assert_eq!(
        work::REVIEW_ROWS.get(),
        rows * frames,
        "retain the display cap"
    );
    assert_eq!(
        work::BLOCKED_ROWS.get(),
        if covered { 0 } else { rows * frames }
    );
    assert_eq!(
        work::COVERED_ROWS.get(),
        if covered { (rows - 1) * frames } else { 0 }
    );
    assert!(operations > 0);
    eprintln!(
        "review-status covered={covered} M={count} work={operations} renders={frames} rows={rows} per-render={} wall={elapsed:?}",
        operations / frames
    );
    window.update(|window, _| window.remove_window());
    (operations, frames)
}

fn review_status_budget(cx: &mut TestAppContext, covered: bool) {
    let (small, small_frames) = review_status_work(128, covered, cx);
    let (large, large_frames) = review_status_work(1024, covered, cx);
    assert!(
        large * small_frames <= small * large_frames * 16,
        "8x status rows: {small}/{small_frames} -> {large}/{large_frames}"
    );
    assert!(
        large <= 1024 * large_frames * 8,
        "absolute row-status budget: {large}"
    );
    let (capped, capped_frames) = review_status_work(8192, covered, cx);
    assert!(
        capped <= 8192 * capped_frames * 8,
        "status budget above row cap: {capped}"
    );
}

#[gpui_kit::test]
fn blocked_review_status_budget(cx: &mut TestAppContext) {
    cx.update(init);
    review_status_budget(cx, false);
}

#[gpui_kit::test]
fn covered_review_status_budget(cx: &mut TestAppContext) {
    cx.update(init);
    review_status_budget(cx, true);
}

#[gpui_kit::test]
fn folder_queue_construction_budget(cx: &mut TestAppContext) {
    use crate::marks::work;
    use disktree_core::tree::{Draft, NodeKind, Tree, aggregate};
    use std::sync::Arc;

    cx.update(init);
    let mut measure = |count| {
        let (_temp, view, window) = queue_budget_view(count, cx);
        let operations = update(&view, window, |app, cx| {
            let metric = app.options.metric;
            // Child lists are fixed once built: turn each file into a
            // folder through a draft, then build the tree again.
            let mut draft = app.tree.as_ref().expect("tree").root().to_draft();
            for child in &mut draft.children[0].children {
                child.kind = NodeKind::Directory;
                child
                    .children
                    .push(Draft::entry("payload", NodeKind::File, 1));
            }
            let mut tree = Tree::from(draft);
            aggregate(&mut tree, metric);
            app.tree = Some(Arc::new(tree));
            work::reset();
            let start = std::time::Instant::now();
            for index in 0..count {
                app.toggle_mark(&[0, index], cx);
            }
            assert_eq!(app.marks.len(), count);
            assert!(app.marks.items().iter().all(|item| item.is_dir));
            assert_eq!(work::FRAMES.get(), 0);
            let operations = work::MARKING.get() + work::COMPACTION.get();
            assert!(operations > 0);
            eprintln!(
                "folder-queue M={count} work={operations} wall={:?}",
                start.elapsed()
            );
            operations
        });
        window.update(|window, _| window.remove_window());
        operations
    };
    let small = measure(128);
    let large = measure(1024);
    assert!(large <= small * 16, "8x folders: {small} -> {large}");
    assert!(
        large <= 1024 * 32,
        "absolute folder insertion budget: {large}"
    );
}

/// Every frame the title strip can be drawn in, as the platforms report
/// them: the window harness has no compositor to ask, so each is pinned.
fn window_frames() -> Vec<(&'static str, crate::chrome::Frame)> {
    use crate::chrome::{Frame, Platform};
    use gpui_kit::{
        Decorations, Tiling, WindowButton, WindowButtonLayout, WindowControls,
    };

    let frame = |platform, decorations, layout, fullscreen| {
        Frame::new(
            platform,
            decorations,
            layout,
            WindowControls::default(),
            fullscreen,
        )
    };
    let floating = Decorations::Client {
        tiling: Tiling::default(),
    };
    // Close, minimize, maximize on the left: the layout that puts the
    // controls where macOS has its stoplights.
    let on_the_left = WindowButtonLayout {
        left: [
            Some(WindowButton::Close),
            Some(WindowButton::Minimize),
            Some(WindowButton::Maximize),
        ],
        right: [None; 3],
    };
    vec![
        (
            "macOS",
            frame(Platform::MacOs, Decorations::Server, None, false),
        ),
        (
            "macOS full screen",
            frame(Platform::MacOs, Decorations::Server, None, true),
        ),
        (
            "Windows",
            frame(Platform::Windows, Decorations::Server, None, false),
        ),
        (
            "Hyprland or KDE",
            frame(Platform::Linux, Decorations::Server, None, false),
        ),
        (
            "GNOME, controls right",
            frame(Platform::Linux, floating, None, false),
        ),
        (
            "GNOME, controls left",
            frame(Platform::Linux, floating, Some(on_the_left), false),
        ),
        (
            "GNOME, maximized",
            frame(
                Platform::Linux,
                Decorations::Client {
                    tiling: Tiling::tiled(),
                },
                None,
                false,
            ),
        ),
    ]
}

#[gpui_kit::test]
fn the_title_strip_draws_on_every_window_frame(cx: &mut TestAppContext) {
    use crate::chrome::Controls;
    use crate::ui::chrome;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    for (name, frame) in window_frames() {
        for screen in [Screen::Explore, Screen::Review, Screen::Done] {
            update(&view, cx, |app, cx| {
                app.chrome_pin = Some(frame.clone());
                app.screen = screen;
                cx.notify();
            });
            draw(cx);

            let strip = cx.debug_bounds("title-strip").expect(name);
            // The band the stoplights centre in, then the divider below it.
            assert_eq!(
                strip.size.height,
                chrome::STRIP + px(1.),
                "{name}, {screen:?}"
            );
            let brand = cx.debug_bounds("strip-brand").expect(name);
            assert!(brand.size.width > px(0.), "{name}: the brand is drawn");

            // The brand stays clear of the controls at either end.
            match &frame.leading {
                // The brand's area runs to the edge, padding and all.
                Controls::None => assert_eq!(brand.left(), strip.left()),
                Controls::Stoplights => assert!(
                    brand.left() - strip.left() >= chrome::STOPLIGHT_ZONE,
                    "{name}: brand at {:?}",
                    brand.left() - strip.left()
                ),
                Controls::Buttons(_) => {
                    let controls =
                        cx.debug_bounds("window-controls-leading").expect(name);
                    assert!(controls.left() >= strip.left());
                    assert!(brand.left() >= controls.right(), "{name}");
                }
            }
            if let Controls::Buttons(_) = &frame.trailing {
                let controls =
                    cx.debug_bounds("window-controls-trailing").expect(name);
                assert!(
                    (strip.right() - controls.right()).abs() <= px(1.),
                    "{name}: the controls sit at the right edge"
                );
                assert!(brand.right() < controls.left(), "{name}");
            }
        }
    }
}

#[gpui_kit::test]
fn a_client_side_frame_keeps_a_resize_ring_until_it_is_tiled(
    cx: &mut TestAppContext,
) {
    use crate::ui::chrome;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let frames = window_frames();
    let pin = |name: &str| {
        frames
            .iter()
            .find(|(each, _)| *each == name)
            .map(|(_, frame)| frame.clone())
    };

    update(&view, cx, |app, cx| {
        app.chrome_pin = pin("GNOME, controls right");
        cx.notify();
    });
    draw(cx);
    let root = cx.debug_bounds("disktree-root").expect("root");
    let frame = cx.debug_bounds("client-frame").expect("client frame");
    // The ring, then the window's hairline border.
    let inset = chrome::RESIZE_RING + px(1.);
    assert_eq!(root.left() - frame.left(), inset);
    assert_eq!(root.top() - frame.top(), inset);
    for grip in ["grip-top", "grip-bottom-right", "grip-left"] {
        assert!(cx.debug_bounds(grip).is_some(), "{grip}");
    }

    // Maximized or tiled, the compositor owns the edges: no ring, no grips.
    update(&view, cx, |app, cx| {
        app.chrome_pin = pin("GNOME, maximized");
        cx.notify();
    });
    draw(cx);
    let root = cx.debug_bounds("disktree-root").expect("root");
    let frame = cx.debug_bounds("client-frame").expect("client frame");
    assert_eq!(root.left() - frame.left(), px(1.));
    assert_eq!(root.top() - frame.top(), px(1.));
    assert!(cx.debug_bounds("grip-top").is_none());

    // Where the compositor draws the frame, the content is the window.
    update(&view, cx, |app, cx| {
        app.chrome_pin = pin("Hyprland or KDE");
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("client-frame").is_none());
}

#[gpui_kit::test]
fn the_wordmark_gives_way_in_a_narrow_window(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.chrome_pin = window_frames().first().map(|(_, f)| f.clone());
        cx.notify();
    });
    let brand_width = |cx: &mut Window| {
        draw(cx);
        cx.debug_bounds("strip-brand").expect("brand").size.width
    };

    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    let wide = brand_width(cx);
    cx.simulate_resize(gpui_kit::size(px(900.), px(600.)));
    let narrow = brand_width(cx);
    assert!(
        narrow < wide / 2.,
        "only the mark is left at 900 pt: {narrow:?} of {wide:?}"
    );
    // The trail keeps the crumb you are in.
    assert!(cx.debug_bounds("title-strip").is_some());
}

#[gpui_kit::test]
fn a_press_on_the_strip_arms_a_move_and_a_click_disarms_it(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.chrome_pin = window_frames().first().map(|(_, f)| f.clone());
        cx.notify();
    });
    draw(cx);
    let empty = cx.debug_bounds("strip-drag").expect("empty strip");
    let at = empty.center();
    let none = gpui_kit::Modifiers::none();
    let left = gpui_kit::MouseButton::Left;

    // A press arms the move. The move itself, on the first motion with
    // the button down, cannot run here: the test platform leaves
    // `start_window_move` unimplemented.
    cx.simulate_mouse_down(at, left, none);
    assert!(read(&view, cx, |app| app.strip_drag));

    // Released without moving, it was a click, and leaves nothing armed
    // for the next time the pointer passes over with a button held.
    cx.simulate_mouse_up(at, left, none);
    assert!(!read(&view, cx, |app| app.strip_drag));

    // The keyboard still belongs to the treemap.
    let focused = cx.update(|window, cx| {
        let focus = view.read(cx).focus.clone();
        focus.is_focused(window)
    });
    assert!(focused, "a press on the strip leaves the treemap focused");
}

#[gpui_kit::test]
fn the_tooltip_follows_the_pointer_inside_a_client_side_frame(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    // Floating under GNOME: the content sits inside the resize ring.
    update(&view, cx, |app, cx| {
        app.chrome_pin = window_frames()
            .into_iter()
            .find(|(name, _)| *name == "GNOME, controls right")
            .map(|(_, frame)| frame);
        cx.notify();
    });
    draw(cx);
    let origin = read(&view, cx, |app| app.treemap_origin.get());
    let at = origin + Point::new(px(40.), px(40.));
    cx.simulate_mouse_move(at, None, gpui_kit::Modifiers::default());
    draw(cx);

    let tip = cx.debug_bounds("cursor-tooltip").expect("a tooltip");
    // Beside the pointer by the tooltip's gap, wherever the root starts.
    let gap = crate::ui::space::MD.0 * crate::ui::BASE_REM;
    assert_eq!(
        tip.left(),
        at.x + px(gap),
        "{tip:?} for a pointer at {at:?}"
    );
    assert_eq!(tip.top(), at.y + px(gap));
}

/// Only a read-only preview may be retried while its worker is preparing.
fn await_removal_preview(
    ask: &mut impl FnMut(
        &mut Window,
        disktree_link::Request,
    ) -> disktree_link::Response,
    cx: &mut Window,
    request: &disktree_link::Request,
) -> disktree_link::RemovalPreview {
    assert!(matches!(
        request,
        disktree_link::Request::PrepareRemoval { .. }
    ));
    for _ in 0..400 {
        cx.run_until_parked();
        match ask(cx, request.clone()) {
            disktree_link::Response::RemovalPreview(preview) => return preview,
            disktree_link::Response::Error { message }
                if message.contains("preparing") => {}
            response => panic!("preview refused: {response:?}"),
        }
        draw(cx);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("preview worker did not finish");
}

/// Link `view` to an agent over a real socket or pipe named after
/// `sockets`, a [`socket_dir`], as `pwrdisk mcp` does.
#[cfg(any(unix, windows))]
fn link_agent(
    view: &Entity<Disktree>,
    sockets: &Path,
    cx: &mut Window,
) -> disktree_link::Link {
    #[cfg(not(windows))]
    let socket = sockets.join("link.sock");
    #[cfg(windows)]
    let socket = PathBuf::from(format!(
        r"\\.\pipe\pwrdisk-test-{}",
        sockets.file_name().expect("temp name").to_string_lossy()
    ));
    let listener =
        disktree_link::Listener::bind_at(&socket).expect("bind the link");
    update(view, cx, |app, cx| app.attach_agent(listener, cx));
    disktree_link::Link::connect_at(&socket).expect("connect")
}

/// Send `request` over `link` and pump the window until it answers. The
/// client blocks on each answer, so it runs on its own thread while the
/// test pumps the window's side, as the timer task would.
#[cfg(any(unix, windows))]
fn ask_over(
    view: &Entity<Disktree>,
    link: &mut Option<disktree_link::Link>,
    cx: &mut Window,
    request: disktree_link::Request,
) -> disktree_link::Response {
    let mut taken = link.take().expect("the link is at hand");
    let worker = std::thread::spawn(move || {
        let response = taken.call(&request).expect("an answer");
        (taken, response)
    });
    for _ in 0..400 {
        update(view, cx, |app, cx| {
            app.poll_agent_once(cx);
        });
        if worker.is_finished() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let (returned, response) = worker.join().expect("client thread");
    *link = Some(returned);
    draw(cx);
    response
}

#[gpui_kit::test]
fn agent_unmark_batch_compacts_the_mark_queue_once(cx: &mut TestAppContext) {
    use disktree_core::removal::Target;
    use disktree_link::{Request, Response};

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let counts = [32, 64, 128].map(|count| {
        update(&view, cx, |app, cx| {
            let style = app.path_style();
            let paths: Vec<_> = (0..count)
                .map(|index| temp.path().join(format!("mark-{index}")))
                .collect();
            app.marks.clear();
            for path in &paths {
                app.marks.toggle(
                    Target {
                        path: path.clone(),
                        bytes: 1,
                        is_dir: false,
                        hidden: false,
                    },
                    style,
                );
            }
            let mut removed: Vec<_> =
                paths.iter().step_by(2).cloned().collect();
            removed.push(removed[0].clone());
            removed.push(temp.path().join("unmarked"));
            crate::marks::work::COMPACTION.set(0);
            let response =
                app.answer_agent(&Request::Unmark { paths: removed }, cx);
            assert!(matches!(response, Response::State(_)));
            let remaining: Vec<_> =
                app.marks.items().iter().map(|mark| &mark.path).collect();
            assert_eq!(
                remaining,
                paths.iter().skip(1).step_by(2).collect::<Vec<_>>()
            );
            crate::marks::work::COMPACTION.get()
        })
    });
    eprintln!("agent unmark visits at 32, 64, and 128 marks: {counts:?}");
    assert_eq!(counts, [32, 64, 128]);
}

/// Drive the window as `pwrdisk mcp` does, over the real socket: say
/// hello, mark, show, open the review, unmark, hang up. The marks land in
/// the window, the screen follows, and the header names the agent while it
/// is there.
#[cfg(any(unix, windows))]
#[gpui_kit::test]
fn an_agent_marks_shows_and_reviews_over_the_link(cx: &mut TestAppContext) {
    use disktree_link::{Link, MarkRequest, Request, Response};

    cx.update(init);
    let temp = fixture();
    let root = temp.path().to_path_buf();
    // Native approval needs ordinary output too: cache fixtures are
    // inspection-only and cannot exercise successful raw removal.
    std::fs::create_dir(root.join("native-output")).expect("native output");
    std::fs::write(root.join("native-output/artifact"), b"fixture")
        .expect("native payload");
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let sockets = socket_dir();
    let mut link = Some(link_agent(&view, sockets.path(), cx));
    let mut ask = |cx: &mut Window, request: Request| -> Response {
        ask_over(&view, &mut link, cx, request)
    };

    let refused = ask(
        cx,
        Request::Hello {
            client: "Old MCP fixture".into(),
            version: disktree_link::VERSION - 1,
        },
    );
    let Response::Error { message } = refused else {
        panic!("incompatible Hello must be refused");
    };
    assert!(message.contains("Incompatible PwrDisk link protocols"));
    assert!(message.contains("restart/reconnect"));
    assert!(message.contains("updated installation"));
    assert!(
        message.contains(concat!("PwrDisk GUI ", env!("CARGO_PKG_VERSION")))
    );
    let hello = ask(
        cx,
        Request::Hello {
            client: "Claude Code".into(),
            version: disktree_link::VERSION,
        },
    );
    let Response::State(state) = hello else {
        panic!("hello answers with the state: {hello:?}");
    };
    assert_eq!(state.root, root);
    assert!(state.scanned && !state.scanning);
    assert!(state.marks.is_empty());
    assert_eq!(
        read(&view, cx, |app| app
            .agent
            .as_ref()
            .and_then(|agent| agent.presence.clone())
            .map(|presence| presence.client)),
        Some("Claude Code".to_string())
    );
    assert!(
        cx.debug_bounds("agent-pill").is_some(),
        "the header names the connected agent"
    );

    // Marking lands in the window's marks; the agent's own number is only
    // a stand-in, and a wrong one is corrected from the tree.
    let marked = ask(
        cx,
        Request::Mark {
            root: root.clone(),
            targets: vec![MarkRequest {
                path: root.join("junk"),
                bytes: 7,
                is_dir: false,
            }],
        },
    );
    let Response::Marked { state, refused } = marked else {
        panic!("mark answers with the state: {marked:?}");
    };
    assert!(refused.is_empty(), "{refused:?}");
    assert_eq!(state.marks.len(), 1);
    // The window measured the mark from its own tree, not from the
    // agent's number.
    let measured = read(&view, cx, |app| {
        app.crumbs_for_path(&root.join("junk"))
            .and_then(|crumbs| app.node_at(&crumbs).map(|node| node.bytes))
    })
    .expect("junk is in the tree");
    assert_eq!(state.marks[0].bytes, measured);
    assert!(state.marks[0].is_dir);
    assert_ne!(measured, 7);
    assert_eq!(read(&view, cx, |app| app.plan().bytes()), measured);
    assert!(state.tree.is_some_and(|tree| tree.files > 0));

    // A path the tree does not have is refused, not guessed at.
    let missing = ask(
        cx,
        Request::Mark {
            root: root.clone(),
            targets: vec![MarkRequest {
                path: root.join("nowhere"),
                bytes: 1,
                is_dir: false,
            }],
        },
    );
    let Response::Marked { refused, .. } = missing else {
        panic!("{missing:?}");
    };
    assert_eq!(refused.len(), 1);
    assert_eq!(read(&view, cx, |app| app.marks.len()), 1);

    // The agent reads the window's tree: a listing and a search.
    let listed = ask(
        cx,
        Request::Ls {
            path: root.clone(),
            limit: 10,
            by: disktree_link::Rank::Size,
        },
    );
    let Response::Listing(listing) = listed else {
        panic!("{listed:?}");
    };
    assert!(listing.children.iter().any(|child| child.name == "junk"));
    assert_eq!(listing.root_bytes, listing.entry.bytes);
    let outside = ask(
        cx,
        Request::Ls {
            path: PathBuf::from("/definitely/elsewhere"),
            limit: 10,
            by: disktree_link::Rank::Size,
        },
    );
    assert!(
        matches!(outside, Response::Error { ref message } if message.contains("outside")),
        "{outside:?}"
    );
    let found = ask(
        cx,
        Request::Find(disktree_link::FindRequest {
            kind: "file".into(),
            name: Some("blob".into()),
            limit: 5,
            ..disktree_link::FindRequest::default()
        }),
    );
    let Response::Found(found) = found else {
        panic!("{found:?}");
    };
    // Two blobs, the larger first.
    assert_eq!(found.count, 2);
    assert_eq!(found.matches[0].path, root.join(".cache/blob.bin"));
    assert_eq!(found.matches[1].path, root.join("junk/blob.bin"));

    // A scan the agent asks for runs in the window; the state says when it
    // has landed, and the marks survive it.
    let rescanned = ask(
        cx,
        Request::Scan {
            root: root.clone(),
            options: disktree_link::ScanOptionsRequest::default(),
        },
    );
    assert!(
        matches!(rescanned, Response::State(ref s) if s.scanning),
        "{rescanned:?}"
    );
    finish_scan(&view, cx);
    let after = ask(cx, Request::State);
    let Response::State(after) = after else {
        panic!("{after:?}");
    };
    assert!(!after.scanning && after.scanned);
    assert_eq!(after.marks.len(), 1);

    // A path inside the mark is left alone, not toggled off or added.
    ask(
        cx,
        Request::Mark {
            root: root.clone(),
            targets: vec![MarkRequest {
                path: root.join("junk/deeper"),
                bytes: 100_000,
                is_dir: true,
            }],
        },
    );
    assert_eq!(read(&view, cx, |app| app.marks.len()), 1);

    // Showing a directory opens it; the view follows the agent.
    let shown = ask(
        cx,
        Request::Show {
            root: root.clone(),
            path: root.join("junk/deeper"),
        },
    );
    assert_eq!(shown, Response::Ok);
    let (crumbs, expected) = read(&view, cx, |app| {
        (
            app.crumbs.clone(),
            app.crumbs_for_path(&root.join("junk/deeper")),
        )
    });
    assert_eq!(Some(crumbs), expected);

    // Review opens the review screen over the marks.
    assert_eq!(ask(cx, Request::Review), Response::Ok);
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Review);
    assert!(
        temp.path().join("junk/blob.bin").exists(),
        "nothing removed"
    );

    // Unmarking everything empties the list and leaves the review screen.
    let cleared = ask(cx, Request::Unmark { paths: vec![] });
    assert!(matches!(cleared, Response::State(ref s) if s.marks.is_empty()));
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Explore);
    assert_eq!(
        ask(cx, Request::Review),
        Response::error("nothing is marked")
    );

    // Removal is a separate, explicit protocol operation, not a UI key.
    ask(
        cx,
        Request::Mark {
            root: root.clone(),
            targets: vec![MarkRequest {
                path: root.join("junk"),
                bytes: 0,
                is_dir: true,
            }],
        },
    );
    let preview_request = Request::PrepareRemoval {
        mode: disktree_link::RemovalChoice::Permanent,
        decisions: None,
        files: None,
    };
    assert!(matches!(
        ask(cx, preview_request.clone()),
        Response::Error { message } if message.contains("preparing")
    ));
    assert!(matches!(ask(cx, Request::State), Response::State(_)));
    let preview = await_removal_preview(&mut ask, cx, &preview_request);
    assert_eq!(preview.estimate.paths, preview.paths);
    assert_eq!(preview.estimate.lower, 0, "apparent fixture sizes");
    assert_eq!(preview.estimate.upper, None);
    assert!(preview.estimate.partial);
    // Estimation must leave the pending single-use removal intent intact.
    let before = ask(cx, Request::State);
    let estimated = ask(
        cx,
        Request::Estimate {
            paths: vec![root.join("junk")],
            peer_scope: None,
            peer_limit: 10,
        },
    );
    let Response::Estimate(report) = estimated else {
        panic!("estimate response");
    };
    assert_eq!(report.accepted, [root.join("junk")]);
    assert!(report.reclaim.is_none(), "apparent fixture");
    assert_eq!(ask(cx, Request::State), before);
    assert!(!read(&view, cx, |app| app
        .agent
        .as_ref()
        .expect("agent")
        .previews
        .is_empty()));
    let confirmed = |preview: &disktree_link::RemovalPreview| {
        disktree_link::ConfirmedRemoval {
            rescan: false,
            preview_id: preview.preview_id.clone(),
            mode: preview.mode,
            paths: preview.paths.clone(),
            confirmation: preview.mode.confirmation().into(),
        }
    };
    let mut wrong = confirmed(&preview);
    wrong.paths.push(root.join("keep"));
    assert!(matches!(
        ask(cx, Request::Remove(wrong)),
        Response::Error { .. }
    ));
    assert!(root.join("junk/blob.bin").exists());
    // A failed attempt consumes its preview as well.
    assert!(matches!(
        ask(cx, Request::Remove(confirmed(&preview))),
        Response::Error { .. }
    ));
    let changed = await_removal_preview(&mut ask, cx, &preview_request);
    ask(
        cx,
        Request::Unmark {
            paths: vec![root.join("junk")],
        },
    );
    assert!(matches!(
        ask(cx, Request::Remove(confirmed(&changed))),
        Response::Error { .. }
    ));
    ask(
        cx,
        Request::Mark {
            root: root.clone(),
            targets: vec![MarkRequest {
                path: root.join("junk"),
                bytes: 0,
                is_dir: true,
            }],
        },
    );
    // A capacity-policy change also requires a new preview and confirmation.
    let settings = temp.path().join("fixture-settings");
    update(&view, cx, |app, _| {
        app.removal_settings_dir = Some(settings.clone());
    });
    let old_policy = await_removal_preview(&mut ask, cx, &preview_request);
    crate::safety::save(
        Some(&settings),
        disktree_core::removal_limit::Limit::new(10).expect("10%"),
    )
    .expect("save");
    assert!(matches!(
        ask(cx, Request::Remove(confirmed(&old_policy))),
        Response::Error { .. }
    ));
    assert!(root.join("junk/blob.bin").exists());
    crate::safety::save(
        Some(&settings),
        disktree_core::removal_limit::Limit::default(),
    )
    .expect("restore fixture policy");
    // Model: Preview -> retain original -> replace -> confirm must refuse,
    // independently of the replacement's kind or size. The filesystem is
    // the oracle: the replacement is still there and byte-for-byte intact.
    {
        use proptest::prelude::*;
        use proptest::test_runner::{Config, TestRunner};
        let window = std::cell::RefCell::new(&mut *cx);
        let ask = std::cell::RefCell::new(&mut ask);
        TestRunner::new(Config {
            cases: 16,
            // A broken implementation can start deleting this fixture.
            // Shrinking must not reuse its now-running window state.
            max_shrink_iters: 0,
            failure_persistence: None,
            ..Config::default()
        })
        .run(&(any::<bool>(), 0_usize..1024), |(directory, bytes)| {
            let mut ask = ask.borrow_mut();
            let mut window = window.borrow_mut();
            let replaced = await_removal_preview(
                &mut **ask,
                &mut window,
                &preview_request,
            );
            std::fs::rename(root.join("junk"), root.join("held-original"))
                .expect("retain original fixture");
            let path = if directory {
                std::fs::create_dir(root.join("junk")).expect("replacement");
                root.join("junk/blob.bin")
            } else {
                root.join("junk")
            };
            let data = vec![b'x'; bytes];
            std::fs::write(&path, &data).expect("replacement data");
            prop_assert!(
                matches!(
                    ask(&mut window, Request::Remove(confirmed(&replaced))),
                    Response::Error { .. }
                ),
                "a replacement cannot inherit approval"
            );
            prop_assert_eq!(std::fs::read(&path).expect("not approved"), data);
            std::fs::remove_file(&path).expect("owned fixture");
            if directory {
                std::fs::remove_dir(root.join("junk")).expect("owned fixture");
            }
            std::fs::rename(root.join("held-original"), root.join("junk"))
                .expect("restore original fixture");
            Ok(())
        })
        .expect("replacement never inherits human approval");
    }
    let preview = await_removal_preview(&mut ask, cx, &preview_request);
    assert_eq!(preview.paths, [root.join("junk")]);
    assert_eq!(preview.limit_percent, 5);
    // Another client connecting must not discard this client's approval.
    let second_socket = read(&view, cx, |app| {
        app.agent
            .as_ref()
            .expect("agent")
            .listener
            .path()
            .to_path_buf()
    });
    let second = std::thread::spawn(move || {
        let mut link = Link::connect_at(&second_socket).expect("second client");
        link.call(&Request::Hello {
            client: "Other MCP client".into(),
            version: disktree_link::VERSION,
        })
        .expect("second Hello")
    });
    for _ in 0..400 {
        update(&view, cx, |app, cx| {
            app.poll_agent_once(cx);
        });
        if second.is_finished() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(matches!(
        second.join().expect("second client"),
        Response::State(_)
    ));
    let started = ask(cx, Request::Remove(confirmed(&preview)));
    assert!(
        matches!(started, Response::State(ref state) if state.screen == "running"),
        "{started:?}"
    );
    assert!(
        matches!(
            ask(cx, Request::Remove(confirmed(&preview))),
            Response::State(_)
        ),
        "a duplicate reports the running operation without replay"
    );
    let epoch = read(&view, cx, |app| app.run_epoch);
    let mut done = false;
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        done = update(&view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            app.screen == Screen::Done
        });
        if done {
            break;
        }
    }
    assert!(done);
    assert!(!root.join("junk").exists());
    assert!(root.join("keep/notes.txt").exists());
    assert!(root.join(".cache/blob.bin").exists());
    assert_eq!(read(&view, cx, |app| app.run_list.totals().failed), 0);

    // A pending MCP form does not own native UI approval. Complete another
    // exact preview through the same entry point as native confirmation.
    ask(
        cx,
        Request::Mark {
            root: root.clone(),
            targets: vec![MarkRequest {
                path: root.join("native-output"),
                bytes: 0,
                is_dir: true,
            }],
        },
    );
    let native = await_removal_preview(
        &mut ask,
        cx,
        &Request::PrepareRemoval {
            mode: disktree_link::RemovalChoice::Permanent,
            decisions: None,
            files: None,
        },
    );
    update(&view, cx, |app, cx| {
        app.removal_mode = RemovalMode::Permanent;
        app.begin_removal(cx);
    });
    let native_epoch = read(&view, cx, |app| app.run_epoch);
    let Response::State(running) = ask(cx, Request::State) else {
        panic!("state");
    };
    let operation = running.removal_operation.expect("native run correlated");
    assert_eq!(operation.preview_id, native.preview_id);
    assert!(!operation.finished);
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        if update(&view, cx, |app, cx| {
            !app.poll_removal_once(native_epoch, cx)
        }) {
            break;
        }
    }
    assert!(!root.join("native-output").exists());
    assert!(root.join(".cache/blob.bin").exists());
    let Response::State(completed) =
        ask(cx, Request::Remove(confirmed(&native)))
    else {
        panic!("late request reports outcome");
    };
    let operation = completed.removal_operation.expect("completed outcome");
    assert!(operation.finished);
    assert_eq!(
        (operation.removed, operation.failed, operation.pending),
        (1, 0, 0)
    );
    assert_eq!(
        read(&view, cx, |app| app.run_epoch),
        native_epoch,
        "no second run"
    );
    assert!(root.join("keep/notes.txt").exists());

    // Hanging up takes the name out of the header.
    drop(link);
    for _ in 0..400 {
        let gone = update(&view, cx, |app, cx| {
            app.poll_agent_once(cx);
            app.agent
                .as_ref()
                .is_some_and(|agent| agent.presence.is_none())
        });
        if gone {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    draw(cx);
    assert!(cx.debug_bounds("agent-pill").is_none(), "pill gone");
}

/// The panel's agent line opens Settings › Agents (MCP), which lists a
/// command for each client with the binary's own path, the bare command
/// line first, and says who is connected.
#[gpui_kit::test]
fn the_agent_line_opens_settings_agents(cx: &mut TestAppContext) {
    use crate::settings::{Pane, SettingsWindow};

    cx.update(init);
    let temp = fixture();
    let (_, cx) = view_over(temp.path(), cx);
    draw(cx);
    assert!(cx.debug_bounds("agent-line").is_some());
    click_on(cx, "agent-line");
    cx.run_until_parked();
    assert_eq!(settings_pane(cx), Some(Pane::Agents));

    let commands =
        crate::agent::connect_commands(Path::new("/opt/disktree/disktree"));
    let labels: Vec<_> = commands.iter().map(|way| way.label).collect();
    assert_eq!(
        labels,
        [
            "Command line",
            "Claude Code",
            "Codex",
            "Other MCP clients (JSON)"
        ]
    );
    assert_eq!(commands[0].text, "\"/opt/disktree/disktree\" mcp");
    assert!(
        commands[1]
            .text
            .starts_with("claude mcp add --scope user pwrdisk")
    );
    assert!(
        commands
            .iter()
            .all(|way| way.text.contains("/opt/disktree/disktree"))
    );
    assert!(commands[3].text.contains("\"args\": [\"mcp\"]"));

    // The pane draws every row, each with its own Copy, and the status.
    let (view, cx) =
        cx.add_window_view(|_, cx| SettingsWindow::new(Pane::Agents, cx));
    draw(cx);
    assert!(cx.debug_bounds("settings-nav-agents").is_some());
    assert!(cx.debug_bounds("agents-status").is_some());
    for way in &commands {
        assert!(cx.debug_bounds(way.id).is_some(), "{} has Copy", way.label);
    }
    // Copy answers on its own button, for a moment, never with a toast.
    click_on(cx, "agents-copy-command");
    let copied = clipboard(cx);
    assert!(copied.ends_with("\" mcp"), "{copied}");
    assert!(copied.starts_with('"'), "{copied}");
    assert_eq!(
        view.read_with(cx, |view, _| view.copied()),
        Some("agents-copy-command")
    );
    cx.executor().advance_clock(crate::settings::COPY_FEEDBACK);
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.copied()), None);
}

/// A window showing an SSH host answers an agent with where it is and
/// nothing more: an agent's paths are this computer's, and a mark or a
/// scan read against the host would land on the wrong machine.
#[gpui_kit::test]
fn a_window_on_an_ssh_host_refuses_the_agent(cx: &mut TestAppContext) {
    use disktree_link::{MarkRequest, Request, Response, VERSION};

    cx.update(init);
    let temp = fixture();
    let (view, window) = view_over(temp.path(), cx);
    let junk = temp.path().join("junk");
    let answers = update(&view, window, |app, cx| {
        app.remote = Some("build-box".into());
        let hello = app.answer_agent(
            &Request::Hello {
                client: "test".into(),
                version: VERSION,
            },
            cx,
        );
        let mark = app.answer_agent(
            &Request::Mark {
                root: temp.path().to_path_buf(),
                targets: vec![MarkRequest {
                    path: junk.clone(),
                    bytes: 1,
                    is_dir: true,
                }],
            },
            cx,
        );
        let review = app.answer_agent(&Request::Review, cx);
        (hello, mark, review, app.marks.is_empty())
    });
    let (hello, mark, review, unmarked) = answers;
    assert!(
        matches!(&hello, Response::State(state)
            if state.remote.as_deref() == Some("build-box")),
        "{hello:?}"
    );
    for refused in [mark, review] {
        assert!(
            matches!(&refused, Response::Error { message }
                if message.contains("SSH host build-box")),
            "{refused:?}"
        );
    }
    assert!(unmarked, "a refused mark leaves no mark behind");
}

/// A window still on the source chooser scans the root an agent names:
/// the request is explicit, and the chooser would otherwise reopen and
/// leave the agent waiting on a scan that never starts.
#[gpui_kit::test]
fn an_agent_scan_leaves_the_chooser(cx: &mut TestAppContext) {
    use disktree_link::{Request, ScanOptionsRequest};

    cx.update(init);
    let temp = fixture();
    let (view, cx) =
        cx.add_window_view(|_, cx| Disktree::choose(options(), 3, None, cx));
    cx.run_until_parked();
    update(&view, cx, |app, cx| {
        assert!(app.awaiting_root);
        app.answer_agent(
            &Request::Scan {
                root: temp.path().to_path_buf(),
                options: ScanOptionsRequest::default(),
            },
            cx,
        );
        assert!(!app.awaiting_root);
        assert!(!app.volumes_open, "the chooser is closed");
        assert!(app.scan.is_some(), "the agent's root is being scanned");
        assert_eq!(app.root_path, temp.path());
    });
    finish_scan(&view, cx);
}

/// UI removal cannot bypass the same capacity check used by MCP.
#[gpui_kit::test]
fn removal_capacity_limit_blocks_the_entire_ui_selection(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.marks.toggle(
            disktree_core::removal::Target {
                path: temp.path().join("junk"),
                bytes: u64::MAX / 4,
                is_dir: true,
                hidden: false,
            },
            app.path_style(),
        );
        app.screen = Screen::Review;
        app.removal_mode = RemovalMode::Permanent;
        app.begin_removal(cx);
        assert_eq!(app.screen, Screen::Review);
        assert!(app.run.is_none());
        assert!(
            app.notice()
                .as_ref()
                .is_some_and(|(text, _)| text.contains("limit"))
        );
        assert_eq!(app.marks.len(), 1);
    });
    assert!(temp.path().join("junk/blob.bin").exists());
    assert!(temp.path().join("keep/notes.txt").exists());
    draw(cx);
}

/// Reconnecting MCP changes the relay identity but never moves the window,
/// imports another session's scans, or loses the desktop's marked paths.
#[gpui_kit::test]
fn desktop_mcp_reconnect_keeps_the_tree_and_marks(cx: &mut TestAppContext) {
    use disktree_link::mcp_stream::{self, Stream};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    async fn rpc(io: &mut BufReader<Stream>, message: Value) -> Value {
        io.get_mut()
            .write_all(format!("{message}\n").as_bytes())
            .await
            .expect("write MCP");
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            io.read_line(&mut line),
        )
        .await
        .expect("answer in time")
        .expect("read MCP");
        serde_json::from_str(&line).expect("JSON MCP answer")
    }

    cx.update(init);
    let temp = fixture();
    let root = temp.path().to_path_buf();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let sockets = socket_dir();
    #[cfg(not(windows))]
    let command_path = sockets.path().join("desktop-link.sock");
    #[cfg(windows)]
    let command_path = PathBuf::from(format!(
        r"\\.\pipe\pwrdisk-mcp-reconnect-{}",
        sockets
            .path()
            .file_name()
            .expect("socket dir name")
            .to_string_lossy()
    ));
    let listener =
        disktree_link::Listener::bind_at(&command_path).expect("UI backend");
    update(&view, cx, |app, cx| app.attach_agent(listener, cx));
    let tree = read(&view, cx, |app| app.tree.clone().expect("tree"));
    let client_root = root.clone();
    let client = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("client runtime");
        runtime.block_on(async {
            for (generation, relay_version) in ["0.12.0", "0.13.0"].into_iter().enumerate() {
                let mut io = BufReader::new(mcp_stream::connect(
                    &mcp_stream::endpoint(&command_path),
                ).await.expect("MCP endpoint"));
                let ready = rpc(&mut io, json!({"transport_version":1,"relay_version":relay_version,"working_directory":client_root})).await;
                assert_eq!(ready["transport_version"], 1);
                let initialized = rpc(&mut io, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":"2025-06-18","capabilities":{},
                    "clientInfo":{"name":"reconnect-fixture","version":"1"}
                }})).await;
                let meta = &initialized["result"]["_meta"]["com.pwrdrvr.pwrdisk/interface"];
                assert_eq!(meta["owner"], "desktop");
                assert_eq!(meta["relayVersion"], relay_version);
                assert_eq!(meta["desktopVersion"], env!("CARGO_PKG_VERSION"));
                assert_eq!(meta["pathBase"], json!(client_root));
                io.get_mut().write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.expect("initialized");
                let tools = rpc(&mut io, json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
                assert!(tools["result"]["tools"].as_array().expect("tools").iter().any(|tool| tool["name"] == "pwrdisk_mark"));
                if generation == 0 {
                    let marked = rpc(&mut io, json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
                        "name":"pwrdisk_mark","arguments":{"paths":["junk"]}
                    }})).await;
                    assert_ne!(marked["result"]["isError"], true, "{marked}");
                }
                let status = rpc(&mut io, json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
                    "name":"pwrdisk_status","arguments":{}
                }})).await;
                assert!(status["result"]["content"].to_string().contains("Marked: 1"), "{status}");
            }
        });
    });
    for _ in 0..800 {
        update(&view, cx, |app, cx| {
            app.poll_agent_once(cx);
        });
        if client.is_finished() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(client.is_finished(), "MCP client must not block the UI");
    client.join().expect("MCP client");
    read(&view, cx, |app| {
        assert!(std::sync::Arc::ptr_eq(
            &tree,
            app.tree.as_ref().expect("same tree")
        ));
        assert_eq!(app.marks.items().len(), 1);
        assert_eq!(app.marks.items()[0].path, root.join("junk"));
        assert_eq!(app.root_path, root);
    });
    assert!(root.join("junk/blob.bin").exists());
    draw(cx);
}

#[gpui_kit::test]
fn accessible_file_pages_reach_every_entry_and_share_safe_marks(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = removable_tempdir();
    for i in 0..235 {
        std::fs::write(
            temp.path().join(format!("Résumé 日本語-{i:03}.txt")),
            b"fixture",
        )
        .expect("file");
    }
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.file_list = true;
        app.selected = None;
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("file-row-99").is_some());
    assert!(cx.debug_bounds("file-row-100").is_none());
    click_on(cx, "file-next");
    assert_eq!(read(&view, cx, |app| app.selected.clone()), Some(vec![100]));
    press(cx, "pagedown");
    assert!(cx.debug_bounds("file-row-200").is_some());
    assert!(cx.debug_bounds("file-row-199").is_none());
    read(&view, cx, |app| {
        assert_eq!(app.file_entries().len(), 235);
        assert_eq!(app.selected.as_deref(), Some([200].as_slice()));
    });
    press(cx, "space c");
    read(&view, cx, |app| {
        assert_eq!(app.screen, Screen::Review);
        assert_eq!(app.marks.len(), 1);
        assert!(
            app.marks.items()[0]
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains("200")
        );
    });
    press(cx, "escape");
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 235);
}

#[gpui_kit::test]
fn accessible_file_navigation_uses_absolute_paths_and_filter(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.file_list = true;
        app.selected = Some(child_crumbs(app, &[], "junk"));
        cx.notify();
    });
    press(cx, "right down space");
    read(&view, cx, |app| {
        assert_eq!(app.current_path(), temp.path().join("junk"));
        assert!(
            app.marks.items()[0]
                .path
                .starts_with(temp.path().join("junk"))
        );
    });
    press(cx, "left / k e e p enter");
    read(&view, cx, |app| {
        assert_eq!(app.file_entries().len(), 1);
    });
}

fn paginated_fixture(count: usize) -> tempfile::TempDir {
    let temp = removable_tempdir();
    for index in 0..count {
        let prefix = if index < 150 { "match" } else { "other" };
        std::fs::write(
            temp.path().join(format!("{prefix}-{index:06}.txt")),
            b"fixture",
        )
        .expect("file");
    }
    temp
}

fn focus_file_list(view: &Entity<Disktree>, cx: &mut Window) {
    update(view, cx, |app, cx| {
        app.file_list = true;
        cx.notify();
    });
    draw(cx);
    let focus = view.read_with(cx, |app, _| app.file_focus.clone());
    cx.update(|window, cx| window.focus(&focus, cx));
}

#[gpui_kit::test]
fn accessible_list_review_rescan_preserves_keyboard_focus(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    focus_file_list(&view, cx);
    press(cx, "r");
    assert!(cx.debug_bounds("file-list").is_none());
    let root_focused =
        cx.update(|window, cx| view.read(cx).focus.is_focused(window));
    press(cx, "escape");
    assert!(read(&view, cx, |app| app.scan.is_none()), "Escape cancels");
    assert!(root_focused, "the persistent root owns scan keys");

    press(cx, "r");
    finish_scan(&view, cx);
    draw(cx);
    assert!(cx.debug_bounds("file-list").is_some());
    assert!(
        cx.update(|window, cx| { view.read(cx).file_focus.is_focused(window) })
    );
    assert!(temp.path().join("keep/notes.txt").exists());
}

#[gpui_kit::test]
fn accessible_list_review_sibling_navigation_tracks_page(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = paginated_fixture(235);
    let (view, cx) = view_over(temp.path(), cx);
    focus_file_list(&view, cx);
    update(&view, cx, |app, cx| app.select(Some(vec![99]), cx));
    // Tab traverses controls; n retains the shared sibling-navigation path.
    press(cx, "n");
    assert_eq!(read(&view, cx, |app| app.selected.clone()), Some(vec![100]));
    assert_eq!(read(&view, cx, |app| app.file_page), 1);
    assert!(cx.debug_bounds("file-row-100").is_some());
    assert!(cx.debug_bounds("file-row-99").is_none());
    let marked = read(&view, cx, |app| app.path_at(&[100]).unwrap());
    press(cx, "space shift-n");
    assert_eq!(read(&view, cx, |app| app.selected.clone()), Some(vec![99]));
    assert_eq!(read(&view, cx, |app| app.file_page), 0);
    assert!(cx.debug_bounds("file-row-99").is_some());
    assert!(read(&view, cx, |app| {
        app.marks.contains(&marked, app.path_style())
    }));
    assert!(marked.exists(), "marking never removes the file");
}

#[gpui_kit::test]
fn accessible_list_review_previous_uses_filtered_page(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = paginated_fixture(450);
    let (view, cx) = view_over(temp.path(), cx);
    focus_file_list(&view, cx);
    press(cx, "down pagedown pagedown pagedown pagedown");
    assert_eq!(read(&view, cx, |app| app.file_page), 4);
    press(cx, "/");
    cx.simulate_input("match");
    cx.run_until_parked();
    press(cx, "enter");
    assert_eq!(read(&view, cx, |app| app.file_entries().len()), 150);
    assert!(cx.debug_bounds("file-row-100").is_some());
    click_on(cx, "file-previous");
    assert_eq!(read(&view, cx, |app| app.file_page), 0);
    assert!(cx.debug_bounds("file-row-0").is_some());
    assert!(cx.debug_bounds("file-row-100").is_none());
}

#[gpui_kit::test]
fn accessible_list_review_previous_uses_shrunken_marks_page(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = paginated_fixture(4801);
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        for index in 0..4801 {
            let target = app.target_at(&[index]).expect("file");
            app.marks.toggle(target, app.path_style());
        }
        app.review_page = 4;
        app.open_review(cx);
    });
    draw(cx);
    // Removing marks leaves one row on the effective last page, so the
    // real Previous button remains visible without scrolling 1,200 rows.
    update(&view, cx, |app, cx| {
        let keep = app.marks.items()[..1201].to_vec();
        app.marks.clear();
        for target in keep {
            app.marks.toggle(target, app.path_style());
        }
        cx.notify();
    });
    draw(cx);
    assert_eq!(read(&view, cx, |app| app.marks.len()), 1201);
    click_on(cx, "review-previous");
    assert_eq!(read(&view, cx, |app| app.review_page), 0);
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 4801);
}

#[gpui_kit::test]
fn accessible_list_review_noop_navigation_preserves_page(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = paginated_fixture(235);
    std::fs::create_dir(temp.path().join("nested")).expect("directory");
    std::fs::write(temp.path().join("nested/child.txt"), b"x").expect("file");
    let (view, cx) = view_over(temp.path(), cx);
    focus_file_list(&view, cx);
    let selected = update(&view, cx, |app, cx| {
        let selected = child_crumbs(app, &[], "other-000150.txt");
        assert_eq!(selected, [150]);
        app.file_page = 1;
        app.select(Some(selected.clone()), cx);
        selected
    });
    for key in ["enter", "right", "left", "backspace", "u"] {
        press(cx, key);
        assert_eq!(read(&view, cx, |app| app.file_page), 1, "{key}");
        assert_eq!(
            read(&view, cx, |app| app.selected.clone()),
            Some(selected.clone()),
            "{key}"
        );
        assert!(cx.debug_bounds("file-row-150").is_some(), "{key}");
    }
    update(&view, cx, |app, cx| {
        let nested = child_crumbs(app, &[], "nested");
        app.go_to(nested, cx);
    });
    draw(cx);
    assert_eq!(read(&view, cx, |app| app.file_page), 0);
    assert_eq!(
        read(&view, cx, Disktree::current_path),
        temp.path().join("nested")
    );
}

#[gpui_kit::test]
fn readable_progress_is_throttled_but_errors_and_completion_are_immediate(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.start_scan(cx);
        app.progress.files = 100;
        let first = app.accessibility_status();
        assert!(first.contains("100 files") && first.contains("indeterminate"));
        app.progress.files = 200;
        assert_eq!(app.accessibility_status(), first);
        app.accessible_progress.as_mut().unwrap().0 = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(3))
            .expect("test clock");
        assert!(app.accessibility_status().contains("200 files"));
        app.scan_error = Some("contrived scan error".into());
        assert!(app.accessibility_status().contains("contrived scan error"));
        app.cancel_scan(cx);
        assert!(app.scan.is_none() && app.progress.cancelled);
        app.scan_error = None;
        assert!(app.accessibility_status().contains("Scan cancelled"));
        app.progress.cancelled = false;
        app.progress.finished = true;
        assert!(app.accessibility_status().contains("Scan complete"));
    });
}

#[gpui_kit::test]
fn status_review_cancelled_widening_does_not_hide_the_active_screen(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(&temp.path().join("junk"), cx);
    update(&view, cx, |app, cx| {
        app.widen_to(temp.path().to_path_buf(), cx);
        app.cancel_scan(cx);
        app.open_review(cx);
        for (screen, checked, phase) in [
            (Screen::Review, false, "Review marked paths"),
            (
                Screen::Running,
                false,
                "Checking selection; nothing removed yet",
            ),
            (Screen::Running, true, "Removal running"),
            (Screen::Done, false, "Removal finished"),
        ] {
            app.screen = screen;
            app.run_checked = checked;
            let label = app.accessibility_status();
            assert!(label.starts_with(phase), "{label}");
            assert!(label.contains("Previous scan cancelled"), "{label}");
            app.scan_error = Some("contrived widening error".into());
            let label = app.accessibility_status();
            assert!(label.starts_with(phase), "{label}");
            assert!(label.contains("contrived widening error"), "{label}");
            app.scan_error = None;
        }
    });
    draw(cx);
    assert!(temp.path().join("junk/blob.bin").exists());
}

#[gpui_kit::test]
fn status_review_removal_completion_survives_its_background_rescan(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let keep = child_crumbs(app, &[], "keep");
        let notes = child_crumbs(app, &keep, "notes.txt");
        app.toggle_mark(&notes, cx);
        app.removal_mode = RemovalMode::Permanent;
        // Remove & rescan.
        app.rescan_after_removal = true;
    });
    inspect_raw(&view, cx);
    let epoch = update(&view, cx, |app, cx| {
        app.begin_removal(cx);
        assert_eq!(app.screen, Screen::Running, "{:?}", app.notice());
        app.run_epoch
    });
    let mut status = None;
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        status = update(&view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            (app.screen == Screen::Done).then(|| {
                assert!(app.is_indexing(), "completion starts a refresh");
                app.accessibility_status()
            })
        });
        if status.is_some() {
            break;
        }
    }
    let status = status.expect("removal completes");
    assert!(status.starts_with("Removal finished"), "{status}");
    assert!(status.contains("Background scan"), "{status}");
    assert!(!status.contains("Escape cancels"), "{status}");
    finish_scan(&view, cx);
    draw(cx);
    assert!(!temp.path().join("keep/notes.txt").exists());
    assert!(temp.path().join("junk/blob.bin").exists());
}

/// Run a contrived permanent removal of `names`, each under the root, to
/// its Done screen.
fn remove_now(view: &Entity<Disktree>, cx: &mut Window, names: &[&str]) {
    update(view, cx, |app, cx| {
        for name in names {
            let crumbs = app
                .crumbs_for_path(&app.root_path.join(name))
                .expect("in the tree");
            app.toggle_mark(&crumbs, cx);
        }
        app.removal_mode = RemovalMode::Permanent;
    });
    inspect_raw(view, cx);
    let epoch = update(view, cx, |app, cx| {
        app.begin_removal(cx);
        assert_eq!(app.screen, Screen::Running, "{:?}", app.notice());
        app.run_epoch
    });
    // This waits for real filesystem work, outside GPUI's test clock.
    // The two-second loop expired on the hosted Windows ARM runner while
    // its worker was still running. Keep a wall-clock limit for hangs.
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let done = update(view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            app.screen == Screen::Done
        });
        if done {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the removal did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Cargo writes a cache tag into every `target` directory. Review once
/// read that tag as an opaque cache: it switched to Cache cleanup, and
/// Permanent refused `target/debug/deps` with "no raw deletion
/// fallback". Build output is an ordinary removal in every mode.
#[gpui_kit::test]
fn a_cargo_build_is_an_ordinary_removal(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let build = temp.path().join("checkout/target");
    for (path, text) in [
        ("checkout/Cargo.toml", "[workspace]\n"),
        ("checkout/src/main.rs", "fn main() {}\n"),
        (
            "checkout/target/CACHEDIR.TAG",
            concat!(
                "Signature: 8a477f597d28d172789f06886806bc55\n",
                "# This file is a cache directory tag created by cargo.\n",
                "# For information about cache directory tags see ",
                "https://bford.info/cachedir/\n",
            ),
        ),
        ("checkout/target/.rustc_info.json", "{}"),
        ("checkout/target/debug/deps/libapp.rlib", "rlib"),
        (
            "checkout/target/debug/incremental/app-1/s-1/dep-graph.bin",
            "g",
        ),
    ] {
        let file = temp.path().join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).unwrap();
        std::fs::write(file, text).unwrap();
    }
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        for name in ["debug/deps", "debug/incremental"] {
            let crumbs =
                app.crumbs_for_path(&build.join(name)).expect("in the tree");
            app.toggle_mark(&crumbs, cx);
        }
        let before = app.removal_mode;
        app.open_review(cx);
        assert_eq!(app.removal_mode, before, "Review keeps the user's mode");
        app.removal_mode = RemovalMode::Permanent;
    });
    inspect_raw(&view, cx);
    let epoch = update(&view, cx, |app, cx| {
        app.begin_removal(cx);
        assert_eq!(app.screen, Screen::Running, "{:?}", app.notice());
        app.run_epoch
    });
    draw(cx);
    let mut done = false;
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        done = update(&view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            app.screen == Screen::Done
        });
        if done {
            break;
        }
    }
    assert!(done, "the removal finished");
    read(&view, cx, |app| {
        let totals = app.run_list.totals();
        assert_eq!(totals.failed, 0, "{:?}", app.notice());
    });
    assert!(!build.join("debug/deps").exists());
    assert!(!build.join("debug/incremental").exists());
    assert!(build.join("CACHEDIR.TAG").exists(), "only marks go");
    assert!(temp.path().join("checkout/src/main.rs").exists());
}

/// The run's list is on screen from Removing's first frame, says what
/// each item is, and stays on Done, every item checked off, rather than
/// only the names of what already went.
#[gpui_kit::test]
fn removal_plan_captures_the_scan_accounting_options(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    mark_paths(&view, cx, &[temp.path().join("junk")]);
    update(&view, cx, |app, _| {
        app.options.apparent_size = true;
        app.options.apfs_clone_metadata = false;
        app.options.dedup_hardlinks = false;
        app.options.threads.max_threads = 2;
        let captured = app.selection_plan();
        assert_eq!(
            serde_json::to_value(&captured.scan_options).expect("plan"),
            serde_json::to_value(&app.options).expect("scan"),
        );
        app.options = ScanOptions::default();
        assert!(captured.scan_options.apparent_size);
        assert!(!captured.scan_options.apfs_clone_metadata);
        assert!(!captured.scan_options.dedup_hardlinks);
        assert_eq!(captured.scan_options.threads.max_threads, 2);
    });
}

#[gpui_kit::test]
fn the_removal_list_stays_on_screen_from_start_to_done(
    cx: &mut TestAppContext,
) {
    use crate::run_list::Status;
    cx.update(init);
    let temp = fixture();
    // This test exercises ordinary raw removal. Cache removal is covered
    // separately and must go through an owner preview.
    let build_output = temp.path().join("target/debug/deps");
    std::fs::create_dir_all(build_output.parent().expect("build profile"))
        .expect("build output parent");
    std::fs::rename(temp.path().join(".cache"), &build_output)
        .expect("ordinary removal fixture");
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        for name in ["target/debug/deps", "junk/deeper"] {
            let crumbs = app
                .crumbs_for_path(&app.root_path.join(name))
                .expect("in the tree");
            app.toggle_mark(&crumbs, cx);
        }
        app.removal_mode = RemovalMode::Permanent;
    });
    inspect_raw(&view, cx);
    let epoch = update(&view, cx, |app, cx| {
        app.begin_removal(cx);
        assert_eq!(app.screen, Screen::Running, "{:?}", app.notice());
        app.run_epoch
    });
    draw(cx);
    // Until the worker reports Start, every row waits and no row claims
    // to be removing anything. The current index is only the next target.
    assert!(cx.debug_bounds("run-checking").is_some());
    assert!(cx.debug_bounds("run-progress").is_none());
    assert!(cx.debug_bounds("run-list").is_some());
    assert!(cx.debug_bounds("run-row-0").is_some());
    assert!(cx.debug_bounds("run-row-1").is_some());
    assert!(cx.debug_bounds("run-summary").is_some());
    update(&view, cx, |app, _| {
        let items = &app.run_list.items;
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|item| item.status == Status::Waiting));
        assert_eq!(app.run_list.current(), Some(0));
        let output = items
            .iter()
            .find(|item| item.target.path == build_output)
            .expect("the build output is listed");
        assert_eq!(output.kind(), Some("build output"), "and says why");
        assert_eq!(output.target.bytes, 300_000);
    });

    let mut finished = false;
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        finished = update(&view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            app.screen == Screen::Done
        });
        if finished {
            break;
        }
    }
    assert!(finished, "the removal finished");
    draw(cx);
    assert!(
        cx.debug_bounds("run-row-0").is_some(),
        "Done keeps the list"
    );
    assert!(cx.debug_bounds("run-row-1").is_some());
    update(&view, cx, |app, _| {
        assert!(
            app.run_list
                .items
                .iter()
                .all(|item| item.status == Status::Removed),
            "every item is checked off"
        );
        let totals = app.run_list.totals();
        assert_eq!((totals.removed, totals.failed), (2, 0));
        assert_eq!(totals.reported_done, 400_000);
    });
    assert!(!build_output.exists());
    assert!(temp.path().join("target/debug").exists());
    assert!(temp.path().join("keep/notes.txt").exists());
}

/// Review draws its rows as Removing does: a deep path is shortened from
/// the middle onto one line, so its row is as tall as a short one's, and
/// the row says why the path is listed.
#[gpui_kit::test]
fn review_rows_shorten_deep_paths_and_say_why(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    // Keep the descriptive badge independent of the host's temp location.
    let deep: PathBuf = std::iter::once("tmp".to_owned())
        .chain((0..30).map(|level| format!("nested-directory-{level:02}")))
        .collect();
    let file = temp.path().join(&deep).join("leaf.bin");
    std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    std::fs::write(&file, vec![b'x'; 5_000]).expect("write");
    let (view, cx) = view_over(temp.path(), cx);
    mark_paths(&view, cx, &[temp.path().join(".cache"), file.clone()]);
    update(&view, cx, |app, cx| {
        app.screen = Screen::Review;
        cx.notify();
    });
    draw(cx);
    let rows: Vec<_> = (0..2)
        .map(|index| {
            let selector: &'static str =
                Box::leak(format!("review-row-{index}").into_boxed_str());
            cx.debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} is drawn"))
        })
        .collect();
    assert_eq!(
        rows[0].size.height, rows[1].size.height,
        "the deep path does not wrap: {rows:?}"
    );
    // The cache is regenerable; the plain file retains its temporary location.
    assert!(cx.debug_bounds("review-kind-0").is_some(), "a kind chip");
    assert!(cx.debug_bounds("review-kind-1").is_some(), "temporary data");
    // What each mark is was read once: a later frame walks no directory.
    crate::marks::work::reset();
    update(&view, cx, |_, cx| cx.notify());
    draw(cx);
    assert!(crate::marks::work::RENDERS.get() > 0, "it drew again");
    assert_eq!(
        crate::marks::work::RESOLUTION.get(),
        0,
        "and walked nothing"
    );
    let folder = read(&view, cx, |app| {
        crate::run_view::folder_line(app, &file, 40)
    });
    assert!(folder.contains('\u{2026}'), "{folder}");
    assert!(folder.ends_with("nested-directory-29"), "{folder}");
}

/// A long run scrolls with the item in hand, as the live log follows its
/// newest line: scrolling it out of view pauses that and shows the pill,
/// and the pill follows again.
#[gpui_kit::test]
fn the_removal_list_follows_the_item_in_hand_like_the_live_log(
    cx: &mut TestAppContext,
) {
    use crate::run_list::{Item, RunList, Status};
    use crate::run_view::focus_place;
    use std::cmp::Ordering;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let path = |index: usize| temp.path().join(format!("dir-{index:03}"));
    update(&view, cx, |app, cx| {
        app.run_list = RunList::new(
            (0..80)
                .map(|index| Item {
                    target: disktree_core::removal::Target {
                        path: path(index),
                        bytes: 1_000,
                        is_dir: true,
                        hidden: false,
                    },
                    category: disktree_core::classify::Category::Other,
                    // Every other row has a kind chip, so rows differ in
                    // what they hold.
                    reclaim: (index % 2 == 1).then_some(
                        disktree_core::classify::Reclaim::BuildOutput,
                    ),
                    private: None,
                    entries: None,
                    partial: 0,
                    status: Status::Waiting,
                })
                .collect(),
        );
        app.screen = Screen::Running;
        app.run_checked = true;
        cx.notify();
    });
    draw(cx);
    // Every row spans the list, whatever it holds, so its size and status
    // lanes line up with the rows around it. A virtualized row is only as
    // wide as its content unless it says otherwise.
    let list = cx.debug_bounds("run-list").expect("the list");
    for index in ["run-row-0", "run-row-1"] {
        let row = cx.debug_bounds(index).expect("a row");
        assert!(
            row.size.width >= list.size.width - px(4.),
            "{index} is {:?} wide in a {:?} list",
            row.size.width,
            list.size.width
        );
    }
    let place =
        |cx: &mut Window, view: &Entity<Disktree>| read(view, cx, focus_place);
    assert_eq!(place(cx, &view), Some(Ordering::Equal), "row 0 shows");
    let settle = |cx: &mut Window, view: &Entity<Disktree>, upto| {
        update(view, cx, |app, cx| {
            app.update_follow();
            for index in 0..upto {
                if app.run_list.settle(&path(index), &Ok(())).is_some() {
                    app.scroll_to_focus();
                }
            }
            cx.notify();
        });
        draw(cx);
        draw(cx);
    };

    // Most of the way down: the list went with it.
    settle(cx, &view, 60);
    assert_eq!(read(&view, cx, |app| app.run_list.current()), Some(60));
    assert_eq!(place(cx, &view), Some(Ordering::Equal), "row 60 shows");
    assert!(cx.debug_bounds("run-row-60").is_some(), "and is drawn");
    // Only the rows in view are built, however long the run.
    assert!(cx.debug_bounds("run-row-0").is_none(), "row 0 is not");
    assert!(cx.debug_bounds("follow-removal").is_none());

    // Scrolled back to the top, away from it: following pauses, the pill
    // shows, and the list stays where it was put.
    let list = cx.debug_bounds("run-list").expect("the list");
    cx.simulate_event(gpui_kit::ScrollWheelEvent {
        position: list.center(),
        delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(
            px(0.),
            px(100_000.),
        )),
        ..Default::default()
    });
    draw(cx);
    settle(cx, &view, 65);
    assert!(!read(&view, cx, |app| app.run_list.follow), "paused");
    assert_eq!(place(cx, &view), Some(Ordering::Greater));
    assert!(cx.debug_bounds("follow-removal").is_some(), "the pill");

    // The pill follows again.
    click_on(cx, "follow-removal");
    draw(cx);
    assert!(read(&view, cx, |app| app.run_list.follow));
    assert_eq!(place(cx, &view), Some(Ordering::Equal), "row 65 shows");
    assert!(cx.debug_bounds("follow-removal").is_none());
}

#[gpui_kit::test]
fn a_removal_leaves_what_went_in_the_tree_as_removed_and_counts_it(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    // Stand in the directory that is about to lose a child.
    update(&view, cx, |app, cx| {
        let junk = app
            .crumbs_for_path(&temp.path().join("junk"))
            .expect("junk");
        app.go_to(junk, cx);
    });
    let (scan, before) = read(&view, cx, |app| {
        (
            app.scan_epoch,
            app.tree.as_ref().expect("a tree").root().bytes,
        )
    });

    remove_now(&view, cx, &["junk/deeper"]);
    assert!(read(&view, cx, |app| app.scan.is_none()), "no rescan");
    draw(cx);
    let deeper = temp.path().join("junk/deeper");
    update(&view, cx, |app, _| {
        let root = app.tree.as_ref().expect("a tree").root();
        assert_eq!(root.bytes, before, "the scan's figures stay");
        assert!(app.crumbs_for_path(&deeper).is_some(), "and so does it");
        assert!(app.was_removed(&deeper));
        assert_eq!(app.current_path(), temp.path().join("junk"));
        assert!(
            app.prepare().tiles.iter().any(|tile| tile.removed),
            "it is drawn as removed"
        );
        let cohorts = app.ledger.since(app.scans_done);
        assert_eq!(app.scan_epoch, scan);
        assert_eq!(cohorts.len(), 1);
        assert_eq!(cohorts[0].removed, 1);
        assert_eq!(cohorts[0].reported, 100_000);
        assert!(cohorts[0].observed().is_some(), "free space is measured");
    });
    assert!(cx.debug_bounds("removal-ledger").is_some(), "Done lists it");

    // The inspector offers no mark for it, and says why.
    update(&view, cx, |app, cx| {
        app.screen = Screen::Explore;
        app.selected = app.crumbs_for_path(&deeper);
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("inspector-mark").is_none());
    update(&view, cx, |app, cx| {
        app.selected = app.crumbs_for_path(&temp.path().join("junk/blob.bin"));
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("inspector-mark").is_some(), "its neighbour");

    update(&view, cx, |app, cx| {
        // What went cannot be marked again.
        let crumbs = app.crumbs_for_path(&deeper).expect("still drawn");
        app.toggle_mark(&crumbs, cx);
        assert!(app.marks.is_empty());
        let notice = app.notice().map(|(text, _)| text);
        assert!(notice.is_some_and(|text| text.contains("was removed")));
        // Its directory can, for what is left in it.
        let junk = app.crumbs_for_path(&temp.path().join("junk")).unwrap();
        let listed = app.node_at(&junk).unwrap().bytes;
        app.toggle_mark(&junk, cx);
        assert_eq!(app.marks.items()[0].bytes, listed - 100_000);
        app.toggle_mark(&junk, cx);
        assert!(app.marks.is_empty());
    });

    // A second batch, still without a scan: two rows and a total.
    remove_now(&view, cx, &["keep"]);
    draw(cx);
    let totals = read(&view, cx, |app| {
        assert!(app.was_removed(&temp.path().join("keep/notes.txt")));
        crate::ledger::Ledger::totals(app.ledger.since(app.scans_done))
    })
    .expect("totals");
    assert_eq!(totals.count, 2);
    assert_eq!(totals.reported, 101_000);
    assert!(
        temp.path().join("junk/blob.bin").exists(),
        "neighbours stay"
    );

    update(&view, cx, |app, cx| {
        app.screen = Screen::Explore;
        // A scan started and stopped keeps the tree, and so the account.
        app.scan_epoch += 1;
        cx.notify();
    });
    draw(cx);
    assert!(
        cx.debug_bounds("freed-since-scan").is_some(),
        "the Disk section keeps the account"
    );

    // A rescan starts a new account and forgets what was removed.
    update(&view, cx, Disktree::start_scan);
    finish_scan(&view, cx);
    draw(cx);
    read(&view, cx, |app| {
        assert!(app.ledger.since(app.scans_done).is_empty());
        assert!(app.removed.is_empty());
        assert!(app.crumbs_for_path(&deeper).is_none(), "the disk now");
    });
    assert!(cx.debug_bounds("freed-since-scan").is_none());
}

#[gpui_kit::test]
fn removing_a_directory_after_part_of_it_counts_only_the_rest(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    remove_now(&view, cx, &["junk/deeper"]);
    update(&view, cx, |app, cx| {
        app.screen = Screen::Explore;
        cx.notify();
    });
    remove_now(&view, cx, &["junk"]);
    read(&view, cx, |app| {
        let cohorts = app.ledger.since(app.scans_done);
        assert_eq!(cohorts.len(), 2);
        let rest = cohorts[1].reported;
        assert!(
            cohorts[1].private.is_none_or(|private| private <= rest),
            "{:?} private of {rest} reported",
            cohorts[1].private
        );
        let totals = crate::ledger::Ledger::totals(cohorts).unwrap();
        assert!(totals.private.is_none_or(|p| p <= totals.reported));
    });
}

#[gpui_kit::test]
fn enclosing_removal_preserves_scanned_bytes_in_marks_and_agent_reports(
    cx: &mut TestAppContext,
) {
    use disktree_link::{FindRequest, Request, Response};

    cx.update(init);
    #[cfg(unix)]
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    #[cfg(not(unix))]
    let temp = tempfile::tempdir().unwrap();
    for (directory, bytes) in [("a", 40), ("a/b", 40), ("a/b/c", 20)] {
        let path = temp.path().join(directory);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("payload"), vec![b'x'; bytes]).unwrap();
    }
    let (view, cx) = view_over(temp.path(), cx);
    remove_now(&view, cx, &["a/b/c"]);
    remove_now(&view, cx, &["a/b"]);
    update(&view, cx, |app, cx| {
        app.screen = Screen::Explore;
        let a = temp.path().join("a");
        let crumbs = app.crumbs_for_path(&a).unwrap();
        app.toggle_mark(&crumbs, cx);
        assert_eq!(app.marks.items()[0].bytes, 40);
        let Response::Listing(listing) = app.answer_agent(
            &Request::Ls {
                path: a.clone(),
                limit: 10,
                by: disktree_link::Rank::Size,
            },
            cx,
        ) else {
            panic!("listing")
        };
        assert_eq!(listing.entry.removed_bytes, 60);
        let Response::Found(found) = app.answer_agent(
            &Request::Find(FindRequest {
                name: Some("a".into()),
                kind: "dir".into(),
                limit: 10,
                ..FindRequest::default()
            }),
            cx,
        ) else {
            panic!("search")
        };
        let hit = found.matches.iter().find(|hit| hit.path == a).unwrap();
        assert_eq!(hit.entry.removed_bytes, 60);
        // Metric changes refresh marks from the unchanged scanned tree.
        app.toggle_metric(cx);
        assert_eq!(app.marks.items()[0].bytes, 40);
    });
    draw(cx);
    assert_eq!(
        std::fs::read(temp.path().join("a/payload")).unwrap().len(),
        40
    );
    assert!(!temp.path().join("a/b").exists());
}

#[gpui_kit::test]
fn an_agent_listing_says_what_was_removed_since_the_scan(
    cx: &mut TestAppContext,
) {
    use disktree_link::{FindRequest, Request, Response};
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let root = temp.path().to_path_buf();
    let ask = |request: Request, cx: &mut Window| {
        update(&view, cx, |app, cx| app.answer_agent(&request, cx))
    };
    // Before any removal, nothing says removed.
    let Response::Listing(before) = ask(
        Request::Ls {
            path: root.clone(),
            limit: 10,
            by: disktree_link::Rank::Size,
        },
        cx,
    ) else {
        panic!("a listing");
    };
    assert!(
        before
            .children
            .iter()
            .all(|child| !child.removed && child.removed_bytes == 0)
    );

    remove_now(&view, cx, &["junk/deeper"]);
    let Response::Listing(listing) = ask(
        Request::Ls {
            path: root.clone(),
            limit: 10,
            by: disktree_link::Rank::Size,
        },
        cx,
    ) else {
        panic!("a listing");
    };
    let junk = listing
        .children
        .iter()
        .find(|child| child.name == "junk")
        .expect("junk is still listed");
    assert!(!junk.removed);
    assert_eq!(junk.removed_bytes, 100_000, "part of it went");
    assert_eq!(listing.entry.removed_bytes, 100_000, "and so of the root");
    let keep = listing.children.iter().find(|c| c.name == "keep").unwrap();
    assert!(
        !keep.removed && keep.removed_bytes == 0,
        "neighbours say nothing"
    );

    let Response::Listing(inside) = ask(
        Request::Ls {
            path: root.join("junk"),
            limit: 10,
            by: disktree_link::Rank::Size,
        },
        cx,
    ) else {
        panic!("a listing");
    };
    let deeper = inside.children.iter().find(|c| c.name == "deeper").unwrap();
    assert!(deeper.removed, "it went whole");
    assert_eq!(deeper.removed_bytes, 0);

    let Response::Found(found) = ask(
        Request::Find(FindRequest {
            kind: "any".into(),
            name: Some("deeper".into()),
            limit: 5,
            ..FindRequest::default()
        }),
        cx,
    ) else {
        panic!("matches");
    };
    let hit = found
        .matches
        .iter()
        .find(|hit| hit.path == root.join("junk/deeper"))
        .expect("still found");
    assert!(hit.entry.removed);

    // An estimate over what went, or around it, would price space already
    // gone: it asks for a rescan instead.
    for path in [root.join("junk/deeper"), root.join("junk")] {
        let answer = ask(
            Request::Estimate {
                paths: vec![path],
                peer_scope: None,
                peer_limit: 0,
            },
            cx,
        );
        assert!(
            matches!(&answer, Response::Error { message } if message.contains("rescan")),
            "{answer:?}"
        );
    }

    // A rescan sees the disk as it is, and nothing is flagged.
    update(&view, cx, Disktree::start_scan);
    finish_scan(&view, cx);
    let Response::Listing(after) = ask(
        Request::Ls {
            path: root.join("junk"),
            limit: 10,
            by: disktree_link::Rank::Size,
        },
        cx,
    ) else {
        panic!("a listing");
    };
    assert!(after.children.iter().all(|c| c.name != "deeper"));
    assert_eq!(after.entry.removed_bytes, 0);
}

#[gpui_kit::test]
fn what_was_removed_stays_removed_across_a_metric_change(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    remove_now(&view, cx, &["junk/deeper"]);
    let junk = temp.path().join("junk");
    update(&view, cx, |app, cx| {
        app.screen = Screen::Explore;
        let crumbs = app.crumbs_for_path(&junk).unwrap();
        app.toggle_mark(&crumbs, cx);
        // Size | Files reorders the tree and re-reads every mark's size.
        app.toggle_metric(cx);
        app.toggle_metric(cx);
    });
    read(&view, cx, |app| {
        assert!(app.was_removed(&junk.join("deeper")));
        let crumbs = app.crumbs_for_path(&junk).unwrap();
        let listed = app.node_at(&crumbs).unwrap().bytes;
        assert_eq!(
            app.marks.items()[0].bytes,
            listed - 100_000,
            "a mark around it still leaves it out"
        );
    });
}

#[gpui_kit::test]
fn status_review_widening_announces_each_in_flight_root_immediately(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let inner = temp.path().join("junk/deeper");
    let (view, cx) = view_over(&inner, cx);
    update(&view, cx, |app, cx| {
        for target in [temp.path().join("junk"), temp.path().to_path_buf()] {
            app.widen_to(target.clone(), cx);
            assert_eq!(app.root_path, inner, "the old tree stays usable");
            assert_eq!(app.scan_root, target);
            let status = app.accessibility_status();
            assert!(
                status.starts_with(&format!("Scanning {}.", target.display())),
                "{status}"
            );
            app.progress.files = 500;
            assert_eq!(app.accessibility_status(), status, "counts sampled");
        }
        app.cancel_scan(cx);
        assert!(app.accessibility_status().starts_with("Scan cancelled"));
    });
    draw(cx);
    assert!(inner.join("more.bin").exists());
}

#[gpui_kit::test]
fn source_tab_traversal_stays_in_the_modal_and_escape_restores_origin(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    press(cx, "tab");
    let origin = cx
        .update(|window, cx| window.focused(cx))
        .expect("control focus");
    let root_focus = read(&view, cx, |app| app.focus.clone());
    assert!(!cx.update(|window, _| root_focus.is_focused(window)));
    for ssh in [false, true] {
        update(&view, cx, |app, cx| {
            app.open_volumes(cx);
            app.volumes = vec![Volume {
                point: temp.path().into(),
                device: None,
                space: None,
            }];
            app.volumes_loading = false;
            app.picker_ssh = ssh;
        });
        draw(cx);
        assert_eq!(cx.debug_bounds("source-host").is_some(), ssh);
        let (host, path) = view.read_with(cx, |app, cx| {
            use gpui_kit::Focusable as _;
            (
                app.picker_host.as_ref().unwrap().read(cx).focus_handle(cx),
                app.picker_path.as_ref().unwrap().read(cx).focus_handle(cx),
            )
        });
        let roots = read(&view, cx, |app| app.source_roots_focus.clone());
        let mut saw_roots = false;
        let mut saw_host = false;
        let mut saw_path = false;
        for key in ["tab", "shift-tab"] {
            for _ in 0..24 {
                press(cx, key);
                saw_roots |= cx.update(|window, _| roots.is_focused(window));
                saw_host |= cx.update(|window, _| host.is_focused(window));
                saw_path |= cx.update(|window, _| path.is_focused(window));
                let modal = read(&view, cx, |app| app.confirm_focus.clone());
                assert!(
                    cx.update(|window, cx| modal.contains_focused(window, cx))
                );
                assert!(read(&view, cx, |app| app.marks.is_empty()
                    && app.scan.is_none()));
            }
        }
        assert!(saw_roots, "the root list remains a tab stop");
        assert_eq!(saw_host, ssh, "only SSH mode shows the host field");
        assert_eq!(saw_path, !ssh, "Directory appears after a source is ready");
        press(cx, "escape");
        assert!(cx.update(|window, _| origin.is_focused(window)));
    }
}

#[gpui_kit::test]
fn help_focus_returns_to_the_originating_control(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    press(cx, "tab");
    let origin = cx
        .update(|window, cx| window.focused(cx))
        .expect("control focus");
    for dismissal in ["escape", "done", "backdrop"] {
        update(&view, cx, Disktree::open_help);
        draw(cx);
        press(cx, "tab shift-tab");
        match dismissal {
            "escape" => press(cx, "escape"),
            "done" => click_on(cx, "overlay-done"),
            _ => {
                let card = cx.debug_bounds("help-overlay").expect("card");
                let outside = card.origin - Point::new(px(8.), px(8.));
                cx.simulate_click(outside, gpui_kit::Modifiers::none());
                draw(cx);
            }
        }
        assert!(cx.update(|window, _| origin.is_focused(window)));
        assert!(read(&view, cx, |app| !app.show_help && app.marks.is_empty()));
    }
}

#[gpui_kit::test]
fn custom_menu_arrows_and_escape_leave_files_untouched(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, Disktree::toggle_app_menu);
    draw(cx);
    press(cx, "down down up");
    assert_eq!(read(&view, cx, |app| app.app_menu_index), 1);
    press(cx, "escape");
    assert!(read(&view, cx, |app| !app.app_menu_open && app.marks.is_empty()));
    assert!(temp.path().join("junk/blob.bin").exists());
}

#[gpui_kit::test]
fn custom_menu_enter_activates_the_named_safe_action(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let index = crate::app_menu::menus(crate::app_menu::Platform::Other)
        .into_iter()
        .flat_map(|menu| menu.items)
        .filter_map(|item| {
            if let gpui_kit::MenuItem::Action { name, .. } = item {
                Some(name)
            } else {
                None
            }
        })
        .position(|name| name == "Keyboard Shortcuts")
        .expect("safe menu action");
    update(&view, cx, |app, cx| {
        app.toggle_app_menu(cx);
        app.app_menu_index = index;
    });
    draw(cx);
    press(cx, "enter");
    assert!(read(&view, cx, |app| app.show_help
        && !app.app_menu_open
        && app.marks.is_empty()));
    press(cx, "escape");
    assert!(temp.path().join("junk/blob.bin").exists());
}

#[gpui_kit::test]
fn a_large_directory_keeps_zero_weight_files_reachable_in_bounded_pages(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = removable_tempdir();
    for index in 0..50_000 {
        std::fs::write(temp.path().join(format!("entry-{index:05}.txt")), [])
            .expect("empty fixture file");
    }
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.file_list = true;
        app.selected = None;
        app.file_step(1, cx);
        app.file_step(isize::MAX, cx);
    });
    draw(cx);
    assert!(cx.debug_bounds("file-row-49999").is_some());
    assert!(cx.debug_bounds("file-row-49899").is_none());
    read(&view, cx, |app| {
        assert_eq!(app.current().unwrap().children().len(), 50_000);
        assert_eq!(app.selected.as_deref(), Some([49_999].as_slice()));
        assert!(app.marks.is_empty());
    });
}

#[gpui_kit::test]
fn tab_reaches_file_navigation_without_changing_selection(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let navigation = read(&view, cx, |app| app.file_focus.clone());
    let selected = read(&view, cx, |app| app.selected.clone());
    let mut reached = false;
    // Each legend chip adds a tab stop alongside the platform's chrome
    // and navigation controls. Growing the inventory must not make this
    // reachability check depend on a fixed number of categories.
    let tab_budget = 16
        + disktree_core::classify::Category::LEGEND.len()
        + crate::palette::AGE_BUCKETS.len();
    for _ in 0..tab_budget {
        press(cx, "tab");
        if cx.update(|window, _| navigation.is_focused(window)) {
            reached = true;
            break;
        }
    }
    assert!(reached, "file navigation participates in the tab order");
    assert_eq!(read(&view, cx, |app| app.selected.clone()), selected);
}

/// Keyboard activation of Cancel must never authorize the marked removal.
#[gpui_kit::test]
fn focus_review_delete_cancel_enter_preserves_the_fixture(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.removal_mode = RemovalMode::Permanent;
        let junk = child_crumbs(app, &[], "junk");
        app.toggle_mark(&junk, cx);
        app.open_review(cx);
    });
    inspect_raw(&view, cx);
    draw(cx);
    let cancel_tabs = if crate::chrome::Platform::current()
        == crate::chrome::Platform::Windows
    {
        2
    } else {
        1
    };
    for activation in ["enter", "space"] {
        press(cx, "enter");
        for _ in 0..cancel_tabs {
            press(cx, "tab");
        }
        let keystroke = gpui_kit::Keystroke::parse(activation).unwrap();
        cx.simulate_event(gpui_kit::KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(gpui_kit::KeyUpEvent { keystroke });
        draw(cx);
        read(&view, cx, |app| {
            assert!(!app.confirm_open, "Cancel {activation} closes the alert");
            assert!(app.run.is_none(), "Cancel never starts removal");
            assert_eq!(app.screen, Screen::Review);
            assert_eq!(app.marks.len(), 1);
        });
        assert!(temp.path().join("junk/blob.bin").exists());
        assert!(temp.path().join("keep/notes.txt").exists());
    }
    press(cx, "enter");
    for _ in 0..(3 - cancel_tabs) {
        press(cx, "tab");
    }
    press(cx, "enter");
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Running);
    let epoch = read(&view, cx, |app| app.run_epoch);
    let mut finished = false;
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        finished = update(&view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            app.screen == Screen::Done
        });
        if finished {
            break;
        }
    }
    assert!(finished, "focused Delete completes the contrived removal");
    assert!(!temp.path().join("junk").exists());
    assert!(temp.path().join("keep/notes.txt").exists());
    read(&view, cx, |app| {
        assert!(app.scan.is_none(), "Delete alone does not rescan");
        let root = app.tree.as_ref().expect("a tree").root();
        assert!(root.child_named("junk").is_some(), "the tree keeps it");
        assert!(app.was_removed(&temp.path().join("junk")), "as removed");
    });
}

#[gpui_kit::test]
fn focus_review_source_cancel_enter_does_not_scan(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let epoch = read(&view, cx, |app| app.scan_epoch);
    // Supply only a contrived root, without starting host discovery.
    update(&view, cx, |app, cx| {
        app.volumes_open = true;
        app.volumes_loading = false;
        app.volumes = vec![Volume {
            point: temp.path().into(),
            device: None,
            space: None,
        }];
        app.focus_request = Some(crate::state::FocusTarget::Dialog);
        cx.notify();
    });
    draw(cx);
    let cancel_tabs = if crate::chrome::Platform::current()
        == crate::chrome::Platform::Windows
    {
        1
    } else {
        2
    };
    for _ in 0..cancel_tabs {
        press(cx, "shift-tab");
    }
    press(cx, "enter");
    read(&view, cx, |app| {
        assert!(!app.volumes_open, "Cancel closes the picker");
        assert!(app.scan.is_none());
        assert_eq!(app.scan_epoch, epoch, "Cancel does not accept a root");
        assert_eq!(app.root_path, temp.path());
    });
}

#[gpui_kit::test]
fn focus_review_escape_cancels_removal_before_background_scan(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(&temp.path().join("junk"), cx);
    update(&view, cx, |app, cx| {
        app.widen_to(temp.path().into(), cx);
        app.screen = Screen::Running;
        // No paths are removed: this checks delivery of the cancellation
        // request while a real, contrived widening scan is still active.
        app.run = Some(disktree_core::removal::spawn(
            disktree_core::removal::Plan::default(),
            RemovalMode::Permanent,
        ));
        cx.notify();
    });
    draw(cx);
    press(cx, "escape");
    read(&view, cx, |app| {
        assert!(app.scan.is_some(), "foreground Escape preserves the scan");
        assert!(
            app.notice().as_ref().is_some_and(
                |(text, _)| text == "stopping after the current item"
            )
        );
    });
    update(&view, cx, |app, cx| {
        app.run = None;
        app.cancel_scan(cx);
    });
    assert!(temp.path().join("junk/blob.bin").exists());
}

#[gpui_kit::test]
fn focus_review_escape_leaves_review_and_done_with_refresh_intact(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(&temp.path().join("junk"), cx);
    for screen in [Screen::Review, Screen::Done] {
        update(&view, cx, |app, cx| {
            app.widen_to(temp.path().into(), cx);
            app.screen = screen;
            cx.notify();
        });
        draw(cx);
        press(cx, "escape");
        read(&view, cx, |app| {
            assert_eq!(app.screen, Screen::Explore);
            assert!(
                app.scan.is_some(),
                "foreground Escape preserves the refresh"
            );
        });
        update(&view, cx, Disktree::cancel_scan);
    }
    assert!(temp.path().join("junk/blob.bin").exists());
}

fn cycle_back_to_focus(
    cx: &mut Window,
    target: &gpui_kit::FocusHandle,
    key: &str,
) {
    press(cx, key);
    for _ in 0..60 {
        if cx.update(|window, _| target.is_focused(window)) {
            return;
        }
        press(cx, key);
    }
    panic!("{key} traversal did not reach the navigation control");
}

#[gpui_kit::test]
fn focus_review_settings_panes_are_forward_and_reverse_tab_stops(
    cx: &mut TestAppContext,
) {
    use crate::settings::{Pane, SettingsWindow};
    cx.update(init);
    let (_view, cx) =
        cx.add_window_view(|_, cx| SettingsWindow::new(Pane::About, cx));
    draw(cx);
    for pane in Pane::ALL {
        click_on(cx, pane.nav_id());
        let target = cx
            .update(|window, cx| window.focused(cx))
            .expect("pane focus");
        cycle_back_to_focus(cx, &target, "tab");
        cycle_back_to_focus(cx, &target, "shift-tab");
    }
}

#[gpui_kit::test]
fn focus_review_application_menu_is_a_forward_and_reverse_tab_stop(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.chrome_pin = window_frames()
            .into_iter()
            .find(|(name, _)| *name == "GNOME, controls right")
            .map(|(_, frame)| frame);
        cx.notify();
    });
    draw(cx);
    click_on(cx, "app-menu-button");
    press(cx, "escape");
    let target = cx
        .update(|window, cx| window.focused(cx))
        .expect("menu trigger focus");
    cycle_back_to_focus(cx, &target, "tab");
    cycle_back_to_focus(cx, &target, "shift-tab");
    press(cx, "enter");
    assert!(read(&view, cx, |app| app.app_menu_open));
    press(cx, "escape");
    assert!(temp.path().join("junk/blob.bin").exists());
}

#[gpui_kit::test]
fn routing_review_search_escape_preserves_the_widening_scan(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(&temp.path().join("junk"), cx);
    for file_list in [false, true] {
        update(&view, cx, |app, cx| {
            app.file_list = file_list;
            app.widen_to(temp.path().into(), cx);
        });
        draw(cx);
        let epoch = read(&view, cx, |app| app.scan_epoch);
        press(cx, "/ b l o b");
        assert!(read(&view, cx, |app| app.find_open && app.find == "blob"));
        press(cx, "escape");
        read(&view, cx, |app| {
            assert!(!app.find_open, "Escape dismisses the foreground search");
            assert!(app.find.is_empty());
            assert!(app.scan.is_some(), "dismissing search preserves the scan");
            assert_eq!(app.scan_epoch, epoch);
            assert!(!app.progress.cancelled);
            assert!(app.tree().is_some());
        });
        press(cx, "escape");
        read(&view, cx, |app| {
            assert!(app.scan.is_none(), "the next Escape cancels the scan");
            assert!(app.progress.cancelled);
        });
    }
    assert!(temp.path().join("junk/blob.bin").exists());
}

#[gpui_kit::test]
fn routing_review_menu_escape_preserves_the_widening_scan(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(&temp.path().join("junk"), cx);
    for menu in ["crumb", "power", "application"] {
        update(&view, cx, |app, cx| {
            app.widen_to(temp.path().into(), cx);
            match menu {
                "crumb" => {
                    let deeper = child_crumbs(app, &[], "deeper");
                    app.open_crumb_menu(&deeper, cx);
                }
                "power" => {
                    app.cpu_threads = 8;
                    app.toggle_power_menu(cx);
                }
                _ => app.toggle_app_menu(cx),
            }
        });
        draw(cx);
        let epoch = read(&view, cx, |app| app.scan_epoch);
        press(cx, "escape");
        read(&view, cx, |app| {
            assert!(app.crumb_menu.is_none(), "{menu}");
            assert!(app.power_menu.is_none(), "{menu}");
            assert!(!app.app_menu_open, "{menu}");
            assert!(app.scan.is_some(), "{menu} Escape preserves the scan");
            assert_eq!(app.scan_epoch, epoch);
            assert!(!app.progress.cancelled);
        });
        press(cx, "escape");
        assert!(read(&view, cx, |app| app.scan.is_none()));
    }
}

#[gpui_kit::test]
fn routing_review_help_dismisses_menus_and_contains_navigation(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let junk = read(&view, cx, |app| child_crumbs(app, &[], "junk"));
    update(&view, cx, |app, cx| {
        app.go_to(junk.clone(), cx);
        app.power_settings_path = None;
        app.cpu_threads = 8;
        app.chrome_pin = window_frames()
            .into_iter()
            .find(|(name, _)| *name == "GNOME, controls right")
            .map(|(_, frame)| frame);
        cx.notify();
    });
    draw(cx);
    for menu in ["crumb", "power", "application"] {
        for native_action in [false, true] {
            update(&view, cx, |app, cx| match menu {
                "crumb" => app.open_crumb_menu(&junk, cx),
                "power" => app.toggle_power_menu(cx),
                _ => app.toggle_app_menu(cx),
            });
            draw(cx);
            if native_action {
                cx.update(|window, cx| {
                    window.dispatch_action(
                        Box::new(crate::app_menu::ShowKeyboardShortcuts),
                        cx,
                    );
                });
                draw(cx);
            } else {
                press(cx, "?");
            }
            read(&view, cx, |app| {
                assert!(app.show_help, "{menu}, action={native_action}");
                assert!(app.crumb_menu.is_none(), "Help closes {menu}");
                assert!(app.power_menu.is_none(), "Help closes {menu}");
                assert!(!app.app_menu_open, "Help closes {menu}");
            });
            press(cx, "down enter");
            read(&view, cx, |app| {
                assert!(app.show_help);
                assert_eq!(app.crumbs, junk, "Help contains navigation");
                assert!(app.marks.is_empty());
                assert_eq!(app.screen, Screen::Explore);
            });
            press(cx, "escape");
            assert!(read(&view, cx, |app| !app.show_help));
        }
    }
    assert!(temp.path().join("junk/blob.bin").exists());
}

/// A made-up updater state: `finished` checks done, the last ending in
/// `outcome`, and the download held for the default channel, if any.
fn update_state(
    finished: u64,
    outcome: crate::updater::Outcome,
    held: Option<&str>,
) -> crate::updater::State {
    use crate::update_channel::Slot;
    crate::updater::State {
        finished,
        last: Some((
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(finished),
            outcome,
        )),
        held: held.map(|version| crate::updater::Held {
            version: version.to_owned(),
            file_name: format!("PwrDisk-{version}-full.nupkg"),
            slot: Slot::default().key(),
            switch_back: false,
        }),
        ..crate::updater::State::default()
    }
}

/// Asks as Check for Updates… does, against a made-up check that has not
/// finished yet, without starting a real one.
fn ask_for_updates(view: &Entity<Disktree>, cx: &mut Window) {
    use crate::update_channel::Slot;
    update(view, cx, |app, cx| {
        app.update_watch.ask(0);
        let state = crate::updater::State {
            checking: true,
            ..crate::updater::State::default()
        };
        app.follow_updates(state, "0.14.0", Slot::default(), cx);
    });
}

/// Check for Updates… shows a live card, then answers in its place: here,
/// that this copy is the latest.
#[gpui_kit::test]
fn a_check_asked_for_answers_in_a_toast(cx: &mut TestAppContext) {
    use crate::update_channel::Slot;
    use crate::updater::Outcome;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    ask_for_updates(&view, cx);
    draw(cx);
    assert!(cx.debug_bounds("toast-update").is_some(), "checking shows");
    assert!(cx.debug_bounds("toast-track").is_some(), "with its sweep");
    assert!(
        cx.debug_bounds("toast-update-timer").is_none(),
        "work under way has no countdown"
    );

    let state = update_state(1, Outcome::UpToDate("0.14.0".into()), None);
    update(&view, cx, |app, cx| {
        app.follow_updates(state, "0.14.0", Slot::default(), cx);
    });
    draw(cx);
    let title = read(&view, cx, |app| {
        app.toasts
            .get(crate::toasts::UPDATE)
            .map(|t| t.title.clone())
    });
    assert_eq!(
        title.as_deref(),
        Some("PwrDisk is up to date"),
        "replaced in place"
    );
    assert!(cx.debug_bounds("toast-release-notes").is_some());
    assert!(
        cx.debug_bounds("toast-update-timer").is_some(),
        "counts down"
    );
    assert!(cx.debug_bounds("toast-track").is_none());
    assert!(cx.debug_bounds("toast-restart").is_none());
}

/// A download's percent redraws the live card, and only Check for
/// Updates… shows one: a background download raises nothing until it is
/// ready.
#[gpui_kit::test]
fn a_menu_check_shows_its_download_percent(cx: &mut TestAppContext) {
    use crate::updater::Download;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let download = Download {
        version: "0.15.0".into(),
        switch_back: false,
        percent: Some(42),
    };
    update(&view, cx, |app, _| {
        app.update_watch.follow_progress(Some(download.clone()));
    });
    draw(cx);
    assert!(
        cx.debug_bounds("toast-stack").is_none(),
        "nobody asked: a background download is silent"
    );

    ask_for_updates(&view, cx);
    update(&view, cx, |app, _| {
        app.update_watch.follow_progress(Some(download));
    });
    draw(cx);
    let card = read(&view, cx, crate::toasts::update_card).expect("live");
    assert_eq!(card.title, "Downloading update");
    assert_eq!(card.body, "PwrDisk 0.15.0 \u{00b7} 42%");
    assert!(cx.debug_bounds("toast-track").is_some());
}

/// A download's percent is drawn by the toast alone: it never rebuilds
/// Settings, which collects the diagnostics again. A real change does.
#[gpui_kit::test]
fn a_progress_tick_does_not_rebuild_settings(cx: &mut TestAppContext) {
    use crate::settings::REFRESHES;
    use crate::updater::Change;
    cx.update(init);
    let temp = fixture();
    let (_view, cx) = view_over(temp.path(), cx);
    let before = REFRESHES.get();
    for _ in 0..100 {
        cx.update(|_, cx| crate::toasts::updater_changed(Change::Progress, cx));
    }
    assert_eq!(REFRESHES.get(), before, "a hundred ticks, no rebuild");
    cx.update(|_, cx| crate::toasts::updater_changed(Change::State, cx));
    assert_eq!(REFRESHES.get(), before + 1, "a real change refreshes");
}

/// A ready release stays: a background check offers it, Later puts that
/// version away (the strip's chip still offers it), and a newer one comes
/// back.
#[gpui_kit::test]
fn a_ready_download_stays_until_later(cx: &mut TestAppContext) {
    use crate::update_channel::Slot;
    use crate::updater::Outcome;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let slot = Slot::default();

    let quiet = update_state(1, Outcome::UpToDate("0.14.0".into()), None);
    update(&view, cx, |app, cx| {
        app.follow_updates(quiet, "0.14.0", slot, cx);
    });
    draw(cx);
    assert!(cx.debug_bounds("toast-stack").is_none(), "nothing new");
    assert!(cx.debug_bounds(crate::views::UPDATE_CHIP_ID).is_none());

    let ready =
        update_state(2, Outcome::Downloaded("0.15.0".into()), Some("0.15.0"));
    update(&view, cx, |app, cx| {
        app.follow_updates(ready, "0.14.0", slot, cx);
    });
    draw(cx);
    assert!(cx.debug_bounds("toast-restart").is_some());
    assert!(cx.debug_bounds(crate::views::UPDATE_CHIP_ID).is_some());
    let later = cx.debug_bounds("toast-later").expect("ready toast");
    cx.simulate_click(later.center(), gpui_kit::Modifiers::none());
    draw(cx);
    assert!(cx.debug_bounds("toast-update").is_none(), "put away");
    assert!(
        cx.debug_bounds(crate::views::UPDATE_CHIP_ID).is_some(),
        "the chip still offers it"
    );

    // The next background check finds the same download: still down.
    let again =
        update_state(3, Outcome::Pending("0.15.0".into()), Some("0.15.0"));
    update(&view, cx, |app, cx| {
        app.follow_updates(again, "0.14.0", slot, cx);
    });
    draw(cx);
    assert!(
        cx.debug_bounds("toast-update").is_none(),
        "once per version"
    );

    let newer =
        update_state(4, Outcome::Downloaded("0.15.1".into()), Some("0.15.1"));
    update(&view, cx, |app, cx| {
        app.follow_updates(newer, "0.14.0", slot, cx);
    });
    draw(cx);
    let body = read(&view, cx, crate::toasts::update_card).map(|t| t.body);
    assert_eq!(
        body.as_deref(),
        Some(
            "PwrDisk 0.15.1 is downloaded. It installs when you restart or quit."
        )
    );
}

/// An answer takes the ready card's place while it stands, and the ready
/// card comes back once it leaves: a failed check never hides a release.
#[gpui_kit::test]
fn the_ready_card_comes_back_after_an_answer(cx: &mut TestAppContext) {
    use crate::update_channel::Slot;
    use crate::updater::Outcome;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let slot = Slot::default();
    let ready =
        update_state(1, Outcome::Downloaded("0.15.0".into()), Some("0.15.0"));
    update(&view, cx, |app, cx| {
        app.follow_updates(ready, "0.14.0", slot, cx);
    });
    ask_for_updates(&view, cx);
    let mut failed =
        update_state(2, Outcome::Failed("timed out".into()), Some("0.15.0"));
    failed.checking = false;
    update(&view, cx, |app, cx| {
        app.update_watch.ask(1);
        app.follow_updates(failed, "0.14.0", slot, cx);
    });
    draw(cx);
    assert!(cx.debug_bounds("toast-check-again").is_some(), "the answer");
    assert!(cx.debug_bounds("toast-restart").is_none(), "in its place");
    cx.executor().advance_clock(crate::toasts::ANSWER);
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds("toast-check-again").is_none(), "gone");
    assert!(cx.debug_bounds("toast-restart").is_some(), "offered again");
}

/// Restart pressed says so and cannot be pressed again; a failed restart
/// is offered again, with why.
#[gpui_kit::test]
fn restarting_waits_and_a_failure_is_offered_again(cx: &mut TestAppContext) {
    use crate::update_channel::Slot;
    use crate::updater::Outcome;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let slot = Slot::default();
    let mut state =
        update_state(1, Outcome::Downloaded("0.15.0".into()), Some("0.15.0"));
    state.restarting = true;
    update(&view, cx, |app, cx| {
        app.follow_updates(state.clone(), "0.14.0", slot, cx);
    });
    draw(cx);
    let card = read(&view, cx, crate::toasts::update_card).expect("ready");
    assert!(card.actions.contains(&crate::toasts::Action::Restart {
        switch_back: false,
        restarting: true,
    }));

    state.restarting = false;
    state.restart_failed = Some("the updater did not start".into());
    update(&view, cx, |app, cx| {
        app.follow_updates(state, "0.14.0", slot, cx);
    });
    draw(cx);
    assert!(cx.debug_bounds("toast-update-problem").is_some());
    let notice = read(&view, cx, Disktree::notice);
    assert!(notice.is_some_and(|(text, _)| text.contains("did not start")));
}

/// A failed check asked for by hand says why, with the log one click away.
#[gpui_kit::test]
fn a_failed_check_says_why(cx: &mut TestAppContext) {
    use crate::update_channel::Slot;
    use crate::updater::Outcome;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    ask_for_updates(&view, cx);
    let failed = update_state(1, Outcome::Failed("rate limited".into()), None);
    update(&view, cx, |app, cx| {
        app.follow_updates(failed, "0.14.0", Slot::default(), cx);
    });
    draw(cx);
    assert!(cx.debug_bounds("toast-open-logs").is_some());
    assert!(cx.debug_bounds("toast-check-again").is_some());
    assert!(
        !read(&view, cx, |app| app.update_watch.is_asking()),
        "answered"
    );
}

/// An answer leaves on its own after 8 s, and under Reduce Motion too: the
/// strip only stops draining.
#[gpui_kit::test]
fn an_answer_leaves_on_its_own(cx: &mut TestAppContext) {
    use crate::update_channel::Slot;
    use crate::updater::Outcome;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.update(|_, cx| cx.set_reduce_motion(true));
    ask_for_updates(&view, cx);
    let up = update_state(1, Outcome::UpToDate("0.14.0".into()), None);
    update(&view, cx, |app, cx| {
        app.follow_updates(up, "0.14.0", Slot::default(), cx);
    });
    draw(cx);
    let full = cx.debug_bounds("toast-update").expect("answer").size.width;
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(5));
    cx.run_until_parked();
    draw(cx);
    assert!(
        !read(&view, cx, |app| app.toasts.is_empty()),
        "still reading"
    );
    let strip = cx.debug_bounds("toast-update-timer").expect("strip");
    // The card's border lies outside the strip: within two pixels is full.
    assert!(
        strip.size.width >= full - px(2.),
        "Reduce Motion: the strip holds still"
    );
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(4));
    cx.run_until_parked();
    draw(cx);
    assert!(
        read(&view, cx, |app| app.toasts.is_empty()),
        "gone after 8 s"
    );
    assert!(cx.debug_bounds("toast-update").is_none());
    cx.update(|_, cx| cx.set_reduce_motion(false));
}

/// The toasts sit above each screen's footer: on Review they never cover
/// Export, Unmark all, Back or the removal button.
#[gpui_kit::test]
fn a_toast_never_covers_the_review_footer(cx: &mut TestAppContext) {
    use crate::update_channel::Slot;
    use crate::updater::Outcome;
    cx.update(init);
    let temp = fixture();
    let (view, cx, _tree) = review_with_tree(temp.path(), cx);
    // Short enough that a stack anchored to the window would reach the
    // footer.
    cx.simulate_resize(gpui_kit::size(px(900.), px(420.)));
    ask_for_updates(&view, cx);
    let failed = update_state(1, Outcome::Failed("timed out".into()), None);
    update(&view, cx, |app, cx| {
        app.follow_updates(failed, "0.14.0", Slot::default(), cx);
    });
    draw(cx);
    let stack = cx.debug_bounds("toast-stack").expect("the answer");
    let footer = cx.debug_bounds("review-footer").expect("footer");
    assert!(
        stack.bottom() <= footer.top(),
        "the stack ends above the footer: {stack:?} over {footer:?}"
    );
    for id in ["unmark-all", "back", "commit"] {
        let button = cx.debug_bounds(id).expect(id);
        assert!(!stack.intersects(&button), "{id} is clear");
    }
}

/// A toast drawn over the treemap takes the pointer: the tile under it
/// shows no tooltip while the pointer is on the card, and a click or a
/// scroll on the card never reaches the mosaic.
#[gpui_kit::test]
fn a_toast_hides_the_treemap_under_it(cx: &mut TestAppContext) {
    use crate::update_channel::Slot;
    use crate::updater::Outcome;
    use gpui_kit::{Modifiers, MouseButton, MouseDownEvent, MouseUpEvent};
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    ask_for_updates(&view, cx);
    let failed = update_state(1, Outcome::Failed("timed out".into()), None);
    update(&view, cx, |app, cx| {
        app.follow_updates(failed, "0.14.0", Slot::default(), cx);
    });
    draw(cx);
    let stack = cx.debug_bounds("toast-stack").expect("the answer");
    let treemap = cx.debug_bounds("treemap").expect("the mosaic");
    // On the card's padding, clear of its buttons, and over the mosaic.
    let on_card = stack.origin + Point::new(px(6.), px(6.));
    assert!(treemap.contains(&on_card), "{stack:?} over {treemap:?}");

    // Into the mosaic first, so there is a tooltip for the card to end.
    let beside = Point::new(stack.right() + px(20.), on_card.y);
    assert!(treemap.contains(&beside), "{beside:?} in {treemap:?}");
    cx.simulate_mouse_move(beside, None, Modifiers::none());
    draw(cx);
    assert!(cx.debug_bounds("cursor-tooltip").is_some(), "a tile's card");

    cx.simulate_mouse_move(on_card, None, Modifiers::none());
    draw(cx);
    assert!(
        cx.debug_bounds("cursor-tooltip").is_none(),
        "the pointer is on the toast, not the tile under it"
    );
    assert!(
        read(&view, cx, |app| app.hovered.is_none()),
        "nothing hovered"
    );
    assert!(
        read(&view, cx, |app| app.toasts.is_hovered()),
        "the stack is"
    );

    let (selected, zoom) =
        read(&view, cx, |app| (app.selected.clone(), app.view));
    cx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: on_card,
        modifiers: Modifiers::none(),
        click_count: 1,
        first_mouse: false,
    });
    cx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position: on_card,
        modifiers: Modifiers::none(),
        click_count: 1,
    });
    cx.simulate_event(gpui_kit::ScrollWheelEvent {
        position: on_card,
        delta: gpui_kit::ScrollDelta::Lines(Point::new(0., 3.)),
        modifiers: Modifiers::none(),
        touch_phase: gpui_kit::TouchPhase::Moved,
    });
    draw(cx);
    assert_eq!(
        read(&view, cx, |app| (app.selected.clone(), app.view)),
        (selected, zoom),
        "a click or a scroll on the card leaves the mosaic alone"
    );
}

/// Review's export menu opens over the marked list and takes the pointer:
/// resting on it never raises the path tooltip of the row underneath, and
/// a press on its padding reaches no row.
#[gpui_kit::test]
fn the_export_menu_hides_the_list_under_it(cx: &mut TestAppContext) {
    use gpui_kit::Modifiers;
    const TIP: &str = "app-tooltip-surface";
    cx.update(init);
    let temp = fixture();
    let (view, cx, _tree) = review_with_tree(temp.path(), cx);
    // Short enough that the menu, which opens upward from the footer,
    // reaches the first row.
    cx.simulate_resize(gpui_kit::size(px(900.), px(300.)));
    draw(cx);
    let row = cx.debug_bounds("review-row-0").expect("the marked row");

    // The row's own tooltip, so its absence below means something.
    rest_at(cx, row.center());
    assert!(cx.debug_bounds(TIP).is_some(), "the row names its path");
    let back = cx.debug_bounds("back").expect("Back");
    rest_at(cx, back.center());

    click_on(cx, "export");
    let menu = cx.debug_bounds("export-menu").expect("the menu");
    // In the menu's top padding, above its first item, and over the row.
    let on_menu = menu.origin + Point::new(px(24.), px(2.));
    assert!(row.contains(&on_menu), "{menu:?} over {row:?}");

    rest_at(cx, on_menu);
    assert!(
        cx.debug_bounds(TIP).is_none(),
        "the pointer is on the menu, not the row under it"
    );

    let marks = read(&view, cx, |app| app.marks.len());
    cx.simulate_click(on_menu, Modifiers::none());
    draw(cx);
    assert_eq!(read(&view, cx, |app| app.marks.len()), marks, "no row hit");
    assert!(
        cx.debug_bounds("export-menu").is_some(),
        "a press inside the menu leaves it open"
    );
}

/// Rest the pointer at `at` past a tooltip's delay, and draw what shows.
fn rest_at(cx: &mut Window, at: Point<Pixels>) {
    cx.simulate_mouse_move(at, None, gpui_kit::Modifiers::none());
    // Past the tooltip's delay, so a rest shows the tooltip it would.
    cx.executor().advance_clock(
        crate::widgets::TOOLTIP_DELAY + std::time::Duration::from_millis(100),
    );
    cx.run_until_parked();
    draw(cx);
}

/// The first log line drawn, by its number: it moves when the list scrolls.
fn first_log_row(cx: &mut Window) -> Option<usize> {
    (1..=400).find(|number| {
        cx.debug_bounds(Box::leak(format!("log-row-{number}").into_boxed_str()))
            .is_some()
    })
}

fn scroll_at(cx: &mut Window, at: Point<Pixels>, dy: f32) {
    cx.simulate_event(gpui_kit::ScrollWheelEvent {
        position: at,
        delta: gpui_kit::ScrollDelta::Pixels(Point::new(px(0.), px(dy))),
        ..Default::default()
    });
    draw(cx);
}

/// Logs' context menu drops over the lines and takes the pointer: a scroll
/// on it moves nothing. The selection bar floats over the lines too: a
/// press on it never picks the line number beneath, though a scroll there
/// still moves the lines, as it does over the new-lines pill.
#[gpui_kit::test]
fn logs_overlays_hide_the_lines_under_them(cx: &mut TestAppContext) {
    use crate::logs_window::{CONTEXT_ID, LIVE_ID, PILL_ID};
    use gpui_kit::Modifiers;
    let line = |number: usize| {
        format!("2026-10-31T12:00:00.000-04:00 INFO  pwrdisk: line {number}\n")
    };
    let text: String = (1..=200).map(line).collect();
    let (_dir, path, view, cx) = logs_over(cx, &text);
    let viewport = cx.debug_bounds("logs-viewport").expect("the lines");

    // The context menu: a search in Filter mode offers it.
    let search = cx.update(|_, cx| view.read(cx).search_state());
    cx.update(|window, cx| {
        search.update(cx, |search, cx| search.focus(window, cx));
    });
    cx.simulate_input("line");
    draw(cx);
    click_on(cx, CONTEXT_ID);
    let menu = cx.debug_bounds("logs-context-menu").expect("the menu");
    let on_menu = Point::new(menu.left() + px(24.), menu.bottom() - px(2.));
    assert!(viewport.contains(&on_menu), "{menu:?} over {viewport:?}");
    let first = first_log_row(cx);
    scroll_at(cx, on_menu, -400.);
    assert_eq!(first_log_row(cx), first, "the lines stay put");
    assert!(cx.debug_bounds("logs-context-menu").is_some(), "still open");
    cx.update(|window, cx| {
        search.update(cx, |search, cx| search.focus(window, cx));
    });
    cx.simulate_keystrokes("escape");
    draw(cx);

    // The selection bar, at double text size in a narrow window, where it
    // reaches the line numbers; tall enough that lines show beneath it.
    cx.update(|window, _| window.set_rem_size(px(32.)));
    cx.simulate_resize(gpui_kit::size(px(640.), px(1000.)));
    draw(cx);
    let first = first_log_row(cx).expect("a line");
    let picked: &'static str =
        Box::leak(format!("log-number-{first}").into_boxed_str());
    click_on(cx, picked);
    let selection = cx.update(|_, cx| view.read(cx).select.lines);
    assert!(selection.is_some(), "a line is picked");
    let bar = cx.debug_bounds("logs-selection-bar").expect("the bar");
    // The line number that lies most under the bar, within the lines'
    // visible frame: a row's part outside it is clipped and takes no press.
    let lines = cx.debug_bounds("logs-viewport").expect("the lines");
    let clear = bar.intersect(&lines);
    let under = (first..first + 60)
        .filter_map(|number| {
            cx.debug_bounds(Box::leak(
                format!("log-number-{number}").into_boxed_str(),
            ))
        })
        .max_by(|a, b| {
            let tall = |g: &Bounds<Pixels>| g.intersect(&clear).size.height;
            tall(a).as_f32().total_cmp(&tall(b).as_f32())
        })
        .filter(|gutter| gutter.intersect(&clear).size.height > px(8.))
        .unwrap_or_else(|| panic!("a line number under {bar:?}"));
    // In the middle of where the two overlap: the bar's label there is
    // only text, so the press is the bar's.
    let on_bar = under.intersect(&clear).center();
    assert!(bar.contains(&on_bar), "{bar:?} at {on_bar:?}");
    assert!(under.contains(&on_bar), "{bar:?} over {under:?}");
    cx.simulate_click(on_bar, Modifiers::none());
    draw(cx);
    assert_eq!(
        cx.update(|_, cx| view.read(cx).select.lines),
        selection,
        "a press on the bar picks no line"
    );
    let top = first_log_row(cx);
    scroll_at(cx, on_bar, -400.);
    assert_ne!(first_log_row(cx), top, "a scroll there moves the lines");
    cx.simulate_keystrokes("escape");
    draw(cx);

    // The pill: paused, new lines count on it, and a scroll over it still
    // reaches the lines.
    cx.update(|window, _| window.set_rem_size(px(16.)));
    cx.simulate_resize(gpui_kit::size(px(1120.), px(720.)));
    draw(cx);
    if cx.update(|_, cx| view.read(cx).live) {
        click_on(cx, LIVE_ID);
    }
    append_log(&path, &line(201));
    poll_logs(cx);
    let pill = cx.debug_bounds(PILL_ID).expect("the pill");
    let top = first_log_row(cx);
    scroll_at(cx, pill.center(), 400.);
    assert_ne!(first_log_row(cx), top, "a scroll over the pill moves them");
}

/// The note that nothing passes the legend's filter sits over the mosaic:
/// the pointer on it raises no tile's card and a press selects no tile.
#[gpui_kit::test]
fn the_empty_filter_note_hides_the_treemap_under_it(cx: &mut TestAppContext) {
    use crate::legend::ChipId;
    use gpui_kit::Modifiers;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    update(&view, cx, |app, cx| {
        app.cycle_legend(ChipId::Reclaimable, cx);
        app.cycle_legend(ChipId::Kind(2), cx);
    });
    cx.run_until_parked();
    draw(cx);
    let note = cx.debug_bounds("legend-empty").expect("the note");
    let on_note = note.origin + Point::new(px(4.), px(4.));
    cx.simulate_mouse_move(on_note, None, Modifiers::none());
    draw(cx);
    assert!(
        cx.debug_bounds("cursor-tooltip").is_none(),
        "the pointer is on the note"
    );
    let selected = read(&view, cx, |app| app.selected.clone());
    cx.simulate_click(on_note, Modifiers::none());
    draw(cx);
    assert_eq!(read(&view, cx, |app| app.selected.clone()), selected);
}

/// Removing's Follow pill floats over the list: resting on it raises no
/// row's path, though a scroll over it still scrolls the list.
#[gpui_kit::test]
fn the_follow_pill_hides_the_row_under_it(cx: &mut TestAppContext) {
    use crate::run_list::{Item, RunList, Status};
    const TIP: &str = "app-tooltip-surface";
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let path = |index: usize| temp.path().join(format!("dir-{index:03}"));
    update(&view, cx, |app, cx| {
        app.run_list = RunList::new(
            (0..80)
                .map(|index| Item {
                    target: disktree_core::removal::Target {
                        path: path(index),
                        bytes: 1_000,
                        is_dir: true,
                        hidden: false,
                    },
                    category: disktree_core::classify::Category::Other,
                    reclaim: None,
                    private: None,
                    entries: None,
                    partial: 0,
                    status: Status::Waiting,
                })
                .collect(),
        );
        app.screen = Screen::Running;
        app.run_checked = true;
        cx.notify();
    });
    draw(cx);
    let settle = |cx: &mut Window, view: &Entity<Disktree>, upto| {
        update(view, cx, |app, cx| {
            app.update_follow();
            for index in 0..upto {
                if app.run_list.settle(&path(index), &Ok(())).is_some() {
                    app.scroll_to_focus();
                }
            }
            cx.notify();
        });
        draw(cx);
        draw(cx);
    };
    settle(cx, &view, 60);
    let list = cx.debug_bounds("run-list").expect("the list");
    scroll_at(cx, list.center(), 100_000.);
    settle(cx, &view, 65);
    let pill = cx.debug_bounds("follow-removal").expect("the pill");

    // A row's own tooltip, so its absence below means something.
    rest_at(cx, Point::new(list.left() + px(40.), pill.center().y));
    assert!(cx.debug_bounds(TIP).is_some(), "the row names its path");
    rest_at(cx, list.origin - Point::new(px(4.), px(4.)));
    rest_at(cx, pill.origin + Point::new(px(4.), px(4.)));
    assert!(
        cx.debug_bounds(TIP).is_none(),
        "the pointer is on the pill, not the row under it"
    );

    update(&view, cx, |app, _| app.run_list.scrolled_by_hand = false);
    scroll_at(cx, pill.center(), -200.);
    assert!(
        read(&view, cx, |app| app.run_list.scrolled_by_hand),
        "a scroll over the pill still scrolls the list"
    );
}

/// The strip's menu drops over the treemap and takes the pointer: a press
/// on its padding selects no tile, and a scroll there zooms nothing.
#[gpui_kit::test]
fn the_app_menu_hides_the_treemap_under_it(cx: &mut TestAppContext) {
    use gpui_kit::Modifiers;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, Disktree::toggle_app_menu);
    draw(cx);
    let menu = cx.debug_bounds("app-menu").expect("the menu");
    let treemap = cx.debug_bounds("treemap").expect("the mosaic");
    // On a group's heading, which is only text: just above the group's
    // first row, in the first group drawn over the mosaic.
    let on_menu = (1..8)
        .filter_map(|group| {
            let first = (0..8).find_map(|index| {
                cx.debug_bounds(Box::leak(
                    format!("app-menu-{group}-{index}").into_boxed_str(),
                ))
            })?;
            Some(Point::new(menu.origin.x + px(24.), first.top() - px(4.)))
        })
        .find(|at| treemap.contains(at))
        .unwrap_or_else(|| panic!("a heading over {treemap:?} in {menu:?}"));

    let (selected, zoom) =
        read(&view, cx, |app| (app.selected.clone(), app.view));
    cx.simulate_click(on_menu, Modifiers::none());
    cx.simulate_event(gpui_kit::ScrollWheelEvent {
        position: on_menu,
        delta: gpui_kit::ScrollDelta::Lines(Point::new(0., 3.)),
        modifiers: Modifiers::none(),
        touch_phase: gpui_kit::TouchPhase::Moved,
    });
    draw(cx);
    assert_eq!(
        read(&view, cx, |app| (app.selected.clone(), app.view)),
        (selected, zoom),
        "a press or a scroll on the menu leaves the mosaic alone"
    );
    assert!(read(&view, cx, |app| app.app_menu_open), "still open");

    // The menu is taller than its cap, and still scrolls itself.
    cx.simulate_event(gpui_kit::ScrollWheelEvent {
        position: on_menu,
        delta: gpui_kit::ScrollDelta::Lines(Point::new(0., -3.)),
        modifiers: Modifiers::none(),
        touch_phase: gpui_kit::TouchPhase::Moved,
    });
    draw(cx);
    assert!(
        read(&view, cx, |app| app.menu_scroll.offset().y) < px(0.),
        "the list scrolled"
    );
    assert_eq!(read(&view, cx, |app| app.view), zoom, "the mosaic did not");
}

/// The ready card gives way while a removal runs (Restart would wait for
/// it anyway); the strip's chip still offers the release. The pointer that
/// rested on the card is forgotten with it, so the next answer still runs
/// out.
#[gpui_kit::test]
fn a_removal_keeps_the_ready_card_down(cx: &mut TestAppContext) {
    use crate::update_channel::Slot;
    use crate::updater::Outcome;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let ready =
        update_state(1, Outcome::Downloaded("0.15.0".into()), Some("0.15.0"));
    update(&view, cx, |app, cx| {
        app.follow_updates(ready, "0.14.0", Slot::default(), cx);
    });
    draw(cx);
    assert!(cx.debug_bounds("toast-update").is_some());
    update(&view, cx, |app, cx| {
        // The pointer is on the card when the removal starts.
        let now = cx.background_executor().now();
        app.toasts.set_hovered(true, now);
        app.run = Some(disktree_core::removal::spawn(
            disktree_core::removal::Plan::default(),
            RemovalMode::Trash,
        ));
    });
    draw(cx);
    assert!(cx.debug_bounds("toast-update").is_none());
    assert!(cx.debug_bounds(crate::views::UPDATE_CHIP_ID).is_some());
    assert!(
        !read(&view, cx, |app| app.toasts.is_hovered()),
        "a stack that is not drawn holds no pointer"
    );
    update(&view, cx, |app, _| app.run = None);
}

/// A window over the fixture, on the review screen with `junk` marked, and
/// a weak handle to its tree.
fn review_with_tree<'a>(
    temp: &Path,
    cx: &'a mut TestAppContext,
) -> (
    Entity<Disktree>,
    &'a mut Window,
    std::sync::Weak<disktree_core::tree::Tree>,
) {
    let (view, cx) = view_over(temp, cx);
    draw(cx);
    let tree = update(&view, cx, |app, cx| {
        let junk = child_crumbs(app, &[], "junk");
        app.toggle_mark(&junk, cx);
        std::sync::Arc::downgrade(app.tree.as_ref().expect("a scanned tree"))
    });
    press(cx, "c");
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Review);
    (view, cx, tree)
}

/// Quitting from the review screen drops the window and its tree. Freed on
/// the main thread, a home directory's tens of millions of nodes kept the
/// app from exiting for seconds after Quit, and macOS called it not
/// responding. On quit nothing is freed: the process exits and the system
/// takes the memory back whole.
#[gpui_kit::test]
fn quitting_from_review_leaves_the_tree_to_the_system(cx: &mut TestAppContext) {
    use crate::marks::work;

    cx.update(init);
    let temp = fixture();
    let (view, cx, tree) = review_with_tree(temp.path(), cx);

    work::reset();
    drop(view);
    // What Quit runs on every platform: the quit hooks, then every window
    // and the state it held is dropped, on this thread.
    cx.cx.update(gpui_kit::App::shutdown);

    assert_eq!(work::DISCARDED.get(), 0, "no thread is started to free it");
    assert_eq!(tree.strong_count(), 1, "nothing walks the nodes on quit");
}

/// Closing the window while the app stays frees the tree, off the main
/// thread: nothing is leaked and nothing waits on it.
#[gpui_kit::test]
fn closing_a_window_frees_its_tree_off_the_main_thread(
    cx: &mut TestAppContext,
) {
    use crate::marks::work;
    use std::time::{Duration, Instant};

    cx.update(init);
    let temp = fixture();
    let (view, cx, tree) = review_with_tree(temp.path(), cx);

    work::reset();
    drop(view);
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();

    assert_eq!(work::DISCARDED.get(), 1, "the tree is handed off");
    let deadline = Instant::now() + Duration::from_secs(10);
    while tree.strong_count() > 0 {
        assert!(Instant::now() < deadline, "the tree is never freed");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[gpui_kit::test]
fn main_integration_help_dismisses_the_export_menu(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let junk = child_crumbs(app, &[], "junk");
        app.toggle_mark(&junk, cx);
        app.open_review(cx);
    });
    draw(cx);
    click_on(cx, "export");
    assert!(read(&view, cx, |app| app.export_menu_open));
    press(cx, "?");
    read(&view, cx, |app| {
        assert!(app.show_help);
        assert!(!app.export_menu_open);
        assert_eq!(app.screen, Screen::Review);
        assert_eq!(app.marks.len(), 1);
    });
    press(cx, "escape");
    assert!(read(&view, cx, |app| !app.show_help && app.marks.len() == 1));
    assert!(temp.path().join("junk/blob.bin").exists());
}

/// Offscreen document text becomes a real row before its active semantic
/// descendant changes. Copy remains complete, independent of virtualization.
#[gpui_kit::test]
fn documents_reach_the_end_and_copy_by_keyboard(cx: &mut TestAppContext) {
    use crate::doc_window::{Doc, DocWindow};
    cx.update(init);
    let (view, cx) = cx.add_window_view(|window, cx| {
        let view = DocWindow::new(Doc::ThirdPartyNotices, cx);
        window.focus(&view.focus, cx);
        view
    });
    draw(cx);
    press(cx, "end");
    let last = view.read_with(cx, |view, _| view.position);
    assert!(last > 1_000, "a long document, beyond its first viewport");
    assert!(cx.debug_bounds("document-current").is_some());
    press(cx, "home");
    assert_eq!(view.read_with(cx, |view, _| view.position), 0);
    assert!(cx.debug_bounds("document-current").is_some());
    press(cx, "ctrl-c");
    assert_eq!(
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref(),
        Some(Doc::ThirdPartyNotices.source())
    );
}

/// Keyboard selection reaches virtual log rows and copying retains the full
/// Unicode line. No append is a live announcement.
#[gpui_kit::test]
fn logs_read_and_copy_offscreen_lines_by_keyboard(cx: &mut TestAppContext) {
    use std::fmt::Write as _;
    let mut text = String::new();
    for n in 0..300 {
        writeln!(text, "2026-10-31T12:00:00.000-04:00 INFO  fixture: invented line {n} 日本語")
            .expect("string");
    }
    let (_dir, _path, view, cx) = logs_over(cx, &text);
    cx.update(|window, cx| {
        view.read(cx)
            .search_state()
            .update(cx, |search, cx| search.focus(window, cx));
    });
    draw(cx);
    press(cx, "escape");
    press(cx, "end");
    assert_eq!(
        view.read_with(cx, |view, _| view.select.lines),
        Some((300, 300))
    );
    assert!(cx.debug_bounds("log-row-300").is_some());
    press(cx, "ctrl-c");
    let copied = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default();
    assert!(copied.contains("invented line 299 日本語"));
    assert!(!copied.contains("invented line 298"));
    press(cx, "home");
    assert_eq!(
        view.read_with(cx, |view, _| view.select.lines),
        Some((1, 1))
    );
    assert!(cx.debug_bounds("log-row-1").is_some());
}

fn invented_log(lines: usize) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    for n in 0..lines {
        writeln!(
            text,
            "2026-10-31T12:00:00.000-04:00 INFO  fixture: invented line {n}"
        )
        .expect("string");
    }
    text
}

/// The level and mode segments are reachable by Tab, both ways, and Space
/// works them: focusable alone is not a tab stop in GPUI.
#[gpui_kit::test]
fn aux_review_log_toggles_are_tab_stops(cx: &mut TestAppContext) {
    use crate::log_view::Level;
    let (_dir, _path, view, cx) = logs_over(cx, &invented_log(30));
    draw(cx);
    click_on(cx, "logs-level-info");
    assert!(!view.read_with(cx, |view, _| view.view.shows(Level::Info)));
    let target = cx
        .update(|window, cx| window.focused(cx))
        .expect("segment focus");
    cycle_back_to_focus(cx, &target, "tab");
    cycle_back_to_focus(cx, &target, "shift-tab");
    press(cx, "space");
    assert!(view.read_with(cx, |view, _| view.view.shows(Level::Info)));
}

/// With nothing selected, Down starts at the first line and Up at the
/// last, rather than stepping past either.
#[gpui_kit::test]
fn aux_review_first_log_step_selects_an_end(cx: &mut TestAppContext) {
    let (_dir, _path, view, cx) = logs_over(cx, &invented_log(30));
    cx.update(|window, cx| {
        view.read(cx)
            .search_state()
            .update(cx, |search, cx| search.focus(window, cx));
    });
    draw(cx);
    press(cx, "escape");
    press(cx, "down");
    assert_eq!(
        view.read_with(cx, |view, _| view.select.lines),
        Some((1, 1))
    );
    press(cx, "escape");
    assert_eq!(view.read_with(cx, |view, _| view.select.lines), None);
    press(cx, "up");
    assert_eq!(
        view.read_with(cx, |view, _| view.select.lines),
        Some((30, 30))
    );
}

/// The release channels are one radio group with one Tab stop, on the
/// channel picked.
#[gpui_kit::test]
fn aux_review_picked_channel_is_a_tab_stop(cx: &mut TestAppContext) {
    use crate::settings::{Pane, SettingsWindow};
    cx.update(init);
    let saved_in = tempfile::TempDir::new().expect("tempdir");
    let (view, cx) =
        cx.add_window_view(|_, cx| SettingsWindow::new(Pane::Updates, cx));
    cx.update(|_, cx| {
        view.update(cx, |view, _| {
            view.updates_dir = Some(saved_in.path().to_path_buf());
        });
    });
    draw(cx);
    click_on(cx, "update-slot-0");
    let target = cx
        .update(|window, cx| window.focused(cx))
        .expect("channel focus");
    cycle_back_to_focus(cx, &target, "tab");
    cycle_back_to_focus(cx, &target, "shift-tab");
}

/// Tab leaves the title strip's Copy for the reader and comes back: the
/// frame takes Tab above the strip, where the reader's own keys cannot.
#[gpui_kit::test]
fn aux_review_document_tab_leaves_the_title_strip(cx: &mut TestAppContext) {
    use crate::doc_window::{COPY_ID, Doc, DocWindow};
    cx.update(init);
    let (view, cx) = cx.add_window_view(|window, cx| {
        let view = DocWindow::new(Doc::License, cx);
        window.focus(&view.focus, cx);
        view
    });
    draw(cx);
    let reader = view.read_with(cx, |view, _| view.focus.clone());
    cycle_back_to_focus(cx, &reader, "tab");
    click_on(cx, COPY_ID);
    let copy = cx
        .update(|window, cx| window.focused(cx))
        .expect("copy focus");
    assert!(copy != reader, "the strip's Copy takes focus");
    cycle_back_to_focus(cx, &reader, "tab");
    cycle_back_to_focus(cx, &copy, "shift-tab");
}

/// Three 10 GiB worktrees sharing all but 100 MiB each, marked one by one
/// in the window: the meter and the review button project each one's own
/// 100 MiB. Completing the clone ID adds only possible shared savings.
/// Synthetic clone facts, so it runs on every system.
#[gpui_kit::test]
fn marking_a_worktree_trio_projects_only_its_private_allocation(
    cx: &mut TestAppContext,
) {
    use disktree_core::sharing::{Allocation, CloneInfo};
    use disktree_core::tree::{Draft, Metric, NodeKind, Tree, aggregate};
    const MIB: u64 = 1024 * 1024;

    cx.update(init);
    let temp = tempfile::tempdir_in(std::env::current_dir().expect("cwd"))
        .expect("tempdir in the checkout");
    let root_path = std::fs::canonicalize(temp.path()).expect("root");
    let mut root = Draft::directory("fixture");
    for name in ["wt-a", "wt-b", "wt-c"] {
        std::fs::create_dir(root_path.join(name)).expect("mkdir");
        let mut dir = Draft::directory(name);
        let mut file = Draft::entry("objects", NodeKind::File, 10_140 * MIB);
        file.allocation = Some(Box::new(Allocation {
            bytes: 10_140 * MIB,
            identity: None,
            links: 1,
            followed: false,
            clone: Some(CloneInfo {
                device: 1,
                id: 77,
                references: 3,
                private_bytes: Some(0),
                data_bytes: 10_140 * MIB,
            }),
        }));
        dir.children.push(file);
        dir.children
            .push(Draft::entry("own", NodeKind::File, 100 * MIB));
        root.children.push(dir);
    }
    let mut root = Tree::from(root);
    aggregate(&mut root, Metric::Bytes);
    let path = root_path.clone();
    let (view, cx) = cx.add_window_view(move |_, cx| {
        // Allocated sizes: the helper's apparent sizes project nothing.
        Disktree::with_tree(path.clone(), root, ScanOptions::default(), 3, cx)
    });
    // 30 GiB of synthetic worktrees on whatever disk runs the tests: past
    // 5% of a small CI disk, which is not what this test is about.
    update(&view, cx, |app, _| {
        app.safety_policy.replace(Some(crate::safety::Policy {
            limit: None,
            ..crate::safety::Policy::default()
        }));
    });
    draw(cx);
    let mut seen = Vec::new();
    for name in ["wt-a", "wt-b", "wt-c"] {
        update(&view, cx, |app, cx| {
            let crumbs = app
                .crumbs_for_path(&root_path.join(name))
                .expect("in the tree");
            app.toggle_mark(&crumbs, cx);
        });
        draw(cx);
        seen.push(read(&view, cx, |app| {
            let plan = app.plan();
            let linked = app.agent_state().estimate.expect("an estimate");
            assert_eq!(linked.lower, plan.reclaimable_bytes());
            (
                plan.reclaimable_bytes(),
                plan.possible_bytes(),
                plan.reclaim(),
            )
        }));
    }
    assert_eq!(
        seen,
        [
            (100 * MIB, 100 * MIB, 100 * MIB),
            (200 * MIB, 200 * MIB, 200 * MIB),
            (300 * MIB, 10_440 * MIB, 300 * MIB),
        ]
    );
}

/// Help keeps its heading/Done on screen and scrolls its reading lane at
/// minimum dimensions; neither zoom nor keys act on the marked background.
#[gpui_kit::test]
fn help_reflows_and_scrolls_at_minimum_size_and_double_scale(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    for rem in [16., 32.] {
        cx.simulate_resize(gpui_kit::size(px(900.), px(600.)));
        cx.update(|window, _| window.set_rem_size(px(rem)));
        update(&view, cx, Disktree::open_help);
        draw(cx);
        let popup = cx.debug_bounds("help-overlay").expect("Help popup");
        let close = cx.debug_bounds("overlay-done").expect("Done");
        assert!(
            cx.debug_bounds("help-scroll")
                .expect("reading lane")
                .size
                .height
                >= px(rem * 3.0)
        );
        assert!(
            popup.left() >= px(0.) && popup.right() <= px(900.),
            "{popup:?}"
        );
        assert!(
            popup.top() >= px(0.) && popup.bottom() <= px(600.),
            "{popup:?}"
        );
        assert!(
            close.top() >= px(0.) && close.bottom() <= px(600.),
            "{close:?}"
        );
        press(cx, "end");
        assert!(read(&view, cx, |app| app.help_scroll.offset().y) < px(0.));
        press(cx, "home");
        assert!(
            read(&view, cx, |app| app.help_scroll.offset().y).abs() < px(1.)
        );
        press(cx, "escape");
        assert!(!read(&view, cx, |app| app.show_help));
        assert!(temp.path().join("junk/blob.bin").exists());
    }
}

/// Controls stay reachable when the toolbar wraps; tiny tiles have the
/// same larger file-list target alternative at every zoom step.
#[gpui_kit::test]
fn double_scale_wraps_controls_and_keeps_pointer_targets(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (_view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(900.), px(600.)));
    for _ in 0..5 {
        press(cx, "ctrl-=");
    }
    assert!(
        (cx.update(|window, _| window.rem_size().as_f32()) - 32.).abs() < 0.01
    );
    // At 28 rem the bar keeps only the view switch; Depth is in ⋮.
    assert!(cx.debug_bounds("depth-less-target").is_none());
    click_on(cx, "more-toggle");
    for selector in ["more-toggle", "more-depth-less", "more-depth-more"] {
        let bounds = cx.debug_bounds(selector).expect("depth target");
        assert!(
            bounds.right() <= px(900.) && bounds.bottom() <= px(600.),
            "{bounds:?}"
        );
        assert!(
            bounds.size.width >= px(24.) && bounds.size.height >= px(24.),
            "{bounds:?}"
        );
    }
    press(cx, "ctrl-0");
    for _ in 0..2 {
        press(cx, "ctrl--");
    }
    let bounds = cx.debug_bounds("depth-more-target").expect("depth target");
    assert!(bounds.size.width >= px(24.) && bounds.size.height >= px(24.));
}

#[gpui_kit::test]
fn settings_panes_scroll_at_minimum_size_and_double_scale(
    cx: &mut TestAppContext,
) {
    use crate::settings::{Pane, SettingsWindow};
    cx.update(init);
    let (view, cx) =
        cx.add_window_view(|_, cx| SettingsWindow::new(Pane::About, cx));
    cx.simulate_resize(gpui_kit::size(px(640.), px(480.)));
    cx.update(|window, _| window.set_rem_size(px(32.)));
    draw(cx);
    let scroll = cx.debug_bounds("settings-scroll").expect("pane scroll");
    assert!(
        scroll.size.width > px(300.),
        "navigation reflows above the pane: {scroll:?}"
    );
    let nav = cx.debug_bounds("settings-nav-about").expect("About tab");
    cx.simulate_click(nav.center(), gpui_kit::Modifiers::none());
    press(cx, "end");
    assert!(view.read_with(cx, |view, _| view.pane_scroll.offset().y) < px(0.));
}

/// Reflow is measured in glyph widths rather than a fixed 100 characters.
/// Complete copy and end navigation remain available at the document minimum.
#[gpui_kit::test]
fn documents_reflow_at_minimum_size_and_double_scale(cx: &mut TestAppContext) {
    use crate::doc_window::{Doc, DocWindow};
    cx.update(init);
    let (view, cx) = cx.add_window_view(|window, cx| {
        let view = DocWindow::new(Doc::ThirdPartyNotices, cx);
        window.focus(&view.focus, cx);
        view
    });
    cx.simulate_resize(gpui_kit::size(px(640.), px(480.)));
    cx.update(|window, _| window.set_rem_size(px(32.)));
    draw(cx);
    press(cx, "end");
    assert!(view.read_with(cx, |view, _| view.position) > 1_000);
    let row = cx.debug_bounds("document-current").expect("last row");
    assert!(row.left() >= px(0.) && row.right() <= px(640.), "{row:?}");
    press(cx, "ctrl--");
    assert!(
        (cx.update(|window, _| window.rem_size().as_f32()) - 28.).abs() < 0.01
    );
    press(cx, "ctrl-c");
    assert_eq!(clipboard(cx), Doc::ThirdPartyNotices.source());
}

/// The review's list and explanation stack in a narrow text viewport.
/// Scrolling never commits a removal.
#[gpui_kit::test]
fn review_scrolls_at_minimum_size_and_double_scale(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let junk = child_crumbs(app, &[], "junk");
        app.toggle_mark(&junk, cx);
        app.open_review(cx);
    });
    cx.simulate_resize(gpui_kit::size(px(900.), px(600.)));
    cx.update(|window, _| window.set_rem_size(px(32.)));
    draw(cx);
    press(cx, "end");
    assert!(read(&view, cx, |app| app.review_scroll.offset().y) < px(0.));
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Review);
    assert!(temp.path().join("junk/blob.bin").exists());
    assert!(temp.path().join("keep/notes.txt").exists());
}

#[gpui_kit::test]
fn logs_wrap_at_minimum_size_and_double_scale(cx: &mut TestAppContext) {
    let text = format!(
        "2026-10-31T12:00:00.000-04:00 INFO  fixture: {}\n",
        "invented 日本語 ".repeat(50)
    );
    let (_dir, _path, view, cx) = logs_over(cx, &text);
    cx.update(|window, _| window.set_rem_size(px(32.)));
    for width in [640., 880., 1120.] {
        cx.simulate_resize(gpui_kit::size(px(width), px(480.)));
        draw(cx);
        let search = cx
            .debug_bounds(crate::logs_window::SEARCH_ID)
            .expect("named search");
        assert!(search.right() <= px(width), "{search:?}");
        assert!(
            search.size.width >= px(400.),
            "search retains room for input and match controls: {search:?}"
        );
        let row = cx.debug_bounds("log-row-1").unwrap_or_else(|| {
            panic!(
                "wrapped line at {width}: toolbar={:?}, viewport={:?}",
                cx.debug_bounds("logs-toolbar"),
                cx.debug_bounds("logs-viewport")
            )
        });
        assert!(row.right() <= px(width), "{row:?}");
    }
    assert!(view.read_with(cx, |view, _| view.wrap));
}

/// A single wrapped log line can be taller than the entire window. Paging
/// must expose its lower text instead of repeatedly selecting its start.
#[gpui_kit::test]
fn page_scrolls_inside_an_oversized_log_line(cx: &mut TestAppContext) {
    let text = format!(
        "2026-10-31T12:00:00.000-04:00 INFO  fixture: {}\n",
        "invented 日本語 ".repeat(300)
    );
    let (_dir, _path, view, cx) = logs_over(cx, &text);
    cx.simulate_resize(gpui_kit::size(px(640.), px(480.)));
    cx.update(|window, cx| {
        window.set_rem_size(px(32.));
        view.read(cx)
            .search_state()
            .update(cx, |search, cx| search.focus(window, cx));
    });
    draw(cx);
    press(cx, "escape");
    press(cx, "home");
    let before = view.read_with(cx, |view, _| view.scroll_offset());
    press(cx, "pagedown");
    let after = view.read_with(cx, |view, _| view.scroll_offset());
    assert!(
        after < before,
        "paging progresses inside one log line: {before:?} -> {after:?}"
    );
    assert_eq!(
        view.read_with(cx, |view, _| view.select.lines),
        Some((1, 1))
    );
}

/// Low-vision readers need a complete file entry between the fixed heading
/// and actions, including when a long root path would otherwise wrap.
#[gpui_kit::test]
fn file_list_keeps_a_complete_entry_visible_at_double_scale(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.file_list = true;
        app.selected = Some(vec![0]);
        cx.notify();
    });
    cx.simulate_resize(gpui_kit::size(px(900.), px(600.)));
    cx.update(|window, _| window.set_rem_size(px(32.)));
    draw(cx);
    draw(cx);
    let viewport = read(&view, cx, |app| app.file_scroll.bounds());
    let row = cx.debug_bounds("file-row-0").expect("first file entry");
    // 24 px type plus 32 px vertical padding at 200%, before a border.
    assert!(
        row.size.height >= px(56.),
        "text must fit inside its row: {row:?}"
    );
    assert!(
        viewport.size.height >= row.size.height,
        "{viewport:?}, row {row:?}"
    );
    assert!(
        row.bottom() <= viewport.bottom() + px(1.),
        "{viewport:?}, row {row:?}"
    );
    assert!(row.size.height >= px(24.));
}

/// Every screenshot navigation paints destination geometry without waiting
/// for wall time, independent of the preceding navigation sequence.
#[gpui_kit::test]
fn screenshot_navigation_always_matches_the_destination_layout(
    cx: &mut TestAppContext,
) {
    use proptest::prelude::*;
    use proptest::test_runner::{Config, TestRunner};

    cx.update(init);
    cx.update(|cx| cx.set_reduce_motion(false));
    cx.update(crate::screenshots::init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    let window = std::cell::RefCell::new(cx);
    let mut runner = TestRunner::new(Config {
        cases: 32,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&prop::collection::vec(0_u8..5, 1..24), |moves| {
            update(&view, &mut window.borrow_mut(), |app, cx| {
                app.go_to(Vec::new(), cx);
                for movement in moves {
                    let junk = child_crumbs(app, &[], "junk");
                    let deeper = child_crumbs(app, &junk, "deeper");
                    match movement {
                        0 | 1 => {
                            app.selected =
                                Some(if movement == 0 { junk } else { deeper });
                            app.descend(cx);
                        }
                        2 => app.ascend(cx),
                        3 => app.go_back(cx),
                        _ => app.go_forward(cx),
                    }
                    // The cached destination layout is an independent oracle:
                    // screenshots must never paint wall-clock interpolation.
                    prop_assert!(app.transition.is_none());
                    let expected: Vec<_> = app
                        .layout()
                        .expect("layout")
                        .iter()
                        .map(|tile| tile.rect)
                        .collect();
                    let painted: Vec<_> = app
                        .prepare()
                        .tiles
                        .into_iter()
                        .map(|tile| tile.rect)
                        .collect();
                    prop_assert_eq!(painted, expected);
                }
                Ok(())
            })
        })
        .expect("every screenshot navigation lands immediately");
}

/// Reduced motion lands on the same real layout and preserves the ordinary
/// selection/history/mark behavior, including wheel-driven descent.
#[gpui_kit::test]
fn reduced_motion_lands_navigation_history_and_zoom(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    cx.update(|_, cx| cx.set_reduce_motion(true));
    update(&view, cx, |app, cx| {
        let junk = child_crumbs(app, &[], "junk");
        let keep = child_crumbs(app, &[], "keep");
        app.toggle_mark(&keep, cx);
        app.selected = Some(junk.clone());
        app.descend(cx);
        assert!(app.transition.is_none(), "descent lands immediately");
        assert_eq!(app.crumbs, junk);
        assert_eq!(app.selected.as_ref(), Some(&junk));
        let expected: Vec<_> = app
            .layout()
            .expect("layout")
            .iter()
            .map(|tile| tile.rect)
            .collect();
        let drawn: Vec<_> = app
            .prepare()
            .tiles
            .into_iter()
            .map(|tile| tile.rect)
            .collect();
        assert_eq!(drawn, expected, "no transient geometry");
        app.ascend(cx);
        assert!(app.transition.is_none());
        assert!(app.crumbs.is_empty());
        app.go_back(cx);
        assert_eq!(app.crumbs, junk);
        assert!(app.transition.is_none());
        app.go_forward(cx);
        assert!(app.crumbs.is_empty());
        assert!(app.transition.is_none());
        app.go_to(junk.clone(), cx);
        app.zoom_at(100., 100., 1.2, cx);
        assert!(app.view.scale > 1.0, "user-controlled zoom still works");
        assert!(app.transition.is_none());
        app.reset_view(cx);
        let deeper = child_crumbs(app, &junk, "deeper");
        let body = app.tile_body(&deeper).expect("nested directory");
        let pivot = disktree_core::treemap::Rect::new(
            body.x + body.w / 2.,
            body.y + body.h / 2.,
            0.,
            0.,
        );
        for _ in 0..80 {
            if app.crumbs == deeper {
                break;
            }
            let screen = app.view.project(pivot);
            app.wheel_zoom(
                screen.x,
                screen.y,
                0.2,
                crate::wheel::Phase::Moved,
                cx,
            );
        }
        assert_eq!(app.crumbs, deeper, "wheel zoom reaches its directory");
        assert!(app.transition.is_none());
        assert_eq!(app.marks.len(), 1);
    });
    draw(cx);
    assert!(temp.path().join("keep/notes.txt").exists());
}

/// A live policy change cancels an in-flight transition. Turning the policy
/// off restores ordinary navigation motion without changing the destination.
#[gpui_kit::test]
fn reduced_motion_cancels_active_transition_and_can_be_disabled(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    cx.update(|_, cx| cx.set_reduce_motion(false));
    update(&view, cx, |app, cx| {
        let junk = child_crumbs(app, &[], "junk");
        app.selected = Some(junk);
        app.descend(cx);
        assert!(app.transition.is_some(), "normal motion remains available");
    });
    let destination = read(&view, cx, Disktree::current_path);
    cx.update(|_, cx| cx.set_reduce_motion(true));
    draw(cx);
    assert!(read(&view, cx, |app| app.transition.is_none()));
    assert_eq!(read(&view, cx, Disktree::current_path), destination);
    cx.update(|_, cx| cx.set_reduce_motion(false));
    update(&view, cx, |app, cx| {
        app.ascend(cx);
        assert!(app.transition.is_some(), "normal ascent animates again");
    });
    cx.update(|_, cx| cx.set_reduce_motion(true));
    draw(cx);
    assert!(read(&view, cx, |app| app.transition.is_none()));
    assert!(read(&view, cx, |app| app.crumbs.is_empty()));
}

#[gpui_kit::test]
fn the_view_switch_and_the_view_menu_show_the_file_list(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    // The switch is in the title bar, not a row of its own over the mosaic.
    let strip = cx.debug_bounds("title-strip").expect("strip");
    let list = cx.debug_bounds("view-list").expect("switch");
    assert!(strip.contains(&list.center()), "{list:?} in {strip:?}");

    click_on(cx, "view-list");
    assert!(read(&view, cx, |app| app.file_list));
    assert!(cx.debug_bounds("file-list").is_some());
    assert!(
        cx.update(|window, cx| view.read(cx).file_focus.is_focused(window)),
        "the list takes the keyboard, so a screen reader lands in it"
    );

    cx.dispatch_action(crate::app_menu::ShowTreemap);
    draw(cx);
    assert!(!read(&view, cx, |app| app.file_list));
    assert!(cx.update(|window, cx| view.read(cx).focus.is_focused(window)));
    cx.dispatch_action(crate::app_menu::ShowFileList);
    draw(cx);
    assert!(read(&view, cx, |app| app.file_list));
    click_on(cx, "view-treemap");
    assert!(!read(&view, cx, |app| app.file_list));
}

#[gpui_kit::test]
fn the_bar_folds_into_more_as_the_window_narrows(cx: &mut TestAppContext) {
    use crate::toolbar::BarFit;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    // Window size and interface zoom presses, then the tier it lands in.
    let cases = [
        (1440., 900., 0, BarFit::Full),
        (1100., 700., 0, BarFit::Folded),
        (900., 600., 0, BarFit::Folded),
        (900., 600., 2, BarFit::Narrow),
        (900., 600., 4, BarFit::Tight),
    ];
    let mut labelled_width = None;
    for (width, height, zoom, fit) in cases {
        press(cx, "ctrl-0");
        cx.simulate_resize(gpui_kit::size(px(width), px(height)));
        for _ in 0..zoom {
            press(cx, "ctrl-=");
        }
        draw(cx);
        assert_eq!(read(&view, cx, |app| app.bar_fit), fit, "{width} {zoom}");
        let full = fit == BarFit::Full;
        assert_eq!(
            cx.debug_bounds("power-efficiency").is_some(),
            full,
            "{fit:?}"
        );
        assert_eq!(cx.debug_bounds("more-toggle").is_none(), full, "{fit:?}");
        assert_eq!(
            cx.debug_bounds("history-back").is_some(),
            fit.shows_history_and_depth(),
            "{fit:?}"
        );
        assert_eq!(
            cx.debug_bounds("depth-less-target").is_some(),
            fit.shows_history_and_depth(),
            "{fit:?}"
        );
        assert_eq!(cx.debug_bounds("measure-mode").is_some(), fit.shows_mode());

        // Whatever is left fits in one bar, beside the brand.
        let strip = cx.debug_bounds("title-strip").expect("strip");
        let brand = cx.debug_bounds("strip-brand").expect("brand");
        let switch = cx.debug_bounds("view-treemap").expect("switch");
        let last = cx
            .debug_bounds(if full {
                "power-efficiency"
            } else {
                "more-toggle"
            })
            .expect("last control");
        assert!(switch.left() >= brand.right(), "{fit:?}: {switch:?}");
        assert!(last.right() <= px(width), "{fit:?}: {last:?}");
        assert!(strip.contains(&last.center()), "{fit:?}: one row");
        assert!(switch.size.height >= px(24.), "{fit:?}: {switch:?}");

        // The switch keeps its words until 64 rem.
        if zoom == 0 && width >= 1100. {
            labelled_width = Some(switch.size.width);
        } else if zoom == 0 {
            let labelled = labelled_width.expect("a labelled switch");
            assert!(switch.size.width < labelled, "glyph alone at {width}");
        }
    }
}

#[gpui_kit::test]
fn more_holds_the_folded_controls_and_takes_the_keys(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1100.), px(700.)));
    update(&view, cx, |app, _| app.cpu_threads = 18);
    let hidden = read(&view, cx, |app| app.options.include_hidden);
    let epoch = read(&view, cx, |app| app.scan_epoch);

    click_on(cx, "more-toggle");
    assert_eq!(read(&view, cx, |app| app.more_menu), Some(0));
    assert!(cx.debug_bounds("more-menu").is_some());
    // Hidden files rescans, as its checkbox does.
    press(cx, "enter");
    read(&view, cx, |app| {
        assert_eq!(app.options.include_hidden, !hidden);
        assert_eq!(app.scan_epoch, epoch + 1);
        assert!(app.more_menu.is_none());
    });
    update(&view, cx, |app, _| {
        if let Some(scan) = app.scan.take() {
            scan.cancel();
        }
    });

    // Scan workers opens the power menu in ⋮'s place; ⋮ closes it again.
    click_on(cx, "more-toggle");
    press(cx, "end");
    press(cx, "enter");
    assert!(read(&view, cx, |app| app.power_menu.is_some()));
    assert!(cx.debug_bounds("power-menu").is_some());
    // A real press arrives after the pointer is on ⋮.
    let more = cx.debug_bounds("more-toggle").expect("more");
    cx.simulate_mouse_move(more.center(), None, gpui_kit::Modifiers::none());
    click_on(cx, "more-toggle");
    read(&view, cx, |app| {
        assert!(app.power_menu.is_none());
        assert!(app.more_menu.is_none());
    });

    // Escape closes without acting; a screen key closes and still acts.
    click_on(cx, "more-toggle");
    press(cx, "escape");
    assert!(read(&view, cx, |app| app.more_menu.is_none()));
    click_on(cx, "more-toggle");
    press(cx, "?");
    assert!(read(&view, cx, |app| app.more_menu.is_none() && app.show_help));
}

#[gpui_kit::test]
fn more_steps_depth_in_place_when_the_stepper_folds(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(900.), px(600.)));
    press(cx, "ctrl-=");
    press(cx, "ctrl-=");
    let depth = read(&view, cx, |app| app.layout_options.max_depth);
    click_on(cx, "more-toggle");
    // Nowhere to go back or forward yet, so ⋮ opens on Depth, past the
    // disabled history rows; the up arrow does not land on them either.
    assert_eq!(read(&view, cx, |app| app.more_menu), Some(2));
    press(cx, "up");
    assert_eq!(read(&view, cx, |app| app.more_menu), Some(2));
    // The row stays open while the arrows step it.
    press(cx, "left");
    assert_eq!(
        read(&view, cx, |app| app.layout_options.max_depth),
        depth - 1
    );
    assert_eq!(read(&view, cx, |app| app.more_menu), Some(2));
    click_on(cx, "more-depth-more");
    assert_eq!(read(&view, cx, |app| app.layout_options.max_depth), depth);
}

/// The names the mosaic lays out, top to bottom of the tree.
fn laid_out(view: &Entity<Disktree>, cx: &mut Window) -> Vec<String> {
    update(view, cx, |app, _| {
        let tiles = app.layout().map_or_default(<[Tile]>::to_vec);
        tiles
            .iter()
            .filter_map(|tile| app.node_at(tile.crumbs()))
            .map(|node| node.name().to_string())
            .collect()
    })
}

#[gpui_kit::test]
fn a_legend_chip_shows_only_then_hides_its_kind(cx: &mut TestAppContext) {
    use crate::legend::{Chip, ChipId};

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    assert!(
        cx.debug_bounds("legend-clear").is_none(),
        "nothing filtered"
    );

    // Cache, once: temporary neighbours have their own kind.
    click_on(cx, "legend-kind-7");
    cx.run_until_parked();
    let chip = read(&view, cx, |app| app.legend.get(ChipId::Kind(7)));
    assert_eq!(chip, Chip::Only);
    let drawn = laid_out(&view, cx);
    assert!(drawn.contains(&".cache".to_string()), "{drawn:?}");
    assert!(
        !drawn.iter().any(|name| name == "junk" || name == "keep"),
        "{drawn:?}"
    );
    // The totals line says the share on screen, and Show all appears.
    let shown = read(&view, cx, |app| {
        app.legend_matches.as_deref().map(|matches| matches.bytes)
    });
    assert_eq!(shown, Some(300_000));
    assert!(cx.debug_bounds("legend-clear").is_some());

    // Again: hidden, so everything but `.cache`.
    click_on(cx, "legend-kind-7");
    cx.run_until_parked();
    let drawn = laid_out(&view, cx);
    assert!(!drawn.contains(&".cache".to_string()), "{drawn:?}");
    assert!(drawn.contains(&"junk".to_string()), "{drawn:?}");

    // Show all gives everything back, and keys reach the mosaic again.
    click_on(cx, "legend-clear");
    cx.run_until_parked();
    assert!(!read(&view, cx, |app| app.legend.is_active()));
    assert!(cx.update(|window, cx| view.read(cx).focus.is_focused(window)));
    let drawn = laid_out(&view, cx);
    assert!(
        drawn.contains(&".cache".to_string())
            && drawn.contains(&"junk".to_string())
    );

    // A kind set to only, cleared by Escape.
    update(&view, cx, |app, cx| app.cycle_legend(ChipId::Kind(7), cx));
    cx.run_until_parked();
    let drawn = laid_out(&view, cx);
    assert!(drawn.contains(&".cache".to_string()), "Cache: {drawn:?}");
    assert!(!drawn.contains(&"keep".to_string()), "{drawn:?}");
    press(cx, "escape");
    cx.run_until_parked();
    assert!(!read(&view, cx, |app| app.legend.is_active()));
}

#[gpui_kit::test]
fn the_legend_filter_follows_into_folders_and_into_a_search(
    cx: &mut TestAppContext,
) {
    use crate::legend::ChipId;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    // Hide Cache: `.cache` goes, and a search for blobs finds only junk's.
    update(&view, cx, |app, cx| {
        app.cycle_legend(ChipId::Kind(7), cx);
        app.cycle_legend(ChipId::Kind(7), cx);
    });
    cx.run_until_parked();
    press(cx, "/");
    cx.simulate_input("blob");
    cx.run_until_parked();
    let count = read(&view, cx, |app| app.matches.as_deref().map(|m| m.count));
    assert_eq!(count, Some(1), "the cached blob is hidden");
    press(cx, "escape");
    cx.run_until_parked();

    // Descending keeps the filter: no search runs, the root's answer holds.
    let junk = read(&view, cx, |app| {
        app.crumbs_for_path(&temp.path().join("junk"))
            .expect("junk")
    });
    update(&view, cx, |app, cx| app.go_to(junk, cx));
    draw(cx);
    assert!(read(&view, cx, |app| app.legend.is_active()));
    let drawn = laid_out(&view, cx);
    assert!(drawn.contains(&"blob.bin".to_string()), "{drawn:?}");
}

#[gpui_kit::test]
fn marking_a_partly_shown_folder_says_it_takes_all_of_it(
    cx: &mut TestAppContext,
) {
    use crate::legend::ChipId;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    update(&view, cx, |app, cx| {
        app.cycle_legend(ChipId::Reclaimable, cx);
        app.cycle_legend(ChipId::Reclaimable, cx);
    });
    cx.run_until_parked();
    // The scanned root holds `.cache`, which the filter hides.
    update(&view, cx, |app, _| app.selected = Some(Vec::new()));
    draw(cx);
    assert!(cx.debug_bounds("selection-partly-shown").is_some());
    // A folder that passes whole needs no such note.
    let junk = read(&view, cx, |app| {
        app.crumbs_for_path(&temp.path().join("junk"))
            .expect("junk")
    });
    update(&view, cx, |app, _| app.selected = Some(junk));
    draw(cx);
    assert!(cx.debug_bounds("selection-partly-shown").is_none());
}

/// Every chip is a filter, so none may be clipped away or pushed onto a
/// second row: the legend is one row, at any width and text size, in both
/// colour modes, and what it has no room for is in its "+N" menu.
#[gpui_kit::test]
fn every_legend_chip_is_on_the_row_or_in_its_menu(cx: &mut TestAppContext) {
    use crate::legend::ChipId;
    use disktree_core::classify::Category;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    for age in [false, true] {
        update(&view, cx, |app, cx| {
            app.color_mode = if age {
                crate::state::ColorMode::Age
            } else {
                crate::state::ColorMode::Kind
            };
            cx.notify();
        });
        let chips: Vec<ChipId> = if age {
            (0..crate::palette::AGE_BUCKETS.len())
                .map(ChipId::Age)
                .collect()
        } else {
            (0..Category::LEGEND.len()).map(ChipId::Kind).collect()
        };
        for width in [900., 1100., 1440.] {
            for rem in [16., 24., 32.] {
                cx.simulate_resize(gpui_kit::size(px(width), px(900.)));
                cx.update(|window, _| window.set_rem_size(px(rem)));
                draw(cx);
                draw(cx);
                let legend = cx.debug_bounds("legend").expect("legend");
                let mut missing = Vec::new();
                for id in chips.iter().copied().chain([ChipId::Reclaimable]) {
                    let at = format!("{id:?} at {width} rem {rem}");
                    let key = Box::leak(id.key().into_boxed_str());
                    let Some(chip) = cx.debug_bounds(key) else {
                        missing.push(id);
                        continue;
                    };
                    assert!(
                        chip.right() <= legend.right() + px(0.5)
                            && chip.left() >= px(0.)
                            && chip.size.width > px(0.),
                        "{at}: {chip:?} inside the legend {legend:?}"
                    );
                    // One row: no chip starts below the first line.
                    assert!(
                        chip.top() - legend.top() < chip.size.height,
                        "{at}: {chip:?} on the legend's one row {legend:?}"
                    );
                }
                if missing.is_empty() {
                    assert!(cx.debug_bounds("legend-more").is_none());
                    continue;
                }
                let more = cx.debug_bounds("legend-more").expect("+N");
                assert!(more.right() <= legend.right() + px(0.5), "{more:?}");
                click_on(cx, "legend-more");
                draw(cx);
                for id in missing {
                    let key = format!(
                        "legend-menu-{}",
                        id.key().trim_start_matches("legend-")
                    );
                    let at = format!("{key} at {width} rem {rem}");
                    let row = cx
                        .debug_bounds(Box::leak(key.into_boxed_str()))
                        .expect(&at);
                    assert!(
                        row.right() <= px(width) + px(0.5)
                            && row.left() >= px(0.),
                        "{at}: {row:?}"
                    );
                }
                click_on(cx, "legend-more");
                draw(cx);
                assert!(cx.debug_bounds("legend-menu").is_none());
            }
        }
    }
}

/// The legend belongs to the scan, not to the folder on screen: drilling
/// into a folder with none of a kind keeps that kind's chip set, on the
/// row and at its scan-wide size, and coming back up finds it unchanged.
#[gpui_kit::test]
fn a_set_chip_survives_drilling_into_a_folder_without_its_kind(
    cx: &mut TestAppContext,
) {
    use crate::legend::{Chip, ChipId};
    use disktree_core::classify::Category;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    draw(cx);
    let cache = ChipId::Kind(
        Category::LEGEND
            .iter()
            .position(|kind| *kind == Category::Cache)
            .unwrap(),
    );
    let key = Box::leak(cache.key().into_boxed_str());
    let shares = read(&view, cx, |app| app.legend_shares.clone());
    for state in [Chip::Only, Chip::Hidden] {
        update(&view, cx, |app, cx| {
            app.clear_legend(None, cx);
            while app.legend.get(cache) != state {
                app.cycle_legend(cache, cx);
            }
        });
        // `junk` holds no cache at all.
        let junk = read(&view, cx, |app| {
            app.crumbs_for_path(&temp.path().join("junk"))
                .expect("junk")
        });
        update(&view, cx, |app, cx| app.go_to(junk, cx));
        draw(cx);
        draw(cx);
        assert_eq!(read(&view, cx, |app| app.legend.get(cache)), state);
        assert!(cx.debug_bounds(key).is_some(), "{state:?}: on the row");
        assert_eq!(
            read(&view, cx, |app| app.legend_shares.clone()),
            shares,
            "sizes are the scan's, not the folder's"
        );
        update(&view, cx, Disktree::ascend);
        draw(cx);
        assert_eq!(read(&view, cx, |app| app.legend.get(cache)), state);
        assert!(cx.debug_bounds(key).is_some());
    }
}

/// Each chip says how much of the scan it keeps. Empty and tiny kinds wait
/// in "+N"; a chip set from there moves to the row, where its state shows.
#[gpui_kit::test]
fn legend_chips_carry_sizes_and_empty_kinds_wait_in_the_menu(
    cx: &mut TestAppContext,
) {
    use crate::legend::{Chip, ChipId};
    use disktree_core::classify::Category;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    draw(cx);
    let shares = read(&view, cx, |app| app.legend_shares.clone())
        .expect("shares worked out");
    let cache = Category::LEGEND
        .iter()
        .position(|kind| *kind == Category::Cache)
        .unwrap();
    // `.cache/blob.bin` holds 300,000 bytes of the fixture's ~601,000.
    assert_eq!(shares.kind(Category::Cache), 300_000);
    let key = Box::leak(ChipId::Kind(cache).key().into_boxed_str());
    assert!(cx.debug_bounds(key).is_some(), "Cache has data: on the row");
    // The fixture holds no code: Code waits in the menu.
    let code = Category::LEGEND
        .iter()
        .position(|kind| *kind == Category::Code)
        .unwrap();
    assert_eq!(shares.kind(Category::Code), 0);
    let code_key = Box::leak(ChipId::Kind(code).key().into_boxed_str());
    assert!(cx.debug_bounds(code_key).is_none(), "empty: not on the row");
    assert!(cx.debug_bounds("legend-more").is_some());

    click_on(cx, "legend-more");
    draw(cx);
    let menu_key =
        Box::leak(format!("legend-menu-kind-{code}").into_boxed_str());
    assert!(cx.debug_bounds(menu_key).is_some(), "Code is in the menu");
    click_on(cx, menu_key);
    draw(cx);
    assert_eq!(
        read(&view, cx, |app| app.legend.get(ChipId::Kind(code))),
        Chip::Only
    );
    assert!(!read(&view, cx, |app| app.legend_menu_open), "menu closed");
    assert!(cx.debug_bounds(code_key).is_some(), "set: on the row");
}

/// A filter that keeps nothing in the folder on screen says so, says
/// whether anything elsewhere passes, and offers Show all, in the mosaic
/// and in List view alike.
#[gpui_kit::test]
fn a_legend_filter_that_keeps_nothing_says_so(cx: &mut TestAppContext) {
    use crate::legend::ChipId;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    assert!(cx.debug_bounds("legend-empty").is_none());

    // Reclaimable toolchains: the fixture's only reclaimable tree is a
    // cache, so nothing anywhere passes.
    update(&view, cx, |app, cx| {
        app.cycle_legend(ChipId::Reclaimable, cx);
        app.cycle_legend(ChipId::Kind(2), cx);
    });
    cx.run_until_parked();
    draw(cx);
    assert_eq!(read(&view, cx, Disktree::legend_empty_here), Some((0, 0)));
    assert!(cx.debug_bounds("legend-empty").is_some(), "in the mosaic");
    update(&view, cx, |app, cx| {
        app.file_list = true;
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("legend-empty").is_some(), "in List view");
    assert!(
        cx.debug_bounds("legend-empty-status").is_some(),
        "announced"
    );
    // Compact List view draws no legend, so its header says what filters.
    let note = read(&view, cx, Disktree::list_filter_note);
    assert!(note.contains("suggested Toolchains"), "{note}");
    click_on(cx, "legend-empty-clear");
    cx.run_until_parked();
    draw(cx);
    assert!(!read(&view, cx, |app| app.legend.is_active()));
    assert!(cx.debug_bounds("legend-empty").is_none());

    // Cache alone, from inside `keep`: nothing here, but `.cache`
    // passes elsewhere.
    let keep = read(&view, cx, |app| {
        app.crumbs_for_path(&temp.path().join("keep"))
            .expect("keep")
    });
    update(&view, cx, |app, cx| {
        app.file_list = false;
        app.crumbs = keep;
        app.selected = None;
        app.cycle_legend(ChipId::Kind(7), cx);
    });
    cx.run_until_parked();
    draw(cx);
    assert_eq!(
        read(&view, cx, Disktree::legend_empty_here),
        Some((300_000, 1))
    );
    assert!(cx.debug_bounds("legend-empty").is_some());
}

/// The age chips judge by the scan's clock, as the age colours do, and
/// a partly shown folder's row in List view says what share passed.
#[gpui_kit::test]
fn the_age_filter_keeps_the_scan_clock_and_lists_partial_shares(
    cx: &mut TestAppContext,
) {
    use crate::legend::ChipId;

    cx.update(init);
    let temp = fixture();
    // Two years old: in the Older bucket, unlike everything else.
    let old = std::time::SystemTime::now()
        - std::time::Duration::from_hours(800 * 24);
    std::fs::File::options()
        .write(true)
        .open(temp.path().join("junk/deeper/more.bin"))
        .and_then(|file| file.set_modified(old))
        .expect("age the file");
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.file_list = true;
        app.scanned_at -= 3 * 86_400;
        app.cycle_legend(ChipId::Age(4), cx);
    });
    cx.run_until_parked();
    let (now, scanned) = read(&view, cx, |app| {
        (app.legend_rule().map(|rule| rule.now), app.scanned_at)
    });
    assert_eq!(now, Some(scanned), "ages measured from the scan");

    let junk = read(&view, cx, |app| {
        app.crumbs_for_path(&temp.path().join("junk"))
            .expect("junk")
    });
    let size = read(&view, cx, |app| {
        app.entry_size(&junk, app.node_at(&junk).expect("junk"))
    });
    assert!(size.contains(" of "), "partly shown: {size}");
    let keep = read(&view, cx, |app| {
        app.crumbs_for_path(&temp.path().join("keep"))
            .expect("keep")
    });
    let listed = read(&view, cx, Disktree::file_entries);
    assert!(
        !listed.contains(keep.last().expect("a child")),
        "{listed:?}"
    );
}

/// Switching size and file count reorders every folder, so the legend's
/// result, keyed by position, is dropped at once and worked out again.
#[gpui_kit::test]
fn switching_the_metric_recomputes_the_legend(cx: &mut TestAppContext) {
    use crate::legend::ChipId;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    update(&view, cx, |app, cx| {
        app.cycle_legend(ChipId::Kind(7), cx);
    });
    cx.run_until_parked();
    assert!(read(&view, cx, |app| app.legend_matches.is_some()));
    update(&view, cx, |app, cx| {
        app.toggle_metric(cx);
        assert!(app.legend_matches.is_none(), "old positions dropped");
    });
    cx.run_until_parked();
    let drawn = laid_out(&view, cx);
    assert!(drawn.contains(&".cache".to_string()), "{drawn:?}");
    assert!(!drawn.contains(&"junk".to_string()), "{drawn:?}");
}

#[gpui_kit::test]
fn the_marked_total_is_pinned_above_the_disk_with_the_review(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    assert!(cx.debug_bounds("marked-total").is_none(), "nothing marked");

    for name in ["junk", ".cache"] {
        let crumbs = read(&view, cx, |app| {
            app.crumbs_for_path(&temp.path().join(name))
                .expect("present")
        });
        update(&view, cx, |app, cx| app.toggle_mark(&crumbs, cx));
    }
    draw(cx);
    let total = cx.debug_bounds("marked-total").expect("marked total drawn");
    let disk = cx.debug_bounds("disk-section").expect("disk drawn");
    let scroll = cx.debug_bounds("side-panel-scroll").expect("lists drawn");
    assert!(total.bottom() <= disk.top() + px(0.5), "{total:?} {disk:?}");
    assert!(
        scroll.bottom() <= total.top() + px(0.5),
        "pinned below lists"
    );
    // The list leads the scroll, so on a short window it is suggestions
    // that scroll out of sight, not what is marked.
    let row = cx.debug_bounds("marked-row-0").expect("marked row drawn");
    let worth = cx.debug_bounds("worth-section").expect("worth drawn");
    assert!(row.bottom() <= worth.top(), "{row:?} {worth:?}");
    assert!(row.bottom() <= scroll.bottom(), "{row:?} {scroll:?}");
    // Without clones what is marked is what is freed, said once.
    assert!(cx.debug_bounds("marked-frees").is_some());
    assert!(cx.debug_bounds("marked-split").is_none());
    let review = cx.debug_bounds("review").expect("review button");
    assert!(
        total.contains(&review.center()),
        "the review is in the block"
    );
    click_on(cx, "review");
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Review);
}

/// Preparation yields to the window; confirmation leaves fresh recursive
/// inspection to the removal worker, which must still refuse new caches.
#[cfg(unix)]
#[gpui_kit::test]
fn raw_inspection_prepares_off_thread_and_execution_rechecks(
    cx: &mut TestAppContext,
) {
    use disktree_link::{ConfirmedRemoval, RemovalChoice, Request, Response};

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let bin = mock_uv(&temp.path().join("junk/deeper"));
    update(&view, cx, |app, _| {
        app.cleanup_path = Some(bin.path().display().to_string());
    });
    let sockets = socket_dir();
    #[cfg(not(windows))]
    let socket = sockets.path().join("inspection.sock");
    #[cfg(windows)]
    let socket = PathBuf::from(format!(
        r"\\.\pipe\pwrdisk-inspection-{}",
        sockets
            .path()
            .file_name()
            .expect("temp name")
            .to_string_lossy()
    ));
    let listener = disktree_link::Listener::bind_at(&socket).expect("link");
    update(&view, cx, |app, cx| {
        app.attach_agent(listener, cx);
        let junk = child_crumbs(app, &[], "junk");
        app.toggle_mark(&junk, cx);
    });
    let mut ask = |cx: &mut Window, request: Request| {
        update(&view, cx, |app, cx| app.answer_agent(&request, cx))
    };
    let request = Request::PrepareRemoval {
        mode: RemovalChoice::Permanent,
        decisions: None,
        files: None,
    };
    assert!(
        matches!(ask(cx, request.clone()), Response::Error { message }
        if message.contains("preparing"))
    );
    // Another request and a frame can proceed while inspection is pending.
    assert!(matches!(ask(cx, Request::State), Response::State(_)));
    draw(cx);
    let preview = await_removal_preview(&mut ask, cx, &request);
    assert_eq!(preview.paths, [temp.path().join("junk")]);

    // This appears after the preview. Confirmation must not walk it on the
    // UI thread, but the fresh worker check must protect it before writes.
    // A relocated uv cache: its tag and one of its buckets. A tag alone
    // is any build tool's and would not stop the removal.
    let tag = temp.path().join("junk/deeper/CACHEDIR.TAG");
    std::fs::write(&tag, "Signature: 8a477f597d28d172789f06886806bc55")
        .expect("fixture cache appeared");
    std::fs::create_dir(temp.path().join("junk/deeper/wheels-v5"))
        .expect("uv bucket");
    let response = ask(
        cx,
        Request::Remove(ConfirmedRemoval {
            preview_id: preview.preview_id,
            mode: preview.mode,
            paths: preview.paths,
            confirmation: preview.mode.confirmation().into(),
            rescan: false,
        }),
    );
    assert!(matches!(response, Response::State(state)
        if state.screen == "running"));
    let epoch = read(&view, cx, |app| app.run_epoch);
    let mut done = false;
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        done = update(&view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            app.screen == Screen::Done
        });
        if done {
            break;
        }
    }
    assert!(done);
    read(&view, cx, |app| assert_eq!(app.run_list.totals().failed, 1));
    assert!(tag.exists());
    assert!(temp.path().join("junk/blob.bin").exists());
    assert!(temp.path().join("keep/notes.txt").exists());
}

/// Review must agree with the worker's recursive oracle before consent.
/// Unmarking a relocated cache must leave unrelated marks removable on
/// every platform, including those without cleanup's Delete files option.
#[cfg(unix)]
#[gpui_kit::test]
fn review_routes_relocated_cache_before_confirmation_and_removes_unrelated_mark(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let cache = temp.path().join("project/vendor/_cacache/content-v2/blob");
    std::fs::create_dir_all(cache.parent().expect("parent")).unwrap();
    std::fs::write(&cache, b"cache payload").unwrap();
    let (view, cx) = view_over(temp.path(), cx);
    let _npm = npm_cleans(&view, cx, &temp.path().join("project/vendor"));
    update(&view, cx, |app, cx| {
        for name in ["project", "junk"] {
            let crumbs = child_crumbs(app, &[], name);
            app.toggle_mark(&crumbs, cx);
        }
        app.removal_mode = RemovalMode::Permanent;
        // Differential oracle: this is the check the worker would run.
        assert!(owner_would_clean(app));
        app.open_review(cx);
    });
    cx.run_until_parked();
    draw(cx);
    read(&view, cx, |app| {
        assert_eq!(app.removal_mode, RemovalMode::OwnerCleanup);
        assert!(!app.confirm_open, "routing precedes confirmation");
        assert!(app.run.is_none());
    });
    update(&view, cx, |app, cx| {
        // Ordinary removal is available everywhere; cleanup's Delete
        // files additionally requires the macOS/Linux active-use check.
        app.unmark(&app.root_path.join("project"), cx);
        app.removal_mode = RemovalMode::Permanent;
        app.commit(false, cx);
        assert!(!app.confirm_open, "changed marks need a fresh inspection");
        assert!(app.run.is_none());
    });
    inspect_raw(&view, cx);
    update(&view, cx, |app, cx| {
        app.commit(false, cx);
        assert!(app.confirm_open, "{:?}", app.notice());
        app.confirm_delete(cx);
        assert_eq!(app.screen, Screen::Running);
    });
    let epoch = read(&view, cx, |app| app.run_epoch);
    let mut done = false;
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        done = update(&view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            app.screen == Screen::Done
        });
        if done {
            break;
        }
    }
    assert!(done);
    read(&view, cx, |app| {
        assert_eq!(app.run_list.totals().removed, 1);
        assert_eq!(app.run_list.totals().failed, 0);
    });
    assert!(cache.exists(), "the unmarked project is preserved");
    assert!(!temp.path().join("junk").exists());
    assert!(temp.path().join("keep/notes.txt").exists());
}

/// Differential oracle: Review and the worker agree across names, layouts,
/// nesting depths and ordinary build output. Pending inspection grants no
/// confirmation, even if commit is called without the disabled button.
#[cfg(unix)]
#[gpui_kit::test]
fn review_inspection_agrees_with_worker_for_relocated_layouts(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let layouts: &[(&str, &[&str])] = &[
        ("npm", &["_cacache/content-v2/blob"]),
        ("npx", &["_npx/package/blob"]),
        ("playwright", &["ms-playwright/chromium/blob"]),
        ("pip", &["cache/wheels/blob", "cache/http-v2/blob"]),
        ("uv", &["cache/CACHEDIR.TAG", "cache/wheels-v5/blob"]),
        ("cypress", &["cache/15.0.0/Cypress.app/blob"]),
        ("cargo", &["target/CACHEDIR.TAG", "target/debug/deps/blob"]),
        ("ordinary", &["node_modules/.cache/blob"]),
    ];
    for (depth, (name, paths)) in layouts.iter().enumerate() {
        let nested = temp.path().join(name).join("nested/".repeat(depth));
        for path in *paths {
            let file = nested.join(path);
            std::fs::create_dir_all(file.parent().expect("parent")).unwrap();
            std::fs::write(file, b"fixture").unwrap();
        }
    }
    let (view, cx) = view_over(temp.path(), cx);
    // Only npm is installed, and its configured cache is that one copy:
    // everything else that looks like a cache is an ordinary removal.
    let _npm = npm_cleans(&view, cx, &temp.path().join("npm"));
    for (name, _) in layouts {
        let refused = update(&view, cx, |app, cx| {
            app.clear_marks(cx);
            let crumbs = child_crumbs(app, &[], name);
            app.toggle_mark(&crumbs, cx);
            let refused = owner_would_clean(app);
            assert_eq!(refused, *name == "npm", "{name}");
            app.removal_mode = RemovalMode::Permanent;
            app.open_review(cx);
            app.commit(false, cx);
            assert!(!app.confirm_open, "inspection is pending: {name}");
            assert!(app.run.is_none());
            refused
        });
        cx.run_until_parked();
        draw(cx);
        read(&view, cx, |app| {
            assert_eq!(app.raw_inspection_hint().is_some(), refused, "{name}");
            assert_eq!(
                app.removal_mode == RemovalMode::OwnerCleanup,
                refused,
                "{name}"
            );
            assert!(!app.confirm_open);
        });
        assert_eq!(cx.debug_bounds("raw-inspection").is_some(), refused);
    }
}

/// Random sequences of what a person does around Review, with background
/// inspections finishing at different points between the steps. The model
/// is one fact per mark: only `.npm` is a cache npm would clean. No order
/// lets a held mark reach a confirmation, and once the inspection is in,
/// the hint and the script export agree with the model.
#[cfg(unix)]
#[gpui_kit::test]
fn review_never_confirms_a_held_cache_under_any_order_of_steps(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    npm_cache(temp.path());
    npm_cache(&temp.path().join("project/run/home"));
    let (view, cx) = view_over(temp.path(), cx);
    let _npm = npm_cleans(&view, cx, &temp.path().join(".npm"));
    let seed = std::env::var("PWRDISK_SEED")
        .ok()
        .and_then(|seed| seed.parse().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        });
    // A linear congruential step is random enough to pick the next one.
    let mut state: u64 = seed;
    let mut next = |bound: u64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) % bound
    };
    // In Trash mode a commit is already the removal.
    update(&view, cx, |app, _| {
        app.removal_mode = RemovalMode::Permanent;
    });
    let (mut confirmed, mut held) = (0, 0);
    for step in 0..300 {
        let action = next(8);
        let name = [".npm", "project", "junk"]
            [usize::try_from(next(3)).expect("index")];
        update(&view, cx, |app, cx| match action {
            0..=2 => {
                app.cancel_delete(cx);
                let crumbs = child_crumbs(app, &[], name);
                app.toggle_mark(&crumbs, cx);
            }
            3 => app.open_review(cx),
            4 => app.removal_mode = RemovalMode::Permanent,
            5 => app.prepare_raw_inspection(cx),
            _ => app.commit(false, cx),
        });
        // Half the steps leave the inspection running into the next one.
        let settled = next(2) == 0;
        if settled {
            cx.run_until_parked();
        }
        update(&view, cx, |app, _| {
            let at = format!("seed {seed}, step {step}, action {action}");
            let marks = app.marks.items();
            let holds = marks.iter().any(|mark| mark.path.ends_with(".npm"));
            assert!(app.run.is_none(), "{at}: nothing was confirmed");
            if app.confirm_open && app.removal_mode == RemovalMode::Permanent {
                confirmed += 1;
                assert!(!holds, "{at}: a held cache can be confirmed");
            }
            let Some(found) =
                app.raw_inspection_found_cache(&app.plan().targets)
            else {
                return;
            };
            if marks.is_empty() {
                return;
            }
            held += usize::from(found);
            assert_eq!(found, holds, "{at}");
            assert_eq!(app.raw_inspection_hint().is_some(), holds, "{at}");
            if app.removal_mode == RemovalMode::Permanent {
                assert_eq!(app.export_text(true).is_err(), holds, "{at}");
            }
        });
    }
    assert!(confirmed > 0, "seed {seed}: never confirmed anything");
    assert!(held > 0, "seed {seed}: never held anything back");
    assert!(temp.path().join("junk/blob.bin").exists());
}

/// Leaving Review cancels an abandoned walk. A completed inspection for
/// the same marks stays reusable when Review reopens.
#[gpui_kit::test]
fn leaving_review_cancels_pending_inspection_and_keeps_completed_result(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let escape = gpui_kit::KeyDownEvent {
        keystroke: gpui_kit::Keystroke::parse("escape").unwrap(),
        is_held: false,
        prefer_character_input: false,
    };
    update(&view, cx, |app, cx| {
        let junk = child_crumbs(app, &[], "junk");
        app.toggle_mark(&junk, cx);
        for attempt in 0..3 {
            app.open_review(cx);
            assert!(app.raw_inspection.is_some());
            app.on_key_down(&escape, cx);
            assert_eq!(app.screen, Screen::Explore);
            assert!(app.raw_inspection.is_none(), "abandoned walk {attempt}");
        }
    });
    cx.run_until_parked();
    update(&view, cx, Disktree::open_review);
    cx.run_until_parked();
    update(&view, cx, |app, cx| {
        assert!(app.raw_inspection_hint().is_none());
        app.on_key_down(&escape, cx);
        assert_eq!(app.screen, Screen::Explore);
        app.open_review(cx);
        assert!(app.raw_inspection_hint().is_none(), "reuse the result");
        assert!(app.run.is_none());
    });
}

/// A successful linked Show exits Review and cancels its unfinished walk.
/// A missing path leaves Review and its pending inspection intact.
#[gpui_kit::test]
fn linked_show_cancels_pending_review_inspection(cx: &mut TestAppContext) {
    use disktree_link::{Request, Response};

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let junk = child_crumbs(app, &[], "junk");
        app.toggle_mark(&junk, cx);
        app.open_review(cx);
        let root = app.root_path.clone();
        let missing = Request::Show {
            path: root.join("absent"),
            root: root.clone(),
        };
        assert!(matches!(
            app.answer_agent(&missing, cx),
            Response::Error { .. }
        ));
        assert_eq!(app.screen, Screen::Review);
        assert!(app.raw_inspection.is_some());
        let known = Request::Show {
            path: root.join("keep"),
            root,
        };
        assert!(matches!(app.answer_agent(&known, cx), Response::Ok));
        assert_eq!(app.screen, Screen::Explore);
        assert_eq!(app.marks.len(), 1);
        assert!(app.raw_inspection.is_none());
    });
}

/// A result from an old selection or tree cannot change the mode, permit
/// confirmation or authorize removal of a later selection.
#[cfg(unix)]
#[gpui_kit::test]
fn review_inspection_discards_replaced_selection_and_scan(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    npm_cache(temp.path());
    let (view, cx) = view_over(temp.path(), cx);
    let _npm = npm_cleans(&view, cx, &temp.path().join(".npm"));
    update(&view, cx, |app, cx| {
        let cache = child_crumbs(app, &[], ".npm");
        app.toggle_mark(&cache, cx);
        app.open_review(cx);
        app.clear_marks(cx);
        let junk = child_crumbs(app, &[], "junk");
        app.toggle_mark(&junk, cx);
        app.removal_mode = RemovalMode::Permanent;
        app.open_review(cx);
    });
    cx.run_until_parked();
    read(&view, cx, |app| {
        assert!(app.raw_inspection_hint().is_none());
        assert_eq!(app.removal_mode, RemovalMode::Permanent);
    });
    update(&view, cx, |app, cx| {
        app.commit(false, cx);
        assert!(app.confirm_open, "current selection was checked");
        let cache = child_crumbs(app, &[], ".npm");
        app.toggle_mark(&cache, cx);
        app.confirm_delete(cx);
        assert!(app.run.is_none(), "changed marks revoke confirmation");
    });
    cx.run_until_parked();
    read(&view, cx, |app| {
        assert_eq!(app.removal_mode, RemovalMode::OwnerCleanup);
        assert!(!app.confirm_open);
    });
    update(&view, cx, |app, _| {
        // Same paths and marks, but a new complete scan has its own check.
        app.tree = Some(std::sync::Arc::new(
            scan(temp.path(), options()).expect("new scan"),
        ));
        assert!(app.raw_inspection_hint().is_some());
        app.removal_mode = RemovalMode::Permanent;
    });
    draw(cx);
    cx.run_until_parked();
    read(&view, cx, |app| {
        assert_eq!(app.removal_mode, RemovalMode::OwnerCleanup);
        assert!(app.run.is_none());
    });
    assert!(temp.path().join("junk/blob.bin").exists());
}

/// Rejected MCP `PrepareRemoval` requests must not launch wasted background
/// raw-inspection walks, and changing marks clears any cached/in-flight
/// inspection immediately.
#[gpui_kit::test]
fn agent_prepare_removal_skips_walk_on_rejected_request_and_clears_on_unmark(
    cx: &mut TestAppContext,
) {
    use disktree_link::{RemovalChoice, Request, Response};

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let sockets = socket_dir();
    #[cfg(not(windows))]
    let socket = sockets.path().join("rejected-prepare.sock");
    #[cfg(windows)]
    let socket = PathBuf::from(format!(
        r"\\.\pipe\pwrdisk-rejected-prepare-{}",
        sockets
            .path()
            .file_name()
            .expect("temp name")
            .to_string_lossy()
    ));
    let listener = disktree_link::Listener::bind_at(&socket).expect("link");
    update(&view, cx, |app, cx| {
        app.attach_agent(listener, cx);
        let crumbs = child_crumbs(app, &[], "junk");
        app.toggle_mark(&crumbs, cx);
    });
    // Decisions apply only to owner_cleanup: rejected before any walk starts.
    let invalid = Request::PrepareRemoval {
        mode: RemovalChoice::Permanent,
        decisions: Some(Vec::new()),
        files: None,
    };
    let reply = update(&view, cx, |app, cx| app.answer_agent(&invalid, cx));
    assert!(
        matches!(reply, Response::Error { ref message } if message.contains("owner_cleanup")),
        "expected owner_cleanup validation error, got {reply:?}"
    );
    read(&view, cx, |app| {
        assert!(
            app.raw_inspection.is_none(),
            "rejected PrepareRemoval must not spawn a background raw inspection"
        );
    });

    // A valid request starts raw inspection; unmarking immediately clears it
    // (dropping RawInspection cancels the background walk).
    let valid = Request::PrepareRemoval {
        mode: RemovalChoice::Permanent,
        decisions: None,
        files: None,
    };
    let reply = update(&view, cx, |app, cx| app.answer_agent(&valid, cx));
    assert!(
        matches!(reply, Response::Error { ref message } if message.contains("preparing"))
    );
    read(&view, cx, |app| {
        assert!(app.raw_inspection.is_some());
    });
    update(&view, cx, |app, cx| {
        app.unmark(&temp.path().join("junk"), cx);
    });
    read(&view, cx, |app| {
        assert!(
            app.raw_inspection.is_none(),
            "unmarking must clear and cancel in-flight raw inspection"
        );
    });
}

/// Non-cache inspection failures (such as unreadable subdirectories) must
/// keep raw removal blocked with their refusal reason without falsely
/// routing Review into Cache cleanup.
#[cfg(unix)]
#[gpui_kit::test]
fn review_keeps_raw_mode_when_inspection_fails_for_non_cache_reason(
    cx: &mut TestAppContext,
) {
    use std::os::unix::fs::PermissionsExt as _;

    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(
                &self.0,
                std::fs::Permissions::from_mode(0o755),
            );
        }
    }

    cx.update(init);
    let temp = fixture();
    let locked = temp.path().join("junk/locked");
    std::fs::create_dir(&locked).expect("locked dir");
    std::fs::write(locked.join("secret"), b"x").expect("secret");
    let (view, cx) = view_over(temp.path(), cx);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
        .expect("chmod 000");
    let _restore = Restore(locked);

    update(&view, cx, |app, cx| {
        let junk = child_crumbs(app, &[], "junk");
        app.toggle_mark(&junk, cx);
        app.removal_mode = RemovalMode::Permanent;
        app.open_review(cx);
    });
    cx.run_until_parked();
    draw(cx);
    read(&view, cx, |app| {
        let hint = app
            .raw_inspection_hint()
            .expect("refusal must remain visible");
        assert!(!hint.contains("preparing"), "{hint}");
        assert_eq!(
            app.removal_mode,
            RemovalMode::Permanent,
            "non-cache failure must not switch Review to OwnerCleanup: {hint}"
        );
        assert!(!app.confirm_open);
    });
}

/// Exporting a cache selection cannot substitute raw deletion for its owner.
#[cfg(unix)]
#[gpui_kit::test]
fn cache_exports_keep_marks_and_refuse_raw_scripts(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let selected = npm_cache(temp.path());
    let (view, cx) = view_over(temp.path(), cx);
    let _npm = npm_cleans(&view, cx, &temp.path().join(".npm"));
    update(&view, cx, |app, cx| {
        let file = app
            .crumbs_for_path(
                &npm_cache_dir(&app.root_path)
                    .join("content-v2")
                    .join("blob.bin"),
            )
            .expect("in the tree");
        app.toggle_mark(&file, cx);
        app.open_review(cx);
        let (list, count) = app.export_text(false).expect("marked list");
        assert_eq!(count, 1);
        assert_eq!(list, format!("{}\n", selected.display()));
        for mode in [
            RemovalMode::OwnerCleanup,
            RemovalMode::Permanent,
            RemovalMode::Trash,
        ] {
            app.removal_mode = mode;
            assert!(
                app.export_text(true)
                    .expect_err("no raw script")
                    .contains("owner cleanup")
            );
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                "keep".into(),
            ));
            app.copy_delete_script(cx);
            app.save_delete_script(cx);
            assert!(
                app.notice()
                    .as_ref()
                    .expect("refusal")
                    .0
                    .contains("owner cleanup")
            );
        }
    });
    assert_eq!(clipboard(cx), "keep", "refusal leaves clipboard alone");
    assert!(selected.exists());
    assert!(temp.path().join("junk/blob.bin").exists());
}

/// Cache classification steers review, but grants no generic deletion.
#[cfg(unix)]
#[gpui_kit::test]
fn cache_review_requires_owner_preview_and_never_falls_back_to_raw_removal(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let blob = npm_cache(temp.path());
    let (view, cx) = view_over(temp.path(), cx);
    let _npm = npm_cleans(&view, cx, &temp.path().join(".npm"));
    update(&view, cx, |app, cx| {
        let cache = app
            .crumbs_for_path(&npm_cache_dir(&app.root_path))
            .expect("in the tree");
        app.toggle_mark(&cache, cx);
        app.open_review(cx);
    });
    inspect_raw(&view, cx);
    update(&view, cx, |app, cx| {
        assert_eq!(app.removal_mode, RemovalMode::OwnerCleanup);
        // Confirm cannot execute a missing owner preview, even if reached
        // directly rather than through the disabled/preview UI.
        app.confirm_delete(cx);
        assert!(app.run.is_none());
        assert_eq!(app.screen, Screen::Review);
        assert!(app.cleanup_description().contains("Check owners"));
        // Neither explicit raw mode can silently replace owner cleanup.
        for mode in [RemovalMode::Permanent, RemovalMode::Trash] {
            app.removal_mode = mode;
            app.begin_removal(cx);
            assert!(app.run.is_none());
            assert!(
                app.notice()
                    .as_ref()
                    .expect("refusal")
                    .0
                    .contains("Cache cleanup")
            );
        }
        app.removal_mode = RemovalMode::OwnerCleanup;
        app.confirm_open = true;
        app.cancel_delete(cx);
        assert!(!app.confirm_open);
        assert!(app.run.is_none());
    });
    draw(cx);
    assert!(blob.exists());
    assert!(temp.path().join("junk/blob.bin").exists());
}

/// Worktrees whose runs left copies of tool caches under a fake home: no
/// installed owner would clean those, so Review keeps the person's mode,
/// exports a script, and Permanent deletes them.
#[gpui_kit::test]
fn a_worktree_with_a_copied_cache_is_deleted_like_any_other(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let home = temp.path().join("project/.eval/runs/stage1/profile/home");
    for path in [
        ".cache/pip/wheels/blob",
        ".cache/pip/http-v2/blob",
        ".npm/_cacache/content-v2/blob",
    ] {
        let file = home.join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).unwrap();
        std::fs::write(file, vec![b'x'; 10_000]).unwrap();
    }
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let project = child_crumbs(app, &[], "project");
        app.toggle_mark(&project, cx);
        app.removal_mode = RemovalMode::Permanent;
        app.open_review(cx);
    });
    cx.run_until_parked();
    draw(cx);
    let epoch = update(&view, cx, |app, cx| {
        assert_eq!(app.raw_inspection_hint(), None);
        assert_eq!(app.removal_mode, RemovalMode::Permanent);
        app.export_text(true).expect("an ordinary script");
        app.commit(false, cx);
        assert!(app.confirm_open, "{:?}", app.notice());
        app.confirm_delete(cx);
        assert_eq!(app.screen, Screen::Running, "{:?}", app.notice());
        app.run_epoch
    });
    let mut done = false;
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        done = update(&view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            app.screen == Screen::Done
        });
        if done {
            break;
        }
    }
    assert!(done, "the removal finished");
    read(&view, cx, |app| {
        assert_eq!(app.run_list.totals().failed, 0, "{:?}", app.notice());
    });
    assert!(!temp.path().join("project").exists());
    assert!(temp.path().join("junk/blob.bin").exists());
}

/// A folder that only sounds like a cache is an ordinary mark: Review
/// keeps the person's mode, and Trash or Permanent goes ahead.
#[gpui_kit::test]
fn a_cache_named_folder_is_an_ordinary_mark(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    for path in [
        "project/node_modules/.cache/babel-loader/blob.bin",
        "Library/Caches/com.example.app/blob.bin",
    ] {
        let file = temp.path().join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).unwrap();
        std::fs::write(file, vec![b'x'; 10_000]).unwrap();
    }
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        for name in [".cache", "project", "Library/Caches/com.example.app"] {
            let crumbs = app
                .crumbs_for_path(&app.root_path.join(name))
                .expect("in the tree");
            app.toggle_mark(&crumbs, cx);
        }
        let before = app.removal_mode;
        app.open_review(cx);
        assert_eq!(app.removal_mode, before, "Review keeps the user's mode");
        app.removal_mode = RemovalMode::Permanent;
    });
    inspect_raw(&view, cx);
    let epoch = update(&view, cx, |app, cx| {
        app.begin_removal(cx);
        assert_eq!(app.screen, Screen::Running, "{:?}", app.notice());
        app.run_epoch
    });
    let mut done = false;
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        done = update(&view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            app.screen == Screen::Done
        });
        if done {
            break;
        }
    }
    assert!(done, "the removal finished");
    read(&view, cx, |app| {
        assert_eq!(app.run_list.totals().failed, 0, "{:?}", app.notice());
    });
    for gone in [".cache", "project", "Library/Caches/com.example.app"] {
        assert!(!temp.path().join(gone).exists(), "{gone}");
    }
    assert!(temp.path().join("junk/blob.bin").exists());
}

/// An empty Marked or Worth a look is its header alone, at any height: the
/// hint and the "none" sit where a full section shows its count or total.
#[gpui_kit::test]
fn empty_panel_lists_are_one_line(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    draw(cx);
    // The header, and the gap before the section's hidden status line.
    let head =
        px((crate::ui::size::SECTION_HEAD.0 + crate::ui::space::XS.0) * 16.)
            + px(0.5);
    let marked = cx.debug_bounds("marked-section").expect("marked");
    let worth = cx.debug_bounds("worth-section").expect("worth a look");
    assert!(marked.size.height <= head, "{marked:?}");
    assert!(worth.size.height <= head, "{worth:?}");

    let crumbs = read(&view, cx, |app| {
        app.crumbs_for_path(&temp.path().join("junk"))
            .expect("present")
    });
    update(&view, cx, |app, cx| app.toggle_mark(&crumbs, cx));
    draw(cx);
    let marked = cx.debug_bounds("marked-section").expect("marked");
    assert!(marked.size.height > head, "a row: {marked:?}");
    assert!(cx.debug_bounds("marked-row-0").is_some());
}

/// Under 48 rem tall the selection's four figures are one line that opens
/// the grid, and an idle agent line gives way, so with an assessment
/// selected at 1200×600 Marked still starts in sight; suggestions may
/// scroll, the cart may not. The assessment itself never folds. A tall
/// window draws the grid as before.
#[gpui_kit::test]
fn a_short_panel_folds_the_selection_figures(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let output = temp.path().join("target/debug/deps");
    std::fs::create_dir_all(&output).unwrap();
    std::fs::write(output.join("libapp.rlib"), vec![b'x'; 200_000]).unwrap();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let (crumbs, _) = app
            .tree()
            .unwrap()
            .descend(Path::new("target/debug/deps"))
            .unwrap();
        app.selected = Some(crumbs);
        app.hovered = None;
        app.pointer_active = false;
        cx.notify();
    });
    cx.simulate_resize(gpui_kit::size(px(1200.), px(600.)));
    draw(cx);
    draw(cx);
    assert!(cx.debug_bounds("selection-summary").is_some(), "one line");
    assert!(
        cx.debug_bounds("selection-figures").is_none(),
        "grid folded"
    );
    assert!(
        cx.debug_bounds("artifact-suggested").is_some(),
        "never folds"
    );
    assert!(cx.debug_bounds("agent-line").is_none(), "idle line gone");
    // Secondary OS counters must not take the cart's height, regardless
    // of which optional measurements the filesystem supports.
    for native in [
        None,
        Some(disktree_core::space::NativeSpace {
            used: Some(80_000_000_000),
            available: None,
        }),
        Some(disktree_core::space::NativeSpace {
            used: Some(80_000_000_000),
            available: Some(20_000_000_000),
        }),
    ] {
        update(&view, cx, |app, cx| {
            app.space = Some(SpaceInfo {
                total: 100_000_000_000,
                free: 10_000_000_000,
                available: 10_000_000_000,
                native,
            });
            cx.notify();
        });
        draw(cx);
        let scroll = cx.debug_bounds("side-panel-scroll").unwrap();
        let marked = cx.debug_bounds("marked-section").unwrap();
        assert!(
            marked.bottom() <= scroll.bottom(),
            "Marked in sight: {marked:?} {scroll:?}, {native:?}"
        );
        assert!(cx.debug_bounds("disk-native-usage").is_none());
        assert!(cx.debug_bounds("disk-reclaimable").is_none());
    }

    // The chevron opens the grid, and it stays open for the session.
    click_on(cx, "selection-summary");
    draw(cx);
    assert!(read(&view, cx, |app| app.selection_details));
    assert!(cx.debug_bounds("selection-figures").is_some(), "opened");
    assert!(cx.debug_bounds("selection-summary").is_some(), "to close");
    click_on(cx, "selection-summary");
    draw(cx);
    assert!(cx.debug_bounds("selection-figures").is_none(), "closed");

    // Tall: the grid, no summary, and the invitation to connect an agent.
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    assert!(cx.debug_bounds("selection-summary").is_none());
    assert!(cx.debug_bounds("selection-figures").is_some());
    assert!(cx.debug_bounds("agent-line").is_some());
    assert!(cx.debug_bounds("disk-native-usage").is_some());
    assert!(cx.debug_bounds("disk-reclaimable").is_some());
}

/// A side panel list's header stays at the top of the list while its rows
/// scroll under it, and the next section pushes it up rather than covering
/// it, as PwrGit's and PwrAgnt's sidebars do.
#[gpui_kit::test]
fn panel_headers_stay_in_sight_while_their_list_scrolls(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    // Suggestions to scroll under the headers: the selection leads the
    // lists, so the fixture's own are too few to reach the top.
    for name in ["a", "b", "c", "d", "e", "f"] {
        let file = temp.path().join(name).join(".cache/blob.bin");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        // Sparse: the scan measures apparent size, and a suggestion has to
        // pass `insights::MIN_BYTES`.
        std::fs::File::create(file)
            .unwrap()
            .set_len(65 << 20)
            .unwrap();
    }
    let (view, cx) = view_over(temp.path(), cx);
    // Rows for Marked's header to stay above: empty, the section is only
    // its header.
    for name in ["junk", ".cache"] {
        let crumbs = read(&view, cx, |app| {
            app.crumbs_for_path(&temp.path().join(name))
                .expect("present")
        });
        update(&view, cx, |app, cx| app.toggle_mark(&crumbs, cx));
    }
    // Short enough that the lists scroll.
    cx.simulate_resize(gpui_kit::size(px(1100.), px(520.)));
    draw(cx);
    draw(cx);
    let scroll_to = |cx: &mut Window, y: f32| {
        update(&view, cx, |app, cx| {
            app.panel_scroll.set_offset(gpui_kit::point(px(0.), px(-y)));
            cx.notify();
        });
        draw(cx);
    };
    let list = cx.debug_bounds("side-panel-scroll").expect("the lists");
    // The selection leads the lists without a header of its own, so the
    // offsets below count from where Marked starts.
    let marked = cx.debug_bounds("marked-section").expect("marked");
    let start = f32::from(marked.top() - list.top());
    // Marked's last line just in sight: its header is pushed up by the
    // section's end, with Worth a look coming up below.
    let push = f32::from(marked.bottom() - list.top()) - 2.;
    assert!(
        read(&view, cx, |app| app.panel_scroll.max_offset().y) > px(push),
        "the lists must scroll for this test"
    );
    assert!(cx.debug_bounds("pinned-head").is_none(), "nothing at rest");

    // Marked's header leaves the top: its copy pins there.
    scroll_to(cx, start + 10.);
    let pinned = cx.debug_bounds("pinned-head").expect("pinned");
    assert_eq!(pinned.top(), list.top(), "{pinned:?} {list:?}");

    // A wheel over the pinned header still scrolls the list it heads.
    cx.simulate_event(gpui_kit::ScrollWheelEvent {
        position: pinned.center(),
        delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-10.))),
        ..Default::default()
    });
    draw(cx);
    assert!(
        read(&view, cx, |app| app.panel_scroll.offset().y) < px(-(start + 10.)),
        "the wheel reached the list"
    );

    // Worth a look comes up under it and pushes it off, never under it.
    scroll_to(cx, push);
    let pinned = cx.debug_bounds("pinned-head").expect("still pinned");
    let worth = cx.debug_bounds("worth-section").expect("worth a look");
    assert!(pinned.top() < list.top(), "pushed up: {pinned:?}");
    assert!(pinned.bottom() < worth.top(), "{pinned:?} {worth:?}");

    // Back at the top, nothing is pinned.
    scroll_to(cx, 0.);
    assert!(cx.debug_bounds("pinned-head").is_none());
}

/// What just happened is a toast that runs out, not a line in the panel
/// that stays for hours. A newer notice replaces it with a fresh
/// countdown; an error stays until closed.
#[gpui_kit::test]
fn notices_are_toasts_that_run_out(cx: &mut TestAppContext) {
    use gpui_omarchy::Status;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    update(&view, cx, |app, cx| {
        app.say("copied a thing", Status::Success, cx);
    });
    draw(cx);
    assert!(cx.debug_bounds("toast-notice").is_some(), "a toast");
    assert!(cx.debug_bounds("toast-notice-timer").is_some(), "it drains");

    // Half its time later a newer one takes its place, and its full time.
    let half = crate::toasts::ANSWER / 2;
    cx.executor().advance_clock(half);
    update(&view, cx, |app, cx| {
        app.say("nothing to copy", Status::Warning, cx);
    });
    cx.executor().advance_clock(half + half / 2);
    cx.run_until_parked();
    assert_eq!(
        read(&view, cx, Disktree::notice),
        Some(("nothing to copy".to_owned(), Status::Warning))
    );
    cx.executor().advance_clock(crate::toasts::ANSWER);
    cx.run_until_parked();
    draw(cx);
    assert_eq!(read(&view, cx, Disktree::notice), None, "gone");
    assert!(cx.debug_bounds("toast-notice").is_none());

    // An error stays, with no countdown, until × closes it.
    update(&view, cx, |app, cx| {
        app.say("could not save /x: denied", Status::Error, cx);
    });
    cx.executor().advance_clock(crate::toasts::ANSWER * 4);
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds("toast-notice").is_some(), "an error stays");
    assert!(cx.debug_bounds("toast-notice-timer").is_none());
    click_on(cx, "toast-close-notice");
    draw(cx);
    assert_eq!(read(&view, cx, Disktree::notice), None);

    // So does a warning that something failed on the person's behalf.
    update(&view, cx, |app, cx| {
        app.say_until_closed(
            "Remote identity changed; previous marks were cleared.",
            Status::Warning,
            cx,
        );
    });
    cx.executor().advance_clock(crate::toasts::ANSWER * 4);
    cx.run_until_parked();
    assert!(read(&view, cx, Disktree::notice).is_some(), "it stays");
}

/// Unmark all's notice carries Undo, which puts the marks back.
#[gpui_kit::test]
fn unmark_all_offers_undo_on_its_toast(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let junk = child_crumbs(app, &[], "junk");
        app.toggle_mark(&junk, cx);
        app.clear_marks(cx);
    });
    draw(cx);
    assert!(read(&view, cx, |app| app.marks.is_empty()));
    click_on(cx, "toast-undo");
    draw(cx);
    assert_eq!(read(&view, cx, |app| app.marks.len()), 1);
}

/// `junk` on a pretend 1 MB USB disk mounted inside the scan, the rest on
/// a boot disk of `boot` bytes, as Review's probe finds them.
fn two_disks(path: &Path, boot: u64) -> crate::mark_guard::Disk {
    if path.components().any(|part| part.as_os_str() == "junk") {
        crate::mark_guard::Disk {
            key: "usb".into(),
            capacity: 1_000_000,
            name: "/Volumes/USB".into(),
        }
    } else {
        crate::mark_guard::Disk {
            key: "boot".into(),
            capacity: boot,
            name: "/".into(),
        }
    }
}

/// The fixture on a pretend 1 MB disk, with `junk` (300 kB, 30% of it)
/// selected: past the default 5% limit.
fn over_limit_view<'a>(
    temp: &Path,
    cx: &'a mut TestAppContext,
) -> (Entity<Disktree>, &'a mut Window, Vec<usize>) {
    let (view, cx) = view_over(temp, cx);
    let junk = update(&view, cx, |app, cx| {
        // Every path on one pretend 1 MB disk.
        app.disk_probe = |_| {
            Ok(crate::mark_guard::Disk {
                key: "disk".into(),
                capacity: 1_000_000,
                name: "/".into(),
            })
        };
        app.space = Some(SpaceInfo {
            total: 1_000_000,
            free: 100_000,
            available: 100_000,
            native: None,
        });
        let junk = app
            .tree()
            .and_then(|tree| tree.find("junk").map(|(crumbs, _)| crumbs))
            .expect("the junk directory");
        app.select(Some(junk.clone()), cx);
        junk
    });
    draw(cx);
    (view, cx, junk)
}

/// Scroll the side panel by `distance` (positive moves its content up),
/// with the wheel over its lists, as a person would.
fn wheel_panel(cx: &mut Window, distance: gpui_kit::Pixels) {
    let scroll = cx.debug_bounds("side-panel-scroll").expect("the lists");
    cx.simulate_event(gpui_kit::ScrollWheelEvent {
        position: scroll.center(),
        delta: gpui_kit::ScrollDelta::Pixels(Point::new(px(0.), -distance)),
        modifiers: gpui_kit::Modifiers::none(),
        touch_phase: gpui_kit::TouchPhase::Moved,
    });
    draw(cx);
}

/// Property: wherever the chevron sits in the panel's scroll, the menu it
/// opens is entirely in the window and on top: a click on Mark anyway's
/// middle reaches Mark anyway. It once opened in the scroll's flow, below
/// the part in sight, so on a short window the click landed on the marked
/// total under it and the menu looked hidden behind that card.
#[gpui_kit::test]
fn the_mark_menu_opens_in_sight_wherever_the_chevron_is(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx, junk) = over_limit_view(temp.path(), cx);
    // Something small marked, so the marked total sits under the lists as
    // it did in the report.
    update(&view, cx, |app, cx| {
        let keep = app
            .tree()
            .and_then(|tree| tree.find("keep").map(|(crumbs, _)| crumbs))
            .expect("the keep directory");
        app.toggle_mark(&keep, cx);
    });
    for height in [480., 540., 600., 720., 900.] {
        for rem in [16., 20.] {
            let case = format!("{height} px at {rem} px a rem");
            cx.simulate_resize(gpui_kit::size(px(1200.), px(height)));
            cx.update(|window, _| window.set_rem_size(px(rem)));
            update(&view, cx, |app, cx| {
                app.panel_scroll.set_offset(Point::default());
                app.select(Some(junk.clone()), cx);
            });
            draw(cx);
            draw(cx);
            // The worst place for a menu that opens downward: the chevron
            // scrolled to the bottom edge of the lists.
            let scroll = cx.debug_bounds("side-panel-scroll").unwrap();
            let chevron = cx.debug_bounds("inspector-mark-more").unwrap();
            wheel_panel(cx, chevron.bottom() - scroll.bottom());
            let scroll = cx.debug_bounds("side-panel-scroll").unwrap();
            let chevron = cx.debug_bounds("inspector-mark-more").unwrap();
            assert!(
                chevron.top() >= scroll.top()
                    && chevron.bottom() <= scroll.bottom() + px(1.),
                "chevron in sight, {case}: {chevron:?} {scroll:?}"
            );

            click_on(cx, "inspector-mark-more");
            let menu = cx.debug_bounds("mark-menu").expect("menu open");
            assert!(
                menu.top() >= px(0.) && menu.bottom() <= px(height),
                "menu in the window, {case}: {menu:?}"
            );
            assert!(
                menu.bottom() <= chevron.top()
                    || menu.top() >= chevron.bottom(),
                "menu beside the chevron, not over it, {case}: {menu:?}"
            );
            click_on(cx, "mark-anyway");
            read(&view, cx, |app| {
                assert_eq!(app.mark_menu, None, "{case}");
                assert_eq!(app.marks.len(), 2, "Mark anyway reached, {case}");
            });
            update(&view, cx, |app, cx| app.toggle_mark(&junk, cx));
            assert_eq!(read(&view, cx, |app| app.marks.len()), 1, "{case}");
        }
    }
}

/// Which of the Mark menu's focus handles has focus: the chevron, Mark
/// anyway, Safety settings (by elimination inside the menu), the treemap,
/// or none of them.
/// A key pressed and released, as a person does: GPUI clicks a focused
/// button on the release, which `press` does not send.
fn activate(cx: &mut Window, key: &str) {
    let keystroke = gpui_kit::Keystroke::parse(key).unwrap();
    cx.simulate_event(gpui_kit::KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.simulate_event(gpui_kit::KeyUpEvent { keystroke });
    draw(cx);
}

fn mark_focus(view: &Entity<Disktree>, cx: &mut Window) -> &'static str {
    let (chevron, menu, anyway, root) = read(view, cx, |app| {
        (
            app.mark_more_focus.clone(),
            app.mark_menu_focus.clone(),
            app.mark_anyway_focus.clone(),
            app.focus.clone(),
        )
    });
    cx.update(|window, cx| {
        if chevron.is_focused(window) {
            "chevron"
        } else if anyway.is_focused(window) {
            "mark anyway"
        } else if menu.contains_focused(window, cx) {
            "safety settings"
        } else if root.is_focused(window) {
            "treemap"
        } else {
            "elsewhere"
        }
    })
}

/// Model: the Mark menu holds the keyboard as a system menu does. Opening
/// it, by click or by key, moves focus to Mark anyway; Tab and Shift-Tab
/// cycle its two buttons and never leave it; Escape closes it and returns
/// to the chevron; Enter on Mark anyway marks. It once left focus on the
/// treemap, and its buttons, drawn last, came after everything else in
/// the window's tab order.
#[gpui_kit::test]
fn the_mark_menu_takes_focus_and_keeps_tab_inside_it(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx, _) = over_limit_view(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);

    click_on(cx, "inspector-mark-more");
    assert!(cx.debug_bounds("mark-menu").is_some());
    assert_eq!(mark_focus(&view, cx), "mark anyway", "opened by click");
    // Tab and Shift-Tab, any number of times, stay on the two buttons.
    let mut expected = "mark anyway";
    for keys in ["tab", "tab", "tab", "shift-tab"] {
        press(cx, keys);
        expected = if expected == "mark anyway" {
            "safety settings"
        } else {
            "mark anyway"
        };
        assert_eq!(mark_focus(&view, cx), expected, "after {keys}");
    }
    assert!(
        cx.debug_bounds("mark-menu").is_some(),
        "Tab never closes it"
    );

    press(cx, "escape");
    assert!(cx.debug_bounds("mark-menu").is_none(), "Escape closes it");
    assert_eq!(mark_focus(&view, cx), "chevron", "and returns to it");
    read(&view, cx, |app| {
        assert!(app.selected.is_some(), "still selected");
    });

    // From the keyboard alone: Enter on the chevron opens it, focus goes
    // in, and Enter there marks.
    activate(cx, "enter");
    assert!(cx.debug_bounds("mark-menu").is_some(), "opened by Enter");
    assert_eq!(mark_focus(&view, cx), "mark anyway", "opened by key");
    activate(cx, "enter");
    read(&view, cx, |app| {
        assert_eq!(app.mark_menu, None);
        assert_eq!(app.marks.len(), 1, "Enter on Mark anyway marks");
    });
    assert_eq!(mark_focus(&view, cx), "treemap");
}

/// The ways a popover is opened and the container that holds its stops,
/// for the property below.
#[derive(Clone, Copy, Debug)]
enum Popover {
    MarkMenu,
    LegendMenu,
    AppMenu,
    Help,
}

impl Popover {
    const ALL: [Self; 4] =
        [Self::MarkMenu, Self::LegendMenu, Self::AppMenu, Self::Help];

    fn container(self, app: &Disktree) -> gpui_kit::FocusHandle {
        match self {
            Self::MarkMenu => app.mark_menu_focus.clone(),
            Self::LegendMenu => app.legend_menu_focus.clone(),
            Self::AppMenu | Self::Help => app.confirm_focus.clone(),
        }
    }

    fn is_open(self, app: &Disktree) -> bool {
        match self {
            Self::MarkMenu => app.mark_menu.is_some(),
            Self::LegendMenu => app.legend_menu_open,
            Self::AppMenu => app.app_menu_open,
            Self::Help => app.show_help,
        }
    }

    /// Whether Tab has more than one stop to visit in it. Help has one,
    /// its Close button, and the app menu none: its rows are the arrows',
    /// so Tab keeps focus on the menu itself.
    const fn has_several_stops(self) -> bool {
        matches!(self, Self::MarkMenu | Self::LegendMenu)
    }

    /// Whether it pulls focus in from the page rather than only keeping
    /// focus that is already inside it.
    const fn is_modal(self) -> bool {
        matches!(self, Self::AppMenu | Self::Help)
    }

    /// Opens it as a person would, and returns with focus inside it.
    fn open(self, view: &Entity<Disktree>, cx: &mut Window) {
        match self {
            Self::MarkMenu => click_on(cx, "inspector-mark-more"),
            Self::LegendMenu => click_on(cx, "legend-more"),
            Self::AppMenu => update(view, cx, Disktree::toggle_app_menu),
            Self::Help => update(view, cx, Disktree::open_help),
        }
        draw(cx);
        assert!(read(view, cx, |app| self.is_open(app)), "{self:?} opens");
        // Each takes focus as it opens; Tab is only the way in for one
        // that would not.
        for _ in 0..400 {
            if popover_holds_focus(self, view, cx) {
                return;
            }
            press(cx, "tab");
        }
        panic!("Tab never reached the {self:?}");
    }
}

fn popover_holds_focus(
    popover: Popover,
    view: &Entity<Disktree>,
    cx: &mut Window,
) -> bool {
    let container = read(view, cx, |app| popover.container(app));
    cx.update(|window, cx| container.contains_focused(window, cx))
}

/// Property: while a popover holds focus, Tab and Shift-Tab, in any order
/// and any number, keep focus inside it and leave it open. From the page,
/// Tab enters a modal one and leaves any other alone. GPUI paints a
/// popover after the rest of the window, so its stops come last in the
/// window's tab order; without a scope, Tab from its last stop walked
/// into the page under it. The legend's "+N" menu did exactly that, while
/// the dialogs, the app menu and the Mark menu each had a branch of
/// their own.
#[gpui_kit::test]
fn tab_never_leaves_the_popover_that_holds_focus(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx, _) = over_limit_view(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    // Long enough to wrap every popover's stops, both ways, more than
    // once; the walk turns at uneven points.
    let walk = ["tab"; 9].into_iter().chain(["shift-tab"; 13]).chain([
        "tab",
        "shift-tab",
        "tab",
        "tab",
    ]);
    for popover in Popover::ALL {
        popover.open(&view, cx);
        let mut stops = Vec::new();
        for (step, keys) in walk.clone().enumerate() {
            press(cx, keys);
            let case = format!("{popover:?}, step {step}: {keys}");
            assert!(read(&view, cx, |app| popover.is_open(app)), "{case}");
            assert!(popover_holds_focus(popover, &view, cx), "{case}");
            let focused = cx.update(|window, cx| window.focused(cx));
            if !stops.contains(&focused) {
                stops.push(focused);
            }
        }
        // Not vacuous: where there are stops, Tab moved between them.
        if popover.has_several_stops() {
            assert!(stops.len() > 1, "{popover:?} has stops to visit");
        }
        // From the page, Tab is pulled into a modal popover; an open menu
        // does not trap a keyboard that is working elsewhere.
        let root = read(&view, cx, |app| app.focus.clone());
        cx.update(|window, cx| window.focus(&root, cx));
        press(cx, "tab");
        assert_eq!(
            popover_holds_focus(popover, &view, cx),
            popover.is_modal(),
            "{popover:?}: Tab from the page"
        );
        // Closed from the page, as after a click there, so the next opens
        // from the page too. (From a focused control, Escape first
        // returns focus to the page.)
        cx.update(|window, cx| window.focus(&root, cx));
        press(cx, "escape");
        assert!(!read(&view, cx, |app| popover.is_open(app)), "{popover:?}");
    }
}

/// Where focus is, as the legend's "+N" menu sees it, for the models
/// below. `None` is focus on a handle no frame draws, which takes no keys.
fn legend_focus(view: &Entity<Disktree>, cx: &mut Window) -> &'static str {
    let (more, first, menu, root) = read(view, cx, |app| {
        (
            app.legend_more_focus.clone(),
            app.legend_menu_first_focus.clone(),
            app.legend_menu_focus.clone(),
            app.focus.clone(),
        )
    });
    let more_drawn = cx.debug_bounds("legend-more").is_some();
    let menu_drawn = cx.debug_bounds("legend-menu").is_some();
    cx.update(|window, cx| {
        if more.is_focused(window) {
            if more_drawn { "+N" } else { "+N, not drawn" }
        } else if first.is_focused(window) {
            if menu_drawn {
                "first chip"
            } else {
                "first chip, not drawn"
            }
        } else if menu.is_focused(window) {
            "menu"
        } else if menu.contains_focused(window, cx) {
            "another chip"
        } else if root.is_focused(window) {
            "treemap"
        } else {
            "elsewhere"
        }
    })
}

/// The chips drawn in the "+N" menu, top first, with their selectors.
fn legend_menu_chips(
    cx: &mut Window,
) -> Vec<(crate::legend::ChipId, &'static str, Bounds<Pixels>)> {
    use crate::legend::ChipId;
    let ids = std::iter::once(ChipId::Reclaimable)
        .chain(
            (0..disktree_core::classify::Category::LEGEND.len())
                .map(ChipId::Kind),
        )
        .chain((0..crate::palette::AGE_BUCKETS.len()).map(ChipId::Age));
    let mut chips: Vec<_> = ids
        .filter_map(|id| {
            let key: &'static str = Box::leak(
                format!(
                    "legend-menu-{}",
                    id.key().trim_start_matches("legend-")
                )
                .into_boxed_str(),
            );
            cx.debug_bounds(key).map(|bounds| (id, key, bounds))
        })
        .collect();
    chips.sort_by(|a, b| a.2.top().as_f32().total_cmp(&b.2.top().as_f32()));
    chips
}

fn legend_menu_is_open(view: &Entity<Disktree>, cx: &mut Window) -> bool {
    let open = read(view, cx, |app| app.legend_menu_open);
    assert_eq!(open, cx.debug_bounds("legend-menu").is_some(), "drawn");
    open
}

/// A view whose legend has a "+N" menu: the fixture holds no code and
/// other empty kinds, which wait there.
fn legend_menu_view<'a>(
    root: &Path,
    cx: &'a mut TestAppContext,
) -> (Entity<Disktree>, &'a mut Window) {
    cx.update(init);
    let (view, cx) = view_over(root, cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    draw(cx);
    assert!(cx.debug_bounds("legend-more").is_some(), "+N is drawn");
    (view, cx)
}

/// Model: the legend's "+N" menu holds the keyboard as the Mark menu
/// does. Opening it, by click, Enter or Space, moves focus to its first
/// chip; Escape from any chip closes it in one press and returns to
/// "+N". Opening once left focus on "+N", with the chips last in the
/// window's tab order, and Escape first sent focus to the page and only
/// closed the menu on a second press.
#[gpui_kit::test]
fn the_legend_menu_takes_focus_and_escape_returns_to_its_button(
    cx: &mut TestAppContext,
) {
    let temp = fixture();
    let (view, cx) = legend_menu_view(temp.path(), cx);
    for (open, close_from) in [
        ("click", "first chip"),
        ("enter", "first chip"),
        ("space", "another chip"),
        ("enter", "another chip"),
    ] {
        let case = format!("opened by {open}, Escape from {close_from}");
        if open == "click" {
            click_on(cx, "legend-more");
        } else {
            assert_eq!(legend_focus(&view, cx), "+N", "{case}");
            activate(cx, open);
        }
        assert!(legend_menu_is_open(&view, cx), "{case}: opens");
        assert_eq!(legend_focus(&view, cx), "first chip", "{case}");
        if close_from == "another chip" {
            press(cx, "tab");
            assert_eq!(legend_focus(&view, cx), "another chip", "{case}");
        }
        press(cx, "escape");
        assert!(!legend_menu_is_open(&view, cx), "{case}: one Escape");
        assert_eq!(legend_focus(&view, cx), "+N", "{case}: back to +N");
    }
}

/// Model: a chip chosen in the "+N" menu closes it and moves to the row,
/// and focus never stays behind in the removed menu. Chosen by key, focus
/// goes to "+N", ready for the next chip, or to the treemap once the menu
/// has emptied and "+N" with it; chosen by the pointer, to the treemap,
/// whose keys a pointer user expects. Each choice sets its chip once.
#[gpui_kit::test]
fn a_chip_chosen_in_the_legend_menu_leaves_focus_where_keys_work(
    cx: &mut TestAppContext,
) {
    use crate::legend::Chip;

    let temp = fixture();
    let (view, cx) = legend_menu_view(temp.path(), cx);
    // By the pointer: the menu's first chip.
    click_on(cx, "legend-more");
    let (first, key, _) = legend_menu_chips(cx)[0];
    click_on(cx, key);
    assert!(!legend_menu_is_open(&view, cx), "a click closes it");
    assert_eq!(read(&view, cx, |app| app.legend.get(first)), Chip::Only);
    assert_eq!(legend_focus(&view, cx), "treemap", "by the pointer");

    // By key, each in turn, until the menu has no chips left, with each
    // of the keys that choose: Enter, Space and `o`.
    let mut chosen = 0;
    let mut used_o = false;
    for step in 0..40 {
        if cx.debug_bounds("legend-more").is_none() {
            break;
        }
        let case = format!("step {step}");
        if legend_focus(&view, cx) != "+N" {
            assert_eq!(legend_focus(&view, cx), "treemap", "{case}");
            press(cx, "tab");
            let more = read(&view, cx, |app| app.legend_more_focus.clone());
            for _ in 0..200 {
                if cx.update(|window, _| more.is_focused(window)) {
                    break;
                }
                press(cx, "tab");
            }
        }
        assert_eq!(legend_focus(&view, cx), "+N", "{case}");
        activate(cx, "enter");
        assert_eq!(legend_focus(&view, cx), "first chip", "{case}");
        let (first, _, _) = legend_menu_chips(cx)[0];
        let before = read(&view, cx, |app| app.legend.get(first));
        assert_eq!(before, Chip::Shown, "{case}: menu chips are unset");
        // `o` shows only this chip and returns the others to the menu,
        // so it chooses once, first; the rest add to the set.
        let solo =
            step == 0 && read(&view, cx, |app| app.legend.offers_only(first));
        let keys = if solo {
            "o"
        } else {
            ["enter", "space"][step % 2]
        };
        activate(cx, keys);
        let after = read(&view, cx, |app| app.legend.get(first));
        assert_ne!(after, Chip::Shown, "{case}: {keys} sets {first:?}");
        if solo {
            used_o = true;
        } else {
            assert_eq!(after, Chip::Only, "{case}: {keys} cycles once");
        }
        assert!(!legend_menu_is_open(&view, cx), "{case}: {keys} closes");
        let landed = legend_focus(&view, cx);
        let more_drawn = cx.debug_bounds("legend-more").is_some();
        assert_eq!(
            landed,
            if more_drawn { "+N" } else { "treemap" },
            "{case}: after {keys}"
        );
        chosen += 1;
    }
    assert!(chosen > 1, "not vacuous: {chosen} chosen by key");
    assert!(used_o, "`o` chose too");
    assert!(cx.debug_bounds("legend-more").is_none(), "the menu emptied");
}

/// Model: Enter or Space on a chip on the row cycles it one step and
/// leaves focus on it. The chip handled both on key-down and, as GPUI
/// turns them into a click on release, in its click handler: one press
/// cycled twice and sent focus to the treemap.
#[gpui_kit::test]
fn a_key_on_a_row_chip_cycles_it_once_and_keeps_focus(cx: &mut TestAppContext) {
    let temp = fixture();
    let (view, cx) = legend_menu_view(temp.path(), cx);
    // Focus on a chip on the row: the stop before "+N".
    click_on(cx, "legend-more");
    press(cx, "escape");
    assert_eq!(legend_focus(&view, cx), "+N");
    press(cx, "shift-tab");
    let on_chip = cx.update(|window, cx| window.focused(cx));
    assert!(on_chip.is_some(), "a stop before +N");
    for keys in ["enter", "space", "enter", "space", "enter", "space"] {
        let before = read(&view, cx, |app| app.legend.clone());
        activate(cx, keys);
        let after = read(&view, cx, |app| app.legend.clone());
        // Exactly one chip, one step: some chip's cycle gives `after`.
        let ids = std::iter::once(crate::legend::ChipId::Reclaimable)
            .chain(
                (0..disktree_core::classify::Category::LEGEND.len())
                    .map(crate::legend::ChipId::Kind),
            )
            .chain(
                (0..crate::palette::AGE_BUCKETS.len())
                    .map(crate::legend::ChipId::Age),
            );
        let once = ids.into_iter().any(|id| {
            let mut stepped = before.clone();
            stepped.cycle(id);
            stepped == after
        });
        assert!(once, "{keys}: one step, {before:?} to {after:?}");
        let focused = cx.update(|window, cx| window.focused(cx));
        assert_eq!(focused, on_chip, "{keys}: focus stays on the chip");
    }
}

/// Whether focus is on a control the last frame drew. Every control,
/// popovers included, is drawn under the root, so a focused handle the
/// root does not contain is one no frame drew, where no key reaches.
fn focus_is_drawn(view: &Entity<Disktree>, cx: &mut Window) -> bool {
    let root = read(view, cx, |app| app.focus.clone());
    cx.update(|window, cx| {
        window.focused(cx).is_some() && root.contains_focused(window, cx)
    })
}

/// Property: focus is never left on a control that stopped being drawn.
/// Whatever stop Tab reached, narrowing the window, which folds toolbar
/// controls into ⋮ and drops the side panel, leaves focus on something
/// drawn; so does a chip on the legend's row going back to "+N", and the
/// Mark menu closing without being told where focus goes. GPUI kept focus
/// on such a handle, and the keyboard seemed dead until Escape.
#[gpui_kit::test]
fn focus_never_stays_on_a_control_that_is_no_longer_drawn(
    cx: &mut TestAppContext,
) {
    use crate::legend::{Chip, ChipId};
    use disktree_core::classify::Category;

    cx.update(init);
    let temp = fixture();
    let (view, cx, _) = over_limit_view(temp.path(), cx);
    let wide = gpui_kit::size(px(1440.), px(900.));
    // Under the toolbar's tightest fit and the side panel's width.
    let narrow = gpui_kit::size(px(560.), px(900.));
    cx.simulate_resize(wide);
    draw(cx);
    draw(cx);
    let root = read(&view, cx, |app| app.focus.clone());

    // Every stop Tab reaches from the page, then the window narrows.
    let mut stranded = 0;
    for stops in 1..=80 {
        cx.update(|window, cx| window.focus(&root, cx));
        draw(cx);
        for _ in 0..stops {
            press(cx, "tab");
        }
        let on = cx.update(|window, cx| window.focused(cx));
        assert!(focus_is_drawn(&view, cx), "stop {stops} is drawn");
        if stops > 1 && on == Some(root.clone()) {
            break;
        }
        cx.simulate_resize(narrow);
        draw(cx);
        let now = cx.update(|window, cx| window.focused(cx));
        if now != on {
            stranded += 1;
        }
        assert!(focus_is_drawn(&view, cx), "stop {stops} once narrowed");
        cx.simulate_resize(wide);
        draw(cx);
    }
    assert!(stranded > 0, "not vacuous: some focused stop went away");

    // A chip on the row that goes back to "+N": the fixture holds no
    // code, so Code is on the row only while set.
    let code = ChipId::Kind(
        Category::LEGEND
            .iter()
            .position(|kind| *kind == Category::Code)
            .unwrap(),
    );
    update(&view, cx, |app, cx| {
        app.clear_legend(None, cx);
        app.cycle_legend(code, cx);
    });
    draw(cx);
    let key = Box::leak(code.key().into_boxed_str());
    let chip = cx.debug_bounds(key).expect("set: on the row");
    // A press without a release on it: focus, and no click.
    cx.simulate_mouse_down(
        chip.center(),
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    cx.simulate_mouse_up(
        gpui_kit::point(px(1.), px(899.)),
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    draw(cx);
    assert!(focus_is_drawn(&view, cx));
    assert_ne!(
        cx.update(|window, cx| window.focused(cx)),
        Some(root.clone())
    );
    // Only, Hidden, then Shown: back in the menu.
    activate(cx, "space");
    activate(cx, "space");
    assert_eq!(read(&view, cx, |app| app.legend.get(code)), Chip::Shown);
    assert!(cx.debug_bounds(key).is_none(), "back in the menu");
    assert!(focus_is_drawn(&view, cx), "the chip went");

    // The Mark menu closed by something other than its own keys, as the
    // mark guard does.
    click_on(cx, "inspector-mark-more");
    assert_eq!(mark_focus(&view, cx), "mark anyway");
    update(&view, cx, |app, cx| {
        app.mark_menu = None;
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("mark-menu").is_none());
    assert!(focus_is_drawn(&view, cx), "the Mark menu went");
}

/// Model: a press on the "+N" menu's padding, between its chips, keeps
/// the menu open with focus inside it, so its keys still work: Tab reaches
/// a chip and one Escape closes it, back to "+N". Such a press once took
/// focus from the page to the menu's container, where the treemap's keys
/// went unheard and Escape had to be pressed twice.
#[gpui_kit::test]
fn a_press_on_the_legend_menu_padding_leaves_its_keys_working(
    cx: &mut TestAppContext,
) {
    let temp = fixture();
    let (view, cx) = legend_menu_view(temp.path(), cx);
    for then in ["escape", "tab"] {
        click_on(cx, "legend-more");
        let menu = cx.debug_bounds("legend-menu").expect("menu");
        let (_, _, chip) = legend_menu_chips(cx)[0];
        // Inside the menu, above its first chip: its padding.
        let at =
            gpui_kit::point(chip.center().x, (menu.top() + chip.top()) / 2.);
        assert!(menu.contains(&at) && !chip.contains(&at), "{at:?}");
        cx.simulate_mouse_down(
            at,
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::none(),
        );
        cx.simulate_mouse_up(
            at,
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::none(),
        );
        draw(cx);
        assert!(legend_menu_is_open(&view, cx), "{then}: still open");
        let focus = legend_focus(&view, cx);
        assert!(
            matches!(focus, "menu" | "first chip" | "another chip"),
            "{then}: focus inside the menu, not {focus}"
        );
        if then == "tab" {
            press(cx, "tab");
            let focus = legend_focus(&view, cx);
            assert!(
                matches!(focus, "first chip" | "another chip"),
                "Tab reaches a chip, not {focus}"
            );
        }
        press(cx, "escape");
        assert!(!legend_menu_is_open(&view, cx), "{then}: one Escape");
        assert_eq!(legend_focus(&view, cx), "+N", "{then}");
        let root = read(&view, cx, |app| app.focus.clone());
        cx.update(|window, cx| window.focus(&root, cx));
    }
}

/// Whether a bar is drawn for each scroll area, against what its handle
/// says: present exactly when the area's content is taller than it.
/// Returns which areas scrolled, so a run can show it was not vacuous.
fn bars_follow_extents(
    cx: &mut Window,
    areas: &[(&str, &'static str, gpui_kit::ScrollHandle)],
    case: &str,
) -> Vec<bool> {
    areas
        .iter()
        .map(|(name, bar, handle)| {
            let scrolls = crate::scroll_bar::Extent::of(handle).scrolls;
            assert_eq!(
                cx.debug_bounds(bar).is_some(),
                scrolls,
                "{name} bar, {case}"
            );
            scrolls
        })
        .collect()
}

/// Model: every scroll area draws its bar exactly while its content is
/// taller than it, and never otherwise. GPUI's scrolling paints no bar, and
/// before this no scroll area in PwrDisk drew one: a long list, the help,
/// Review and Settings all scrolled with nothing to say so.
#[gpui_kit::test]
fn every_scroll_area_draws_its_bar_exactly_while_it_overflows(
    cx: &mut TestAppContext,
) {
    use crate::settings::{Pane, SettingsWindow};
    cx.update(init);
    let temp = fixture();
    for index in 0..80 {
        let file = temp.path().join(format!("many/file-{index:02}.txt"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, vec![b'x'; 1_000 + index]).unwrap();
    }
    let mut seen = vec![false; 5];
    let mut fits = false;
    {
        let (view, cx) = view_over(temp.path(), cx);
        for (width, height) in [(1100., 460.), (1600., 2600.)] {
            let case = format!("{width}×{height}");
            cx.simulate_resize(gpui_kit::size(px(width), px(height)));
            update(&view, cx, |app, cx| {
                app.screen = Screen::Explore;
                app.file_list = true;
                let many = app
                    .tree()
                    .and_then(|tree| tree.find("many").map(|(c, _)| c))
                    .expect("many");
                app.go_to(many, cx);
            });
            draw(cx);
            draw(cx);
            let file = read(&view, cx, |app| app.file_scroll.clone());
            let list = bars_follow_extents(
                cx,
                &[("file list", "file-rows-bar", file)],
                &case,
            );
            seen[0] |= list[0];
            fits |= !list[0];

            update(&view, cx, Disktree::open_help);
            draw(cx);
            draw(cx);
            let help = read(&view, cx, |app| app.help_scroll.clone());
            let shown = bars_follow_extents(
                cx,
                &[("help", "help-scroll-bar", help)],
                &case,
            );
            seen[1] |= shown[0];
            fits |= !shown[0];
            press(cx, "escape");

            // Every file marked, then Review: a long list beside the
            // summary, in a screen that scrolls on a short window.
            update(&view, cx, |app, cx| {
                if app.marks.is_empty() {
                    for index in 0..80 {
                        let name = format!("file-{index:02}.txt");
                        let crumbs = app
                            .tree()
                            .and_then(|tree| tree.find(&name).map(|(c, _)| c))
                            .expect("a file");
                        app.toggle_mark(&crumbs, cx);
                    }
                }
                app.open_review(cx);
            });
            draw(cx);
            draw(cx);
            let handles = read(&view, cx, |app| {
                (
                    app.marked_scroll.clone(),
                    app.summary_scroll.clone(),
                    app.review_scroll.clone(),
                )
            });
            let review = bars_follow_extents(
                cx,
                &[
                    ("marked list", "marked-list-bar", handles.0),
                    ("review summary", "review-summary-bar", handles.1),
                    ("review screen", "review-scroll-bar", handles.2),
                ],
                &case,
            );
            // The list, or the screen around it, takes what does not fit.
            seen[2] |= review[0] || review[2];
            fits |= review.iter().any(|scrolls| !scrolls);
        }
    }
    {
        let (view, cx) =
            cx.add_window_view(|_, cx| SettingsWindow::new(Pane::Safety, cx));
        for height in [480., 2400.] {
            cx.simulate_resize(gpui_kit::size(px(640.), px(height)));
            draw(cx);
            draw(cx);
            let pane =
                view.read_with(cx, |window, _| window.pane_scroll.clone());
            let shown = bars_follow_extents(
                cx,
                &[("settings", "settings-scroll-bar", pane)],
                &format!("settings at {height}"),
            );
            seen[3] |= shown[0];
            fits |= !shown[0];
        }
    }
    seen[4] = fits;
    assert_eq!(
        seen,
        vec![true; 5],
        "file list, help, review, settings each scrolled once, and some \
         area fit"
    );
}

/// Frames the window has asked for since the last draw: what GPUI would
/// draw next with no input. Tests have no display link, so a request only
/// shows here.
fn frames_asked(cx: &mut Window) -> usize {
    cx.update(gpui_kit::Window::simulate_next_frame)
}

/// Draw until nothing asks for another frame: transitions, such as a
/// button's fill, run on the test clock, which moves a frame at a time
/// here. Bounded, as a transition is.
fn settle(cx: &mut Window) {
    for _ in 0..600 {
        draw(cx);
        if frames_asked(cx) == 0 {
            return;
        }
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(16));
    }
    panic!("the window kept asking for frames");
}

/// The help, which overflows on a short window, shows its bar by its
/// second frame. That the first asks for the second, with nothing else
/// moving, is `scroll_bar`'s own test.
#[gpui_kit::test]
fn a_bar_shows_on_the_frame_after_its_area_first_overflows(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1100.), px(420.)));
    draw(cx);
    draw(cx);
    update(&view, cx, Disktree::open_help);
    draw(cx);
    let _ = frames_asked(cx);
    draw(cx);
    let help = read(&view, cx, |app| app.help_scroll.clone());
    assert!(crate::scroll_bar::Extent::of(&help).scrolls, "it overflows");
    assert!(cx.debug_bounds("help-scroll-bar").is_some(), "and shows it");
}

/// Property: the Mark menu stays beside its chevron when the chevron
/// moves under it, here as the compact panel's details open above it, on
/// the next frame with no input. The frame it asked for came from layout
/// through `refresh`, which GPUI ignores while it draws, so the menu stayed
/// where the chevron had been.
#[gpui_kit::test]
fn the_mark_menu_follows_its_chevron_on_the_next_frame(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx, _) = over_limit_view(temp.path(), cx);
    // Short enough for the compact panel: a summary line whose details
    // open above the chevron, while nothing else changes size.
    cx.simulate_resize(gpui_kit::size(px(1440.), px(700.)));
    update(&view, cx, |app, _| app.selection_details = false);
    draw(cx);
    click_on(cx, "inspector-mark-more");
    let beside = |cx: &mut Window| {
        let chevron = cx.debug_bounds("inspector-mark-more").unwrap();
        let menu = cx.debug_bounds("mark-menu").unwrap();
        (menu.right() - chevron.right()).abs() < px(1.)
            && ((menu.top() - chevron.bottom()).abs() < px(8.)
                || (chevron.top() - menu.bottom()).abs() < px(8.))
    };
    assert!(beside(cx), "opened beside the chevron");
    let before = cx.debug_bounds("inspector-mark-more").unwrap();
    // Nothing else is moving, so a frame asked for now is the menu's.
    settle(cx);
    update(&view, cx, |app, cx| {
        app.selection_details = true;
        cx.notify();
    });
    draw(cx);
    let after = cx.debug_bounds("inspector-mark-more").unwrap();
    assert!(
        after.top() > before.top() + px(10.),
        "the chevron moved down"
    );
    assert!(read(&view, cx, |app| app.mark_menu.is_some()), "still open");
    assert!(frames_asked(cx) > 0, "the move asks for another frame");
    draw(cx);
    assert!(beside(cx), "and the menu follows the chevron");
}

/// Model: the chevron toggles its menu. A press on it while the menu is
/// open closes the menu and the release does not open it again, though a
/// frame is drawn between them, as one is for a person's click. The menu's
/// press-outside closed it first, so the click saw it closed and reopened.
#[gpui_kit::test]
fn the_chevron_closes_the_mark_menu_it_opened(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx, _) = over_limit_view(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    for round in 0..2 {
        click_on(cx, "inspector-mark-more");
        assert!(read(&view, cx, |app| app.mark_menu.is_some()), "{round}");
        let chevron = cx.debug_bounds("inspector-mark-more").unwrap();
        let none = gpui_kit::Modifiers::none();
        cx.simulate_mouse_down(
            chevron.center(),
            gpui_kit::MouseButton::Left,
            none,
        );
        draw(cx);
        cx.simulate_mouse_up(
            chevron.center(),
            gpui_kit::MouseButton::Left,
            none,
        );
        draw(cx);
        assert!(
            read(&view, cx, |app| app.mark_menu.is_none()),
            "a second click closes it, round {round}"
        );
        assert!(cx.debug_bounds("mark-menu").is_none(), "{round}");
    }
}

/// Model: taking a bar is scrolling by hand, as the wheel is. Logs stops
/// following live lines and the removal's list stops following the item
/// in hand, or the next line or report pulls the list back under the
/// pointer.
#[gpui_kit::test]
fn taking_a_bar_stops_a_list_from_following(cx: &mut TestAppContext) {
    use crate::run_list::{Item, RunList, Status};
    let line = |number: usize| {
        format!("2026-10-31T12:00:00.000-04:00 INFO  pwrdisk: line {number}\n")
    };
    let text: String = (1..=200).map(line).collect();
    {
        let (_dir, _path, view, cx) = logs_over(cx, &text);
        assert!(view.read_with(cx, |logs, _| logs.live), "follows at first");
        let bar = cx.debug_bounds("logs-bar").expect("200 lines overflow");
        cx.simulate_mouse_down(
            bar.center(),
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::none(),
        );
        draw(cx);
        assert!(
            !view.read_with(cx, |logs, _| logs.live),
            "taking the bar pauses Live"
        );
    }
    let mut cx = TestAppContext::single();
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), &mut cx);
    let path = |index: usize| temp.path().join(format!("dir-{index:03}"));
    update(&view, cx, |app, cx| {
        app.run_list = RunList::new(
            (0..80)
                .map(|index| Item {
                    target: disktree_core::removal::Target {
                        path: path(index),
                        bytes: 1_000,
                        is_dir: true,
                        hidden: false,
                    },
                    category: disktree_core::classify::Category::Other,
                    reclaim: None,
                    private: None,
                    entries: None,
                    partial: 0,
                    status: Status::Waiting,
                })
                .collect(),
        );
        app.screen = Screen::Running;
        app.run_checked = true;
        app.run_list.scrolled_by_hand = false;
        cx.notify();
    });
    draw(cx);
    draw(cx);
    let bar = cx.debug_bounds("run-list-bar").expect("80 rows overflow");
    cx.simulate_mouse_down(
        bar.center(),
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    draw(cx);
    assert!(
        read(&view, cx, |app| app.run_list.scrolled_by_hand),
        "taking the bar stops following"
    );
}

/// Model: the side panel's lists show their extent exactly when they
/// scroll. A bar, in the gutter beside the content rather than over its
/// buttons, while the content is taller than the space; a fade and a
/// hairline on each edge with more beyond it, and none on an edge with
/// nothing beyond. Before, no scroll area in PwrDisk drew a bar at all, so
/// a cut-off button looked covered by the card below it.
#[gpui_kit::test]
fn the_panel_scroll_shows_its_extent_only_while_it_scrolls(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx, _) = over_limit_view(temp.path(), cx);
    let mut seen = (false, false);
    let mut check = |cx: &mut Window, case: &str| {
        let (offset, max) = read(&view, cx, |app| {
            (app.panel_scroll.offset().y, app.panel_scroll.max_offset().y)
        });
        let scrolls = max > px(0.5);
        if scrolls {
            seen.0 = true;
        } else {
            seen.1 = true;
        }
        let bar = cx.debug_bounds("side-panel-scrollbar");
        assert_eq!(bar.is_some(), scrolls, "bar, {case}: max {max:?}");
        if let Some(bar) = bar {
            let scroll = cx.debug_bounds("side-panel-scroll").unwrap();
            let panel = cx.debug_bounds("side-panel").unwrap();
            assert!(bar.left() >= scroll.right(), "in the gutter, {case}");
            assert!(bar.right() <= panel.right(), "in the panel, {case}");
        }
        assert_eq!(
            cx.debug_bounds("side-panel-more-above").is_some(),
            scrolls && offset < px(-0.5),
            "top edge, {case}: {offset:?}"
        );
        assert_eq!(
            cx.debug_bounds("side-panel-more-below").is_some(),
            scrolls && offset > -max + px(0.5),
            "bottom edge, {case}: {offset:?} of {max:?}"
        );
    };
    for height in [360., 480., 600., 900., 1400.] {
        let case = format!("{height} px");
        cx.simulate_resize(gpui_kit::size(px(1200.), px(height)));
        update(&view, cx, |app, _| {
            app.panel_scroll.set_offset(Point::default());
        });
        draw(cx);
        draw(cx);
        check(cx, &format!("{case}, at the top"));
        wheel_panel(cx, px(40.));
        check(cx, &format!("{case}, part way"));
        wheel_panel(cx, px(10_000.));
        check(cx, &format!("{case}, at the end"));
    }
    assert_eq!(
        seen,
        (true, true),
        "both a panel that scrolls and one that fits"
    );
}

/// Past the limit, Space marks nothing; only the chevron's Mark anyway
/// does, and Review then wants the phrase before anything is removed.
#[gpui_kit::test]
fn past_the_limit_marking_needs_mark_anyway_and_review_the_phrase(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx, _) = over_limit_view(temp.path(), cx);
    assert!(cx.debug_bounds("mark-guard").is_some());
    assert!(cx.debug_bounds("inspector-mark-more").is_some());

    press(cx, "space");
    read(&view, cx, |app| {
        assert!(app.marks.is_empty());
        assert!(app.notice().is_some_and(|(notice, _)| {
            notice.contains("30%") && notice.contains("5% limit")
        }));
    });

    click_on(cx, "inspector-mark-more");
    assert!(cx.debug_bounds("mark-menu").is_some());
    click_on(cx, "mark-anyway");
    read(&view, cx, |app| {
        assert_eq!(app.marks.len(), 1);
        assert_eq!(app.mark_menu, None);
    });

    update(&view, cx, |app, _| {
        app.removal_mode = RemovalMode::Permanent;
    });
    press(cx, "c");
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Review);
    assert!(cx.debug_bounds("over-limit-gate").is_some());
    assert!(cx.debug_bounds("over-limit-matched").is_none());

    // Enter commits nothing until the phrase is typed.
    press(cx, "enter");
    read(&view, cx, |app| {
        assert!(!app.confirm_open);
        assert!(app.run.is_none());
        assert!(app.notice().is_some_and(|(notice, _)| {
            notice.contains("delete 30% of my disk")
        }));
    });

    // Close is not enough, and neither is the other mode's verb.
    click_on(cx, "over-limit-phrase");
    cx.simulate_input("trash 30% of my disk");
    draw(cx);
    assert!(cx.debug_bounds("over-limit-matched").is_none());
    let typed = "trash 30% of my disk".chars().count();
    cx.simulate_keystrokes(&vec!["backspace"; typed].join(" "));
    cx.simulate_input("Delete 30%  of my disk");
    draw(cx);
    assert!(cx.debug_bounds("over-limit-matched").is_some());
    // What the worker is held to is what was typed, not the 5% setting:
    // a share that grew past 30% since is refused there.
    update(&view, cx, |app, cx| {
        let plan = app.plan();
        let ceilings = app.removal_limit(&plan, cx).expect("confirmed");
        assert_eq!(ceilings.of("disk").percent(), 30);
    });

    // Enter in the field commits, and the permanent dialog still asks.
    cx.simulate_keystrokes("enter");
    draw(cx);
    assert!(read(&view, cx, |app| app.confirm_open));
    assert!(
        temp.path().join("junk").exists(),
        "nothing has happened yet"
    );
    press(cx, "enter");
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Running);
    let epoch = read(&view, cx, |app| app.run_epoch);
    let mut finished = false;
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        finished = update(&view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            app.screen == Screen::Done
        });
        if finished {
            break;
        }
    }
    assert!(finished, "the removal finished");
    assert!(!temp.path().join("junk").exists());
    assert!(temp.path().join("keep/notes.txt").exists());
    // The phrase confirmed that removal only: the next one asks again.
    read(&view, cx, |app| {
        assert!(app.over_phrase.is_none());
        assert_eq!(app.over_ticked, None);
    });
}

/// A mark on a disk mounted inside the scan counts against that disk, not
/// the scanned one. Review names each disk past the limit, and the worker
/// holds each to the share confirmed for it and every other to the limit:
/// 30% confirmed for one disk lets nothing past 5% on another.
#[gpui_kit::test]
fn past_the_limit_review_names_each_disk_and_holds_each_to_its_own_share(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let (view, cx, junk) = over_limit_view(temp.path(), cx);
    let keep = update(&view, cx, |app, cx| {
        // A boot disk large enough that nothing here nears its limit.
        app.disk_probe = |path| Ok(two_disks(path, 1_000_000_000));
        app.removal_mode = RemovalMode::Permanent;
        app.mark_anyway(&junk, cx);
        app.open_review(cx);
        app.tree()
            .and_then(|tree| tree.find("keep").map(|(crumbs, _)| crumbs))
            .expect("the keep directory")
    });
    draw(cx);

    // Only the USB disk is past the limit, and the gate says which.
    assert!(cx.debug_bounds("over-limit-disk-0").is_some());
    assert!(cx.debug_bounds("over-limit-disk-1").is_none());
    update(&view, cx, |app, _| {
        let gate = app.removal_gate(&app.plan()).expect("past the limit");
        assert_eq!(gate.summary(), "30% of /Volumes/USB");
        assert_eq!(app.gate_phrase(&gate), "delete 30% of my disk");
    });
    click_on(cx, "over-limit-phrase");
    cx.simulate_input("delete 30% of my disk");
    draw(cx);
    assert!(cx.debug_bounds("over-limit-matched").is_some());
    update(&view, cx, |app, cx| {
        let plan = app.plan();
        let ceilings = app.removal_limit(&plan, cx).expect("confirmed");
        assert_eq!(ceilings.of("usb").percent(), 30);
        assert_eq!(ceilings.of("boot").percent(), 5, "not confirmed");
    });

    // `keep` takes a small boot disk past the limit too: the gate lists
    // both, the phrase names both shares, and the one typed is no longer
    // enough.
    update(&view, cx, |app, cx| {
        // A 10 kB boot disk, which `keep` (1 kB) takes past the limit.
        app.disk_probe = |path| Ok(two_disks(path, 10_000));
        app.screen = Screen::Explore;
        app.mark_anyway(&keep, cx);
        app.open_review(cx);
    });
    draw(cx);
    assert!(cx.debug_bounds("over-limit-disk-0").is_some());
    assert!(cx.debug_bounds("over-limit-disk-1").is_some());
    assert!(cx.debug_bounds("over-limit-matched").is_none());
    update(&view, cx, |app, cx| {
        let plan = app.plan();
        let gate = app.removal_gate(&plan).expect("past the limit");
        assert_eq!(gate.summary(), "30% of /Volumes/USB and 10% of /");
        assert_eq!(app.gate_phrase(&gate), "delete 30% and 10% of my disks");
        let refused = app.removal_limit(&plan, cx).expect_err("unconfirmed");
        assert!(
            refused.contains("delete 30% and 10% of my disks"),
            "{refused}"
        );
    });
    // A click lands the caret where it falls in the text; clear from the
    // end so every character typed before goes.
    click_on(cx, "over-limit-phrase");
    cx.simulate_keystrokes("end");
    let typed = "delete 30% of my disk".chars().count();
    cx.simulate_keystrokes(&vec!["backspace"; typed].join(" "));
    cx.simulate_input("delete 30% and 10% of my disks");
    draw(cx);
    assert!(cx.debug_bounds("over-limit-matched").is_some());
    update(&view, cx, |app, cx| {
        let plan = app.plan();
        let ceilings = app.removal_limit(&plan, cx).expect("confirmed");
        assert_eq!(ceilings.of("usb").percent(), 30);
        assert_eq!(ceilings.of("boot").percent(), 10);
        assert_eq!(ceilings.of("elsewhere").percent(), 5);
    });
}

/// An agent's confirmed removal is held to the agent limit on the worker,
/// as its preview was. With the window's limit Off, the person's removal
/// would be held only to 100%; an agent's that grew past 5% since its
/// preview must still be refused, and nothing removed.
#[cfg(any(unix, windows))]
#[gpui_kit::test]
fn an_agent_removal_stays_at_the_agent_limit_with_the_windows_off(
    cx: &mut TestAppContext,
) {
    use disktree_link::{
        ConfirmedRemoval, MarkRequest, RemovalChoice, Request, Response,
    };

    cx.update(init);
    let temp = fixture();
    let root = temp.path().to_path_buf();
    let settings = tempfile::TempDir::new().expect("settings");
    crate::safety::save_limit(Some(settings.path()), None).expect("off");
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, _| {
        app.removal_settings_dir = Some(settings.path().to_path_buf());
        app.safety_policy.replace(None);
    });
    draw(cx);

    let sockets = socket_dir();
    let mut link = Some(link_agent(&view, sockets.path(), cx));
    let mut ask = |cx: &mut Window, request: Request| -> Response {
        ask_over(&view, &mut link, cx, request)
    };
    let hello = ask(
        cx,
        Request::Hello {
            client: "Claude Code".into(),
            version: disktree_link::VERSION,
        },
    );
    assert!(matches!(hello, Response::State(_)), "{hello:?}");
    ask(
        cx,
        Request::Mark {
            root: root.clone(),
            targets: vec![MarkRequest {
                path: root.join("junk"),
                bytes: 0,
                is_dir: true,
            }],
        },
    );

    // The preview is checked at the agent limit, Off or not.
    let preview = await_removal_preview(
        &mut ask,
        cx,
        &Request::PrepareRemoval {
            mode: RemovalChoice::Permanent,
            decisions: None,
            files: None,
        },
    );
    assert_eq!(preview.limit_percent, 5);

    // Since the preview, `junk` has become 30% of its disk: a pretend
    // 1 MB disk stands in for growth the fixture cannot make on a real
    // one. Even the person's removal of the agent's selection now asks
    // in Review, and the agent's is refused.
    update(&view, cx, |app, cx| {
        app.disk_probe = |_| {
            Ok(crate::mark_guard::Disk {
                key: "disk".into(),
                capacity: 1_000_000,
                name: "/".into(),
            })
        };
        let plan = app.plan();
        let person = app.removal_limit(&plan, cx).expect_err("Review asks");
        assert!(person.contains("past the 5% limit"), "{person}");
        let refused = app.agent_removal_limit(&plan).expect_err("held to 5%");
        assert!(refused.contains("5% per-operation"), "{refused}");
    });
    let removed = ask(
        cx,
        Request::Remove(ConfirmedRemoval {
            rescan: false,
            preview_id: preview.preview_id.clone(),
            mode: preview.mode,
            paths: preview.paths.clone(),
            confirmation: preview.mode.confirmation().into(),
        }),
    );
    // The fresh check before the worker refuses it first: grown past the
    // limit, the selection is now the person's to approve.
    assert!(
        matches!(
            removed,
            Response::Error { ref message }
                if message.contains("Awaiting human approval")
        ),
        "{removed:?}"
    );
    read(&view, cx, |app| {
        assert_ne!(app.screen, Screen::Running);
        assert!(app.run.is_none());
    });
    assert!(root.join("junk/blob.bin").exists(), "nothing removed");
}

/// An agent's selection past the limit is taken as a request, not refused:
/// the window says it awaits the person, no agent can preview or remove
/// it, and Review shows whose it is, its size and the limit. Back and the
/// permanent dialog's Cancel leave every file in place; only the person's
/// typed approval of this selection and mode removes it, and a change to
/// the marks since the phrase was typed voids it.
#[cfg(any(unix, windows))]
#[gpui_kit::test]
fn an_agent_request_past_the_limit_waits_for_the_persons_approval(
    cx: &mut TestAppContext,
) {
    use disktree_link::{
        ConfirmedRemoval, MarkRequest, RemovalChoice, Request, Response,
    };

    cx.update(init);
    let temp = fixture();
    let root = temp.path().to_path_buf();
    let (view, cx, _) = over_limit_view(temp.path(), cx);
    let sockets = socket_dir();
    let mut link = Some(link_agent(&view, sockets.path(), cx));
    let mut ask = |cx: &mut Window, request: Request| -> Response {
        ask_over(&view, &mut link, cx, request)
    };
    let hello = ask(
        cx,
        Request::Hello {
            client: "Claude Code".into(),
            version: disktree_link::VERSION,
        },
    );
    assert!(matches!(hello, Response::State(_)), "{hello:?}");
    let mark = |path: &str| Request::Mark {
        root: root.clone(),
        targets: vec![MarkRequest {
            path: root.join(path),
            bytes: 0,
            is_dir: true,
        }],
    };

    let Response::Marked { state, refused } = ask(cx, mark("junk")) else {
        panic!("marks are answered with the marks taken");
    };
    assert_eq!(refused, [], "past the limit is a request, not a refusal");
    assert_eq!(state.marks.len(), 1);
    let awaiting = state.awaiting_approval.expect("awaits the person");
    assert_eq!(awaiting.limit_percent, 5);
    assert_eq!(awaiting.bytes, 300_000);
    assert_eq!(awaiting.disks.len(), 1);
    assert_eq!(
        (awaiting.disks[0].disk.as_str(), awaiting.disks[0].percent),
        ("/", 30)
    );

    // No agent route: no preview in either mode, and a removal without one
    // is refused.
    for mode in [RemovalChoice::Trash, RemovalChoice::Permanent] {
        let refused = ask(
            cx,
            Request::PrepareRemoval {
                mode,
                decisions: None,
                files: None,
            },
        );
        assert!(
            matches!(
                refused,
                Response::Error { ref message }
                    if message.contains("Awaiting human approval")
                        && message.contains("5% per-operation")
            ),
            "{refused:?}"
        );
    }
    let forged = ask(
        cx,
        Request::Remove(ConfirmedRemoval {
            rescan: false,
            preview_id: "forged".into(),
            mode: RemovalChoice::Permanent,
            paths: vec![root.join("junk")],
            confirmation: RemovalChoice::Permanent.confirmation().into(),
        }),
    );
    assert!(
        matches!(
            forged,
            Response::Error { ref message }
                if message.contains("No unused removal preview")
        ),
        "{forged:?}"
    );

    // Review presents it in the window, saying whose it is.
    assert_eq!(ask(cx, Request::Review), Response::Ok);
    update(&view, cx, |app, _| {
        app.removal_mode = RemovalMode::Permanent;
    });
    draw(cx);
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Review);
    assert!(cx.debug_bounds("over-limit-gate").is_some());
    assert!(cx.debug_bounds("over-limit-agent").is_some());
    press(cx, "enter");
    read(&view, cx, |app| {
        assert!(!app.confirm_open && app.run.is_none(), "not approved");
    });

    // Declining: Back leaves everything in place.
    click_on(cx, "back");
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Explore);
    assert!(root.join("junk/blob.bin").exists());

    // A phrase typed for the old selection is void once the agent changes
    // it, even back to the same share. The field is emptied in place, so
    // a person typing in it keeps it.
    assert_eq!(ask(cx, Request::Review), Response::Ok);
    click_on(cx, "over-limit-phrase");
    cx.simulate_input("delete 30% of my disk");
    draw(cx);
    assert!(cx.debug_bounds("over-limit-matched").is_some());
    let field = read(&view, cx, |app| {
        app.over_phrase.as_ref().map(Entity::entity_id)
    });
    ask(cx, mark("keep"));
    update(&view, cx, |app, cx| {
        let plan = app.plan();
        let gate = app.removal_gate(&plan).expect("still past the limit");
        assert!(!app.gate_met(&gate, cx), "void before the next frame");
    });
    ask(
        cx,
        Request::Unmark {
            paths: vec![root.join("keep")],
        },
    );
    assert_eq!(ask(cx, Request::Review), Response::Ok);
    assert!(cx.debug_bounds("over-limit-matched").is_none());
    update(&view, cx, |app, cx| {
        let input = app.over_phrase.as_ref().expect("the field");
        assert_eq!(Some(input.entity_id()), field, "the same field");
        assert_eq!(input.read(cx).value().to_string(), "");
    });

    // Cancelling the permanent dialog leaves everything in place too.
    click_on(cx, "over-limit-phrase");
    cx.simulate_input("delete 30% of my disk");
    draw(cx);
    cx.simulate_keystrokes("enter");
    draw(cx);
    assert!(read(&view, cx, |app| app.confirm_open));
    press(cx, "escape");
    read(&view, cx, |app| {
        assert!(!app.confirm_open && app.run.is_none());
    });
    assert!(root.join("junk/blob.bin").exists());

    // The person's approval removes exactly what was shown.
    update(&view, cx, |app, cx| app.commit(false, cx));
    draw(cx);
    assert!(read(&view, cx, |app| app.confirm_open));
    press(cx, "enter");
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Running);
    let epoch = read(&view, cx, |app| app.run_epoch);
    let mut finished = false;
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        finished = update(&view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            app.screen == Screen::Done
        });
        if finished {
            break;
        }
    }
    assert!(finished, "the removal finished");
    assert!(!root.join("junk").exists());
    assert!(root.join("keep/notes.txt").exists());
    let Response::State(state) = ask(cx, Request::State) else {
        panic!("state");
    };
    assert_eq!(state.awaiting_approval, None);
    assert!(state.removal.is_some_and(|removal| removal.removed == 1));
}

/// Safety settings relaxed for the person's own marks do not relax an
/// agent's request: with the limit Off and nothing more asked past it,
/// the person's mark goes without a gate, but an agent's mark of the same
/// path asks for a tick at the agent limit, and the worker is held to the
/// share ticked for that disk and to the agent limit everywhere else.
#[gpui_kit::test]
fn an_agent_request_asks_the_person_even_with_safety_relaxed(
    cx: &mut TestAppContext,
) {
    use crate::safety::{Confirm, save_confirm, save_limit};
    use disktree_link::{MarkRequest, Request};

    cx.update(init);
    let temp = fixture();
    let root = temp.path().to_path_buf();
    let settings = tempfile::TempDir::new().expect("settings");
    save_limit(Some(settings.path()), None).expect("off");
    save_confirm(Some(settings.path()), Confirm::Nothing).expect("nothing");
    let (view, cx, junk) = over_limit_view(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.removal_settings_dir = Some(settings.path().to_path_buf());
        app.safety_policy.replace(None);
        app.removal_mode = RemovalMode::Permanent;

        // The person's own mark: Off asks nothing more.
        app.toggle_mark_checked(&junk, true, cx);
        let plan = app.plan();
        assert_eq!(app.removal_gate(&plan), None);
        assert_eq!(app.gate_confirm(), Confirm::Nothing);
        app.clear_marks(cx);

        // The agent's mark of the same path asks for a tick.
        let mark = |path: &str| Request::Mark {
            root: root.clone(),
            targets: vec![MarkRequest {
                path: root.join(path),
                bytes: 0,
                is_dir: true,
            }],
        };
        app.answer_agent(&mark("junk"), cx);
        assert!(app.agent_proposed());
        let plan = app.plan();
        let gate = app.removal_gate(&plan).expect("the agent's request");
        assert_eq!((gate.limit, gate.percents()), (5, vec![30]));
        assert_eq!(app.gate_confirm(), Confirm::Tick);
        let refused = app.removal_limit(&plan, cx).expect_err("unticked");
        assert!(refused.contains("tick the box"), "{refused}");

        app.over_ticked = Some(gate.ticked(app.removal_mode));
        let ceilings = app.removal_limit(&plan, cx).expect("ticked");
        assert_eq!(ceilings.of("disk").percent(), 30);
        assert_eq!(ceilings.of("elsewhere").percent(), 5);

        // The agent adding to the selection voids the tick.
        app.answer_agent(&mark("keep"), cx);
        assert_eq!(app.over_ticked, None);
        let plan = app.plan();
        assert!(app.removal_limit(&plan, cx).is_err());

        // Unmarked and marked again by the person, it is the person's.
        app.clear_marks(cx);
        app.toggle_mark_checked(&junk, true, cx);
        assert!(!app.agent_proposed());
        assert_eq!(app.removal_gate(&app.plan()), None);
    });
    assert!(root.join("junk/blob.bin").exists());
    assert!(root.join("keep/notes.txt").exists());
}

/// Settings › Safety relaxes the window, never an agent: Off gives the
/// plain Mark back, Tick a box asks for a tick, and an agent is still held
/// to 5%.
#[gpui_kit::test]
fn safety_settings_relax_the_window_but_never_an_agent(
    cx: &mut TestAppContext,
) {
    use crate::safety::{Confirm, save_confirm, save_limit};

    cx.update(init);
    let temp = fixture();
    let settings = tempfile::TempDir::new().expect("settings");
    save_confirm(Some(settings.path()), Confirm::Tick).expect("tick");
    let (view, cx, junk) = over_limit_view(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.removal_settings_dir = Some(settings.path().to_path_buf());
        app.safety_policy.replace(None);
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("inspector-mark-more").is_some());

    // Ticked for 30% to the trash, then the mode changes: the tick was
    // for the other one.
    update(&view, cx, |app, cx| {
        app.mark_anyway(&junk, cx);
        app.removal_mode = RemovalMode::Trash;
        app.open_review(cx);
    });
    draw(cx);
    assert!(cx.debug_bounds("over-limit-phrase").is_none());
    click_on(cx, "over-limit-tick");
    let met = |view: &Entity<Disktree>, cx: &mut Window| {
        update(view, cx, |app, cx| {
            let plan = app.plan();
            let share = app.removal_gate(&plan).expect("past the limit");
            app.gate_met(&share, cx)
        })
    };
    assert!(met(&view, cx));
    update(&view, cx, |app, _| {
        app.removal_mode = RemovalMode::Permanent;
    });
    assert!(!met(&view, cx), "a tick is for one mode");

    update(&view, cx, |app, _| {
        app.removal_mode = RemovalMode::OwnerCleanup;
    });
    assert!(!met(&view, cx), "trash approval cannot authorize cleanup");
    draw(cx);
    assert!(cx.debug_bounds("over-limit-tick").is_some());

    // Off: no gate in Review, the plain Mark in the inspector, and an
    // agent still held to 5%.
    save_limit(Some(settings.path()), None).expect("off");
    update(&view, cx, |app, cx| {
        app.safety_policy.replace(None);
        let plan = app.plan();
        assert_eq!(app.removal_gate(&plan), None);
        app.clear_marks(cx);
        app.screen = Screen::Explore;
        app.select(Some(junk.clone()), cx);
    });
    draw(cx);
    assert!(cx.debug_bounds("inspector-mark-more").is_none());
    assert!(cx.debug_bounds("mark-guard").is_none());
    update(&view, cx, |app, _| {
        // An agent's mark is taken as a request, but its selection is
        // still past the agent limit, where only the person can approve.
        let target = app.target_at(&junk).expect("junk");
        assert_eq!(app.agent_mark_refusal(&target), None);
        let plan = disktree_core::removal::plan(&[target], &app.root_path);
        let gate = app.agent_gate(&plan).expect("held to 5%");
        assert_eq!(gate.limit, 5);
    });
    press(cx, "space");
    assert_eq!(read(&view, cx, |app| app.marks.len()), 1);
}

/// A fixture `uv` that answers the version and cache-root probes and
/// records a cleanup instead of doing one. It lives outside the scan, and
/// tests point `cleanup_path` at it so no real tool on this machine is
/// ever probed or run.
#[cfg(unix)]
fn mock_uv(cache: &std::path::Path) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = tempfile::TempDir::new().expect("fixture bin");
    let uv = bin.path().join("uv");
    std::fs::write(
        &uv,
        "#!/bin/sh\nhere=${0%/*}\ncase \"$1 $2\" in\n  '--version ') printf '%s\\n' 'uv 0.11.0';;\n  'cache dir') /bin/cat \"$here/cache-root\";;\n  'cache clean') printf '%s\\n' \"$@\" > \"$here/invocation\";;\n  *) exit 97;;\nesac\n",
    )
    .expect("mock uv");
    std::fs::set_permissions(&uv, std::fs::Permissions::from_mode(0o755))
        .expect("executable");
    std::fs::write(
        bin.path().join("cache-root"),
        format!("{}\n", cache.display()),
    )
    .expect("cache root");
    bin
}

/// Give `root` uv's cache layout: the tag uv writes and one of its
/// versioned buckets.
#[cfg(unix)]
fn uv_layout(root: &Path) {
    std::fs::create_dir_all(root.join("wheels-v5")).expect("uv bucket");
    std::fs::write(
        root.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55",
    )
    .expect("uv tag");
}

/// Install a fixture npm for `view` whose configured cache is `root`, so
/// npm would clean `root/_cacache`. Keep the result while it is needed.
#[cfg(unix)]
fn npm_cleans(
    view: &Entity<Disktree>,
    cx: &mut Window,
    root: &Path,
) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = tempfile::TempDir::new().expect("fixture bin");
    // PwrDisk runs npm only through its own npm-cli.js.
    let cli = bin.path().join("npm-cli.js");
    std::fs::write(
        &cli,
        "#!/bin/sh\nhere=${0%/*}\ncase \"$1 $2\" in\n  '--version ') printf '%s\\n' '11.6.2';;\n  'config get') /bin/cat \"$here/cache-root\";;\n  *) exit 97;;\nesac\n",
    )
    .expect("mock npm");
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755))
        .expect("executable");
    std::os::unix::fs::symlink(&cli, bin.path().join("npm")).expect("npm");
    std::fs::write(
        bin.path().join("cache-root"),
        format!("{}\n", root.display()),
    )
    .expect("cache root");
    update(view, cx, |app, _| {
        app.cleanup_path = Some(bin.path().display().to_string());
    });
    bin
}

/// The removal worker's own answer for the current marks.
#[cfg(unix)]
fn owner_would_clean(app: &Disktree) -> bool {
    disktree_core::cleanup::inspect_raw_cancellable(
        &app.plan().targets,
        app.cleanup_path.as_deref(),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .iter()
    .any(Result::is_err)
}

/// Where `npm_cache` puts npm's package cache under `root`, joined part by
/// part so it reads the same as a scanned path on Windows.
fn npm_cache_dir(root: &Path) -> PathBuf {
    root.join(".npm").join("_cacache")
}

/// An npm package cache, by the name only npm gives it, holding one
/// file; returns that file.
fn npm_cache(root: &Path) -> PathBuf {
    let file = npm_cache_dir(root).join("content-v2").join("blob.bin");
    std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
    std::fs::write(&file, vec![b'x'; 300_000]).expect("payload");
    file
}

/// Cleanup's in-use check sees any running `uv`, the other test's mock
/// included, so the tests that run one take turns.
#[cfg(unix)]
static MOCK_OWNER: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Mark three paths and open Review over them, cache cleanup chosen.
#[cfg(unix)]
fn cache_cleanup_view<'a>(
    temp: &tempfile::TempDir,
    cx: &'a mut TestAppContext,
) -> (
    Entity<Disktree>,
    &'a mut Window,
    [PathBuf; 3],
    tempfile::TempDir,
) {
    for name in [".cache/uvdata/payload", ".cache/stale/payload"] {
        let file = temp.path().join(name);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        std::fs::write(file, vec![b'x'; 50_000]).expect("payload");
    }
    // uv's own layout, so it is recognized wherever it was moved: Review
    // goes to Cache cleanup for it, and only for a cache it knows.
    uv_layout(&temp.path().join(".cache/uvdata"));
    let (view, cx) = view_over(temp.path(), cx);
    let root = read(&view, cx, |app| app.root_path.clone());
    let paths = [
        root.join(".cache/uvdata"),
        root.join(".cache/stale"),
        root.join("junk"),
    ];
    let bin = mock_uv(&paths[0]);
    update(&view, cx, |app, cx| {
        app.cleanup_path = Some(bin.path().display().to_string());
        let cache = child_crumbs(app, &[], ".cache");
        for name in ["uvdata", "stale"] {
            let crumbs = child_crumbs(app, &cache, name);
            app.toggle_mark(&crumbs, cx);
        }
        let junk = child_crumbs(app, &[], "junk");
        app.toggle_mark(&junk, cx);
        app.open_review(cx);
    });
    inspect_raw(&view, cx);
    read(&view, cx, |app| {
        assert_eq!(app.removal_mode, RemovalMode::OwnerCleanup);
    });
    (view, cx, paths, bin)
}

#[cfg(unix)]
fn await_owners(view: &Entity<Disktree>, cx: &Window) {
    for _ in 0..400 {
        cx.run_until_parked();
        if read(view, cx, |app| app.cleanup_ready().is_ok()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("owners were not checked");
}

#[cfg(unix)]
fn await_done(view: &Entity<Disktree>, cx: &mut Window) {
    let epoch = read(view, cx, |app| app.run_epoch);
    for _ in 0..800 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        let done = update(view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            app.screen == Screen::Done
        });
        if done {
            return;
        }
    }
    panic!("cleanup did not finish");
}

/// Each marked path is decided on its own; nothing is chosen for the
/// person; deleting files needs its own tick; and every path gets a result.
#[cfg(unix)]
#[gpui_kit::test]
fn cache_cleanup_decides_each_path_and_deleting_files_needs_its_own_tick(
    cx: &mut TestAppContext,
) {
    use disktree_core::cleanup::{Action, Decision, Outcome, Problem};
    let _turn = MOCK_OWNER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    cx.update(init);
    let temp = fixture();
    let (view, cx, [uvdata, stale, junk], bin) = cache_cleanup_view(&temp, cx);
    draw(cx);
    assert!(cx.debug_bounds("check-owners").is_some());
    // Commit first checks owners; it never runs anything.
    update(&view, cx, |app, cx| app.commit(false, cx));
    await_owners(&view, cx);
    draw(cx);
    let index = |path: &PathBuf| {
        read(&view, cx, |app| {
            app.marks
                .items()
                .iter()
                .position(|item| item.path == *path)
                .expect("marked")
        })
    };
    let (owner, files, skip) = (index(&uvdata), index(&stale), index(&junk));
    for proposal in [owner, files, skip] {
        assert!(
            cx.debug_bounds(Box::leak(
                format!("cleanup-proposal-{proposal}").into_boxed_str()
            ))
            .is_some()
        );
    }
    read(&view, cx, |app| {
        let prepared = app.cleanup_ready().expect("checked");
        let ready = &prepared.proposals[owner];
        assert_eq!(ready.operations.len(), 1);
        let operation = &prepared.operations[ready.operations[0]];
        assert_eq!(operation.scope, uvdata);
        assert_eq!(operation.version, "uv 0.11.0");
        assert!(
            operation
                .command
                .executable
                .starts_with(std::fs::canonicalize(bin.path()).expect("bin"))
        );
        assert_eq!(
            prepared.proposals[files].issue.as_ref().map(|i| i.problem),
            Some(Problem::UnknownOwner)
        );
        for index in 0..3 {
            assert_eq!(app.cleanup_decision(index), Decision::Skip);
        }
    });

    update(&view, cx, |app, cx| {
        // Nothing chosen: nothing to confirm.
        app.commit(false, cx);
        assert!(!app.confirm_open);
        assert!(app.notice().expect("why").0.contains("Nothing chosen"));
        // An owner command is never offered for an unknown cache.
        app.decide_cleanup(files, Decision::Owner, cx);
        assert_eq!(app.cleanup_decision(files), Decision::Skip);
        app.decide_cleanup(owner, Decision::Owner, cx);
        app.decide_cleanup(files, Decision::DeleteFiles, cx);
        app.set_cleanup_files(Action::Permanent, cx);
        app.commit(false, cx);
        assert!(app.confirm_open, "both intents to confirm");
    });
    draw(cx);
    assert!(cx.debug_bounds("cleanup-files-tick").is_some());
    assert!(
        cx.debug_bounds(Box::leak(
            format!("cleanup-delete-{files}").into_boxed_str()
        ))
        .is_some()
    );
    update(&view, cx, |app, cx| {
        // Confirming the commands is not consent to delete files.
        app.confirm_delete(cx);
        assert!(app.run.is_none());
        assert!(app.notice().expect("why").0.contains("Tick"));
        app.commit(false, cx);
        app.tick_cleanup_files(cx);
        app.confirm_delete(cx);
        assert_eq!(app.screen, Screen::Running);
    });
    await_done(&view, cx);
    read(&view, cx, |app| {
        let results: Vec<_> = app
            .cleanup_results
            .iter()
            .map(|report| (report.path.clone(), report.action, report.outcome))
            .collect();
        assert!(results.contains(&(
            junk.clone(),
            Action::Skip,
            Outcome::Skipped
        )));
        assert!(results.contains(&(
            uvdata.clone(),
            Action::Owner,
            Outcome::Succeeded
        )));
        assert!(results.contains(&(
            stale.clone(),
            Action::Permanent,
            Outcome::Succeeded
        )));
        assert!(app.cleanup_review.is_none(), "decisions are consumed");
    });
    assert!(bin.path().join("invocation").exists(), "the owner ran");
    assert!(
        uvdata.join("payload").exists(),
        "the mock owner deletes nothing"
    );
    assert!(!stale.exists(), "deleted as chosen");
    assert!(junk.join("blob.bin").exists(), "skipped means untouched");
    assert!(temp.path().join("keep/notes.txt").exists());
}

/// Review's cache decisions against a model of them. After any command a
/// person can give (an action for one path, Trash or permanent, the
/// consent tick) the window shows the model's decisions, its kept
/// approval equals a fresh one, a change to what is deleted clears the
/// tick, and the export still lists exactly the marked paths.
///
/// Cases come from a seed, named when one breaks the rule; set
/// `PWRDISK_SEED` to replay it.
#[cfg(unix)]
#[gpui_kit::test]
fn cache_cleanup_decisions_follow_a_model_of_them(cx: &mut TestAppContext) {
    use disktree_core::cleanup::{Action, Decision};

    /// `SplitMix64`, as disktree-core's tests use, picking commands.
    fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    let _turn = MOCK_OWNER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cx.update(init);
    let temp = fixture();
    let (view, cx, _, _bin) = cache_cleanup_view(&temp, cx);
    update(&view, cx, |app, cx| app.commit(false, cx));
    await_owners(&view, cx);
    let (marked, exported, trash) = read(&view, cx, |app| {
        (
            app.marks.len(),
            app.export_text(false).expect("marked list").0,
            app.trash_backend.is_available(),
        )
    });
    assert_eq!(exported.lines().count(), marked);
    let initial = read(&view, cx, Disktree::cleanup_files);
    let first = std::env::var("PWRDISK_SEED")
        .ok()
        .and_then(|seed| seed.parse().ok())
        .unwrap_or_else(|| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            now.as_secs().wrapping_mul(1_000_003)
                ^ u64::from(now.subsec_nanos())
        });
    for seed in (0..8).map(|run| first.wrapping_add(run)) {
        // Each seed starts from the same state, so it replays alone.
        update(&view, cx, |app, cx| {
            for index in 0..marked {
                app.decide_cleanup(index, Decision::Skip, cx);
            }
            app.set_cleanup_files(initial, cx);
        });
        let mut decisions = vec![Decision::Skip; marked];
        let mut files = initial;
        let mut ticked = false;
        let mut state = seed;
        let mut history = vec![];
        for _ in 0..30 {
            let command = next(&mut state) % 3;
            let index = usize::try_from(next(&mut state) % marked as u64)
                .expect("index");
            let decision =
                [Decision::Skip, Decision::Owner, Decision::DeleteFiles]
                    [usize::try_from(next(&mut state) % 3).expect("index")];
            let action = if next(&mut state).is_multiple_of(2) {
                Action::Trash
            } else {
                Action::Permanent
            };
            update(&view, cx, |app, cx| match command {
                0 => {
                    history.push(format!("decide {index} {decision:?}"));
                    let offered =
                        app.cleanup_ready().expect("checked").proposals[index]
                            .allows(decision);
                    if offered {
                        decisions[index] = decision;
                        ticked = false;
                    }
                    app.decide_cleanup(index, decision, cx);
                }
                1 => {
                    history.push(format!("files {action:?}"));
                    if action != Action::Trash || trash {
                        files = action;
                        ticked = false;
                    }
                    app.set_cleanup_files(action, cx);
                }
                _ => {
                    history.push("tick".into());
                    ticked = !ticked;
                    app.tick_cleanup_files(cx);
                }
            });
            let case = format!("seed {seed}: after {history:?}");
            read(&view, cx, |app| {
                let shown: Vec<_> = (0..marked)
                    .map(|index| app.cleanup_decision(index))
                    .collect();
                assert_eq!(shown, decisions, "{case}");
                assert_eq!(app.cleanup_files(), files, "{case}");
                assert_eq!(app.cleanup_files_ticked(), ticked, "{case}");
                let fresh = app
                    .cleanup_ready()
                    .expect("checked")
                    .approve(&decisions, files);
                match (app.cleanup_approved(), fresh) {
                    (Ok(kept), Ok(fresh)) => {
                        assert_eq!(kept.steps, fresh.steps, "{case}");
                        assert_eq!(kept.decisions, fresh.decisions, "{case}");
                        assert_eq!(kept.files, fresh.files, "{case}");
                        assert_eq!(
                            kept.confirmation(),
                            fresh.confirmation(),
                            "{case}"
                        );
                    }
                    (Err(kept), Err(fresh)) => {
                        assert_eq!(kept, fresh, "{case}");
                    }
                    (kept, fresh) => panic!(
                        "{case}: kept {:?}, fresh {:?}",
                        kept.map(|approved| &approved.steps),
                        fresh.map(|approved| approved.steps)
                    ),
                }
                assert_eq!(
                    app.export_text(false).expect("marked list").0,
                    exported,
                    "{case}: decisions changed the export"
                );
            });
        }
    }
}

/// An agent relays the same proposals and the person's choices. Without
/// decisions nothing can be confirmed; deleting files is named in the
/// confirmation; and the window's own choices are never used for it.
#[cfg(unix)]
#[gpui_kit::test]
fn an_agent_confirms_cache_decisions_by_path_with_both_intents_named(
    cx: &mut TestAppContext,
) {
    use disktree_core::cleanup::{Decision, RUN_AND_DELETE};
    use disktree_link::{
        ConfirmedRemoval, PathDecision, RemovalChoice, Request, Response,
    };
    let _turn = MOCK_OWNER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    cx.update(init);
    let temp = fixture();
    let (view, cx, [uvdata, stale, junk], bin) = cache_cleanup_view(&temp, cx);
    let sockets = socket_dir();
    let socket = sockets.path().join("cleanup.sock");
    let listener = disktree_link::Listener::bind_at(&socket).expect("link");
    update(&view, cx, |app, cx| app.attach_agent(listener, cx));
    let mut ask = |cx: &mut Window, request: Request| {
        update(&view, cx, |app, cx| app.answer_agent(&request, cx))
    };
    let proposals = Request::PrepareRemoval {
        mode: RemovalChoice::OwnerCleanup,
        decisions: None,
        files: None,
    };
    let listed = await_removal_preview(&mut ask, cx, &proposals);
    assert_eq!(listed.proposals.len(), 3);
    assert!(listed.confirmation.is_empty(), "nothing to confirm yet");
    assert!(listed.paths.is_empty());
    assert!(listed.consent.contains("Owner command (choose owner)"));
    assert!(matches!(
        ask(
            cx,
            Request::Remove(ConfirmedRemoval {
                preview_id: listed.preview_id,
                mode: RemovalChoice::OwnerCleanup,
                paths: vec![],
                confirmation: "RUN OWNER CLEANUP".into(),
                rescan: false,
            })
        ),
        Response::Error { .. }
    ));

    let decide = |files: Option<RemovalChoice>| Request::PrepareRemoval {
        mode: RemovalChoice::OwnerCleanup,
        decisions: Some(vec![
            PathDecision {
                path: uvdata.clone(),
                action: Decision::Owner,
            },
            PathDecision {
                path: stale.clone(),
                action: Decision::DeleteFiles,
            },
            PathDecision {
                path: junk.clone(),
                action: Decision::Skip,
            },
        ]),
        files,
    };
    assert!(matches!(
        ask(cx, decide(None)),
        Response::Error { message } if message.contains("Trash or permanent")
    ));
    let Response::RemovalPreview(preview) =
        ask(cx, decide(Some(RemovalChoice::Permanent)))
    else {
        panic!("decided preview");
    };
    assert_eq!(preview.confirmation, RUN_AND_DELETE);
    assert_eq!(preview.paths.len(), 2);
    assert!(!preview.paths.contains(&junk), "skip is not executed");
    assert!(preview.consent.contains("Delete files directly"));
    let confirmed = |preview: &disktree_link::RemovalPreview, text: &str| {
        Request::Remove(ConfirmedRemoval {
            preview_id: preview.preview_id.clone(),
            mode: RemovalChoice::OwnerCleanup,
            paths: preview.paths.clone(),
            confirmation: text.into(),
            rescan: false,
        })
    };
    // Every new preparation revokes its predecessor, including a request
    // that only lists proposals or fails before it can produce a preview.
    let mut ready = preview;
    for replacement in [proposals, decide(None)] {
        let listing = matches!(
            &replacement,
            Request::PrepareRemoval {
                decisions: None,
                ..
            }
        );
        let response = ask(cx, replacement);
        if listing {
            assert!(
                matches!(response, Response::RemovalPreview(proposals) if proposals.confirmation.is_empty())
            );
        } else {
            assert!(
                matches!(response, Response::Error { message } if message.contains("Trash or permanent"))
            );
        }
        for _ in 0..2 {
            let replay = ask(cx, confirmed(&ready, RUN_AND_DELETE));
            assert!(
                matches!(replay, Response::Error { message } if message.contains("No unused removal preview"))
            );
        }
        assert!(stale.exists());
        assert!(!bin.path().join("invocation").exists());
        let Response::RemovalPreview(next) =
            ask(cx, decide(Some(RemovalChoice::Permanent)))
        else {
            panic!("new decided preview");
        };
        ready = next;
    }
    // Owner approval alone is not approval to delete files.
    assert!(matches!(
        ask(cx, confirmed(&ready, "RUN OWNER CLEANUP")),
        Response::Error { .. }
    ));
    assert!(stale.exists());
    let Response::RemovalPreview(preview) =
        ask(cx, decide(Some(RemovalChoice::Permanent)))
    else {
        panic!("new preview after a refused confirmation");
    };
    read(&view, cx, |app| {
        for index in 0..3 {
            assert_eq!(app.cleanup_decision(index), Decision::Skip);
        }
    });
    let started = ask(cx, confirmed(&preview, RUN_AND_DELETE));
    assert!(
        matches!(&started, Response::State(state) if state.screen == "running"),
        "{started:?}"
    );
    await_done(&view, cx);
    let results = read(&view, cx, |app| app.cleanup_results.clone());
    assert!(bin.path().join("invocation").exists(), "{results:#?}");
    assert!(uvdata.join("payload").exists());
    assert!(!stale.exists());
    assert!(junk.join("blob.bin").exists());
}

/// Once a set filters, hovering another chip of it offers "only": one
/// click from Code to just Cache, where the chip itself would add Cache.
/// The chip's tooltip waits, then starts below the pointer rather than
/// under it, so it never covers the pill or the next chip.
#[gpui_kit::test]
fn the_only_pill_switches_kinds_and_the_tooltip_stays_clear(
    cx: &mut TestAppContext,
) {
    use crate::legend::{Chip, ChipId};
    use disktree_core::classify::Category;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    cx.simulate_resize(gpui_kit::size(px(1440.), px(900.)));
    draw(cx);
    draw(cx);
    let kind = |wanted: Category| {
        ChipId::Kind(
            Category::LEGEND
                .iter()
                .position(|kind| *kind == wanted)
                .unwrap(),
        )
    };
    let (code, cache) = (kind(Category::Code), kind(Category::Cache));
    let key = Box::leak(cache.key().into_boxed_str());
    let pill = Box::leak(format!("{key}-only").into_boxed_str());

    // Nothing set: a click already means only, so there is no pill.
    let chip = cx.debug_bounds(key).expect("Cache is on the row");
    let at = chip.center();
    cx.simulate_mouse_move(at, None, gpui_kit::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds(pill).is_none(), "no pill with nothing set");

    // Code is empty in the fixture, so setting it brings it from "+N"
    // to the row, and Cache moves along.
    cx.simulate_mouse_move(
        gpui_kit::point(px(700.), px(600.)),
        None,
        gpui_kit::Modifiers::default(),
    );
    update(&view, cx, |app, cx| app.cycle_legend(code, cx));
    draw(cx);
    let chip = cx.debug_bounds(key).expect("Cache is on the row");
    let at = chip.center();
    cx.simulate_mouse_move(at, None, gpui_kit::Modifiers::default());
    draw(cx);
    let only = cx.debug_bounds(pill).expect("the pill, once Code is set");
    assert!(chip.contains(&only.center()), "laid over the chip");

    // The tooltip waits for the pointer to rest, then starts below it.
    assert!(cx.debug_bounds("app-tooltip").is_none(), "not at once");
    cx.executor().advance_clock(
        crate::widgets::TOOLTIP_DELAY + std::time::Duration::from_millis(100),
    );
    draw(cx);
    let tip = cx.debug_bounds("app-tooltip-surface").expect("a tooltip");
    assert!(
        tip.top() >= at.y + crate::ui::size::TOOLTIP_CLEARANCE,
        "the tooltip clears the cursor: {tip:?} vs {at:?}"
    );
    assert!(!tip.contains(&only.center()), "and the pill");

    click_on(cx, pill);
    cx.run_until_parked();
    assert_eq!(read(&view, cx, |app| app.legend.get(cache)), Chip::Only);
    assert_eq!(read(&view, cx, |app| app.legend.get(code)), Chip::Shown);
    // A chip may move under the pointer when Code goes back to "+N".
    // Judge any new hover by the actual bounds, not the old row's spacing.
    if let Some(hovered) = read(&view, cx, |app| app.legend_hover) {
        let key = Box::leak(hovered.key().into_boxed_str());
        let chip = cx.debug_bounds(key).expect("hovered chip is drawn");
        assert!(chip.contains(&only.center()), "hover follows hit testing");
    }
}

/// The preference changes a live Settings window and every formatter, and
/// a restart reads the same pick. Process isolation keeps concurrent tests'
/// historical binary fixtures independent of this application's choices.
#[gpui_kit::test]
fn size_units_settings_apply_and_save_every_choice(cx: &mut TestAppContext) {
    use crate::settings::{Pane, SettingsWindow};
    use disktree_core::{
        size::{self as sizes, SizeUnits},
        size_preferences,
    };
    const CHILD: &str = "PWRDISK_SIZE_SETTINGS_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(
            std::env::current_exe().expect("test binary"),
        )
        .args([
            "--exact",
            "tests::size_units_settings_apply_and_save_every_choice",
        ])
        .env(CHILD, "1")
        .status()
        .expect("settings process");
        assert!(status.success());
        return;
    }
    cx.update(init);
    let dir = tempfile::tempdir().expect("settings directory");
    let (settings, cx) = cx.add_window_view(|_, cx| {
        let mut view = SettingsWindow::new(Pane::General, cx);
        view.updates_dir = Some(dir.path().to_path_buf());
        view
    });
    for units in SizeUnits::ALL {
        settings.update(cx, |settings, cx| settings.pick_size_units(units, cx));
        draw(cx);
        assert_eq!(sizes::units(), units);
        assert_eq!(sizes::human_bytes(1_000_000), units.format(1_000_000));
        assert_eq!(
            disktree_mcp::report::observed(Some(1_000_000)),
            format!("+{}", units.format(1_000_000)),
        );
        assert_eq!(
            size_preferences::load(
                &dir.path().join(size_preferences::FILE_NAME)
            )
            .expect("restart"),
            units
        );
        assert!(settings.read_with(cx, |settings, _| settings.note.is_none()));
        assert!(cx.debug_bounds("size-units").is_some());
    }
}

/// Disk spilling is self-configuring and automatic by default: Settings ›
/// General has no manual spill-directory or budget controls, while Settings ›
/// Diagnostics reports privacy-safe spill status without exposing paths.
#[gpui_kit::test]
fn disk_spill_is_automatic_without_settings_ui_and_private_in_diagnostics(
    cx: &mut TestAppContext,
) {
    use crate::settings::{Pane, SettingsWindow};
    use disktree_core::tree::{SpillBudget, SpillPolicy};

    cx.update(init);
    let temp = fixture();
    let scratch_holder = removable_tempdir();
    let scratch = scratch_holder.path().join("private-spill-scratch");
    std::fs::create_dir(&scratch).expect("scratch dir");

    let (main, _) = view_over(temp.path(), cx);
    let (settings, cx) =
        cx.add_window_view(|_, cx| SettingsWindow::new(Pane::General, cx));
    draw(cx);
    assert!(
        cx.debug_bounds("disk-spill").is_none(),
        "Settings > General must not expose manual disk-spill toggles"
    );
    assert!(
        cx.debug_bounds("disk-spill-dir").is_none(),
        "Settings > General must not expose manual scratch-folder pickers"
    );
    assert_eq!(
        main.read_with(cx, |app, _| app.options.spill.clone()),
        SpillPolicy::Auto(SpillBudget::default())
    );
    let report = settings.read_with(cx, |view, _| view.diagnostics.report());
    assert!(
        report.contains("Disk spill: Auto (kept in RAM)"),
        "normal small scan stays in RAM under Auto: {report}"
    );

    // Even when a CLI/env override supplies a private scratch folder,
    // Diagnostics never exposes the folder path.
    main.update(cx, |app, _| {
        app.options.spill = SpillPolicy::Auto(SpillBudget {
            dir: Some(scratch),
            ..SpillBudget::default()
        });
    });
    settings.update(cx, |view, cx| {
        view.show(Pane::Diagnostics, cx);
    });
    draw(cx);
    let report = settings.read_with(cx, |view, _| view.diagnostics.report());
    assert!(report.contains("Disk spill: Auto"), "{report}");
    assert!(!report.contains("private-spill-scratch"), "{report}");
}

/// A saved report of a contrived tree under `/r`: `folders` are
/// `(name, bytes)` of one file each, `a` holds its file one level down.
fn saved_report(
    dir: &Path,
    captured_at: i64,
    free: u64,
    folders: &[(&str, u64)],
    options: ScanOptions,
) -> PathBuf {
    saved_report_of(dir, "/r", captured_at, free, folders, options)
}

/// [`saved_report`] of a tree scanned at `root`.
fn saved_report_of(
    dir: &Path,
    root_path: &str,
    captured_at: i64,
    free: u64,
    folders: &[(&str, u64)],
    options: ScanOptions,
) -> PathBuf {
    use disktree_core::tree::{Draft, Metric, NodeKind, Tree, aggregate};
    use disktree_core::usage_report::{self, Capture, library};

    let mut root = Draft::directory("r");
    for &(name, bytes) in folders {
        let mut folder = Draft::directory(name);
        let file = Draft::entry("data", NodeKind::File, bytes);
        if name == "a" {
            let mut inner = Draft::directory("x");
            inner.children.push(file);
            folder.children.push(inner);
        } else {
            folder.children.push(file);
        }
        root.children.push(folder);
    }
    root.children
        .push(Draft::entry("loose", NodeKind::File, 50));
    let mut tree = Tree::from(root);
    aggregate(&mut tree, Metric::Bytes);
    let space = SpaceInfo {
        total: 1_000_000_000_000,
        free,
        available: free,
        native: None,
    };
    let capture = Capture {
        root: root_path.to_owned(),
        style: PathStyle::Posix,
        options,
        captured_at,
        scan_started_at: Some(captured_at - 30),
        scan_elapsed_ms: Some(30_000),
        host: None,
        volume: usage_report::Volume {
            device: Some("/dev/fixture".to_owned()),
            mount: Some("/".to_owned()),
            space_before: Some(space),
            space_after: Some(space),
        },
        cancelled: false,
        unreadable: 0,
        unreadable_detail: Vec::new(),
        excluded: Vec::new(),
    };
    let report = usage_report::build(&tree, &capture, 100);
    library::save(dir, &report).expect("saved")
}

/// Usage History lists saved reports newest first, refuses an After
/// measured differently from Before, compares the two older first however
/// they were picked, and draws where it changed and what free space did.
#[gpui_kit::test]
fn usage_history_compares_two_saved_reports(cx: &mut TestAppContext) {
    use crate::usage_history::{BACK_ID, COMPARE_ID, UsageHistory};

    cx.update(init);
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().join("reports");
    saved_report(
        &dir,
        1_000,
        48_000_000_000,
        &[("a", 300), ("b", 150)],
        ScanOptions::default(),
    );
    saved_report(
        &dir,
        2_000,
        26_000_000_000,
        &[("a", 500), ("c", 120)],
        ScanOptions::default(),
    );
    saved_report(
        &dir,
        500,
        50_000_000_000,
        &[("a", 300)],
        ScanOptions {
            apparent_size: true,
            ..ScanOptions::default()
        },
    );
    let (view, cx) =
        cx.add_window_view(|_, cx| UsageHistory::new(Some(dir.clone()), cx));
    draw(cx);
    let order: Vec<i64> = view.read_with(cx, |view, _| {
        view.reports()
            .iter()
            .map(|report| report.header.captured_at)
            .collect()
    });
    assert_eq!(order, [2_000, 1_000, 500], "newest first");

    // Before is the newer one: the comparison still runs older to newer.
    click_on(cx, "history-before-0");
    click_on(cx, "history-after-2");
    click_on(cx, COMPARE_ID);
    assert!(
        view.read_with(cx, |view, _| view.comparison().is_none()),
        "an apparent-size report is not an After for an allocated one"
    );
    click_on(cx, "history-after-1");
    click_on(cx, COMPARE_ID);
    // The reports are read off the UI thread.
    cx.run_until_parked();
    draw(cx);
    let (first, own, total) = view.read_with(cx, |view, _| {
        let comparison = view.comparison().expect("compared");
        let total: i128 = comparison
            .diff
            .changed
            .iter()
            .map(disktree_core::usage_report::diff::Changed::own_delta)
            .sum();
        let first = &comparison.diff.changed[0];
        (
            (comparison.before.captured_at, first.path.clone()),
            first.own_delta(),
            total,
        )
    });
    assert_eq!(first, (1_000, "/r/a/x".to_owned()));
    assert_eq!(own, 200);
    assert_eq!(total, (500 + 120 + 50) - (300 + 150 + 50));
    for drawn in [
        "history-change-0",
        "history-gap",
        "history-before-only-0",
        "history-after-only-0",
    ] {
        assert!(cx.debug_bounds(drawn).is_some(), "{drawn} is drawn");
    }
    click_on(cx, BACK_ID);
    assert!(view.read_with(cx, |view, _| view.comparison().is_none()));
    assert!(cx.debug_bounds("history-row-0").is_some());
}

/// With no reports the window says how to make one, and Compare does
/// nothing.
#[gpui_kit::test]
fn usage_history_without_reports_says_how_to_make_one(cx: &mut TestAppContext) {
    use crate::usage_history::{COMPARE_ID, UsageHistory};

    cx.update(init);
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().join("none-yet");
    let (view, cx) =
        cx.add_window_view(|_, cx| UsageHistory::new(Some(dir.clone()), cx));
    click_on(cx, COMPARE_ID);
    assert!(view.read_with(cx, |view, _| view.reports().is_empty()));
    assert!(view.read_with(cx, |view, _| view.comparison().is_none()));
    assert!(cx.debug_bounds("history-row-0").is_none());
}

/// A report of a folder inside another report's root compares over that
/// folder, as `report-diff` does; a report of an unrelated tree does not.
#[gpui_kit::test]
fn usage_history_compares_a_nested_root_and_refuses_another(
    cx: &mut TestAppContext,
) {
    use crate::usage_history::{COMPARE_ID, UsageHistory};

    cx.update(init);
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().join("reports");
    let options = ScanOptions::default;
    saved_report(&dir, 1_000, 10_000, &[("a", 300), ("b", 150)], options());
    saved_report_of(&dir, "/r/a", 2_000, 9_000, &[("x", 400)], options());
    saved_report_of(&dir, "/q", 3_000, 8_000, &[("y", 400)], options());
    let (view, cx) =
        cx.add_window_view(|_, cx| UsageHistory::new(Some(dir.clone()), cx));
    // Newest first: /q, /r/a, /r.
    click_on(cx, "history-before-2");
    click_on(cx, "history-after-0");
    click_on(cx, COMPARE_ID);
    cx.run_until_parked();
    assert!(
        view.read_with(cx, |view, _| view.comparison().is_none()),
        "an unrelated root is not an After"
    );
    click_on(cx, "history-after-1");
    click_on(cx, COMPARE_ID);
    cx.run_until_parked();
    let scope = view.read_with(cx, |view, _| {
        view.comparison()
            .map(|comparison| comparison.diff.scope.clone())
    });
    assert_eq!(scope.as_deref(), Some("/r/a"));
}

/// The treemap's hover card stays whole inside the window's content at
/// every corner the pointer can reach, however tall its text wraps. It was
/// placed from a guessed height, so a long path or a clone split ran a card
/// near the bottom off the window.
#[gpui_kit::test]
fn the_hover_card_never_leaves_the_window(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = removable_tempdir();
    // A name long enough that the card's path wraps over several lines.
    let long = "a-directory-name-long-enough-to-wrap-the-card/".repeat(6);
    let file = temp.path().join(long).join("blob.bin");
    std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    std::fs::write(&file, vec![b'x'; 300_000]).expect("write");
    let (view, cx) = view_over(temp.path(), cx);
    // Inside a client-side frame too, whose resize ring is not content; the
    // shortest window is shorter than the card's wrapped text.
    let frames = [None, Some("GNOME, controls right")];
    let sizes = [(1440., 900.), (720., 420.), (720., 300.)];
    for (frame, (width, height)) in frames
        .into_iter()
        .flat_map(|frame| sizes.map(|size| (frame, size)))
    {
        update(&view, cx, |app, cx| {
            app.chrome_pin = frame.and_then(|frame| {
                window_frames()
                    .into_iter()
                    .find(|(name, _)| *name == frame)
                    .map(|(_, frame)| frame)
            });
            cx.notify();
        });
        cx.simulate_resize(gpui_kit::size(px(width), px(height)));
        draw(cx);
        let origin = read(&view, cx, |app| app.treemap_origin.get());
        let area = read(&view, cx, |app| app.treemap_size.get());
        let inset = 12.;
        for (fx, fy) in [(0., 0.), (1., 0.), (0., 1.), (1., 1.), (0.5, 0.5)] {
            let at = origin
                + Point::new(
                    (area.width - px(2. * inset)) * fx + px(inset),
                    (area.height - px(2. * inset)) * fy + px(inset),
                );
            cx.simulate_mouse_move(at, None, gpui_kit::Modifiers::default());
            draw(cx);
            let tip = cx
                .debug_bounds("cursor-tooltip")
                .unwrap_or_else(|| panic!("a tooltip at {at:?} in {area:?}"));
            let window = cx.update(|window, _| window.viewport_size());
            let inset = read(&view, cx, |app| app.content_edges);
            assert!(
                tip.left() >= inset.left
                    && tip.top() >= inset.top
                    && tip.right() <= window.width - inset.right
                    && tip.bottom() <= window.height - inset.bottom,
                "{tip:?} leaves a {window:?} window inset by {inset:?} \
                 for a pointer at {at:?}"
            );
            // Placed beside the pointer, the card never covers its tip.
            assert!(!tip.contains(&at), "{tip:?} covers the pointer at {at:?}");
        }
    }
}

/// A control's tooltip stays inside the window's content, inside a
/// client-side frame and in a short window. GPUI keeps these inside the
/// window by their measured size but knew nothing of the frame's resize
/// ring, so a tooltip against the window's edge sat in it. Tried with the
/// longest one, the disk panel's accounting note, and with ⋮, the control
/// nearest the window's right edge.
#[gpui_kit::test]
fn control_tooltips_never_leave_the_content(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let mut tried = Vec::new();
    for frame in [None, Some("GNOME, controls right")] {
        update(&view, cx, |app, cx| {
            app.chrome_pin = frame.and_then(|frame| {
                window_frames()
                    .into_iter()
                    .find(|(name, _)| *name == frame)
                    .map(|(_, frame)| frame)
            });
            cx.notify();
        });
        for (width, height) in [(1440., 900.), (1000., 600.)] {
            cx.simulate_resize(gpui_kit::size(px(width), px(height)));
            draw(cx);
            for control in ["disk-accounting", "more-toggle"] {
                // ⋮ shows only once the bar folds, below full width.
                let Some(bounds) = cx.debug_bounds(control) else {
                    assert_eq!(control, "more-toggle", "{width} wide");
                    continue;
                };
                tried.push(control);
                // Across the control's width in 2 px steps, at its top and
                // bottom: GPUI places a tooltip at the pointer, so one of
                // these ends a tooltip of any width within the ring's
                // width of the window's edge, whatever the platform's text
                // makes that width.
                let steps = (bounds.size.width.as_f32() / 2.) as usize;
                let points = (0..steps).flat_map(|step| {
                    let x = bounds.left() + px(2_f32.mul_add(step as f32, 1.));
                    [bounds.top() + px(1.), bounds.bottom() - px(1.)]
                        .map(|y| Point::new(x, y))
                });
                for at in points {
                    // The pointer has to land on the control. The disk
                    // panel grew a row partway through when the live
                    // meter picked up another test's purgeable estimate.
                    assert_eq!(
                        cx.debug_bounds(control),
                        Some(bounds),
                        "{control} moved under the pointer"
                    );
                    rest_at(cx, at);
                    let tip = cx
                        .debug_bounds("app-tooltip-surface")
                        .unwrap_or_else(|| panic!("{control}'s tooltip"));
                    let inset = read(&view, cx, |app| app.content_edges);
                    let window = cx.update(|window, _| window.viewport_size());
                    assert!(
                        tip.left() >= inset.left
                            && tip.top() >= inset.top
                            && tip.right() <= window.width - inset.right
                            && tip.bottom() <= window.height - inset.bottom,
                        "{control}'s {tip:?} leaves a {window:?} window \
                         inset by {inset:?}"
                    );
                    rest_at(cx, Point::new(px(0.), px(0.)));
                }
            }
        }
    }
    assert!(tried.contains(&"more-toggle"), "⋮ was tried");
}

/// The Sizes menu says what a size counts. Allocated and Private are one
/// scan weighted two ways, so moving between them never rescans; Apparent
/// measures differently, so choosing it or leaving it does, and `d` steps
/// through what this scan can offer.
#[gpui_kit::test]
fn sizes_reweigh_without_a_rescan_and_only_apparent_rescans(
    cx: &mut TestAppContext,
) {
    use crate::toolbar::Sizes;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);
    // The fixture is scanned with apparent sizes.
    assert_eq!(read(&view, cx, Disktree::sizes), Sizes::Apparent);

    click_on(cx, "sizes");
    assert!(cx.debug_bounds("sizes-menu").is_some(), "the menu opens");
    press(cx, "escape");
    draw(cx);
    assert!(cx.debug_bounds("sizes-menu").is_none(), "escape closes it");

    update(&view, cx, |app, cx| app.set_sizes(Sizes::Allocated, cx));
    assert!(read(&view, cx, |app| app.scan.is_some()), "leaving rescans");
    finish_scan(&view, cx);
    assert_eq!(read(&view, cx, Disktree::sizes), Sizes::Allocated);
    assert!(!read(&view, cx, |app| app.options.apparent_size));

    let offered = read(&view, cx, |app| app.sizes_offered(Sizes::Private));
    assert_eq!(offered, cfg!(target_os = "macos"));
    let scans = read(&view, cx, |app| app.scans_done);
    press(cx, "d");
    if offered {
        assert_eq!(read(&view, cx, Disktree::sizes), Sizes::Private);
        assert!(read(&view, cx, |app| app.layout_options.private));
        assert!(
            read(&view, cx, |app| app.scan.is_none()),
            "private weights need no scan"
        );
        assert_eq!(read(&view, cx, |app| app.scans_done), scans);
        draw(cx);
        press(cx, "d");
    }
    assert_eq!(read(&view, cx, Disktree::sizes), Sizes::Apparent);
    assert!(
        read(&view, cx, |app| app.scan.is_some()),
        "apparent rescans"
    );
    assert!(!read(&view, cx, |app| app.layout_options.private));
    finish_scan(&view, cx);
}

/// A tile shows the other byte figure under its value when it has room
/// and the two differ: private under an allocated size, the shared part
/// under a private one. A tile with no clones shows one figure, as before.
#[gpui_kit::test]
fn tiles_give_the_other_byte_figure_a_second_line(cx: &mut TestAppContext) {
    use disktree_core::sharing::{Allocation, CloneInfo};
    use disktree_core::tree::{Draft, Metric, NodeKind, Tree, aggregate};
    const MIB: u64 = 1024 * 1024;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let mut root = Draft::directory("fixture");
        let mut copy = Draft::directory("copy");
        let mut data = Draft::entry("data", NodeKind::File, 40 * MIB);
        data.allocation = Some(Box::new(Allocation {
            bytes: 40 * MIB,
            identity: None,
            links: 1,
            followed: false,
            clone: Some(CloneInfo {
                device: 1,
                id: 3,
                references: 2,
                private_bytes: Some(2 * MIB),
                data_bytes: 40 * MIB,
            }),
        }));
        copy.children.push(data);
        root.children.push(copy);
        let mut plain = Draft::directory("plain");
        plain
            .children
            .push(Draft::entry("notes", NodeKind::File, 9 * MIB));
        root.children.push(plain);
        let mut root = Tree::from(root);
        aggregate(&mut root, Metric::Bytes);
        app.tree = Some(std::sync::Arc::new(root));
        app.selected = None;
        app.hovered = None;
        app.options.apparent_size = false;
        cx.notify();
    });
    draw(cx);
    let labels = |view: &Entity<Disktree>, cx: &mut Window| {
        update(view, cx, |app, _| {
            app.prepare()
                .labels
                .into_iter()
                .map(|label| (label.text, label.size_text, label.detail_text))
                .collect::<Vec<_>>()
        })
    };
    let find = |labels: &[(String, String, String)], name: &str| {
        labels
            .iter()
            .find(|label| label.0 == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} in {labels:?}"))
    };
    let allocated = labels(&view, cx);
    let copy = find(&allocated, "copy");
    assert_eq!(
        (copy.1.as_str(), copy.2.as_str()),
        ("40MiB", "2.0MiB private")
    );
    assert_eq!(find(&allocated, "plain").2, "", "no clones, one figure");

    // Set directly, as a Private choice carried over would be. Only where
    // Private is offered (a local scan on macOS) do the labels follow it;
    // elsewhere they stay allocated, as the Sizes menu says.
    update(&view, cx, |app, cx| {
        app.layout_options.private = true;
        cx.notify();
    });
    draw(cx);
    let offered = read(&view, cx, |app| {
        app.sizes_offered(crate::toolbar::Sizes::Private)
    });
    let private = labels(&view, cx);
    let copy = find(&private, "copy");
    let expected = if offered {
        ("2.0MiB", "+38MiB shared")
    } else {
        ("40MiB", "2.0MiB private")
    };
    assert_eq!((copy.1.as_str(), copy.2.as_str()), expected);
    assert_eq!(find(&private, "plain").1, "9.0MiB");
    // A filter that keeps all of a folder shows all of its private part,
    // of the private total: the figures its tile is weighted by.
    let filtered = update(&view, cx, |app, _| {
        let tree = app.tree.clone().expect("tree");
        let copy = tree.root().child_named("copy").expect("copy");
        crate::widgets::short_private_share(copy, copy.bytes)
    });
    assert_eq!(filtered, "2.0MiB of 2.0MiB");
}

/// The Sizes menu remembers Allocated or Private for the next launch, as
/// the Power Efficiency menu remembers its preset, wherever both are
/// offered. Apparent is not remembered: choosing it keeps the saved
/// weighing. Nor is Allocated where Private is not offered (an SSH host,
/// clone metadata off), where it is the only weighing on screen. A
/// choice that cannot be saved still applies, and says it was not saved.
#[gpui_kit::test]
fn the_sizes_choice_is_saved_for_the_next_launch(cx: &mut TestAppContext) {
    use crate::toolbar::{Sizes, load_sizes};
    cx.update(init);
    let temp = fixture();
    let config = tempfile::tempdir().expect("config");
    let path = config.path().join("pwrdisk/sizes");
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, _| {
        app.sizes_settings_path = Some(path.clone());
    });
    let offered = read(&view, cx, |app| app.sizes_offered(Sizes::Private));
    // The fixture is scanned with apparent sizes; leaving them rescans.
    update(&view, cx, |app, cx| app.set_sizes(Sizes::Allocated, cx));
    finish_scan(&view, cx);
    assert_eq!(path.exists(), offered, "saved only where Private is");
    assert_eq!(load_sizes(&path).expect("saved"), Sizes::Allocated);

    update(&view, cx, |app, cx| app.set_sizes(Sizes::Private, cx));
    let weighed = if offered {
        Sizes::Private
    } else {
        Sizes::Allocated
    };
    assert_eq!(load_sizes(&path).expect("saved"), weighed);

    update(&view, cx, |app, cx| app.set_sizes(Sizes::Apparent, cx));
    finish_scan(&view, cx);
    assert_eq!(read(&view, cx, Disktree::sizes), Sizes::Apparent);
    assert_eq!(
        load_sizes(&path).expect("kept"),
        weighed,
        "Apparent is asked for each time"
    );
    assert_eq!(read(&view, cx, Disktree::notice), None);

    // Without clone facts Allocated is all there is: choosing it keeps the
    // Private remembered for scans that have them.
    update(&view, cx, |app, cx| {
        app.options.apfs_clone_metadata = false;
        app.set_sizes(Sizes::Allocated, cx);
    });
    finish_scan(&view, cx);
    assert_eq!(read(&view, cx, Disktree::sizes), Sizes::Allocated);
    assert_eq!(load_sizes(&path).expect("kept"), weighed);
    update(&view, cx, |app, _| app.options.apfs_clone_metadata = true);
    if !offered {
        return;
    }

    // A directory where the file should be: the save fails, the choice
    // holds for this session, and the notice says so until closed.
    update(&view, cx, |app, _| {
        app.sizes_settings_path = Some(config.path().to_owned());
    });
    update(&view, cx, |app, cx| app.set_sizes(Sizes::Allocated, cx));
    assert_eq!(read(&view, cx, Disktree::sizes), Sizes::Allocated);
    let (message, status) =
        read(&view, cx, Disktree::notice).expect("a notice");
    assert_eq!(status, gpui_omarchy::Status::Warning);
    assert!(message.contains("could not be saved"), "{message}");
}

/// Worth a look follows the Sizes choice: under Private each row is what
/// the suggestion holds alone, ranked by it. After part of a suggestion is
/// removed, what is left of its private part is less what the removed
/// entries held alone, never less their allocation.
#[gpui_kit::test]
fn worth_a_look_reads_private_sizes_and_removals(cx: &mut TestAppContext) {
    use crate::toolbar::Sizes;
    use disktree_core::sharing::{Allocation, CloneInfo};
    use disktree_core::tree::{Draft, Metric, NodeKind, Tree, aggregate};
    const MIB: u64 = 1024 * 1024;
    let clone = |name: &str, id: u64, private: u64| {
        let mut file = Draft::entry(name, NodeKind::File, 80 * MIB);
        file.allocation = Some(Box::new(Allocation {
            bytes: 80 * MIB,
            identity: None,
            links: 1,
            followed: false,
            clone: Some(CloneInfo {
                device: 1,
                id,
                references: 2,
                private_bytes: Some(private * MIB),
                data_bytes: 80 * MIB,
            }),
        }));
        let mut dir = Draft::directory(name);
        dir.children.push(file);
        dir
    };
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let mut cache = Draft::directory(".cache");
        cache.children.push(clone("a", 1, 30));
        cache.children.push(clone("b", 2, 50));
        let mut root = Draft::directory("fixture");
        root.children.push(cache);
        let mut root = Tree::from(root);
        aggregate(&mut root, Metric::Bytes);
        disktree_core::classify::classify(&mut root);
        app.tree = Some(std::sync::Arc::new(root));
        app.crumbs = Vec::new();
        app.options.apparent_size = false;
        app.set_sizes(Sizes::Private, cx);
        // Where Private is not offered set_sizes changes nothing, so the
        // tree set here has no suggestions until they are worked out.
        app.rebuild_insights();
    });
    let offered = read(&view, cx, |app| app.sizes_offered(Sizes::Private));
    let first = |view: &Entity<Disktree>, cx: &mut Window| {
        read(view, cx, |app| {
            let candidate = app.insights.first().expect("a suggestion");
            (candidate.bytes, candidate.private)
        })
    };
    assert_eq!(first(&view, cx), (160 * MIB, 80 * MIB));
    update(&view, cx, |app, _| {
        app.removed.toggle(
            disktree_core::removal::Target {
                path: temp.path().join(".cache").join("a"),
                bytes: 80 * MIB,
                is_dir: true,
                hidden: false,
            },
            app.path_style(),
        );
        app.rebuild_insights();
    });
    // a held 30 MiB alone: 50 of the 80 are left, not 80 less 80. Below
    // the floor now, it keeps its row until a rescan.
    assert_eq!(first(&view, cx), (80 * MIB, 50 * MIB));
    let shown = read(&view, cx, |app| {
        let candidate = app.insights.first().expect("a suggestion");
        if app.private_weights() {
            candidate.private
        } else {
            candidate.bytes
        }
    });
    assert_eq!(shown, if offered { 50 * MIB } else { 80 * MIB });
}

/// A linked agent is told the suggestions chosen by allocated bytes,
/// whatever Sizes the window shows: under Private the window hides a cache
/// of clones that holds nothing alone, and the agent still hears of it.
#[gpui_kit::test]
fn the_agent_hears_of_suggestions_the_private_list_hides(
    cx: &mut TestAppContext,
) {
    use crate::toolbar::Sizes;
    use disktree_core::sharing::{Allocation, CloneInfo};
    use disktree_core::tree::{Draft, Metric, NodeKind, Tree, aggregate};
    const MIB: u64 = 1024 * 1024;
    let clone = |name: &str, id: u64| {
        let mut file = Draft::entry(name, NodeKind::File, 80 * MIB);
        file.allocation = Some(Box::new(Allocation {
            bytes: 80 * MIB,
            identity: None,
            links: 1,
            followed: false,
            clone: Some(CloneInfo {
                device: 1,
                id,
                references: 2,
                private_bytes: Some(0),
                data_bytes: 80 * MIB,
            }),
        }));
        file
    };
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let mut cache = Draft::directory(".cache");
        cache.children.push(clone("a", 1));
        cache.children.push(clone("b", 2));
        let mut root = Draft::directory("fixture");
        root.children.push(cache);
        let mut root = Tree::from(root);
        aggregate(&mut root, Metric::Bytes);
        disktree_core::classify::classify(&mut root);
        app.tree = Some(std::sync::Arc::new(root));
        app.crumbs = Vec::new();
        app.options.apparent_size = false;
        app.set_sizes(Sizes::Private, cx);
        app.rebuild_insights();
    });
    let (private, window, told) = read(&view, cx, |app| {
        let told: Vec<u64> = app
            .agent_state()
            .insights
            .iter()
            .map(|insight| insight.bytes)
            .collect();
        (app.private_weights(), app.insights.len(), told)
    });
    assert_eq!(window, usize::from(!private), "the window's own list");
    assert_eq!(told, vec![160 * MIB], "the agent's list");
    // Differential: Allocated tells the agent exactly the same.
    update(&view, cx, |app, cx| app.set_sizes(Sizes::Allocated, cx));
    let allocated: Vec<_> = read(&view, cx, |app| app.agent_state().insights);
    assert_eq!(
        allocated.iter().map(|i| i.bytes).collect::<Vec<_>>(),
        told,
        "the Sizes choice does not change what the agent hears"
    );
    assert_eq!(read(&view, cx, |app| app.insights.len()), 1);
}

/// Under private weights the List view, its keys, Tab's walk over the
/// tiles and the sibling menu rank by what each entry holds alone, as
/// the tiles are sized, and the list and the menu show that figure.
/// Allocated, every one of them reads the tree's own allocated order again.
/// Where Private is not offered nothing changes.
#[gpui_kit::test]
fn private_weights_rank_the_list_and_the_sibling_menu(cx: &mut TestAppContext) {
    use crate::toolbar::Sizes;
    use disktree_core::sharing::{Allocation, CloneInfo};
    use disktree_core::size::human_bytes;
    use disktree_core::tree::{Draft, Metric, NodeKind, Tree, aggregate};
    const MIB: u64 = 1024 * 1024;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    // Allocated: copy (40 MiB, 2 MiB of it its own), plain (9), small (3).
    // Alone: plain, small, copy.
    update(&view, cx, |app, cx| {
        let mut root = Draft::directory("fixture");
        let mut copy = Draft::directory("copy");
        let mut data = Draft::entry("data", NodeKind::File, 40 * MIB);
        data.allocation = Some(Box::new(Allocation {
            bytes: 40 * MIB,
            identity: None,
            links: 1,
            followed: false,
            clone: Some(CloneInfo {
                device: 1,
                id: 3,
                references: 2,
                private_bytes: Some(2 * MIB),
                data_bytes: 40 * MIB,
            }),
        }));
        copy.children.push(data);
        root.children.push(copy);
        for (name, mib) in [("plain", 9), ("small", 3)] {
            let mut dir = Draft::directory(name);
            dir.children
                .push(Draft::entry("notes", NodeKind::File, mib * MIB));
            root.children.push(dir);
        }
        let mut root = Tree::from(root);
        aggregate(&mut root, Metric::Bytes);
        app.tree = Some(std::sync::Arc::new(root));
        app.crumbs = Vec::new();
        app.selected = None;
        app.hovered = None;
        app.options.apparent_size = false;
        cx.notify();
    });
    let offered = read(&view, cx, |app| app.sizes_offered(Sizes::Private));
    let names = |view: &Entity<Disktree>, cx: &mut Window| {
        read(view, cx, |app| {
            let tree = app.tree.clone().expect("tree");
            let root = tree.root();
            let listed = app
                .file_entries()
                .into_iter()
                .map(|index| root.children().at(index).name().to_string())
                .collect::<Vec<_>>();
            let (rows, _) = app.siblings(&[]);
            let menu = rows
                .iter()
                .map(|row| (row.name.clone(), row.value))
                .collect::<Vec<_>>();
            (listed, menu)
        })
    };
    let selected_name = |view: &Entity<Disktree>, cx: &mut Window| {
        read(view, cx, |app| {
            let crumbs = app.selected.clone().expect("a selection");
            app.node_at(&crumbs).expect("node").name().to_string()
        })
    };
    let allocated = ["copy", "plain", "small"].map(String::from).to_vec();
    let alone = ["plain", "small", "copy"].map(String::from).to_vec();

    update(&view, cx, |app, cx| app.set_sizes(Sizes::Private, cx));
    focus_file_list(&view, cx);
    let (listed, menu) = names(&view, cx);
    let expected = if offered { &alone } else { &allocated };
    assert_eq!(&listed, expected);
    let menu_names: Vec<String> =
        menu.iter().map(|(name, _)| name.clone()).collect();
    assert_eq!(&menu_names, expected, "the menu ranks as the list does");
    let copy_value = menu
        .iter()
        .find(|(name, _)| name == "copy")
        .map(|(_, value)| *value);
    assert_eq!(copy_value, Some(if offered { 2 * MIB } else { 40 * MIB }));
    // The list's keys walk that order: the first Down lands on the
    // largest, the next on the one after it.
    press(cx, "down");
    assert_eq!(selected_name(&view, cx), expected[0]);
    press(cx, "down");
    assert_eq!(selected_name(&view, cx), expected[1]);
    // The row says the figure it is ranked by, what more it shares with
    // other clones and the allocated total, never as "on disk".
    let copy_size = read(&view, cx, |app| {
        let crumbs = vec![0];
        let node = app.node_at(&crumbs).expect("copy");
        assert_eq!(node.name(), "copy");
        app.entry_size(&crumbs, node)
    });
    assert_eq!(
        copy_size,
        human_bytes(if offered { 2 * MIB } else { 40 * MIB })
    );
    if offered {
        let split = read(&view, cx, |app| {
            app.node_at(&[0])
                .and_then(|node| crate::views::size_split(app, node))
        })
        .expect("a clone split");
        assert_eq!(
            split,
            format!(
                "+{} shared with other APFS clones \u{00b7} {} allocated",
                human_bytes(38 * MIB),
                human_bytes(40 * MIB)
            )
        );
    }
    // Tab over the tiles walks the same rank.
    update(&view, cx, |app, cx| {
        app.file_list = false;
        app.selected = None;
        app.cycle_sibling(1, cx);
    });
    assert_eq!(selected_name(&view, cx), expected[0]);
    update(&view, cx, |app, cx| app.cycle_sibling(1, cx));
    assert_eq!(selected_name(&view, cx), expected[1]);
    draw(cx);

    // A filter keeps the rank: "t" passes data and both notes files.
    focus_file_list(&view, cx);
    press(cx, "/ t enter");
    let (listed, _) = names(&view, cx);
    assert!(read(&view, cx, |app| app.layout_filter().is_some()));
    assert_eq!(&listed, expected, "filtered, still ranked");
    press(cx, "escape");
    // Another directory is ranked afresh, not read from the last one's.
    update(&view, cx, |app, cx| {
        let plain = vec![1];
        assert_eq!(app.node_at(&plain).expect("plain").name(), "plain");
        app.go_to(plain, cx);
    });
    let entries = read(&view, cx, Disktree::file_entries);
    assert_eq!(entries, [0], "plain holds one file");

    // Allocated again: the tree's own order, and allocated figures.
    update(&view, cx, |app, cx| {
        app.go_to(Vec::new(), cx);
        app.set_sizes(Sizes::Allocated, cx);
    });
    let (listed, menu) = names(&view, cx);
    assert_eq!(listed, allocated);
    assert_eq!(menu[0], ("copy".to_string(), 40 * MIB));
}

/// The List view follows the selection to the page it ranks on when the
/// Sizes choice reorders it: a large clone, first allocated, ranks last by
/// what it holds alone, a page further on.
#[gpui_kit::test]
fn the_list_follows_the_selection_when_sizes_rerank_it(
    cx: &mut TestAppContext,
) {
    use crate::file_list::PAGE_SIZE;
    use crate::toolbar::Sizes;
    use disktree_core::sharing::{Allocation, CloneInfo};
    use disktree_core::tree::{Draft, Metric, NodeKind, Tree, aggregate};
    const MIB: u64 = 1024 * 1024;
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        let mut root = Draft::directory("fixture");
        let mut clone = Draft::entry("clone", NodeKind::File, 900 * MIB);
        clone.allocation = Some(Box::new(Allocation {
            bytes: 900 * MIB,
            identity: None,
            links: 1,
            followed: false,
            clone: Some(CloneInfo {
                device: 1,
                id: 9,
                references: 2,
                private_bytes: Some(0),
                data_bytes: 900 * MIB,
            }),
        }));
        root.children.push(clone);
        for index in 0..PAGE_SIZE as u64 + 20 {
            root.children.push(Draft::entry(
                format!("file-{index:03}"),
                NodeKind::File,
                (index + 1) * MIB,
            ));
        }
        let mut root = Tree::from(root);
        aggregate(&mut root, Metric::Bytes);
        app.tree = Some(std::sync::Arc::new(root));
        app.crumbs = Vec::new();
        app.options.apparent_size = false;
        app.file_list = true;
        let clone = app
            .tree()
            .and_then(|tree| {
                tree.children().iter().position(|c| c.name() == "clone")
            })
            .expect("clone");
        app.selected = Some(vec![clone]);
        cx.notify();
    });
    draw(cx);
    assert_eq!(read(&view, cx, |app| app.file_page), 0, "first allocated");
    let offered = read(&view, cx, |app| app.sizes_offered(Sizes::Private));
    update(&view, cx, |app, cx| app.set_sizes(Sizes::Private, cx));
    draw(cx);
    assert_eq!(
        read(&view, cx, |app| app.file_page),
        usize::from(offered),
        "holding nothing alone, it ranks last"
    );
    update(&view, cx, |app, cx| app.set_sizes(Sizes::Allocated, cx));
    assert_eq!(read(&view, cx, |app| app.file_page), 0);
}

/// A Private choice made on a Mac does not claim to apply where it is not
/// offered: an SSH host's tree has no clone facts, so its sizes are on
/// disk, and the bar must say so.
#[gpui_kit::test]
fn sizes_read_allocated_where_private_is_not_offered(cx: &mut TestAppContext) {
    use crate::toolbar::Sizes;
    cx.update(init);
    let temp = fixture();
    let (view, cx, _) = remote_view_over(temp.path(), cx);
    update(&view, cx, |app, cx| {
        app.remote = Some("dev".into());
        app.options.apparent_size = false;
        app.layout_options.private = true;
        cx.notify();
    });
    assert!(!read(&view, cx, |app| app.sizes_offered(Sizes::Private)));
    assert_eq!(read(&view, cx, Disktree::sizes), Sizes::Allocated);
}

/// The startup chooser over one listed root, `root`, with usage reports
/// kept in `dir`.
fn chooser_over<'a>(
    root: &Path,
    dir: &Path,
    cx: &'a mut TestAppContext,
) -> (Entity<Disktree>, &'a mut Window) {
    let (view, cx) =
        cx.add_window_view(|_, cx| Disktree::choose(options(), 3, None, cx));
    cx.run_until_parked();
    let point = root.to_path_buf();
    let dir = dir.to_path_buf();
    update(&view, cx, move |app, _| {
        app.reports_dir = Some(dir);
        list_one_root(app, point);
    });
    draw(cx);
    (view, cx)
}

/// Stands `point` in for this computer's mounts, which a test must not
/// list on screen or scan.
fn list_one_root(app: &mut Disktree, point: PathBuf) {
    app.volumes = vec![Volume {
        point,
        device: None,
        space: None,
    }];
    app.volumes_loading = false;
    app.volume_highlight = 0;
}

/// Press and release at `at` as the `count`th click of a gesture.
fn click_at(cx: &mut Window, at: Point<Pixels>, count: usize) {
    cx.simulate_event(gpui_kit::MouseDownEvent {
        button: gpui_kit::MouseButton::Left,
        position: at,
        modifiers: gpui_kit::Modifiers::none(),
        click_count: count,
        first_mouse: false,
    });
    cx.simulate_event(gpui_kit::MouseUpEvent {
        button: gpui_kit::MouseButton::Left,
        position: at,
        modifiers: gpui_kit::Modifiers::none(),
        click_count: count,
    });
    draw(cx);
}

/// A click on a listed root only selects it, however often; the second
/// press of a double click scans it, as Scan would.
#[gpui_kit::test]
fn a_double_click_on_a_listed_root_scans_it(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let reports = tempfile::tempdir().expect("tempdir");
    let (view, cx) = chooser_over(temp.path(), reports.path(), cx);
    let row = cx
        .debug_bounds("volume-0")
        .expect("the listed root")
        .center();
    for _ in 0..3 {
        click_at(cx, row, 1);
        read(&view, cx, |app| {
            assert!(app.volumes_open && app.awaiting_root);
            assert!(app.scan.is_none(), "a single click never scans");
            assert_eq!(app.volume_highlight, 0);
        });
    }
    click_at(cx, row, 2);
    assert!(!read(&view, cx, |app| app.volumes_open || app.awaiting_root));
    assert_eq!(
        read(&view, cx, |app| app.root_path.clone()),
        dunce::canonicalize(temp.path()).unwrap()
    );
    finish_scan(&view, cx);
}

/// Recent roots that are there now come first with a rule after them,
/// and a root chosen in the chooser goes to the top and is remembered.
#[gpui_kit::test]
fn the_chooser_lists_recent_roots_first_and_remembers_the_chosen_one(
    cx: &mut TestAppContext,
) {
    use crate::recent_roots::{Recent, load};

    cx.update(init);
    let temp = fixture();
    let reports = tempfile::tempdir().expect("tempdir");
    let recent = tempfile::tempdir().expect("tempdir");
    let recent_path = dunce::canonicalize(recent.path()).unwrap();
    let unplugged = recent_path.join("unplugged");
    let saved = reports.path().join("settings/recent-roots");
    let (view, cx) = chooser_over(temp.path(), reports.path(), cx);
    let listed = temp.path().to_path_buf();
    let (kept_recent, kept_saved) = (recent_path.clone(), saved.clone());
    update(&view, cx, move |app, cx| {
        app.recent_roots_path = Some(kept_saved);
        app.recent_roots = vec![
            Recent {
                path: unplugged,
                volume: None,
                at: 2,
            },
            Recent {
                path: kept_recent.clone(),
                volume: None,
                at: 1,
            },
        ];
        app.finish_volume_listing(
            Ok((
                vec![Volume {
                    point: listed,
                    device: None,
                    space: None,
                }],
                None,
            )),
            &[kept_recent],
            cx,
        );
    });
    draw(cx);
    read(&view, cx, |app| {
        let points: Vec<_> = app
            .volumes
            .iter()
            .map(|volume| volume.point.clone())
            .collect();
        assert_eq!(points, [recent_path.clone(), temp.path().to_path_buf()]);
        assert_eq!(app.volumes_recent, 1);
        assert_eq!(app.volume_highlight, 0, "Enter rescans the last root");
    });
    assert!(cx.debug_bounds("source-recent-rule").is_some());
    let row = cx.debug_bounds("volume-1").expect("listed root").center();
    click_at(cx, row, 1);
    click_at(cx, row, 2);
    let chosen = dunce::canonicalize(temp.path()).unwrap();
    let expected = [chosen, recent_path.join("unplugged"), recent_path];
    read(&view, cx, |app| {
        let points: Vec<_> =
            app.recent_roots.iter().map(|r| r.path.clone()).collect();
        assert_eq!(points, expected);
    });
    let remembered: Vec<_> =
        load(&saved).into_iter().map(|recent| recent.path).collect();
    assert_eq!(remembered, expected);
    finish_scan(&view, cx);
}

/// When every listed root is recent the rule still comes before the
/// Directory row.
#[gpui_kit::test]
fn the_rule_precedes_directory_when_every_root_is_recent(
    cx: &mut TestAppContext,
) {
    use crate::recent_roots::Recent;

    cx.update(init);
    let temp = fixture();
    let reports = tempfile::tempdir().expect("tempdir");
    let (view, cx) = chooser_over(temp.path(), reports.path(), cx);
    let listed = temp.path().to_path_buf();
    update(&view, cx, move |app, cx| {
        app.recent_roots = vec![Recent {
            path: listed.clone(),
            volume: None,
            at: 0,
        }];
        app.finish_volume_listing(
            Ok((
                vec![Volume {
                    point: listed.clone(),
                    device: None,
                    space: None,
                }],
                None,
            )),
            &[listed],
            cx,
        );
    });
    draw(cx);
    assert_eq!(read(&view, cx, |app| app.volumes_recent), 1);
    assert!(cx.debug_bounds("source-recent-rule").is_some());
}

/// Without recent roots there is no rule.
#[gpui_kit::test]
fn the_chooser_draws_no_rule_before_any_scan(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let reports = tempfile::tempdir().expect("tempdir");
    let (view, cx) = chooser_over(temp.path(), reports.path(), cx);
    assert_eq!(read(&view, cx, |app| app.volumes_recent), 0);
    assert!(cx.debug_bounds("source-recent-rule").is_none());
}

/// The chooser's checkbox is ticked until it is clicked, and SSH hosts,
/// which reports do not cover, are not offered it.
#[gpui_kit::test]
fn the_chooser_offers_a_usage_report_for_this_computer_only(
    cx: &mut TestAppContext,
) {
    use crate::scan_report::TICK_ID;

    cx.update(init);
    let temp = fixture();
    let reports = tempfile::tempdir().expect("tempdir");
    let choice = reports.path().join("settings/save-usage-report");
    let (view, cx) = chooser_over(temp.path(), reports.path(), cx);
    update(&view, cx, |app, _| {
        app.report_settings_path = Some(choice.clone());
    });
    assert!(read(&view, cx, |app| app.save_report), "on by default");
    click_on(cx, TICK_ID);
    assert!(!read(&view, cx, |app| app.save_report));
    assert!(!crate::scan_report::load(&choice).expect("remembered"));
    click_on(cx, TICK_ID);
    assert!(read(&view, cx, |app| app.save_report));
    assert!(crate::scan_report::load(&choice).expect("remembered"));
    assert!(read(&view, cx, |app| app.awaiting_root && app.scan.is_none()));

    choose_ssh(cx);
    assert!(cx.debug_bounds(TICK_ID).is_none(), "not for SSH hosts");
}

/// A report is saved for exactly the scans the chooser starts while its
/// box is ticked: the model is a count that only such a scan raises. A
/// rescan and a widening raise nothing, with the box ticked or not, and
/// each report is of the root that was chosen, with the tree's own total.
#[gpui_kit::test]
fn a_usage_report_is_saved_only_for_a_ticked_chooser_scan(
    cx: &mut TestAppContext,
) {
    use disktree_core::usage_report::library;

    #[derive(Clone, Copy, Debug)]
    enum Step {
        Choose,
        Rescan,
        Widen,
        Tick,
    }
    use Step::{Choose, Rescan, Tick, Widen};

    cx.update(init);
    let temp = fixture();
    let reports = tempfile::tempdir().expect("tempdir");
    let dir = reports.path().join("usage-reports");
    let root = dunce::canonicalize(temp.path().join("junk")).unwrap();
    let above = dunce::canonicalize(temp.path()).unwrap();
    let (view, cx) = chooser_over(&root, &dir, cx);

    let mut expected = 0;
    let mut ticked = true;
    for (at, step) in [
        Choose, Rescan, Choose, Widen, Rescan, Tick, Choose, Rescan, Widen,
        Tick, Choose,
    ]
    .into_iter()
    .enumerate()
    {
        match step {
            Choose => {
                if !read(&view, cx, |app| app.volumes_open) {
                    update(&view, cx, Disktree::open_volumes);
                    cx.run_until_parked();
                }
                let point = root.clone();
                update(&view, cx, move |app, cx| {
                    list_one_root(app, point);
                    app.choose_volume(cx);
                });
                expected += usize::from(ticked);
            }
            Rescan => update(&view, cx, Disktree::start_scan),
            Widen => {
                let above = above.clone();
                update(&view, cx, move |app, cx| app.widen_to(above, cx));
            }
            Tick => {
                update(&view, cx, Disktree::toggle_save_report);
                ticked = !ticked;
            }
        }
        if !matches!(step, Tick) {
            finish_scan(&view, cx);
            // The report is built and written off the UI thread.
            cx.run_until_parked();
        }
        let (saved, unreadable) = library::list(&dir);
        assert!(unreadable.is_empty(), "{unreadable:?}");
        assert_eq!(saved.len(), expected, "after step {at}, {step:?}");
        if matches!(step, Choose) && ticked {
            let newest = library::read(&saved[0].path).expect("the report");
            assert_eq!(Path::new(&newest.header.root), root);
            let total =
                read(&view, cx, |app| app.tree().expect("a tree").bytes);
            assert_eq!(newest.header.totals.bytes, total);
            assert!(!newest.header.completeness.cancelled);
            assert!(newest.header.volume.space_before.is_some());
            assert_eq!(
                read(&view, cx, Disktree::notice).map(|(said, _)| said),
                Some(
                    "Usage report saved. File \u{203a} Usage History \
                     compares it with earlier ones."
                        .to_owned()
                )
            );
        }
    }
    assert_eq!(expected, 3, "the steps cover ticked and unticked scans");
}

/// Usage History, already open, lists a report the moment a scan saves
/// it.
#[gpui_kit::test]
fn an_open_usage_history_lists_a_report_as_it_is_saved(
    cx: &mut TestAppContext,
) {
    use crate::usage_history::UsageHistory;

    cx.update(init);
    let temp = fixture();
    let reports = tempfile::tempdir().expect("tempdir");
    let dir = reports.path().join("usage-reports");
    let history =
        cx.add_window(|_, cx| UsageHistory::new(Some(dir.clone()), cx));
    let (view, cx) = chooser_over(temp.path(), &dir, cx);
    assert!(
        history
            .read_with(cx, |view, _| view.reports().is_empty())
            .expect("open")
    );
    update(&view, cx, Disktree::choose_volume);
    finish_scan(&view, cx);
    cx.run_until_parked();
    assert_eq!(
        history
            .read_with(cx, |view, _| view.reports().len())
            .expect("open"),
        1
    );
}

/// File › Save Usage Report writes a report of the scan on screen exactly
/// when that scan is finished, has lost nothing to a removal, and has no
/// report yet, whoever started it. The model is those two facts and a
/// count; every refusal says why in a notice and writes nothing.
#[gpui_kit::test]
fn save_usage_report_writes_one_report_per_untouched_scan(
    cx: &mut TestAppContext,
) {
    use disktree_core::usage_report::library;

    #[derive(Clone, Copy, Debug)]
    enum Step {
        Save,
        Choose,
        Rescan,
        Widen,
        /// A widening that is stopped: the old tree stays on screen.
        WidenStopped,
        Remove,
        Tick,
    }
    use Step::{Choose, Remove, Rescan, Save, Tick, Widen, WidenStopped};

    cx.update(init);
    let temp = fixture();
    let reports = tempfile::tempdir().expect("tempdir");
    let dir = reports.path().join("usage-reports");
    let root = dunce::canonicalize(temp.path().join("junk")).unwrap();
    let above = dunce::canonicalize(temp.path()).unwrap();
    let (view, cx) = chooser_over(&root, &dir, cx);

    let mut expected = 0;
    let mut ticked = true;
    // The model: whether a scan is on screen, whether it has a report,
    // and whether anything was removed since.
    let (mut scanned, mut saved, mut removed) = (false, false, false);
    for (at, step) in [
        Save,
        Choose,
        WidenStopped,
        Save,
        Rescan,
        Save,
        WidenStopped,
        Save,
        Widen,
        Save,
        Rescan,
        WidenStopped,
        Save,
        Rescan,
        Remove,
        Save,
        Rescan,
        Save,
        Tick,
        Choose,
        Save,
        Save,
        Remove,
        Save,
    ]
    .into_iter()
    .enumerate()
    {
        let mut scans = true;
        match step {
            Save => {
                scans = false;
                update(&view, cx, Disktree::clear_notice);
                update(&view, cx, Disktree::save_report_now);
                let writes = scanned && !saved && !removed;
                expected += usize::from(writes);
                saved |= writes;
                assert_eq!(
                    read(&view, cx, Disktree::notice).is_some(),
                    !writes,
                    "step {at}: a refusal says why at once"
                );
            }
            Choose => {
                if !read(&view, cx, |app| app.volumes_open) {
                    update(&view, cx, Disktree::open_volumes);
                    cx.run_until_parked();
                }
                let point = root.clone();
                update(&view, cx, move |app, cx| {
                    list_one_root(app, point);
                    app.choose_volume(cx);
                });
                expected += usize::from(ticked);
                saved = ticked;
            }
            Rescan => {
                update(&view, cx, Disktree::start_scan);
                saved = false;
            }
            Widen => {
                let above = above.clone();
                update(&view, cx, move |app, cx| app.widen_to(above, cx));
                saved = false;
            }
            WidenStopped => {
                scans = false;
                let above = above.clone();
                update(&view, cx, move |app, cx| {
                    app.widen_to(above, cx);
                    app.cancel_scan(cx);
                });
            }
            Remove => {
                scans = false;
                let path = read(&view, cx, |app| app.root_path.join("deeper"));
                update(&view, cx, move |app, _| {
                    app.note_removed(vec![disktree_core::removal::Target {
                        path,
                        bytes: 100_000,
                        is_dir: true,
                        hidden: false,
                    }]);
                });
                removed = true;
            }
            Tick => {
                scans = false;
                update(&view, cx, Disktree::toggle_save_report);
                ticked = !ticked;
            }
        }
        if scans {
            finish_scan(&view, cx);
            scanned = true;
            removed = false;
        }
        // The report is built and written off the UI thread.
        cx.run_until_parked();
        let (reports, unreadable) = library::list(&dir);
        assert!(unreadable.is_empty(), "{unreadable:?}");
        assert_eq!(reports.len(), expected, "after step {at}, {step:?}");
        assert_eq!(
            read(&view, cx, |app| app.report_refusal().is_none()),
            scanned && !saved && !removed,
            "after step {at}, {step:?}"
        );
    }
    assert_eq!(expected, 6, "the steps reach every kind of scan");
}

/// The menu row reaches the main window, for a scan no chooser started.
#[gpui_kit::test]
fn the_menu_saves_a_report_of_a_scan_no_chooser_started(
    cx: &mut TestAppContext,
) {
    use disktree_core::usage_report::library;

    cx.update(init);
    let temp = fixture();
    let reports = tempfile::tempdir().expect("tempdir");
    let dir = reports.path().join("usage-reports");
    let (view, cx) = view_over(temp.path(), cx);
    update(&view, cx, |app, _| app.reports_dir = Some(dir.clone()));
    // The report is of the scan as it ended, however late it is asked for.
    let ended = update(&view, cx, |app, _| {
        let landed = app.report_landed.as_mut().expect("a landed scan");
        landed.ended.at -= 3_600;
        landed.ended.elapsed_ms = Some(1_234);
        landed.ended.at
    });
    cx.dispatch_action(crate::app_menu::SaveUsageReport);
    cx.run_until_parked();
    let (saved, _) = library::list(&dir);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].header.captured_at, ended);
    assert_eq!(saved[0].header.scan_elapsed_ms, Some(1_234));
    assert_eq!(Path::new(&saved[0].header.root), temp.path());
    assert_eq!(
        saved[0].header.totals.bytes,
        read(&view, cx, |app| app.tree().expect("a tree").bytes)
    );
    // The same scan again says it is saved, and writes nothing.
    cx.dispatch_action(crate::app_menu::SaveUsageReport);
    cx.run_until_parked();
    assert_eq!(library::list(&dir).0.len(), 1);
    assert!(
        read(&view, cx, Disktree::notice)
            .is_some_and(|(said, _)| said.contains("already saved"))
    );
}

#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn macos_compact_bar_semantics_and_usage_history_match_finder_available(
    cx: &mut TestAppContext,
) {
    use disktree_core::size::human_bytes;
    use disktree_core::space::{NativeSpace, SpaceInfo};
    use gpui_kit::AppContext as _;

    cx.update(init);
    let temp = fixture();
    let reports = tempfile::tempdir().expect("tempdir");
    let dir = reports.path().join("usage-reports");
    let (view, cx) = view_over(temp.path(), cx);
    let macos_space = SpaceInfo {
        total: 2_000_000_000_000,
        free: 36_000_000_000,
        available: 36_000_000_000,
        native: Some(NativeSpace {
            used: Some(1_930_000_000_000),
            available: Some(155_000_000_000),
        }),
    };
    update(&view, cx, |app, cx| {
        app.reports_dir = Some(dir.clone());
        app.space = Some(macos_space);
        if let Some(landed) = app.report_landed.as_mut() {
            landed.ended.space_after = Some(macos_space);
        }
        cx.notify();
    });

    let avail = human_bytes(155_000_000_000);
    let free = human_bytes(36_000_000_000);
    let purge = human_bytes(119_000_000_000);

    // Accessibility summary reports macOS available + purgeable caveat.
    let summary = update(&view, cx, |app, _| app.accessibility_status());
    assert!(summary.contains(&format!("{avail} available")), "{summary}");
    assert!(summary.contains(&format!("{free} free now")), "{summary}");
    assert!(summary.contains(&format!("{purge} purgeable")), "{summary}");

    // Narrow window hides the side panel and shows the compact space banner
    // with macOS available + purgeable caveat.
    cx.simulate_resize(gpui_kit::size(px(640.), px(720.)));
    draw(cx);
    assert!(
        cx.debug_bounds("side-panel").is_none(),
        "narrow window folds the side panel into the compact bar"
    );
    let compact_label = read(&view, cx, crate::views::compact_space_for_test);
    assert!(
        compact_label.contains(&format!("{avail} available")),
        "{compact_label}"
    );
    assert!(
        compact_label.contains(&format!("{free} free now")),
        "{compact_label}"
    );
    assert!(
        compact_label.contains(&format!("{purge} purgeable")),
        "{compact_label}"
    );

    // Usage History row reports macOS available + purgeable caveat.
    cx.dispatch_action(crate::app_menu::SaveUsageReport);
    cx.run_until_parked();
    let history = cx.update(|_, cx| {
        cx.new(|cx| crate::usage_history::UsageHistory::new(Some(dir), cx))
    });
    let row_label = history
        .read_with(cx, |view, _| view.row_capacity_summary_for_test(0))
        .expect("row summary");
    assert!(
        row_label.contains(&format!("{avail} available")),
        "{row_label}"
    );
    assert!(row_label.contains(&format!("{free} free")), "{row_label}");
    assert!(
        row_label.contains(&format!("{purge} purgeable")),
        "{row_label}"
    );
}

#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn fast_cold_start_scan_waits_for_in_flight_space_probe_before_saving_report(
    cx: &mut TestAppContext,
) {
    use disktree_core::space::{NativeSpace, SpaceInfo};
    use disktree_core::usage_report::library;

    cx.update(init);
    let temp = fixture();
    let reports = tempfile::tempdir().expect("tempdir");
    let dir = reports.path().join("usage-reports");
    let (view, cx) = view_over(temp.path(), cx);

    let raw_only = SpaceInfo {
        total: 2_000_000_000_000,
        free: 36_000_000_000,
        available: 36_000_000_000,
        native: None,
    };
    let with_native = SpaceInfo {
        native: Some(NativeSpace {
            used: Some(1_930_000_000_000),
            available: Some(155_000_000_000),
        }),
        ..raw_only
    };

    // Simulate a fast cold-start scan landing while the initial space probe
    // is still in flight: auto-save waits rather than freezing raw-only space.
    let (path, epoch) = update(&view, cx, |app, cx| {
        app.reports_dir = Some(dir.clone());
        app.space = Some(raw_only);
        if let Some(landed) = app.report_landed.as_mut() {
            landed.ended.space_after = Some(raw_only);
            landed.written = false;
        }
        let epoch = app.scan_epoch;
        app.report_wanted = Some(epoch);
        app.space_refresh_in_flight = Some(epoch);
        app.save_pending_report(cx);
        (app.root_path.clone(), epoch)
    });
    cx.run_until_parked();
    assert!(
        library::list(&dir).0.is_empty(),
        "auto-save waits while the cold-start probe is in flight"
    );

    // Once the background probe finishes, it backfills `ended.space_after`
    // and flushes the pending report with macOS Available capacity included.
    update(&view, cx, |app, cx| {
        app.finish_space_refresh(&path, epoch, Some(with_native), cx);
    });
    cx.run_until_parked();
    let (saved, unreadable) = library::list(&dir);
    assert!(unreadable.is_empty(), "{unreadable:?}");
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0]
            .header
            .volume
            .space_after
            .and_then(|space| space.reclaimable_available()),
        Some(155_000_000_000)
    );

    // If a probe completes without native availability, the report still saves.
    let dir2 = reports.path().join("usage-reports-fallback");
    update(&view, cx, |app, cx| {
        app.reports_dir = Some(dir2.clone());
        app.space = Some(raw_only);
        if let Some(landed) = app.report_landed.as_mut() {
            landed.ended.space_after = Some(raw_only);
            landed.written = false;
        }
        app.report_wanted = Some(epoch);
        app.space_refresh_in_flight = Some(epoch);
        app.save_pending_report(cx);
        app.finish_space_refresh(&path, epoch, Some(raw_only), cx);
    });
    cx.run_until_parked();
    assert_eq!(library::list(&dir2).0.len(), 1);
}

#[gpui_kit::test]
fn cached_snapshot_rehydrates_with_age_indicator_and_mcp_cached_status(
    cx: &mut TestAppContext,
) {
    use disktree_core::path_style::PathStyle;
    use disktree_core::snapshot::{
        SnapshotMeta, SnapshotOptions, save_snapshot,
    };

    cx.update(init);
    let temp = fixture();
    let snap_dir = tempfile::tempdir().expect("tempdir");
    let snap_path = snap_dir.path().join("fixture.pwrdisk");

    let (view, cx) = view_over(temp.path(), cx);
    let scanned_at = crate::state::now_seconds() - 7_200;
    read(&view, cx, |app| {
        let tree = app.tree.as_ref().expect("scanned tree");
        let meta = SnapshotMeta {
            root: temp.path().to_path_buf(),
            path_style: PathStyle::Native,
            options: SnapshotOptions::from(&app.options),
            scanned_at,
            scan_elapsed_ms: Some(42),
            unreadable: 0,
        };
        save_snapshot(tree, &meta, &snap_path, None).expect("save snapshot");
    });

    // Live scan is not cached in UI or MCP.
    assert!(!read(&view, cx, Disktree::is_cached_snapshot));
    assert!(
        !read(&view, cx, Disktree::agent_state)
            .tree
            .expect("live tree")
            .cached
    );

    // Rehydrate from the saved snapshot via read-only mmap.
    update(&view, cx, |app, cx| {
        app.load_snapshot_now(snap_path.clone(), true, cx)
            .expect("load snapshot");
    });
    draw(cx);

    assert!(read(&view, cx, Disktree::is_cached_snapshot));
    let badge = read(&view, cx, Disktree::snapshot_badge_label)
        .expect("cached snapshot badge");
    assert!(badge.contains("Cached snapshot"), "{badge}");
    assert!(badge.contains("2 h ago"), "{badge}");
    assert!(
        cx.debug_bounds("cached-snapshot-indicator").is_some(),
        "explore screen must show cached-snapshot indicator"
    );
    let state = read(&view, cx, Disktree::agent_state);
    assert!(
        state.tree.expect("cached tree").cached,
        "MCP state must report cached=true"
    );

    // Navigating in treemap and file list pages into the mapped tree cleanly.
    let junk_crumbs = read(&view, cx, |app| {
        app.crumbs_for_path(&temp.path().join("junk"))
    })
    .expect("junk dir in rehydrated snapshot");
    update(&view, cx, |app, cx| {
        app.crumbs = junk_crumbs.clone();
        app.file_list = true;
        cx.notify();
    });
    draw(cx);
    assert_eq!(
        read(&view, cx, Disktree::current_path),
        temp.path().join("junk")
    );
}

#[gpui_kit::test]
fn marking_on_cached_snapshot_warns_and_preserves_live_preflight(
    cx: &mut TestAppContext,
) {
    use disktree_core::path_style::PathStyle;
    use disktree_core::snapshot::{
        SnapshotMeta, SnapshotOptions, save_snapshot,
    };

    cx.update(init);
    let temp = fixture();
    let snap_dir = tempfile::tempdir().expect("tempdir");
    let snap_path = snap_dir.path().join("cached.pwrdisk");

    let (view, cx) = view_over(temp.path(), cx);
    let scanned_at = crate::state::now_seconds() - 10_800;
    read(&view, cx, |app| {
        let tree = app.tree.as_ref().expect("tree");
        let meta = SnapshotMeta {
            root: temp.path().to_path_buf(),
            path_style: PathStyle::Native,
            options: SnapshotOptions::from(&app.options),
            scanned_at,
            scan_elapsed_ms: Some(15),
            unreadable: 0,
        };
        save_snapshot(tree, &meta, &snap_path, None).expect("save");
    });

    // Mutate disk after the snapshot was captured so cached sizes are stale.
    let late_file = temp.path().join("junk/late.bin");
    std::fs::write(&late_file, vec![0xCD_u8; 4096]).expect("write late file");

    update(&view, cx, |app, cx| {
        app.load_snapshot_now(snap_path.clone(), true, cx)
            .expect("rehydrate");
    });
    let junk_crumbs = read(&view, cx, |app| {
        app.crumbs_for_path(&temp.path().join("junk"))
    })
    .expect("junk crumbs");

    // Marking on a cached tree succeeds with a clear staleness warning.
    update(&view, cx, |app, cx| {
        app.selected = Some(junk_crumbs.clone());
        app.toggle_mark_checked(&junk_crumbs, true, cx);
    });
    draw(cx);

    assert_eq!(read(&view, cx, |app| app.marks.len()), 1);
    let (said, status) =
        read(&view, cx, Disktree::notice).expect("staleness warning toast");
    assert_eq!(status, gpui_omarchy::Status::Warning);
    assert!(said.contains("Cached snapshot"), "{said}");
    assert!(said.contains("re-verifies"), "{said}");
    assert!(cx.debug_bounds("cached-mark-warning").is_some());
    assert!(cx.debug_bounds("rescan-selected-dir").is_some());
    assert!(cx.debug_bounds("rescan-full-root").is_some());

    // Review screen also displays the cached staleness warning and offers rescan.
    update(&view, cx, |app, cx| {
        app.removal_mode = RemovalMode::Permanent;
        app.open_review(cx);
    });
    inspect_raw(&view, cx);
    draw(cx);
    assert!(cx.debug_bounds("cached-review-warning").is_some());

    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let cache = disktree_core::snapshot::SnapshotCache::new(
        cache_dir.path().to_path_buf(),
    );
    let cached_snap_path = cache.path_for(temp.path(), PathStyle::Native);
    std::fs::copy(&snap_path, &cached_snap_path).expect("copy to cache");
    assert!(cached_snap_path.exists());

    // Confirming removal still executes live on-disk worker preflight,
    // removes the real directory (including the post-snapshot file), and
    // invalidates the root's cached snapshot so the next launch never reloads
    // pre-removal sizes.
    update(&view, cx, |app, cx| {
        app.snapshots_dir = Some(cache_dir.path().to_path_buf());
        app.commit(false, cx);
        app.confirm_delete(cx);
    });
    for _ in 0..500 {
        if !read(&view, cx, |app| app.run.is_some()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        let epoch = read(&view, cx, |app| app.run_epoch);
        update(&view, cx, |app, cx| {
            let _ = app.poll_removal_once(epoch, cx);
        });
    }
    assert!(
        !temp.path().join("junk").exists(),
        "live removal preflight and delete must remove junk on disk"
    );
    assert!(
        !cached_snap_path.exists(),
        "finished removal must invalidate the root's cached snapshot"
    );
}

#[gpui_kit::test]
fn rescan_selected_directory_replaces_cached_snapshot_with_live_scan(
    cx: &mut TestAppContext,
) {
    use disktree_core::path_style::PathStyle;
    use disktree_core::snapshot::{
        SnapshotMeta, SnapshotOptions, save_snapshot,
    };

    cx.update(init);
    let temp = fixture();
    let snap_dir = tempfile::tempdir().expect("tempdir");
    let snap_path = snap_dir.path().join("cached.pwrdisk");

    let (view, cx) = view_over(temp.path(), cx);
    read(&view, cx, |app| {
        let tree = app.tree.as_ref().expect("tree");
        let meta = SnapshotMeta {
            root: temp.path().to_path_buf(),
            path_style: PathStyle::Native,
            options: SnapshotOptions::from(&app.options),
            scanned_at: crate::state::now_seconds() - 3_600,
            scan_elapsed_ms: Some(10),
            unreadable: 0,
        };
        save_snapshot(tree, &meta, &snap_path, None).expect("save");
    });

    // Add a new file inside `junk/` after snapshot capture.
    let fresh_file = temp.path().join("junk/fresh.bin");
    std::fs::write(&fresh_file, vec![0xEF_u8; 8192]).expect("write fresh");

    update(&view, cx, |app, cx| {
        app.load_snapshot_now(snap_path.clone(), true, cx)
            .expect("load");
    });
    let junk_crumbs = read(&view, cx, |app| {
        app.crumbs_for_path(&temp.path().join("junk"))
    })
    .expect("junk crumbs");
    update(&view, cx, |app, cx| {
        app.selected = Some(junk_crumbs);
        app.rescan_selected_directory(cx);
    });
    finish_scan(&view, cx);
    draw(cx);

    assert_eq!(
        read(&view, cx, |app| app.root_path.clone()),
        temp.path().join("junk")
    );
    assert!(!read(&view, cx, Disktree::is_cached_snapshot));
    assert!(
        !read(&view, cx, Disktree::agent_state)
            .tree
            .expect("live tree")
            .cached
    );
    assert!(cx.debug_bounds("cached-snapshot-indicator").is_none());
    assert!(
        read(&view, cx, |app| app.crumbs_for_path(&fresh_file)).is_some(),
        "live directory rescan must pick up newly added file"
    );
}

#[gpui_kit::test]
fn settings_scan_cache_defaults_on_and_clears_cached_snapshots(
    cx: &TestAppContext,
) {
    use disktree_core::path_style::PathStyle;
    use disktree_core::snapshot::{
        SnapshotCache, SnapshotMeta, SnapshotOptions, save_snapshot,
    };

    cx.update(init);
    let temp = fixture();
    let cfg_dir = tempfile::tempdir().expect("tempdir");
    let setting_path = cfg_dir.path().join("scan-cache");
    let cache_dir = cfg_dir.path().join("snapshots");

    // Seed one cached snapshot in the temporary cache folder.
    let (tree, options) = {
        let opts = ScanOptions::default();
        let tree =
            disktree_core::scan::scan(temp.path(), opts.clone()).expect("scan");
        (tree, opts)
    };
    let cache = SnapshotCache::new(cache_dir.clone());
    let snap_path = cache.path_for(temp.path(), PathStyle::Native);
    save_snapshot(
        &tree,
        &SnapshotMeta {
            root: temp.path().to_path_buf(),
            path_style: PathStyle::Native,
            options: SnapshotOptions::from(&options),
            scanned_at: crate::state::now_seconds(),
            scan_elapsed_ms: Some(5),
            unreadable: 0,
        },
        &snap_path,
        None,
    )
    .expect("seed cache");

    let handle = cx
        .update(|cx| {
            crate::settings::open_window(crate::settings::Pane::General, cx)
        })
        .expect("settings window");
    let mut win = VisualTestContext::from_window(handle.into(), cx);
    let view = handle.entity(&win).expect("settings entity");

    win.update(|_, cx| {
        view.update(cx, |this, cx| {
            this.snapshot_settings_path = Some(setting_path.clone());
            this.snapshots_dir = Some(cache_dir.clone());
            this.refresh_snapshot_cache();
            cx.notify();
        });
    });
    draw(&mut win);

    let (enabled, count) = win.read(|cx| {
        let this = view.read(cx);
        (this.cache_snapshots, this.cache_summary.0)
    });
    assert!(enabled, "scan cache must be on by default");
    assert_eq!(count, 1);
    assert!(win.debug_bounds("snapshot-cache-toggle").is_some());
    assert!(win.debug_bounds("clear-snapshot-cache").is_some());

    // Opt out -> persists "off"; opt back in -> persists "on".
    win.update(|_, cx| {
        view.update(cx, |this, cx| this.set_cache_snapshots(false, cx));
    });
    assert!(!crate::snapshot_store::load(&setting_path).expect("load off"));
    win.update(|_, cx| {
        view.update(cx, |this, cx| this.set_cache_snapshots(true, cx));
    });
    assert!(crate::snapshot_store::load(&setting_path).expect("load on"));

    // Clear cached snapshots control removes the `.pwrdisk` file.
    win.update(|_, cx| {
        view.update(cx, crate::settings::SettingsWindow::clear_snapshot_cache);
    });
    assert_eq!(cache.summary(), (0, 0));
    assert!(!snap_path.exists());
}

#[gpui_kit::test]
fn mcp_agent_scan_bypasses_cached_snapshot_and_keeps_requested_options(
    cx: &mut TestAppContext,
) {
    use disktree_core::path_style::PathStyle;
    use disktree_core::snapshot::{
        SnapshotCache, SnapshotMeta, SnapshotOptions, save_snapshot,
    };
    use disktree_link::{Request, Response, ScanOptionsRequest};

    cx.update(init);
    let root_a = fixture();
    let root_b = fixture();
    let cache_dir = tempfile::tempdir().expect("cache tempdir");

    // Seed a cached snapshot for root_b measured with apparent_size = false.
    let cached_opts = ScanOptions::default();
    let cached_tree =
        disktree_core::scan::scan(root_b.path(), cached_opts.clone())
            .expect("seed scan");
    let cache = SnapshotCache::new(cache_dir.path().to_path_buf());
    let snap_path = cache.path_for(root_b.path(), PathStyle::Native);
    save_snapshot(
        &cached_tree,
        &SnapshotMeta {
            root: root_b.path().to_path_buf(),
            path_style: PathStyle::Native,
            options: SnapshotOptions::from(&cached_opts),
            scanned_at: crate::state::now_seconds() - 300,
            scan_elapsed_ms: Some(10),
            unreadable: 0,
        },
        &snap_path,
        None,
    )
    .expect("seed cache");

    let (view, cx) = view_over(root_a.path(), cx);
    update(&view, cx, |app, _| {
        app.cache_snapshots = true;
        app.snapshots_dir = Some(cache_dir.path().to_path_buf());
    });

    // Explicit MCP pwrdisk_scan for root_b with apparent_size = true must run a
    // live scan and preserve the requested options rather than loading cache.
    let response = update(&view, cx, |app, cx| {
        app.answer_agent(
            &Request::Scan {
                root: root_b.path().to_path_buf(),
                options: ScanOptionsRequest {
                    apparent_size: Some(true),
                    include_hidden: Some(false),
                    ..Default::default()
                },
            },
            cx,
        )
    });
    assert!(
        matches!(response, Response::State(ref state) if state.scanning),
        "MCP pwrdisk_scan must start a live scan even when a cache exists: \
         {response:?}"
    );
    assert!(!read(&view, cx, Disktree::is_cached_snapshot));
    assert!(read(&view, cx, |app| app.options.apparent_size));
    assert!(!read(&view, cx, |app| app.options.include_hidden));
}

#[gpui_kit::test]
fn cached_rehydration_checks_scan_options_and_preserves_threads_and_spill(
    cx: &mut TestAppContext,
) {
    use disktree_core::index::{SpillBudget, SpillPolicy};
    use disktree_core::path_style::PathStyle;
    use disktree_core::scan_threads::ScanThreads;
    use disktree_core::snapshot::{
        SnapshotCache, SnapshotMeta, SnapshotOptions, save_snapshot,
    };

    cx.update(init);
    let root_a = fixture();
    let root_b = fixture();
    let cache_dir = tempfile::tempdir().expect("cache tempdir");

    let cached_opts = ScanOptions::default();
    let cached_tree =
        disktree_core::scan::scan(root_b.path(), cached_opts.clone())
            .expect("seed scan");
    let cache = SnapshotCache::new(cache_dir.path().to_path_buf());
    let snap_path = cache.path_for(root_b.path(), PathStyle::Native);
    save_snapshot(
        &cached_tree,
        &SnapshotMeta {
            root: root_b.path().to_path_buf(),
            path_style: PathStyle::Native,
            options: SnapshotOptions::from(&cached_opts),
            scanned_at: crate::state::now_seconds() - 600,
            scan_elapsed_ms: Some(12),
            unreadable: 0,
        },
        &snap_path,
        None,
    )
    .expect("seed cache");

    let custom_threads = ScanThreads {
        max_threads: 2,
        adaptive: true,
        ..ScanThreads::default()
    };
    let custom_spill = SpillPolicy::Bounded(SpillBudget {
        max_write_bytes: 64 * 1024 * 1024,
        ..SpillBudget::default()
    });

    let (view, cx) = view_over(root_a.path(), cx);
    update(&view, cx, |app, _| {
        app.cache_snapshots = true;
        app.snapshots_dir = Some(cache_dir.path().to_path_buf());
        app.options.apparent_size = true;
        app.options.threads = custom_threads;
        app.options.spill = custom_spill.clone();
    });

    // Active options differ (apparent_size = true vs cached false): must skip
    // cache rehydration rather than serving mismatched data or flipping options.
    let rehydrated = update(&view, cx, |app, cx| {
        app.try_rehydrate_cached(root_b.path(), cx)
    });
    assert!(
        !rehydrated,
        "cached snapshot with mismatched ScanOptions must not be rehydrated"
    );
    assert!(read(&view, cx, |app| app.options.apparent_size));

    // Explicit snapshot open adopts measurement options from the snapshot while
    // preserving runtime-only threads and spill policy.
    update(&view, cx, |app, cx| {
        app.load_snapshot_now(snap_path.clone(), false, cx)
            .expect("explicit open");
    });
    assert!(!read(&view, cx, |app| app.options.apparent_size));
    assert_eq!(
        read(&view, cx, |app| (
            app.options.threads.max_threads,
            app.options.threads.adaptive,
        )),
        (custom_threads.max_threads, custom_threads.adaptive)
    );
    assert_eq!(
        read(&view, cx, |app| app.options.spill.clone()),
        custom_spill
    );
}

#[gpui_kit::test]
fn snapshot_load_refuses_during_active_removal_and_resets_per_tree_state(
    cx: &mut TestAppContext,
) {
    use disktree_core::path_style::PathStyle;
    use disktree_core::snapshot::{
        SnapshotMeta, SnapshotOptions, load_snapshot, save_snapshot,
    };

    cx.update(init);
    let root_a = fixture();
    let root_b = fixture();
    let snap_dir = tempfile::tempdir().expect("tempdir");
    let snap_path = snap_dir.path().join("other.pwrdisk");

    let opts = ScanOptions::default();
    let tree_b =
        disktree_core::scan::scan(root_b.path(), opts.clone()).expect("scan b");
    save_snapshot(
        &tree_b,
        &SnapshotMeta {
            root: root_b.path().to_path_buf(),
            path_style: PathStyle::Native,
            options: SnapshotOptions::from(&opts),
            scanned_at: crate::state::now_seconds() - 120,
            scan_elapsed_ms: Some(8),
            unreadable: 0,
        },
        &snap_path,
        None,
    )
    .expect("save b");

    let (view, cx) = view_over(root_a.path(), cx);

    // Simulate an active removal on Screen::Running: installing a loaded
    // snapshot must refuse without touching root_path, screen, or tree.
    let loaded_b = load_snapshot(&snap_path).expect("load b");
    let installed_during_removal = update(&view, cx, |app, cx| {
        app.screen = Screen::Running;
        app.install_loaded_snapshot(loaded_b, snap_path.clone(), false, cx)
    });
    assert!(
        !installed_during_removal,
        "snapshot install must refuse while a removal is running"
    );
    assert_eq!(read(&view, cx, |app| app.screen), Screen::Running);
    assert_eq!(
        read(&view, cx, |app| app.root_path.clone()),
        root_a.path().to_path_buf()
    );
    let load_now_err = update(&view, cx, |app, cx| {
        app.load_snapshot_now(snap_path.clone(), false, cx)
    });
    assert!(
        load_now_err.is_err(),
        "load_snapshot_now must also refuse while a removal is running"
    );

    // Once idle, loading the snapshot resets all per-tree UI state cleanly.
    // Seed a stale `checkout = Some((root_b, true))` (root_b is not a git repo)
    // to prove `install_loaded_snapshot` clears the cached checkout state.
    update(&view, cx, |app, cx| {
        app.screen = Screen::Explore;
        app.file_page = 3;
        app.checkout = Some((root_b.path().to_path_buf(), true));
        app.accessible_progress =
            Some((std::time::Instant::now(), "stale".to_owned()));
        app.space_baseline = app.space;
        app.load_snapshot_now(snap_path.clone(), false, cx)
            .expect("load when idle");
    });
    assert_eq!(
        read(&view, cx, |app| app.root_path.clone()),
        root_b.path().to_path_buf()
    );
    assert_eq!(read(&view, cx, |app| app.file_page), 0);
    assert!(
        !read(&view, cx, |app| app.known_checkout(root_b.path())),
        "stale cached checkout state must be cleared on snapshot load"
    );
    assert!(read(&view, cx, |app| app.accessible_progress.is_none()));
    assert!(read(&view, cx, |app| app.space_baseline.is_none()));
}

#[gpui_kit::test]
fn open_snapshot_async_ignores_stale_completion_after_root_change_or_newer_open(
    cx: &mut TestAppContext,
) {
    use disktree_core::path_style::PathStyle;
    use disktree_core::snapshot::{
        SnapshotMeta, SnapshotOptions, save_snapshot,
    };

    cx.update(init);
    let root_a = fixture();
    let root_b = fixture();
    let root_c = fixture();
    let snap_dir = tempfile::tempdir().expect("tempdir");
    let snap_b = snap_dir.path().join("b.pwrdisk");
    let snap_c = snap_dir.path().join("c.pwrdisk");
    let missing_snap = snap_dir.path().join("does-not-exist.pwrdisk");

    let opts = ScanOptions::default();
    for (root, path) in [(root_b.path(), &snap_b), (root_c.path(), &snap_c)] {
        let tree = disktree_core::scan::scan(root, opts.clone()).expect("scan");
        save_snapshot(
            &tree,
            &SnapshotMeta {
                root: root.to_path_buf(),
                path_style: PathStyle::Native,
                options: SnapshotOptions::from(&opts),
                scanned_at: crate::state::now_seconds() - 60,
                scan_elapsed_ms: Some(5),
                unreadable: 0,
            },
            path,
            None,
        )
        .expect("save");
    }

    let (view, cx) = view_over(root_a.path(), cx);

    // 1. Start an async open of `snap_b`, then immediately switch roots to
    //    `root_c` before background tasks complete. The stale async open must
    //    NOT clobber `root_c`.
    update(&view, cx, |app, cx| {
        app.open_snapshot_async(snap_b.clone(), false, cx);
        app.set_root_live(root_c.path().to_path_buf(), cx);
    });
    cx.run_until_parked();
    finish_scan(&view, cx);

    assert_eq!(
        read(&view, cx, |app| app.root_path.clone()),
        root_c.path().to_path_buf(),
        "stale open_snapshot_async must not clobber a newer root switch"
    );
    assert!(
        !read(&view, cx, Disktree::is_cached_snapshot),
        "live scan of root_c must stay live, not overwritten by stale snap_b"
    );

    // 2. Start an async open of a missing/broken file, then immediately start
    //    a newer open of `snap_b`. The stale error must not flash after `snap_b`
    //    succeeds, and `snap_b` must remain installed.
    update(&view, cx, |app, cx| {
        app.clear_notice(cx);
        app.open_snapshot_async(missing_snap.clone(), false, cx);
        app.open_snapshot_async(snap_b.clone(), false, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        read(&view, cx, |app| app.root_path.clone()),
        root_b.path().to_path_buf(),
        "newer open_snapshot_async must win over an earlier one"
    );
    assert!(
        read(&view, cx, |app| app.notice().is_none()),
        "stale failed open_snapshot_async must not surface an error banner"
    );
}

#[gpui_kit::test]
fn stateful_snapshot_ui_and_mcp_lifecycle_model(cx: &mut TestAppContext) {
    use disktree_core::path_style::PathStyle;
    use disktree_core::snapshot::{
        CachePolicy, SnapshotCache, SnapshotMeta, SnapshotOptions,
    };

    cx.update(init);
    let root_a = fixture();
    let root_b = fixture();
    let cache_dir = tempfile::tempdir().expect("tempdir");

    // Seed cache for `root_b` using a trailing-slash path spelling.
    let opts = options();
    let tree_b =
        disktree_core::scan::scan(root_b.path(), opts.clone()).expect("scan b");
    let cache = SnapshotCache::new(cache_dir.path().to_path_buf());
    let mut root_b_slash = root_b.path().as_os_str().to_os_string();
    root_b_slash.push(std::path::MAIN_SEPARATOR_STR);
    let root_b_slash = PathBuf::from(root_b_slash);
    let meta_b = SnapshotMeta {
        root: root_b_slash,
        path_style: PathStyle::Native,
        options: SnapshotOptions::from(&opts),
        scanned_at: crate::state::now_seconds() - 180,
        scan_elapsed_ms: Some(12),
        unreadable: 0,
    };
    let policy = CachePolicy {
        budget: disktree_core::tree::SpillBudget {
            min_free_bytes: 0,
            min_free_percent: 0,
            max_free_divisor: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    cache
        .save_for_root(&tree_b, &meta_b, &policy, crate::state::now_seconds())
        .expect("seed cache with trailing slash");

    let (view, cx) = view_over(root_a.path(), cx);
    update(&view, cx, |app, _| {
        app.snapshots_dir = Some(cache_dir.path().to_path_buf());
        app.cache_snapshots = true;
    });

    // 1. Switch to `root_b` (without trailing slash) -> must rehydrate cached
    //    snapshot despite trailing-slash difference!
    update(&view, cx, |app, cx| {
        app.set_root(root_b.path().to_path_buf(), cx);
    });
    assert!(
        read(&view, cx, Disktree::is_cached_snapshot),
        "set_root without trailing slash must rehydrate cache saved with trailing slash"
    );

    // 2. Toggle Size -> Files -> Size on the mmap-loaded cached snapshot:
    //    must reorder cleanly in place while staying in cached snapshot mode.
    update(&view, cx, |app, cx| app.set_mode(1, cx));
    assert_eq!(
        read(&view, cx, |app| app.options.metric),
        disktree_core::tree::Metric::Files
    );
    assert!(read(&view, cx, Disktree::is_cached_snapshot));
    update(&view, cx, |app, cx| app.set_mode(0, cx));
    assert_eq!(
        read(&view, cx, |app| app.options.metric),
        disktree_core::tree::Metric::Bytes
    );
    assert!(read(&view, cx, Disktree::is_cached_snapshot));

    // 3. Invalidating the cached snapshot (as removal does) must delete the
    //    entry even when originally saved with a trailing slash.
    update(&view, cx, |app, _| app.invalidate_cached_snapshot());
    assert_eq!(
        cache.summary().0,
        0,
        "invalidate_cached_snapshot must remove cache entry across path spellings"
    );

    // 4. Switching to Sizes::Allocated (flipping apparent_size) from a cached
    //    snapshot forces a live rescan and clears cached provenance.
    cache
        .save_for_root(&tree_b, &meta_b, &policy, crate::state::now_seconds())
        .expect("re-seed cache");
    update(&view, cx, |app, cx| {
        app.set_root(root_b.path().to_path_buf(), cx);
    });
    assert!(read(&view, cx, Disktree::is_cached_snapshot));
    update(&view, cx, |app, cx| {
        app.set_sizes(crate::toolbar::Sizes::Allocated, cx);
    });
    finish_scan(&view, cx);
    assert!(
        !read(&view, cx, Disktree::is_cached_snapshot),
        "switching to Sizes::Allocated must rescan live and clear snapshot_origin"
    );
}

#[gpui_kit::test]
fn the_empty_part_of_the_trail_opens_a_path_field(cx: &mut TestAppContext) {
    use crate::ui::chrome;

    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    draw(cx);

    let space = cx
        .debug_bounds("path-space")
        .expect("room beside the trail");
    cx.simulate_click(space.center(), gpui_kit::Modifiers::none());
    draw(cx);
    assert!(read(&view, cx, |app| app.path_open));
    assert!(
        cx.debug_bounds("path-field").is_some(),
        "the field is drawn"
    );
    let strip = cx.debug_bounds("title-strip").expect("title strip");
    assert_eq!(
        strip.size.height,
        chrome::STRIP + px(1.),
        "opening the path field must not grow the title strip"
    );
    // It starts on the path on screen, to copy or to type over.
    let shown = view.read_with(cx, |app, cx| {
        app.path_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
    });
    assert_eq!(shown, Some(temp.path().display().to_string()));

    // What is typed there is text: `c` must not open the review screen,
    // nor `?` the key list.
    update(&view, cx, Disktree::toggle_mark_selected);
    press(cx, "c");
    press(cx, "?");
    read(&view, cx, |app| {
        assert_eq!(app.screen, Screen::Explore);
        assert!(!app.show_help);
        assert!(app.path_open);
    });

    // Escape puts the trail back and returns focus to the treemap.
    press(cx, "escape");
    draw(cx);
    assert!(!read(&view, cx, |app| app.path_open));
    assert!(cx.debug_bounds("path-space").is_some());
    assert!(
        cx.update(|window, cx| view.read(cx).focus.is_focused(window)),
        "Escape restores focus to the treemap"
    );

    // Both ctrl-l and cmd-l open the field, and Escape returns focus to the
    // file list when that view is active.
    press(cx, "ctrl-l");
    assert!(read(&view, cx, |app| app.path_open));
    press(cx, "escape");
    assert!(!read(&view, cx, |app| app.path_open));

    update(&view, cx, |app, cx| app.show_file_list(true, cx));
    draw(cx);
    press(cx, "cmd-l");
    assert!(read(&view, cx, |app| app.path_open));
    press(cx, "escape");
    draw(cx);
    assert!(!read(&view, cx, |app| app.path_open));
    assert!(
        cx.update(|window, cx| view.read(cx).file_focus.is_focused(window)),
        "Escape restores focus to the file list when active"
    );
}

#[gpui_kit::test]
fn path_field_respects_modals_menus_filter_and_explicit_scan(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let root = dunce::canonicalize(temp.path()).expect("root");
    let (view, cx) = view_over(&root, cx);
    // Focus/blur notifications in GPUI TestWindow only dispatch while active.
    cx.update(|window, _| window.activate_window());
    draw(cx);

    // Not under Help.
    press(cx, "?");
    assert!(read(&view, cx, |app| app.show_help));
    press(cx, "ctrl-l");
    press(cx, "cmd-l");
    assert!(!read(&view, cx, |app| app.path_open));
    press(cx, "escape");
    assert!(!read(&view, cx, |app| app.show_help));

    // Not under the filter input.
    press(cx, "/");
    assert!(read(&view, cx, |app| app.find_open));
    press(cx, "ctrl-l");
    press(cx, "cmd-l");
    assert!(!read(&view, cx, |app| app.path_open));
    press(cx, "escape");
    assert!(!read(&view, cx, |app| app.find_open));

    // Not under the source chooser modal.
    update(&view, cx, Disktree::open_volumes);
    draw(cx);
    assert!(read(&view, cx, |app| app.volumes_open));
    press(cx, "ctrl-l");
    press(cx, "cmd-l");
    assert!(!read(&view, cx, |app| app.path_open));
    update(&view, cx, Disktree::close_volumes);
    draw(cx);

    // Not under an open menu (sizes, power, crumb, app menu, legend menu).
    update(&view, cx, Disktree::toggle_sizes_menu);
    press(cx, "ctrl-l");
    assert!(!read(&view, cx, |app| app.path_open));
    update(&view, cx, |app, cx| {
        app.sizes_menu = None;
        app.legend_menu_open = true;
        cx.notify();
    });
    press(cx, "cmd-l");
    assert!(!read(&view, cx, |app| app.path_open));
    update(&view, cx, |app, cx| {
        app.legend_menu_open = false;
        cx.notify();
    });

    // Submitting an invalid path via Enter leaves the field open with a
    // warning toast so the path can be fixed in place.
    press(cx, "ctrl-l");
    draw(cx);
    assert!(read(&view, cx, |app| app.path_open));
    let input = read(&view, cx, |app| app.path_input.clone()).expect("input");
    cx.update(|window, cx| {
        input.update(cx, |state, cx| {
            state.set_value(
                root.join("does-not-exist").display().to_string(),
                window,
                cx,
            );
        });
    });
    press(cx, "enter");
    draw(cx);
    read(&view, cx, |app| {
        assert!(app.path_open, "invalid path leaves the field open to fix");
        assert_eq!(
            app.notice().map(|(_, status)| status),
            Some(gpui_omarchy::Status::Warning),
            "invalid path raises a warning notice"
        );
    });
    press(cx, "escape");
    assert!(!read(&view, cx, |app| app.path_open));

    // Before a root is chosen (explicit-scan invariant): no path gutter, no
    // Cmd+L / Ctrl+L, and go_to_path refuses without starting a scan.
    update(&view, cx, |app, cx| {
        app.awaiting_root = true;
        cx.notify();
    });
    draw(cx);
    assert!(
        cx.debug_bounds("path-space").is_none(),
        "no path gutter while awaiting a root"
    );
    press(cx, "ctrl-l");
    press(cx, "cmd-l");
    assert!(!read(&view, cx, |app| app.path_open));
    let typed = root.display().to_string();
    assert!(!update(&view, cx, |app, cx| app.go_to_path(&typed, cx)));
    assert!(read(&view, cx, |app| app.scan.is_none()));
}

#[gpui_kit::test]
fn a_typed_path_goes_there_or_says_why_not(test_cx: &mut TestAppContext) {
    test_cx.update(init);
    let temp = fixture();
    // Canonical, as a root from the command line is.
    let root = dunce::canonicalize(temp.path()).expect("root");
    {
        let (view, cx) = view_over(&root, test_cx);
        draw(cx);

        // Inside the tree: a step within it, and no new scan.
        let deeper = root.join("junk").join("deeper");
        let quoted = format!("  \"{}\"  ", deeper.display());
        assert!(update(&view, cx, |app, cx| app.go_to_path(&quoted, cx)));
        read(&view, cx, |app| {
            assert_eq!(app.current_path(), deeper);
            assert_eq!(app.root_path, root);
            assert!(app.scan.is_none(), "nothing was scanned again");
        });

        // A file names the directory it is in.
        let file = root.join("keep").join("notes.txt");
        let typed = file.display().to_string();
        assert!(update(&view, cx, |app, cx| app.go_to_path(&typed, cx)));
        assert_eq!(read(&view, cx, Disktree::current_path), root.join("keep"));

        // `~` and `~/...` expand against the local home directory.
        update(&view, cx, |app, _| app.home = Some(root.clone()));
        assert!(update(&view, cx, |app, cx| app.go_to_path("~/junk", cx)));
        read(&view, cx, |app| {
            assert_eq!(app.current_path(), root.join("junk"));
            assert!(app.scan.is_none(), "tilde inside tree does not rescan");
        });
        assert!(update(&view, cx, |app, cx| app.go_to_path("~", cx)));
        assert_eq!(read(&view, cx, Disktree::current_path), root);

        // Nowhere, empty, and a relative path: said in a warning, not done.
        for typed in [
            root.join("no-such").display().to_string(),
            "junk".into(),
            "   ".into(),
        ] {
            assert!(!update(&view, cx, |app, cx| app.go_to_path(&typed, cx)));
            read(&view, cx, |app| {
                assert_eq!(
                    app.notice().map(|(_, status)| status),
                    Some(gpui_omarchy::Status::Warning),
                    "{typed} is explained"
                );
                assert_eq!(app.current_path(), root);
            });
        }

        // Outside the scanned root: that directory becomes the root.
        let other = tempfile::TempDir::new().expect("tempdir");
        let elsewhere = dunce::canonicalize(other.path()).expect("elsewhere");
        let typed = elsewhere.display().to_string();
        assert!(update(&view, cx, |app, cx| app.go_to_path(&typed, cx)));
        assert_eq!(read(&view, cx, |app| app.root_path.clone()), elsewhere);
        finish_scan(&view, cx);
    }

    // Above the scanned root: widens the scan upward, reusing what was read.
    let child_root = root.join("junk");
    let (child_view, child_cx) = view_over(&child_root, test_cx);
    draw(child_cx);
    let above_typed = root.display().to_string();
    assert!(update(&child_view, child_cx, |app, cx| {
        app.go_to_path(&above_typed, cx)
    }));
    read(&child_view, child_cx, |app| {
        assert!(app.scan.is_some(), "widening starts a scan");
        assert_eq!(app.scan_root, root);
    });
    finish_scan(&child_view, child_cx);
    assert_eq!(
        read(&child_view, child_cx, |app| app.root_path.clone()),
        root
    );
}

#[gpui_kit::test]
fn a_typed_remote_path_is_read_from_the_tree(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx, root) = remote_view_over(temp.path(), cx);
    update(&view, cx, |app, _| app.remote = Some("dev".into()));
    draw(cx);

    // A file the tree holds names its directory, with no disk asked: on
    // Windows the path is not even one this machine could read.
    let notes = PathStyle::Posix.join(&root, "keep/notes.txt");
    let typed = notes.display().to_string();
    assert!(update(&view, cx, |app, cx| app.go_to_path(&typed, cx)));
    read(&view, cx, |app| {
        assert_eq!(app.current_path(), PathStyle::Posix.join(&root, "keep"));
        assert!(app.scan.is_none(), "nothing was scanned again");
    });

    // Trailing and repeated slashes on a remote directory navigate within the tree.
    let trailing =
        format!("{}/", PathStyle::Posix.join(&root, "junk").display());
    assert!(update(&view, cx, |app, cx| app.go_to_path(&trailing, cx)));
    read(&view, cx, |app| {
        assert_eq!(app.current_path(), PathStyle::Posix.join(&root, "junk"));
        assert!(app.scan.is_none(), "nothing was scanned again");
    });
    let repeated = format!(
        "/{}//keep//notes.txt",
        root.display().to_string().trim_end_matches('/')
    );
    assert!(update(&view, cx, |app, cx| app.go_to_path(&repeated, cx)));
    read(&view, cx, |app| {
        assert_eq!(app.current_path(), PathStyle::Posix.join(&root, "keep"));
        assert!(
            app.scan.is_none(),
            "repeated slashes stay within remote tree"
        );
    });

    // POSIX is what a full path is on the host, whatever this client is.
    for bad in ["keep", "~/keep", r"C:\Users", ""] {
        assert!(!update(&view, cx, |app, cx| app.go_to_path(bad, cx)));
        assert_eq!(
            read(&view, cx, |app| app.notice().map(|(_, status)| status)),
            Some(gpui_omarchy::Status::Warning),
            "{bad} refused on remote"
        );
    }
}

#[gpui_kit::test]
fn path_input_enter_success_blur_menu_actions_and_snapshot_paths(
    cx: &mut TestAppContext,
) {
    cx.update(init);
    let temp = fixture();
    let root = dunce::canonicalize(temp.path()).expect("root");
    let (view, cx) = view_over(&root, cx);
    // Focus/blur notifications in GPUI TestWindow only dispatch while active.
    cx.update(|window, _| window.activate_window());
    draw(cx);

    // 1. Submitting a valid path via Enter in path_input navigates, closes
    //    the path bar, and restores treemap focus.
    press(cx, "ctrl-l");
    draw(cx);
    assert!(read(&view, cx, |app| app.path_open));
    let input = read(&view, cx, |app| app.path_input.clone()).expect("input");
    let deeper = root.join("junk").join("deeper");
    cx.update(|window, cx| {
        input.update(cx, |state, cx| {
            state.set_value(deeper.display().to_string(), window, cx);
        });
    });
    press(cx, "enter");
    draw(cx);
    read(&view, cx, |app| {
        assert!(!app.path_open, "Enter on a valid path closes the path bar");
        assert_eq!(app.current_path(), deeper);
        assert!(app.scan.is_none(), "in-tree submit does not rescan");
    });
    assert!(
        cx.update(|window, cx| view.read(cx).focus.is_focused(window)),
        "Enter success restores treemap focus"
    );

    // 2. Same Enter-success flow in File List mode restores file_focus.
    update(&view, cx, |app, cx| app.show_file_list(true, cx));
    draw(cx);
    press(cx, "ctrl-l");
    draw(cx);
    let keep = root.join("keep");
    cx.update(|window, cx| {
        input.update(cx, |state, cx| {
            state.set_value(keep.display().to_string(), window, cx);
        });
    });
    press(cx, "enter");
    draw(cx);
    read(&view, cx, |app| {
        assert!(!app.path_open);
        assert_eq!(app.current_path(), keep);
    });
    assert!(
        cx.update(|window, cx| view.read(cx).file_focus.is_focused(window)),
        "Enter success restores file_focus when File List is active"
    );
    update(&view, cx, |app, cx| app.show_file_list(false, cx));
    draw(cx);

    // 3. Blurring path_input (clicking or moving focus away) closes the bar
    //    and puts the trail back.
    press(cx, "ctrl-l");
    draw(cx);
    assert!(read(&view, cx, |app| app.path_open));
    let root_focus = read(&view, cx, |app| app.focus.clone());
    cx.update(|window, cx| window.focus(&root_focus, cx));
    draw(cx);
    draw(cx);
    assert!(
        !read(&view, cx, |app| app.path_open),
        "blur closes the path bar"
    );
    assert!(cx.debug_bounds("path-space").is_some());

    // 4. Global navigation/menu actions (GoBack, Rescan) close a stale open
    //    path bar and return focus to the screen.
    press(cx, "ctrl-l");
    draw(cx);
    assert!(read(&view, cx, |app| app.path_open));
    update(&view, cx, Disktree::go_back);
    draw(cx);
    read(&view, cx, |app| {
        assert!(!app.path_open, "GoBack closes stale open path bar");
        assert_eq!(app.current_path(), deeper);
    });

    press(cx, "ctrl-l");
    draw(cx);
    assert!(read(&view, cx, |app| app.path_open));
    update(&view, cx, Disktree::start_scan);
    draw(cx);
    assert!(
        !read(&view, cx, |app| app.path_open),
        "Rescan closes stale open path bar"
    );
    finish_scan(&view, cx);

    // 5. Opened snapshots can navigate via go_to_path even when their paths
    //    no longer exist on local disk, and installing a snapshot closes
    //    an open path bar.
    let snap_dir = tempfile::TempDir::new().expect("snap_dir");
    let gone = tempfile::TempDir::new().expect("gone");
    std::fs::create_dir_all(gone.path().join("archived")).expect("archived");
    std::fs::write(gone.path().join("archived").join("old.bin"), [1u8; 64])
        .expect("old.bin");
    let gone_root = dunce::canonicalize(gone.path()).expect("gone_root");
    let snap_tree = scan(&gone_root, options()).expect("scan gone");
    let snap_file = snap_dir.path().join("gone.pwrdisk");
    let meta = disktree_core::snapshot::SnapshotMeta {
        root: gone_root.clone(),
        path_style: PathStyle::Native,
        options: disktree_core::snapshot::SnapshotOptions::from(&options()),
        scanned_at: crate::state::now_seconds(),
        scan_elapsed_ms: Some(10),
        unreadable: 0,
    };
    disktree_core::snapshot::save_snapshot(&snap_tree, &meta, &snap_file, None)
        .expect("save snapshot");
    drop(gone);
    assert!(
        !gone_root.exists(),
        "snapshot source removed from local disk"
    );

    press(cx, "ctrl-l");
    draw(cx);
    assert!(read(&view, cx, |app| app.path_open));
    let loaded =
        disktree_core::snapshot::load_snapshot(&snap_file).expect("load");
    assert!(update(&view, cx, |app, cx| {
        app.install_loaded_snapshot(loaded, snap_file.clone(), false, cx)
    }));
    draw(cx);
    assert!(
        !read(&view, cx, |app| app.path_open),
        "install_loaded_snapshot closes stale open path bar"
    );

    let archived = gone_root.join("archived");
    let archived_file = archived.join("old.bin");
    assert!(update(&view, cx, |app, cx| {
        app.go_to_path(&archived_file.display().to_string(), cx)
    }));
    read(&view, cx, |app| {
        assert_eq!(app.current_path(), archived);
        assert!(app.scan.is_none(), "snapshot navigation does not rescan");
    });
    assert!(update(&view, cx, |app, cx| {
        app.go_to_path(&gone_root.display().to_string(), cx)
    }));
    assert_eq!(read(&view, cx, Disktree::current_path), gone_root);
}

#[gpui_kit::test]
fn path_bar_overlay_and_navigation_exclusivity_model(cx: &mut TestAppContext) {
    type AppAction = fn(&mut Disktree, &mut gpui_kit::Context<'_, Disktree>);

    cx.update(init);
    let dir = fixture();
    let root = dunce::canonicalize(dir.path()).expect("root");
    let (view, cx) = view_over(&root, cx);
    cx.update(|window, _| window.activate_window());
    draw(cx);

    let assert_path_invariants =
        |view: &Entity<Disktree>, cx: &mut VisualTestContext, step: &str| {
            read(view, cx, |app| {
                if app.path_open {
                    assert!(
                        app.can_start_over(),
                        "{step}: path_open requires can_start_over"
                    );
                    assert!(
                        !app.awaiting_root,
                        "{step}: path_open requires !awaiting_root"
                    );
                    assert!(
                        !app.app_menu_open,
                        "{step}: path_open cannot coexist with app_menu_open"
                    );
                    assert!(
                        !app.find_open,
                        "{step}: path_open cannot coexist with find_open"
                    );
                    assert!(
                        app.crumb_menu.is_none(),
                        "{step}: path_open cannot coexist with crumb_menu"
                    );
                    assert!(
                        app.power_menu.is_none(),
                        "{step}: path_open cannot coexist with power_menu"
                    );
                    assert!(
                        app.sizes_menu.is_none(),
                        "{step}: path_open cannot coexist with sizes_menu"
                    );
                    assert!(
                        app.more_menu.is_none(),
                        "{step}: path_open cannot coexist with more_menu"
                    );
                    assert!(
                        app.mark_menu.is_none(),
                        "{step}: path_open cannot coexist with mark_menu"
                    );
                    assert!(
                        !app.legend_menu_open,
                        "{step}: path_open cannot coexist with legend_menu_open"
                    );
                    assert!(
                        !app.export_menu_open,
                        "{step}: path_open cannot coexist with export_menu_open"
                    );
                }
            });
        };

    // 1. Export menu open blocks Cmd+L / Ctrl+L.
    update(&view, cx, |app, cx| {
        app.export_menu_open = true;
        cx.notify();
    });
    draw(cx);
    press(cx, "ctrl-l");
    draw(cx);
    assert!(
        !read(&view, cx, |app| app.path_open),
        "Cmd+L / Ctrl+L must not open path bar while export menu is open"
    );
    assert_path_invariants(&view, cx, "after export_menu_open + ctrl-l");
    update(&view, cx, |app, cx| {
        app.export_menu_open = false;
        cx.notify();
    });

    // 2. App menu open blocks open_path_bar even if called directly.
    update(&view, cx, Disktree::toggle_app_menu);
    draw(cx);
    cx.update(|window, cx| {
        view.update(cx, |app, cx| app.open_path_bar(window, cx));
    });
    draw(cx);
    assert!(
        !read(&view, cx, |app| app.path_open),
        "open_path_bar must not open while app_menu_open is true"
    );
    assert_path_invariants(&view, cx, "after app_menu_open + open_path_bar");
    update(&view, cx, Disktree::toggle_app_menu);
    draw(cx);

    // 3. A pending focus_request(Root) must not immediately blur and close a
    // freshly opened path bar on the next render.
    cx.update(|window, cx| {
        view.update(cx, |app, cx| {
            app.focus_request = Some(crate::state::FocusTarget::Root);
            app.open_path_bar(window, cx);
        });
    });
    draw(cx);
    draw(cx);
    assert!(
        read(&view, cx, |app| app.path_open),
        "pending focus_request must not close freshly opened path bar"
    );
    assert_path_invariants(&view, cx, "after pending focus_request");

    // 4. Opening Help (or Volumes) while path_open is true must close path_open
    // and NOT capture path_input as overlay_return (which would focus an
    // unmounted input when the dialog closes).
    let path_input_handle =
        read(&view, cx, |app| app.path_input.clone().expect("path_input"));
    update(&view, cx, Disktree::open_help);
    draw(cx);
    assert!(!read(&view, cx, |app| app.path_open));
    assert_path_invariants(&view, cx, "after open_help");
    update(&view, cx, Disktree::close_help);
    draw(cx);
    cx.update(|window, cx| {
        let input_focus =
            gpui_kit::Focusable::focus_handle(path_input_handle.read(cx), cx);
        assert!(
            !input_focus.is_focused(window),
            "closing Help must not restore focus to unmounted path_input"
        );
        let root_focus = view.read(cx).focus.clone();
        assert!(
            root_focus.is_focused(window),
            "closing Help returns focus to main explore root"
        );
    });

    // 5. Toolbar menus and view switches close an open path bar.
    let menu_actions: [(&str, AppAction); 4] = [
        ("toggle_power_menu", Disktree::toggle_power_menu),
        ("toggle_sizes_menu", Disktree::toggle_sizes_menu),
        ("toggle_more_menu", Disktree::toggle_more_menu),
        ("show_file_list", |app, cx| app.show_file_list(true, cx)),
    ];
    for (label, action) in menu_actions {
        press(cx, "ctrl-l");
        draw(cx);
        assert!(read(&view, cx, |app| app.path_open), "{label}: open");
        update(&view, cx, action);
        assert_path_invariants(&view, cx, label);
        assert!(
            !read(&view, cx, |app| app.path_open),
            "{label} must close path_open"
        );
        draw(cx);
        // Reset menus / view back to clean treemap.
        update(&view, cx, |app, cx| {
            app.power_menu = None;
            app.sizes_menu = None;
            app.more_menu = None;
            app.show_file_list(false, cx);
        });
        draw(cx);
    }

    // 6. Direct navigation via descend / ascend closes a stale path bar.
    let sub_crumbs = read(&view, cx, |app| {
        app.crumbs_for_path(&root.join("junk"))
            .expect("junk crumbs")
    });
    press(cx, "ctrl-l");
    draw(cx);
    assert!(read(&view, cx, |app| app.path_open));
    update(&view, cx, |app, cx| {
        app.open_toward(&sub_crumbs, cx);
    });
    assert_path_invariants(&view, cx, "after open_toward/enter");
    assert!(
        !read(&view, cx, |app| app.path_open),
        "entering a directory must close path_open"
    );
    draw(cx);

    press(cx, "ctrl-l");
    draw(cx);
    assert!(read(&view, cx, |app| app.path_open));
    update(&view, cx, Disktree::ascend);
    assert_path_invariants(&view, cx, "after ascend");
    assert!(
        !read(&view, cx, |app| app.path_open),
        "ascending must close path_open"
    );
}

#[cfg(unix)]
#[gpui_kit::test]
fn snapshot_go_to_path_symlink_lexical_and_scaling_oracle(
    cx: &mut TestAppContext,
) {
    use disktree_core::tree::{Facts, Metric, NodeKind, Tree};

    cx.update(init);
    // Real filesystem oracle: snapshot recorded under a symlink spelling
    // (`link_root -> real_root`) while the directory still exists on disk AND
    // one previously-scanned subdirectory is later replaced by a regular file.
    let work = tempfile::TempDir::new().expect("work");
    let real_root = work.path().join("real_root");
    std::fs::create_dir_all(real_root.join("sub").join("deep")).expect("sub");
    std::fs::write(real_root.join("sub").join("deep").join("a.bin"), [1u8; 64])
        .expect("a.bin");
    std::fs::create_dir_all(real_root.join("was_dir")).expect("was_dir");
    std::fs::write(real_root.join("was_dir").join("b.bin"), [2u8; 32])
        .expect("b.bin");

    let link_root = work.path().join("link_root");
    std::os::unix::fs::symlink(&real_root, &link_root).expect("symlink");

    let snap_tree = scan(&real_root, options()).expect("scan real_root");
    let snap_file = work.path().join("symlink.pwrdisk");
    let meta = disktree_core::snapshot::SnapshotMeta {
        root: link_root.clone(),
        path_style: PathStyle::Native,
        options: disktree_core::snapshot::SnapshotOptions::from(&options()),
        scanned_at: crate::state::now_seconds(),
        scan_elapsed_ms: Some(5),
        unreadable: 0,
    };
    disktree_core::snapshot::save_snapshot(&snap_tree, &meta, &snap_file, None)
        .expect("save snapshot");

    // Mutate local disk after snapshot: replace `was_dir` directory with a file.
    std::fs::remove_dir_all(real_root.join("was_dir")).expect("rm was_dir");
    std::fs::write(real_root.join("was_dir"), [9u8; 16]).expect("file was_dir");

    let base_dir = fixture();
    let base_root = dunce::canonicalize(base_dir.path()).expect("base_root");
    let (view, cx) = view_over(&base_root, cx);
    let loaded =
        disktree_core::snapshot::load_snapshot(&snap_file).expect("load");
    assert!(update(&view, cx, |app, cx| {
        app.install_loaded_snapshot(loaded, snap_file.clone(), false, cx)
    }));

    // 1. Navigating to `link_root/sub` must stay in the snapshot, NOT
    // canonicalize to `real_root/sub` and clobber the snapshot with a live scan.
    let sub_via_link = link_root.join("sub");
    assert!(update(&view, cx, |app, cx| {
        app.go_to_path(&sub_via_link.display().to_string(), cx)
    }));
    read(&view, cx, |app| {
        assert!(
            app.snapshot_origin.is_some(),
            "navigating inside a symlink-rooted snapshot must keep the snapshot"
        );
        assert!(app.scan.is_none(), "must not start a live scan");
        assert_eq!(app.current_path(), sub_via_link);
    });

    // 2. Lexical `..` inside the snapshot resolves without touching local disk.
    let dotdot = format!("{}/deep/..", sub_via_link.display());
    assert!(update(&view, cx, |app, cx| app.go_to_path(&dotdot, cx)));
    read(&view, cx, |app| {
        assert!(app.snapshot_origin.is_some());
        assert_eq!(app.current_path(), sub_via_link);
    });

    // 3. A directory in the snapshot that was later replaced by a file on local
    // disk must still navigate into the snapshot directory, not its parent.
    let was_dir_via_link = link_root.join("was_dir");
    assert!(update(&view, cx, |app, cx| {
        app.go_to_path(&was_dir_via_link.display().to_string(), cx)
    }));
    read(&view, cx, |app| {
        assert!(app.snapshot_origin.is_some());
        assert_eq!(app.current_path(), was_dir_via_link);
    });

    // 4. Scaling audit: snapshot `go_to_path` resolves in a single tree pass
    // (<= fanout steps per level, NOT 2x redundant lookup) across n, 2n, 4n.
    for fanout in [16usize, 32, 64] {
        let mut tree = Tree::build(|b| {
            let mut kids = Vec::with_capacity(fanout);
            for i in 0..fanout {
                let leaf = b.leaf(
                    &format!("f{i}.bin"),
                    Facts::entry(NodeKind::File, (fanout - i) as u64 * 10),
                    None,
                );
                kids.push(b.directory(
                    &format!("d{i:03}"),
                    Facts::directory(),
                    None,
                    vec![leaf],
                ));
            }
            b.directory("root", Facts::directory(), None, kids)
        });
        disktree_core::tree::aggregate(&mut tree, Metric::Bytes);
        let gone_root = PathBuf::from(format!("/nonexistent-snap-{fanout}"));
        let sf = work.path().join(format!("fanout-{fanout}.pwrdisk"));
        let smeta = disktree_core::snapshot::SnapshotMeta {
            root: gone_root.clone(),
            path_style: PathStyle::Native,
            options: disktree_core::snapshot::SnapshotOptions::from(&options()),
            scanned_at: crate::state::now_seconds(),
            scan_elapsed_ms: Some(1),
            unreadable: 0,
        };
        disktree_core::snapshot::save_snapshot(&tree, &smeta, &sf, None)
            .expect("save fanout snapshot");
        let loaded = disktree_core::snapshot::load_snapshot(&sf).expect("load");
        assert!(update(&view, cx, |app, cx| {
            app.install_loaded_snapshot(loaded, sf.clone(), false, cx)
        }));
        let last_dir = gone_root.join(format!("d{:03}", fanout - 1));
        crate::marks::work::reset();
        assert!(update(&view, cx, |app, cx| {
            app.go_to_path(&last_dir.display().to_string(), cx)
        }));
        let steps = crate::marks::work::RESOLUTION.get();
        assert!(
            steps <= fanout,
            "fanout={fanout}: expected single-pass lookup (<= {fanout} steps), \
             got {steps}"
        );
    }
}

#[cfg(unix)]
fn restore_writable_test_tree(root: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let _ =
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o755));
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            restore_writable_test_tree(&entry.path());
        }
    }
}

/// Permanent removal pauses at user-owned read-only directories, names the
/// starting path in a modal dialog where Stop is the default (Enter/Escape),
/// and removes the subtree only when the person explicitly chooses Remove.
#[cfg(unix)]
#[gpui_kit::test]
fn read_only_directory_prompt_defaults_to_stop_and_allows_explicit_remove(
    cx: &mut TestAppContext,
) {
    use std::os::unix::fs::PermissionsExt as _;

    if rustix::process::geteuid().is_root() {
        return;
    }

    cx.update(init);
    let temp = removable_tempdir();
    let root = temp.path().to_path_buf();
    let worktree = root.join("worktree");
    let mod_root = worktree.join(".eval/go/pkg/mod/tools@v0.38.0");
    let nested = mod_root.join("present");
    std::fs::create_dir_all(&nested).expect("mkdir");
    std::fs::write(nested.join("a.go"), vec![b'a'; 4096]).expect("write");
    std::fs::write(mod_root.join("go.mod"), b"module tools").expect("go.mod");
    std::fs::create_dir_all(root.join("keep")).expect("keep");
    std::fs::write(root.join("keep/notes.txt"), b"stay").expect("notes");

    std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o555))
        .expect("chmod nested");
    std::fs::set_permissions(&mod_root, std::fs::Permissions::from_mode(0o555))
        .expect("chmod mod_root");

    let (view, cx) = view_over(&root, cx);

    let mark_and_start = |view: &Entity<Disktree>, cx: &mut Window| {
        update(view, cx, |app, cx| {
            app.screen = Screen::Explore;
            app.removal_mode = RemovalMode::Permanent;
            let idx = app
                .tree()
                .and_then(|tree| {
                    tree.children()
                        .iter()
                        .position(|child| child.name() == "worktree")
                        .map(|index| vec![index])
                })
                .expect("worktree");
            app.select(Some(idx.clone()), cx);
            app.toggle_mark(&idx, cx);
        });
        press(cx, "c");
        assert_eq!(read(view, cx, |app| app.screen), Screen::Review);
        press(cx, "enter");
        assert!(read(view, cx, |app| app.confirm_open));
        press(cx, "enter");
        assert_eq!(read(view, cx, |app| app.screen), Screen::Running);
    };

    let wait_for_prompt = |view: &Entity<Disktree>, cx: &mut Window| {
        let epoch = read(view, cx, |app| app.run_epoch);
        for _ in 0..400 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let prompted = update(view, cx, |app, cx| {
                app.poll_removal_once(epoch, cx);
                app.read_only_prompt.is_some()
            });
            if prompted {
                draw(cx);
                return;
            }
        }
        panic!("expected read-only directory prompt");
    };

    let wait_for_done = |view: &Entity<Disktree>, cx: &mut Window| {
        let epoch = read(view, cx, |app| app.run_epoch);
        for _ in 0..400 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let done = update(view, cx, |app, cx| {
                app.poll_removal_once(epoch, cx);
                app.screen == Screen::Done
            });
            if done {
                draw(cx);
                return;
            }
        }
        panic!("expected removal to finish");
    };

    // 1. Default choice (Enter) stops and leaves read-only directories intact.
    mark_and_start(&view, cx);
    wait_for_prompt(&view, cx);
    let prompt =
        read(&view, cx, |app| app.read_only_prompt.clone()).expect("prompt");
    assert_eq!(prompt.target, worktree);
    assert_eq!(prompt.path, mod_root);
    assert!(read(&view, cx, Disktree::has_modal));
    assert!(cx.debug_bounds("read-only-path").is_some());
    assert!(cx.debug_bounds("read-only-stop").is_some());
    assert!(cx.debug_bounds("read-only-remove").is_some());

    press(cx, "enter");
    wait_for_done(&view, cx);
    let totals = read(&view, cx, |app| app.run_list.totals());
    assert_eq!(totals.removed, 0);
    assert_eq!(totals.failed, 1);
    let status = read(&view, cx, |app| app.run_list.items[0].status.clone());
    assert!(
        matches!(
            status,
            crate::run_list::Status::Failed(ref reason)
                if reason.contains("tools@v0.38.0")
        ),
        "failure names starting read-only path: {status:?}"
    );
    assert!(mod_root.exists());
    assert_eq!(
        std::fs::metadata(&mod_root)
            .expect("stat")
            .permissions()
            .mode()
            & 0o777,
        0o555
    );

    // 2. Explicitly clicking "Remove read-only directories" deletes the tree.
    mark_and_start(&view, cx);
    wait_for_prompt(&view, cx);
    click_on(cx, "read-only-remove");
    wait_for_done(&view, cx);

    let totals = read(&view, cx, |app| app.run_list.totals());
    assert_eq!(totals.removed, 1, "{totals:?}");
    assert_eq!(totals.failed, 0, "{totals:?}");
    assert!(!worktree.exists(), "read-only tree was removed");
    assert!(
        root.join("keep/notes.txt").exists(),
        "unmarked sibling kept"
    );
}

/// An MCP-initiated permanent removal must never open an interactive
/// read-only override prompt or silently restore write permissions.
#[cfg(unix)]
#[gpui_kit::test]
fn agent_permanent_removal_stops_at_read_only_directory_without_prompt(
    cx: &mut TestAppContext,
) {
    use disktree_link::{
        ConfirmedRemoval, MarkRequest, RemovalChoice, Request, Response,
    };
    use std::os::unix::fs::PermissionsExt as _;

    if rustix::process::geteuid().is_root() {
        return;
    }

    cx.update(init);
    let temp = removable_tempdir();
    let root = temp.path().to_path_buf();
    let worktree = root.join("worktree");
    let mod_root = worktree.join("go/pkg/mod/tools@v0.38.0");
    std::fs::create_dir_all(&mod_root).expect("mkdir");
    std::fs::write(mod_root.join("go.mod"), b"module tools").expect("go.mod");
    std::fs::set_permissions(&mod_root, std::fs::Permissions::from_mode(0o555))
        .expect("chmod");

    let (view, cx) = view_over(&root, cx);
    let sockets = socket_dir();
    let mut link = Some(link_agent(&view, sockets.path(), cx));
    let mut ask = |cx: &mut Window, request: Request| -> Response {
        ask_over(&view, &mut link, cx, request)
    };
    let hello = ask(
        cx,
        Request::Hello {
            client: "Test Agent".into(),
            version: disktree_link::VERSION,
        },
    );
    assert!(matches!(hello, Response::State(_)), "{hello:?}");
    let marked = ask(
        cx,
        Request::Mark {
            root: root.clone(),
            targets: vec![MarkRequest {
                path: worktree.clone(),
                bytes: 0,
                is_dir: true,
            }],
        },
    );
    assert!(matches!(marked, Response::Marked { .. }), "{marked:?}");
    let preview = await_removal_preview(
        &mut ask,
        cx,
        &Request::PrepareRemoval {
            mode: RemovalChoice::Permanent,
            decisions: None,
            files: None,
        },
    );
    let started = ask(
        cx,
        Request::Remove(ConfirmedRemoval {
            rescan: false,
            preview_id: preview.preview_id,
            mode: RemovalChoice::Permanent,
            paths: preview.paths,
            confirmation: preview.confirmation,
        }),
    );
    assert!(matches!(started, Response::State(_)), "{started:?}");

    let epoch = read(&view, cx, |app| app.run_epoch);
    let mut finished = false;
    for _ in 0..400 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        let (prompt_open, done) = update(&view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            (app.read_only_prompt.is_some(), app.screen == Screen::Done)
        });
        assert!(!prompt_open, "agent removal must not open read-only prompt");
        if done {
            finished = true;
            break;
        }
    }
    assert!(finished, "agent removal finished without hanging");
    let totals = read(&view, cx, |app| app.run_list.totals());
    assert_eq!(totals.removed, 0);
    assert_eq!(totals.failed, 1);
    let status = read(&view, cx, |app| app.run_list.items[0].status.clone());
    assert!(
        matches!(
            status,
            crate::run_list::Status::Failed(ref reason)
                if reason.contains("read-only directory")
                    && reason.contains("tools@v0.38.0")
        ),
        "failure explains read-only stop: {status:?}"
    );
    // The agent hears why, not only that one failed.
    let Response::State(state) = ask(cx, Request::State) else {
        panic!("state");
    };
    let failures = state.removal.expect("the last removal").failures;
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].path, worktree);
    assert!(disktree_core::removal::is_read_only_stop(
        &failures[0].reason
    ));
    assert!(mod_root.exists());
    restore_writable_test_tree(&worktree);
}

/// Mark the root's children `names` and start a permanent removal of them
/// through Review and its confirmation, as a person does.
#[cfg(unix)]
fn start_permanent(view: &Entity<Disktree>, cx: &mut Window, names: &[&str]) {
    update(view, cx, |app, cx| {
        app.screen = Screen::Explore;
        app.removal_mode = RemovalMode::Permanent;
        for name in names {
            let index = app
                .tree()
                .and_then(|tree| {
                    tree.children().iter().position(|c| c.name() == *name)
                })
                .unwrap_or_else(|| panic!("{name} is scanned"));
            app.select(Some(vec![index]), cx);
            app.toggle_mark(&[index], cx);
        }
    });
    press(cx, "c");
    press(cx, "enter");
    press(cx, "enter");
    assert_eq!(read(view, cx, |app| app.screen), Screen::Running);
}

/// Poll the run until `ready`, then draw what it left on screen.
#[cfg(unix)]
fn poll_run_until(
    view: &Entity<Disktree>,
    cx: &mut Window,
    ready: impl Fn(&Disktree) -> bool,
) {
    let epoch = read(view, cx, |app| app.run_epoch);
    for _ in 0..2_000 {
        let reached = update(view, cx, |app, cx| {
            app.poll_removal_once(epoch, cx);
            ready(app)
        });
        if reached {
            draw(cx);
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the removal never got there");
}

/// Three items to delete, the second one part writable and part read-only,
/// in the order the worker takes them.
#[cfg(unix)]
fn read_only_run(root: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    for name in ["aa", "bb", "cc"] {
        std::fs::create_dir_all(root.join(name)).expect("mkdir");
        std::fs::write(root.join(name).join("f"), b"x").expect("write");
    }
    std::fs::write(root.join("bb/g"), b"x").expect("write");
    let locked = root.join("bb/.eval/go/pkg/mod/tools@v0.38.0");
    std::fs::create_dir_all(&locked).expect("mkdir");
    std::fs::write(locked.join("go.mod"), b"module tools").expect("write");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555))
        .expect("chmod");
    locked
}

/// The prompt opened without saying that files were already gone, that Stop
/// ends the run for the items after it, or that Remove covers them too; and
/// Done called the half-deleted item only "failed".
#[cfg(unix)]
#[gpui_kit::test]
fn read_only_prompt_says_what_went_and_what_each_answer_does(
    cx: &mut TestAppContext,
) {
    if rustix::process::geteuid().is_root() {
        return;
    }
    cx.update(init);
    let temp = removable_tempdir();
    let root = temp.path().to_path_buf();
    let locked = read_only_run(&root);
    let (view, cx) = view_over(&root, cx);
    start_permanent(&view, cx, &["aa", "bb", "cc"]);
    poll_run_until(&view, cx, |app| app.read_only_prompt.is_some());

    let copy = read(&view, cx, |app| {
        let prompt = app.read_only_prompt.as_ref().expect("prompt");
        assert_eq!(prompt.path, locked);
        crate::views::read_only_copy(app, prompt)
    });
    assert_eq!(&copy.path[copy.known..], ".eval/go/pkg/mod/tools@v0.38.0");
    let gone = copy.gone.expect("something already went");
    assert!(gone.contains("1 of 3 items"), "{gone}");
    assert!(
        gone.contains("2 files and folders from this item"),
        "{gone}"
    );
    assert!(copy.stop.contains("The item after it"), "{}", copy.stop);
    assert!(copy.remove.contains("the one after it"), "{}", copy.remove);
    assert!(cx.debug_bounds("read-only-gone").is_some());

    press(cx, "escape");
    poll_run_until(&view, cx, |app| app.screen == Screen::Done);
    let (partial, totals) = read(&view, cx, |app| {
        (app.run_list.items[1].partial, app.run_list.totals())
    });
    assert_eq!(partial, 2, "f and g went before the pause");
    assert_eq!((totals.removed, totals.failed), (1, 1));
    assert!(locked.join("go.mod").exists());
    assert!(root.join("cc/f").exists(), "Stop ends the whole run");
    restore_writable_test_tree(&root);
}

/// Tab reaches Stop before Remove on every system, whatever the order they
/// are drawn in, and only an answer Tab moved to can remove anything.
#[cfg(unix)]
#[gpui_kit::test]
fn read_only_prompt_tabs_to_stop_before_remove(cx: &mut TestAppContext) {
    if rustix::process::geteuid().is_root() {
        return;
    }
    cx.update(init);
    for (keys, removed) in [
        ("tab enter", false),
        ("tab escape", false),
        ("tab tab enter", true),
    ] {
        let temp = removable_tempdir();
        let root = temp.path().to_path_buf();
        let locked = read_only_run(&root);
        let (view, cx) = view_over(&root, cx);
        start_permanent(&view, cx, &["bb"]);
        poll_run_until(&view, cx, |app| app.read_only_prompt.is_some());
        press(cx, keys);
        assert!(read(&view, cx, |app| app.read_only_prompt.is_none()));
        poll_run_until(&view, cx, |app| app.screen == Screen::Done);
        assert_eq!(!locked.exists(), removed, "{keys}");
        restore_writable_test_tree(&root);
    }
}

/// A question that opens by itself takes over from Help, which shares its
/// focus, and one Stop already answered never opens.
#[cfg(unix)]
#[gpui_kit::test]
fn read_only_prompt_replaces_help_and_respects_an_earlier_stop(
    cx: &mut TestAppContext,
) {
    if rustix::process::geteuid().is_root() {
        return;
    }
    cx.update(init);
    for stop_first in [false, true] {
        let temp = removable_tempdir();
        let root = temp.path().to_path_buf();
        read_only_run(&root);
        let (view, cx) = view_over(&root, cx);
        start_permanent(&view, cx, &["bb"]);
        // The worker reaches the directory before the window next polls.
        std::thread::sleep(std::time::Duration::from_millis(300));
        if stop_first {
            update(&view, cx, Disktree::stop_removal);
            poll_run_until(&view, cx, |app| {
                assert!(app.read_only_prompt.is_none(), "Stop answered it");
                app.screen == Screen::Done
            });
        } else {
            update(&view, cx, Disktree::open_help);
            draw(cx);
            poll_run_until(&view, cx, |app| app.read_only_prompt.is_some());
            assert!(!read(&view, cx, |app| app.show_help));
            press(cx, "enter");
            poll_run_until(&view, cx, |app| app.screen == Screen::Done);
        }
        restore_writable_test_tree(&root);
    }
}

/// However deep the path, small the window or large the zoom, both answers
/// stay on screen and the keyboard can read the rest.
#[gpui_kit::test]
fn read_only_prompt_keeps_its_answers_in_view(cx: &mut TestAppContext) {
    cx.update(init);
    let temp = fixture();
    let (view, cx) = view_over(temp.path(), cx);
    let target = temp.path().join("worktree");
    let mut path = target.join(".eval/runs");
    for index in 0..60 {
        path.push(format!("2026-12-24-run-{index}"));
    }
    path.push("go/pkg/mod/golang.org/x/tools@v0.38.0");
    update(&view, cx, |app, cx| {
        app.screen = Screen::Running;
        app.run_checked = true;
        app.read_only_prompt =
            Some(crate::state::ReadOnlyPrompt { target, path });
        app.focus_request = Some(crate::state::FocusTarget::Dialog);
        cx.notify();
    });
    for (width, height, rem) in [
        (1200., 800., 16.),
        (900., 600., 16.),
        (900., 600., 28.),
        (520., 420., 16.),
    ] {
        cx.simulate_resize(gpui_kit::size(px(width), px(height)));
        cx.update(|window, _| window.set_rem_size(px(rem)));
        update(&view, cx, |app, cx| {
            app.rem = rem;
            app.confirm_scroll.set_offset(Point::default());
            cx.notify();
        });
        draw(cx);
        draw(cx);
        let at = format!("{width}x{height} at {rem}");
        let text = cx.debug_bounds("read-only-text").expect("text");
        for name in ["read-only-stop", "read-only-remove"] {
            let button = cx.debug_bounds(name).expect("button");
            assert!(button.origin.x >= px(0.), "{at}: {name} {button:?}");
            assert!(button.right() <= px(width), "{at}: {name} {button:?}");
            assert!(button.bottom() <= px(height), "{at}: {name} {button:?}");
            assert!(button.origin.y >= text.bottom(), "{at}: {name}");
        }
        let long = cx.debug_bounds("read-only-path").expect("path");
        assert!(long.right() <= text.right(), "{at}: the path wraps");
        press(cx, "end");
        let (offset, max) = read(&view, cx, |app| {
            (
                app.confirm_scroll.offset().y,
                app.confirm_scroll.max_offset().y,
            )
        });
        assert_eq!(offset, -max, "{at}: End shows the last line");
        assert!(read(&view, cx, |app| app.read_only_prompt.is_some()));
    }
}

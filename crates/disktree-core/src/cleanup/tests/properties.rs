//! Rules of cache cleanup checked against many generated cases rather
//! than a few chosen ones. Each test states the promise it holds, builds
//! cases from a seed, and names the seed when a case breaks the rule:
//! `PWRDISK_SEED=<seed> cargo test -p disktree-core <test>` replays it.

use std::collections::BTreeSet;

use super::*;
use crate::test_rng::Rng;

/// This run's seeds, `runs` of them. They start at `PWRDISK_SEED` to
/// replay a failure, at the clock otherwise, so every run tries cases no
/// earlier run tried.
pub(super) fn seeds(runs: u64) -> impl Iterator<Item = u64> {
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
    (0..runs).map(move |run| first.wrapping_add(run))
}

pub(super) fn pick<'a, T>(rng: &mut Rng, items: &'a [T]) -> &'a T {
    &items[usize::try_from(rng.below(items.len() as u64)).expect("index")]
}

/// A directory full of leaves needs only the root pending, regardless of
/// width or the mix of regular files and links. The fixture's destination
/// identity tells us which links stay inside the owner scope.
#[cfg(unix)]
#[test]
fn owner_preflight_does_not_queue_leaf_paths() {
    let mut counts = Vec::new();
    for seed in seeds(8) {
        for width in [8, 16, 32] {
            let rng = &mut Rng::new(seed);
            let fixture = Fixture::new();
            let root = fixture.dir("owner");
            let outside = fixture.dir("outside").join("payload");
            let inside = root.join("payload");
            for index in 0..width {
                let path = root.join(format!("leaf-{index}"));
                if rng.percent(50) {
                    std::os::unix::fs::symlink(&inside, path).unwrap();
                } else {
                    std::fs::write(path, b"ordinary").unwrap();
                }
            }
            let mut peak = 0;
            let entries = 1 + std::fs::read_dir(&root).unwrap().count();
            process::check_tree_with(&root, entries, |queued| {
                peak = peak.max(queued);
            })
            .expect("internal links and regular files within the cap");
            assert!(
                process::check_tree_with(&root, entries - 1, |_| {})
                    .expect_err("the bound counts leaves as well")
                    .contains("too large")
            );
            if counts.len() < 3 {
                eprintln!("{width} leaves plus payload: {peak} pending paths");
            }
            counts.push((seed, width, peak));
            let escape = root.join("escape");
            std::os::unix::fs::symlink(&outside, &escape).unwrap();
            assert!(
                process::check_tree(&root)
                    .expect_err("external link must refuse owner cleanup")
                    .contains("external symlink"),
                "seed {seed}, width {width}"
            );
            assert!(outside.exists());
        }
    }
    for (seed, width, peak) in counts {
        assert_eq!(peak, 1, "seed {seed}, width {width}");
    }
}

fn count(rng: &mut Rng, low: u64, high: u64) -> usize {
    usize::try_from(low + rng.below(high - low + 1)).expect("count")
}

/// The worker visits exactly the prefix through the first refusal. The
/// fixture's one cleanable cache supplies an oracle for that position.
#[test]
fn raw_worker_visits_only_the_prefix_through_its_first_refusal() {
    for seed in seeds(32) {
        let mut rng = Rng::new(seed);
        let fixture = Fixture::new();
        let marked = count(&mut rng, 2, 8);
        let refused = count(&mut rng, 0, (marked - 1) as u64);
        let targets: Vec<_> = (0..marked)
            .map(|index| {
                let name = format!("project-{index}");
                let path = fixture.dir(&name);
                if index == refused {
                    fixture.dir(&format!("{name}/vendor/_cacache"));
                }
                target(&path)
            })
            .collect();
        let (result, visited) =
            trace_raw_targets(|| check_raw_with(&targets, &fixture.env));
        assert!(result.is_err(), "seed {seed}");
        let expected: Vec<_> = targets[..=refused]
            .iter()
            .map(|target| target.path.clone())
            .collect();
        assert_eq!(visited, expected, "seed {seed}");
    }
}

/// Per-mark results share one selection budget. The filesystem is the
/// oracle: one visit per selected directory and per immediate file. Once
/// their cumulative count exceeds the bound, no later mark is admitted.
#[test]
fn raw_inspection_results_share_the_selection_bound() {
    for seed in seeds(32) {
        let mut rng = Rng::new(seed);
        let fixture = Fixture::new();
        let mut targets = Vec::new();
        let mut visits = Vec::new();
        for index in 0..count(&mut rng, 2, 8) {
            let path = fixture.env.home.join(format!("ordinary-{index}"));
            std::fs::create_dir(&path).expect("directory");
            for file in 0..count(&mut rng, 0, 5) {
                std::fs::write(path.join(format!("file-{file}")), b"data")
                    .expect("file");
            }
            visits.push(1 + std::fs::read_dir(&path).expect("listing").count());
            targets.push(target(&path));
        }
        for maximum in 0..=visits.iter().sum() {
            let results = inspect_raw_with(&targets, &fixture.env, maximum);
            let mut required = 0;
            for (index, (result, visits)) in
                results.iter().zip(&visits).enumerate()
            {
                required += visits;
                assert_eq!(
                    result.is_ok(),
                    required <= maximum,
                    "seed {seed}, bound {maximum}, mark {index}: {result:?}"
                );
            }
        }
    }
}

/// The normal Review and worker preflight must accept an ordinary tree
/// after the former two-million-entry cutoff. The counter models earlier
/// entries in the same selection without creating millions of test files.
#[test]
fn raw_preflight_accepts_ordinary_tree_past_old_cutoff() {
    let fixture = Fixture::new();
    let path = fixture.dir("ordinary-project");
    std::fs::write(path.join("build-output"), b"data").expect("ordinary file");
    let caches = Caches::all_configured(&fixture.env);
    let mut ancestor_cache = FxHashMap::default();
    let visited = AtomicUsize::new(2_000_000);
    let cancel = AtomicBool::new(false);
    let metrics = WalkMetrics::new();
    assert_eq!(
        inspect_raw_target(
            &target(&path),
            &caches,
            &mut ancestor_cache,
            &visited,
            RAW_PREFLIGHT_ENTRIES,
            &cancel,
            &metrics,
            false,
        ),
        Ok(()),
    );

    let cache_project = fixture.dir("cache-project");
    fixture.dir("cache-project/vendor/_cacache");
    let mut ancestor_cache = FxHashMap::default();
    let visited = AtomicUsize::new(2_000_000);
    assert!(matches!(
        inspect_raw_target(
            &target(&cache_project),
            &caches,
            &mut ancestor_cache,
            &visited,
            RAW_PREFLIGHT_ENTRIES,
            &cancel,
            &metrics,
            false,
        ),
        Err(RawRefusal::Cache(_)),
    ));
}

/// A directory name that can hold the characters a cache root's name may
/// legally have, the ones a careless parser strips or splits on included.
#[cfg(unix)]
fn awkward_name(rng: &mut Rng) -> String {
    const PLAIN: [char; 8] = ['a', 'b', '-', '_', '.', 'é', ' ', '\t'];
    const ENDINGS: [&str; 7] = ["", "", "", " ", "\t", "\r", " \r"];
    loop {
        let mut name: String =
            (0..count(rng, 1, 6)).map(|_| *pick(rng, &PLAIN)).collect();
        if rng.percent(15) {
            name.insert(0, *pick(rng, &['\r', '\n']));
        }
        name.push_str(pick(rng, &ENDINGS));
        let trimmed = name.trim_end();
        if !matches!(name.as_str(), "." | "..")
            && !matches!(trimmed, "" | "." | "..")
        {
            return name;
        }
    }
}

/// An owner that prints exactly `output` for its cache root and the
/// given version, and refuses anything that would change something.
#[cfg(unix)]
struct Printed {
    executable: PathBuf,
    version: String,
    output: String,
}

#[cfg(unix)]
impl Probe for Printed {
    fn executable(
        &mut self,
        _: &str,
        _: &Environment,
    ) -> Result<PathBuf, Issue> {
        Ok(self.executable.clone())
    }

    fn output(
        &mut self,
        command: &Command,
        _: &Environment,
    ) -> Result<String, String> {
        match command
            .arguments
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["--version"] | ["version", "--component", "package"] => {
                Ok(self.version.clone())
            }
            ["config", "get", "cache"] | ["cache", "dir" | "path"] => {
                Ok(self.output.clone())
            }
            _ => panic!("Preview attempted a write: {command:?}"),
        }
    }
}

/// The cache root an owner command acts on is exactly the one the owner
/// printed, never a similar path found by trimming or splitting its
/// output; and a root printed plainly, with one LF, is always accepted.
///
/// The oracle is the generator: it knows the real root, and puts the
/// marked path either inside it or inside a look-alike next to it.
#[cfg(unix)]
#[test]
fn an_owner_command_acts_only_on_the_root_the_owner_printed() {
    const OWNERS: [(Owner, &str); 5] = [
        (Owner::Uv, "uv 0.11.0"),
        (Owner::Pip, "pip 24.0 from /fixture (python 3.12)"),
        (Owner::Cypress, "14.0.0"),
        (Owner::Npm, "10.8.0"),
        (Owner::Npx, "11.6.2"),
    ];
    let scope_of = |owner: Owner, root: &Path| match owner {
        Owner::Npm => root.join("_cacache"),
        Owner::Npx => root.join("_npx"),
        _ => root.to_owned(),
    };
    for seed in seeds(150) {
        let rng = &mut Rng::new(seed);
        let fixture = Fixture::new();
        let (owner, version) = *pick(rng, &OWNERS);
        let mut parent = fixture.env.home.clone();
        if rng.percent(40) {
            parent.push(awkward_name(rng));
        }
        let name = awkward_name(rng);
        let root = parent.join(&name);
        // What a parser that trims or drops a CR would read instead.
        let look_alike = parent.join(name.trim_end());
        let marked_root = if look_alike != root && rng.percent(50) {
            &look_alike
        } else {
            &root
        };
        let mut selected = scope_of(owner, marked_root);
        if rng.percent(50) {
            selected.push("entries");
        }
        for directory in [scope_of(owner, &root), selected.clone()] {
            std::fs::create_dir_all(&directory).expect("cache fixture");
        }
        let printed = root.to_str().expect("UTF-8 root");
        let terminator = *pick(rng, &["\n", "\n", "\n", "\r\n", "", "\n\n"]);
        let mut probe = Printed {
            executable: fixture.executable.clone(),
            version: version.into(),
            output: format!("{printed}{terminator}"),
        };
        let case = format!(
            "seed {seed}: {owner:?} printed {:?}, marked {selected:?}",
            probe.output
        );
        let resolved =
            resolve_owner(owner, &selected, &fixture.env, &mut probe);
        let plain = terminator == "\n"
            && !printed.contains(['\n', '\r'])
            && marked_root == &root;
        match &resolved {
            Ok(Some(operation)) => {
                assert_eq!(operation.cache_root, root, "{case}");
                assert_eq!(operation.scope, scope_of(owner, &root), "{case}");
                let named = operation
                    .command
                    .arguments
                    .iter()
                    .chain(operation.command.environment.values())
                    .any(|argument| argument == printed);
                assert!(named, "{case}: {:?}", operation.command);
            }
            Ok(None) | Err(_) => {
                assert!(!plain, "{case}: refused a plain root: {resolved:?}");
            }
        }
        if let Err(issue) = &resolved {
            assert_eq!(issue.problem, Problem::ConfigCheckFailed, "{case}");
        }
    }
}

/// Signs of a cache put on a directory in the generated tree. Only the
/// layouts of owners PwrDisk has a cleanup command for count; the rest
/// are decoys that look close. Build outputs carry the standard cache tag
/// and are decoys too: Review once sent every Cargo `target` to Cache
/// cleanup because of it. So is pnpm's store, which PwrDisk recognizes
/// but has no command for.
#[derive(Clone, Copy, Debug)]
enum Sign {
    Uv,
    Pip,
    Cypress,
    Pnpm,
    BareTag,
    CargoTarget,
    Venv,
    ToolCache,
    UvBucketOnly,
    TagDirectory,
    WheelsOnly,
    ShortCypressVersion,
}

const SIGNS: [Sign; 12] = [
    Sign::Uv,
    Sign::Pip,
    Sign::Cypress,
    Sign::Pnpm,
    Sign::BareTag,
    Sign::CargoTarget,
    Sign::Venv,
    Sign::ToolCache,
    Sign::UvBucketOnly,
    Sign::TagDirectory,
    Sign::WheelsOnly,
    Sign::ShortCypressVersion,
];

/// Names a generated directory can take. Three are the names only npm
/// and Playwright give their caches; the others merely sound like caches,
/// or belong to an owner PwrDisk has no command for.
const NAMES: [&str; 13] = [
    "_cacache",
    "_npx",
    "ms-playwright",
    "cache",
    ".cache",
    "caches",
    "Caches",
    "codex-runtimes",
    "npm-cache",
    ".npm",
    ".pnpm-store",
    "target",
    "node_modules",
];

const BARE_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n";

/// What Cargo writes into every target directory, word for word.
const CARGO_TAG: &str = concat!(
    "Signature: 8a477f597d28d172789f06886806bc55\n",
    "# This file is a cache directory tag created by cargo.\n",
    "# For information about cache directory tags see ",
    "https://bford.info/cachedir/\n",
);

const UV_BUCKETS: [&str; 6] = [
    "archive-v0",
    "wheels-v5",
    "sdists-v9",
    "simple-v16",
    "interpreter-v4",
    "built-wheels-v3",
];

fn put(sign: Sign, at: &Path, rng: &mut Rng) {
    let dir = |path: PathBuf| std::fs::create_dir_all(path).expect("sign");
    let file = |path: PathBuf, text: &str| {
        std::fs::write(path, text).expect("sign file");
    };
    match sign {
        Sign::Uv => {
            file(at.join("CACHEDIR.TAG"), BARE_TAG);
            for _ in 0..count(rng, 1, 3) {
                dir(at.join(pick(rng, &UV_BUCKETS)));
            }
        }
        Sign::Pip => {
            dir(at.join("wheels"));
            dir(at.join(pick(rng, &["http", "http-v2"])));
        }
        Sign::Cypress => {
            let version = format!("{}.{}.0", 10 + rng.below(6), rng.below(9));
            if rng.percent(50) {
                dir(at.join(version).join("Cypress.app"));
            } else {
                dir(at.join(&version).join("Cypress"));
                file(at.join(version).join("Cypress/Cypress"), "");
            }
        }
        Sign::Pnpm => dir(at.join(format!("v{}/files", rng.below(20)))),
        Sign::BareTag => file(at.join("CACHEDIR.TAG"), BARE_TAG),
        Sign::CargoTarget => {
            file(at.join("CACHEDIR.TAG"), CARGO_TAG);
            file(at.join(".rustc_info.json"), "{}");
            let profile = at.join(pick(rng, &["debug", "release"]));
            for part in ["deps", "incremental", ".fingerprint", "build"] {
                dir(profile.join(part));
            }
            if rng.percent(40) {
                let triple = at.join("x86_64-pc-windows-msvc");
                dir(triple.join("debug/deps"));
                file(triple.join("CACHEDIR.TAG"), CARGO_TAG);
            }
        }
        Sign::Venv => {
            file(at.join("CACHEDIR.TAG"), BARE_TAG);
            file(at.join("pyvenv.cfg"), "home = /usr/bin\n");
            dir(at.join("lib/python3.12/site-packages"));
            dir(at.join("bin"));
        }
        Sign::ToolCache => {
            file(at.join("CACHEDIR.TAG"), BARE_TAG);
            file(at.join(".gitignore"), "*\n");
            dir(at.join(pick(rng, &["0.8.4", "v", "content"])));
        }
        Sign::UvBucketOnly => dir(at.join(pick(rng, &UV_BUCKETS))),
        Sign::TagDirectory => dir(at.join("CACHEDIR.TAG")),
        Sign::WheelsOnly => dir(at.join("wheels")),
        Sign::ShortCypressVersion => dir(at.join("14.0/Cypress.app")),
    }
}

/// The oracle: is this directory itself the root of a cache PwrDisk can
/// clean with its owner's command? Reads every entry, where the code
/// under test reads a bounded few, and spells each owner out on its own.
fn cleanable(directory: &Path) -> bool {
    let name = directory.file_name().and_then(|name| name.to_str());
    if matches!(name, Some("_cacache" | "_npx" | "ms-playwright")) {
        return true;
    }
    let is_dir = |name: &str| directory.join(name).is_dir();
    if is_dir("wheels") && (is_dir("http") || is_dir("http-v2")) {
        return true;
    }
    let tagged = directory.join("CACHEDIR.TAG").is_file();
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let uv = tagged && path.is_dir() && UV_BUCKETS.contains(&&*name);
            let parts: Vec<_> = name.split('.').collect();
            let cypress = parts.len() == 3
                && parts.iter().all(|part| {
                    !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
                })
                && (path.join("Cypress.app").is_dir()
                    || path.join("Cypress/Cypress").is_file());
            uv || cypress
        })
}

fn directories_under(path: &Path) -> Vec<PathBuf> {
    let mut found = vec![];
    let mut pending = vec![path.to_owned()];
    while let Some(directory) = pending.pop() {
        if !directory.is_dir() {
            continue;
        }
        for entry in std::fs::read_dir(&directory).expect("listing") {
            pending.push(entry.expect("entry").path());
        }
        found.push(directory);
    }
    found
}

/// Cache cleanup steps in only for a cache PwrDisk can clean better than
/// by deleting it. A path in such a cache goes to Cache cleanup in Review,
/// and plain removal leaves it to Cache cleanup; so does a folder with
/// one inside. Everything else stays an ordinary removal, whatever its
/// name, tag or hatch says: `cache`, `.cache`, Cargo's `target`, a venv,
/// or pnpm's store, which has no command here.
///
/// The oracle walks every ancestor up to the fixture and every directory
/// below the path, reading each one whole.
#[test]
fn only_a_cleanable_cache_holds_a_removal_back() {
    for seed in seeds(150) {
        let rng = &mut Rng::new(seed);
        let fixture = Fixture::new();
        let mut chain = vec![fixture.env.home.join(format!("n{seed:x}"))];
        for level in 0..count(rng, 1, 5) {
            let name = if rng.percent(35) {
                (*pick(rng, &NAMES)).to_owned()
            } else {
                format!("n{level}")
            };
            let next = chain.last().expect("level").join(name);
            chain.push(next);
        }
        let deepest = chain.last().expect("deepest");
        std::fs::create_dir_all(deepest).expect("chain");
        std::fs::write(deepest.join("payload"), [0; 64]).expect("payload");
        for (level, directory) in chain.iter().enumerate() {
            if rng.percent(30) {
                let name = if rng.percent(50) {
                    (*pick(rng, &NAMES)).to_owned()
                } else {
                    format!("m{level}")
                };
                std::fs::create_dir_all(directory.join(name))
                    .expect("neighbour");
            }
            if rng.percent(25) {
                put(*pick(rng, &SIGNS), directory, rng);
            }
        }
        let selected = if rng.percent(25) {
            deepest.join("payload")
        } else {
            pick(rng, &chain).clone()
        };
        let above = selected
            .ancestors()
            .take_while(|ancestor| ancestor.starts_with(&fixture.root))
            .any(cleanable);
        let inside = directories_under(&selected).iter().any(|d| cleanable(d));
        let case = format!("seed {seed}: {selected:?}");
        let hint = recognize::inspection_with(&selected, &fixture.env);
        assert_eq!(hint.is_some(), above, "{case}: {hint:?}");
        // Cache cleanup asks the owner Review named, not a nearer one
        // without a command.
        if above {
            let owner = recognize::hinted(&selected, &fixture.env);
            assert!(
                owner.as_ref().is_some_and(|(owner, _)| owner.has_cleanup()),
                "{case}: {hint:?} but Cache cleanup asks {owner:?}"
            );
        }
        let raw = check_raw_with(&[target(&selected)], &fixture.env);
        assert_eq!(raw.is_err(), above || inside, "{case}: {raw:?}");
        assert!(selected.exists(), "{case}: checking cannot delete");
    }
}

/// A wrapper that holds an owner's cache where the owner keeps it, such
/// as `~/.cache` with uv's cache in it, goes to Cache cleanup in Review
/// as soon as it is marked, not only when removal is refused later. One
/// that holds only caches PwrDisk has no command for stays ordinary.
#[test]
fn a_wrapper_holding_a_cleanable_cache_is_named_in_review() {
    for seed in seeds(60) {
        let rng = &mut Rng::new(seed);
        let fixture = Fixture::new();
        let home = &fixture.env.home;
        let homes: [(&str, bool); 6] = [
            (".cache/uv", true),
            (".cache/pip", true),
            ("Library/Caches/ms-playwright", true),
            (".npm/_cacache", true),
            ("Library/Caches/Homebrew", false),
            (".cache/some-app", false),
        ];
        let planted: Vec<_> =
            homes.iter().filter(|_| rng.percent(40)).copied().collect();
        // A root that is a link is not deleted with its wrapper, which
        // removes the link only, so it holds nothing back.
        let elsewhere = fixture.root.join("elsewhere");
        let mut linked = Vec::new();
        for (path, _) in &planted {
            let root = home.join(path);
            #[cfg(unix)]
            if rng.percent(25) {
                std::fs::create_dir_all(elsewhere.join(path).join("entry"))
                    .expect("cache elsewhere");
                std::fs::create_dir_all(root.parent().expect("parent"))
                    .expect("parent");
                std::os::unix::fs::symlink(elsewhere.join(path), &root)
                    .expect("link");
                linked.push(true);
                continue;
            }
            std::fs::create_dir_all(root.join("entry")).expect("cache");
            linked.push(false);
        }
        // Only Unix makes links here.
        let _ = &elsewhere;
        let wrapper = home
            .join(pick(rng, &[".cache", "Library", "Library/Caches", ".npm"]));
        std::fs::create_dir_all(&wrapper).expect("wrapper");
        let holds =
            planted
                .iter()
                .zip(&linked)
                .any(|((path, cleanable), link)| {
                    *cleanable && !link && home.join(path).starts_with(&wrapper)
                });
        let case = format!("seed {seed}: {wrapper:?} with {planted:?}");
        let hint = recognize::inspection_with(&wrapper, &fixture.env);
        assert_eq!(hint.is_some(), holds, "{case}: {hint:?}");
        assert_eq!(
            check_raw_with(&[target(&wrapper)], &fixture.env).is_err(),
            holds,
            "{case}"
        );
    }
}

/// How the owner's executable is reached on PATH.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum Reach {
    /// A file in an ordinary directory.
    Direct,
    /// A link into an installation, as npm's own `npm -> npm-cli.js`.
    Installed,
    /// A file in a `shims` directory on PATH.
    InShims,
    /// A link into some `shims` directory.
    LinkToShims,
    /// A link to Volta's dispatcher.
    VoltaShim,
    /// A file in `~/.volta/bin`.
    VoltaBin,
}

/// What runs the script, read from its first line.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum Interpreter {
    Shell,
    /// `env node`, with node on PATH reached as given.
    Env(Reach),
    /// `env node --flag`: arguments env would pass on.
    EnvWithArguments,
    /// A shim named directly on the first line.
    ShimPath,
}

#[cfg(unix)]
const fn installs(reach: Reach) -> bool {
    matches!(
        reach,
        Reach::InShims
            | Reach::LinkToShims
            | Reach::VoltaShim
            | Reach::VoltaBin
    )
}

/// Write a script that records that it ran and prints `version`, and put
/// it on a PATH directory as `name`, reached as `reach`. Returns the PATH
/// directory it is reachable from.
#[cfg(unix)]
fn place(
    root: &Path,
    name: &str,
    target_name: &str,
    reach: Reach,
    first_line: &str,
    version: &str,
) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let ran = root.join("ran");
    let script = |path: &Path| {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(
            path,
            format!(
                concat!(
                    "{first_line}\n",
                    "printf '%s\\n' \"$0\" >> '{ran}'\n",
                    "printf '%s\\n' '{version}'\n",
                ),
                first_line = first_line,
                ran = ran.display(),
                version = version,
            ),
        )
        .expect("script");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
    };
    let link = |from: &Path, to: &Path| {
        std::fs::create_dir_all(from.parent().expect("parent")).expect("dir");
        std::os::unix::fs::symlink(to, from).expect("link");
    };
    let path_dir = |dir: &str| root.join(format!("{dir}-{name}"));
    match reach {
        Reach::Direct => {
            let dir = path_dir("bin");
            script(&dir.join(name));
            dir
        }
        Reach::Installed => {
            let dir = path_dir("bin");
            let installed = path_dir("lib").join("dist").join(target_name);
            script(&installed);
            link(&dir.join(name), &installed);
            dir
        }
        Reach::InShims => {
            let dir = path_dir("version-manager").join("shims");
            script(&dir.join(name));
            dir
        }
        Reach::LinkToShims => {
            let dir = path_dir("bin");
            let shim = path_dir("version-manager").join("shims").join(name);
            script(&shim);
            link(&dir.join(name), &shim);
            dir
        }
        Reach::VoltaShim => {
            let dir = path_dir("bin");
            let shim = path_dir("volta").join("volta-shim");
            script(&shim);
            link(&dir.join(name), &shim);
            dir
        }
        Reach::VoltaBin => {
            let dir = path_dir("home").join(".volta").join("bin");
            script(&dir.join(name));
            dir
        }
    }
}

/// Finding an owner's executable never runs one that could install
/// software on demand: a version manager's shim, Volta's dispatcher, an
/// npm that is not npm's own `npm-cli.js`, or a script whose interpreter
/// is any of those. Everything else is found, and its version probed.
///
/// The oracle is the generator's own record of what each layout is, and
/// every generated script writes down that it ran.
#[cfg(unix)]
#[test]
fn probing_never_runs_a_launcher_that_could_install() {
    const REACHES: [Reach; 6] = [
        Reach::Direct,
        Reach::Installed,
        Reach::InShims,
        Reach::LinkToShims,
        Reach::VoltaShim,
        Reach::VoltaBin,
    ];
    const OWNERS: [(Owner, &str, &str); 5] = [
        (Owner::Uv, "uv", "uv 0.11.0"),
        (Owner::Pip, "pip", "pip 24.0 from /fixture (python 3.12)"),
        (Owner::Pip, "pip3", "pip 24.0 from /fixture (python 3.12)"),
        (Owner::Cypress, "cypress", "14.0.0"),
        (Owner::Npm, "npm", "10.8.0"),
    ];
    // Generated owners are real processes named like real owners, which
    // another test's in-use check would see.
    let _execution = EXECUTION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for seed in seeds(60) {
        let rng = &mut Rng::new(seed);
        let fixture = Fixture::new();
        let (owner, name, version) = *pick(rng, &OWNERS);
        let reach = *pick(rng, &REACHES);
        let interpreter = match rng.below(4) {
            0 => Interpreter::Env(*pick(rng, &REACHES)),
            1 if rng.percent(50) => Interpreter::EnvWithArguments,
            1 => Interpreter::ShimPath,
            _ => Interpreter::Shell,
        };
        let root = &fixture.root;
        let mut path = vec![];
        let first_line = match interpreter {
            Interpreter::Shell => "#!/bin/sh".to_owned(),
            Interpreter::Env(node) => {
                path.push(place(
                    root,
                    "node",
                    "node",
                    node,
                    "#!/bin/sh",
                    version,
                ));
                "#!/usr/bin/env node".to_owned()
            }
            Interpreter::EnvWithArguments => {
                "#!/usr/bin/env node --flag".into()
            }
            Interpreter::ShimPath => {
                let shims = place(
                    root,
                    "node",
                    "node",
                    Reach::InShims,
                    "#!/bin/sh",
                    version,
                );
                format!("#!{}", shims.join("node").display())
            }
        };
        // npm's distribution names its entry point npm-cli.js; a link
        // to anything else is a proxy such as Corepack.
        let target_name = if owner == Owner::Npm && rng.percent(60) {
            "npm-cli.js"
        } else {
            name
        };
        path.insert(
            0,
            place(root, name, target_name, reach, &first_line, version),
        );
        let reached_npm_cli =
            matches!(reach, Reach::Installed) && target_name == "npm-cli.js";
        let unsafe_launcher = installs(reach)
            || (owner == Owner::Npm && !reached_npm_cli)
            || match interpreter {
                Interpreter::Shell => false,
                Interpreter::Env(node) => installs(node),
                Interpreter::EnvWithArguments | Interpreter::ShimPath => true,
            };
        let mut env = fixture.env.clone();
        env.variables.extend([
            (
                "PATH".into(),
                std::env::join_paths(&path)
                    .expect("PATH")
                    .into_string()
                    .expect("UTF-8"),
            ),
            ("HOME".into(), env.home.to_str().expect("home").into()),
        ]);
        let cache = env.home.join("cache");
        let case = format!(
            "seed {seed}: {name} reached {reach:?}, run by {interpreter:?}, \
             linked to {target_name}"
        );
        let resolved = resolve_owner(
            owner,
            &cache,
            &env,
            &mut process::SystemProbe::new(),
        );
        let ran = std::fs::read_to_string(root.join("ran")).unwrap_or_default();
        let issue = resolved.expect_err(&case);
        if unsafe_launcher {
            assert_eq!(issue.problem, Problem::UnsupportedLauncher, "{case}");
            assert_eq!(ran, "", "{case}: ran before it was refused");
        } else {
            // Our scripts print a version for a cache root, so the root
            // check fails after the probe: proof that the probe ran.
            assert_eq!(issue.problem, Problem::ConfigCheckFailed, "{case}");
            assert_ne!(ran, "", "{case}: an ordinary launcher was not run");
        }
    }
}

/// A running owner is recognized whatever form launched it: the friendly
/// name, a versioned name such as `pip3.12`, the companion runner such as
/// `uvx`, the node entry points npm runs through, or the exact executable
/// the command names. Programs that only share a prefix are not.
///
/// The oracle is the list of each owner's launcher names.
#[test]
fn a_running_owner_is_recognized_in_every_launcher_form() {
    const OTHERS: [&str; 10] = [
        "node",
        "python3",
        "python3.12",
        "bash",
        "unrelated.js",
        "npm-cli.json",
        "pipx",
        "uvicorn",
        "cypress.json",
        "pip3.x",
    ];
    const OWNERS: [Owner; 5] = [
        Owner::Npm,
        Owner::Npx,
        Owner::Uv,
        Owner::Pip,
        Owner::Cypress,
    ];
    const DIRECTORIES: [&str; 4] = [
        "",
        "/usr/local/bin/",
        "/opt/tool/lib/node_modules/npm/bin/",
        "/install/bin/",
    ];
    let launchers = |owner: Owner| -> Vec<String> {
        match owner {
            Owner::Npm | Owner::Npx => {
                ["npm", "npx", "npm-cli.js", "npx-cli.js"]
                    .map(String::from)
                    .to_vec()
            }
            Owner::Uv => vec!["uv".into(), "uvx".into()],
            Owner::Pip => vec!["pip".into(), "pip3".into(), "pip3.12".into()],
            _ => vec![owner.executable().into()],
        }
    };
    for seed in seeds(400) {
        let rng = &mut Rng::new(seed);
        let owner = *pick(rng, &OWNERS);
        let names = launchers(owner);
        let executable = rng
            .percent(50)
            .then(|| PathBuf::from("/install/bin").join(pick(rng, &names)));
        let launcher = rng.percent(60);
        let base = if launcher {
            pick(rng, &names).clone()
        } else {
            (*pick(rng, &OTHERS)).to_owned()
        };
        let argument = format!("{}{base}", pick(rng, &DIRECTORIES));
        let expected = launcher
            || executable
                .as_ref()
                .is_some_and(|executable| executable.ends_with(&base));
        assert_eq!(
            process::owner_named(owner, executable.as_deref(), &argument),
            expected,
            "seed {seed}: {owner:?} with executable {executable:?} \
             launched as {argument:?}"
        );
    }
}

/// A generated set of marked paths, owner commands and decisions, over
/// real directories so the removal guards see a real tree.
struct Cleanup {
    _fixture: Fixture,
    nodes: Vec<PathBuf>,
    prepared: Prepared,
    decisions: Vec<Decision>,
    files: Action,
}

fn generate(rng: &mut Rng) -> Cleanup {
    let fixture = Fixture::new();
    let root = fixture.env.home.join("scan");
    let mut nodes = vec![root.clone()];
    for index in 0..count(rng, 4, 12) {
        let parent = pick(rng, &nodes).clone();
        nodes.push(parent.join(format!("d{index}")));
    }
    for node in &nodes {
        std::fs::create_dir_all(node).expect("tree");
    }
    let candidates = &nodes[1..];
    let mut scopes: Vec<PathBuf> = vec![];
    for _ in 0..count(rng, 0, 3) {
        let scope = pick(rng, candidates).clone();
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    let operations = scopes
        .iter()
        .map(|scope| Operation {
            owner: Owner::Uv,
            version: "uv 0.11.0".into(),
            selected: vec![],
            cache_root: scope.clone(),
            scope: scope.clone(),
            command: Command {
                executable: "/fixture/uv".into(),
                arguments: vec!["cache".into(), "clean".into()],
                environment: BTreeMap::new(),
                working_directory: fixture.env.home.clone(),
            },
            effects: String::new(),
            limitations: String::new(),
        })
        .collect::<Vec<_>>();
    let mut selected = candidates.to_vec();
    rng.shuffle(&mut selected);
    selected.truncate(count(rng, 1, 5));
    let proposals: Vec<Proposal> = selected
        .iter()
        .map(|path| Proposal {
            selected: path.clone(),
            bytes: 1,
            is_dir: true,
            hint: None,
            owner: None,
            // An owner's scope contains the marked path, or, for a wrapper
            // such as npm's, lies inside it.
            operations: scopes
                .iter()
                .enumerate()
                .filter(|(_, scope)| {
                    (path.starts_with(scope) || scope.starts_with(path))
                        && rng.percent(70)
                })
                .map(|(index, _)| index)
                .collect(),
            issue: None,
            delete: rng.percent(60).then(|| Disclosure {
                path: path.clone(),
                contains: vec![],
                warning: String::new(),
            }),
            delete_issue: None,
        })
        .collect();
    let decisions = proposals
        .iter()
        .map(|proposal| {
            let offered: Vec<_> =
                [Decision::Skip, Decision::Owner, Decision::DeleteFiles]
                    .into_iter()
                    .filter(|decision| proposal.allows(*decision))
                    .collect();
            *pick(rng, &offered)
        })
        .collect();
    let files = *pick(
        rng,
        &[
            Action::Trash,
            Action::Permanent,
            Action::Trash,
            Action::Skip,
        ],
    );
    let prepared = Prepared {
        proposals,
        scope_bytes: vec![0; operations.len()],
        operations,
        root,
        environment: fixture.env.clone(),
        identities: vec![],
    };
    Cleanup {
        _fixture: fixture,
        nodes,
        prepared,
        decisions,
        files,
    }
}

/// What a decision acts on when it runs.
fn reached(prepared: &Prepared, step: Step) -> &Path {
    match step {
        Step::Owner(index) => &prepared.operations[index].scope,
        Step::Files { proposal, .. } => &prepared.proposals[proposal].selected,
    }
}

/// Approval turns decisions into steps that keep each one:
///
/// * Skip means nothing happens to the path: no step acts inside it or
///   on anything around it.
/// * No step acts inside another, so nothing is acted on twice.
/// * A path chosen for its owner command is reached only by owner
///   commands, and one chosen for Delete files only by Delete files.
/// * The steps are exactly the chosen commands, and the deletions cover
///   exactly the paths chosen for Delete files.
/// * The confirmation names exactly the intents present.
///
/// Decisions that keep all of those are approved. The oracle is the set
/// of directories each step reaches, compared node by node.
#[test]
fn approval_keeps_every_decision_and_skip_means_nothing_happens() {
    for seed in seeds(300) {
        let rng = &mut Rng::new(seed);
        let cleanup = generate(rng);
        let prepared = &cleanup.prepared;
        let decisions = &cleanup.decisions;
        let under = |path: &Path| -> BTreeSet<&PathBuf> {
            cleanup
                .nodes
                .iter()
                .filter(|node| node.starts_with(path))
                .collect()
        };
        let chosen = |wanted: Decision| {
            prepared
                .proposals
                .iter()
                .zip(decisions)
                .filter(move |(_, decision)| **decision == wanted)
                .map(|(proposal, _)| proposal)
        };
        let commands: BTreeSet<usize> = chosen(Decision::Owner)
            .flat_map(|proposal| proposal.operations.iter().copied())
            .collect();
        // Every path some decision acts on, with the decision.
        let actions: Vec<(&Path, Decision)> = commands
            .iter()
            .map(|index| {
                (prepared.operations[*index].scope.as_path(), Decision::Owner)
            })
            .chain(chosen(Decision::DeleteFiles).map(|proposal| {
                (proposal.selected.as_path(), Decision::DeleteFiles)
            }))
            .collect();
        let consistent = prepared.proposals.iter().zip(decisions).all(
            |(proposal, decision)| {
                actions.iter().all(|(path, action)| {
                    action == decision
                        || under(path).is_disjoint(&under(&proposal.selected))
                })
            },
        ) && commands.iter().all(|left| {
            commands.iter().all(|right| {
                left == right
                    || under(&prepared.operations[*left].scope)
                        .is_disjoint(&under(&prepared.operations[*right].scope))
            })
        });
        let deletes = chosen(Decision::DeleteFiles).count() > 0;
        let acceptable = consistent
            && !actions.is_empty()
            && (!deletes
                || matches!(cleanup.files, Action::Trash | Action::Permanent));
        let case = format!(
            "seed {seed}: {:#?} decided {decisions:?} with {:?}",
            prepared.proposals, cleanup.files
        );
        let approved = match prepared.approve(decisions, cleanup.files) {
            Ok(approved) => approved,
            Err(error) => {
                assert!(!acceptable, "{case}: refused: {error}");
                continue;
            }
        };
        assert!(acceptable, "{case}: approved {:?}", approved.steps);
        let reach: Vec<_> = approved
            .steps
            .iter()
            .map(|step| (*step, under(reached(prepared, *step))))
            .collect();
        for (index, (step, nodes)) in reach.iter().enumerate() {
            for (other, other_nodes) in &reach[index + 1..] {
                assert!(
                    nodes.is_disjoint(other_nodes),
                    "{case}: {step:?} and {other:?} overlap"
                );
            }
        }
        for (proposal, decision) in prepared.proposals.iter().zip(decisions) {
            let own = under(&proposal.selected);
            for (step, nodes) in &reach {
                let action = match step {
                    Step::Owner(_) => Decision::Owner,
                    Step::Files { .. } => Decision::DeleteFiles,
                };
                assert!(
                    action == *decision || own.is_disjoint(nodes),
                    "{case}: {step:?} reaches {:?}, decided {decision:?}",
                    proposal.selected
                );
            }
        }
        let owners: BTreeSet<usize> = approved
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::Owner(index) => Some(*index),
                Step::Files { .. } => None,
            })
            .collect();
        assert_eq!(owners, commands, "{case}");
        let deleted: Vec<&PathBuf> = approved
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::Files { proposal, action } => {
                    assert_eq!(*action, cleanup.files, "{case}");
                    Some(&prepared.proposals[*proposal].selected)
                }
                Step::Owner(_) => None,
            })
            .collect();
        for proposal in chosen(Decision::DeleteFiles) {
            assert!(
                deleted
                    .iter()
                    .any(|path| proposal.selected.starts_with(path)),
                "{case}: {:?} is not deleted",
                proposal.selected
            );
        }
        for path in &deleted {
            assert!(
                chosen(Decision::DeleteFiles).any(|p| p.selected == **path),
                "{case}: {path:?} was not chosen for Delete files"
            );
        }
        let skipped: Vec<_> =
            approved.skipped.iter().map(|report| &report.path).collect();
        let skips: Vec<_> = chosen(Decision::Skip)
            .map(|proposal| &proposal.selected)
            .collect();
        assert_eq!(skipped, skips, "{case}");
        let phrase = approved.confirmation();
        assert_eq!(
            (
                phrase.contains("RUN OWNER CLEANUP"),
                phrase.contains("TRASH"),
                phrase.contains("DELETE"),
            ),
            (
                !owners.is_empty(),
                !deleted.is_empty() && cleanup.files == Action::Trash,
                !deleted.is_empty() && cleanup.files == Action::Permanent,
            ),
            "{case}: {phrase}"
        );
    }
}

/// Worktree-shaped trees have many directories, regular files, symlinks
/// (such as `node_modules/.pnpm`), versioned `vN` directories and Cargo
/// `CACHEDIR.TAG` build outputs. Raw cache inspection must read each
/// directory once, make no per-file or per-symlink metadata calls, and make
/// no shape-probe stats on directories that lack cleanable cache markers.
#[cfg(unix)]
#[test]
fn raw_inspection_reads_each_directory_once_without_entry_or_decoy_stats() {
    let fixture = Fixture::new();
    let root = fixture.env.home.join("worktrees");
    let mut dirs = 0_usize;
    std::fs::create_dir(&root).expect("root");
    dirs += 1;
    let outside = fixture.dir("outside-link-target");
    for branch in 0..8 {
        let wt = root.join(format!("wt-{branch}"));
        let nm = wt.join("node_modules");
        let pkg = nm.join("pkg");
        let vdir = nm.join(format!("v{branch}"));
        let vfiles = vdir.join("files");
        let target_dir = wt.join("target");
        let wheels_only = wt.join("wheels-only");
        let wheels = wheels_only.join("wheels");
        for d in [
            &wt,
            &nm,
            &pkg,
            &vdir,
            &vfiles,
            &target_dir,
            &wheels_only,
            &wheels,
        ] {
            std::fs::create_dir_all(d).expect("dir");
            dirs += 1;
        }
        std::fs::write(target_dir.join("CACHEDIR.TAG"), CARGO_TAG)
            .expect("cargo tag");
        for file in 0..10 {
            let p = pkg.join(format!("file-{file}.js"));
            std::fs::write(&p, b"module.exports = 1;\n").expect("file");
            std::os::unix::fs::symlink(
                &p,
                nm.join(format!("file-link-{file}")),
            )
            .expect("file symlink");
        }
        std::os::unix::fs::symlink(&outside, nm.join("dir-link"))
            .expect("dir symlink");
        std::os::unix::fs::symlink("missing-target", nm.join("dangling"))
            .expect("dangling symlink");
    }

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .expect("pool");
    let metrics = crate::removal::WalkMetrics::default();
    let results = pool.install(|| {
        inspect_raw_on_current_pool(
            &[target(&root)],
            &fixture.env,
            RAW_PREFLIGHT_ENTRIES,
            &metrics,
        )
    });
    assert_eq!(results, [Ok(())]);
    assert_eq!(
        metrics.dir_listings(),
        dirs,
        "expected 1 directory listing per directory ({dirs}), got {}",
        metrics.dir_listings()
    );
    assert!(
        metrics.entry_stats() <= 1,
        "expected at most 1 root stat (0 per file/symlink), got {}",
        metrics.entry_stats()
    );
    assert_eq!(
        metrics.shape_stats(),
        0,
        "expected 0 shape-probe stats on ordinary/decoy dirs, got {}",
        metrics.shape_stats()
    );
}

#[cfg(unix)]
fn real_directories_under(path: &Path) -> Vec<PathBuf> {
    let mut found = vec![];
    let mut pending = vec![path.to_owned()];
    while let Some(directory) = pending.pop() {
        if !std::fs::symlink_metadata(&directory)
            .is_ok_and(|meta| meta.is_dir())
        {
            continue;
        }
        for entry in std::fs::read_dir(&directory).expect("listing") {
            pending.push(entry.expect("entry").path());
        }
        found.push(directory);
    }
    found
}

/// Across random ordinary and decoy trees (nested directories, files,
/// symlinks, `vN/files`, Cargo `target` tags, `wheels`-only folders), raw
/// cache inspection obeys strict operation bounds independent of disk speed:
/// exactly one listing per directory, at most one stat per marked root, and
/// zero shape-probe stats.
#[cfg(unix)]
#[test]
fn raw_inspection_operation_bounds_hold_over_generated_trees() {
    const DECOYS: [Sign; 8] = [
        Sign::Pnpm,
        Sign::BareTag,
        Sign::CargoTarget,
        Sign::Venv,
        Sign::ToolCache,
        Sign::UvBucketOnly,
        Sign::TagDirectory,
        Sign::WheelsOnly,
    ];
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .expect("pool");
    for seed in seeds(32) {
        let rng = &mut Rng::new(seed);
        let fixture = Fixture::new();
        let outside = fixture.dir("outside/_cacache");
        let root = fixture.env.home.join(format!("tree-{seed:x}"));
        std::fs::create_dir(&root).expect("root");
        for branch in 0..count(rng, 2, 6) {
            let mut dir = root.join(format!("b-{branch}"));
            std::fs::create_dir(&dir).expect("branch");
            for depth in 0..count(rng, 0, 3) {
                dir = dir.join(format!("d-{depth}"));
                std::fs::create_dir(&dir).expect("nested");
                for file in 0..count(rng, 0, 4) {
                    let path = dir.join(format!("f-{file}"));
                    std::fs::write(&path, b"data").expect("file");
                    if rng.percent(50) {
                        std::os::unix::fs::symlink(
                            &path,
                            dir.join(format!("lf-{file}")),
                        )
                        .expect("file link");
                    }
                }
                if rng.percent(50) {
                    std::os::unix::fs::symlink(&outside, dir.join("ld"))
                        .expect("dir link");
                }
                if rng.percent(40) {
                    std::os::unix::fs::symlink("missing", dir.join("broken"))
                        .expect("dangling");
                }
                // A regular file named like a semver must not trigger Cypress probes.
                if rng.percent(35) {
                    std::fs::write(dir.join("14.1.0"), b"not a dir")
                        .expect("semver file");
                }
                if rng.percent(35) {
                    put(*pick(rng, &DECOYS), &dir, rng);
                }
            }
        }
        let expected_dirs = real_directories_under(&root);
        // Only genuine `x.y.z` directories (such as `.ruff_cache/0.8.4`)
        // may trigger Cypress probes (at most 2 stats each); every other
        // directory, file, symlink, `vN/files`, `wheels`-only or `CACHEDIR.TAG`
        // decoy must make 0 shape stats.
        let semver_dirs = expected_dirs
            .iter()
            .filter(|dir| {
                dir.file_name().and_then(|name| name.to_str()).is_some_and(
                    |name| {
                        let parts: Vec<_> = name.split('.').collect();
                        parts.len() == 3
                            && parts.iter().all(|part| {
                                !part.is_empty()
                                    && part.bytes().all(|b| b.is_ascii_digit())
                            })
                    },
                )
            })
            .count();
        let metrics = crate::removal::WalkMetrics::default();
        let results = pool.install(|| {
            inspect_raw_on_current_pool(
                &[target(&root)],
                &fixture.env,
                RAW_PREFLIGHT_ENTRIES,
                &metrics,
            )
        });
        assert_eq!(results, [Ok(())], "seed {seed}");
        assert_eq!(
            metrics.dir_listings(),
            expected_dirs.len(),
            "seed {seed}: expected {} listings, got {}",
            expected_dirs.len(),
            metrics.dir_listings()
        );
        assert!(
            metrics.entry_stats() <= 1,
            "seed {seed}: unexpected per-entry stats: {}",
            metrics.entry_stats()
        );
        assert!(
            metrics.shape_stats() <= semver_dirs * 2,
            "seed {seed}: unexpected decoy shape stats: {} (semver dirs: {semver_dirs})",
            metrics.shape_stats()
        );
    }
}

/// Single-worker and multi-worker cache inspection must agree with the
/// full-tree oracle on generated trees with cleanable caches, decoys,
/// symlinked layout markers, wide directories (>32 entries) and shared
/// selection bounds.
#[cfg(unix)]
#[test]
fn raw_inspection_agrees_between_one_and_many_workers() {
    let one = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .expect("pool(1)");
    let many = rayon::ThreadPoolBuilder::new()
        .num_threads(8)
        .build()
        .expect("pool(8)");
    for seed in seeds(48) {
        let rng = &mut Rng::new(seed);
        let fixture = Fixture::new();
        let outside = fixture.dir("outside/_cacache");
        let mut targets = Vec::new();
        let mut expected_clean = Vec::new();
        for mark in 0..count(rng, 1, 4) {
            let root = fixture.env.home.join(format!("m-{seed:x}-{mark}"));
            std::fs::create_dir(&root).expect("mark root");
            for branch in 0..count(rng, 1, 4) {
                let name = if rng.percent(20) {
                    (*pick(rng, &NAMES)).to_owned()
                } else {
                    format!("sub-{branch}")
                };
                // Isolate each branch under a unique `b-{branch}` parent so
                // repeated picks from `NAMES` (or case-colliding names like
                // `caches`/`Caches` on APFS) never collide on symlinks or
                // `CACHEDIR.TAG` file vs directory creation.
                let dir = root.join(format!("b-{branch}")).join(name);
                std::fs::create_dir_all(&dir).expect("branch");
                if rng.percent(35) {
                    put(*pick(rng, &SIGNS), &dir, rng);
                }
                if rng.percent(25) {
                    std::os::unix::fs::symlink(&outside, dir.join("ext-link"))
                        .expect("link");
                }
            }
            let has_cache =
                real_directories_under(&root).iter().any(|d| cleanable(d));
            expected_clean.push(!has_cache);
            targets.push(target(&root));
        }

        let r1 = one.install(|| {
            inspect_raw_on_current_pool(
                &targets,
                &fixture.env,
                RAW_PREFLIGHT_ENTRIES,
                &crate::removal::WalkMetrics::default(),
            )
        });
        let r8 = many.install(|| {
            inspect_raw_on_current_pool(
                &targets,
                &fixture.env,
                RAW_PREFLIGHT_ENTRIES,
                &crate::removal::WalkMetrics::default(),
            )
        });
        let ok1: Vec<bool> = r1.iter().map(Result::is_ok).collect();
        let ok8: Vec<bool> = r8.iter().map(Result::is_ok).collect();
        assert_eq!(ok1, expected_clean, "seed {seed} (1 worker): {r1:?}");
        assert_eq!(ok8, expected_clean, "seed {seed} (8 workers): {r8:?}");
    }

    // Also verify symlinked layout markers and wide directories (>32 entries).
    let fixture = Fixture::new();
    let real_wheels = fixture.dir("elsewhere/real-wheels");
    let real_tag = fixture.env.home.join("elsewhere/real-tag");
    std::fs::write(&real_tag, BARE_TAG).expect("tag");

    let linked_pip = fixture.env.home.join("linked-pip");
    std::fs::create_dir_all(linked_pip.join("http-v2")).expect("http-v2");
    std::os::unix::fs::symlink(&real_wheels, linked_pip.join("wheels"))
        .expect("wheels symlink");

    let wide_uv = fixture.env.home.join("wide-uv");
    std::fs::create_dir(&wide_uv).expect("wide-uv");
    for i in 0..50 {
        std::fs::write(wide_uv.join(format!("aaa-{i:03}.txt")), b"pad")
            .expect("pad");
    }
    std::fs::create_dir(wide_uv.join("wheels-v5")).expect("bucket");
    std::os::unix::fs::symlink(&real_tag, wide_uv.join("CACHEDIR.TAG"))
        .expect("tag symlink");

    for path in [&linked_pip, &wide_uv] {
        for pool in [&one, &many] {
            let results = pool.install(|| {
                inspect_raw_on_current_pool(
                    &[target(path)],
                    &fixture.env,
                    RAW_PREFLIGHT_ENTRIES,
                    &crate::removal::WalkMetrics::default(),
                )
            });
            assert!(
                results[0].is_err(),
                "{path:?} must be recognized as a relocated cache"
            );
        }
    }
}

/// Parallel cache inspection enforces tight shared selection bounds across
/// branching multi-worker selections, stops early once the bound is crossed,
/// and keeps per-target cache cancellation isolated so a cache refusal on an
/// earlier mark never suppresses checking later marks.
#[cfg(unix)]
#[test]
fn parallel_raw_inspection_enforces_shared_bounds_and_per_target_cancellation()
{
    let one = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .expect("pool(1)");
    let many = rayon::ThreadPoolBuilder::new()
        .num_threads(8)
        .build()
        .expect("pool(8)");

    // 1. Tight shared selection bounds across branching multi-mark trees:
    //    exact agreement with the total-entry oracle on both 1 and 8 workers.
    let fixture = Fixture::new();
    let mut targets = Vec::new();
    let mut sizes = Vec::new();
    for mark in 0..3 {
        let root = fixture.env.home.join(format!("branching-{mark}"));
        std::fs::create_dir(&root).expect("root");
        let mut entries = 1_usize;
        for branch in 0..6 {
            let dir = root.join(format!("b-{branch}"));
            std::fs::create_dir(&dir).expect("branch");
            entries += 1;
            for file in 0..20 {
                std::fs::write(dir.join(format!("f-{file}")), b"x")
                    .expect("file");
                entries += 1;
            }
        }
        sizes.push(entries);
        targets.push(target(&root));
    }
    let total: usize = sizes.iter().sum();
    for maximum in [
        0,
        sizes[0] - 1,
        sizes[0],
        sizes[0] + sizes[1] - 1,
        sizes[0] + sizes[1],
        total - 1,
        total,
    ] {
        let mut required = 0_usize;
        let expected: Vec<bool> = sizes
            .iter()
            .map(|&count| {
                required += count;
                required <= maximum
            })
            .collect();
        for (label, pool) in [("1 worker", &one), ("8 workers", &many)] {
            let metrics = crate::removal::WalkMetrics::default();
            let results = pool.install(|| {
                inspect_raw_on_current_pool(
                    &targets,
                    &fixture.env,
                    maximum,
                    &metrics,
                )
            });
            let actual: Vec<bool> = results.iter().map(Result::is_ok).collect();
            assert_eq!(
                actual, expected,
                "{label}, maximum={maximum}: {results:?}"
            );
            assert_eq!(metrics.open_dirs(), 0);
            for (ok, result) in expected.iter().zip(&results) {
                if !ok {
                    assert!(
                        result
                            .as_ref()
                            .expect_err("bound")
                            .contains("exceeded its bound"),
                        "{label}, maximum={maximum}: {result:?}"
                    );
                }
            }
        }
    }

    // 2. A relocated cache root holding more files than `BUDGET_BATCH` still
    //    reports the cache refusal (not just a bound error) when `maximum` is
    //    tight, and stops reading early instead of draining the whole folder.
    let cache_fixture = Fixture::new();
    let big_uv = cache_fixture.env.home.join("big-uv");
    std::fs::create_dir_all(big_uv.join("wheels-v5")).expect("bucket");
    std::fs::write(big_uv.join("CACHEDIR.TAG"), BARE_TAG).expect("tag");
    for i in 0..600 {
        std::fs::write(big_uv.join(format!("entry-{i:04}")), b"x")
            .expect("entry");
    }
    let metrics = crate::removal::WalkMetrics::default();
    let res = many.install(|| {
        inspect_raw_on_current_pool(
            &[target(&big_uv)],
            &cache_fixture.env,
            300,
            &metrics,
        )
    });
    assert!(res[0].is_err());
    assert_eq!(metrics.open_dirs(), 0);
    // Notice `target(&big_uv)` is caught by `recognize::inspection_with` on
    // the marked root itself, so test a *nested* relocated cache too:
    let wrapper = cache_fixture.env.home.join("wrapper");
    let nested_uv = wrapper.join("nested-uv");
    std::fs::create_dir_all(nested_uv.join("wheels-v5")).expect("bucket");
    std::fs::write(nested_uv.join("CACHEDIR.TAG"), BARE_TAG).expect("tag");
    for i in 0..600 {
        std::fs::write(nested_uv.join(format!("z-{i:04}")), b"x")
            .expect("entry");
    }
    let metrics = crate::removal::WalkMetrics::default();
    let res = many.install(|| {
        inspect_raw_on_current_pool(
            &[target(&wrapper)],
            &cache_fixture.env,
            300,
            &metrics,
        )
    });
    assert!(
        res[0].is_err(),
        "nested wide cache under tight bound must be refused"
    );
    assert!(
        metrics.entries_read() < 600,
        "must stop early near bound (read {})",
        metrics.entries_read()
    );
    assert_eq!(metrics.open_dirs(), 0);

    // 3. Per-target cancellation: a cache refusal inside branching mark 0 must
    //    cancel mark 0's sibling workers without suppressing mark 1 or mark 2.
    let multi = Fixture::new();
    let mark0 = multi.env.home.join("mark-0-with-cache");
    for branch in 0..8 {
        let dir = mark0.join(format!("b-{branch}"));
        std::fs::create_dir_all(&dir).expect("branch");
        std::fs::write(dir.join("file"), b"x").expect("file");
    }
    std::fs::create_dir_all(mark0.join("b-3/_cacache")).expect("cache");

    let mark1 = multi.env.home.join("mark-1-clean");
    for branch in 0..4 {
        let dir = mark1.join(format!("b-{branch}"));
        std::fs::create_dir_all(&dir).expect("clean branch");
        std::fs::write(dir.join("file"), b"x").expect("file");
    }

    let mark2 = multi.env.home.join("mark-2-with-cache");
    std::fs::create_dir_all(mark2.join("sub/ms-playwright"))
        .expect("playwright");

    let results = many.install(|| {
        inspect_raw_on_current_pool(
            &[target(&mark0), target(&mark1), target(&mark2)],
            &multi.env,
            RAW_PREFLIGHT_ENTRIES,
            &crate::removal::WalkMetrics::default(),
        )
    });
    assert!(
        results[0]
            .as_ref()
            .expect_err("mark 0 cache")
            .contains("npm package cache"),
        "{results:?}"
    );
    assert!(
        results[1].is_ok(),
        "mark 0 cancellation must not suppress clean mark 1: {results:?}"
    );
    assert!(
        results[2]
            .as_ref()
            .expect_err("mark 2 cache")
            .contains("Playwright"),
        "mark 0 cancellation must not skip cache in mark 2: {results:?}"
    );
}

/// Scaling probe (`n`, `2n`, `4n`): ancestor cache checks across many marks
/// sharing a directory prefix must stay O(depth), not O(marks * depth).
#[test]
fn raw_inspection_ancestor_work_is_independent_of_mark_count() {
    let fixture = Fixture::new();
    let deep = fixture.env.home.join("a/b/c/d/e/f/g/h");
    std::fs::create_dir_all(&deep).expect("deep prefix");
    let mut files = Vec::new();
    for i in 0..40 {
        let file = deep.join(format!("item-{i:02}.bin"));
        std::fs::write(&file, b"data").expect("file");
        files.push(target(&file));
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .expect("pool");
    let mut counts = Vec::new();
    for n in [10_usize, 20, 40] {
        let metrics = crate::removal::WalkMetrics::default();
        let res = pool.install(|| {
            inspect_raw_on_current_pool(
                &files[..n],
                &fixture.env,
                RAW_PREFLIGHT_ENTRIES,
                &metrics,
            )
        });
        assert!(res.iter().all(Result::is_ok));
        counts.push(metrics.ancestor_reads());
    }
    assert_eq!(
        counts[0], counts[1],
        "ancestor reads grew from n=10 to 20: {counts:?}"
    );
    assert_eq!(
        counts[0], counts[2],
        "ancestor reads grew with mark count (n=10,20,40): {counts:?}"
    );
    assert!(
        counts[0] > 0 && counts[0] <= 24,
        "expected O(depth) ancestor reads, got {counts:?}"
    );
}

/// External cancellation must fail closed (`RawRefusal::Blocked`, never `Ok`
/// or `RawRefusal::Cache`) and stop without listing the remaining tree.
#[test]
fn cancelled_raw_inspection_fails_closed_without_walking_tree() {
    let fixture = Fixture::new();
    let root = fixture.env.home.join("wide");
    for i in 0..32 {
        let dir = root.join(format!("d-{i:02}"));
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("leaf"), b"x").expect("leaf");
    }
    let second = fixture.env.home.join("second");
    std::fs::create_dir_all(&second).expect("second");
    let targets = [target(&root), target(&second)];

    let cancel = AtomicBool::new(true);
    let metrics = crate::removal::WalkMetrics::default();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .expect("pool");
    let results = pool.install(|| {
        inspect_raw_on_current_pool_cancellable(
            &targets,
            &fixture.env,
            RAW_PREFLIGHT_ENTRIES,
            &cancel,
            &metrics,
        )
    });
    assert_eq!(results.len(), 2);
    for result in &results {
        assert!(
            matches!(result, Err(RawRefusal::Blocked(_))),
            "cancelled inspection must fail closed as Blocked: {result:?}"
        );
    }
    assert_eq!(
        metrics.dir_listings(),
        0,
        "pre-cancelled inspection must not list any directory"
    );
    assert_eq!(
        metrics.ancestor_reads(),
        0,
        "pre-cancelled inspection must not read ancestors"
    );
}

/// Width can grow independently of the number of children buffered or
/// scheduled. Compare both walkers to the directory count on disk.
#[test]
fn raw_inspection_bounds_pending_directories_as_width_grows() {
    type Inspect = fn(
        &Target,
        &Caches<'_>,
        &AtomicUsize,
        usize,
        &AtomicBool,
        &WalkMetrics,
        bool,
    ) -> Result<(), WalkError>;
    let backends: [(&str, Inspect); 2] = [
        ("native", inspect_raw_tree),
        ("portable", inspect_raw_tree_portable),
    ];
    for workers in [1, 4] {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .expect("pool");
        let mut peaks = Vec::new();
        for width in [16, 32, 64] {
            let fixture = Fixture::new();
            let root = fixture.env.home.join("wide");
            std::fs::create_dir(&root).unwrap();
            for index in 0..width {
                let child = root.join(format!("branch-{index}"));
                std::fs::create_dir(&child).unwrap();
                std::fs::write(child.join("payload"), b"ordinary").unwrap();
            }
            let directories = 1 + std::fs::read_dir(&root).unwrap().count();
            let caches = Caches::all_configured(&fixture.env);
            for (backend, inspect) in backends {
                let metrics = WalkMetrics::new();
                pool.install(|| {
                    inspect(
                        &target(&root),
                        &caches,
                        &AtomicUsize::new(0),
                        RAW_PREFLIGHT_ENTRIES,
                        &AtomicBool::new(false),
                        &metrics,
                        true,
                    )
                })
                .expect("ordinary directory tree");
                assert_eq!(metrics.dir_listings(), directories);
                peaks.push((
                    width,
                    backend,
                    metrics.peak_buffered_dirs(),
                    metrics.peak_queued_dirs(),
                ));
            }
        }
        eprintln!("{workers} workers: {peaks:?}");
        for (width, backend, buffered, queued) in peaks {
            assert!(
                buffered <= 2,
                "{backend}, width {width}: {buffered} buffered"
            );
            assert!(
                queued <= 2 * (workers - 1),
                "{backend}, width {width}: {queued} jobs queued on {workers} workers"
            );
        }
    }
}

/// The portable parallel tree walker (used in production on Windows) must
/// match the cleanable-cache oracle across generated trees, respect selection
/// bounds, stop on cancellation, and avoid decoy shape stats.
#[test]
fn portable_raw_tree_walk_matches_oracle_and_bounds() {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .expect("pool");
    for seed in seeds(16) {
        let mut rng = Rng::new(seed);
        let fixture = Fixture::new();
        let selected = fixture.env.home.join("portable");
        std::fs::create_dir(&selected).expect("selected");
        let caches = Caches::all_configured(&fixture.env);
        let mut expected_cache = false;

        for branch in 0..count(&mut rng, 2, 6) {
            let dir = selected.join(format!("b-{branch}"));
            std::fs::create_dir(&dir).expect("branch");
            for file in 0..count(&mut rng, 1, 6) {
                std::fs::write(dir.join(format!("f-{file}")), b"x")
                    .expect("file");
            }
            match count(&mut rng, 0, 5) {
                0 => {
                    // Decoy: Cargo target CACHEDIR.TAG without uv bucket.
                    std::fs::write(dir.join("CACHEDIR.TAG"), b"tag")
                        .expect("tag");
                }
                1 => {
                    // Decoy: pnpm v3/files (not cleanable).
                    std::fs::create_dir_all(dir.join("v3/files"))
                        .expect("pnpm");
                }
                2 if !expected_cache => {
                    // Real relocated pip cache.
                    std::fs::create_dir(dir.join("wheels")).expect("wheels");
                    std::fs::create_dir(dir.join("http-v2")).expect("http-v2");
                    expected_cache = true;
                }
                3 if !expected_cache => {
                    // Real relocated uv cache.
                    std::fs::write(dir.join("CACHEDIR.TAG"), b"tag")
                        .expect("tag");
                    std::fs::create_dir(dir.join("wheels-v5"))
                        .expect("uv bucket");
                    expected_cache = true;
                }
                _ => {}
            }
        }

        let visited = AtomicUsize::new(0);
        let cancel = AtomicBool::new(false);
        let metrics = crate::removal::WalkMetrics::default();
        let result = pool.install(|| {
            inspect_raw_tree_portable(
                &target(&selected),
                &caches,
                &visited,
                RAW_PREFLIGHT_ENTRIES,
                &cancel,
                &metrics,
                true,
            )
        });
        assert_eq!(
            matches!(result, Err(WalkError::Visitor(_))),
            expected_cache,
            "seed {seed}: {result:?}"
        );
        if !expected_cache {
            assert!(result.is_ok(), "seed {seed}: {result:?}");
            assert_eq!(
                metrics.entry_stats(),
                1,
                "seed {seed}: portable walk should only stat the root target"
            );
            assert!(
                metrics.entries_read() > 0,
                "seed {seed}: portable walk must read directory entries"
            );
            assert_eq!(
                metrics.shape_stats(),
                0,
                "seed {seed}: decoys must not trigger shape stats"
            );
        }

        // Bound enforcement: bound of 2 refuses any multi-entry tree.
        let visited = AtomicUsize::new(0);
        let metrics = crate::removal::WalkMetrics::default();
        let bounded = pool.install(|| {
            inspect_raw_tree_portable(
                &target(&selected),
                &caches,
                &visited,
                2,
                &cancel,
                &metrics,
                true,
            )
        });
        assert!(
            matches!(bounded, Err(WalkError::Bound(_) | WalkError::Visitor(_))),
            "seed {seed}: expected Bound or Visitor, got {bounded:?}"
        );
        assert!(
            metrics.entries_read() <= 2,
            "seed {seed}: bounded walk read {} entries past bound 2",
            metrics.entries_read()
        );

        // External cancel stops immediately with WalkError::Cancelled.
        let cancel = AtomicBool::new(true);
        let visited = AtomicUsize::new(0);
        let metrics = crate::removal::WalkMetrics::default();
        let cancelled = pool.install(|| {
            inspect_raw_tree_portable(
                &target(&selected),
                &caches,
                &visited,
                RAW_PREFLIGHT_ENTRIES,
                &cancel,
                &metrics,
                true,
            )
        });
        assert_eq!(cancelled, Err(WalkError::Cancelled));
        assert_eq!(metrics.dir_listings(), 0);
    }
}

/// A removal is held back exactly when Cache cleanup has something better:
/// the owner's command for that mark, or the folder inside it to mark for
/// one. The model is where the owner's configured cache really is.
#[test]
fn a_held_removal_always_has_an_owner_command_to_go_to() {
    const PLACES: [&str; 3] = [
        ".cache/pip",
        "project/run/home/.cache/pip",
        "project/vendor/relocated",
    ];
    const SELECTED: [&str; 7] = [
        ".cache",
        ".cache/pip",
        ".cache/pip/wheels",
        "project",
        "project/run/home/.cache/pip",
        "project/vendor/relocated/http-v2",
        "project/src",
    ];
    let fixture = Fixture::new();
    for place in PLACES {
        for name in ["wheels", "http-v2"] {
            fixture.dir(&format!("{place}/{name}"));
        }
    }
    fixture.dir("project/src");
    let elsewhere = fixture.dir("elsewhere");
    let places = PLACES.map(|place| fixture.env.home.join(place));
    for cache in places.iter().chain([&elsewhere]) {
        for (name, version) in [
            ("pip", "pip 25.0"),
            ("pip", "pip 21.2.4"),
            ("missing", "pip 25.0"),
        ] {
            let usable = name == "pip" && version == "pip 25.0";
            let probe = fixture.probe(name, version, cache);
            for selected in SELECTED {
                let at = format!("{selected}, {name} {version}, {cache:?}");
                let selected = fixture.env.home.join(selected);
                let marked = [target(&selected)];
                let held = check_raw_asking(&marked, &fixture, &probe);
                let expected = usable
                    && (selected.starts_with(cache)
                        || cache.starts_with(&selected));
                assert_eq!(held.is_err(), expected, "{at}: {held:?}");
                let prepared = prepare_with(
                    &marked,
                    &fixture.root,
                    fixture.env.clone(),
                    &mut probe.clone(),
                )
                .expect("proposals");
                let proposal = &prepared.proposals[0];
                let names_folder =
                    proposal.issue.as_ref().is_some_and(|issue| {
                        issue.problem == Problem::NoCommand
                            && issue.detail.contains(&format!("{cache:?}"))
                    });
                assert_eq!(
                    !proposal.operations.is_empty() || names_folder,
                    expected,
                    "{at}: {:?}",
                    proposal.issue
                );
            }
        }
    }
}

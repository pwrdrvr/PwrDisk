//! The guard and Cache cleanup answer the same question: would an
//! installed owner clean this? These check their agreement on generated
//! trees, the guard's concurrency under a controlled schedule, and how the
//! number of owner queries grows. `PWRDISK_SEED=<seed>` replays a tree.

use std::sync::mpsc;
use std::time::Duration;

use super::properties::{pick, seeds};
use super::*;
use crate::test_rng::Rng;

/// Several installed owners at once, each with its version and root.
#[derive(Clone, Default)]
struct Installed {
    executable: PathBuf,
    /// By executable: the version it prints and its configured root.
    owners: BTreeMap<&'static str, (&'static str, PathBuf)>,
    queries: usize,
    asked: String,
}

impl Probe for Installed {
    fn executable(
        &mut self,
        name: &str,
        _: &Environment,
    ) -> Result<PathBuf, Issue> {
        name.clone_into(&mut self.asked);
        if self.owners.contains_key(name) {
            Ok(self.executable.clone())
        } else {
            Err(Issue::new(Problem::NotFound, format!("no {name}")))
        }
    }

    fn output(
        &mut self,
        command: &Command,
        _: &Environment,
    ) -> Result<String, String> {
        self.queries += 1;
        let (version, root) = &self.owners[self.asked.as_str()];
        if command.arguments.iter().any(|arg| arg.contains("version")) {
            Ok((*version).to_owned())
        } else {
            Ok(root.to_str().expect("UTF-8").to_owned())
        }
    }
}

/// Make `path` a cache of `owner`, by its own name or by its layout.
fn lay_out(path: &Path, owner: Owner) {
    let directories: &[&str] = match owner {
        Owner::Pip => &["wheels", "http-v2"],
        Owner::Uv => &["wheels-v5"],
        Owner::Cypress => &["15.0.0/Cypress.app"],
        Owner::Pnpm => &["v10/files"],
        _ => &["content"],
    };
    for directory in directories {
        std::fs::create_dir_all(path.join(directory)).expect("layout");
    }
    if owner == Owner::Uv {
        std::fs::write(path.join("CACHEDIR.TAG"), "Signature").expect("tag");
    }
}

/// A generated home: caches of every kind nested in plain folders and in
/// each other, and owners configured for some of them, or for none.
struct Generated {
    fixture: Fixture,
    installed: Installed,
    /// Every cache made, whoever it belongs to.
    caches: Vec<(Owner, PathBuf)>,
    /// Every folder made, any of which can be marked.
    folders: Vec<PathBuf>,
}

impl Generated {
    fn new(seed: u64) -> Self {
        let rng = &mut Rng::new(seed);
        let fixture = Fixture::new();
        let mut caches = Vec::new();
        // Half of them all sit in npx's default cache, recognized by where
        // it is as well as by its name.
        let base = if rng.percent(50) {
            let npx = fixture.dir(".npm/_npx");
            caches.push((Owner::Npx, npx.clone()));
            npx
        } else {
            fixture.dir("base")
        };
        let mut folders = vec![base];
        for index in 0..10 {
            let parent = pick(rng, &folders).clone();
            let owner = *pick(
                rng,
                &[
                    None,
                    None,
                    Some(Owner::Npm),
                    Some(Owner::Npx),
                    Some(Owner::Pip),
                    Some(Owner::Uv),
                    Some(Owner::Cypress),
                    Some(Owner::Pnpm),
                ],
            );
            let folder = parent.join(match owner {
                Some(Owner::Npm) => "_cacache".to_owned(),
                Some(Owner::Npx) => "_npx".to_owned(),
                _ => format!("d{index}"),
            });
            if folders.contains(&folder) {
                continue;
            }
            std::fs::create_dir_all(&folder).expect("folder");
            if let Some(owner) = owner {
                lay_out(&folder, owner);
                caches.push((owner, folder.clone()));
            }
            folders.push(folder);
        }
        let mut installed = Installed {
            executable: fixture.executable.clone(),
            ..Installed::default()
        };
        for (name, owners, versions) in [
            (
                "npm",
                &[Owner::Npm, Owner::Npx][..],
                ["11.6.2", "10.9.0", "8.0.0"],
            ),
            (
                "pip",
                &[Owner::Pip][..],
                ["pip 25.0", "pip 24.0", "pip 9.0"],
            ),
            (
                "uv",
                &[Owner::Uv][..],
                ["uv 0.11.0", "uv 0.11.3", "uv 0.4.0"],
            ),
            (
                "cypress",
                &[Owner::Cypress][..],
                ["15.0.0", "14.0.0", "9.0.0"],
            ),
        ] {
            if rng.percent(20) {
                continue;
            }
            let own: Vec<_> = caches
                .iter()
                .filter(|(owner, _)| owners.contains(owner))
                .map(|(_, path)| path.clone())
                .collect();
            let root = if own.is_empty() || rng.percent(20) {
                fixture.env.home.join("elsewhere").join(name)
            } else if name == "npm" {
                // npm reports the folder its two caches sit in.
                pick(rng, &own).parent().expect("parent").to_owned()
            } else {
                pick(rng, &own).clone()
            };
            installed.owners.insert(name, (*pick(rng, &versions), root));
        }
        Self {
            fixture,
            installed,
            caches,
            folders,
        }
    }

    /// The model: the caches an installed, supported owner is configured
    /// for, from what was generated rather than from what is recognized.
    fn cleanable(&self) -> Vec<PathBuf> {
        self.caches
            .iter()
            .filter(|(owner, path)| {
                let (name, supported, scope): (_, &[&str], _) = match owner {
                    Owner::Npm => ("npm", &["11.6.2", "10.9.0"], "_cacache"),
                    Owner::Npx => ("npm", &["11.6.2"], "_npx"),
                    Owner::Pip => ("pip", &["pip 25.0", "pip 24.0"], ""),
                    Owner::Uv => ("uv", &["uv 0.11.0", "uv 0.11.3"], ""),
                    Owner::Cypress => ("cypress", &["15.0.0", "14.0.0"], ""),
                    _ => return false,
                };
                self.installed.owners.get(name).is_some_and(
                    |(version, root)| {
                        supported.contains(version) && *path == root.join(scope)
                    },
                )
            })
            .map(|(_, path)| path.clone())
            .collect()
    }

    fn held(&self, marked: &Path) -> Result<(), String> {
        let environment = &self.fixture.env;
        let caches = Caches::answered_by(environment, |owner| {
            configured(owner, environment, &mut self.installed.clone())
                .ok()
                .map(|configured| configured.scope)
        });
        check_raw_among(&[target(marked)], caches, &AtomicBool::new(false))
    }
}

/// A mark is held back exactly when an owner would clean a cache around or
/// inside it, and then Cache cleanup offers that owner's command or names
/// the folder it is for. Caches nest: npx installs whole projects, and a
/// copied cache can hold a configured one.
#[test]
fn cleanup_offers_something_for_every_held_mark_in_nested_caches() {
    let (mut held_marks, mut free_marks, mut nested, mut too_deep) =
        (0, 0, 0, 0);
    for seed in seeds(60) {
        let generated = Generated::new(seed);
        let cleanable = generated.cleanable();
        for marked in &generated.folders {
            let at = format!("seed {seed}, {marked:?}, {cleanable:?}");
            let around: Vec<_> = cleanable
                .iter()
                .filter(|cache| marked.starts_with(cache))
                .collect();
            let inside: Vec<_> = cleanable
                .iter()
                .filter(|cache| cache.starts_with(marked))
                .collect();
            let expected = !around.is_empty() || !inside.is_empty();
            // Inside an inspection-only owner's folder, others are asked
            // only for a cache the bounded disclosure walk finds.
            let deep = !inside.is_empty()
                && recognize::hinted(marked, &generated.fixture.env)
                    .is_some_and(|(owner, _)| owner.unsupported().is_some())
                && inside.iter().all(|cache| {
                    let below = cache.strip_prefix(marked).expect("inside");
                    below.components().count() > 3
                });
            let held = generated.held(marked);
            assert_eq!(held.is_err(), expected, "{at}: {held:?}");
            nested += usize::from(around.len() > 1);
            if expected {
                held_marks += 1;
            } else {
                free_marks += 1;
            }

            let prepared = prepare_with(
                &[target(marked)],
                &generated.fixture.root,
                generated.fixture.env.clone(),
                &mut generated.installed.clone(),
            )
            .expect("proposals");
            let proposal = &prepared.proposals[0];
            let scopes: Vec<_> = proposal
                .operations
                .iter()
                .map(|index| &prepared.operations[*index].scope)
                .collect();
            let said = proposal
                .issue
                .as_ref()
                .map_or("", |issue| issue.detail.as_str());
            // npm's whole root with an npx cache this npm cannot clean:
            // refused, naming the folder to select instead.
            let half_npm = said.contains("Select _cacache explicitly")
                && marked.join("_npx").is_dir()
                && !cleanable.contains(&marked.join("_npx"));
            if half_npm {
                assert!(cleanable.contains(&marked.join("_cacache")), "{at}");
            } else if !around.is_empty() {
                assert!(!scopes.is_empty(), "{at}: no command, {said}");
                assert!(
                    // Marking npm's own root is its documented wrapper
                    // case: the commands are for the caches right inside.
                    scopes.iter().all(|scope| marked.starts_with(scope)
                        || (scope.parent() == Some(marked.as_path())
                            && (scope.ends_with("_cacache")
                                || scope.ends_with("_npx")))),
                    "{at}: {scopes:?} is not around the mark"
                );
                let innermost = around
                    .iter()
                    .max_by_key(|cache| cache.components().count())
                    .expect("around");
                assert!(
                    scopes.iter().all(|scope| scope.starts_with(innermost)),
                    "{at}: {scopes:?} is wider than {innermost:?}"
                );
                let owners = &prepared.operations[proposal.operations[0]];
                assert_eq!(proposal.owner, Some(owners.owner), "{at}");
            } else if deep && scopes.is_empty() {
                // Still offered Delete files; see `deep`.
                too_deep += 1;
            } else if !inside.is_empty() && scopes.is_empty() {
                assert!(
                    inside
                        .iter()
                        .any(|cache| said.contains(&format!("{cache:?}"))),
                    "{at}: does not name the cache inside, {said}"
                );
            } else if !expected {
                assert!(scopes.is_empty(), "{at}: {scopes:?}");
            }
        }
    }
    assert!(held_marks > 50, "only {held_marks} held marks");
    assert!(free_marks > 50, "only {free_marks} free marks");
    assert!(nested > 0, "no mark was in two cleanable caches");
    assert!(
        too_deep * 20 < held_marks,
        "{too_deep} of {held_marks} skipped"
    );
}

/// Scaling: owners are asked once per check, not once per mark. Each query
/// starts a CLI, and npm's takes a good part of a second.
#[test]
fn owner_queries_do_not_grow_with_the_number_of_marks() {
    let fixture = Fixture::new();
    let mut counts = Vec::new();
    for marks in [4, 8, 16] {
        let targets: Vec<_> = (0..marks)
            .map(|index| {
                let plain = format!("n{marks}/{index}/project");
                let copy = format!("n{marks}/{index}/copy/_cacache");
                target(&fixture.dir(if index % 2 == 0 {
                    &plain
                } else {
                    &copy
                }))
            })
            .collect();
        let elsewhere = fixture.env.home.join("elsewhere");
        let mut installed = Installed {
            executable: fixture.executable.clone(),
            owners: [
                ("npm", ("11.6.2", elsewhere.clone())),
                ("pip", ("pip 25.0", elsewhere.clone())),
                ("uv", ("uv 0.11.0", elsewhere)),
            ]
            .into(),
            ..Installed::default()
        };
        prepare_with(
            &targets,
            &fixture.root,
            fixture.env.clone(),
            &mut installed,
        )
        .expect("proposals");
        counts.push(installed.queries);
    }
    // A version and a root from each of npm, npx, pip and uv.
    assert_eq!(counts, [8, 8, 8], "queries for 4, 8 and 16 marks");
}

/// An owner that would refuse to clean its own cache right now says
/// nothing about a folder that cache has nothing to do with.
#[test]
fn a_refusal_about_another_cache_is_not_a_marks_answer() {
    let mut fixture = Fixture::new();
    fixture
        .env
        .variables
        .insert("UV_LINK_MODE".into(), "symlink".into());
    let own = fixture.dir("real/uv");
    let copy = fixture.dir("project/uv-copy");
    lay_out(&own, Owner::Uv);
    lay_out(&copy, Owner::Uv);
    for (marked, problem) in [
        (&own, Problem::Refused),
        (&copy, Problem::NotConfiguredCache),
    ] {
        let issue = owner_issue(prepare_with(
            &[target(marked)],
            &fixture.root,
            fixture.env.clone(),
            &mut fixture.probe("uv", "uv 0.11.0", &own),
        ));
        assert_eq!(issue.problem, problem, "{marked:?}: {}", issue.detail);
    }
}

/// uv's cache is in npx's, and uv will not clean it while environments
/// link into it. npx's command would, so it is no way around that.
#[test]
fn a_refusal_is_not_answered_with_a_wider_command() {
    let mut fixture = Fixture::new();
    fixture
        .env
        .variables
        .insert("UV_LINK_MODE".into(), "symlink".into());
    let uv = fixture.dir("npm/_npx/project/uv");
    lay_out(&uv, Owner::Uv);
    let mut installed = Installed {
        executable: fixture.executable.clone(),
        owners: [
            ("npm", ("11.6.2", fixture.env.home.join("npm"))),
            ("uv", ("uv 0.11.0", uv.clone())),
        ]
        .into(),
        ..Installed::default()
    };
    let prepared = prepare_with(
        &[target(&uv)],
        &fixture.root,
        fixture.env.clone(),
        &mut installed,
    )
    .expect("proposal");
    assert!(prepared.operations.is_empty(), "{:?}", prepared.operations);
    let issue = prepared.proposals[0].issue.as_ref().expect("uv refuses");
    assert_eq!(issue.problem, Problem::Refused, "{}", issue.detail);
}

/// Every order of the owner's answer and a cancellation, with workers
/// already waiting on that answer. The owner is asked once, a confirmed
/// cache is always held, and a cancelled check never reads as a pass.
#[test]
fn workers_waiting_on_one_owner_agree_under_every_schedule() {
    let fixture = Fixture::new();
    let copies = fixture.dir("copies");
    for index in 0..16 {
        fixture.dir(&format!("copies/{index}/_cacache"));
    }
    for confirms in [false, true] {
        for cancels in [false, true] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(4)
                .build()
                .expect("pool");
            let cancel = AtomicBool::new(false);
            let asked = AtomicUsize::new(0);
            let (started, start) = mpsc::sync_channel(1);
            let (answer, answers) = mpsc::sync_channel(1);
            let answers = std::sync::Mutex::new(answers);
            let ask = |_| {
                asked.fetch_add(1, Ordering::Relaxed);
                started.send(()).expect("driver");
                answers
                    .lock()
                    .expect("answers")
                    .recv_timeout(Duration::from_secs(20))
                    .expect("the driver answers")
            };
            let result = std::thread::scope(|scope| {
                let check = scope.spawn(|| {
                    pool.install(|| {
                        raw_inspections_with(
                            &[target(&copies)],
                            Caches::answered_by(&fixture.env, ask),
                            RAW_PREFLIGHT_ENTRIES,
                            &cancel,
                            &WalkMetrics::new(),
                            true,
                        )
                        .collect::<Vec<_>>()
                        .remove(0)
                    })
                });
                // The question is open: other workers can only wait on it.
                start
                    .recv_timeout(Duration::from_secs(20))
                    .expect("an owner was asked");
                cancel.store(cancels, Ordering::Relaxed);
                answer.send(confirms.then(PathBuf::new)).expect("worker");
                check.join().expect("no worker deadlocks")
            });
            let at = format!("confirms {confirms}, cancels {cancels}");
            assert_eq!(asked.into_inner(), 1, "{at}");
            match (confirms, cancels) {
                (false, false) => assert_eq!(result, Ok(()), "{at}"),
                (true, false) => assert!(
                    matches!(result, Err(RawRefusal::Cache(_))),
                    "{at}: {result:?}"
                ),
                (_, true) => assert!(result.is_err(), "{at}: {result:?}"),
            }
        }
    }
}

/// Real processes: leaving Review while an owner's CLI hangs ends the
/// query with it, rather than holding the walk's workers until it times out.
#[cfg(unix)]
#[test]
fn cancelling_stops_a_hanging_owner_query() {
    use std::os::unix::fs::PermissionsExt as _;

    let mut fixture = Fixture::new();
    let project = fixture.dir("project");
    lay_out(&fixture.dir("project/copy"), Owner::Pip);
    let bin = fixture.root.join("bin");
    std::fs::create_dir(&bin).expect("bin");
    let pip = bin.join("pip");
    let started = fixture.root.join("started");
    std::fs::write(
        &pip,
        format!(
            "#!/bin/sh\n: > '{}'\nexec /bin/sleep 30\n",
            started.display()
        ),
    )
    .expect("pip");
    std::fs::set_permissions(&pip, std::fs::Permissions::from_mode(0o755))
        .expect("executable");
    fixture
        .env
        .variables
        .insert("PATH".into(), bin.to_str().expect("bin").into());
    let cancel = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        let check = scope.spawn(|| {
            check_raw_among(
                &[target(&project)],
                Caches::new(&fixture.env, &cancel),
                &cancel,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(8);
        while !started.exists() {
            assert!(Instant::now() < deadline, "pip was never asked");
            std::thread::sleep(Duration::from_millis(5));
        }
        let cancelled = Instant::now();
        cancel.store(true, Ordering::Relaxed);
        let result = check.join().expect("check");
        // The query's own timeout is ten seconds.
        assert!(cancelled.elapsed() < Duration::from_secs(5), "kept waiting");
        result
    });
    assert!(result.is_err(), "a cancelled check is not a pass");
}

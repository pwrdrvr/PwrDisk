//! Cheap recognition of tool caches. A path goes to Cache cleanup only
//! when it is positively one PwrDisk can clean better than by deleting
//! it: a cache whose owner command has an adapter here. A name such as
//! `cache`, a cache tag or a regenerable hatch is not that, and never
//! holds a removal back. The owner's own query must still confirm a root
//! before a command can act on it.

use std::path::{Path, PathBuf};

use super::{Environment, Owner};

/// Where each owner keeps its cache by default or as configured.
pub(super) fn roots(env: &Environment) -> Vec<(Owner, PathBuf)> {
    let cache = env
        .variables
        .get("XDG_CACHE_HOME")
        .map_or_else(|| env.home.join(".cache"), PathBuf::from);
    let library = env.home.join("Library/Caches");
    let mut roots = vec![
        (Owner::Npm, env.home.join(".npm/_cacache")),
        (Owner::Npx, env.home.join(".npm/_npx")),
        (Owner::Uv, cache.join("uv")),
        (Owner::Pip, cache.join("pip")),
        (Owner::Pip, library.join("pip")),
        (Owner::Cypress, cache.join("Cypress")),
        (Owner::Cypress, library.join("Cypress")),
        (Owner::Pnpm, env.home.join(".local/share/pnpm/store")),
        (Owner::Pnpm, env.home.join("Library/pnpm/store")),
        (Owner::Pnpm, env.home.join(".pnpm/store")),
        (Owner::Pnpm, cache.join("pnpm")),
        (Owner::Pnpm, library.join("pnpm")),
        (Owner::Pnpm, env.home.join(".pnpm-cache")),
        (Owner::Homebrew, library.join("Homebrew")),
        (Owner::Homebrew, cache.join("Homebrew")),
        (Owner::Playwright, cache.join("ms-playwright")),
        (Owner::Playwright, library.join("ms-playwright")),
        // Puppeteer does not consult XDG_CACHE_HOME for its default.
        (Owner::Puppeteer, env.home.join(".cache/puppeteer")),
        // Retain the earlier conservative hint for relocated caches too.
        (Owner::Puppeteer, cache.join("puppeteer")),
    ];
    if let Some(local) = env.variables.get("LOCALAPPDATA") {
        let local = PathBuf::from(local);
        roots.extend([
            (Owner::Npm, local.join("npm-cache/_cacache")),
            (Owner::Npx, local.join("npm-cache/_npx")),
            (Owner::Uv, local.join("uv/cache")),
            (Owner::Pip, local.join("pip/Cache")),
            (Owner::Playwright, local.join("ms-playwright")),
            (Owner::Pnpm, local.join("pnpm/store")),
            (Owner::Pnpm, local.join("pnpm-cache")),
        ]);
    }
    // pnpm's data/store and metadata/dlx cache are independent settings.
    // These are refusal hints, never a store-prune scope or permission to
    // touch PNPM_HOME's installed tools and runtimes.
    for (key, suffix) in
        [("PNPM_HOME", "store"), ("XDG_DATA_HOME", "pnpm/store")]
    {
        if let Some(value) = env.variables.get(key) {
            let root = PathBuf::from(value);
            if root.is_absolute() {
                roots.push((Owner::Pnpm, root.join(suffix)));
            }
        }
    }
    for (key, owner) in [
        ("UV_CACHE_DIR", Owner::Uv),
        ("PIP_CACHE_DIR", Owner::Pip),
        ("CYPRESS_CACHE_FOLDER", Owner::Cypress),
        ("HOMEBREW_CACHE", Owner::Homebrew),
        ("PLAYWRIGHT_BROWSERS_PATH", Owner::Playwright),
        ("npm_config_playwright_browsers_path", Owner::Playwright),
        (
            "npm_package_config_playwright_browsers_path",
            Owner::Playwright,
        ),
        ("PUPPETEER_CACHE_DIR", Owner::Puppeteer),
    ] {
        if let Some(value) = env.variables.get(key) {
            let root = PathBuf::from(value);
            if root.is_absolute() {
                roots.push((owner, root));
            }
        }
    }
    for key in ["npm_config_cache", "NPM_CONFIG_CACHE"] {
        if let Some(root) = env.variables.get(key) {
            roots.push((Owner::Npm, PathBuf::from(root).join("_cacache")));
            roots.push((Owner::Npx, PathBuf::from(root).join("_npx")));
        }
    }
    roots
}

/// The owner a cache directory's own name gives away, wherever it is.
fn named_owner(directory: &Path) -> Option<Owner> {
    match directory.file_name()?.to_str()? {
        "_cacache" => Some(Owner::Npm),
        "_npx" => Some(Owner::Npx),
        ".pnpm-store" => Some(Owner::Pnpm),
        "ms-playwright" => Some(Owner::Playwright),
        _ => None,
    }
}

/// The owner whose cache holds `path`, and that cache's root: a default
/// or configured root, or a directory named the way only that owner
/// names it. Every owner, for Cache cleanup's proposals.
pub(super) fn owner(
    path: &Path,
    env: &Environment,
) -> Option<(Owner, PathBuf)> {
    roots(env)
        .into_iter()
        .find(|(_, root)| path.starts_with(root))
        .or_else(|| {
            path.ancestors().find_map(|root| {
                named_owner(root).map(|owner| (owner, root.to_owned()))
            })
        })
}

/// The standard cache directory tag (<https://bford.info/cachedir/>).
const TAG: &str = "CACHEDIR.TAG";

/// One of the versioned buckets uv keeps at its cache root, such as
/// `wheels-v5` or `archive-v0`. Old bucket versions are accepted too: a
/// cache an older uv wrote is still uv's.
fn uv_bucket(name: &str) -> bool {
    const STEMS: [&str; 12] = [
        "archive",
        "binaries",
        "builds",
        "built-wheels",
        "environments",
        "flat-index",
        "git",
        "interpreter",
        "python",
        "sdists",
        "simple",
        "wheels",
    ];
    name.rsplit_once("-v").is_some_and(|(stem, version)| {
        STEMS.contains(&stem)
            && !version.is_empty()
            && version.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// The owner a directory's own layout gives away, wherever it was moved.
///
/// A cache tag on its own is not an owner. Cargo tags every `target`
/// directory and `~/.cargo/registry`, virtualenv and uv tag each `.venv`,
/// and ruff, pytest and mypy tag their project caches: all of it is the
/// writer's to rebuild, by the tag's own definition, and none of it has
/// an owner command to run. Of the supported owners only uv writes the
/// tag, so a tag counts when uv's buckets sit beside it.
pub(super) fn shape_owner(root: &Path) -> Option<Owner> {
    shapes(root).into_iter().next()
}

/// Every owner whose layout `root` has. A directory can match more than
/// one, and one PwrDisk has no command for must not hide one it has.
fn shapes(root: &Path) -> Vec<Owner> {
    let names = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .take(32)
        .filter_map(Result::ok)
        .map(|entry| entry.file_name());
    shapes_with(
        names,
        |path| root.join(path).is_dir(),
        |path| root.join(path).is_file(),
    )
}

fn shapes_with(
    names: impl Iterator<Item = std::ffi::OsString>,
    is_dir: impl Fn(&Path) -> bool,
    is_file: impl Fn(&Path) -> bool,
) -> Vec<Owner> {
    let mut found = Vec::new();
    if is_dir(Path::new("wheels"))
        && (is_dir(Path::new("http-v2")) || is_dir(Path::new("http")))
    {
        found.push(Owner::Pip);
    }
    // Versioned stores and binary caches can be relocated to arbitrary
    // names. Only a bounded immediate listing is used for recognition.
    let tagged = is_file(Path::new(TAG));
    for name in names {
        let path = Path::new(&name);
        let Some(name) = name.to_str() else {
            continue;
        };
        if tagged && uv_bucket(name) && is_dir(path) {
            found.push(Owner::Uv);
        }
        if name.strip_prefix('v').is_some_and(|version| {
            !version.is_empty()
                && version.bytes().all(|byte| byte.is_ascii_digit())
        }) && is_dir(&path.join("files"))
        {
            found.push(Owner::Pnpm);
        }
        if is_cypress_version(name)
            && (is_dir(&path.join("Cypress.app"))
                || is_file(&path.join("Cypress/Cypress")))
        {
            found.push(Owner::Cypress);
        }
    }
    found
}

fn is_cypress_version(name: &str) -> bool {
    let digits = |part: &str| {
        !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    let mut parts = name.split('.');
    parts.next().is_some_and(digits)
        && parts.next().is_some_and(digits)
        && parts.next().is_some_and(digits)
        && parts.next().is_none()
}

/// Bound fallback metadata probes per directory even on adversarial listings
/// full of version-numbered folders or symlinks.
#[cfg(unix)]
const SHAPE_PROBE_LIMIT: usize = 32;

/// Cleanable cache identified by configured root or unique directory name
/// before listing `directory`.
#[cfg(unix)]
pub(super) fn cleanable_direct(
    directory: &Path,
    roots: &[(Owner, PathBuf)],
) -> Option<Owner> {
    roots
        .iter()
        .find(|(owner, root)| owner.has_cleanup() && root == directory)
        .map(|(owner, _)| *owner)
        .or_else(|| named_owner(directory).filter(|owner| owner.has_cleanup()))
}

/// Single-pass layout detector for cleanable caches (`Pip`, `Uv`, `Cypress`).
///
/// Consumes entries from the walk's own directory listing so ordinary and
/// decoy directories never reopen the directory or issue metadata probes.
/// Probes run against the open directory descriptor so relocated caches
/// beyond `PATH_MAX` are recognized without full-path lookups.
#[cfg(unix)]
#[derive(Debug, Default)]
pub(super) struct ShapeScan {
    wheels: Option<rustix::fs::FileType>,
    http: Option<rustix::fs::FileType>,
    http_v2: Option<rustix::fs::FileType>,
    tag: Option<rustix::fs::FileType>,
    uv_dir: bool,
    uv_links: Vec<std::ffi::OsString>,
    cypress: Vec<std::ffi::OsString>,
}

#[cfg(unix)]
impl ShapeScan {
    pub(super) fn observe(
        &mut self,
        name: &std::ffi::OsStr,
        kind: rustix::fs::FileType,
    ) {
        use std::os::unix::ffi::OsStrExt as _;

        use rustix::fs::FileType;

        // Regular files can only ever match `CACHEDIR.TAG`; skip UTF-8 and
        // directory-only layout checks on the ~85% of entries that are files.
        if kind == FileType::RegularFile {
            if name.as_bytes() == TAG.as_bytes() {
                self.tag = Some(kind);
            }
            return;
        }
        if !matches!(
            kind,
            FileType::Directory | FileType::Symlink | FileType::Unknown
        ) {
            return;
        }
        let Some(text) = name.to_str() else {
            return;
        };
        match text {
            "wheels" => self.wheels = Some(kind),
            "http" => self.http = Some(kind),
            "http-v2" => self.http_v2 = Some(kind),
            TAG => self.tag = Some(kind),
            _ => {}
        }
        if !self.uv_dir && uv_bucket(text) {
            match kind {
                FileType::Directory => {
                    self.uv_dir = true;
                    self.uv_links.clear();
                }
                FileType::Symlink | FileType::Unknown
                    if self.uv_links.len() < SHAPE_PROBE_LIMIT =>
                {
                    self.uv_links.push(name.to_owned());
                }
                _ => {}
            }
        }
        if self.cypress.len() < SHAPE_PROBE_LIMIT && is_cypress_version(text) {
            self.cypress.push(name.to_owned());
        }
    }

    pub(super) fn finish(
        self,
        dir: std::os::fd::BorrowedFd<'_>,
        metrics: &crate::removal::WalkMetrics,
    ) -> Option<Owner> {
        use rustix::fs::{AtFlags, FileType, statat};

        // Metadata probes describe the layout only; traversal itself never
        // follows a link. Match the path-based recognition used by proposals.
        let probe = |path: &Path| {
            metrics.record_shape_stat();
            statat(dir, path, AtFlags::empty())
                .ok()
                .map(|stat| FileType::from_raw_mode(stat.st_mode))
        };
        let is_dir = |name: &Path, kind: FileType| match kind {
            FileType::Directory => true,
            FileType::Symlink | FileType::Unknown => {
                probe(name) == Some(FileType::Directory)
            }
            _ => false,
        };
        let is_file = |name: &Path, kind: FileType| match kind {
            FileType::RegularFile => true,
            FileType::Symlink | FileType::Unknown => {
                probe(name) == Some(FileType::RegularFile)
            }
            _ => false,
        };

        if let Some(wheels) = self.wheels
            && (self.http_v2.is_some() || self.http.is_some())
            && is_dir(Path::new("wheels"), wheels)
            && (self
                .http_v2
                .is_some_and(|kind| is_dir(Path::new("http-v2"), kind))
                || self
                    .http
                    .is_some_and(|kind| is_dir(Path::new("http"), kind)))
        {
            return Some(Owner::Pip);
        }

        if let Some(tag) = self.tag
            && (self.uv_dir || !self.uv_links.is_empty())
            && is_file(Path::new(TAG), tag)
            && (self.uv_dir
                || self.uv_links.iter().any(|name| {
                    probe(Path::new(name)) == Some(FileType::Directory)
                }))
        {
            return Some(Owner::Uv);
        }

        for version in &self.cypress {
            let path = Path::new(version);
            if probe(&path.join("Cypress.app")) == Some(FileType::Directory)
                || probe(&path.join("Cypress/Cypress"))
                    == Some(FileType::RegularFile)
            {
                return Some(Owner::Cypress);
            }
        }

        None
    }
}

/// The cleanable owner whose cache starts at `directory` by its name or
/// its layout, wherever it was moved.
fn cleanable_here(directory: &Path) -> Option<Owner> {
    named_owner(directory)
        .into_iter()
        .chain(shapes(directory))
        .find(|owner| owner.has_cleanup())
}

/// Why `path` should go through Cache cleanup rather than plain removal.
///
/// It should when it is in, or holds, a cache PwrDisk recognizes and has
/// the owner's command for. Review switches to Cache cleanup for it, and
/// Trash and Permanent leave it to Cache cleanup. Everything else is an
/// ordinary removal, cache-like or not.
pub fn inspection_reason(path: &Path) -> Option<String> {
    let env = Environment::current().ok()?;
    inspection_with(path, &env)
}

pub(super) fn inspection_with(
    path: &Path,
    env: &Environment,
) -> Option<String> {
    let roots = roots(env);
    if let Some((owner, _)) = cleanable_owner(path, &roots) {
        return Some(format!(
            "In the {}: Cache cleanup can run `{}` for it instead of deleting its files",
            owner.label(),
            owner.command_label()
        ));
    }
    // A wrapper such as ~/.cache or ~/Library/Caches, marked whole. Only
    // the roots where owners keep their caches are looked for here, so
    // Review stays cheap; the removal worker's walk finds the rest.
    // A link is not followed by removal, so a root that is one is not
    // bypassed by deleting the wrapper.
    roots
        .into_iter()
        .filter(|(owner, root)| {
            owner.has_cleanup()
                && root.starts_with(path)
                && std::fs::symlink_metadata(root)
                    .is_ok_and(|meta| meta.is_dir())
        })
        .map(|(owner, root)| {
            format!(
                "Holds the {} at {}: Cache cleanup can run `{}` for it instead of deleting its files",
                owner.label(),
                root.display(),
                owner.command_label()
            )
        })
        .next()
}

/// The cleanable cache holding `path`, and its root. Any cleanable cache
/// above, not only the nearest owner: npm's npx cache can hold a pnpm
/// store, which has no command of its own.
fn cleanable_owner(
    path: &Path,
    roots: &[(Owner, PathBuf)],
) -> Option<(Owner, PathBuf)> {
    roots
        .iter()
        .find(|(owner, root)| owner.has_cleanup() && path.starts_with(root))
        .cloned()
        .or_else(|| {
            path.ancestors().find_map(|ancestor| {
                cleanable_here(ancestor)
                    .map(|owner| (owner, ancestor.to_owned()))
            })
        })
}

/// The cleanable cache rooted exactly at `directory`, for the walk below a
/// marked path: its own root, name or layout, never an ancestor's, which
/// the marked path's own check has already seen. `roots` is built once
/// per walk, not once per directory.
pub(super) fn cleanable_root(
    directory: &Path,
    roots: &[(Owner, PathBuf)],
) -> Option<Owner> {
    roots
        .iter()
        .find(|(owner, root)| owner.has_cleanup() && root == directory)
        .map(|(owner, _)| *owner)
        .or_else(|| cleanable_here(directory))
}

/// The owner a path most likely belongs to: first the cleanable cache
/// Review named for it, then any known or configured root containing it,
/// or a recognizable layout a few levels up. A hint picks which owner to
/// ask; only that owner's own query confirms a root.
pub(super) fn hinted(
    path: &Path,
    env: &Environment,
) -> Option<(Owner, PathBuf)> {
    cleanable_owner(path, &roots(env))
        .or_else(|| owner(path, env))
        .or_else(|| {
            path.ancestors().take(4).find_map(|root| {
                shape_owner(root).map(|owner| (owner, root.to_owned()))
            })
        })
}

// Enough to name the caches inside a wrapper such as ~/.cache without
// walking every file of every cache in it on the preview worker.
const CONTAINED_DEPTH: usize = 3;
const CONTAINED_DIRECTORIES: usize = 20_000;
const CONTAINED_LISTED: usize = 8;

/// Cleanable caches strictly inside `path`, for the disclosure shown
/// before deleting it directly: their owners are bypassed too. Bounded,
/// and fails closed so a disclosure is never silently incomplete.
pub(super) fn contained(
    path: &Path,
    env: &Environment,
) -> Result<Vec<String>, String> {
    let roots = roots(env);
    let mut found = Vec::new();
    let mut pending = vec![(path.to_owned(), 0)];
    let mut visited = 0;
    while let Some((directory, depth)) = pending.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if directory == path => {
                // A file or a vanished path contains nothing.
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.kind() == std::io::ErrorKind::NotADirectory
                    || path.is_file()
                {
                    return Ok(found);
                }
                return Err(format!("Cannot inspect contents: {error}"));
            }
            Err(error) => {
                return Err(format!(
                    "Cannot inspect {}: {error}",
                    directory.display()
                ));
            }
        };
        for entry in entries {
            let entry = entry.map_err(|error| error.to_string())?;
            let child = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            visited += 1;
            if visited > CONTAINED_DIRECTORIES {
                return Err("Too many folders to list the caches inside; inspect a smaller selection".into());
            }
            let label = cleanable_root(&child, &roots)
                .map(|owner| owner.label().to_owned());
            if let Some(label) = label {
                if found.len() < CONTAINED_LISTED {
                    found.push(format!("{label} at {}", child.display()));
                }
                // Its own contents belong to it; no need to look inside.
                continue;
            }
            if depth + 1 < CONTAINED_DEPTH {
                pending.push((child, depth + 1));
            }
        }
    }
    found.sort();
    Ok(found)
}

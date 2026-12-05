//! `cargo xtask upstream-status`: track how in sync PwrDisk is with
//! `tobi/disktree` without rebasing or merging rejected upstream changes.
//!
//! `docs/upstream-triage.toml` records the fork base, the newest reviewed
//! upstream commit (`last_triaged`), and one disposition per first-parent
//! commit between them. `cargo xtask lint` validates the ledger file itself
//! offline; `cargo xtask upstream-status` also verifies full first-parent
//! coverage against the local upstream ref and lists any untriaged commits.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const LEDGER_REL_PATH: &str = "docs/upstream-triage.toml";

/// Disposition recorded for an upstream first-parent commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Status {
    Ported,
    Adapted,
    AlreadyCovered,
    Todo,
    Benchmark,
    Deferred,
    Skipped,
}

impl Status {
    const ALL: [Self; 7] = [
        Self::Ported,
        Self::Adapted,
        Self::AlreadyCovered,
        Self::Todo,
        Self::Benchmark,
        Self::Deferred,
        Self::Skipped,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Ported => "ported",
            Self::Adapted => "adapted",
            Self::AlreadyCovered => "already-covered",
            Self::Todo => "todo",
            Self::Benchmark => "benchmark",
            Self::Deferred => "deferred",
            Self::Skipped => "skipped",
        }
    }

    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "ported" => Ok(Self::Ported),
            "adapted" => Ok(Self::Adapted),
            "already-covered" => Ok(Self::AlreadyCovered),
            "todo" => Ok(Self::Todo),
            "benchmark" => Ok(Self::Benchmark),
            "deferred" => Ok(Self::Deferred),
            "skipped" => Ok(Self::Skipped),
            other => Err(format!(
                "unknown status `{other}` (expected one of: ported, adapted, \
                 already-covered, todo, benchmark, deferred, skipped)"
            )),
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One reviewed upstream commit recorded in `docs/upstream-triage.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub commit: String,
    pub date: String,
    pub status: Status,
    pub upstream_pr: Option<u32>,
    pub pwrdisk_pr: Option<String>,
    pub title: String,
    pub note: String,
}

/// Parsed contents of `docs/upstream-triage.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ledger {
    pub upstream_repo: String,
    pub upstream_branch: String,
    pub fork_base: String,
    pub last_triaged: String,
    pub last_triaged_date: String,
    pub entries: Vec<Entry>,
}

/// Minimal commit metadata read from `git log`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    pub sha: String,
    pub date: String,
    pub subject: String,
}

/// Result of reconciling the ledger against an upstream commit chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub counts: BTreeMap<Status, usize>,
    pub untriaged: Vec<CommitInfo>,
    pub todos: Vec<Entry>,
    pub benchmarks: Vec<Entry>,
    pub deferred: Vec<Entry>,
}

#[derive(Debug, Default)]
struct CliOptions {
    remote: Option<String>,
    git_ref: Option<String>,
    fetch: bool,
    check: bool,
    show_all: bool,
    ledger_only: bool,
}

/// Entry point for `cargo xtask upstream-status`.
pub fn status(args: &[String]) -> Result<(), String> {
    let opts = parse_args(args)?;
    let root = repo_root();
    let ledger = load_ledger(&root)?;

    if opts.ledger_only {
        let report = summarize_ledger(&ledger);
        print_report(&ledger, None, None, &report, opts.show_all);
        return Ok(());
    }

    let upstream_ref = resolve_upstream_ref(&root, &ledger, &opts)?;
    let tip_sha = git_rev_parse(&root, &upstream_ref)?;

    if tip_sha != ledger.fork_base
        && !git_is_ancestor(&root, &ledger.fork_base, &tip_sha)?
    {
        return Err(format!(
            "fork_base {} is not an ancestor of {upstream_ref} ({})",
            short_sha(&ledger.fork_base),
            short_sha(&tip_sha)
        ));
    }

    let (full_chain, oldest_first_parent) = if tip_sha == ledger.fork_base {
        (Vec::new(), Some(ledger.fork_base.clone()))
    } else {
        git_first_parent_log(
            &root,
            &format!("{}..{tip_sha}", ledger.fork_base),
        )?
    };
    if oldest_first_parent.as_deref() != Some(ledger.fork_base.as_str()) {
        return Err(format!(
            "fork_base {} is not on {upstream_ref}'s ({}) first-parent chain",
            short_sha(&ledger.fork_base),
            short_sha(&tip_sha)
        ));
    }

    let (untriaged_chain, triaged_chain) = partition_first_parent_chain(
        &ledger.fork_base,
        &ledger.last_triaged,
        &upstream_ref,
        &tip_sha,
        &full_chain,
    )?;

    let report = reconcile(&ledger, triaged_chain, untriaged_chain)?;
    print_report(
        &ledger,
        Some(&upstream_ref),
        Some(&tip_sha),
        &report,
        opts.show_all,
    );

    if opts.check && !report.untriaged.is_empty() {
        return Err(format!(
            "{} untriaged upstream commit(s) in {}..{upstream_ref}",
            report.untriaged.len(),
            short_sha(&ledger.last_triaged)
        ));
    }

    Ok(())
}

/// Offline validation used by `cargo xtask lint` and unit tests.
pub fn check_ledger() -> Result<(), String> {
    let root = repo_root();
    let _ledger = load_ledger(&root)?;
    Ok(())
}

fn load_ledger(root: &Path) -> Result<Ledger, String> {
    let path = root.join(LEDGER_REL_PATH);
    let raw = fs::read_to_string(&path)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    parse_ledger(&raw).map_err(|err| format!("{}: {err}", path.display()))
}

fn parse_args(args: &[String]) -> Result<CliOptions, String> {
    let mut opts = CliOptions::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--remote" => {
                let value =
                    iter.next().ok_or("--remote requires a remote name")?;
                opts.remote = Some(value.clone());
            }
            "--ref" => {
                let value =
                    iter.next().ok_or("--ref requires a git ref or commit")?;
                opts.git_ref = Some(value.clone());
            }
            "--fetch" => opts.fetch = true,
            "--check" => opts.check = true,
            "--all" => opts.show_all = true,
            "--ledger-only" => opts.ledger_only = true,
            other => {
                return Err(format!(
                    "unknown argument `{other}` (expected --remote, --ref, \
                     --fetch, --check, --all, or --ledger-only)"
                ));
            }
        }
    }
    if opts.ledger_only {
        if opts.check {
            return Err("--ledger-only cannot be combined with --check".into());
        }
        if opts.fetch {
            return Err("--ledger-only cannot be combined with --fetch".into());
        }
        if opts.remote.is_some() {
            return Err("--ledger-only cannot be combined with --remote".into());
        }
        if opts.git_ref.is_some() {
            return Err("--ledger-only cannot be combined with --ref".into());
        }
    }
    if opts.git_ref.is_some() && opts.remote.is_some() && !opts.fetch {
        return Err(
            "--remote cannot be combined with --ref unless --fetch is also set"
                .into(),
        );
    }
    if opts.fetch && opts.git_ref.is_some() && opts.remote.is_none() {
        return Err(
            "--fetch cannot be combined with --ref unless --remote is also set"
                .into(),
        );
    }
    Ok(opts)
}

/// Parses and validates `docs/upstream-triage.toml` without external crates.
pub fn parse_ledger(input: &str) -> Result<Ledger, String> {
    #[derive(Default)]
    struct RawEntry {
        line: usize,
        commit: Option<String>,
        date: Option<String>,
        status: Option<Status>,
        upstream_pr: Option<u32>,
        pwrdisk_pr: Option<String>,
        title: Option<String>,
        note: Option<String>,
    }

    let mut upstream_repo = None;
    let mut upstream_branch = None;
    let mut fork_base = None;
    let mut last_triaged = None;
    let mut last_triaged_date = None;
    let mut raw_entries: Vec<RawEntry> = Vec::new();
    let mut in_entry = false;

    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[entry]]" {
            in_entry = true;
            raw_entries.push(RawEntry {
                line: line_no,
                ..RawEntry::default()
            });
            continue;
        }
        if line.starts_with('[') {
            return Err(format!("line {line_no}: unexpected section `{line}`"));
        }

        let (key, value) = line.split_once('=').ok_or_else(|| {
            format!("line {line_no}: expected `key = value`, got `{line}`")
        })?;
        let key = key.trim();
        let value = value.trim();

        if !in_entry {
            let parsed = parse_toml_string(value, line_no)?;
            match key {
                "upstream_repo" => {
                    set_once(&mut upstream_repo, parsed, key, line_no)?;
                }
                "upstream_branch" => {
                    set_once(&mut upstream_branch, parsed, key, line_no)?;
                }
                "fork_base" => set_once(&mut fork_base, parsed, key, line_no)?,
                "last_triaged" => {
                    set_once(&mut last_triaged, parsed, key, line_no)?;
                }
                "last_triaged_date" => {
                    set_once(&mut last_triaged_date, parsed, key, line_no)?;
                }
                other => {
                    return Err(format!(
                        "line {line_no}: unknown header key `{other}`"
                    ));
                }
            }
            continue;
        }

        let entry = raw_entries
            .last_mut()
            .ok_or_else(|| format!("line {line_no}: missing [[entry]]"))?;
        match key {
            "commit" => {
                let parsed = parse_toml_string(value, line_no)?;
                set_once(&mut entry.commit, parsed, key, line_no)?;
            }
            "date" => {
                let parsed = parse_toml_string(value, line_no)?;
                set_once(&mut entry.date, parsed, key, line_no)?;
            }
            "status" => {
                let parsed = parse_toml_string(value, line_no)?;
                let status = Status::parse(&parsed)
                    .map_err(|err| format!("line {line_no}: {err}"))?;
                set_once(&mut entry.status, status, key, line_no)?;
            }
            "upstream_pr" => {
                let pr = value.parse::<u32>().map_err(|_| {
                    format!(
                        "line {line_no}: `upstream_pr` must be a positive \
                         integer, got `{value}`"
                    )
                })?;
                if pr == 0 {
                    return Err(format!(
                        "line {line_no}: `upstream_pr` must be greater than 0"
                    ));
                }
                set_once(&mut entry.upstream_pr, pr, key, line_no)?;
            }
            "pwrdisk_pr" => {
                let parsed = parse_toml_string(value, line_no)?;
                set_once(&mut entry.pwrdisk_pr, parsed, key, line_no)?;
            }
            "title" => {
                let parsed = parse_toml_string(value, line_no)?;
                set_once(&mut entry.title, parsed, key, line_no)?;
            }
            "note" => {
                let parsed = parse_toml_string(value, line_no)?;
                set_once(&mut entry.note, parsed, key, line_no)?;
            }
            other => {
                return Err(format!(
                    "line {line_no}: unknown entry key `{other}`"
                ));
            }
        }
    }

    let upstream_repo = require_non_empty(upstream_repo, "upstream_repo")?;
    let upstream_branch =
        require_non_empty(upstream_branch, "upstream_branch")?;
    let fork_base = require_sha(fork_base, "fork_base")?;
    let last_triaged = require_sha(last_triaged, "last_triaged")?;
    let last_triaged_date =
        require_date(last_triaged_date, "last_triaged_date")?;

    let mut seen_commits = HashSet::with_capacity(raw_entries.len());
    let mut entries = Vec::with_capacity(raw_entries.len());

    for raw in raw_entries {
        let where_prefix = format!("entry at line {}", raw.line);
        let commit =
            require_sha(raw.commit, &format!("{where_prefix}: commit"))?;
        if commit == fork_base {
            return Err(format!(
                "{where_prefix}: fork_base {} must not be listed as an entry",
                short_sha(&fork_base)
            ));
        }
        if !seen_commits.insert(commit.clone()) {
            return Err(format!(
                "{where_prefix}: duplicate commit {}",
                short_sha(&commit)
            ));
        }
        let date = require_date(raw.date, &format!("{where_prefix}: date"))?;
        let status = raw.status.ok_or_else(|| {
            format!("{where_prefix}: missing required key `status`")
        })?;
        let title =
            require_non_empty(raw.title, &format!("{where_prefix}: title"))?;
        let note =
            require_non_empty(raw.note, &format!("{where_prefix}: note"))?;
        if let Some(ref pr) = raw.pwrdisk_pr
            && pr.trim().is_empty()
        {
            return Err(format!(
                "{where_prefix}: `pwrdisk_pr` cannot be empty"
            ));
        }
        if status == Status::Ported && raw.pwrdisk_pr.is_none() {
            return Err(format!(
                "{where_prefix}: status `ported` requires `pwrdisk_pr`"
            ));
        }

        entries.push(Entry {
            commit,
            date,
            status,
            upstream_pr: raw.upstream_pr,
            pwrdisk_pr: raw.pwrdisk_pr,
            title,
            note,
        });
    }

    if last_triaged == fork_base {
        if !entries.is_empty() {
            return Err(
                "last_triaged equals fork_base, so no entries should be listed"
                    .into(),
            );
        }
    } else if !seen_commits.contains(&last_triaged) {
        return Err(format!(
            "last_triaged {} has no matching [[entry]] in the ledger",
            short_sha(&last_triaged)
        ));
    }

    Ok(Ledger {
        upstream_repo,
        upstream_branch,
        fork_base,
        last_triaged,
        last_triaged_date,
        entries,
    })
}

/// Reconciles the parsed ledger against the git first-parent chains.
///
/// `triaged_chain` must be the commits in `fork_base..=last_triaged` and
/// `untriaged_chain` must be the commits in `last_triaged..upstream_ref`.
pub fn reconcile(
    ledger: &Ledger,
    triaged_chain: &[CommitInfo],
    untriaged_chain: &[CommitInfo],
) -> Result<Report, String> {
    let ledger_shas: HashSet<&str> =
        ledger.entries.iter().map(|e| e.commit.as_str()).collect();
    let chain_shas: HashSet<&str> =
        triaged_chain.iter().map(|c| c.sha.as_str()).collect();

    let missing: Vec<&CommitInfo> = triaged_chain
        .iter()
        .filter(|c| !ledger_shas.contains(c.sha.as_str()))
        .collect();
    if !missing.is_empty() {
        let listed = missing
            .iter()
            .take(5)
            .map(|c| format!("{} ({})", short_sha(&c.sha), c.subject))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "ledger is missing {} commit(s) from {}..={}: {listed}",
            missing.len(),
            short_sha(&ledger.fork_base),
            short_sha(&ledger.last_triaged)
        ));
    }

    let extra: Vec<&Entry> = ledger
        .entries
        .iter()
        .filter(|e| !chain_shas.contains(e.commit.as_str()))
        .collect();
    if !extra.is_empty() {
        let listed = extra
            .iter()
            .take(5)
            .map(|e| format!("{} ({})", short_sha(&e.commit), e.title))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "ledger contains {} commit(s) outside first-parent {}..={}: {listed}",
            extra.len(),
            short_sha(&ledger.fork_base),
            short_sha(&ledger.last_triaged)
        ));
    }

    let mut report = summarize_ledger(ledger);
    report.untriaged = untriaged_chain.to_vec();
    Ok(report)
}

fn summarize_ledger(ledger: &Ledger) -> Report {
    let mut counts: BTreeMap<Status, usize> =
        Status::ALL.into_iter().map(|s| (s, 0)).collect();
    let mut todos = Vec::new();
    let mut benchmarks = Vec::new();
    let mut deferred = Vec::new();

    for entry in &ledger.entries {
        *counts.entry(entry.status).or_insert(0) += 1;
        match entry.status {
            Status::Todo => todos.push(entry.clone()),
            Status::Benchmark => benchmarks.push(entry.clone()),
            Status::Deferred => deferred.push(entry.clone()),
            Status::Ported
            | Status::Adapted
            | Status::AlreadyCovered
            | Status::Skipped => {}
        }
    }

    Report {
        counts,
        untriaged: Vec::new(),
        todos,
        benchmarks,
        deferred,
    }
}

fn print_report(
    ledger: &Ledger,
    upstream_ref: Option<&str>,
    tip_sha: Option<&str>,
    report: &Report,
    show_all: bool,
) {
    println!(
        "Upstream ledger: {} ({})",
        ledger.upstream_repo, ledger.upstream_branch
    );
    println!("  fork base:    {}", short_sha(&ledger.fork_base));
    println!(
        "  last triaged: {} ({})",
        short_sha(&ledger.last_triaged),
        ledger.last_triaged_date
    );
    if let (Some(git_ref), Some(tip)) = (upstream_ref, tip_sha) {
        println!("  upstream ref: {git_ref} ({})", short_sha(tip));
    }

    let breakdown = Status::ALL
        .into_iter()
        .filter_map(|status| {
            let n = report.counts.get(&status).copied().unwrap_or(0);
            (n > 0).then(|| format!("{n} {status}"))
        })
        .collect::<Vec<_>>()
        .join(", ");
    println!(
        "  triaged:      {} first-parent commits ({breakdown})",
        ledger.entries.len()
    );

    if upstream_ref.is_some() {
        println!();
        if report.untriaged.is_empty() {
            println!(
                "Untriaged upstream commits: 0 (caught up through {})",
                short_sha(&ledger.last_triaged)
            );
        } else {
            println!(
                "Untriaged upstream commits ({}):",
                report.untriaged.len()
            );
            for commit in &report.untriaged {
                println!(
                    "  {}  {}  {}",
                    short_sha(&commit.sha),
                    commit.date,
                    commit.subject
                );
            }
        }
    }

    if !report.todos.is_empty() {
        println!();
        println!("Open TODOs to port ({}):", report.todos.len());
        for entry in &report.todos {
            print_entry(entry);
        }
    }

    if !report.benchmarks.is_empty() {
        println!();
        println!("Open benchmarks ({}):", report.benchmarks.len());
        for entry in &report.benchmarks {
            print_entry(entry);
        }
    }

    if show_all && !report.deferred.is_empty() {
        println!();
        println!("Deferred ideas ({}):", report.deferred.len());
        for entry in &report.deferred {
            print_entry(entry);
        }
    }
}

fn print_entry(entry: &Entry) {
    let pr_tag = entry
        .upstream_pr
        .map_or_else(String::new, |pr| format!(" [upstream #{pr}]"));
    println!(
        "  {}  {}{pr_tag}  {}",
        short_sha(&entry.commit),
        entry.date,
        entry.title
    );
    println!("    {}", entry.note);
}

fn resolve_upstream_ref(
    root: &Path,
    ledger: &Ledger,
    opts: &CliOptions,
) -> Result<String, String> {
    if let Some(ref git_ref) = opts.git_ref {
        if opts.fetch
            && let Some(ref remote) = opts.remote
        {
            git_fetch(root, remote, &ledger.upstream_branch)?;
        }
        return Ok(git_ref.clone());
    }

    let remote = match opts.remote {
        Some(ref name) => name.clone(),
        None => detect_upstream_remote(root, &ledger.upstream_repo)?,
    };

    if opts.fetch {
        git_fetch(root, &remote, &ledger.upstream_branch)?;
    }

    let git_ref = format!("{remote}/{}", ledger.upstream_branch);
    if git_rev_parse(root, &git_ref).is_err() {
        return Err(format!(
            "git ref `{git_ref}` was not found locally. Run `cargo xtask \
             upstream-status --fetch` or `git fetch {remote}`."
        ));
    }
    Ok(git_ref)
}

fn detect_upstream_remote(
    root: &Path,
    upstream_repo: &str,
) -> Result<String, String> {
    let remotes = git_output(root, &["remote", "-v"])?;
    pick_upstream_remote(&remotes, upstream_repo).ok_or_else(|| {
        format!(
            "no git remote pointing to `{upstream_repo}` found. Add one with:\n  \
             git remote add upstream https://github.com/{upstream_repo}.git && \
             git fetch upstream\nOr run with `--ledger-only` to inspect the \
             committed ledger without git."
        )
    })
}

fn pick_upstream_remote(
    remotes_output: &str,
    upstream_repo: &str,
) -> Option<String> {
    let mut first_match: Option<String> = None;
    for line in remotes_output.lines() {
        let Some((name, rest)) = line.split_once('\t') else {
            continue;
        };
        let Some(url) = rest.trim_end().strip_suffix(" (fetch)") else {
            continue;
        };
        if !remote_url_matches_repo(url, upstream_repo) {
            continue;
        }
        if name == "upstream" {
            return Some(name.to_owned());
        }
        if first_match.is_none() {
            first_match = Some(name.to_owned());
        }
    }
    first_match
}

fn remote_url_matches_repo(url: &str, upstream_repo: &str) -> bool {
    let target = upstream_repo.trim().trim_matches('/').to_ascii_lowercase();
    if target.is_empty() {
        return false;
    }
    let trimmed = url.trim().trim_end_matches('/').to_ascii_lowercase();
    let without_git = trimmed
        .strip_suffix(".git")
        .unwrap_or(&trimmed)
        .trim_end_matches('/');
    let Some(prefix) = without_git.strip_suffix(&target) else {
        return false;
    };
    prefix.is_empty() || prefix.ends_with('/') || prefix.ends_with(':')
}

fn partition_first_parent_chain<'a>(
    fork_base: &str,
    last_triaged: &str,
    upstream_ref: &str,
    tip_sha: &str,
    full_chain: &'a [CommitInfo],
) -> Result<(&'a [CommitInfo], &'a [CommitInfo]), String> {
    if last_triaged == fork_base {
        return Ok((full_chain, &[]));
    }
    let Some(idx) = full_chain.iter().position(|c| c.sha == last_triaged)
    else {
        return Err(format!(
            "last_triaged {} is not on {upstream_ref}'s ({}) first-parent \
             chain after {}; it may be a side-branch commit, rewritten \
             history, or the wrong --ref",
            short_sha(last_triaged),
            short_sha(tip_sha),
            short_sha(fork_base)
        ));
    };
    Ok((&full_chain[..idx], &full_chain[idx..]))
}

fn git_fetch(root: &Path, remote: &str, branch: &str) -> Result<(), String> {
    let status = Command::new("git")
        .current_dir(root)
        .args(["fetch", remote, branch])
        .stdin(Stdio::null())
        .status()
        .map_err(|err| format!("could not run `git fetch`: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`git fetch {remote} {branch}` failed"))
    }
}

fn git_rev_parse(root: &Path, rev: &str) -> Result<String, String> {
    let out = git_output(
        root,
        &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
    )?;
    Ok(out.trim().to_owned())
}

fn git_is_ancestor(
    root: &Path,
    ancestor: &str,
    descendant: &str,
) -> Result<bool, String> {
    let status = Command::new("git")
        .current_dir(root)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|err| format!("could not run `git merge-base`: {err}"))?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        code => Err(format!(
            "`git merge-base --is-ancestor {ancestor} {descendant}` exited \
             with {code:?}"
        )),
    }
}

fn git_first_parent_log(
    root: &Path,
    range: &str,
) -> Result<(Vec<CommitInfo>, Option<String>), String> {
    let out = git_output(
        root,
        &[
            "log",
            "--first-parent",
            "--no-show-signature",
            "--date=short",
            "--format=%H\t%P\t%ad\t%s",
            range,
            "--",
        ],
    )?;
    let mut commits = Vec::new();
    let mut oldest_first_parent = None;
    for line in out.lines() {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(4, '\t');
        let sha = parts
            .next()
            .ok_or_else(|| format!("malformed git log line: `{line}`"))?;
        let parents = parts
            .next()
            .ok_or_else(|| format!("malformed git log line: `{line}`"))?;
        let date = parts
            .next()
            .ok_or_else(|| format!("malformed git log line: `{line}`"))?;
        let subject = parts
            .next()
            .ok_or_else(|| format!("malformed git log line: `{line}`"))?;
        oldest_first_parent =
            parents.split_whitespace().next().map(str::to_owned);
        commits.push(CommitInfo {
            sha: sha.to_owned(),
            date: date.to_owned(),
            subject: subject.to_owned(),
        });
    }
    Ok((commits, oldest_first_parent))
}

fn git_output(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("could not start git: {err}"))?;
    if output.status.success() {
        String::from_utf8(output.stdout)
            .map_err(|err| format!("git output was not UTF-8: {err}"))
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "`git {}` failed: {}",
            args.join(" "),
            stderr.trim()
        ))
    }
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_toml_string(raw: &str, line_no: usize) -> Result<String, String> {
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| {
            format!("line {line_no}: expected quoted string, got `{raw}`")
        })?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            if ch == '"' {
                return Err(format!(
                    "line {line_no}: unescaped quote inside string"
                ));
            }
            out.push(ch);
            continue;
        }
        let next = chars.next().ok_or_else(|| {
            format!("line {line_no}: trailing backslash in string")
        })?;
        match next {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            'n' => out.push('\n'),
            't' => out.push('\t'),
            other => {
                return Err(format!(
                    "line {line_no}: unsupported escape `\\{other}`"
                ));
            }
        }
    }
    Ok(out)
}

fn set_once<T>(
    slot: &mut Option<T>,
    value: T,
    key: &str,
    line_no: usize,
) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("line {line_no}: duplicate key `{key}`"));
    }
    *slot = Some(value);
    Ok(())
}

fn require_non_empty(
    value: Option<String>,
    label: &str,
) -> Result<String, String> {
    let value =
        value.ok_or_else(|| format!("missing required key `{label}`"))?;
    if value.trim().is_empty() {
        return Err(format!("`{label}` cannot be empty"));
    }
    Ok(value)
}

fn require_sha(value: Option<String>, label: &str) -> Result<String, String> {
    let sha = require_non_empty(value, label)?;
    let valid = sha.len() == 40
        && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !valid {
        return Err(format!(
            "`{label}` must be a 40-character lowercase hex commit SHA, got \
             `{sha}`"
        ));
    }
    Ok(sha)
}

fn require_date(value: Option<String>, label: &str) -> Result<String, String> {
    let date = require_non_empty(value, label)?;
    let bytes = date.as_bytes();
    let valid = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit());
    if !valid {
        return Err(format!(
            "`{label}` must be a YYYY-MM-DD date, got `{date}`"
        ));
    }
    Ok(date)
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "0000000000000000000000000000000000000001";
    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SHA_C: &str = "cccccccccccccccccccccccccccccccccccccccc";

    fn sample_ledger() -> String {
        format!(
            r##"
# Comment with "quotes" and # hashes
upstream_repo = "tobi/disktree"
upstream_branch = "main"
fork_base = "{BASE}"
last_triaged = "{SHA_B}"
last_triaged_date = "2026-12-05"

[[entry]]
commit = "{SHA_B}"
date = "2026-11-27"
status = "todo"
upstream_pr = 82
title = "Fix \"lossy\" paths # comment inside string"
note = "Refuse ambiguous targets."

[[entry]]
commit = "{SHA_A}"
date = "2026-11-25"
status = "ported"
pwrdisk_pr = "#30"
title = "Remote path separators"
note = "Ported in #30."
"##
        )
    }

    #[test]
    fn parses_valid_ledger_and_preserves_quotes_and_hashes() {
        let ledger = parse_ledger(&sample_ledger()).unwrap();
        assert_eq!(ledger.upstream_repo, "tobi/disktree");
        assert_eq!(ledger.entries.len(), 2);
        assert_eq!(ledger.entries[0].upstream_pr, Some(82));
        assert_eq!(
            ledger.entries[0].title,
            "Fix \"lossy\" paths # comment inside string"
        );
        assert_eq!(ledger.entries[1].status, Status::Ported);
        assert_eq!(ledger.entries[1].pwrdisk_pr.as_deref(), Some("#30"));
    }

    #[test]
    fn rejects_invalid_sha_status_duplicates_and_missing_ported_pr() {
        let bad_sha = sample_ledger().replace(SHA_A, "not-a-sha");
        assert!(parse_ledger(&bad_sha).is_err());

        let bad_status =
            sample_ledger().replace("status = \"todo\"", "status = \"bogus\"");
        assert!(parse_ledger(&bad_status).is_err());

        let dup_commit = sample_ledger().replace(SHA_A, SHA_B);
        assert!(parse_ledger(&dup_commit).is_err());

        let missing_pr = sample_ledger().replace("pwrdisk_pr = \"#30\"\n", "");
        assert!(parse_ledger(&missing_pr).is_err());

        let missing_watermark = sample_ledger().replace(
            &format!("last_triaged = \"{SHA_B}\""),
            &format!("last_triaged = \"{SHA_C}\""),
        );
        assert!(parse_ledger(&missing_watermark).is_err());
    }

    #[test]
    fn reconcile_requires_exact_coverage_independent_of_order() {
        let ledger = parse_ledger(&sample_ledger()).unwrap();
        let commit_a = CommitInfo {
            sha: SHA_A.into(),
            date: "2026-11-25".into(),
            subject: "A".into(),
        };
        let commit_b = CommitInfo {
            sha: SHA_B.into(),
            date: "2026-11-27".into(),
            subject: "B".into(),
        };
        let commit_c = CommitInfo {
            sha: SHA_C.into(),
            date: "2026-12-01".into(),
            subject: "C".into(),
        };

        // Order-independent coverage check.
        let r1 = reconcile(
            &ledger,
            &[commit_b.clone(), commit_a.clone()],
            std::slice::from_ref(&commit_c),
        )
        .unwrap();
        let r2 = reconcile(
            &ledger,
            &[commit_a.clone(), commit_b.clone()],
            std::slice::from_ref(&commit_c),
        )
        .unwrap();
        assert_eq!(r1, r2);
        assert_eq!(r1.untriaged, vec![commit_c.clone()]);
        assert_eq!(r1.todos.len(), 1);
        assert_eq!(r1.counts.get(&Status::Ported), Some(&1));
        assert_eq!(r1.counts.get(&Status::Todo), Some(&1));

        // Missing commit from fork_base..=last_triaged fails.
        let err =
            reconcile(&ledger, &[commit_b.clone(), commit_a, commit_c], &[])
                .unwrap_err();
        assert!(err.contains("missing 1 commit"), "{err}");

        // Extra entry not in fork_base..=last_triaged fails.
        let err = reconcile(&ledger, &[commit_b], &[]).unwrap_err();
        assert!(err.contains("outside first-parent"), "{err}");
    }

    #[test]
    fn parse_args_rejects_conflicting_flags() {
        let to_args = |items: &[&str]| -> Vec<String> {
            items.iter().map(|s| (*s).to_owned()).collect()
        };

        assert!(parse_args(&to_args(&["--ledger-only"])).is_ok());
        assert!(parse_args(&to_args(&["--ledger-only", "--all"])).is_ok());
        assert!(
            parse_args(&to_args(&[
                "--remote",
                "upstream",
                "--ref",
                "upstream/main",
                "--fetch",
            ]))
            .is_ok()
        );
        assert!(parse_args(&to_args(&["--ref", "upstream/main"])).is_ok());

        for bad in [
            &["--ledger-only", "--check"][..],
            &["--ledger-only", "--fetch"][..],
            &["--ledger-only", "--remote", "upstream"][..],
            &["--ledger-only", "--ref", "upstream/main"][..],
            &["--remote", "upstream", "--ref", "upstream/main"][..],
            &["--fetch", "--ref", "upstream/main"][..],
        ] {
            assert!(
                parse_args(&to_args(bad)).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn pick_upstream_remote_matches_repo_url_and_prefers_matching_upstream() {
        // Contributor fork: `upstream` points to PwrDisk, `tobi` points to disktree.
        let fork_remotes = "\
origin\tgit@github.com:alice/PwrDisk.git (fetch)
origin\tgit@github.com:alice/PwrDisk.git (push)
upstream\thttps://github.com/pwrdrvr/PwrDisk.git (fetch)
upstream\thttps://github.com/pwrdrvr/PwrDisk.git (push)
decoy1\thttps://github.com/tobi/disktree-fork.git (fetch)
decoy2\tgit@github.com:nottobi/disktree.git (fetch)
pushonly\thttps://github.com/tobi/disktree.git (push)
tobi\thttps://github.com/Tobi/Disktree.git (fetch)
";
        assert_eq!(
            pick_upstream_remote(fork_remotes, "tobi/disktree").as_deref(),
            Some("tobi")
        );

        // When both a custom remote and `upstream` match, prefer `upstream`.
        let both = "\
tobi\thttps://github.com/tobi/disktree.git (fetch)
upstream\tgit@github.com:tobi/disktree.git (fetch)
";
        assert_eq!(
            pick_upstream_remote(both, "tobi/disktree").as_deref(),
            Some("upstream")
        );

        // Neither matches when only unrelated or prefix/suffix-mangled URLs exist.
        let none = "\
upstream\thttps://github.com/pwrdrvr/PwrDisk.git (fetch)
other\thttps://github.com/tobi/disktree/extra.git (fetch)
";
        assert_eq!(pick_upstream_remote(none, "tobi/disktree"), None);
    }

    #[test]
    fn partition_first_parent_chain_rejects_off_chain_watermark() {
        let c_b = CommitInfo {
            sha: SHA_B.into(),
            date: "2026-11-27".into(),
            subject: "B".into(),
        };
        let c_a = CommitInfo {
            sha: SHA_A.into(),
            date: "2026-11-25".into(),
            subject: "A".into(),
        };
        let chain = vec![c_b.clone(), c_a.clone()];

        let (untriaged, triaged) = partition_first_parent_chain(
            BASE,
            SHA_B,
            "upstream/main",
            SHA_B,
            &chain,
        )
        .unwrap();
        assert!(untriaged.is_empty());
        assert_eq!(triaged, chain.as_slice());

        let (untriaged, triaged) = partition_first_parent_chain(
            BASE,
            SHA_A,
            "upstream/main",
            SHA_B,
            &chain,
        )
        .unwrap();
        assert_eq!(untriaged, std::slice::from_ref(&c_b));
        assert_eq!(triaged, std::slice::from_ref(&c_a));

        let (untriaged, triaged) = partition_first_parent_chain(
            BASE,
            BASE,
            "upstream/main",
            SHA_B,
            &chain,
        )
        .unwrap();
        assert_eq!(untriaged, chain.as_slice());
        assert!(triaged.is_empty());

        let err = partition_first_parent_chain(
            BASE,
            SHA_C,
            "upstream/main",
            SHA_B,
            &chain,
        )
        .unwrap_err();
        assert!(err.contains("first-parent chain"), "{err}");
    }

    #[test]
    fn git_first_parent_log_handles_show_signature_and_rejects_side_branch_watermark()
     {
        struct TempRepo(PathBuf);
        impl Drop for TempRepo {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "pwrdisk-xtask-upstream-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let repo = TempRepo(dir);

        let run_git =
            |args: &[&str]| -> String { git_output(&repo.0, args).unwrap() };
        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "commit.gpgsign", "false"]);
        // Enable log.showSignature=true to verify --no-show-signature protects parsing.
        run_git(&["config", "log.showSignature", "true"]);

        fs::write(repo.0.join("f.txt"), "base\n").unwrap();
        run_git(&["add", "f.txt"]);
        run_git(&["commit", "-m", "base"]);
        let base_sha = git_rev_parse(&repo.0, "HEAD").unwrap();

        // Create a side branch with one commit, then merge it (--no-ff) into main.
        run_git(&["checkout", "-b", "side"]);
        fs::write(repo.0.join("side.txt"), "side\n").unwrap();
        run_git(&["add", "side.txt"]);
        run_git(&["commit", "-m", "side commit"]);
        let side_sha = git_rev_parse(&repo.0, "HEAD").unwrap();

        run_git(&["checkout", "main"]);
        run_git(&["merge", "--no-ff", "side", "-m", "merge side"]);
        let merge_sha = git_rev_parse(&repo.0, "HEAD").unwrap();

        // Forge a commit with a gpgsig header on top of merge_sha so git would
        // emit signature lines without --no-show-signature.
        let tree_sha = run_git(&["rev-parse", "HEAD^{tree}"]).trim().to_owned();
        let raw_commit = format!(
            "tree {tree_sha}\n\
             parent {merge_sha}\n\
             author Test <test@example.com> 1700000000 +0000\n\
             committer Test <test@example.com> 1700000000 +0000\n\
             gpgsig -----BEGIN PGP SIGNATURE-----\n \n fake\n -----END PGP SIGNATURE-----\n\n\
             signed-like tip\n"
        );
        let mut child = Command::new("git")
            .current_dir(&repo.0)
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::Write;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(raw_commit.as_bytes())
                .unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let signed_tip =
            String::from_utf8(out.stdout).unwrap().trim().to_owned();
        run_git(&["reset", "--hard", &signed_tip]);

        let (chain, oldest_first_parent) =
            git_first_parent_log(&repo.0, &format!("{base_sha}..{signed_tip}"))
                .unwrap();
        assert_eq!(oldest_first_parent.as_deref(), Some(base_sha.as_str()));
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].sha, signed_tip);
        assert_eq!(chain[0].subject, "signed-like tip");
        assert_eq!(chain[1].sha, merge_sha);

        // Side-branch commit is an ancestor of signed_tip, yet must be rejected
        // as a first-parent watermark.
        assert!(git_is_ancestor(&repo.0, &side_sha, &signed_tip).unwrap());
        assert!(
            partition_first_parent_chain(
                &base_sha,
                &side_sha,
                "main",
                &signed_tip,
                &chain,
            )
            .is_err()
        );
    }

    #[test]
    fn checked_in_upstream_ledger_is_valid() {
        check_ledger().unwrap();
    }
}

//! The removal's own list: every target as the run started, what the scan
//! said each one was, and what happened to it.
//!
//! Removing and Done both draw it, so the list a person approved stays on
//! screen while it is worked through and after, instead of only the names
//! of what already went. It is also the run's only record: the counts the
//! agent is told, the ledger's cohort and what the tree marks as gone are
//! all read from it, so they cannot disagree with what the screen shows.

use std::path::Path;

use disktree_core::classify::{Category, Reclaim};
use disktree_core::removal::Target;

/// What happened to one item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Not reported yet: waiting, in hand, or never reached after a stop.
    Waiting,
    Removed,
    Failed(String),
}

/// One target of the run.
#[derive(Clone, Debug)]
pub struct Item {
    /// The plan's target, as the worker is given it: its path and the
    /// listed allocation when it was marked.
    pub target: Target,
    /// The scan's kind for it, for its colour.
    pub category: Category,
    /// Why the scan thinks its space can be had back, if it does.
    pub reclaim: Option<Reclaim>,
    /// What the scan saw as only this item's. `None` where it cannot say,
    /// as in an apparent-size scan.
    pub private: Option<u64>,
    /// Files and directories the scan counted at and beneath it, which a
    /// permanent removal reports against as it goes. `None` where the tree
    /// no longer has it.
    pub entries: Option<u64>,
    /// Entries a permanent removal deleted from it before it failed. They
    /// are gone although the item is still there.
    pub partial: u64,
    pub status: Status,
}

impl Item {
    /// Why it is on the list, in the words the legend and "Worth a look"
    /// use: the reclaim reason when there is one, else its kind.
    pub fn kind(&self) -> Option<&'static str> {
        kind(self.category, self.reclaim)
    }
}

/// Why a path is listed, as Review and Removing both say it: the reclaim
/// reason when the scan has one, else its kind, else nothing.
pub fn kind(
    category: Category,
    reclaim: Option<Reclaim>,
) -> Option<&'static str> {
    reclaim
        .map(Reclaim::label)
        .or_else(|| (category != Category::Other).then(|| category.name()))
}

/// The run's items in the order the worker takes them.
#[derive(Clone, Debug, Default)]
pub struct RunList {
    pub items: Vec<Item>,
    /// Where the next report is expected: the worker goes in plan order.
    next: usize,
    /// Keep the item in hand in view, as the live log keeps its newest
    /// line: paused while the person has scrolled it out of view, and on
    /// again once it is back in view or they ask.
    pub follow: bool,
    /// The wheel moved the list since the last poll, which then decides
    /// whether that paused following.
    pub scrolled_by_hand: bool,
    /// Failures reported against no listed target. The worker reports
    /// every failure, a start that failed included, against a listed one;
    /// counted anyway, so the run never reads as clean when it was not.
    unlisted_failures: usize,
    /// Entries the worker has removed from the item in hand so far.
    in_hand: u64,
}

/// How far a run has got: see [`RunList::progress`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Progress {
    pub fraction: f32,
    /// Entries done and in all, when the scan counted every item's.
    pub entries: Option<(u64, u64)>,
}

/// The run's figures so far, beside what the whole run would come to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub removed: usize,
    /// Listed items that failed, so `removed + failed` never exceeds
    /// `total` and the rest are the ones not reached.
    pub failed: usize,
    /// Failures reported against no listed item.
    pub unlisted: usize,
    pub total: usize,
    pub reported_done: u64,
    pub reported_all: u64,
    /// `None` once any item's private part is unknown.
    pub private_done: Option<u64>,
    pub private_all: Option<u64>,
}

impl Totals {
    /// Every failure the worker reported, listed or not: what the agent
    /// and the ledger are told, so no failure is lost to a stray path.
    pub const fn failed_all(&self) -> usize {
        self.failed + self.unlisted
    }
}

impl RunList {
    pub const fn new(items: Vec<Item>) -> Self {
        Self {
            items,
            next: 0,
            follow: true,
            scrolled_by_hand: false,
            unlisted_failures: 0,
            in_hand: 0,
        }
    }

    /// The worker's count for the item in hand. It only grows while the
    /// item is in hand: a report that arrives behind a newer one keeps
    /// the newer, so the bar never goes back.
    pub fn note_progress(&mut self, entries: u64) {
        self.in_hand = self.in_hand.max(entries);
    }

    /// Entries the worker has removed from the item in hand so far.
    pub const fn in_hand(&self) -> u64 {
        self.in_hand
    }

    /// Items after the one in hand, which a stop leaves alone.
    pub fn after_current(&self) -> usize {
        self.current()
            .map_or(0, |index| self.items.len().saturating_sub(index + 1))
    }

    /// How far along the run is, from 0 to 1, and whether that is counted
    /// in entries rather than items.
    ///
    /// Each settled item counts whole and the one in hand counts what the
    /// worker reports against what the scan saw in it, short of all of it
    /// until it settles: a tree that grew since holds the bar just before
    /// that item's end, so a run never reads finished while it is not.
    /// Weighed by entries when the worker reports them (`entries_reported`,
    /// a permanent removal) and the scan counted every item's, so a
    /// million-file folder is not one step of two beside a lone file;
    /// otherwise each item weighs the same, as a move to the trash or an
    /// owner's command takes about as long whatever it holds.
    pub fn progress(&self, entries_reported: bool) -> Progress {
        let by_entries = entries_reported
            && !self.items.is_empty()
            && self.items.iter().all(|item| item.entries.is_some());
        let weight = |item: &Item| {
            if by_entries {
                item.entries.unwrap_or(0).max(1)
            } else {
                1
            }
        };
        let current = self.current();
        let mut done = 0_u64;
        let mut all = 0_u64;
        // The item in hand's part of its own weight.
        let mut partial = 0.0_f64;
        for (index, item) in self.items.iter().enumerate() {
            let weight = weight(item);
            all += weight;
            if item.status != Status::Waiting {
                done += weight;
            } else if Some(index) == current
                && let Some(expected) = item.entries
            {
                let part = self.in_hand.min(expected.saturating_sub(1));
                if by_entries {
                    done += part;
                } else {
                    partial = part as f64 / expected.max(1) as f64;
                }
            }
        }
        Progress {
            fraction: if all == 0 {
                0.0
            } else {
                ((done as f64 + partial) / all as f64) as f32
            },
            entries: by_entries.then_some((done, all)),
        }
    }

    /// Record the worker's report on `path`. Returns the item's index, or
    /// `None` for a path it never listed, which still counts if it failed.
    pub fn settle(
        &mut self,
        path: &Path,
        outcome: &Result<(), String>,
    ) -> Option<usize> {
        let waiting = |item: &Item| {
            item.status == Status::Waiting && item.target.path == path
        };
        // Reports come in plan order, so the expected one is checked
        // first; the whole list only if the worker ever skips ahead.
        let index = self
            .items
            .get(self.next..)
            .and_then(|rest| rest.iter().position(waiting))
            .map(|offset| self.next + offset)
            .or_else(|| self.items.iter().position(waiting));
        let Some(index) = index else {
            if outcome.is_err() {
                self.unlisted_failures += 1;
            }
            return None;
        };
        self.items[index].status = match outcome {
            Ok(()) => Status::Removed,
            Err(error) => {
                self.items[index].partial = self.in_hand;
                Status::Failed(error.clone())
            }
        };
        self.in_hand = 0;
        self.next = index + 1;
        Some(index)
    }

    /// The item the worker has in hand, while it runs: the first one not
    /// reported yet.
    pub fn current(&self) -> Option<usize> {
        let rest = self.items.get(self.next..)?;
        rest.iter()
            .position(|item| item.status == Status::Waiting)
            .map(|offset| self.next + offset)
    }

    /// The item to keep in view: the one in hand, or the last one
    /// reported once there is none.
    pub fn focus(&self) -> Option<usize> {
        self.current().or_else(|| self.next.checked_sub(1))
    }

    /// The targets that went, in plan order: what the tree shows as gone
    /// and the ledger's cohort counts. One pass, however long the list.
    pub fn removed(&self) -> impl Iterator<Item = &Target> {
        self.items
            .iter()
            .filter(|item| item.status == Status::Removed)
            .map(|item| &item.target)
    }

    pub fn totals(&self) -> Totals {
        let mut totals = Totals {
            unlisted: self.unlisted_failures,
            total: self.items.len(),
            private_done: Some(0),
            private_all: Some(0),
            ..Totals::default()
        };
        let add = |sum: Option<u64>, part: Option<u64>| {
            sum.zip(part).map(|(sum, part)| sum + part)
        };
        for item in &self.items {
            totals.reported_all += item.target.bytes;
            totals.private_all = add(totals.private_all, item.private);
            match item.status {
                Status::Removed => {
                    totals.removed += 1;
                    totals.reported_done += item.target.bytes;
                    totals.private_done =
                        add(totals.private_done, item.private);
                }
                Status::Failed(_) => totals.failed += 1,
                Status::Waiting => {}
            }
        }
        totals
    }
}

#[cfg(test)]
thread_local! {
    static ELIDE_CHAR_VISITS: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
}

/// `text`, a path as a person reads it, in about `budget` characters:
/// whole names are dropped from its middle into one `…`, keeping the first
/// name after `~` or the root, which says where it lives, and as much of
/// the end as fits, which says what it is. A path that cannot be made to
/// fit comes back as short as it goes; the row clips the rest.
pub fn elide_middle(text: &str, separator: char, budget: usize) -> String {
    if text.chars().count() <= budget {
        return text.to_string();
    }
    let parts: Vec<&str> = text.split(separator).collect();
    // `~/code/…`, `/var/…` (an empty first part) or `C:\Users\…`: the
    // root and the name under it.
    let head = 2.min(parts.len());
    if parts.len() <= head + 1 {
        return text.to_string();
    }
    let sep = separator.to_string();
    let head_text = parts[..head].join(&sep);
    let head_len = head_text.chars().count();
    let mut start = parts.len() - 1;
    let mut tail_len = parts[start].chars().count();
    let mut tail_parts = 1_usize;
    #[cfg(test)]
    ELIDE_CHAR_VISITS.set(ELIDE_CHAR_VISITS.get() + head_len + tail_len);
    while start > head + 1 {
        let next_len = parts[start - 1].chars().count();
        #[cfg(test)]
        ELIDE_CHAR_VISITS.set(ELIDE_CHAR_VISITS.get() + next_len);
        // `head_text` + `/…/` (3 chars) + joined tail components.
        if head_len + 3 + tail_len + next_len + tail_parts <= budget {
            tail_len += next_len;
            tail_parts += 1;
            start -= 1;
        } else {
            break;
        }
    }
    format!("{head_text}{sep}\u{2026}{sep}{}", parts[start..].join(&sep))
}

#[cfg(test)]
mod tests {
    use super::*;
    use disktree_core::scan::{ScanOptions, scan};
    use proptest::prelude::*;

    /// Temporary ancestry describes a location, not a known cache. This
    /// remains true when protected contents clear the reclaim hint and
    /// Review falls back to the category, at any intermediate depth.
    fn temporary_labels(
        container: &str,
        names: &[String],
        protected: Option<&str>,
    ) {
        let fixture = tempfile::tempdir().expect("fixture");
        let mut path = fixture.path().join("private").join(container);
        for name in names {
            path.push(name);
        }
        std::fs::create_dir_all(&path).expect("temporary contents");
        std::fs::write(path.join("notes"), "potentially unique work")
            .expect("notes");
        if let Some(name) = protected {
            let store = path.join(name).join("cache/tmp");
            std::fs::create_dir_all(&store).expect("protected contents");
            std::fs::write(store.join("payload"), "owner-managed data")
                .expect("store payload");
        }
        let tree = scan(fixture.path(), ScanOptions::default()).expect("scan");
        let mut node = tree
            .root()
            .child_named("private")
            .expect("private")
            .child_named(container)
            .expect("temporary container");
        assert_eq!(node.category.name(), "temporary");
        for name in names {
            node = node.child_named(name).expect("descendant");
            assert_eq!(node.category.name(), "temporary");
            assert_eq!(kind(node.category, node.reclaim), Some("temporary"));
            if protected.is_some() {
                assert_eq!(node.reclaim, None);
            }
        }
        let notes = node.child_named("notes").expect("notes");
        assert_eq!(kind(notes.category, notes.reclaim), Some("temporary"));
        if let Some(name) = protected {
            let expected = match name {
                ".git" => Category::Git,
                ".fseventsd" => Category::FilesystemEvents,
                ".Spotlight-V100" => Category::Spotlight,
                _ => Category::VirtualMachine,
            };
            let store = node.child_named(name).expect("protected store");
            let internal = store
                .child_named("cache")
                .expect("cache")
                .child_named("tmp")
                .expect("tmp");
            for child in [store, internal] {
                assert_eq!(child.category, expected);
                assert_eq!(child.reclaim, None);
                assert_eq!(
                    kind(child.category, child.reclaim),
                    Some(expected.name())
                );
            }
        }
        assert!(
            disktree_core::cleanup::inspection_reason(&path).is_none(),
            "temporary ancestry alone does not route to owner cleanup"
        );
    }

    #[test]
    fn claude_under_private_tmp_is_temporary_even_with_git_contents() {
        temporary_labels("tmp", &["claude-501".into()], Some(".git"));
    }

    #[test]
    fn an_unknown_temporary_descendant_is_not_a_cache() {
        temporary_labels("tmp", &["session-a".into()], None);
    }

    #[test]
    fn descriptive_labels_leave_supported_owner_cleanup_routing_intact() {
        let fixture = tempfile::tempdir().expect("fixture");
        for (relative, category, owned) in [
            ("private/tmp/claude-501", Category::Temporary, false),
            (".claude/experiments", Category::AgentScratch, false),
            ("private/tmp/_cacache", Category::Cache, true),
            (".cache/tmp/_cacache", Category::Cache, true),
            (".cache/DiagOutputDir", Category::DiagnosticLogs, false),
            (".Trash/kept", Category::Trash, false),
        ] {
            let path = fixture.path().join(relative);
            std::fs::create_dir_all(&path).expect("contents");
            std::fs::write(path.join("payload"), "invented data")
                .expect("payload");
            let tree =
                scan(fixture.path(), ScanOptions::default()).expect("scan");
            let mut node = tree.root();
            for name in relative.split('/') {
                node = node.child_named(name).expect("descendant");
            }
            assert_eq!(node.category, category, "{relative}");
            assert_eq!(
                disktree_core::cleanup::inspection_reason(&path).is_some(),
                owned,
                "{relative}"
            );
        }
    }

    #[test]
    fn review_badges_describe_logs_trash_and_temporary_contents() {
        let fixture = tempfile::tempdir().expect("fixture");
        for relative in [
            ".cache/DiagOutputDir/session",
            ".Trash/kept/.git/objects",
            ".cache/tmp/session",
        ] {
            let path = fixture.path().join(relative);
            std::fs::create_dir_all(&path).expect("contrived contents");
            std::fs::write(path.join("payload"), "invented data")
                .expect("payload");
        }
        let tree = scan(fixture.path(), ScanOptions::default()).expect("scan");
        for (relative, expected) in [
            (".cache/DiagOutputDir", "diagnostic logs"),
            (".Trash/kept", "trash"),
            (".cache/tmp/session", "temporary"),
        ] {
            let node = relative.split('/').fold(tree.root(), |node, name| {
                node.child_named(name).expect("contrived child")
            });
            assert_eq!(kind(node.category, node.reclaim), Some(expected));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 32,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn temporary_ancestry_never_labels_unknown_contents_as_cache(
            container in prop::sample::select(vec!["tmp", ".tmp", "temp", "Temp", "TMP"]),
            names in prop::collection::vec("session-[a-z]{1,8}", 1..5),
            protected in prop::option::of(prop::sample::select(vec![
                ".git", ".fseventsd", ".Spotlight-V100", "guest.utm",
            ])),
        ) {
            temporary_labels(container, &names, protected);
        }
    }

    fn item(path: &str, bytes: u64, private: Option<u64>) -> Item {
        Item {
            target: Target {
                path: path.into(),
                bytes,
                is_dir: true,
                hidden: false,
            },
            category: Category::Other,
            reclaim: None,
            private,
            entries: None,
            partial: 0,
            status: Status::Waiting,
        }
    }

    #[test]
    fn a_short_path_is_left_alone() {
        assert_eq!(elide_middle("~/code/app", '/', 40), "~/code/app");
    }

    #[test]
    fn the_middle_goes_first_and_whole_names_at_a_time() {
        let path = "~/code/clients/sample-co/apps/dashboard/packages/ui";
        assert_eq!(
            elide_middle(path, '/', 36),
            "~/code/\u{2026}/apps/dashboard/packages/ui"
        );
        assert_eq!(elide_middle(path, '/', 24), "~/code/\u{2026}/packages/ui");
        // The last name stays, even past the budget.
        assert_eq!(elide_middle(path, '/', 4), "~/code/\u{2026}/ui");
    }

    #[test]
    fn an_absolute_path_keeps_its_first_directory() {
        assert_eq!(
            elide_middle("/var/lib/docker/overlay2/3f9c/diff", '/', 25),
            "/var/\u{2026}/overlay2/3f9c/diff"
        );
    }

    #[test]
    fn a_windows_path_splits_on_its_own_separator() {
        assert_eq!(
            elide_middle(r"C:\Users\pat\AppData\Local\Temp\build", '\\', 22),
            "C:\\Users\\\u{2026}\\Temp\\build"
        );
    }

    #[test]
    fn nothing_to_drop_returns_the_path() {
        assert_eq!(
            elide_middle("~/a-very-long-directory-name", '/', 8),
            "~/a-very-long-directory-name"
        );
        assert_eq!(elide_middle("~/one/two", '/', 4), "~/one/two");
    }

    fn counted(path: &str, entries: Option<u64>) -> Item {
        Item {
            entries,
            ..item(path, 1, None)
        }
    }

    /// The broken rule: one big item read "0 of 1" until it was gone.
    /// Its progress follows the worker's count against the scan's.
    #[test]
    fn one_item_moves_with_its_entries() {
        let mut list = RunList::new(vec![counted("/r/a", Some(1_000_000))]);
        assert!(list.progress(true).fraction.abs() < 1e-6);
        list.note_progress(900_000);
        let progress = list.progress(true);
        assert!((progress.fraction - 0.9).abs() < 1e-6);
        assert_eq!(progress.entries, Some((900_000, 1_000_000)));
        // More than the scan saw holds the item just short of its end, not
        // at or past it, until it settles.
        list.note_progress(1_005_000);
        assert_eq!(list.progress(true).entries, Some((999_999, 1_000_000)));
        assert!(list.progress(true).fraction < 1.0);
        list.settle(Path::new("/r/a"), &Ok(()));
        assert_eq!(list.progress(true).entries, Some((1_000_000, 1_000_000)));
    }

    /// Without every item's count it weighs items equally, the one in
    /// hand by its own share where it has one.
    #[test]
    fn an_uncounted_item_weighs_items_equally() {
        let mut list = RunList::new(vec![
            counted("/r/a", Some(100)),
            counted("/r/b", None),
        ]);
        list.note_progress(50);
        let progress = list.progress(true);
        assert_eq!(progress.entries, None);
        assert!((progress.fraction - 0.25).abs() < 1e-6);
    }

    /// Shrunk from `progress_only_moves_forward`: a report behind a newer
    /// one, for the same item, kept the bar where the newer one put it.
    #[test]
    fn an_older_report_never_moves_the_bar_back() {
        let mut list = RunList::new(vec![counted("/r/a", Some(201))]);
        list.note_progress(201);
        let newer = list.progress(true);
        list.note_progress(0);
        assert_eq!(list.progress(true), newer);
    }

    /// A move to the trash or an owner's command reports no entries, so
    /// its bar counts items, as its label does, even where the scan
    /// counted every item's entries.
    #[test]
    fn a_run_without_entry_reports_weighs_items() {
        let mut list = RunList::new(vec![
            counted("/r/big", Some(1_000_000)),
            counted("/r/small", Some(1)),
        ]);
        list.settle(Path::new("/r/big"), &Ok(()));
        let progress = list.progress(false);
        assert_eq!(progress.entries, None);
        assert!((progress.fraction - 0.5).abs() < 1e-6);
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        /// Whatever the worker reports and however items end, progress
        /// stays within 0 and 1, never goes back, and reads 1 once every
        /// item is settled.
        #[test]
        fn progress_only_moves_forward(
            items in proptest::collection::vec(
                proptest::option::weighted(0.9, 0_u64..1_000), 1..6),
            reports in proptest::collection::vec(
                proptest::collection::vec(0_u64..1_200, 0..5), 6),
            failed in proptest::collection::vec(proptest::bool::ANY, 6),
        ) {
            let paths: Vec<String> =
                (0..items.len()).map(|index| format!("/r/{index}")).collect();
            let mut list = RunList::new(
                items
                    .iter()
                    .zip(&paths)
                    .map(|(entries, path)| counted(path, *entries))
                    .collect(),
            );
            let mut last = list.progress(true).fraction;
            for (index, path) in paths.iter().enumerate() {
                // In any order: a report can arrive behind a newer one.
                for entries in reports[index].iter().copied() {
                    list.note_progress(entries);
                    let now = list.progress(true);
                    proptest::prop_assert!((0.0..=1.0).contains(&now.fraction));
                    proptest::prop_assert!(now.fraction >= last - 1e-6);
                    if let Some((done, all)) = now.entries {
                        proptest::prop_assert!(done <= all);
                    }
                    // An item is in hand: the run is not finished.
                    proptest::prop_assert!(now.fraction < 1.0);
                    last = now.fraction;
                }
                let outcome = if failed[index] {
                    Err("denied".to_string())
                } else {
                    Ok(())
                };
                list.settle(Path::new(path), &outcome);
                let now = list.progress(true).fraction;
                proptest::prop_assert!(now >= last - 1e-6);
                last = now;
            }
            proptest::prop_assert!((last - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn reports_settle_their_items_in_order() {
        let mut list = RunList::new(vec![
            item("/r/a", 10, Some(4)),
            item("/r/b", 20, Some(20)),
            item("/r/c", 30, Some(30)),
        ]);
        assert_eq!(list.current(), Some(0));
        assert_eq!(list.settle(Path::new("/r/a"), &Ok(())), Some(0));
        assert_eq!(list.current(), Some(1));
        assert_eq!(
            list.settle(Path::new("/r/b"), &Err("denied".into())),
            Some(1)
        );
        assert_eq!(list.current(), Some(2));
        let totals = list.totals();
        assert_eq!(totals.removed, 1);
        assert_eq!(totals.failed, 1);
        assert_eq!(totals.reported_done, 10);
        assert_eq!(totals.reported_all, 60);
        assert_eq!(totals.private_done, Some(4));
        assert_eq!(totals.private_all, Some(54));
        assert_eq!(list.items[1].status, Status::Failed("denied".into()));
        // A path it never listed settles no item, but a failure still
        // counts.
        assert_eq!(list.settle(Path::new(""), &Err("x".into())), None);
        assert_eq!(list.totals().failed, 1);
        assert_eq!(list.totals().failed_all(), 2);
        assert_eq!(list.settle(Path::new(""), &Ok(())), None);
        assert_eq!(list.totals().failed_all(), 2);
        assert_eq!(list.settle(Path::new("/r/c"), &Ok(())), Some(2));
        assert_eq!(list.current(), None);
        let removed: Vec<_> =
            list.removed().map(|target| target.path.clone()).collect();
        assert_eq!(removed, [Path::new("/r/a"), Path::new("/r/c")]);
    }

    #[test]
    fn one_unknown_private_part_makes_the_total_unknown() {
        let list = RunList::new(vec![
            item("/r/a", 10, Some(4)),
            item("/r/b", 20, None),
        ]);
        assert_eq!(list.totals().private_all, None);
        assert_eq!(list.totals().private_done, Some(0));
    }

    #[test]
    fn an_item_says_why_it_is_listed() {
        let mut build = item("/r/target", 1, None);
        build.reclaim = Some(Reclaim::BuildOutput);
        build.category = Category::Code;
        assert_eq!(build.kind(), Some("build output"));
        let mut media = item("/r/movies", 1, None);
        media.category = Category::Media;
        assert_eq!(media.kind(), Some("media"));
        assert_eq!(item("/r/x", 1, None).kind(), None);
    }

    /// Scaling audit: `elide_middle` must scan characters linearly in path
    /// length across `n`, `2n`, `4n` deep paths rather than re-summing the
    /// suffix on every step (`O(k^2)`).
    #[test]
    fn elide_middle_work_scales_linearly_with_depth() {
        for depth in [64_usize, 128, 256] {
            let path = (0..depth)
                .map(|i| format!("seg{i:03}"))
                .collect::<Vec<_>>()
                .join("/");
            // Budget just short of the full path so elision walks almost every
            // component from the tail back toward the head.
            let budget = path.chars().count().saturating_sub(1);
            ELIDE_CHAR_VISITS.set(0);
            let elided = elide_middle(&path, '/', budget);
            let visits = ELIDE_CHAR_VISITS.get();
            assert!(elided.contains('\u{2026}'), "{elided}");
            assert!(
                visits <= path.chars().count() * 2,
                "depth={depth}: expected linear char visits (<= {}), got {visits}",
                path.chars().count() * 2
            );
        }
    }
}

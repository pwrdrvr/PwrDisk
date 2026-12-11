//! The Logs window's model: `main.log`'s lines, parsed, filtered and
//! followed. Plain data and file reads; `logs_window.rs` draws it. Ported
//! from PwrRoute's `log_view.rs`, so the family's viewers behave alike.
//!
//! The file is the source, so the window shows lines from earlier launches
//! and from the other processes that write it (`diag_log`), and the log
//! never carries a scanned path to begin with. On open the window reads
//! `main.old.log` and `main.log`, keeps the last [`MAX_LINES`], then reads
//! only what was appended; a file that shrank, or another file under the
//! same name, was rotated, and is read again from the top.
//!
//! What the window shows is [`LogView::rows`]: the lines the levels let
//! through, and with a search in Filter mode only the matches, the context
//! around them and a gap row for each run hidden between; the mark, when
//! there is one, is a row of its own after the line it was dropped on.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::ops::Range;
use std::path::PathBuf;

use gpui_kit::SharedString;
use serde::{Deserialize, Serialize};

/// Lines kept in the window. `main.log` rotates at a megabyte into
/// `main.old.log`, so this holds both files' lines with room to spare.
pub const MAX_LINES: usize = 20_000;

/// The Context choices: lines kept on each side of a match.
pub const CONTEXT_CHOICES: [usize; 4] = [0, 1, 3, 5];

/// A line's level, as `diag_log` writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Level {
    Error,
    Warn,
    Info,
    /// Debug and trace: shown together.
    Debug,
}

impl Level {
    pub const ALL: [Self; 4] =
        [Self::Error, Self::Warn, Self::Info, Self::Debug];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Error => "Error",
            Self::Warn => "Warning",
            Self::Info => "Info",
            Self::Debug => "Debug",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        match word {
            "ERROR" => Some(Self::Error),
            "WARN" => Some(Self::Warn),
            "INFO" => Some(Self::Info),
            "DEBUG" | "TRACE" => Some(Self::Debug),
            _ => None,
        }
    }

    const fn index(self) -> usize {
        self as usize
    }
}

/// What a search does to the lines.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "camelCase")]
pub enum SearchMode {
    /// Only the matching lines stay, with their context.
    #[default]
    Filter,
    /// Every line stays and the matches are marked.
    Highlight,
}

impl SearchMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Filter => "filter",
            Self::Highlight => "highlight",
        }
    }
}

/// One line of the log: `TIME LEVEL target: message`. A line in another
/// shape (a panic's continuation, a hand edit) is all message, at Info.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLine {
    /// The stamp, as written: `2026-10-24T07:31:02.123-04:00`.
    pub time: String,
    pub level: Level,
    /// Where the level word is in the line, in bytes.
    pub level_range: std::ops::Range<usize>,
    /// Where the target is, when the line names one.
    pub target_range: Option<std::ops::Range<usize>>,
    pub message: String,
    /// The line as the file has it, kept so Copy is byte-exact and a row
    /// draws without rebuilding it.
    raw: SharedString,
    /// `raw` in lowercase, for the search.
    lower: String,
    /// Characters in `raw`: how wide the line is unwrapped, in a mono face.
    chars: usize,
    /// It matches the current search: set when the line arrives and when
    /// the query changes, so a poll searches only the new lines.
    hit: bool,
}

impl LogLine {
    pub fn parse(line: &str) -> Self {
        let parsed = (|| {
            let (time, rest) = line.split_once(' ')?;
            if !time.as_bytes().first()?.is_ascii_digit() {
                return None;
            }
            // Byte offsets into `line` of a slice of it.
            let at =
                |part: &str| part.as_ptr() as usize - line.as_ptr() as usize;
            let (word, after) = rest.trim_start().split_once(' ')?;
            let level = Level::parse(word)?;
            let after = after.trim_start();
            let (target, message) =
                after.split_once(": ").unwrap_or(("", after));
            let level_start = at(word);
            let target_start = at(after);
            Some(Self {
                time: time.to_owned(),
                level,
                level_range: level_start..level_start + word.len(),
                target_range: (!target.is_empty())
                    .then(|| target_start..target_start + target.len()),
                message: message.to_owned(),
                raw: SharedString::default(),
                lower: String::new(),
                chars: 0,
                hit: false,
            })
        })();
        let mut parsed = parsed.unwrap_or_else(|| Self {
            time: String::new(),
            level: Level::Info,
            level_range: 0..0,
            target_range: None,
            message: line.to_owned(),
            raw: SharedString::default(),
            lower: String::new(),
            chars: 0,
            hit: false,
        });
        parsed.lower = line.to_lowercase();
        parsed.chars = line.chars().count();
        parsed.raw = SharedString::from(line.to_owned());
        parsed
    }

    /// The line as the file has it.
    pub const fn raw(&self) -> &SharedString {
        &self.raw
    }

    /// The line in lowercase, as the search reads it.
    pub fn lower(&self) -> &str {
        &self.lower
    }

    /// Case-insensitive: every word of the query is somewhere in the line.
    pub fn matches(&self, words: &[String]) -> bool {
        words.iter().all(|word| self.lower.contains(word.as_str()))
    }
}

/// How a line row is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Shown {
    /// No search, or a line that does not match in Highlight mode.
    Plain,
    /// It matches the search.
    Match,
    /// Kept around a match, or shown from an opened gap.
    Context,
}

/// One row of the viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    /// A line, by index into [`LogView::lines`].
    Line { index: usize, shown: Shown },
    /// Lines hidden between matches: the first one's number and how many.
    Gap { first: usize, count: usize },
    /// The mark.
    Mark,
}

/// A row by what it shows, not where: the same key on two reads is the same
/// row, drawn the same height. Line numbers outlive the lines dropped from
/// the front, so the list keeps its measurements across a poll.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowKey {
    Line { number: usize, shown: Shown },
    Gap { first: usize, count: usize },
    Mark { after: usize },
}

/// A mark in the view, never in the file: after line `after`, dropped at
/// `label` ("12:39:00").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub after: usize,
    pub label: String,
}

/// The lines in the window and how they are filtered.
#[derive(Clone, Debug)]
pub struct LogView {
    /// Oldest first. The number of `lines[i]` is `first_number + i`.
    pub lines: Vec<LogLine>,
    /// The number of the first line kept, counting from 1 since the window
    /// read its files.
    pub first_number: usize,
    /// Older lines were dropped past [`MAX_LINES`].
    pub truncated: bool,
    /// The levels shown.
    pub levels: [bool; 4],
    pub mode: SearchMode,
    /// Lines kept on each side of a match in Filter mode.
    pub context: usize,
    query_words: Vec<String>,
    /// Indexes into `lines` that pass the levels and match the search.
    matches: Vec<usize>,
    /// The current match, by number.
    active: Option<usize>,
    /// Gaps opened by a click, by their first line's number.
    opened: BTreeSet<usize>,
    mark: Option<Mark>,
    rows: Vec<Row>,
    /// Indexes into `lines` of the line rows, in order.
    visible: Vec<usize>,
    /// Characters in the longest line shown.
    widest: usize,
    /// Lines kept at each level, kept as lines come and go.
    counts: [usize; 4],
    /// Bumped whenever the rows are rebuilt.
    generation: u64,
}

impl Default for LogView {
    fn default() -> Self {
        Self::with([true, true, true, false], SearchMode::Filter, 0)
    }
}

impl LogView {
    /// An empty view with remembered settings: the levels shown, the
    /// search mode and the context.
    pub const fn with(
        levels: [bool; 4],
        mode: SearchMode,
        context: usize,
    ) -> Self {
        Self {
            lines: Vec::new(),
            first_number: 1,
            truncated: false,
            levels,
            mode,
            context,
            query_words: Vec::new(),
            matches: Vec::new(),
            active: None,
            opened: BTreeSet::new(),
            mark: None,
            rows: Vec::new(),
            visible: Vec::new(),
            widest: 0,
            counts: [0; 4],
            generation: 0,
        }
    }

    /// Starts over with `text`, as read from the files. Numbers start
    /// again at 1, so the mark and the opened gaps go.
    pub fn replace(&mut self, text: &str) {
        self.lines.clear();
        self.counts = [0; 4];
        self.first_number = 1;
        self.truncated = false;
        self.mark = None;
        self.opened.clear();
        self.active = None;
        self.append(text);
    }

    /// Adds complete lines, dropping the oldest past [`MAX_LINES`].
    /// Returns how many of the added lines are errors.
    pub fn append(&mut self, text: &str) -> usize {
        let mut errors = 0;
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let mut line = LogLine::parse(line);
            line.hit = line.matches(&self.query_words);
            self.counts[line.level.index()] += 1;
            errors += usize::from(line.level == Level::Error);
            self.lines.push(line);
        }
        if self.lines.len() > MAX_LINES {
            let drop = self.lines.len() - MAX_LINES;
            for line in self.lines.drain(..drop) {
                self.counts[line.level.index()] -= 1;
            }
            self.first_number += drop;
            self.truncated = true;
        }
        self.refilter();
        errors
    }

    pub fn set_query(&mut self, query: &str) {
        self.query_words =
            query.split_whitespace().map(str::to_lowercase).collect();
        for line in &mut self.lines {
            line.hit = line.matches(&self.query_words);
        }
        self.opened.clear();
        // A new search starts at its first match.
        self.active = None;
        self.refilter();
    }

    pub const fn searching(&self) -> bool {
        !self.query_words.is_empty()
    }

    pub fn set_mode(&mut self, mode: SearchMode) {
        self.mode = mode;
        self.opened.clear();
        self.refilter();
    }

    pub fn set_context(&mut self, lines: usize) {
        self.context = lines;
        self.opened.clear();
        self.refilter();
    }

    pub fn toggle_level(&mut self, level: Level) {
        let slot = &mut self.levels[level.index()];
        *slot = !*slot;
        self.refilter();
    }

    pub const fn shows(&self, level: Level) -> bool {
        self.levels[level.index()]
    }

    /// Shows the lines of the gap that starts at line `first`.
    pub fn open_gap(&mut self, first: usize) {
        self.opened.insert(first);
        self.refilter();
    }

    /// The newest line's number, when there are lines.
    pub const fn newest(&self) -> Option<usize> {
        if self.lines.is_empty() {
            None
        } else {
            Some(self.first_number + self.lines.len() - 1)
        }
    }

    /// Drops the mark after the newest line, replacing any other.
    pub fn set_mark(&mut self, label: impl Into<String>) {
        let after = self.newest().unwrap_or(self.first_number - 1);
        self.mark = Some(Mark {
            after,
            label: label.into(),
        });
        self.refilter();
    }

    pub fn clear_mark(&mut self) {
        self.mark = None;
        self.refilter();
    }

    pub const fn mark(&self) -> Option<&Mark> {
        self.mark.as_ref()
    }

    /// The lines after the mark, by number, when any came in.
    pub fn since_mark(&self) -> Option<(usize, usize)> {
        let mark = self.mark.as_ref()?;
        let newest = self.newest()?;
        (newest > mark.after)
            .then(|| ((mark.after + 1).max(self.first_number), newest))
    }

    fn refilter(&mut self) {
        let levels = self.levels;
        let shown: Vec<usize> = (0..self.lines.len())
            .filter(|&index| levels[self.lines[index].level.index()])
            .collect();
        let searching = self.searching();
        self.matches = if searching {
            shown
                .iter()
                .copied()
                .filter(|&index| self.lines[index].hit)
                .collect()
        } else {
            Vec::new()
        };
        let mut rows = Vec::with_capacity(shown.len() + 2);
        if !searching {
            rows.extend(shown.iter().map(|&index| Row::Line {
                index,
                shown: Shown::Plain,
            }));
        } else if self.mode == SearchMode::Highlight {
            let mut matches = self.matches.iter().peekable();
            for &index in &shown {
                let matched = matches.next_if(|&&m| m == index).is_some();
                rows.push(Row::Line {
                    index,
                    shown: if matched { Shown::Match } else { Shown::Plain },
                });
            }
        } else {
            self.filter_rows(&shown, &mut rows);
        }
        if let Some(mark) = &self.mark {
            let first = self.first_number;
            let at = rows
                .iter()
                .position(|row| match row {
                    Row::Line { index, .. } => first + index > mark.after,
                    Row::Gap { first, .. } => *first > mark.after,
                    Row::Mark => false,
                })
                .unwrap_or(rows.len());
            rows.insert(at, Row::Mark);
        }
        self.visible = rows
            .iter()
            .filter_map(|row| match row {
                Row::Line { index, .. } => Some(*index),
                _ => None,
            })
            .collect();
        self.widest = self
            .visible
            .iter()
            .map(|&index| self.lines[index].chars)
            .max()
            .unwrap_or(0);
        self.rows = rows;
        self.generation += 1;
        self.keep_active();
    }

    /// Filter mode's rows: the matches, `context` lines around each, and a
    /// gap for every run between, unless that gap was opened.
    fn filter_rows(&self, shown: &[usize], rows: &mut Vec<Row>) {
        if self.matches.is_empty() {
            // Nothing matched: no rows, and the window says so.
            return;
        }
        let mut keep = vec![false; shown.len()];
        let mut matched = vec![false; shown.len()];
        let mut matches = self.matches.iter().peekable();
        for (at, &index) in shown.iter().enumerate() {
            if matches.next_if(|&&m| m == index).is_some() {
                matched[at] = true;
                let from = at.saturating_sub(self.context);
                let to = (at + self.context).min(shown.len() - 1);
                keep[from..=to].iter_mut().for_each(|k| *k = true);
            }
        }
        let mut at = 0;
        while at < shown.len() {
            if keep[at] {
                rows.push(Row::Line {
                    index: shown[at],
                    shown: if matched[at] {
                        Shown::Match
                    } else {
                        Shown::Context
                    },
                });
                at += 1;
                continue;
            }
            let start = at;
            while at < shown.len() && !keep[at] {
                at += 1;
            }
            let first = self.first_number + shown[start];
            if self.opened.contains(&first) {
                rows.extend(shown[start..at].iter().map(|&index| Row::Line {
                    index,
                    shown: Shown::Context,
                }));
            } else {
                rows.push(Row::Gap {
                    first,
                    count: at - start,
                });
            }
        }
    }

    /// The current match stays on its line while it matches; else it moves
    /// to the next match after it, or the last.
    fn keep_active(&mut self) {
        let first = self.first_number;
        let numbers = || self.matches.iter().map(|index| first + index);
        self.active = match self.active {
            _ if self.matches.is_empty() => None,
            None => numbers().next(),
            Some(active) => numbers()
                .find(|&number| number >= active)
                .or_else(|| numbers().next_back()),
        };
    }

    /// Changes whenever [`Self::rows`] may have.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// The rows the viewport shows, in order.
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn row_key(&self, row: Row) -> RowKey {
        match row {
            Row::Line { index, shown } => RowKey::Line {
                number: self.first_number + index,
                shown,
            },
            Row::Gap { first, count } => RowKey::Gap { first, count },
            Row::Mark => RowKey::Mark {
                after: self.mark.as_ref().map_or(0, |mark| mark.after),
            },
        }
    }

    /// The line at row `row` or, when that row is a gap or the mark, the
    /// nearest line row from it toward later rows (`later`) or earlier
    /// ones: the line a drag reaches when the list scrolls under a pointer
    /// held past an edge. `None` when no line row lies that way.
    pub fn line_near_row(&self, row: usize, later: bool) -> Option<usize> {
        let number = |row: &Row| match row {
            Row::Line { index, .. } => Some(self.first_number + index),
            Row::Gap { .. } | Row::Mark => None,
        };
        let row = row.min(self.rows.len().checked_sub(1)?);
        if later {
            self.rows[row..].iter().find_map(number)
        } else {
            self.rows[..=row].iter().rev().find_map(number)
        }
    }

    /// The row that shows line `number`, when one does.
    pub fn row_of(&self, number: usize) -> Option<usize> {
        let index = number.checked_sub(self.first_number)?;
        self.rows.iter().position(
            |row| matches!(row, Row::Line { index: i, .. } if *i == index),
        )
    }

    /// The shown lines' indexes into `lines`.
    pub fn visible(&self) -> &[usize] {
        &self.visible
    }

    /// Characters in the longest line shown.
    pub const fn widest(&self) -> usize {
        self.widest
    }

    /// Lines that match the search.
    pub const fn match_count(&self) -> usize {
        self.matches.len()
    }

    /// The current match's number.
    pub const fn active(&self) -> Option<usize> {
        self.active
    }

    /// The current match's place among the matches, from 1.
    pub fn active_place(&self) -> Option<usize> {
        let index = self.active?.checked_sub(self.first_number)?;
        self.matches.binary_search(&index).ok().map(|at| at + 1)
    }

    /// Moves to the next match (or the previous), around the ends. Returns
    /// its number.
    pub fn step(&mut self, forward: bool) -> Option<usize> {
        let count = self.matches.len();
        if count == 0 {
            return None;
        }
        let at = self.active_place().map_or(0, |place| place - 1);
        let next = if forward {
            (at + 1) % count
        } else {
            (at + count - 1) % count
        };
        self.active = Some(self.first_number + self.matches[next]);
        self.active
    }

    /// Lines at `level` among all kept, whatever the filter.
    pub const fn count(&self, level: Level) -> usize {
        self.counts[level.index()]
    }

    /// "1,204 lines", "12 of 1,204 lines shown" while the levels hide
    /// some, "4 of 1,204 lines match" while searching; " · 1 mark" with a
    /// mark down.
    pub fn summary(&self) -> String {
        let total = self.lines.len();
        let shown = self.visible.len();
        let lines = if total == 1 { "line" } else { "lines" };
        let mut summary = if self.searching() {
            format!(
                "{} of {} {lines} match",
                thousands(self.matches.len()),
                thousands(total)
            )
        } else if shown == total {
            format!("{} {lines}", thousands(total))
        } else {
            format!(
                "{} of {} {lines} shown",
                thousands(shown),
                thousands(total)
            )
        };
        if self.mark.is_some() {
            summary.push_str(" \u{b7} 1 mark");
        }
        summary
    }

    /// The shown lines numbered `low` through `high`, as indexes into
    /// [`Self::lines`]: what a line selection copies. Lines the levels or
    /// the search hide are not in it. A slice of [`Self::visible`], found
    /// by halving: the selection bar asks on every frame, and a drag or an
    /// autoscroll draws one per move or tick.
    pub fn shown_between(&self, low: usize, high: usize) -> &[usize] {
        let first = self.first_number;
        let from = self.visible.partition_point(|&index| first + index < low);
        let to = self.visible.partition_point(|&index| first + index <= high);
        &self.visible[from..to.max(from)]
    }

    /// The text `selection` covers, as Copy takes it: its part of each
    /// shown line between its ends, one line to a row. Hidden lines are
    /// left out, as a browser leaves out what it does not draw.
    pub fn text_of(&self, selection: &TextSelection) -> String {
        let (start, end) = selection.ordered();
        let mut parts = Vec::new();
        for &index in self.shown_between(start.number, end.number) {
            let raw = self.lines[index].raw();
            if let Some(range) =
                selection.range_in(self.first_number + index, raw)
            {
                parts.push(&raw[range]);
            }
        }
        parts.join("\n")
    }

    /// Characters in [`Self::text_of`], counted without building it. A
    /// line between the ends is whole, so its kept count serves; only the
    /// two end lines are counted out.
    pub fn text_chars(&self, selection: &TextSelection) -> usize {
        let (start, end) = selection.ordered();
        let mut parts = 0_usize;
        let mut chars = 0;
        for &index in self.shown_between(start.number, end.number) {
            let line = &self.lines[index];
            let number = self.first_number + index;
            if number != start.number && number != end.number {
                if line.chars > 0 {
                    parts += 1;
                    chars += line.chars;
                }
            } else if let Some(range) = selection.range_in(number, line.raw()) {
                parts += 1;
                chars += line.raw()[range].chars().count();
            }
        }
        // One newline between each two parts.
        chars + parts.saturating_sub(1)
    }

    /// Whether `selection` covers any shown text: what Copy takes it for.
    /// Stops at the first shown line with some.
    pub fn text_shows(&self, selection: &TextSelection) -> bool {
        let (start, end) = selection.ordered();
        self.shown_between(start.number, end.number)
            .iter()
            .any(|&index| {
                selection
                    .range_in(
                        self.first_number + index,
                        self.lines[index].raw(),
                    )
                    .is_some()
            })
    }
}

// ---- Selection -------------------------------------------------------------

/// A place in the text: line `number`, `offset` bytes into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TextPoint {
    pub number: usize,
    pub offset: usize,
}

/// Text picked with the pointer, from the press (`anchor`) to where the
/// pointer is now (`focus`), in either order. Like a browser's selection
/// it can run on across lines, by number, so a line that arrives or is
/// dropped never moves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextSelection {
    pub anchor: TextPoint,
    pub focus: TextPoint,
}

impl TextSelection {
    /// Nothing selected yet: a press, before the pointer moves.
    pub const fn caret(at: TextPoint) -> Self {
        Self {
            anchor: at,
            focus: at,
        }
    }

    /// Its ends, first to last.
    pub fn ordered(&self) -> (TextPoint, TextPoint) {
        (self.anchor.min(self.focus), self.anchor.max(self.focus))
    }

    /// No text between its ends, whatever the lines hold.
    pub fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }

    /// The bytes of line `number`, whose text is `raw`, inside the
    /// selection, cut at character boundaries; `None` when there are
    /// none.
    pub fn range_in(&self, number: usize, raw: &str) -> Option<Range<usize>> {
        let (start, end) = self.ordered();
        if number < start.number || number > end.number {
            return None;
        }
        let from = if number == start.number {
            boundary(raw, start.offset)
        } else {
            0
        };
        let to = if number == end.number {
            boundary(raw, end.offset)
        } else {
            raw.len()
        };
        (from < to).then_some(from..to)
    }
}

/// `offset` moved back to the nearest character boundary in `raw`, and no
/// further than its end: a pointer's offset never cuts a character.
pub const fn boundary(raw: &str, offset: usize) -> usize {
    raw.floor_char_boundary(offset)
}

/// What a double-click picks around byte `offset` of `raw`: a run of
/// letters, digits and `_`, a run of spaces, or one other character. At
/// the end of the line it is the last character's word.
pub fn word_range(raw: &str, offset: usize) -> Range<usize> {
    #[derive(PartialEq, Eq)]
    enum Class {
        Word,
        Space,
        Other,
    }
    let class = |ch: char| {
        if ch.is_alphanumeric() || ch == '_' {
            Class::Word
        } else if ch.is_whitespace() {
            Class::Space
        } else {
            Class::Other
        }
    };
    let mut at = boundary(raw, offset);
    let Some(ch) = raw[at..]
        .chars()
        .next()
        .or_else(|| raw[..at].chars().next_back())
    else {
        return 0..0;
    };
    if at == raw.len() {
        at -= ch.len_utf8();
    }
    let kind = class(ch);
    if kind == Class::Other {
        return at..at + ch.len_utf8();
    }
    let start = raw[..at]
        .char_indices()
        .rev()
        .take_while(|(_, ch)| class(*ch) == kind)
        .last()
        .map_or(at, |(start, _)| start);
    let end = raw[at..]
        .char_indices()
        .find(|(_, ch)| class(*ch) != kind)
        .map_or(raw.len(), |(end, _)| at + end);
    start..end
}

/// What a held button is dragging.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Drag {
    #[default]
    Idle,
    /// Pressed on a line number: passing over other numbers extends the
    /// line selection to them.
    Lines,
    /// Pressed in a line's text: moving picks text.
    Text,
}

/// What Copy takes: the text selection while there is one, as a browser's
/// copy takes what is highlighted, else the selected lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopySource {
    Nothing,
    Text(TextSelection),
    Lines(usize, usize),
}

/// The window's selections: lines picked in the number gutter, text
/// picked in the lines, and what the held button is dragging. Plain data,
/// so the rules are tested without a window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// Selected lines, by number: the anchor and the other end.
    pub lines: Option<(usize, usize)>,
    /// The far end moves with new lines: Select since mark, or a
    /// Shift-click or drag that reached the newest line. A plain click or
    /// Select All stays put.
    pub follows_tail: bool,
    /// Text picked in the lines, even when nothing is between its ends.
    pub text: Option<TextSelection>,
    pub drag: Drag,
    /// The word or line a double- or triple-click picked, first to last:
    /// a drag from there keeps it whole and grows from its far side, as a
    /// browser's does, rather than shrinking it to the pointer.
    unit: Option<(TextPoint, TextPoint)>,
}

impl Selection {
    /// Selects line `number`, or with `extend` moves the selection's far
    /// end to it, keeping its anchor. `newest` is the newest line's
    /// number.
    pub fn pick_line(
        &mut self,
        number: usize,
        extend: bool,
        newest: Option<usize>,
    ) {
        self.lines = match (self.lines, extend) {
            (Some((anchor, _)), true) => Some((anchor, number)),
            _ => Some((number, number)),
        };
        self.follows_tail = extend && newest == Some(number);
    }

    /// A press on line `number`'s gutter: [`Self::pick_line`], and a drag
    /// from here extends the selection. Picked text goes, as a browser
    /// drops its range for a line pick.
    pub fn press_line(
        &mut self,
        number: usize,
        extend: bool,
        newest: Option<usize>,
    ) {
        self.text = None;
        self.unit = None;
        self.drag = Drag::Lines;
        self.pick_line(number, extend, newest);
    }

    /// The button, held since a gutter press, is over line `number`: the
    /// selection's far end follows it, either way from the anchor.
    /// Returns whether the selection changed.
    pub fn drag_line(&mut self, number: usize, newest: Option<usize>) -> bool {
        match (self.drag, self.lines) {
            (Drag::Lines, Some((_, end))) if end != number => {
                self.pick_line(number, true, newest);
                true
            }
            _ => false,
        }
    }

    /// A press in line `at.number`'s text, whose text is `raw`: a click
    /// puts the caret there, a double-click picks the word, a triple-click
    /// the line, and Shift moves the far end of the picked text. Returns
    /// whether text is now selected: the window then stops following, so
    /// the text cannot move under the pointer.
    pub fn press_text(
        &mut self,
        at: TextPoint,
        clicks: usize,
        extend: bool,
        raw: &str,
    ) -> bool {
        let at = TextPoint {
            number: at.number,
            offset: boundary(raw, at.offset),
        };
        let line = |range: Range<usize>| TextSelection {
            anchor: TextPoint {
                number: at.number,
                offset: range.start,
            },
            focus: TextPoint {
                number: at.number,
                offset: range.end,
            },
        };
        let (text, unit) = match (self.text, extend, clicks) {
            (Some(text), true, _) => (
                TextSelection {
                    anchor: text.anchor,
                    focus: at,
                },
                None,
            ),
            (_, _, 2) => {
                let word = line(word_range(raw, at.offset));
                (word, Some(word.ordered()))
            }
            (_, _, 3..) => {
                let whole = line(0..raw.len());
                (whole, Some(whole.ordered()))
            }
            _ => (TextSelection::caret(at), None),
        };
        self.unit = unit;
        self.text = Some(text);
        self.drag = Drag::Text;
        !text.is_empty()
    }

    /// The button, held since a press in the text, is over `at`: the
    /// picked text runs from the press to it. Returns whether text is now
    /// selected, as [`Self::press_text`] does.
    pub fn drag_text(&mut self, at: TextPoint) -> bool {
        let unit = self.unit;
        match (self.drag, &mut self.text) {
            (Drag::Text, Some(text)) => {
                *text = match unit {
                    Some((start, end)) if at < start => TextSelection {
                        anchor: end,
                        focus: at,
                    },
                    Some((start, end)) => TextSelection {
                        anchor: start,
                        focus: at.max(end),
                    },
                    None => TextSelection {
                        anchor: text.anchor,
                        focus: at,
                    },
                };
                !text.is_empty()
            }
            _ => false,
        }
    }

    /// The button came up, anywhere: the drag is over.
    pub const fn release(&mut self) {
        self.drag = Drag::Idle;
    }

    /// Picked text with something between its ends.
    pub fn active_text(&self) -> Option<TextSelection> {
        self.text.filter(|text| !text.is_empty())
    }

    /// The selected lines, low to high, by number.
    pub fn lines_ordered(&self) -> Option<(usize, usize)> {
        self.lines.map(|(a, b)| (a.min(b), a.max(b)))
    }

    pub fn copy_source(&self) -> CopySource {
        if let Some(text) = self.active_text() {
            CopySource::Text(text)
        } else if let Some((low, high)) = self.lines_ordered() {
            CopySource::Lines(low, high)
        } else {
            CopySource::Nothing
        }
    }

    /// Both selections go; a drag in progress ends.
    pub const fn clear(&mut self) {
        *self = Self {
            lines: None,
            follows_tail: false,
            text: None,
            drag: Drag::Idle,
            unit: None,
        };
    }

    /// A following line selection that ended on the newest line before
    /// a read grows with the lines that came after it, so Copy at the end
    /// of a repro takes them too.
    pub const fn follow(
        &mut self,
        newest_before: Option<usize>,
        newest: Option<usize>,
    ) {
        let (true, Some((anchor, end)), Some(before), Some(newest)) =
            (self.follows_tail, self.lines, newest_before, newest)
        else {
            return;
        };
        if end == before {
            self.lines = Some((anchor, newest));
        }
    }
}

/// 12345 as "12,345".
pub fn thousands(value: usize) -> String {
    crate::diagnostics::thousands(value as u64)
}

/// Follows `main.log`: what was read so far, and where.
#[derive(Debug)]
pub struct Tail {
    pub path: PathBuf,
    /// Bytes of `main.log` already read.
    offset: u64,
    /// A partial last line, kept as bytes until its newline arrives: a
    /// read can stop inside a character, and decoding then would mangle
    /// it.
    pending: Vec<u8>,
    /// The file read, so a rotation is noticed even after the new file grew
    /// past the old offset.
    identity: Option<u64>,
    /// `main.log` was not there at the last full read: read everything
    /// again once it is (Windows has no inode to tell a new file by).
    missing: bool,
}

/// What a poll found.
#[derive(Debug, PartialEq, Eq)]
pub enum Read {
    /// Everything again: the first read, or the file was rotated.
    All(String),
    /// Lines appended since the last read.
    More(String),
    Nothing,
}

impl Tail {
    pub const fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            pending: Vec::new(),
            identity: None,
            missing: false,
        }
    }

    /// `main.old.log` beside it.
    fn old_path(&self) -> PathBuf {
        self.path.with_file_name("main.old.log")
    }

    /// The whole history: `main.old.log`, then `main.log`. A `main.log`
    /// not there yet (just rotated, nothing written since) is empty; the
    /// next poll that finds it reads everything again.
    pub fn read_all(&mut self) -> io::Result<String> {
        let old = std::fs::read(self.old_path()).unwrap_or_default();
        let mut current = Vec::new();
        match File::open(&self.path) {
            Ok(mut file) => {
                self.identity = identity(&file.metadata()?);
                self.missing = false;
                file.read_to_end(&mut current)?;
            }
            // Not there yet, rotated or never written: shown as no output,
            // and read again once it appears.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.identity = None;
                self.missing = true;
            }
            Err(error) => return Err(error),
        }
        self.offset = current.len() as u64;
        let mut bytes = old;
        if bytes.last().is_some_and(|&byte| byte != b'\n') {
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(&current);
        self.pending.clear();
        Ok(self.complete_lines(bytes))
    }

    /// What changed since the last read.
    pub fn poll(&mut self) -> io::Result<Read> {
        let metadata = std::fs::metadata(&self.path)?;
        let len = metadata.len();
        if self.missing
            || len < self.offset
            || identity(&metadata) != self.identity
        {
            return self.read_all().map(Read::All);
        }
        if len == self.offset {
            return Ok(Read::Nothing);
        }
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(self.offset))?;
        let mut bytes = Vec::new();
        file.take(len - self.offset).read_to_end(&mut bytes)?;
        self.offset += bytes.len() as u64;
        let mut joined = std::mem::take(&mut self.pending);
        joined.extend_from_slice(&bytes);
        let text = self.complete_lines(joined);
        Ok(if text.is_empty() {
            Read::Nothing
        } else {
            Read::More(text)
        })
    }

    /// `bytes` up to its last newline, decoded; the rest waits in
    /// `pending`. A newline byte never sits inside a UTF-8 character, so
    /// what is decoded holds only whole ones.
    fn complete_lines(&mut self, mut bytes: Vec<u8>) -> String {
        if let Some(end) = bytes.iter().rposition(|&byte| byte == b'\n') {
            self.pending = bytes.split_off(end + 1);
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            self.pending = bytes;
            String::new()
        }
    }
}

/// Which file a path names now: its inode where there is one.
#[cfg(unix)]
#[allow(
    clippy::unnecessary_wraps,
    reason = "Windows has no inode, and both share one signature"
)]
fn identity(metadata: &std::fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    Some(metadata.ino())
}

#[cfg(not(unix))]
const fn identity(_: &std::fs::Metadata) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &str = "2026-10-24T07:31:02.123-04:00 INFO  pwrdisk::scan: \
                        local scan finished: 1204 files in 0.4 s";
    const WARN: &str = "2026-10-24T07:31:03.000-04:00 WARN  \
                        pwrdisk::updater: GitHub said 403";

    #[test]
    fn a_line_parses_into_time_level_target_and_message() {
        let line = LogLine::parse(INFO);
        assert_eq!(line.time, "2026-10-24T07:31:02.123-04:00");
        assert_eq!(line.level, Level::Info);
        assert_eq!(&INFO[line.level_range.clone()], "INFO");
        assert_eq!(
            line.target_range.clone().map(|range| &INFO[range]),
            Some("pwrdisk::scan")
        );
        assert_eq!(line.message, "local scan finished: 1204 files in 0.4 s");
        assert_eq!(line.raw().as_ref(), INFO);
        assert_eq!(LogLine::parse(WARN).level, Level::Warn);

        let odd = LogLine::parse("thread 'main' panicked");
        assert_eq!(odd.level, Level::Info);
        assert_eq!(odd.message, "thread 'main' panicked");
        assert_eq!(
            LogLine::parse("2026-10-24T07:31:02 TRACE gpui: x").level,
            Level::Debug
        );
    }

    #[test]
    fn levels_and_words_filter_the_lines() {
        let mut view = LogView::default();
        view.replace(&format!(
            "{INFO}\n{WARN}\n\
             2026-10-24T07:31:04.000-04:00 DEBUG pwrdisk::scan: 8 workers\n"
        ));
        assert_eq!(view.lines.len(), 3);
        // Debug is off by default.
        assert_eq!(view.visible(), [0, 1]);
        assert_eq!(view.summary(), "2 of 3 lines shown");
        view.toggle_level(Level::Debug);
        assert_eq!(view.visible(), [0, 1, 2]);
        assert_eq!(view.summary(), "3 lines");
        view.set_query("GITHUB 403");
        assert_eq!(view.visible(), [1]);
        view.set_query("");
        view.toggle_level(Level::Info);
        assert_eq!(view.visible(), [1, 2]);
        assert_eq!(view.count(Level::Warn), 1);
    }

    #[test]
    fn the_view_keeps_the_newest_lines() {
        let mut view = LogView::default();
        let text = numbered(0..MAX_LINES + 10, "07:31:02");
        view.replace(&text);
        assert_eq!(view.lines.len(), MAX_LINES);
        assert!(view.truncated);
        assert_eq!(view.first_number, 11);
        assert_eq!(view.lines[0].message, "line 10");
    }

    #[test]
    fn the_tail_follows_appends_partial_lines_and_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.log");
        std::fs::write(dir.path().join("main.old.log"), "old\n").unwrap();
        std::fs::write(&path, "one\ntw").unwrap();
        let mut tail = Tail::new(path.clone());
        assert_eq!(tail.read_all().unwrap(), "old\none\n");
        assert_eq!(tail.poll().unwrap(), Read::Nothing);

        let append = |text: &str| {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(text.as_bytes()).unwrap();
        };
        append("o\nthree\n");
        assert_eq!(tail.poll().unwrap(), Read::More("two\nthree\n".to_owned()));

        // Rotated: the old file is what main.log was, main.log starts over.
        std::fs::rename(&path, dir.path().join("main.old.log")).unwrap();
        std::fs::write(&path, "four\n").unwrap();
        assert_eq!(
            tail.poll().unwrap(),
            Read::All("one\ntwo\nthree\nfour\n".to_owned())
        );
    }

    #[test]
    fn just_after_a_rotation_the_old_file_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.log");
        std::fs::write(dir.path().join("main.old.log"), "old\n").unwrap();
        let mut tail = Tail::new(path.clone());
        assert_eq!(tail.read_all().unwrap(), "old\n");
        std::fs::write(&path, "new\n").unwrap();
        assert_eq!(tail.poll().unwrap(), Read::All("old\nnew\n".to_owned()));
        // With neither file there is no output yet, and the first line
        // written is read.
        let other = tempfile::tempdir().unwrap();
        let fresh = other.path().join("main.log");
        let mut none = Tail::new(fresh.clone());
        assert_eq!(none.read_all().unwrap(), "");
        std::fs::write(&fresh, "first\n").unwrap();
        assert_eq!(none.poll().unwrap(), Read::All("first\n".to_owned()));
    }

    #[test]
    fn a_character_cut_by_a_read_arrives_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.log");
        std::fs::write(&path, "").unwrap();
        let mut tail = Tail::new(path.clone());
        assert_eq!(tail.read_all().unwrap(), "");
        let line = "Settings \u{203a} Updates\n".as_bytes();
        // Up to the middle of the three-byte '›'.
        let cut = "Settings ".len() + 1;
        let append = |bytes: &[u8]| {
            use std::io::Write as _;
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(bytes)
                .unwrap();
        };
        append(&line[..cut]);
        assert_eq!(tail.poll().unwrap(), Read::Nothing);
        append(&line[cut..]);
        assert_eq!(
            tail.poll().unwrap(),
            Read::More("Settings \u{203a} Updates\n".to_owned())
        );
    }

    #[test]
    fn counts_follow_the_lines_kept() {
        let mut view = LogView::default();
        assert_eq!(view.append(&format!("{INFO}\n{WARN}\n")), 0);
        let error = "2026-10-24T07:31:05.000-04:00 ERROR pwrdisk: refused";
        assert_eq!(view.append(&format!("{error}\n")), 1);
        assert_eq!(view.count(Level::Error), 1);
        assert_eq!(view.count(Level::Warn), 1);
        let more = numbered(0..MAX_LINES, "07:31:06");
        view.append(&more);
        assert_eq!(view.count(Level::Error), 0);
        assert_eq!(view.count(Level::Warn), 0);
        assert_eq!(view.count(Level::Info), MAX_LINES);
    }

    /// Twelve lines, every fourth an error that says "failed".
    fn twelve() -> LogView {
        let mut view = LogView::default();
        let text: String = (1..=12)
            .map(|n| {
                if n % 4 == 0 {
                    format!(
                        "2026-10-24T07:31:02 ERROR pwrdisk::scan: \
                         scan {n} failed\n"
                    )
                } else {
                    format!(
                        "2026-10-24T07:31:02 INFO  pwrdisk::scan: \
                         scan {n} finished\n"
                    )
                }
            })
            .collect();
        view.replace(&text);
        view
    }

    /// `range` lines "line N", all at Info and at `time`.
    fn numbered(range: std::ops::Range<usize>, time: &str) -> String {
        use std::fmt::Write as _;
        range.fold(String::new(), |mut text, n| {
            let _ = writeln!(text, "2026-10-24T{time} INFO  pwrdisk: line {n}");
            text
        })
    }

    fn keys(view: &LogView) -> Vec<RowKey> {
        view.rows().iter().map(|row| view.row_key(*row)).collect()
    }

    #[test]
    fn filter_keeps_matches_and_context_and_gaps_the_rest() {
        use Shown::{Context, Match};
        let line = |number, shown| RowKey::Line { number, shown };
        let mut view = twelve();
        view.set_query("failed");
        assert_eq!(view.match_count(), 3);
        assert_eq!(
            keys(&view),
            [
                RowKey::Gap { first: 1, count: 3 },
                line(4, Match),
                RowKey::Gap { first: 5, count: 3 },
                line(8, Match),
                RowKey::Gap { first: 9, count: 3 },
                line(12, Match),
            ]
        );
        assert_eq!(view.summary(), "3 of 12 lines match");

        // ±1 keeps a line on each side; the gaps shrink.
        view.set_context(1);
        assert_eq!(
            keys(&view),
            [
                RowKey::Gap { first: 1, count: 2 },
                line(3, Context),
                line(4, Match),
                line(5, Context),
                RowKey::Gap { first: 6, count: 1 },
                line(7, Context),
                line(8, Match),
                line(9, Context),
                RowKey::Gap {
                    first: 10,
                    count: 1
                },
                line(11, Context),
                line(12, Match),
            ]
        );
        assert_eq!(view.visible().len(), 8);

        // A clicked gap shows its lines, as context.
        view.open_gap(1);
        assert_eq!(keys(&view)[..2], [line(1, Context), line(2, Context)]);
        // A new search closes it again.
        view.set_query("scan 8");
        assert_eq!(view.match_count(), 1);
        assert_eq!(keys(&view)[0], RowKey::Gap { first: 1, count: 6 });

        // Nothing matches: no rows at all.
        view.set_query("nowhere");
        assert!(view.rows().is_empty());
        assert_eq!(view.summary(), "0 of 12 lines match");
    }

    #[test]
    fn highlight_keeps_every_line_and_marks_the_matches() {
        let mut view = twelve();
        view.set_mode(SearchMode::Highlight);
        view.set_query("failed");
        assert_eq!(view.rows().len(), 12);
        assert_eq!(
            keys(&view)[3],
            RowKey::Line {
                number: 4,
                shown: Shown::Match
            }
        );
        assert_eq!(
            keys(&view)[4],
            RowKey::Line {
                number: 5,
                shown: Shown::Plain
            }
        );
        // Levels still apply.
        view.toggle_level(Level::Info);
        assert_eq!(view.rows().len(), 3);
    }

    #[test]
    fn the_current_match_steps_around_and_stays_on_its_line() {
        let mut view = twelve();
        view.set_query("failed");
        assert_eq!((view.active(), view.active_place()), (Some(4), Some(1)));
        assert_eq!(view.step(true), Some(8));
        assert_eq!(view.step(true), Some(12));
        assert_eq!(view.step(true), Some(4));
        assert_eq!(view.step(false), Some(12));
        assert_eq!(view.active_place(), Some(3));
        // New lines do not move it.
        view.append(
            "2026-10-24T07:31:03 ERROR pwrdisk::scan: scan 13 failed\n",
        );
        assert_eq!((view.active(), view.active_place()), (Some(12), Some(3)));
        assert_eq!(view.match_count(), 4);
        // Hidden by a level with nothing left, there is none; shown
        // again, the search starts over at its first match.
        view.toggle_level(Level::Error);
        assert_eq!(view.active(), None);
        view.toggle_level(Level::Error);
        assert_eq!(view.active(), Some(4));
        view.set_query("");
        assert_eq!(view.active(), None);
        assert_eq!(view.step(true), None);
    }

    #[test]
    fn the_mark_sits_after_the_newest_line_and_selects_what_came_after() {
        let mut view = twelve();
        assert_eq!(view.since_mark(), None);
        view.set_mark("12:39:00");
        assert_eq!(view.mark().map(|mark| mark.after), Some(12));
        assert_eq!(view.rows().last(), Some(&Row::Mark));
        assert_eq!(view.since_mark(), None);
        assert_eq!(view.summary(), "12 lines \u{b7} 1 mark");
        view.append(
            "2026-10-24T07:31:03 INFO  pwrdisk::scan: scan 13 finished\n\
             2026-10-24T07:31:03 INFO  pwrdisk::scan: scan 14 finished\n",
        );
        assert_eq!(view.rows()[12], Row::Mark);
        assert_eq!(view.since_mark(), Some((13, 14)));
        // A second mark replaces the first.
        view.set_mark("12:40:00");
        assert_eq!(
            view.rows().iter().filter(|row| **row == Row::Mark).count(),
            1
        );
        assert_eq!(view.rows().last(), Some(&Row::Mark));
        // Filtered, it sits before the first row after it.
        view.set_query("failed");
        assert_eq!(view.rows().last(), Some(&Row::Mark));
        view.clear_mark();
        assert_eq!(view.mark(), None);
        // A rotation starts the numbers over, and the mark goes with them.
        view.set_mark("12:42:00");
        view.replace("2026-10-24T07:31:03 INFO  pwrdisk: one\n");
        assert_eq!(view.mark(), None);
    }

    #[test]
    fn lookups_count_from_the_first_line_kept() {
        let mut view = LogView::default();
        view.replace(&numbered(0..MAX_LINES + 10, "07:31:02"));
        assert_eq!(view.first_number, 11);
        // Numbers before the first kept line select nothing of it.
        assert!(view.shown_between(1, 10).is_empty());
        assert_eq!(view.shown_between(11, 12), [0, 1]);
        let newest = view.newest().unwrap();
        assert_eq!(view.shown_between(newest, newest + 5), [MAX_LINES - 1]);
        let pick = TextSelection {
            anchor: TextPoint {
                number: 3,
                offset: 0,
            },
            focus: TextPoint {
                number: 12,
                offset: 4,
            },
        };
        assert_eq!(
            view.text_of(&pick),
            format!("{}\n2026", view.lines[0].raw())
        );
        assert_eq!(view.text_chars(&pick), view.text_of(&pick).chars().count());
    }

    #[test]
    fn row_keys_survive_lines_dropped_from_the_front() {
        let mut view = LogView::default();
        let text = numbered(0..MAX_LINES, "07:31:02");
        view.replace(&text);
        let before = keys(&view);
        view.append("2026-10-24T07:31:02 INFO  pwrdisk: one more\n");
        let after = keys(&view);
        assert_eq!(after[..MAX_LINES - 1], before[1..]);
        assert_eq!(view.row_of(2), Some(0));
        assert_eq!(view.row_of(1), None);
        assert_eq!(
            view.widest(),
            "2026-10-24T07:31:02 INFO  pwrdisk: line 19999".len()
        );
    }

    // ---- Selection ---------------------------------------------------------

    use proptest::prelude::*;

    fn point(number: usize, offset: usize) -> TextPoint {
        TextPoint { number, offset }
    }

    fn picked(anchor: (usize, usize), focus: (usize, usize)) -> TextSelection {
        TextSelection {
            anchor: point(anchor.0, anchor.1),
            focus: point(focus.0, focus.1),
        }
    }

    #[test]
    fn a_double_click_picks_a_word_a_space_run_or_one_mark() {
        let raw = "scan  finished: 1204_files in 日本語!";
        let word = |offset| &raw[word_range(raw, offset)];
        assert_eq!(word(0), "scan");
        assert_eq!(word(3), "scan");
        assert_eq!(word(4), "  ");
        assert_eq!(word(14), ":");
        assert_eq!(word(17), "1204_files");
        // Inside a three-byte character: its word, not a cut.
        let japanese = raw.find('本').unwrap() + 1;
        assert_eq!(word(japanese), "日本語");
        // At or past the end: the last character's word.
        assert_eq!(word(raw.len()), "!");
        assert_eq!(word(raw.len() + 9), "!");
        assert_eq!(word_range("", 3), 0..0);
    }

    #[test]
    fn clicks_put_a_caret_pick_a_word_or_the_line() {
        let raw = "2026-10-24T07:31:02 INFO  pwrdisk: started";
        let mut select = Selection {
            lines: Some((1, 3)),
            ..Selection::default()
        };
        // One click: a caret, nothing to copy, and the lines stay.
        assert!(!select.press_text(point(5, 20), 1, false, raw));
        assert_eq!(select.copy_source(), CopySource::Lines(1, 3));
        // Two: the word under the pointer.
        assert!(select.press_text(point(5, 22), 2, false, raw));
        let CopySource::Text(text) = select.copy_source() else {
            panic!("text is copied first");
        };
        assert_eq!(text.range_in(5, raw).map(|r| &raw[r]), Some("INFO"));
        // Three: the whole line.
        assert!(select.press_text(point(5, 22), 3, false, raw));
        assert_eq!(
            select.active_text().and_then(|t| t.range_in(5, raw)),
            Some(0..raw.len())
        );
        // Shift moves the far end and keeps the anchor.
        select.press_text(point(5, 4), 1, false, raw);
        assert!(select.press_text(point(5, 10), 1, true, raw));
        assert_eq!(select.text, Some(picked((5, 4), (5, 10))));
        // A press in the gutter drops the text.
        select.press_line(2, false, Some(9));
        assert_eq!(select.text, None);
        assert_eq!(select.copy_source(), CopySource::Lines(2, 2));
    }

    #[test]
    fn a_drag_after_a_double_click_keeps_the_word_whole() {
        let raw = "pwrdisk::removal: 1 refused (protected path)";
        let at = raw.find("protected").unwrap();
        let word = at..at + "protected".len();
        let mut select = Selection::default();
        select.press_text(point(9, at + 4), 2, false, raw);
        // The pointer barely moves, still inside the word: all of it stays.
        assert!(select.drag_text(point(9, at + 4)));
        assert_eq!(select.text, Some(picked((9, at), (9, word.end))));
        // Right of it: from the word's start to the pointer.
        assert!(select.drag_text(point(9, raw.len())));
        assert_eq!(select.text, Some(picked((9, at), (9, raw.len()))));
        // Left of it, or onto an earlier line: from the word's end.
        assert!(select.drag_text(point(9, 2)));
        assert_eq!(select.text, Some(picked((9, word.end), (9, 2))));
        assert!(select.drag_text(point(8, 5)));
        assert_eq!(select.text, Some(picked((9, word.end), (8, 5))));
        // A triple-click's line stays whole the same way.
        select.press_text(point(9, 3), 3, false, raw);
        assert!(select.drag_text(point(9, 0)));
        assert_eq!(select.text, Some(picked((9, 0), (9, raw.len()))));
        // A plain click forgets the word.
        select.press_text(point(9, 3), 1, false, raw);
        select.drag_text(point(9, 1));
        assert_eq!(select.text, Some(picked((9, 3), (9, 1))));
    }

    #[test]
    fn picked_text_across_lines_leaves_out_hidden_lines() {
        let mut view = LogView::default();
        view.replace(
            "2026-10-24T07:31:02 INFO  pwrdisk: one\n\
             2026-10-24T07:31:02 DEBUG pwrdisk: hidden\n\
             2026-10-24T07:31:02 INFO  pwrdisk: three\n",
        );
        let at = "2026-10-24T07:31:02 INFO  pwrdisk: ".len();
        let text = picked((3, at + 3), (1, at));
        assert_eq!(
            view.text_of(&text),
            "one\n2026-10-24T07:31:02 INFO  pwrdisk: thr"
        );
        view.toggle_level(Level::Debug);
        assert!(view.text_of(&text).contains("hidden"));
    }

    #[derive(Clone, Debug)]
    enum Pointer {
        /// Over the gutter of the line row at this place among them.
        Over(usize),
        Release,
    }

    /// A view of `lines`, each a level (0 error to 3 debug) and whether it
    /// says "hit", shown with `levels` and, when `search`, filtered to the
    /// hits with `context` lines around them.
    fn view_of(
        lines: &[(usize, bool)],
        levels: [bool; 4],
        search: bool,
        context: usize,
    ) -> LogView {
        use std::fmt::Write as _;
        let mut text = String::new();
        for (n, (level, hit)) in lines.iter().enumerate() {
            let word = ["ERROR", "WARN", "INFO", "DEBUG"][*level];
            let say = if *hit { "hit" } else { "miss" };
            let _ =
                writeln!(text, "2026-10-24T07:31:02 {word} pwrdisk: {n} {say}");
        }
        let mut view = LogView::with(levels, SearchMode::Filter, context);
        view.replace(&text);
        if search {
            view.set_query("hit");
        }
        view
    }

    /// A word that may hold multi-byte characters.
    fn text_strategy() -> impl Strategy<Value = String> {
        proptest::collection::vec(
            prop_oneof![
                Just('a'),
                Just('Z'),
                Just('_'),
                Just('7'),
                Just(' '),
                Just(':'),
                Just('é'),
                Just('日'),
                Just('🎉'),
                Just('\u{203a}'),
            ],
            0..24,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    /// The byte where the character at or before `offset` starts, found
    /// by walking the characters: the oracle for [`boundary`].
    fn char_start(raw: &str, offset: usize) -> usize {
        if offset >= raw.len() {
            return raw.len();
        }
        raw.char_indices()
            .map(|(at, _)| at)
            .take_while(|at| *at <= offset)
            .last()
            .unwrap_or(0)
    }

    proptest! {
        /// A drag down or up the gutter selects exactly the shown lines
        /// from the pressed one to the one under the pointer, whatever the
        /// levels and the search hide, and stops at the release.
        #[test]
        fn a_gutter_drag_selects_the_shown_lines_it_spans(
            lines in proptest::collection::vec(
                (0..4usize, any::<bool>()),
                1..40,
            ),
            levels in any::<[bool; 4]>(),
            search in any::<bool>(),
            context in 0..4usize,
            press in any::<proptest::sample::Index>(),
            extend in any::<bool>(),
            moves in proptest::collection::vec(
                prop_oneof![
                    4 => any::<proptest::sample::Index>()
                        .prop_map(|i| Pointer::Over(i.index(usize::MAX))),
                    1 => Just(Pointer::Release),
                ],
                0..12,
            ),
        ) {
            let view = view_of(&lines, levels, search, context);
            let numbers: Vec<usize> = view
                .rows()
                .iter()
                .filter_map(|row| match row {
                    Row::Line { index, .. } => Some(view.first_number + index),
                    _ => None,
                })
                .collect();
            prop_assume!(!numbers.is_empty());
            let newest = view.newest();
            let mut select = Selection::default();
            let pressed = press.index(numbers.len());
            // Shift with nothing selected yet is a plain press.
            select.press_line(numbers[pressed], extend, newest);
            let mut held = true;
            let mut over = pressed;
            // Shift-pressing the newest line follows the tail, as a drag
            // that ends on it does.
            let mut follows = extend && Some(numbers[pressed]) == newest;
            for step in &moves {
                match step {
                    Pointer::Release => {
                        select.release();
                        held = false;
                    }
                    Pointer::Over(place) => {
                        let place = place % numbers.len();
                        let changed = select.drag_line(numbers[place], newest);
                        prop_assert_eq!(changed, held && place != over);
                        if held && place != over {
                            over = place;
                            follows = Some(numbers[over]) == newest;
                        }
                    }
                }
                prop_assert_eq!(select.text, None);
            }
            prop_assert_eq!(
                select.lines,
                Some((numbers[pressed], numbers[over]))
            );
            prop_assert_eq!(select.follows_tail, follows);
            // The oracle: the line rows between the two places, in order.
            let (low, high) = (pressed.min(over), pressed.max(over));
            let expected: Vec<usize> = numbers[low..=high]
                .iter()
                .map(|number| number - view.first_number)
                .collect();
            let (a, b) = select.lines_ordered().unwrap();
            prop_assert_eq!(view.shown_between(a, b), expected);
            prop_assert_eq!(select.copy_source(), CopySource::Lines(a, b));
        }

        /// The halved lookups agree with a plain filter of the shown lines,
        /// whatever the levels, search, mode and context hide, and the
        /// picked text's count and presence agree with the text itself.
        #[test]
        fn lookups_agree_with_a_plain_filter(
            lines in proptest::collection::vec(
                (0..4usize, any::<bool>()),
                1..40,
            ),
            levels in any::<[bool; 4]>(),
            search in any::<bool>(),
            highlight in any::<bool>(),
            context in 0..3usize,
            low in 0..45usize,
            high in 0..45usize,
            ends in (0..45usize, 0..60usize, 0..45usize, 0..60usize),
        ) {
            let mut view = view_of(&lines, levels, search, context);
            if highlight {
                view.set_mode(SearchMode::Highlight);
            }
            let first = view.first_number;
            let naive: Vec<usize> = view
                .visible()
                .iter()
                .copied()
                .filter(|index| (low..=high).contains(&(first + index)))
                .collect();
            prop_assert_eq!(view.shown_between(low, high), naive.as_slice());
            let pick = TextSelection {
                anchor: point(ends.0, ends.1),
                focus: point(ends.2, ends.3),
            };
            let text = view.text_of(&pick);
            prop_assert_eq!(view.text_chars(&pick), text.chars().count());
            prop_assert_eq!(view.text_shows(&pick), !text.is_empty());
        }

        /// The line an autoscrolled drag reaches from a row is that row's
        /// line, or the first line row past it in the asked direction:
        /// never a gap or the mark, and never past a nearer line.
        #[test]
        fn an_edge_row_maps_to_the_nearest_line_inward(
            lines in proptest::collection::vec(
                (0..4usize, any::<bool>()),
                1..30,
            ),
            levels in any::<[bool; 4]>(),
            context in 0..3usize,
            mark in any::<bool>(),
            row in 0..40usize,
            later in any::<bool>(),
        ) {
            let mut view = view_of(&lines, levels, true, context);
            if mark {
                view.set_mark("12:00:00");
            }
            let rows = view.rows().to_vec();
            let got = view.line_near_row(row, later);
            // The oracle: walk the rows from the clamped row.
            let expected = if rows.is_empty() {
                None
            } else {
                let at = row.min(rows.len() - 1);
                let walk: Box<dyn Iterator<Item = &Row>> = if later {
                    Box::new(rows[at..].iter())
                } else {
                    Box::new(rows[..=at].iter().rev())
                };
                walk.into_iter().find_map(|row| match row {
                    Row::Line { index, .. } => {
                        Some(view.first_number + index)
                    }
                    _ => None,
                })
            };
            prop_assert_eq!(got, expected);
            if let Some(number) = got {
                prop_assert!(view.row_of(number).is_some());
            }
        }

        /// Picked text is cut at whole characters, reads the same picked
        /// either way, and copies each shown line's part between its ends.
        #[test]
        fn picked_text_cuts_whole_characters_either_way(
            lines in proptest::collection::vec(
                (text_strategy(), any::<bool>()),
                1..6,
            ),
            anchor in (any::<proptest::sample::Index>(), 0..40usize),
            focus in (any::<proptest::sample::Index>(), 0..40usize),
        ) {
            use std::fmt::Write as _;
            let mut log = String::new();
            for (n, (text, hidden)) in lines.iter().enumerate() {
                let level = if *hidden { "DEBUG" } else { "INFO " };
                let _ = writeln!(
                    log,
                    "2026-10-24T07:31:02 {level} p: {n} {text}"
                );
            }
            let mut view = LogView::default();
            view.replace(&log);
            let count = view.lines.len();
            let anchor = point(1 + anchor.0.index(count), anchor.1 + 30);
            let focus = point(1 + focus.0.index(count), focus.1 + 30);
            let forward = TextSelection { anchor, focus };
            let backward = TextSelection { anchor: focus, focus: anchor };
            prop_assert_eq!(view.text_of(&forward), view.text_of(&backward));
            prop_assert_eq!(forward.is_empty(), anchor == focus);
            let (start, end) = forward.ordered();
            let mut parts = Vec::new();
            for (index, line) in view.lines.iter().enumerate() {
                let number = view.first_number + index;
                let raw = line.raw().as_ref();
                let range = forward.range_in(number, raw);
                if let Some(range) = &range {
                    prop_assert!(raw.is_char_boundary(range.start));
                    prop_assert!(raw.is_char_boundary(range.end));
                    prop_assert!(range.start < range.end);
                }
                if number < start.number || number > end.number
                    || line.level == Level::Debug
                {
                    continue;
                }
                let from = if number == start.number {
                    char_start(raw, start.offset)
                } else {
                    0
                };
                let to = if number == end.number {
                    char_start(raw, end.offset)
                } else {
                    raw.len()
                };
                prop_assert_eq!(range.clone(), (from < to).then_some(from..to));
                if from < to {
                    parts.push(&raw[from..to]);
                }
            }
            prop_assert_eq!(view.text_of(&forward), parts.join("\n"));
            prop_assert_eq!(
                view.text_chars(&forward),
                view.text_of(&forward).chars().count()
            );
            prop_assert_eq!(
                view.text_shows(&forward),
                !view.text_of(&forward).is_empty()
            );
        }

        /// A double-click's word holds the character clicked, is cut at
        /// whole characters, is all of one kind, and a run of letters or
        /// spaces is never cut short.
        #[test]
        fn a_double_click_word_is_whole_and_of_one_kind(
            raw in text_strategy(),
            offset in 0..120usize,
        ) {
            let range = word_range(&raw, offset);
            if raw.is_empty() {
                prop_assert_eq!(range, 0..0);
                return Ok(());
            }
            prop_assert!(raw.is_char_boundary(range.start));
            prop_assert!(raw.is_char_boundary(range.end));
            let clicked = char_start(&raw, offset).min(
                raw.char_indices().last().map_or(0, |(at, _)| at),
            );
            prop_assert!(range.contains(&clicked), "{range:?} {clicked}");
            let kind = |ch: char| {
                if ch.is_alphanumeric() || ch == '_' {
                    0
                } else if ch.is_whitespace() {
                    1
                } else {
                    2
                }
            };
            let word = &raw[range.clone()];
            let first = kind(word.chars().next().unwrap());
            prop_assert!(word.chars().all(|ch| kind(ch) == first));
            if first == 2 {
                prop_assert_eq!(word.chars().count(), 1);
            } else {
                let before = raw[..range.start].chars().next_back();
                let after = raw[range.end..].chars().next();
                prop_assert!(before.is_none_or(|ch| kind(ch) != first));
                prop_assert!(after.is_none_or(|ch| kind(ch) != first));
            }
        }

        /// Any run of presses and drags: text is copied first whenever
        /// some is picked, a press reports picked text (so the window
        /// pauses) exactly when there is some, the gutter never changes
        /// the text but to drop it, and nothing moves once the button is
        /// up.
        #[test]
        fn copy_prefers_picked_text_and_picking_reports_a_pause(
            ops in proptest::collection::vec(
                (0..6u8, 1..5usize, 0..48usize, 1..4usize, any::<bool>()),
                1..30,
            ),
        ) {
            let raw = "2026-10-24 INFO  scan: 日本語 \u{203a} 🎉 done_ok";
            let mut select = Selection::default();
            let newest = Some(4);
            for (op, number, offset, clicks, shift) in ops {
                let before = select;
                match op {
                    0 => {
                        select.press_line(number, shift, newest);
                        prop_assert_eq!(select.text, None);
                        prop_assert_eq!(select.drag, Drag::Lines);
                    }
                    1 => {
                        select.drag_line(number, newest);
                        prop_assert_eq!(select.text, before.text);
                        if before.drag != Drag::Lines {
                            prop_assert_eq!(select, before);
                        }
                    }
                    2 => {
                        let pause = select.press_text(
                            point(number, offset), clicks, shift, raw,
                        );
                        prop_assert_eq!(
                            pause,
                            select.active_text().is_some()
                        );
                        prop_assert_eq!(select.lines, before.lines);
                        prop_assert_eq!(select.drag, Drag::Text);
                        let text = select.text.unwrap();
                        if shift && let Some(old) = before.text {
                            prop_assert_eq!(text.anchor, old.anchor);
                        }
                    }
                    3 => {
                        let pause = select.drag_text(point(number, offset));
                        if before.drag == Drag::Text {
                            prop_assert_eq!(
                                pause,
                                select.active_text().is_some()
                            );
                            let text = select.text.unwrap();
                            if let Some((start, end)) = before.unit {
                                // A picked word or line stays whole.
                                let (from, to) = text.ordered();
                                prop_assert!(from <= start && to >= end);
                            } else {
                                prop_assert_eq!(
                                    Some(text.anchor),
                                    before.text.map(|t| t.anchor)
                                );
                            }
                        } else {
                            prop_assert!(!pause);
                            prop_assert_eq!(select, before);
                        }
                    }
                    4 => {
                        select.release();
                        prop_assert_eq!(select.drag, Drag::Idle);
                    }
                    _ => {
                        select.clear();
                        prop_assert_eq!(select, Selection::default());
                    }
                }
                let expected = match (
                    select.active_text(),
                    select.lines_ordered(),
                ) {
                    (Some(text), _) => CopySource::Text(text),
                    (None, Some((low, high))) => CopySource::Lines(low, high),
                    (None, None) => CopySource::Nothing,
                };
                prop_assert_eq!(select.copy_source(), expected);
            }
        }
    }
}

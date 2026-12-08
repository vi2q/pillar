//! Port of packages/tui/src/alt-screen-search.ts (pi v0.84.3), the
//! search-match core: building a position-mapped search corpus from
//! screen lines (terminal sequences stripped, whitespace runs collapsed
//! to single separators), case-insensitive query matching, and segment
//! coalescing back to row/column spans.
//!
//! divergences: the port covers the pure match functions plus the
//! `AltScreenSearchComponent` overlay (single-line `Input` + result status
//! line); keybinding dispatch into the input is explicit
//! (`input::dispatch_input_keybinding`). Grapheme segmentation maps to char
//! iteration (the corpus is width-mapped the same way).

use crate::input::Input;
use crate::text_utils::{truncate_to_width, visible_width};
use crate::tui::{Component, Focusable, RenderLines, render_lines};

/// A mapped source span (upstream `SearchSourceSpan` / segment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchSegment {
    pub row: usize,
    pub start_col: usize,
    pub end_col: usize,
}

/// A search match spanning one or more contiguous segments (upstream
/// `AltScreenSearchMatch`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AltScreenSearchMatch {
    pub segments: Vec<SearchSegment>,
}

/// Visit every visible (non-escape) slice of `text` without allocating.
/// Matches CSI (`ESC [` .. a final byte in `0x40..=0x7E`, as ECMA-48 ends
/// it), OSC (`ESC ]` .. BEL / ST), and 2-char escapes (`ESC <char>`).
fn for_each_visible_chunk(text: &str, mut visit: impl FnMut(&str)) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = text[i..].find('\u{1b}') else {
            visit(&text[i..]);
            return;
        };
        if rel > 0 {
            visit(&text[i..i + rel]);
        }
        i += rel;
        if i + 1 >= bytes.len() {
            return;
        }
        match bytes[i + 1] {
            b'[' => {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7E).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            }
            b']' => {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            next => {
                let next_len = if next < 0x80 {
                    1
                } else {
                    text[i + 1..].chars().next().map_or(0, char::len_utf8)
                };
                i += 1 + next_len;
            }
        }
    }
}

/// Strip ANSI terminal escape sequences (CSI / OSC / simple ESC pairs).
pub fn strip_terminal_sequences(text: &str) -> String {
    if !text.contains('\u{1b}') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    for_each_visible_chunk(text, |chunk| out.push_str(chunk));
    out
}

#[derive(Debug, Clone, Copy)]
struct CorpusRun {
    byte_start: usize,
    byte_end: usize,
    row: usize,
    start_col: usize,
    ascii_1to1: bool,
}

#[inline]
fn is_ascii_ws(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// Build the lowercased search corpus and compact run-to-source mapping in a
/// single pass: terminal sequences stripped in-flight, whitespace runs become
/// single space separators that carry no span, and line boundaries act like
/// whitespace.
fn build_lowered_corpus(lines: &[&str]) -> (String, Vec<CorpusRun>) {
    let est_bytes: usize = lines.iter().map(|line| line.len()).sum();
    let mut haystack = String::with_capacity(est_bytes);
    let mut runs: Vec<CorpusRun> = Vec::with_capacity(lines.len().saturating_mul(2));
    let mut pending_separator = false;

    let push_ascii_run = |haystack: &mut String,
                          runs: &mut Vec<CorpusRun>,
                          row: usize,
                          start_col: usize,
                          s: &str| {
        let byte_start = haystack.len();
        haystack.push_str(s);
        haystack[byte_start..].make_ascii_lowercase();
        let byte_end = haystack.len();
        if let Some(prev) = runs.last_mut()
            && prev.ascii_1to1
            && prev.row == row
            && prev.byte_end == byte_start
            && prev.start_col + (prev.byte_end - prev.byte_start) == start_col
        {
            prev.byte_end = byte_end;
            return;
        }
        runs.push(CorpusRun {
            byte_start,
            byte_end,
            row,
            start_col,
            ascii_1to1: true,
        });
    };

    for (row, line) in lines.iter().enumerate() {
        let mut column = 0usize;
        for_each_visible_chunk(line, |chunk| {
            if chunk.is_ascii() {
                let bytes = chunk.as_bytes();
                let mut pos = 0usize;
                while pos < bytes.len() {
                    if is_ascii_ws(bytes[pos]) {
                        let ws_start = pos;
                        pos += 1;
                        while pos < bytes.len() && is_ascii_ws(bytes[pos]) {
                            pos += 1;
                        }
                        if !haystack.is_empty() {
                            pending_separator = true;
                        }
                        column += pos - ws_start;
                        continue;
                    }
                    let run_start = pos;
                    pos += 1;
                    while pos < bytes.len() && !is_ascii_ws(bytes[pos]) {
                        pos += 1;
                    }
                    if pending_separator {
                        haystack.push(' ');
                        pending_separator = false;
                    }
                    push_ascii_run(
                        &mut haystack,
                        &mut runs,
                        row,
                        column,
                        &chunk[run_start..pos],
                    );
                    column += pos - run_start;
                }
            } else {
                for ch in chunk.chars() {
                    if ch.is_whitespace() {
                        if !haystack.is_empty() {
                            pending_separator = true;
                        }
                        column += 1;
                        continue;
                    }
                    if pending_separator {
                        haystack.push(' ');
                        pending_separator = false;
                    }
                    let byte_start = haystack.len();
                    let ascii_1to1 = ch.is_ascii();
                    if ascii_1to1 {
                        haystack.push(ch.to_ascii_lowercase());
                    } else {
                        for lc in ch.to_lowercase() {
                            haystack.push(lc);
                        }
                    }
                    let byte_end = haystack.len();
                    if ascii_1to1
                        && let Some(prev) = runs.last_mut()
                        && prev.ascii_1to1
                        && prev.row == row
                        && prev.byte_end == byte_start
                        && prev.start_col + (prev.byte_end - prev.byte_start) == column
                    {
                        prev.byte_end = byte_end;
                    } else {
                        runs.push(CorpusRun {
                            byte_start,
                            byte_end,
                            row,
                            start_col: column,
                            ascii_1to1,
                        });
                    }
                    column += 1;
                }
            }
        });
        if !haystack.is_empty() {
            pending_separator = true;
        }
    }

    (haystack, runs)
}

/// Normalize a query: whitespace runs collapse to single spaces, then
/// trim (upstream `normalizeQuery`).
pub fn normalize_query(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Find all matches of the query across screen lines (upstream
/// `findAltScreenSearchMatches`): case-insensitive, over the
/// position-mapped corpus, coalescing matched characters back into
/// contiguous row/col segments.
pub fn find_alt_screen_search_matches(lines: &[&str], query: &str) -> Vec<AltScreenSearchMatch> {
    let normalized = normalize_query(query);
    if normalized.is_empty() {
        return Vec::new();
    }
    let needle = normalized.to_lowercase();
    let (haystack, runs) = build_lowered_corpus(lines);
    let mut matches = Vec::new();
    let mut search_from = 0usize;
    while let Some(relative) = haystack[search_from..].find(&needle) {
        let start = search_from + relative;
        let end = start + needle.len();
        let mut segments: Vec<SearchSegment> = Vec::new();
        let first_run = runs.partition_point(|run| run.byte_end <= start);
        for run in &runs[first_run..] {
            if run.byte_start >= end {
                break;
            }
            let span = if run.ascii_1to1 {
                let ov_start = start.max(run.byte_start);
                let ov_end = end.min(run.byte_end);
                SearchSegment {
                    row: run.row,
                    start_col: run.start_col + (ov_start - run.byte_start),
                    end_col: run.start_col + (ov_end - run.byte_start),
                }
            } else {
                SearchSegment {
                    row: run.row,
                    start_col: run.start_col,
                    end_col: run.start_col + 1,
                }
            };
            match segments.last_mut() {
                Some(previous)
                    if previous.row == span.row && span.start_col <= previous.end_col =>
                {
                    previous.end_col = previous.end_col.max(span.end_col);
                }
                _ => segments.push(span),
            }
        }
        if !segments.is_empty() {
            matches.push(AltScreenSearchMatch { segments });
        }
        search_from = end;
    }
    matches
}

/// Stable match identity (upstream `getAltScreenSearchMatchKey`):
/// `firstRow:firstStartCol:lastRow:lastEndCol`.
pub fn get_alt_screen_search_match_key(matched: &AltScreenSearchMatch) -> String {
    match (matched.segments.first(), matched.segments.last()) {
        (Some(first), Some(last)) => {
            format!(
                "{}:{}:{}:{}",
                first.row, first.start_col, last.row, last.end_col
            )
        }
        _ => String::new(),
    }
}

/// The transcript-search overlay (upstream `AltScreenSearchComponent`): a
/// single-line input plus a reversed status line showing the match count.
pub struct AltScreenSearchComponent {
    input: Input,
    result_count: usize,
    result_index: i64,
    focused: bool,
}

impl AltScreenSearchComponent {
    pub fn new() -> Self {
        Self {
            input: Input::new(),
            result_count: 0,
            result_index: -1,
            focused: false,
        }
    }

    /// The current query (upstream `input.getValue()`).
    pub fn query(&self) -> &str {
        self.input.get_value()
    }

    pub fn input(&self) -> &Input {
        &self.input
    }

    pub fn input_mut(&mut self) -> &mut Input {
        &mut self.input
    }

    /// Report the selected match index and the match count (upstream
    /// `setResult`).
    pub fn set_result(&mut self, index: i64, count: usize) {
        self.result_index = index;
        self.result_count = count;
    }

    pub fn result_index(&self) -> i64 {
        self.result_index
    }

    pub fn result_count(&self) -> usize {
        self.result_count
    }
}

impl Default for AltScreenSearchComponent {
    fn default() -> Self {
        Self::new()
    }
}

impl Component for AltScreenSearchComponent {
    fn render(&mut self, width: usize) -> RenderLines {
        let safe_width = width.max(1);
        let label = " Find transcript";
        let query = self.input.get_value();
        let status = if query.is_empty() {
            String::new()
        } else if self.result_count == 0 {
            "No matches ".to_string()
        } else {
            format!("{}/{} ", self.result_index + 1, self.result_count)
        };
        let label_width = visible_width(label);
        let status_width = visible_width(&status);
        let gap = " ".repeat(safe_width.saturating_sub(label_width + status_width).max(1));
        let title = truncate_to_width(&format!("{label}{gap}{status}"), safe_width, "", false);
        let padding = " ".repeat(safe_width.saturating_sub(visible_width(&title)));
        let mut lines = vec![format!("\u{1b}[7m{title}{padding}\u{1b}[27m")];
        lines.extend(
            self.input
                .render(safe_width)
                .iter()
                .map(|line| line.to_string()),
        );
        render_lines(lines)
    }

    fn handle_input(&mut self, data: &str) {
        if crate::input::dispatch_input_keybinding(&mut self.input, data) {
            return;
        }
        self.input.handle_input(data);
    }

    fn invalidate(&mut self) {}

    fn as_focusable(&mut self) -> Option<&mut dyn Focusable> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

impl Focusable for AltScreenSearchComponent {
    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.input.focused = focused;
    }

    fn is_focused(&self) -> bool {
        self.focused
    }
}

#[cfg(test)]
mod search_corpus_tests {
    use super::*;

    #[test]
    fn matches_across_mid_word_ansi_sequences_and_unicode_case_folding() {
        let lines = vec![
            "  \u{1b}[31mhe\u{1b}[32mllo\u{1b}[0m   Café",
            "BAR\u{1b}]0;t\u{7} baz",
        ];
        let m1 = find_alt_screen_search_matches(&lines, "hello café bar");
        assert_eq!(m1.len(), 1);
        assert_eq!(
            m1[0].segments,
            vec![
                SearchSegment {
                    row: 0,
                    start_col: 2,
                    end_col: 7,
                },
                SearchSegment {
                    row: 0,
                    start_col: 10,
                    end_col: 14,
                },
                SearchSegment {
                    row: 1,
                    start_col: 0,
                    end_col: 3,
                },
            ]
        );
        assert_eq!(strip_terminal_sequences("plain\u{1b}"), "plain");
        assert_eq!(
            strip_terminal_sequences("\u{1b}[2~foo\u{1b}[@bar"),
            "foobar"
        );
    }
}

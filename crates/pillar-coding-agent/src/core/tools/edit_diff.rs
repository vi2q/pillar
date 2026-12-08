//! Port of packages/coding-agent/src/core/tools/edit-diff.ts (pi v0.84.3):
//! line-ending handling, fuzzy matching normalization, multi-edit
//! application, unified patches, and the display diff string.
//!
//! divergence: `generateUnifiedPatch` builds the header manually over a
//! longest-common-subsequence line diff (via the `similar` crate) instead
//! of the jsdiff `createTwoFilesPatch` output; both produce a standard
//! unified patch with the same context rules.

use std::borrow::Cow;

use similar::{ChangeTag, TextDiff};

/// An exact-text replacement (upstream `Edit`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub old_text: String,
    pub new_text: String,
}

/// Detect the dominant line ending (upstream `detectLineEnding`).
pub fn detect_line_ending(content: &str) -> &'static str {
    let crlf_idx = content.find("\r\n");
    let lf_idx = content.find('\n');
    let Some(lf_idx) = lf_idx else {
        return "\n";
    };
    let Some(crlf_idx) = crlf_idx else {
        return "\n";
    };
    if crlf_idx < lf_idx { "\r\n" } else { "\n" }
}

/// Normalize CRLF and lone CR to LF (upstream `normalizeToLF`).
/// The replaces are skipped when the text holds no `\r` at all (the common
/// case), so an already-LF file is copied once instead of twice. The output
/// is identical.
pub fn normalize_to_lf(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_owned();
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Restore LF to the given ending (upstream `restoreLineEndings`).
pub fn restore_line_endings(text: &str, ending: &str) -> String {
    if ending == "\r\n" {
        text.replace('\n', "\r\n")
    } else {
        text.to_string()
    }
}

#[inline]
fn is_ascii_line_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\x0B' | b'\x0C' | b'\r')
}

/// Fast check for whether `normalize_for_fuzzy_match` would return `text`
/// unchanged: all ASCII and no line ending in ASCII whitespace.
fn is_already_fuzzy_normalized(text: &str) -> bool {
    if !text.is_ascii() {
        return false;
    }
    for line in text.split('\n') {
        if let Some(&last) = line.as_bytes().last()
            && is_ascii_line_whitespace(last)
        {
            return false;
        }
    }
    true
}

#[inline]
fn map_fuzzy_char(ch: char) -> char {
    match ch {
        c @ '\u{ff01}'..='\u{ff5e}' => char::from_u32(0x21 + (c as u32 - 0xff01)).unwrap_or(c),
        '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}' => '\'',
        '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{201f}' => '"',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => '-',
        '\u{00a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
        _ => ch,
    }
}

/// Single-pass CoW fuzzy normalization: borrows `text` with zero allocations
/// when already normalized, and otherwise allocates at most one `String`.
fn normalize_for_fuzzy_match_cow(text: &str) -> Cow<'_, str> {
    if is_already_fuzzy_normalized(text) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let trimmed = line.trim_end();
        if trimmed.is_ascii() {
            out.push_str(trimmed);
        } else {
            for ch in trimmed.chars() {
                out.push(map_fuzzy_char(ch));
            }
        }
    }
    Cow::Owned(out)
}

/// Normalize text for fuzzy matching (upstream `normalizeForFuzzyMatch`):
/// NFKC, per-line trailing whitespace stripped, smart quotes to ASCII,
/// Unicode dashes to `-`, special spaces to regular space.
pub fn normalize_for_fuzzy_match(text: &str) -> String {
    normalize_for_fuzzy_match_cow(text).into_owned()
}

fn split_lines_with_endings(content: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let bytes = content.as_bytes();
    let mut start = 0usize;
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'\n' {
            lines.push(&content[start..=i]);
            start = i + 1;
        }
    }
    if start < content.len() {
        lines.push(&content[start..]);
    }
    lines
}

struct LineSpan {
    start: usize,
    end: usize,
}

fn get_line_spans(content: &str) -> Vec<LineSpan> {
    let mut offset = 0usize;
    split_lines_with_endings(content)
        .into_iter()
        .map(|line| {
            let span = LineSpan {
                start: offset,
                end: offset + line.len(),
            };
            offset = span.end;
            span
        })
        .collect()
}

/// Fuzzy match result (upstream `FuzzyMatchResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatchResult {
    pub found: bool,
    pub index: usize,
    pub match_length: usize,
    pub used_fuzzy_match: bool,
    /// Content to use for replacement operations: original content on an
    /// exact match, fuzzy-normalized content on a fuzzy match.
    pub content_for_replacement: String,
}

/// Find oldText in content, exact first, then fuzzy (upstream
/// `fuzzyFindText`).
pub fn fuzzy_find_text(content: &str, old_text: &str) -> FuzzyMatchResult {
    if let Some(exact_index) = content.find(old_text) {
        return FuzzyMatchResult {
            found: true,
            index: exact_index,
            match_length: old_text.len(),
            used_fuzzy_match: false,
            content_for_replacement: content.to_string(),
        };
    }

    let fuzzy_content = normalize_for_fuzzy_match_cow(content);
    let fuzzy_old_text = normalize_for_fuzzy_match_cow(old_text);
    match fuzzy_content.find(fuzzy_old_text.as_ref()) {
        Some(fuzzy_index) => FuzzyMatchResult {
            found: true,
            index: fuzzy_index,
            match_length: fuzzy_old_text.len(),
            used_fuzzy_match: true,
            content_for_replacement: fuzzy_content.into_owned(),
        },
        None => FuzzyMatchResult {
            found: false,
            index: 0,
            match_length: 0,
            used_fuzzy_match: false,
            content_for_replacement: content.to_string(),
        },
    }
}

fn get_not_found_error(path: &str, edit_index: usize, total_edits: usize) -> String {
    if total_edits == 1 {
        return format!(
            "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines."
        );
    }
    format!(
        "Could not find edits[{edit_index}] in {path}. The oldText must match exactly including all whitespace and newlines."
    )
}

fn get_duplicate_error(
    path: &str,
    edit_index: usize,
    total_edits: usize,
    occurrences: usize,
) -> String {
    if total_edits == 1 {
        return format!(
            "Found {occurrences} occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique."
        );
    }
    format!(
        "Found {occurrences} occurrences of edits[{edit_index}] in {path}. Each oldText must be unique. Please provide more context to make it unique."
    )
}

fn get_empty_old_text_error(path: &str, edit_index: usize, total_edits: usize) -> String {
    if total_edits == 1 {
        return format!("oldText must not be empty in {path}.");
    }
    format!("edits[{edit_index}].oldText must not be empty in {path}.")
}

fn get_no_change_error(path: &str, total_edits: usize) -> String {
    if total_edits == 1 {
        return format!(
            "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
        );
    }
    format!("No changes made to {path}. The replacements produced identical content.")
}

struct MatchedEdit {
    edit_index: usize,
    match_index: usize,
    match_length: usize,
    new_text: String,
}

struct TextReplacement {
    match_index: usize,
    match_length: usize,
    new_text: String,
}

fn apply_replacements_into(
    out: &mut String,
    content: &str,
    replacements: &[&TextReplacement],
    offset: usize,
) {
    let mut cursor = 0usize;
    for replacement in replacements {
        let match_index = replacement.match_index - offset;
        out.push_str(&content[cursor..match_index]);
        out.push_str(&replacement.new_text);
        cursor = match_index + replacement.match_length;
    }
    out.push_str(&content[cursor..]);
}

fn apply_replacements(content: &str, replacements: &[TextReplacement], offset: usize) -> String {
    let delta: isize = replacements
        .iter()
        .map(|r| r.new_text.len() as isize - r.match_length as isize)
        .sum();
    let capacity = (content.len() as isize + delta).max(0) as usize;
    let mut result = String::with_capacity(capacity);
    let mut cursor = 0usize;
    for replacement in replacements {
        let match_index = replacement.match_index - offset;
        result.push_str(&content[cursor..match_index]);
        result.push_str(&replacement.new_text);
        cursor = match_index + replacement.match_length;
    }
    result.push_str(&content[cursor..]);
    result
}

/// The result of applying edits (upstream `AppliedEditsResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedEditsResult {
    pub base_content: String,
    pub new_content: String,
}

/// Apply replacements matched against `baseContent` to `originalContent`
/// while preserving unchanged line blocks (upstream
/// `applyReplacementsPreservingUnchangedLines`).
fn apply_replacements_preserving_unchanged_lines(
    original_content: &str,
    base_content: &str,
    replacements: &[TextReplacement],
) -> Result<String, String> {
    let original_lines = split_lines_with_endings(original_content);
    let base_lines = get_line_spans(base_content);
    if original_lines.len() != base_lines.len() {
        return Err(
            "Cannot preserve unchanged lines because the base content has a different line count."
                .to_string(),
        );
    }

    let mut groups: Vec<(usize, usize, Vec<&TextReplacement>)> = Vec::new();
    let mut sorted_replacements: Vec<&TextReplacement> = replacements.iter().collect();
    sorted_replacements.sort_by_key(|r| r.match_index);
    for replacement in &sorted_replacements {
        let range = get_replacement_line_range(&base_lines, replacement)?;
        match groups.last_mut() {
            Some(current) if range.0 < current.1 => {
                current.1 = current.1.max(range.1);
                current.2.push(replacement);
            }
            _ => groups.push((range.0, range.1, vec![replacement])),
        }
    }

    let mut original_line_index = 0usize;
    let mut result = String::with_capacity(original_content.len());
    for (start_line, end_line, group_replacements) in &groups {
        for line in &original_lines[original_line_index..*start_line] {
            result.push_str(line);
        }

        let group_start_offset = base_lines[*start_line].start;
        let group_end_offset = base_lines[end_line - 1].end;
        apply_replacements_into(
            &mut result,
            &base_content[group_start_offset..group_end_offset],
            group_replacements,
            group_start_offset,
        );
        original_line_index = *end_line;
    }
    for line in &original_lines[original_line_index..] {
        result.push_str(line);
    }

    Ok(result)
}

fn get_replacement_line_range(
    lines: &[LineSpan],
    replacement: &TextReplacement,
) -> Result<(usize, usize), String> {
    let replacement_start = replacement.match_index;
    let replacement_end = replacement.match_index + replacement.match_length;

    let mut start_line = None;
    for (i, line) in lines.iter().enumerate() {
        if replacement_start >= line.start && replacement_start < line.end {
            start_line = Some(i);
            break;
        }
    }
    let Some(start_line) = start_line else {
        return Err("Replacement range is outside the base content.".to_string());
    };

    let mut end_line = start_line;
    while end_line < lines.len() && lines[end_line].end < replacement_end {
        end_line += 1;
    }
    if end_line >= lines.len() {
        return Err("Replacement range is outside the base content.".to_string());
    }

    Ok((start_line, end_line + 1))
}

/// Apply one or more exact-text replacements to LF-normalized content
/// (upstream `applyEditsToNormalizedContent`): all edits match the same
/// original content; replacements apply in reverse order so offsets stay
/// stable; fuzzy matches overlay line-level changes onto the original so
/// unchanged line blocks keep their original bytes.
pub fn apply_edits_to_normalized_content(
    normalized_content: &str,
    edits: &[Edit],
    path: &str,
) -> Result<AppliedEditsResult, String> {
    let normalized_edits: Vec<Edit> = edits
        .iter()
        .map(|edit| Edit {
            old_text: normalize_to_lf(&edit.old_text),
            new_text: normalize_to_lf(&edit.new_text),
        })
        .collect();

    for (i, edit) in normalized_edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(get_empty_old_text_error(path, i, normalized_edits.len()));
        }
    }

    let mut cached_fuzzy_content: Option<Cow<'_, str>> = None;
    let mut used_fuzzy_match = false;
    for edit in &normalized_edits {
        if normalized_content.contains(&edit.old_text) {
            continue;
        }
        let fuzzy = cached_fuzzy_content
            .get_or_insert_with(|| normalize_for_fuzzy_match_cow(normalized_content));
        let fuzzy_old = normalize_for_fuzzy_match_cow(&edit.old_text);
        if fuzzy.contains(fuzzy_old.as_ref()) {
            used_fuzzy_match = true;
            break;
        }
    }

    let replacement_base_content: Cow<'_, str> = if used_fuzzy_match {
        cached_fuzzy_content
            .take()
            .unwrap_or_else(|| normalize_for_fuzzy_match_cow(normalized_content))
    } else {
        Cow::Borrowed(normalized_content)
    };
    let mut fuzzy_for_count: Option<Cow<'_, str>> = None;
    let base_str = replacement_base_content.as_ref();

    let mut matched_edits: Vec<MatchedEdit> = Vec::with_capacity(normalized_edits.len());
    for (i, edit) in normalized_edits.iter().enumerate() {
        let mut fuzzy_old_cached: Option<Cow<'_, str>> = None;
        let (match_index, match_length) = if let Some(exact_index) = base_str.find(&edit.old_text) {
            (exact_index, edit.old_text.len())
        } else {
            let fuzzy_base: &str = if used_fuzzy_match {
                base_str
            } else {
                fuzzy_for_count.get_or_insert_with(|| normalize_for_fuzzy_match_cow(base_str))
            };
            let fuzzy_old = fuzzy_old_cached.insert(normalize_for_fuzzy_match_cow(&edit.old_text));
            let Some(fuzzy_index) = fuzzy_base.find(fuzzy_old.as_ref()) else {
                return Err(get_not_found_error(path, i, normalized_edits.len()));
            };
            (fuzzy_index, fuzzy_old.len())
        };

        let fuzzy_base: &str = if used_fuzzy_match {
            base_str
        } else {
            fuzzy_for_count.get_or_insert_with(|| normalize_for_fuzzy_match_cow(base_str))
        };
        let fuzzy_old = fuzzy_old_cached
            .get_or_insert_with(|| normalize_for_fuzzy_match_cow(&edit.old_text));
        let occurrences = fuzzy_base.matches(fuzzy_old.as_ref()).count();
        if occurrences > 1 {
            return Err(get_duplicate_error(
                path,
                i,
                normalized_edits.len(),
                occurrences,
            ));
        }

        matched_edits.push(MatchedEdit {
            edit_index: i,
            match_index,
            match_length,
            new_text: edit.new_text.clone(),
        });
    }

    matched_edits.sort_by_key(|m| m.match_index);
    for i in 1..matched_edits.len() {
        let previous = &matched_edits[i - 1];
        let current = &matched_edits[i];
        if previous.match_index + previous.match_length > current.match_index {
            return Err(format!(
                "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                previous.edit_index, current.edit_index
            ));
        }
    }

    let base_content = normalized_content.to_string();
    let replacement_refs: Vec<TextReplacement> = matched_edits
        .into_iter()
        .map(|m| TextReplacement {
            match_index: m.match_index,
            match_length: m.match_length,
            new_text: m.new_text,
        })
        .collect();
    let new_content = if used_fuzzy_match {
        apply_replacements_preserving_unchanged_lines(
            normalized_content,
            replacement_base_content.as_ref(),
            &replacement_refs,
        )?
    } else {
        apply_replacements(replacement_base_content.as_ref(), &replacement_refs, 0)
    };

    if base_content == new_content {
        return Err(get_no_change_error(path, normalized_edits.len()));
    }

    Ok(AppliedEditsResult {
        base_content,
        new_content,
    })
}

// ============================================================================
// Diff generation
// ============================================================================

/// Generate a standard unified patch (upstream `generateUnifiedPatch` via
/// jsdiff createTwoFilesPatch, context 4).
pub fn generate_unified_patch(path: &str, old_content: &str, new_content: &str) -> String {
    render_unified_patch(path, &TextDiff::from_lines(old_content, new_content))
}

/// Render the patch from an already computed line diff.
///
/// The borrow must outlive the diff's own lifetime parameters (`similar`'s
/// `Display for UnifiedDiff` requires `'diff: 'old + 'new + 'bufs`), so the
/// caller passes a diff whose lifetimes were inferred at its own call site.
fn render_unified_patch<'a>(path: &str, diff: &'a TextDiff<'a, 'a, str>) -> String {
    let mut patch = String::new();
    patch.push_str(&format!("--- {path}\n"));
    patch.push_str(&format!("+++ {path}\n"));
    patch.push_str(&diff.unified_diff().context_radius(4).to_string());
    patch
}

/// One diff hunk line with its kind (added/removed/context) and raw text.
enum DiffPartKind {
    Added,
    Removed,
    Context,
}

struct DiffPart {
    kind: DiffPartKind,
    lines: Vec<String>,
}

/// Split a diff into parts grouped by tag (upstream Diff.diffLines parts).
fn diff_line_parts<'a>(diff: &'a TextDiff<'a, 'a, str>) -> Vec<DiffPart> {
    let mut parts: Vec<DiffPart> = Vec::new();
    for change in diff.iter_all_changes() {
        let (kind, text) = match change.tag() {
            ChangeTag::Delete => (DiffPartKind::Removed, change.value()),
            ChangeTag::Insert => (DiffPartKind::Added, change.value()),
            ChangeTag::Equal => (DiffPartKind::Context, change.value()),
        };
        let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        // jsdiff part values keep the trailing newline; drop the trailing
        // empty segment the same way.
        if let Some(last) = lines.last()
            && last.is_empty()
        {
            lines.pop();
        }
        match parts.last_mut() {
            Some(part) if std::mem::discriminant(&part.kind) == std::mem::discriminant(&kind) => {
                part.lines.extend(lines);
            }
            _ => parts.push(DiffPart { kind, lines }),
        }
    }
    parts
}

/// Generate a display-oriented diff string with line numbers and context
/// (upstream `generateDiffString`).
pub fn generate_diff_string(
    old_content: &str,
    new_content: &str,
    context_lines: usize,
) -> (String, Option<usize>) {
    let diff = TextDiff::from_lines(old_content, new_content);
    render_diff_string(
        &diff_line_parts(&diff),
        old_content.split('\n').count(),
        new_content.split('\n').count(),
        context_lines,
    )
}

/// Render the display diff from an already computed line diff.
fn render_diff_string(
    parts: &[DiffPart],
    old_lines: usize,
    new_lines: usize,
    context_lines: usize,
) -> (String, Option<usize>) {
    let mut output: Vec<String> = Vec::new();

    let line_num_width = old_lines.max(new_lines).to_string().len();

    let mut old_line_num = 1usize;
    let mut new_line_num = 1usize;
    let mut last_was_change = false;
    let mut first_changed_line: Option<usize> = None;

    for (i, part) in parts.iter().enumerate() {
        let raw = &part.lines;
        match part.kind {
            DiffPartKind::Added | DiffPartKind::Removed => {
                if first_changed_line.is_none() {
                    first_changed_line = Some(new_line_num);
                }
                for line in raw {
                    if matches!(part.kind, DiffPartKind::Added) {
                        let line_num = format!("{new_line_num:>width$}", width = line_num_width);
                        output.push(format!("+{line_num} {line}"));
                        new_line_num += 1;
                    } else {
                        let line_num = format!("{old_line_num:>width$}", width = line_num_width);
                        output.push(format!("-{line_num} {line}"));
                        old_line_num += 1;
                    }
                }
                last_was_change = true;
            }
            DiffPartKind::Context => {
                let next_part_is_change = i < parts.len() - 1
                    && matches!(
                        parts[i + 1].kind,
                        DiffPartKind::Added | DiffPartKind::Removed
                    );
                let has_leading_change = last_was_change;
                let has_trailing_change = next_part_is_change;

                fn push_context(
                    line: &str,
                    output: &mut Vec<String>,
                    old_line_num: usize,
                    line_num_width: usize,
                ) {
                    let line_num = format!("{old_line_num:>width$}", width = line_num_width);
                    output.push(format!(" {line_num} {line}"));
                }

                if has_leading_change && has_trailing_change {
                    if raw.len() <= context_lines * 2 {
                        for line in raw {
                            push_context(line, &mut output, old_line_num, line_num_width);
                            old_line_num += 1;
                            new_line_num += 1;
                        }
                    } else {
                        let leading = &raw[..context_lines];
                        let trailing = &raw[raw.len() - context_lines..];
                        let skipped = raw.len() - leading.len() - trailing.len();

                        for line in leading {
                            push_context(line, &mut output, old_line_num, line_num_width);
                            old_line_num += 1;
                            new_line_num += 1;
                        }
                        output.push(format!(" {:>width$} ...", "", width = line_num_width));
                        old_line_num += skipped;
                        new_line_num += skipped;

                        for line in trailing {
                            push_context(line, &mut output, old_line_num, line_num_width);
                            old_line_num += 1;
                            new_line_num += 1;
                        }
                    }
                } else if has_leading_change {
                    let shown = &raw[..raw.len().min(context_lines)];
                    let skipped = raw.len() - shown.len();
                    for line in shown {
                        push_context(line, &mut output, old_line_num, line_num_width);
                        old_line_num += 1;
                        new_line_num += 1;
                    }
                    if skipped > 0 {
                        output.push(format!(" {:>width$} ...", "", width = line_num_width));
                        old_line_num += skipped;
                        new_line_num += skipped;
                    }
                } else if has_trailing_change {
                    let skipped = raw.len().saturating_sub(context_lines);
                    if skipped > 0 {
                        output.push(format!(" {:>width$} ...", "", width = line_num_width));
                        old_line_num += skipped;
                        new_line_num += skipped;
                    }
                    for line in &raw[skipped..] {
                        push_context(line, &mut output, old_line_num, line_num_width);
                        old_line_num += 1;
                        new_line_num += 1;
                    }
                } else {
                    // Skip these context lines entirely.
                    old_line_num += raw.len();
                    new_line_num += raw.len();
                }
                last_was_change = false;
            }
        }
    }

    (output.join("\n"), first_changed_line)
}

/// Both diff renderings for one edit, from a single line diff.
///
/// divergence: upstream calls `Diff.diffLines` twice per edit (once inside
/// `generateDiffString`, once inside `createTwoFilesPatch`); the port builds
/// one `TextDiff` and renders both.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditDiffRendering {
    pub diff: String,
    pub patch: String,
    pub first_changed_line: Option<usize>,
}

/// Compute both edit renderings from one diff pass (context 4).
pub fn render_edit_diffs(path: &str, old_content: &str, new_content: &str) -> EditDiffRendering {
    let text_diff = TextDiff::from_lines(old_content, new_content);
    let parts = diff_line_parts(&text_diff);
    let (diff, first_changed_line) = render_diff_string(
        &parts,
        old_content.split('\n').count(),
        new_content.split('\n').count(),
        4,
    );
    EditDiffRendering {
        diff,
        patch: render_unified_patch(path, &text_diff),
        first_changed_line,
    }
}

/// Preview diff result (upstream `EditDiffResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditDiffResult {
    pub diff: String,
    pub first_changed_line: Option<usize>,
}

/// Compute the diff for one or more edit operations without applying them
/// (upstream `computeEditsDiff`).
pub fn compute_edits_diff(path: &str, edits: &[Edit], cwd: &str) -> Result<EditDiffResult, String> {
    let absolute_path = crate::core::tools::path_utils::resolve_to_cwd(path, cwd);

    if !absolute_path.is_file() {
        return Err(format!("Could not edit file: {path}. Error code: ENOENT."));
    }
    let raw_content = std::fs::read_to_string(&absolute_path).map_err(|e| e.to_string())?;

    // Strip BOM before matching (LLM won't include an invisible BOM).
    let content = raw_content.strip_prefix('\u{feff}').unwrap_or(&raw_content);
    let normalized_content = normalize_to_lf(content);
    let applied = apply_edits_to_normalized_content(&normalized_content, edits, path)?;
    let (diff, first_changed_line) =
        generate_diff_string(&applied.base_content, &applied.new_content, 4);
    Ok(EditDiffResult {
        diff,
        first_changed_line,
    })
}

#[cfg(test)]
mod r15_07_tests {
    use super::*;

    #[test]
    fn normalize_for_fuzzy_match_cow_borrows_clean_ascii_and_matches_special_chars() {
        assert!(matches!(
            normalize_for_fuzzy_match_cow("alpha\nbeta\n\ngamma"),
            Cow::Borrowed(_)
        ));
        assert!(matches!(
            normalize_for_fuzzy_match_cow("alpha \nbeta"),
            Cow::Owned(_)
        ));
        let input = "\u{ff21}\u{ff42}\u{3000}\u{2018}q\u{2019}\u{201c}d\u{201d}\u{2014}\u{2212}\u{00a0}end \u{3000}\nnext\t\u{202f}";
        assert_eq!(
            normalize_for_fuzzy_match(input),
            "Ab 'q'\"d\"-- end\nnext"
        );
        // Exact match plus fuzzy duplicate must still be rejected as duplicate.
        let err = apply_edits_to_normalized_content(
            "\u{2018}dup\u{2019}\n'dup'\n",
            &[Edit {
                old_text: "'dup'".to_string(),
                new_text: "'one'".to_string(),
            }],
            "f.rs",
        )
        .unwrap_err();
        assert!(err.contains("Found 2 occurrences"), "{err}");
    }
}

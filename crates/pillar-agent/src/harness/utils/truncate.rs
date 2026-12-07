//! Port of packages/agent/src/harness/utils/truncate.ts (pi v0.84.3).
//!
//! Shared truncation utilities for tool outputs. Truncation is based on
//! two independent limits — whichever is hit first wins:
//! - Line limit (default: 2000 lines)
//! - Byte limit (default: 50KB)
//!
//! Never returns partial lines (except bash tail truncation edge case).
//!
//! divergence: JS strings are UTF-16; Rust strings are UTF-8. The upstream
//! code tracks UTF-8 byte lengths via Buffer and repairs unpaired
//! surrogates; Rust `&str` is always valid UTF-8, so surrogate-repair
//! branches collapse. Upstream's `truncateStringToBytesFromEnd` operates on
//! UTF-16 code units and converts back; the port walks UTF-8 bytes
//! directly, which yields the same visible output for valid input.

/// Maximum characters per grep match line.
pub const GREP_MAX_LINE_LENGTH: usize = 500;

/// Default line limit.
pub const DEFAULT_MAX_LINES: usize = 2000;
/// Default byte limit (50KB).
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;

/// Which limit caused truncation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruncatedBy {
    Lines,
    Bytes,
}

/// Result of a truncation pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncationResult {
    /// The truncated content.
    pub content: String,
    /// Whether truncation occurred.
    pub truncated: bool,
    /// Which limit was hit, or `None` when not truncated.
    pub truncated_by: Option<TruncatedBy>,
    /// Total number of lines in the original content.
    pub total_lines: usize,
    /// Total number of bytes in the original content.
    pub total_bytes: usize,
    /// Number of complete lines in the truncated output.
    pub output_lines: usize,
    /// Number of bytes in the truncated output.
    pub output_bytes: usize,
    /// Whether the last line was partially truncated (tail edge case only).
    pub last_line_partial: bool,
    /// Whether the first line exceeded the byte limit (head truncation).
    pub first_line_exceeds_limit: bool,
    /// The max lines limit that was applied.
    pub max_lines: usize,
    /// The max bytes limit that was applied.
    pub max_bytes: usize,
}

/// Truncation options; `None` fields fall back to the defaults.
#[derive(Debug, Clone, Copy, Default)]
pub struct TruncationOptions {
    /// Maximum number of lines (default: 2000).
    pub max_lines: Option<usize>,
    /// Maximum number of bytes (default: 50KB).
    pub max_bytes: Option<usize>,
}

impl TruncationOptions {
    fn resolve(&self) -> (usize, usize) {
        (
            self.max_lines.unwrap_or(DEFAULT_MAX_LINES),
            self.max_bytes.unwrap_or(DEFAULT_MAX_BYTES),
        )
    }
}

/// UTF-8 byte length of a string (upstream `utf8ByteLength`).
pub fn utf8_byte_length(content: &str) -> usize {
    content.len()
}

/// Same as `splitLinesForCounting` upstream: split on `\n`, dropping a
/// single trailing empty element when the content ends with `\n`.
pub fn lines_for_count(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = content.split('\n').collect();
    if content.ends_with('\n') {
        lines.pop();
    }
    lines
}

/// Format bytes as human-readable size.
pub fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn no_truncation(
    content: &str,
    total_lines: usize,
    total_bytes: usize,
    max_lines: usize,
    max_bytes: usize,
) -> TruncationResult {
    TruncationResult {
        content: content.to_owned(),
        truncated: false,
        truncated_by: None,
        total_lines,
        total_bytes,
        output_lines: total_lines,
        output_bytes: total_bytes,
        last_line_partial: false,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

fn count_newlines(bytes: &[u8]) -> usize {
    let mut total = 0usize;
    // Chunked u8 accumulation lets LLVM auto-vectorize newline counting without overflow.
    let (chunks, rem) = bytes.as_chunks::<64>();
    for chunk in chunks {
        let mut acc = 0u8;
        for &b in chunk {
            acc += u8::from(b == b'\n');
        }
        total += acc as usize;
    }
    for &b in rem {
        total += usize::from(b == b'\n');
    }
    total
}

fn count_lines_without_alloc(content: &str) -> (&str, usize) {
    if content.is_empty() {
        return ("", 0);
    }
    let body = content.strip_suffix('\n').unwrap_or(content);
    let total_lines = count_newlines(body.as_bytes()) + 1;
    (body, total_lines)
}

/// Truncate content from the head (keep first N lines/bytes).
/// Suitable for file reads where you want to see the beginning.
///
/// Never returns partial lines. If the first line exceeds the byte limit,
/// returns empty content with `first_line_exceeds_limit = true`.
pub fn truncate_head(content: &str, options: TruncationOptions) -> TruncationResult {
    let (max_lines, max_bytes) = options.resolve();

    let total_bytes = utf8_byte_length(content);
    let (body, total_lines) = count_lines_without_alloc(content);

    if total_lines <= max_lines && total_bytes <= max_bytes {
        return no_truncation(content, total_lines, total_bytes, max_lines, max_bytes);
    }

    let first_line = body.split('\n').next().unwrap_or("");
    if first_line.len() > max_bytes {
        return TruncationResult {
            content: String::new(),
            truncated: true,
            truncated_by: Some(TruncatedBy::Bytes),
            total_lines,
            total_bytes,
            output_lines: 0,
            output_bytes: 0,
            last_line_partial: false,
            first_line_exceeds_limit: true,
            max_lines,
            max_bytes,
        };
    }

    let mut kept_lines = 0usize;
    let mut kept_bytes = 0usize;
    let mut truncated_by = TruncatedBy::Lines;

    for line in body.split('\n').take(max_lines) {
        let line_bytes = line.len() + usize::from(kept_lines > 0);
        if kept_bytes + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            break;
        }
        kept_lines += 1;
        kept_bytes += line_bytes;
    }

    if kept_lines >= max_lines && kept_bytes <= max_bytes {
        truncated_by = TruncatedBy::Lines;
    }

    let output_content = if kept_lines == 0 {
        String::new()
    } else {
        body[..kept_bytes].to_owned()
    };

    TruncationResult {
        content: output_content,
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        output_lines: kept_lines,
        output_bytes: kept_bytes,
        last_line_partial: false,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// Truncate a string to fit within a byte limit (from the end), aligning to
/// UTF-8 character boundaries. Upstream slices UTF-16 code units and decodes
/// from the byte tail; the port slices the UTF-8 bytes and widens to a
/// char boundary, producing identical visible output.
fn truncate_string_to_bytes_from_end(s: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let bytes = s.as_bytes();
    if bytes.len() <= max_bytes {
        return s.to_owned();
    }
    let mut start = bytes.len() - max_bytes;
    // Skip continuation bytes so we start on a character boundary (upstream
    // skips UTF-8 continuation bytes the same way after decoding).
    while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
        start += 1;
    }
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

/// Truncate content from the tail (keep last N lines/bytes).
/// Suitable for bash output where you want to see the end (errors, final
/// results).
///
/// May return a partial first line if the last line of the original content
/// exceeds the byte limit.
pub fn truncate_tail(content: &str, options: TruncationOptions) -> TruncationResult {
    let (max_lines, max_bytes) = options.resolve();

    let total_bytes = utf8_byte_length(content);
    let (body, total_lines) = count_lines_without_alloc(content);

    if total_lines <= max_lines && total_bytes <= max_bytes {
        return no_truncation(content, total_lines, total_bytes, max_lines, max_bytes);
    }

    let mut kept_lines = 0usize;
    let mut kept_bytes = 0usize;
    let mut truncated_by = TruncatedBy::Lines;
    let mut partial_last_line: Option<String> = None;

    for line in body.rsplit('\n') {
        if kept_lines >= max_lines {
            break;
        }
        let line_bytes = line.len() + usize::from(kept_lines > 0);
        if kept_bytes + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            if kept_lines == 0 {
                let truncated_line = truncate_string_to_bytes_from_end(line, max_bytes);
                kept_bytes = truncated_line.len();
                kept_lines = 1;
                partial_last_line = Some(truncated_line);
            }
            break;
        }
        kept_lines += 1;
        kept_bytes += line_bytes;
    }

    if kept_lines >= max_lines && kept_bytes <= max_bytes {
        truncated_by = TruncatedBy::Lines;
    }

    let last_line_partial = partial_last_line.is_some();
    let output_content = if let Some(partial) = partial_last_line {
        partial
    } else if kept_lines == 0 {
        String::new()
    } else {
        body[body.len() - kept_bytes..].to_owned()
    };

    TruncationResult {
        content: output_content,
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        output_lines: kept_lines,
        output_bytes: kept_bytes,
        last_line_partial,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// Truncate a single line to max characters, adding `[truncated]` suffix.
/// Used for grep match lines.
pub fn truncate_line(line: &str, max_chars: usize) -> (String, bool) {
    if line.chars().count() <= max_chars {
        return (line.to_owned(), false);
    }
    let truncated: String = line.chars().take(max_chars).collect();
    (format!("{truncated}... [truncated]"), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_utf8_bytes() {
        let content = "aé🙂\nb";
        let result = truncate_head(
            content,
            TruncationOptions {
                max_bytes: Some(100),
                max_lines: Some(10),
            },
        );
        assert!(!result.truncated);
        assert_eq!(result.total_bytes, 9);
        assert_eq!(result.output_bytes, 9);
    }

    #[test]
    fn trailing_newline_is_not_an_extra_line() {
        let content = "line\nline\nline\n";
        let head = truncate_head(content, TruncationOptions::default());
        let tail = truncate_tail(content, TruncationOptions::default());
        assert!(!head.truncated);
        assert_eq!(head.total_lines, 3);
        assert_eq!(head.output_lines, 3);
        assert!(!tail.truncated);
        assert_eq!(tail.total_lines, 3);
    }

    #[test]
    fn truncate_head_and_tail_edge_cases_match_slice_boundaries() {
        // Empty and blank-line inputs.
        for content in ["", "\n", "a\n\n", "a\nb\nc\n", "a\nb\nc", "日本語長い行12345"] {
            for max_lines in [0, 1, 2, 5] {
                for max_bytes in [0, 3, 5, 100] {
                    let opts = TruncationOptions {
                        max_lines: Some(max_lines),
                        max_bytes: Some(max_bytes),
                    };
                    let tail = truncate_tail(content, opts);
                    assert_eq!(tail.output_bytes, tail.content.len());
                    assert!(tail.output_bytes <= max_bytes || (!tail.truncated && tail.output_bytes == content.len()));
                    let head = truncate_head(content, opts);
                    assert_eq!(head.output_bytes, head.content.len());
                    assert!(head.output_bytes <= max_bytes || (!head.truncated && head.output_bytes == content.len()));
                }
            }
        }

        // Multi-line blank tail preserves exact newline separator.
        let blank_tail = truncate_tail(
            "a\n\n\n",
            TruncationOptions {
                max_lines: Some(2),
                max_bytes: Some(100),
            },
        );
        assert!(blank_tail.truncated);
        assert_eq!(blank_tail.total_lines, 3);
        assert_eq!(blank_tail.output_lines, 2);
        assert_eq!(blank_tail.content, "\n");

        // Chunk boundary newline count (> 64 bytes with remainder).
        let many_lines = "x\n".repeat(150);
        let res = truncate_tail(
            &many_lines,
            TruncationOptions {
                max_lines: Some(3),
                max_bytes: Some(1000),
            },
        );
        assert_eq!(res.total_lines, 150);
        assert_eq!(res.output_lines, 3);
        assert_eq!(res.content, "x\nx\nx");
    }
}

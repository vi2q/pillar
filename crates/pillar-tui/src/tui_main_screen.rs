//! Port of packages/tui/src/tui-main-screen.ts (pi v0.84.3): the
//! [`TuiMainScreen`] renderer — differential rendering into the terminal's
//! main screen and scrollback.
//!
//! Reuses the already-ported algorithm pieces: [`crate::main_screen`]
//! (`decide_render`, `changed_range`, `is_append_start`, the kitty-image
//! helpers), [`crate::editor_autocomplete::BoundedTerminalWriter`] (upstream
//! declares it in this module), and [`crate::overlay`] compositing.
//!
//! divergences:
//! - upstream writes a crash file on width overflow and optional debug logs
//!   (`PILLAR_DEBUG_REDRAW`, `PILLAR_TUI_DEBUG`); the port returns `Err` with the same
//!   message and writes no files.
//! - frames are built as bounded chunks and written afterwards (Rust borrow
//!   rules; the chunking itself matches upstream).

use std::sync::Arc;

use crate::editor_autocomplete::BoundedTerminalWriter;
use crate::input::CURSOR_MARKER;
use crate::main_screen::{
    MainScreenRenderState, RenderDecision, changed_range, decide_render_with_range,
    delete_changed_kitty_images, delete_kitty_images, expand_changed_range_for_kitty_images,
    extract_kitty_image_ids, get_kitty_image_reserved_rows,
};
use crate::overlay::{
    ResolvedOverlayLayout, SEGMENT_RESET, composite_overlays_shared, prepare_overlay_shared,
};
use crate::process_terminal::Terminal;
use crate::terminal_image::is_image_line;
use crate::text_utils::visible_width;
use crate::tui::{RenderLines, TuiBase, TuiMode, TuiStopOptions, render_lines};

const SYNC_START: &str = "\u{1b}[?2026h";
const SYNC_END: &str = "\u{1b}[?2026l";
const CLEAR_SCREEN: &str = "\u{1b}[2J\u{1b}[H\u{1b}[3J";

/// Render state captured/restored across renderer swaps (upstream
/// `TuiMainScreenRenderState`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TuiMainScreenRenderState {
    pub previous_lines: RenderLines,
    pub previous_width: usize,
    pub previous_height: usize,
    pub cursor_row: usize,
    pub hardware_cursor_row: usize,
    pub max_lines_rendered: usize,
    pub previous_viewport_top: usize,
}

/// Renders into the main screen with differential updates (upstream
/// `TuiMainScreen`).
pub struct TuiMainScreen {
    base: TuiBase,
    /// The last frame's lines, shared: a frame that changes one line must not
    /// copy the whole history (`docs/PERF-BASELINE.md`).
    previous_lines: RenderLines,
    previous_kitty_image_ids: Vec<u32>,
    previous_width: usize,
    previous_height: usize,
    cursor_row: usize,
    hardware_cursor_row: usize,
    max_lines_rendered: usize,
    previous_viewport_top: usize,
    /// Paint the next frame with a full clear (see
    /// [`Self::set_clear_on_first_render`]).
    clear_on_first_render: bool,
}

impl TuiMainScreen {
    pub fn new(terminal: Box<dyn Terminal>) -> Self {
        Self {
            base: TuiBase::new(terminal, TuiMode::Regular),
            previous_lines: crate::tui::empty_lines(),
            previous_kitty_image_ids: Vec::new(),
            previous_width: 0,
            previous_height: 0,
            cursor_row: 0,
            hardware_cursor_row: 0,
            max_lines_rendered: 0,
            previous_viewport_top: 0,
            clear_on_first_render: false,
        }
    }

    /// Make the next frame clear the screen and the scrollback
    /// (upstream's `fullRender(true)` decision).
    ///
    /// divergence: upstream never needs this because one `TuiMainScreen`
    /// outlives a session replacement and its diff erases the replaced
    /// session's lines; the port rebuilds the run loop (and the renderer) per
    /// replacement, so the fresh renderer has no `previousLines` to diff and
    /// would paint the new session below the old one. The first frame after a
    /// replacement must therefore clear explicitly, which is what upstream's
    /// diff ends up doing (`extraLines > height` / `firstChanged <
    /// viewportTop` → `fullRender(true)`).
    pub fn set_clear_on_first_render(&mut self) {
        self.clear_on_first_render = true;
    }

    pub fn base(&self) -> &TuiBase {
        &self.base
    }

    pub fn base_mut(&mut self) -> &mut TuiBase {
        &mut self.base
    }

    pub fn capture_render_state(&self) -> TuiMainScreenRenderState {
        TuiMainScreenRenderState {
            previous_lines: Arc::clone(&self.previous_lines),
            previous_width: self.previous_width,
            previous_height: self.previous_height,
            cursor_row: self.cursor_row,
            hardware_cursor_row: self.hardware_cursor_row,
            max_lines_rendered: self.max_lines_rendered,
            previous_viewport_top: self.previous_viewport_top,
        }
    }

    pub fn restore_render_state(&mut self, state: &TuiMainScreenRenderState) {
        // Image lines are dropped: kitty placements do not survive a renderer
        // swap (upstream clears the tracked ids for the same reason).
        self.previous_lines = render_lines(
            state
                .previous_lines
                .iter()
                .map(|line| {
                    if is_image_line(line) {
                        String::new()
                    } else {
                        line.to_string()
                    }
                })
                .collect(),
        );
        self.previous_kitty_image_ids = Vec::new();
        self.previous_width = state.previous_width;
        self.previous_height = state.previous_height;
        self.cursor_row = state.cursor_row;
        self.hardware_cursor_row = state.hardware_cursor_row;
        self.max_lines_rendered = state.max_lines_rendered;
        self.previous_viewport_top = state.previous_viewport_top;
    }

    /// Drop all incremental render state (upstream `resetRenderState`).
    pub fn reset_render_state(&mut self) {
        self.previous_lines = crate::tui::empty_lines();
        self.previous_width = 0;
        self.previous_height = 0;
        self.cursor_row = 0;
        self.hardware_cursor_row = 0;
        self.max_lines_rendered = 0;
        self.previous_viewport_top = 0;
    }

    /// Leave the cursor after the rendered content (upstream
    /// `beforeTerminalStop`).
    pub fn before_terminal_stop(&mut self, options: TuiStopOptions) {
        if options.preserve_screen || self.previous_lines.is_empty() {
            return;
        }
        let target_row = self.previous_lines.len();
        let line_diff = target_row as isize - self.hardware_cursor_row as isize;
        let mut buffer = String::from(" ");
        if line_diff > 0 {
            buffer.push_str(&format!("\u{1b}[{line_diff}B"));
        } else if line_diff < 0 {
            buffer.push_str(&format!("\u{1b}[{}A", -line_diff));
        }
        buffer.push_str("\r\n");
        self.base.terminal_mut().write(&buffer);
    }

    pub fn start(&mut self) {
        self.base.start();
    }

    pub fn stop(&mut self, options: TuiStopOptions) {
        self.before_terminal_stop(options);
        self.base.stop(options);
    }

    fn collect_kitty_image_ids(&self, lines: &[Arc<str>]) -> Vec<u32> {
        let mut ids = Vec::new();
        for line in lines {
            for id in extract_kitty_image_ids(line) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }

    /// The ids of the changed range only (the frame had no image before, so
    /// nothing outside the range can hold one).
    fn collect_kitty_image_ids_in_range(
        &self,
        lines: &[Arc<str>],
        first: Option<usize>,
        last: Option<usize>,
    ) -> Vec<u32> {
        let (Some(first), Some(last)) = (first, last) else {
            return Vec::new();
        };
        let end = last.min(lines.len().saturating_sub(1));
        let mut ids = Vec::new();
        for line in lines.iter().take(end + 1).skip(first) {
            for id in extract_kitty_image_ids(line) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }

    fn render_state(&self, has_overlays: bool) -> MainScreenRenderState {
        MainScreenRenderState {
            previous_lines: Arc::clone(&self.previous_lines),
            previous_width: self.previous_width,
            previous_height: self.previous_height,
            max_lines_rendered: self.max_lines_rendered,
            previous_viewport_top: self.previous_viewport_top,
            has_overlays,
            clear_on_shrink: self.base.clear_on_shrink(),
            is_termux: is_termux_session(),
        }
    }

    /// Component tree plus overlays (upstream the overlay step in `doRender`).
    ///
    /// Without visible overlays the tree's shared frame is handed on as-is.
    /// With overlays, only the viewport rows touched by an overlay allocate new
    /// strings; untouched history rows keep sharing their `Arc<str>` handles.
    fn compose(&mut self, width: usize, height: usize) -> RenderLines {
        let lines = self.base.render(width);
        if !self.base.has_overlay_entries() {
            return lines;
        }
        let ids = self.base.overlay_ids();
        let mut overlays: Vec<(RenderLines, usize, ResolvedOverlayLayout)> =
            Vec::with_capacity(ids.len());
        for id in ids {
            let options = self.base.overlay_options(id).cloned().unwrap_or_default();
            if !options.is_visible(width, height) {
                continue;
            }
            let Some(component) = self.base.overlay_component_mut(id) else {
                continue;
            };
            let overlay_lines = component.render(width);
            overlays.push(prepare_overlay_shared(
                Some(&options),
                overlay_lines,
                width,
                height,
            ));
        }
        composite_overlays_shared(lines, &overlays, width, height)
    }

    /// Append one frame line, dropping the hardware-cursor marker and adding
    /// the segment reset.
    ///
    /// divergence: upstream strips the marker while it scans for the cursor
    /// position and maps the reset over every line before writing. The port
    /// keeps the shared frame immutable and does both here (the marker and the
    /// reset are zero-width for `visible_width`, so the diff and the stored
    /// lines are unaffected).
    fn append_line<W: FnMut(&str)>(output: &mut BoundedTerminalWriter<W>, line: &str) {
        match line.find(CURSOR_MARKER) {
            Some(index) => {
                output.append(&line[..index]);
                output.append(&line[index + CURSOR_MARKER.len()..]);
            }
            None => output.append(line),
        }
        if !is_image_line(line) {
            output.append(SEGMENT_RESET);
        }
    }

    /// The hardware-cursor marker's position, without stripping it from the
    /// frame (upstream's `extractCursorPosition` strips while scanning).
    ///
    /// divergence: the frame is shared between frames, so the port cannot
    /// mutate it; the marker is dropped where the line is written
    /// ([`Self::append_line`]). Only the bottom viewport is scanned, like
    /// upstream.
    fn find_cursor_position(lines: &[Arc<str>], height: usize) -> Option<(usize, usize)> {
        let viewport_top = lines.len().saturating_sub(height);
        for row in (viewport_top..lines.len()).rev() {
            let line = &lines[row];
            if let Some(index) = line.find(CURSOR_MARKER) {
                let col = visible_width(&line[..index]);
                return Some((row, col));
            }
        }
        None
    }

    /// Write a bounded chunk batch to the terminal (upstream flushes the
    /// bounded writer straight to stdout).
    fn write_chunks(&mut self, chunks: Vec<String>) {
        for chunk in chunks {
            self.base.terminal_mut().write(&chunk);
        }
    }

    /// Draw one frame (upstream `doRender`). Returns an error when a rendered
    /// line exceeds the terminal width, after restoring the terminal.
    pub fn do_render(&mut self) -> Result<(), String> {
        if self.base.is_stopped() {
            return Ok(());
        }
        let width = self.base.terminal().columns();
        let height = self.base.terminal().rows();
        // Width/height changes are classified by `decide_render`; the local
        // flag drives only the viewport recomputation below.
        let height_changed = self.previous_height != 0 && self.previous_height != height;

        let previous_buffer_length = if self.previous_height > 0 {
            self.previous_viewport_top + self.previous_height
        } else {
            height
        };
        let mut prev_viewport_top = if height_changed {
            previous_buffer_length.saturating_sub(height)
        } else {
            self.previous_viewport_top
        };
        let mut viewport_top = prev_viewport_top;
        let mut hardware_cursor_row = self.hardware_cursor_row;

        let new_lines = self.compose(width, height);
        let cursor_pos = Self::find_cursor_position(&new_lines, height);
        // The segment reset is appended when a line is written (upstream maps
        // over the frame here): rebuilding every line just to add a constant
        // suffix cost ~1.2 ms per frame on an 8k-line transcript
        // (docs/PERF-BASELINE.md). Line equality is unaffected by the suffix,
        // so the diff and the stored `previous_lines` stay suffix-free.

        // One diff scan per frame: `decide_render` classifies the frame from
        // the same range the differential paths below use (upstream computes
        // it once; the port used to run the full scan twice).
        let range = changed_range(&self.previous_lines, &new_lines);
        let decision = decide_render_with_range(
            &self.render_state(self.base.has_overlay_entries()),
            &new_lines,
            width,
            height,
            range,
        );

        // First render / width / height / clearOnShrink: redraw everything.
        if matches!(
            decision,
            RenderDecision::FirstRender
                | RenderDecision::WidthChanged
                | RenderDecision::HeightChanged
                | RenderDecision::ClearOnShrink
        ) {
            let clear =
                self.clear_on_first_render || !matches!(decision, RenderDecision::FirstRender);
            self.clear_on_first_render = false;
            self.full_render(&new_lines, width, height, clear, cursor_pos);
            return Ok(());
        }

        // Compute the precise changed range (the decision tree classifies the
        // frame, the paths below need the indices).
        //
        // The kitty-image ids of the new frame are collected here, before the
        // range is expanded: with no image line in either frame there is
        // nothing to expand, and the expansion walk is two full scans of both
        // line sets (~0.26 ms on an 8k-line transcript, docs/PERF-BASELINE.md).
        //
        // The collection itself is bounded the same way: when the previous
        // frame had no image, an image can only appear in a changed line, so
        // the full-line scan (0.13 ms) is only needed once a frame actually
        // carries one.
        let new_kitty_image_ids = if self.previous_kitty_image_ids.is_empty() {
            self.collect_kitty_image_ids_in_range(&new_lines, range.0, range.1)
        } else {
            self.collect_kitty_image_ids(&new_lines)
        };
        let (first, last, appended) = range;
        let (first_changed, last_changed) = match (first, last) {
            (Some(first), Some(last)) => {
                if self.previous_kitty_image_ids.is_empty() && new_kitty_image_ids.is_empty() {
                    (Some(first), Some(last))
                } else {
                    let (expanded_first, expanded_last) = expand_changed_range_for_kitty_images(
                        first,
                        last,
                        &self.previous_lines,
                        &new_lines,
                    );
                    (Some(expanded_first), Some(expanded_last))
                }
            }
            _ => (None, None),
        };
        let append_start = appended
            && first_changed == Some(self.previous_lines.len())
            && first_changed.is_some_and(|first| first > 0);

        // No changes: still reposition the hardware cursor.
        let Some(first_changed) = first_changed else {
            self.position_hardware_cursor(cursor_pos, new_lines.len());
            self.previous_viewport_top = prev_viewport_top;
            self.previous_height = height;
            return Ok(());
        };
        let last_changed = last_changed.unwrap_or(first_changed);

        // Only deletions: clear the extra lines without scrolling.
        if first_changed >= new_lines.len() {
            if self.previous_lines.len() > new_lines.len() {
                let target_row = new_lines.len().saturating_sub(1);
                if target_row < prev_viewport_top {
                    self.full_render(&new_lines, width, height, true, cursor_pos);
                    return Ok(());
                }
                let extra_lines = self.previous_lines.len() - new_lines.len();
                if extra_lines > height {
                    self.full_render(&new_lines, width, height, true, cursor_pos);
                    return Ok(());
                }

                let mut chunks: Vec<String> = Vec::new();
                let mut output =
                    BoundedTerminalWriter::new(|data: &str| chunks.push(data.to_string()));
                output.append(SYNC_START);
                output.append(&delete_changed_kitty_images(
                    first_changed,
                    last_changed,
                    &self.previous_lines,
                ));
                let line_diff = compute_line_diff(
                    target_row,
                    viewport_top,
                    hardware_cursor_row,
                    prev_viewport_top,
                );
                if line_diff > 0 {
                    output.append(&format!("\u{1b}[{line_diff}B"));
                } else if line_diff < 0 {
                    output.append(&format!("\u{1b}[{}A", -line_diff));
                }
                output.append("\r");
                let clear_start_offset = if new_lines.is_empty() { 0 } else { 1 };
                if extra_lines > 0 && clear_start_offset > 0 {
                    output.append(&format!("\u{1b}[{clear_start_offset}B"));
                }
                for index in 0..extra_lines {
                    output.append("\r\u{1b}[2K");
                    if index < extra_lines - 1 {
                        output.append("\u{1b}[1B");
                    }
                }
                let move_back = extra_lines - 1 + clear_start_offset;
                if move_back > 0 {
                    output.append(&format!("\u{1b}[{move_back}A"));
                }
                output.append(SYNC_END);
                output.flush();
                self.write_chunks(chunks);

                self.cursor_row = target_row;
                self.hardware_cursor_row = target_row;
            }
            self.position_hardware_cursor(cursor_pos, new_lines.len());
            self.previous_lines = new_lines;
            self.previous_kitty_image_ids = new_kitty_image_ids;
            self.previous_width = width;
            self.previous_height = height;
            self.previous_viewport_top = prev_viewport_top;
            return Ok(());
        }

        // Differential render from the first changed line to the last.
        let mut chunks: Vec<String> = Vec::new();
        let mut output = BoundedTerminalWriter::new(|data: &str| chunks.push(data.to_string()));
        output.append(SYNC_START);
        output.append(&delete_changed_kitty_images(
            first_changed,
            last_changed,
            &self.previous_lines,
        ));

        let prev_viewport_bottom = prev_viewport_top + height - 1;
        let move_target_row = if append_start {
            first_changed - 1
        } else {
            first_changed
        };
        if move_target_row > prev_viewport_bottom {
            let current_screen_row = hardware_cursor_row
                .saturating_sub(prev_viewport_top)
                .min(height - 1);
            let move_to_bottom = height - 1 - current_screen_row;
            if move_to_bottom > 0 {
                output.append(&format!("\u{1b}[{move_to_bottom}B"));
            }
            let scroll = move_target_row - prev_viewport_bottom;
            for _ in 0..scroll {
                output.append("\r\n");
            }
            prev_viewport_top += scroll;
            viewport_top += scroll;
            hardware_cursor_row = move_target_row;
        }

        let line_diff = compute_line_diff(
            move_target_row,
            viewport_top,
            hardware_cursor_row,
            prev_viewport_top,
        );
        if line_diff > 0 {
            output.append(&format!("\u{1b}[{line_diff}B"));
        } else if line_diff < 0 {
            output.append(&format!("\u{1b}[{}A", -line_diff));
        }
        output.append(if append_start { "\r\n" } else { "\r" });

        let render_end = last_changed.min(new_lines.len() - 1);
        let mut index = first_changed;
        while index <= render_end {
            if index > first_changed {
                output.append("\r\n");
            }
            let line = &new_lines[index];
            let image_rows = if is_image_line(line) {
                get_kitty_image_reserved_rows(&new_lines, index, render_end)
            } else {
                1
            };
            if image_rows > 1 {
                let image_start_screen_row = index as isize - viewport_top as isize;
                if image_start_screen_row < 0
                    || image_start_screen_row as usize + image_rows > height
                {
                    // Pre-clearing would scroll: fall back to a full redraw.
                    self.full_render(&new_lines, width, height, true, cursor_pos);
                    return Ok(());
                }
                output.append("\u{1b}[2K");
                for _ in 1..image_rows {
                    output.append("\r\n\u{1b}[2K");
                }
                output.append(&format!("\u{1b}[{}A", image_rows - 1));
                Self::append_line(&mut output, line);
                output.append(&format!("\u{1b}[{}B", image_rows - 1));
                index += image_rows;
                continue;
            }

            output.append("\u{1b}[2K");
            if !is_image_line(line) && visible_width(line) > width {
                // Restore the terminal before surfacing the fault
                // (upstream throws after `stop()`).
                let error = format!(
                    "Rendered line {index} exceeds terminal width ({} > {width}).\n\n\
                     This is likely caused by a custom TUI component not truncating its output.\n\
                     Use visibleWidth() to measure and truncateToWidth() to truncate lines.",
                    visible_width(line)
                );
                self.stop(TuiStopOptions::default());
                return Err(error);
            }
            Self::append_line(&mut output, line);
            index += 1;
        }

        // Clear lines that no longer exist and move back to the content end.
        let mut final_cursor_row = render_end;
        if self.previous_lines.len() > new_lines.len() {
            if render_end < new_lines.len() - 1 {
                let move_down = new_lines.len() - 1 - render_end;
                output.append(&format!("\u{1b}[{move_down}B"));
                final_cursor_row = new_lines.len() - 1;
            }
            let extra_lines = self.previous_lines.len() - new_lines.len();
            for _ in new_lines.len()..self.previous_lines.len() {
                output.append("\r\n\u{1b}[2K");
            }
            output.append(&format!("\u{1b}[{extra_lines}A"));
        }
        output.append(SYNC_END);
        output.flush();
        self.write_chunks(chunks);

        self.cursor_row = new_lines.len().saturating_sub(1);
        self.hardware_cursor_row = final_cursor_row;
        self.max_lines_rendered = self.max_lines_rendered.max(new_lines.len());
        self.previous_viewport_top =
            prev_viewport_top.max((final_cursor_row + 1).saturating_sub(height));
        self.position_hardware_cursor(cursor_pos, new_lines.len());

        self.previous_lines = new_lines;
        self.previous_kitty_image_ids = new_kitty_image_ids;
        self.previous_width = width;
        self.previous_height = height;
        Ok(())
    }

    fn full_render(
        &mut self,
        new_lines: &RenderLines,
        width: usize,
        height: usize,
        clear: bool,
        cursor_pos: Option<(usize, usize)>,
    ) {
        self.base.note_full_redraw();
        let mut chunks: Vec<String> = Vec::new();
        let mut output = BoundedTerminalWriter::new(|data: &str| chunks.push(data.to_string()));
        output.append(SYNC_START);
        if clear {
            for id in self.previous_kitty_image_ids.clone() {
                output.append(&delete_kitty_images(&[id]));
            }
            output.append(CLEAR_SCREEN);
        }
        let mut index = 0;
        while index < new_lines.len() {
            if index > 0 {
                output.append("\r\n");
            }
            let line = &new_lines[index];
            let image_rows = if is_image_line(line) {
                get_kitty_image_reserved_rows(new_lines, index, new_lines.len().saturating_sub(1))
            } else {
                1
            };
            if image_rows > 1 && image_rows <= height {
                for _ in 1..image_rows {
                    output.append("\r\n");
                }
                output.append(&format!("\u{1b}[{}A", image_rows - 1));
                Self::append_line(&mut output, line);
                output.append(&format!("\u{1b}[{}B", image_rows - 1));
                index += image_rows;
                continue;
            }
            Self::append_line(&mut output, line);
            index += 1;
        }
        output.append(SYNC_END);
        output.flush();
        self.write_chunks(chunks);

        self.cursor_row = new_lines.len().saturating_sub(1);
        self.hardware_cursor_row = self.cursor_row;
        self.max_lines_rendered = if clear {
            new_lines.len()
        } else {
            self.max_lines_rendered.max(new_lines.len())
        };
        let buffer_length = height.max(new_lines.len());
        self.previous_viewport_top = buffer_length.saturating_sub(height);
        self.position_hardware_cursor(cursor_pos, new_lines.len());
        // Share the frame instead of copying every line (the caller already
        // owns it as an `Arc`).
        self.previous_lines = Arc::clone(new_lines);
        self.previous_kitty_image_ids = self.collect_kitty_image_ids(new_lines);
        self.previous_width = width;
        self.previous_height = height;
    }

    /// Show the hardware cursor at the marker position (upstream
    /// `positionHardwareCursor`).
    fn position_hardware_cursor(&mut self, cursor_pos: Option<(usize, usize)>, total_lines: usize) {
        let Some((row, col)) = cursor_pos else {
            self.base.terminal_mut().hide_cursor();
            return;
        };
        if total_lines == 0 {
            self.base.terminal_mut().hide_cursor();
            return;
        }
        let target_row = row.min(total_lines - 1);
        let target_col = col;

        let row_delta = target_row as isize - self.hardware_cursor_row as isize;
        let mut buffer = String::new();
        if row_delta > 0 {
            buffer.push_str(&format!("\u{1b}[{row_delta}B"));
        } else if row_delta < 0 {
            buffer.push_str(&format!("\u{1b}[{}A", -row_delta));
        }
        // Absolute column, 1-indexed.
        buffer.push_str(&format!("\u{1b}[{}G", target_col + 1));
        if !buffer.is_empty() {
            self.base.terminal_mut().write(&buffer);
        }
        self.hardware_cursor_row = target_row;
        if self.base.show_hardware_cursor() {
            self.base.terminal_mut().show_cursor();
        } else {
            self.base.terminal_mut().hide_cursor();
        }
    }
}

/// Cursor movement between the tracked viewport and the target row
/// (upstream `computeLineDiff`).
fn compute_line_diff(
    target_row: usize,
    viewport_top: usize,
    hardware_cursor_row: usize,
    prev_viewport_top: usize,
) -> isize {
    let current_screen_row = hardware_cursor_row as isize - prev_viewport_top as isize;
    let target_screen_row = target_row as isize - viewport_top as isize;
    target_screen_row - current_screen_row
}

/// Whether the session runs in Termux (upstream `isTermuxSession`).
pub fn is_termux_session() -> bool {
    std::env::var("TERMUX_VERSION").is_ok()
}

#[cfg(test)]
mod overlay_compose_tests {
    use super::*;
    use crate::overlay::OverlayOptions;
    use crate::tui::Component;
    use std::time::{Duration, Instant};

    struct StaticTerminal(usize, usize);
    impl Terminal for StaticTerminal {
        fn start(&mut self) {}
        fn stop(&mut self) {}
        fn drain_input(&mut self, _max_ms: u64, _idle_ms: u64) {}
        fn write(&mut self, _data: &str) {}
        fn read_input(&mut self, _timeout: Duration) -> Option<String> {
            None
        }
        fn feed_input_bytes(&mut self, data: &str, _now: Instant) -> Vec<String> {
            vec![data.to_string()]
        }
        fn flush_pending_input(&mut self, _now: Instant) -> Vec<String> {
            Vec::new()
        }
        fn handle_sequence(&mut self, sequence: &str) -> Option<String> {
            Some(sequence.to_string())
        }
        fn normalize_input(&self, sequence: &str) -> String {
            sequence.to_string()
        }
        fn columns(&self) -> usize {
            self.0
        }
        fn rows(&self) -> usize {
            self.1
        }
        fn resize_if_changed(&mut self) -> bool {
            false
        }
        fn kitty_protocol_active(&self) -> bool {
            false
        }
        fn move_by(&mut self, _lines: i64) {}
        fn hide_cursor(&mut self) {}
        fn show_cursor(&mut self) {}
        fn clear_line(&mut self) {}
        fn clear_from_cursor(&mut self) {}
        fn clear_screen(&mut self) {}
        fn set_title(&mut self, _title: &str) {}
        fn set_progress(&mut self, _active: bool) {}
        fn progress_keepalive(&mut self, _now: Instant) -> bool {
            false
        }
    }

    struct CachedLines(RenderLines);
    impl Component for CachedLines {
        fn render(&mut self, _width: usize) -> RenderLines {
            Arc::clone(&self.0)
        }
    }

    #[test]
    fn compose_shares_untouched_history_lines_with_visible_overlay_and_passes_through_when_hidden() {
        let transcript: RenderLines =
            render_lines((0..100).map(|i| format!("history line {i:03}")).collect());
        let overlay: RenderLines = render_lines(vec!["[overlay]".to_string()]);

        let mut screen = TuiMainScreen::new(Box::new(StaticTerminal(120, 20)));
        screen.base_mut().start();
        screen
            .base_mut()
            .add_child(Box::new(CachedLines(Arc::clone(&transcript))));
        screen.base_mut().show_overlay(
            Box::new(CachedLines(overlay)),
            OverlayOptions {
                visible: Some(Arc::new(|w, _| w >= 100)),
                ..Default::default()
            },
        );

        let hidden = screen.compose(80, 20);
        let hidden_again = screen.compose(80, 20);
        assert!(Arc::ptr_eq(&hidden, &hidden_again));
        for i in 0..100 {
            assert!(Arc::ptr_eq(&hidden[i], &transcript[i]));
        }

        let shown = screen.compose(120, 20);
        assert_eq!(shown.len(), 100);
        for i in 0..80 {
            assert!(Arc::ptr_eq(&shown[i], &transcript[i]));
        }
        assert!(shown[80..].iter().any(|line| line.contains("[overlay]")));
    }
}

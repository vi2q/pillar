//! Port of packages/tui/src/components/select-list.ts (pi v0.84.3):
//! filtered item list with two-column layout, scrolling window, and
//! selection callbacks.
//!
//! divergences: keybinding dispatch (handleInput) stays host-side since
//! the keybindings table lives in the runtime; the port exposes the
//! same movement primitives (up/down wrap, confirm, cancel) as plain
//! methods. Theme functions are plain fn pointers / closures instead of
//! an object.

use crate::text_utils::{truncate_to_width, visible_width};

const DEFAULT_PRIMARY_COLUMN_WIDTH: usize = 32;
const PRIMARY_COLUMN_GAP: usize = 2;
const MIN_DESCRIPTION_WIDTH: usize = 10;
const PREFIX_WIDTH: usize = 2;

fn normalize_to_single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for ch in text.chars() {
        if ch == '\r' || ch == '\n' {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else {
            in_run = false;
            out.push(ch);
        }
    }
    let trimmed = out.trim();
    if trimmed.len() == out.len() {
        out
    } else {
        trimmed.to_owned()
    }
}

fn clamp(value: usize, min: usize, max: usize) -> usize {
    value.max(min).min(max)
}

fn display_value(item: &SelectItem) -> &str {
    if item.label.is_empty() {
        &item.value
    } else {
        &item.label
    }
}

struct CachedItemMeta {
    lowercase_value: String,
    primary_width: usize,
    description_single_line: Option<String>,
}

/// A selectable item (upstream `SelectItem`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectItem {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

/// Theme hooks (upstream `SelectListTheme`).
pub struct SelectListTheme {
    pub selected_prefix: Box<dyn Fn(&str) -> String + Send>,
    pub selected_text: Box<dyn Fn(&str) -> String + Send>,
    pub description: Box<dyn Fn(&str) -> String + Send>,
    pub scroll_info: Box<dyn Fn(&str) -> String + Send>,
    pub no_match: Box<dyn Fn(&str) -> String + Send>,
}

impl Default for SelectListTheme {
    /// Unstyled defaults (port-only): every hook passes its text through.
    fn default() -> Self {
        Self {
            selected_prefix: Box::new(|text| text.to_string()),
            selected_text: Box::new(|text| text.to_string()),
            description: Box::new(|text| text.to_string()),
            scroll_info: Box::new(|text| text.to_string()),
            no_match: Box::new(|text| text.to_string()),
        }
    }
}

/// Layout overrides (upstream `SelectListLayoutOptions`).
#[derive(Default)]
pub struct SelectListLayoutOptions {
    pub min_primary_column_width: Option<usize>,
    pub max_primary_column_width: Option<usize>,
    pub truncate_primary: Option<Box<TruncatePrimaryFn>>,
}

/// Hook type for a custom `truncate_primary` (upstream the
/// `truncatePrimary` option).
pub type TruncatePrimaryFn = dyn Fn(TruncatePrimaryContext<'_>) -> String + Send;

/// Context passed to a custom `truncate_primary` hook (upstream
/// `SelectListTruncatePrimaryContext`).
pub struct TruncatePrimaryContext<'a> {
    pub text: &'a str,
    pub max_width: usize,
    pub column_width: usize,
    pub item: &'a SelectItem,
    pub is_selected: bool,
}

/// Filtered select list (upstream `SelectList`).
pub struct SelectList {
    items: Vec<SelectItem>,
    item_meta: Vec<CachedItemMeta>,
    /// Populated only when a non-empty filter is active; unfiltered views
    /// borrow `items` directly to avoid duplicating the full list.
    filtered_items: Vec<SelectItem>,
    filtered_meta_indices: Vec<usize>,
    is_filtered: bool,
    unfiltered_primary_column_width: usize,
    cached_primary_column_width: usize,
    selected_index: usize,
    max_visible: usize,
    layout: SelectListLayoutOptions,
}

impl SelectList {
    pub fn new(
        items: Vec<SelectItem>,
        max_visible: usize,
        layout: SelectListLayoutOptions,
    ) -> Self {
        let mut widest_primary = 0usize;
        let mut item_meta = Vec::with_capacity(items.len());
        for item in &items {
            let primary_width = visible_width(display_value(item)) + PRIMARY_COLUMN_GAP;
            widest_primary = widest_primary.max(primary_width);
            item_meta.push(CachedItemMeta {
                lowercase_value: item.value.to_lowercase(),
                primary_width,
                description_single_line: item
                    .description
                    .as_deref()
                    .map(normalize_to_single_line),
            });
        }
        let bounds = primary_column_bounds(&layout);
        let unfiltered_primary_column_width = clamp(widest_primary, bounds.0, bounds.1);
        Self {
            items,
            item_meta,
            filtered_items: Vec::new(),
            filtered_meta_indices: Vec::new(),
            is_filtered: false,
            unfiltered_primary_column_width,
            cached_primary_column_width: unfiltered_primary_column_width,
            selected_index: 0,
            max_visible,
            layout,
        }
    }

    /// Filter by case-insensitive value prefix; resets selection
    /// (upstream `setFilter`).
    pub fn set_filter(&mut self, filter: &str) {
        self.selected_index = 0;
        if filter.is_empty() {
            self.is_filtered = false;
            self.filtered_items.clear();
            self.filtered_meta_indices.clear();
            self.cached_primary_column_width = self.unfiltered_primary_column_width;
            return;
        }
        let filter = filter.to_lowercase();
        self.is_filtered = true;
        self.filtered_items.clear();
        self.filtered_meta_indices.clear();
        let mut widest_primary = 0usize;
        for (idx, (item, meta)) in self.items.iter().zip(&self.item_meta).enumerate() {
            if meta.lowercase_value.starts_with(&filter) {
                self.filtered_items.push(item.clone());
                self.filtered_meta_indices.push(idx);
                widest_primary = widest_primary.max(meta.primary_width);
            }
        }
        let bounds = primary_column_bounds(&self.layout);
        self.cached_primary_column_width = clamp(widest_primary, bounds.0, bounds.1);
    }

    pub fn set_selected_index(&mut self, index: usize) {
        let len = self.filtered_items().len();
        self.selected_index = index.min(len.saturating_sub(1));
    }

    pub fn selected_index(&self) -> usize {
        self.selected_index
    }

    pub fn filtered_items(&self) -> &[SelectItem] {
        if self.is_filtered {
            &self.filtered_items
        } else {
            &self.items
        }
    }

    /// Currently highlighted item (upstream `getSelectedItem`).
    pub fn get_selected_item(&self) -> Option<&SelectItem> {
        self.filtered_items().get(self.selected_index)
    }

    /// Move up with wrap (upstream the `tui.select.up` branch).
    pub fn move_up(&mut self) {
        let len = self.filtered_items().len();
        self.selected_index = if self.selected_index == 0 {
            len.saturating_sub(1)
        } else {
            self.selected_index - 1
        };
    }

    /// Move down with wrap (upstream the `tui.select.down` branch).
    pub fn move_down(&mut self) {
        let len = self.filtered_items().len();
        if len > 0 {
            self.selected_index = (self.selected_index + 1) % len;
        }
    }

    pub fn render(&self, width: usize, theme: &SelectListTheme) -> Vec<String> {
        let visible_items = self.filtered_items();
        if visible_items.is_empty() {
            return vec![(theme.no_match)("  No matching commands")];
        }

        let primary_column_width = self.cached_primary_column_width;
        let total = visible_items.len();
        let start_index = self
            .selected_index
            .saturating_sub(self.max_visible / 2)
            .min(total.saturating_sub(self.max_visible));
        let end_index = (start_index + self.max_visible).min(total);
        let has_scroll = start_index > 0 || end_index < total;
        let mut lines = Vec::with_capacity((end_index - start_index) + usize::from(has_scroll));

        for (offset, item) in visible_items[start_index..end_index].iter().enumerate() {
            let i = start_index + offset;
            let meta_index = if self.is_filtered {
                self.filtered_meta_indices[i]
            } else {
                i
            };
            let is_selected = i == self.selected_index;
            let description_single_line =
                self.item_meta[meta_index].description_single_line.as_deref();
            lines.push(self.render_item(
                item,
                is_selected,
                width,
                description_single_line,
                primary_column_width,
                theme,
            ));
        }

        if has_scroll {
            let scroll_text = format!("  ({}/{})", self.selected_index + 1, total);
            lines.push((theme.scroll_info)(&truncate_to_width(
                &scroll_text,
                width.saturating_sub(2),
                "",
                false,
            )));
        }

        lines
    }

    fn render_item(
        &self,
        item: &SelectItem,
        is_selected: bool,
        width: usize,
        description_single_line: Option<&str>,
        primary_column_width: usize,
        theme: &SelectListTheme,
    ) -> String {
        let prefix = if is_selected { "→ " } else { "  " };

        if let Some(description) = description_single_line
            && width > 40
        {
            let effective_primary_column_width = primary_column_width
                .min(width.saturating_sub(PREFIX_WIDTH + 4))
                .max(1);
            let max_primary_width = (effective_primary_column_width - 1).max(1);
            let truncated_value = self.truncate_primary(
                item,
                is_selected,
                max_primary_width,
                effective_primary_column_width,
            );
            let truncated_value_width = visible_width(&truncated_value);
            let spacing_len = effective_primary_column_width
                .saturating_sub(truncated_value_width)
                .max(1);
            let description_start = PREFIX_WIDTH + truncated_value_width + spacing_len;
            let remaining_width = width.saturating_sub(description_start + 2);

            if remaining_width > MIN_DESCRIPTION_WIDTH {
                let truncated_desc = truncate_to_width(description, remaining_width, "", false);
                if is_selected {
                    let mut buf = String::with_capacity(
                        prefix.len() + truncated_value.len() + spacing_len + truncated_desc.len(),
                    );
                    buf.push_str(prefix);
                    buf.push_str(&truncated_value);
                    for _ in 0..spacing_len {
                        buf.push(' ');
                    }
                    buf.push_str(&truncated_desc);
                    return (theme.selected_text)(&buf);
                }
                let mut desc_buf = String::with_capacity(spacing_len + truncated_desc.len());
                for _ in 0..spacing_len {
                    desc_buf.push(' ');
                }
                desc_buf.push_str(&truncated_desc);
                let desc_text = (theme.description)(&desc_buf);
                let mut out =
                    String::with_capacity(prefix.len() + truncated_value.len() + desc_text.len());
                out.push_str(prefix);
                out.push_str(&truncated_value);
                out.push_str(&desc_text);
                return out;
            }
        }

        let max_width = width.saturating_sub(PREFIX_WIDTH + 2);
        let truncated_value = self.truncate_primary(item, is_selected, max_width, max_width);
        let mut out = String::with_capacity(prefix.len() + truncated_value.len());
        out.push_str(prefix);
        out.push_str(&truncated_value);
        if is_selected {
            (theme.selected_text)(&out)
        } else {
            out
        }
    }

    fn truncate_primary(
        &self,
        item: &SelectItem,
        is_selected: bool,
        max_width: usize,
        column_width: usize,
    ) -> String {
        let display = display_value(item);
        match &self.layout.truncate_primary {
            Some(hook) => {
                let custom = hook(TruncatePrimaryContext {
                    text: display,
                    max_width,
                    column_width,
                    item,
                    is_selected,
                });
                truncate_to_width(&custom, max_width, "", false)
            }
            None => truncate_to_width(display, max_width, "", false),
        }
    }
}

fn primary_column_bounds(layout: &SelectListLayoutOptions) -> (usize, usize) {
    let raw_min = layout
        .min_primary_column_width
        .or(layout.max_primary_column_width)
        .unwrap_or(DEFAULT_PRIMARY_COLUMN_WIDTH);
    let raw_max = layout
        .max_primary_column_width
        .or(layout.min_primary_column_width)
        .unwrap_or(DEFAULT_PRIMARY_COLUMN_WIDTH);
    (raw_min.min(raw_max).max(1), raw_min.max(raw_max).max(1))
}

#[cfg(test)]
mod r16_06_tests {
    use super::*;

    #[test]
    fn filter_reset_and_cached_column_width_match_dynamic_width() {
        let items = vec![
            SelectItem {
                value: "short".into(),
                label: "short".into(),
                description: Some("line1\r\nline2".into()),
            },
            SelectItem {
                value: "very-long-command-name".into(),
                label: "very-long-command-name".into(),
                description: Some("details".into()),
            },
        ];
        let mut list = SelectList::new(
            items,
            5,
            SelectListLayoutOptions {
                min_primary_column_width: Some(8),
                max_primary_column_width: Some(40),
                truncate_primary: None,
            },
        );
        let theme = SelectListTheme::default();
        assert_eq!(list.cached_primary_column_width, "very-long-command-name".len() + 2);
        list.set_filter("sho");
        assert_eq!(list.filtered_items().len(), 1);
        assert_eq!(list.cached_primary_column_width, 8);
        let lines = list.render(80, &theme);
        assert!(lines[0].contains("line1 line2"), "{lines:?}");
        list.set_filter("");
        assert_eq!(list.filtered_items().len(), 2);
        assert_eq!(list.cached_primary_column_width, "very-long-command-name".len() + 2);
    }
}

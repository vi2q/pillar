//! Port of packages/agent/src/search/scanning.ts (pi v0.84.3) — the shared
//! scanner that adapts session-like readables (`getMetadata`, `findEntries`,
//! `getLabel`) into projected search candidates and hits.
//!
//! divergence: upstream is generic over `TMetadata extends SessionMetadata`
//! and over the hit type via an unchecked cast of the default hit; the port
//! fixes the metadata shape to `SessionMetadata` (richer backend metadata is
//! reachable through `Session::metadata_json`) and requires
//! `H: From<ScanningSessionSearchHit>` instead of the cast. Upstream
//! `sourceOptions` folds into the source closure, which receives the
//! normalized query text and search options directly.

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures::{FutureExt, Stream, StreamExt, future::BoxFuture, stream::BoxStream};

use super::{SearchError, SessionSearchOptions};
use crate::abort::AbortSignal;
use crate::harness::session::memory::{Session, SessionStorage};
use crate::harness::session::types::{
    AgentMessage, Entry, EntryOrder, EntryPayload, EntryQuery, SessionError, SessionMetadata,
};
use pillar_ai::types::{Content, Message, UserContent};

/// Page size when neither the caller nor the options set one (upstream
/// `scanReadableEntries` default).
const DEFAULT_PAGE_SIZE: usize = 100;

/// Session-like read access used by the scanner (upstream `ScanningReadable`
/// is a Pick of `SessionStorage`). Blanket-implemented for every
/// [`SessionStorage`] backend and for the [`Session`] facade.
pub trait ScanningReadable: Send + Sync {
    fn get_metadata(&self) -> Result<SessionMetadata, SessionError>;
    fn find_entries(&self, query: &EntryQuery) -> Result<Vec<Entry>, SessionError>;
    fn get_label(&self, id: &str) -> Result<Option<String>, SessionError>;
    fn get_labels(&self, ids: &[&str]) -> Result<Vec<Option<String>>, SessionError> {
        ids.iter().map(|id| self.get_label(id)).collect()
    }
}

impl<T: SessionStorage + ?Sized> ScanningReadable for T {
    fn get_metadata(&self) -> Result<SessionMetadata, SessionError> {
        SessionStorage::get_metadata(self)
    }

    fn find_entries(&self, query: &EntryQuery) -> Result<Vec<Entry>, SessionError> {
        SessionStorage::find_entries(self, query)
    }

    fn get_label(&self, id: &str) -> Result<Option<String>, SessionError> {
        SessionStorage::get_label(self, id)
    }

    fn get_labels(&self, ids: &[&str]) -> Result<Vec<Option<String>>, SessionError> {
        SessionStorage::get_labels(self, ids)
    }
}

impl ScanningReadable for Session {
    fn get_metadata(&self) -> Result<SessionMetadata, SessionError> {
        Session::get_metadata(self)
    }

    fn find_entries(&self, query: &EntryQuery) -> Result<Vec<Entry>, SessionError> {
        Session::find_entries(self, query)
    }

    fn get_label(&self, id: &str) -> Result<Option<String>, SessionError> {
        Session::get_label(self, id)
    }

    fn get_labels(&self, ids: &[&str]) -> Result<Vec<Option<String>>, SessionError> {
        Session::get_labels(self, ids)
    }
}

/// Searchable-text projection (upstream `ScanningSearchTextProjector`).
pub type ProjectTextFn =
    Arc<dyn Fn(&SessionMetadata, &Entry, Option<&str>) -> String + Send + Sync>;

/// Match predicate (upstream `ScanningSessionSearchOptions.match`). Receives
/// the normalized query text.
pub type MatchFn =
    Arc<dyn Fn(&str, &SessionSearchCandidate, &SessionMetadata) -> bool + Send + Sync>;

/// Hit constructor (upstream `ScanningSessionSearchOptions.createHit`).
pub type CreateHitFn<H> = Arc<dyn Fn(&SessionMetadata, &SessionSearchCandidate) -> H + Send + Sync>;

/// Async readable source (upstream `ScanningReadableSource`, the function
/// arm of `readablesFor`). Receives the normalized query text and the search
/// options; upstream `sourceOptions` folds into this closure. The future is
/// not polled until the search stream is pulled, so discovery stays lazy
/// like the upstream async generator.
pub type ScanningReadableSourceFn =
    Arc<dyn Fn(&str, &SessionSearchOptions) -> ScanningReadableFuture + Send + Sync>;

/// Resolved future of one source pull (upstream awaiting the generator).
pub type ScanningReadableFuture = BoxFuture<
    'static,
    Result<BoxStream<'static, Result<Arc<dyn ScanningReadable>, SearchError>>, SearchError>,
>;

/// Search source (upstream `readonly ScanningReadable[] |
/// ScanningReadableSource` union).
pub enum ScanningReadableSource {
    /// Already-opened readables (upstream array arm).
    Readables(Vec<Arc<dyn ScanningReadable>>),
    /// Lazily produced readables (upstream async-generator arm).
    SourceFn(ScanningReadableSourceFn),
}

impl ScanningReadableSource {
    pub fn readables(readables: Vec<Arc<dyn ScanningReadable>>) -> Self {
        Self::Readables(readables)
    }

    pub fn source_fn(source: ScanningReadableSourceFn) -> Self {
        Self::SourceFn(source)
    }
}

/// Per-readable scanner options (upstream `ScanningReadableOptions`).
#[derive(Clone, Default)]
pub struct ScanningReadableOptions {
    pub project_text: Option<ProjectTextFn>,
    pub page_size: Option<usize>,
}

/// Scanning search options (upstream `ScanningSessionSearchOptions`, which
/// extends `ScanningReadableOptions`).
pub struct ScanningSessionSearchOptions<H = ScanningSessionSearchHit> {
    pub project_text: Option<ProjectTextFn>,
    pub page_size: Option<usize>,
    /// Upstream `match`.
    pub matcher: Option<MatchFn>,
    pub create_hit: Option<CreateHitFn<H>>,
}

impl<H> Default for ScanningSessionSearchOptions<H> {
    fn default() -> Self {
        Self {
            project_text: None,
            page_size: None,
            matcher: None,
            create_hit: None,
        }
    }
}

/// Pre-match scanner input (upstream `SessionSearchCandidate`).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSearchCandidate {
    pub entry_id: String,
    pub seq: u64,
    /// Canonical entry type (upstream `type`).
    pub entry_type: String,
    pub timestamp: u64,
    pub text: String,
    /// Optional projected fields; the default projector holds `{ label }`
    /// when the entry has a label.
    pub fields: Option<serde_json::Value>,
}

/// Scanning hit (upstream `ScanningSessionSearchHit extends
/// SessionSearchHit`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanningSessionSearchHit {
    pub session_id: String,
    pub entry_id: String,
    pub timestamp: u64,
    pub snippet: String,
}

impl From<ScanningSessionSearchHit> for super::SessionSearchHit {
    fn from(hit: ScanningSessionSearchHit) -> Self {
        Self {
            session_id: hit.session_id,
            entry_id: hit.entry_id,
        }
    }
}

/// Upstream `defaultSearchText`: the serialized entry plus its label when
/// one is set.
fn write_default_search_text(buf: &mut Vec<u8>, entry: &Entry, label: Option<&str>) {
    buf.clear();
    if serde_json::to_writer(&mut *buf, entry).is_err() {
        buf.clear();
    }
    if let Some(label) = label {
        buf.push(b' ');
        buf.extend_from_slice(label.as_bytes());
    }
}

fn default_search_text(_metadata: &SessionMetadata, entry: &Entry, label: Option<&str>) -> String {
    let mut buf = Vec::with_capacity(256);
    write_default_search_text(&mut buf, entry, label);
    // `serde_json::to_writer` and `&str` always produce valid UTF-8.
    String::from_utf8(buf).unwrap_or_default()
}

/// Every static JSON key, discriminant, and literal emitted by `Entry`
/// serialization on fast-pathed variants (lowercased). If a query is not a
/// substring of this set and has no JSON syntax characters, it can only match
/// inside a string field or label.
const SCHEMA_TOKENS: &str = "id seq parentid timestamp type null true false \
    message terminate model_change provider modelid thinking_level_change \
    thinkinglevel active_tools_change activetoolnames \
    role user assistant toolresult content api model responsemodel responseid \
    diagnostics usage input output cacheread cachewrite totaltokens cost total \
    stopreason pending stop length tooluse error aborted deferred errormessage \
    rawstopreason endturn toolcallid toolname details addedtoolnames iserror \
    text textsignature thinking thinkingsignature redacted image data mimetype \
    toolcall name arguments thoughtsignature namespace";

fn query_can_fast_scan_strings(needle: &str) -> bool {
    if !needle.is_ascii() {
        return false;
    }
    let bytes = needle.as_bytes();
    if bytes.iter().any(|&b| {
        matches!(
            b,
            b'"' | b'\\' | b'{' | b'}' | b'[' | b']' | b':' | b','
        )
    }) {
        return false;
    }
    if !bytes.iter().any(u8::is_ascii_alphabetic) {
        return false;
    }
    !SCHEMA_TOKENS.contains(needle)
}

/// Checks whether an ASCII string field without JSON-escaped control bytes
/// contains the already-lowercased ASCII `needle`. Returns `None` if the field
/// has control chars or non-ASCII bytes and must fall back to full JSON.
fn check_ascii_field(s: &str, needle: &str, scratch: &mut Vec<u8>) -> Option<bool> {
    let bytes = s.as_bytes();
    if bytes.iter().any(|b| !(0x20..0x80).contains(b)) {
        return None;
    }
    if bytes.len() < needle.len() {
        return Some(false);
    }
    scratch.clear();
    scratch.extend_from_slice(bytes);
    scratch.make_ascii_lowercase();
    // SAFETY: `bytes` was verified pure ASCII, and ASCII lowercasing preserves UTF-8.
    let lower = std::str::from_utf8(scratch).unwrap_or("");
    Some(lower.contains(needle))
}

fn check_ascii_opt(opt: Option<&str>, needle: &str, scratch: &mut Vec<u8>) -> Option<bool> {
    match opt {
        Some(s) => check_ascii_field(s, needle, scratch),
        None => Some(false),
    }
}

fn check_content_blocks(blocks: &[Content], needle: &str, scratch: &mut Vec<u8>) -> Option<bool> {
    for block in blocks {
        match block {
            Content::Text {
                text,
                text_signature,
            } => {
                if check_ascii_field(text, needle, scratch)?
                    || check_ascii_opt(text_signature.as_deref(), needle, scratch)?
                {
                    return Some(true);
                }
            }
            Content::Thinking {
                thinking,
                thinking_signature,
                ..
            } => {
                if check_ascii_field(thinking, needle, scratch)?
                    || check_ascii_opt(thinking_signature.as_deref(), needle, scratch)?
                {
                    return Some(true);
                }
            }
            Content::Image { data, mime_type } => {
                if check_ascii_field(data, needle, scratch)?
                    || check_ascii_field(mime_type, needle, scratch)?
                {
                    return Some(true);
                }
            }
            Content::ToolCall { .. } => return None,
        }
    }
    Some(false)
}

/// Attempts to decide whether `default_search_text(entry, label)` matches an
/// ASCII `needle` without serializing `entry` to JSON. Returns `None` when the
/// entry uses a complex variant or contains bytes requiring JSON escaping /
/// Unicode case-folding, in which case the caller falls back to full JSON.
fn try_fast_match_entry(
    entry: &Entry,
    label: Option<&str>,
    needle: &str,
    scratch: &mut Vec<u8>,
) -> Option<bool> {
    if let Some(label) = label {
        if !label.is_ascii() {
            return None;
        }
        if label.len() >= needle.len() {
            scratch.clear();
            scratch.extend_from_slice(label.as_bytes());
            scratch.make_ascii_lowercase();
            if std::str::from_utf8(scratch).is_ok_and(|lower| lower.contains(needle)) {
                return Some(true);
            }
        }
    }
    if check_ascii_field(&entry.id, needle, scratch)?
        || check_ascii_opt(entry.parent_id.as_deref(), needle, scratch)?
    {
        return Some(true);
    }
    match &entry.payload {
        EntryPayload::Message {
            message: AgentMessage::Message(msg),
            ..
        } => match msg {
            Message::User { content, .. } => match content {
                UserContent::Text(text) => check_ascii_field(text, needle, scratch),
                UserContent::Blocks(blocks) => check_content_blocks(blocks, needle, scratch),
            },
            Message::Assistant(assistant) => {
                if !assistant.diagnostics.is_empty() || assistant.deferred.is_some() {
                    return None;
                }
                if check_ascii_field(&assistant.api, needle, scratch)?
                    || check_ascii_field(&assistant.provider, needle, scratch)?
                    || check_ascii_field(&assistant.model, needle, scratch)?
                    || check_ascii_opt(assistant.response_model.as_deref(), needle, scratch)?
                    || check_ascii_opt(assistant.response_id.as_deref(), needle, scratch)?
                    || check_ascii_opt(assistant.error_message.as_deref(), needle, scratch)?
                    || check_ascii_opt(assistant.raw_stop_reason.as_deref(), needle, scratch)?
                {
                    return Some(true);
                }
                check_content_blocks(&assistant.content, needle, scratch)
            }
            Message::ToolResult(result) => {
                if result.details.is_some() {
                    return None;
                }
                if check_ascii_field(&result.tool_call_id, needle, scratch)?
                    || check_ascii_field(&result.tool_name, needle, scratch)?
                {
                    return Some(true);
                }
                if let Some(names) = &result.added_tool_names {
                    for name in names {
                        if check_ascii_field(name, needle, scratch)? {
                            return Some(true);
                        }
                    }
                }
                check_content_blocks(&result.content, needle, scratch)
            }
        },
        EntryPayload::ModelChange { provider, model_id } => {
            if check_ascii_field(provider, needle, scratch)?
                || check_ascii_field(model_id, needle, scratch)?
            {
                return Some(true);
            }
            Some(false)
        }
        EntryPayload::ThinkingLevelChange { thinking_level } => {
            check_ascii_field(thinking_level, needle, scratch)
        }
        EntryPayload::ActiveToolsChange { active_tool_names } => {
            for name in active_tool_names {
                if check_ascii_field(name, needle, scratch)? {
                    return Some(true);
                }
            }
            Some(false)
        }
        _ => None,
    }
}

/// Case-insensitive substring check against an already-lowercased `needle`,
/// mutating `buf` in place on the ASCII fast path so stdlib's SIMD Two-Way
/// matcher runs with zero heap allocations. Returns `(matched, buf_was_mutated)`.
fn contains_lowercase_needle_in_place(
    buf: &mut [u8],
    needle: &str,
    scratch_lower: &mut String,
) -> (bool, bool) {
    if needle.is_empty() {
        return (true, false);
    }
    if needle.is_ascii() && buf.is_ascii() {
        buf.make_ascii_lowercase();
        let matched = std::str::from_utf8(buf).is_ok_and(|lower| lower.contains(needle));
        return (matched, true);
    }
    let Ok(text) = std::str::from_utf8(buf) else {
        return (false, false);
    };
    scratch_lower.clear();
    for ch in text.chars() {
        if ch.is_ascii() {
            scratch_lower.push(ch.to_ascii_lowercase());
        } else {
            for lc in ch.to_lowercase() {
                scratch_lower.push(lc);
            }
        }
    }
    (scratch_lower.contains(needle), false)
}

fn contains_lowercase_needle(
    haystack: &str,
    needle: &str,
    scratch_bytes: &mut Vec<u8>,
    scratch_lower: &mut String,
) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.is_ascii() && haystack.is_ascii() {
        scratch_bytes.clear();
        scratch_bytes.extend_from_slice(haystack.as_bytes());
        scratch_bytes.make_ascii_lowercase();
        return std::str::from_utf8(scratch_bytes).is_ok_and(|lower| lower.contains(needle));
    }
    scratch_lower.clear();
    for ch in haystack.chars() {
        if ch.is_ascii() {
            scratch_lower.push(ch.to_ascii_lowercase());
        } else {
            for lc in ch.to_lowercase() {
                scratch_lower.push(lc);
            }
        }
    }
    scratch_lower.contains(needle)
}

/// Lazy candidate scan over one readable (upstream `scanReadableEntries`).
/// Entries are paged oldest-first through the storage cursor so memory use
/// stays bounded like the upstream async generator.
pub struct ScanReadableEntries {
    readable: Arc<dyn ScanningReadable>,
    metadata: SessionMetadata,
    project_text: Option<ProjectTextFn>,
    page_size: usize,
    after_seq: u64,
    entry_types: Option<HashSet<String>>,
    /// Upstream pushes a single-type filter into the storage query.
    single_kind: Option<String>,
    page: std::vec::IntoIter<(Entry, Option<String>)>,
    /// No more pages; the current page still drains first.
    done: bool,
}

impl ScanReadableEntries {
    fn new(
        readable: Arc<dyn ScanningReadable>,
        metadata: SessionMetadata,
        project_text: Option<ProjectTextFn>,
        page_size: Option<usize>,
        entry_types: Option<Vec<String>>,
    ) -> Self {
        let entry_types = entry_types.map(|types| types.into_iter().collect::<HashSet<_>>());
        let single_kind = match &entry_types {
            Some(types) if types.len() == 1 => types.iter().next().cloned(),
            _ => None,
        };
        Self {
            readable,
            metadata,
            project_text,
            page_size: page_size.unwrap_or(DEFAULT_PAGE_SIZE),
            after_seq: 0,
            entry_types,
            single_kind,
            page: Vec::new().into_iter(),
            done: false,
        }
    }

    fn next_raw(&mut self) -> Option<Result<(Entry, Option<String>), SearchError>> {
        loop {
            if let Some(item) = self.page.next() {
                return Some(Ok(item));
            }
            if self.done {
                return None;
            }
            let query = EntryQuery {
                order: Some(EntryOrder::OldestFirst),
                limit: Some(self.page_size),
                after_seq: Some(self.after_seq),
                kind: self.single_kind.clone(),
                ..EntryQuery::default()
            };
            match self.readable.find_entries(&query) {
                Err(error) => {
                    self.done = true;
                    return Some(Err(SearchError::Storage(error.to_string())));
                }
                Ok(mut entries) => {
                    if entries.is_empty() {
                        self.done = true;
                        return None;
                    }
                    self.after_seq = entries
                        .last()
                        .map(|entry| entry.seq)
                        .unwrap_or(self.after_seq);
                    if entries.len() < self.page_size {
                        self.done = true;
                    }
                    if let Some(types) = &self.entry_types
                        && self.single_kind.is_none()
                    {
                        entries.retain(|entry| types.contains(entry.kind()));
                    }
                    if entries.is_empty() {
                        continue;
                    }
                    let id_refs: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
                    let labels = match self.readable.get_labels(&id_refs) {
                        Ok(labels) => labels,
                        Err(error) => {
                            self.done = true;
                            return Some(Err(SearchError::Storage(error.to_string())));
                        }
                    };
                    let paired: Vec<(Entry, Option<String>)> =
                        entries.into_iter().zip(labels).collect();
                    self.page = paired.into_iter();
                }
            }
        }
    }
}

impl Iterator for ScanReadableEntries {
    type Item = Result<SessionSearchCandidate, SearchError>;

    fn next(&mut self) -> Option<Self::Item> {
        let (entry, label) = match self.next_raw()? {
            Ok(pair) => pair,
            Err(error) => return Some(Err(error)),
        };
        let entry_kind = entry.kind().to_owned();
        let text = match &self.project_text {
            Some(project) => project(&self.metadata, &entry, label.as_deref()),
            None => default_search_text(&self.metadata, &entry, label.as_deref()),
        };
        Some(Ok(SessionSearchCandidate {
            entry_id: entry.id,
            seq: entry.seq,
            entry_type: entry_kind,
            timestamp: entry.timestamp,
            text,
            fields: label.map(|label| serde_json::json!({ "label": label })),
        }))
    }
}

/// Scan one readable into candidates (upstream `scanningEntries`). The
/// metadata is fetched eagerly here (upstream awaits it on the first pull).
pub fn scanning_entries(
    readable: Arc<dyn ScanningReadable>,
    options: ScanningReadableOptions,
) -> Result<ScanReadableEntries, SearchError> {
    let metadata = readable
        .get_metadata()
        .map_err(|error| SearchError::Storage(error.to_string()))?;
    Ok(ScanReadableEntries::new(
        readable,
        metadata,
        options.project_text,
        options.page_size,
        None,
    ))
}

/// Shared scanning search (upstream `createScanningSessionSearch`).
pub struct ScanningSessionSearch<H = ScanningSessionSearchHit> {
    source: ScanningReadableSource,
    project_text: Option<ProjectTextFn>,
    page_size: Option<usize>,
    matcher: Option<MatchFn>,
    create_hit: Option<CreateHitFn<H>>,
}

impl<H> ScanningSessionSearch<H> {
    pub fn new(source: ScanningReadableSource) -> Self {
        Self::with_options(source, ScanningSessionSearchOptions::default())
    }

    pub fn with_options(
        source: ScanningReadableSource,
        options: ScanningSessionSearchOptions<H>,
    ) -> Self {
        Self {
            source,
            project_text: options.project_text,
            page_size: options.page_size,
            matcher: options.matcher,
            create_hit: options.create_hit,
        }
    }
}

impl<H> ScanningSessionSearch<H>
where
    H: Send + From<ScanningSessionSearchHit> + 'static,
{
    /// Search committed entries (upstream the `search` async generator).
    pub fn search<'a>(
        &'a self,
        text: &'a str,
        search_options: SessionSearchOptions,
    ) -> BoxStream<'a, Result<H, SearchError>> {
        let normalized_text = text.trim().to_lowercase();
        if normalized_text.is_empty()
            || search_options.limit == Some(0)
            || search_options
                .entry_types
                .as_ref()
                .is_some_and(Vec::is_empty)
        {
            return futures::stream::empty().boxed();
        }
        let readables = match &self.source {
            ScanningReadableSource::Readables(list) => Readables::List(list.clone().into_iter()),
            ScanningReadableSource::SourceFn(source) => {
                Readables::Pending(source(&normalized_text, &search_options))
            }
        };
        let project_text = self.project_text.clone();
        // Upstream casts the default hit to THit; the port goes through From.
        let create_hit = self.create_hit.clone().unwrap_or_else(|| {
            Arc::new(
                |metadata: &SessionMetadata, candidate: &SessionSearchCandidate| {
                    ScanningSessionSearchHit {
                        session_id: metadata.id.clone(),
                        entry_id: candidate.entry_id.clone(),
                        timestamp: candidate.timestamp,
                        snippet: candidate.text.clone(),
                    }
                    .into()
                },
            )
        });
        let can_fast_scan_strings = query_can_fast_scan_strings(&normalized_text);
        ScanningSearchStream {
            normalized_text,
            can_fast_scan_strings,
            entry_types: search_options
                .entry_types
                .map(|types| types.into_iter().collect()),
            limit: search_options.limit,
            hits: 0,
            seen: HashSet::new(),
            signal: search_options.signal,
            project_text,
            page_size: self.page_size,
            matcher: self.matcher.clone(),
            create_hit,
            readables,
            current: None,
            finished: false,
            scratch_json: Vec::new(),
            scratch_lower: String::new(),
        }
        .boxed()
    }
}

impl<H> super::SessionSearch<H> for ScanningSessionSearch<H>
where
    H: Send + From<ScanningSessionSearchHit> + 'static,
{
    fn search<'a>(
        &'a self,
        text: &'a str,
        options: SessionSearchOptions,
    ) -> BoxStream<'a, Result<H, SearchError>> {
        ScanningSessionSearch::search(self, text, options)
    }
}

enum Readables {
    List(std::vec::IntoIter<Arc<dyn ScanningReadable>>),
    /// Source future not yet resolved (upstream generator body runs lazily
    /// on the first pull).
    Pending(ScanningReadableFuture),
    Dynamic(BoxStream<'static, Result<Arc<dyn ScanningReadable>, SearchError>>),
}

enum NextReadable {
    Item(Result<Arc<dyn ScanningReadable>, SearchError>),
    Exhausted,
}

struct CurrentReadable {
    metadata: SessionMetadata,
    scan: ScanReadableEntries,
}

struct ScanningSearchStream<H> {
    normalized_text: String,
    can_fast_scan_strings: bool,
    entry_types: Option<HashSet<String>>,
    limit: Option<usize>,
    hits: usize,
    seen: HashSet<String>,
    signal: Option<AbortSignal>,
    project_text: Option<ProjectTextFn>,
    page_size: Option<usize>,
    matcher: Option<MatchFn>,
    create_hit: CreateHitFn<H>,
    readables: Readables,
    current: Option<CurrentReadable>,
    finished: bool,
    scratch_json: Vec<u8>,
    scratch_lower: String,
}

impl<H> ScanningSearchStream<H> {
    fn start_readable(
        &mut self,
        readable: Arc<dyn ScanningReadable>,
    ) -> Result<CurrentReadable, SearchError> {
        let metadata = readable
            .get_metadata()
            .map_err(|error| SearchError::Storage(error.to_string()))?;
        if !self.seen.insert(metadata.id.clone()) {
            return Err(SearchError::DuplicateSessionId(metadata.id.clone()));
        }
        let scan = ScanReadableEntries::new(
            readable,
            metadata.clone(),
            self.project_text.clone(),
            self.page_size,
            self.entry_types
                .clone()
                .map(|types| types.into_iter().collect()),
        );
        Ok(CurrentReadable { metadata, scan })
    }
}

impl<H: Send> Stream for ScanningSearchStream<H> {
    type Item = Result<H, SearchError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        loop {
            if this.finished {
                return Poll::Ready(None);
            }
            // Current readable: pull the next candidate. Abort checks run
            // after an item arrives, matching the upstream for-await bodies.
            if let Some(current) = &mut this.current {
                if this.matcher.is_none() && this.project_text.is_none() {
                    match current.scan.next_raw() {
                        Some(Ok((entry, label))) => {
                            if this.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                                this.finished = true;
                                return Poll::Ready(Some(Err(SearchError::Aborted)));
                            }
                            if let Some(types) = &this.entry_types
                                && !types.contains(entry.kind())
                            {
                                continue;
                            }
                            let text = if this.can_fast_scan_strings
                                && let Some(matched) = try_fast_match_entry(
                                    &entry,
                                    label.as_deref(),
                                    &this.normalized_text,
                                    &mut this.scratch_json,
                                ) {
                                if !matched {
                                    continue;
                                }
                                default_search_text(&current.metadata, &entry, label.as_deref())
                            } else {
                                write_default_search_text(
                                    &mut this.scratch_json,
                                    &entry,
                                    label.as_deref(),
                                );
                                let (matched, mutated) = contains_lowercase_needle_in_place(
                                    &mut this.scratch_json,
                                    &this.normalized_text,
                                    &mut this.scratch_lower,
                                );
                                if !matched {
                                    continue;
                                }
                                if mutated {
                                    default_search_text(&current.metadata, &entry, label.as_deref())
                                } else {
                                    std::str::from_utf8(&this.scratch_json)
                                        .unwrap_or_default()
                                        .to_owned()
                                }
                            };
                            let candidate = SessionSearchCandidate {
                                entry_type: entry.kind().to_owned(),
                                entry_id: entry.id,
                                seq: entry.seq,
                                timestamp: entry.timestamp,
                                text,
                                fields: label.map(|label| serde_json::json!({ "label": label })),
                            };
                            let hit = (this.create_hit)(&current.metadata, &candidate);
                            this.hits += 1;
                            if this.limit.is_some_and(|limit| this.hits >= limit) {
                                this.finished = true;
                            }
                            return Poll::Ready(Some(Ok(hit)));
                        }
                        Some(Err(error)) => {
                            this.finished = true;
                            return Poll::Ready(Some(Err(error)));
                        }
                        None => this.current = None,
                    }
                } else {
                    match current.scan.next() {
                        Some(Ok(candidate)) => {
                            if this.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                                this.finished = true;
                                return Poll::Ready(Some(Err(SearchError::Aborted)));
                            }
                            if let Some(types) = &this.entry_types
                                && !types.contains(candidate.entry_type.as_str())
                            {
                                continue;
                            }
                            let matched = match &this.matcher {
                                Some(matcher) => {
                                    matcher(&this.normalized_text, &candidate, &current.metadata)
                                }
                                None => contains_lowercase_needle(
                                    &candidate.text,
                                    &this.normalized_text,
                                    &mut this.scratch_json,
                                    &mut this.scratch_lower,
                                ),
                            };
                            if !matched {
                                continue;
                            }
                            let hit = (this.create_hit)(&current.metadata, &candidate);
                            this.hits += 1;
                            if this.limit.is_some_and(|limit| this.hits >= limit) {
                                this.finished = true;
                            }
                            return Poll::Ready(Some(Ok(hit)));
                        }
                        Some(Err(error)) => {
                            this.finished = true;
                            return Poll::Ready(Some(Err(error)));
                        }
                        None => this.current = None,
                    }
                }
            }
            let next = match &mut this.readables {
                Readables::List(list) => match list.next() {
                    Some(readable) => NextReadable::Item(Ok(readable)),
                    None => NextReadable::Exhausted,
                },
                Readables::Pending(future) => match future.poll_unpin(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => NextReadable::Item(Err(error)),
                    Poll::Ready(Ok(stream)) => {
                        this.readables = Readables::Dynamic(stream);
                        continue;
                    }
                },
                Readables::Dynamic(stream) => match stream.poll_next_unpin(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(None) => NextReadable::Exhausted,
                    Poll::Ready(Some(item)) => NextReadable::Item(item),
                },
            };
            match next {
                NextReadable::Exhausted => {
                    this.finished = true;
                    return Poll::Ready(None);
                }
                NextReadable::Item(Err(error)) => {
                    this.finished = true;
                    return Poll::Ready(Some(Err(error)));
                }
                NextReadable::Item(Ok(readable)) => {
                    // Upstream `throwIfAborted` after each readable arrives.
                    if this.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                        this.finished = true;
                        return Poll::Ready(Some(Err(SearchError::Aborted)));
                    }
                    match this.start_readable(readable) {
                        Ok(current) => this.current = Some(current),
                        Err(error) => {
                            this.finished = true;
                            return Poll::Ready(Some(Err(error)));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod r14_24_tests {
    use super::*;
    use crate::harness::session::memory::{InMemorySessionStorage, Session};
    use crate::types::AgentMessage;
    use futures::StreamExt;
    use pillar_ai::types::{Content, Message, UserContent};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingReadable {
        inner: Session,
        get_label_calls: AtomicUsize,
        get_labels_calls: AtomicUsize,
    }

    impl ScanningReadable for CountingReadable {
        fn get_metadata(&self) -> Result<SessionMetadata, SessionError> {
            self.inner.get_metadata()
        }

        fn find_entries(&self, query: &EntryQuery) -> Result<Vec<Entry>, SessionError> {
            self.inner.find_entries(query)
        }

        fn get_label(&self, id: &str) -> Result<Option<String>, SessionError> {
            self.get_label_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.get_label(id)
        }

        fn get_labels(&self, ids: &[&str]) -> Result<Vec<Option<String>>, SessionError> {
            self.get_labels_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.get_labels(ids)
        }
    }

    #[tokio::test]
    async fn batches_labels_per_page_and_matches_unicode_case_insensitively() {
        let session = Session::new(Box::new(InMemorySessionStorage::new(SessionMetadata {
            id: "batch-test".to_owned(),
            created_at: 1,
            parent_session_id: None,
        })));
        for i in 0..25 {
            let text = match i {
                5 => "MixedCase ASCII Token".to_owned(),
                12 => "Straße und İstanbul 日本語".to_owned(),
                15 => "line1\nbarValue".to_owned(),
                _ => format!("plain entry {i}"),
            };
            let id = session
                .append_message(AgentMessage::Message(Message::User {
                    content: UserContent::Blocks(vec![Content::text(text)]),
                    timestamp: i as u64,
                }))
                .unwrap();
            if i == 20 {
                session
                    .set_label(&id, Some("PinnedTag".to_owned()))
                    .unwrap();
            }
        }
        let spy = Arc::new(CountingReadable {
            inner: session,
            get_label_calls: AtomicUsize::new(0),
            get_labels_calls: AtomicUsize::new(0),
        });
        let search: ScanningSessionSearch<ScanningSessionSearchHit> =
            ScanningSessionSearch::with_options(
                ScanningReadableSource::readables(vec![spy.clone()]),
                ScanningSessionSearchOptions {
                    page_size: Some(10),
                    ..Default::default()
                },
            );

        let hits: Vec<_> = search
            .search("pinnedtag", SessionSearchOptions::default())
            .collect()
            .await;
        assert_eq!(hits.len(), 1);
        assert_eq!(spy.get_label_calls.load(Ordering::Relaxed), 0);
        // 25 entries with page_size 10 => 3 pages => 3 batched get_labels calls.
        assert_eq!(spy.get_labels_calls.load(Ordering::Relaxed), 3);

        let hits_ascii: Vec<_> = search
            .search("mixedcase ascii", SessionSearchOptions::default())
            .collect()
            .await;
        assert_eq!(hits_ascii.len(), 1);

        let hits_unicode: Vec<_> = search
            .search("straße", SessionSearchOptions::default())
            .collect()
            .await;
        assert_eq!(hits_unicode.len(), 1);

        let hits_turkish: Vec<_> = search
            .search("i\u{307}stanbul", SessionSearchOptions::default())
            .collect()
            .await;
        assert_eq!(hits_turkish.len(), 1);

        // Escaped control byte (`\n` -> `\\n`) must fall back to JSON so `"nbarvalue"` still matches.
        let hits_escaped: Vec<_> = search
            .search("nbarvalue", SessionSearchOptions::default())
            .collect()
            .await;
        assert_eq!(hits_escaped.len(), 1);

        // Static JSON schema key queries must still match every entry.
        let hits_key: Vec<_> = search
            .search("role", SessionSearchOptions::default())
            .collect()
            .await;
        assert_eq!(hits_key.len(), 25);
    }
}

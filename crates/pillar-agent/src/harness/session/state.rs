//! Port of packages/agent/src/harness/session/state.ts (pi v0.84.3).
//!
//! `SessionState` is the shared mutation core: consecutive-sequence
//! validation, id uniqueness, lane leaf tracking, open-operation tracking,
//! stats accumulation, and the durable log.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::iter::Rev;
use std::slice::Iter;

use super::types::{
    BranchBounds, Entry, EntryOrder, EntryQuery, ForkOptions, ForkPosition, LanePointer,
    LaneRecord, LogItem, OperationOutcome, RecordPayload, RecordQuery, SessionError,
    SessionErrorCode, SessionStats,
};

/// One pending change applied through [`SessionState::apply_mutation`]
/// (upstream `SessionMutation`).
#[derive(Debug, Clone)]
pub enum SessionMutation {
    Entry {
        lane: Option<String>,
        entry: Entry,
    },
    Record {
        record: LaneRecord,
    },
    Lane {
        seq: u64,
        lane: String,
        leaf_id: Option<String>,
    },
    Name {
        seq: u64,
        name: Option<String>,
    },
    Label {
        seq: u64,
        target_id: String,
        label: Option<String>,
    },
}

fn invalid(message: &str) -> SessionError {
    SessionError::new(
        SessionErrorCode::InvalidEntry,
        format!("Invalid session mutation: {message}"),
    )
}

fn assert_valid_limit(limit: Option<usize>) -> Result<(), SessionError> {
    if let Some(limit) = limit
        && limit == 0
    {
        return Err(SessionError::new(
            SessionErrorCode::InvalidQuery,
            "limit must be a positive integer",
        ));
    }
    Ok(())
}

fn assert_valid_cursor(_after_seq: Option<u64>) -> Result<(), SessionError> {
    // u64 cannot be negative; upstream rejects negative cursors, which the
    // port's u64 type makes unrepresentable.
    Ok(())
}

enum OrderedIter<'a, T> {
    Forward(Iter<'a, T>),
    Reverse(Rev<Iter<'a, T>>),
}

impl<'a, T> Iterator for OrderedIter<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Forward(iter) => iter.next(),
            Self::Reverse(iter) => iter.next(),
        }
    }
}

fn ordered<'a, T>(items: &'a [T], order: Option<EntryOrder>) -> OrderedIter<'a, T> {
    if order == Some(EntryOrder::OldestFirst) {
        OrderedIter::Forward(items.iter())
    } else {
        OrderedIter::Reverse(items.iter().rev())
    }
}

#[derive(Debug)]
enum StoredLogItem {
    Entry {
        seq: u64,
        entry_index: usize,
    },
    Record {
        seq: u64,
        record_index: usize,
    },
    Lane {
        seq: u64,
        lane: String,
        leaf_id: Option<String>,
    },
    Name {
        seq: u64,
        name: Option<String>,
    },
    Label {
        seq: u64,
        target_id: String,
        label: Option<String>,
    },
}

impl StoredLogItem {
    fn seq(&self) -> u64 {
        match self {
            Self::Entry { seq, .. }
            | Self::Record { seq, .. }
            | Self::Lane { seq, .. }
            | Self::Name { seq, .. }
            | Self::Label { seq, .. } => *seq,
        }
    }
}

/// Shared session mutation core (upstream `SessionState`).
#[derive(Debug, Default)]
pub struct SessionState {
    sequence: u64,
    record_ids: HashSet<String>,
    entries: Vec<Entry>,
    entries_by_id: HashMap<String, usize>,
    records: Vec<LaneRecord>,
    /// lane -> open operation record ids, insertion ordered via `records`.
    open_operations_by_lane: BTreeMap<String, Vec<String>>,
    open_operations_by_id: HashMap<String, usize>,
    /// lane name -> leaf entry id; `main` always exists.
    lanes: BTreeMap<String, Option<String>>,
    log: Vec<StoredLogItem>,
    stats: SessionStats,
    name: Option<String>,
    labels: BTreeMap<String, String>,
}

impl SessionState {
    pub fn new() -> Self {
        let mut lanes = BTreeMap::new();
        lanes.insert("main".to_owned(), None);
        Self {
            lanes,
            ..Default::default()
        }
    }

    pub fn next_sequence(&self) -> u64 {
        self.sequence + 1
    }

    pub fn get_lanes(&self) -> Vec<LanePointer> {
        self.lanes
            .iter()
            .map(|(lane, leaf_id)| LanePointer {
                lane: lane.clone(),
                leaf_id: leaf_id.clone(),
            })
            .collect()
    }

    pub fn require_lane(&self, lane: &str) -> Result<Option<String>, SessionError> {
        self.lanes.get(lane).cloned().ok_or_else(|| {
            SessionError::new(
                SessionErrorCode::InvalidLane,
                format!("Lane not found: {lane}"),
            )
        })
    }

    pub fn validate_new_lane(&self, lane: &str) -> Result<(), SessionError> {
        if self.lanes.contains_key(lane) {
            return Err(SessionError::new(
                SessionErrorCode::AlreadyExists,
                format!("Lane already exists: {lane}"),
            ));
        }
        Ok(())
    }

    pub fn validate_target(&self, target_id: Option<&str>) -> Result<(), SessionError> {
        if let Some(target_id) = target_id
            && !self.entries_by_id.contains_key(target_id)
        {
            return Err(SessionError::new(
                SessionErrorCode::NotFound,
                format!("Entry not found: {target_id}"),
            ));
        }
        Ok(())
    }

    fn is_used_id(&self, id: &str) -> bool {
        self.entries_by_id.contains_key(id) || self.record_ids.contains(id)
    }

    pub fn validate_unused_id(&self, id: &str) -> Result<(), SessionError> {
        if self.is_used_id(id) {
            return Err(SessionError::new(
                SessionErrorCode::AlreadyExists,
                format!("Session id already exists: {id}"),
            ));
        }
        Ok(())
    }

    /// Apply one mutation. `seq` must equal `next_sequence` (upstream
    /// consecutive-sequence invariant).
    pub fn apply_mutation(&mut self, mutation: SessionMutation) -> Result<(), SessionError> {
        let seq = match &mutation {
            SessionMutation::Entry { entry, .. } => entry.seq,
            SessionMutation::Record { record } => record.seq,
            SessionMutation::Lane { seq, .. }
            | SessionMutation::Name { seq, .. }
            | SessionMutation::Label { seq, .. } => *seq,
        };
        if seq != self.sequence + 1 {
            return Err(invalid(&format!("has non-consecutive seq {seq}")));
        }

        match mutation {
            SessionMutation::Entry { lane, entry } => {
                if self.is_used_id(&entry.id) {
                    return Err(invalid(&format!("contains duplicate id {}", entry.id)));
                }
                if let Some(lane) = &lane {
                    let leaf_id = self.lanes.get(lane);
                    let Some(leaf_id) = leaf_id else {
                        return Err(invalid(&format!("references missing lane {lane}")));
                    };
                    if entry.parent_id != *leaf_id {
                        return Err(invalid("does not chain to the lane leaf"));
                    }
                }
                if let Some(parent_id) = &entry.parent_id
                    && !self.entries_by_id.contains_key(parent_id)
                {
                    return Err(invalid(&format!("references missing parent {parent_id}")));
                }
                self.sequence = seq;
                if matches!(entry.payload, super::types::EntryPayload::Message { .. }) {
                    self.stats.message_count += 1;
                }
                let entry_index = self.entries.len();
                if let Some(lane) = lane {
                    if let Some(slot) = self.lanes.get_mut(&lane) {
                        *slot = Some(entry.id.clone());
                    } else {
                        self.lanes.insert(lane, Some(entry.id.clone()));
                    }
                }
                self.entries_by_id.insert(entry.id.clone(), entry_index);
                self.entries.push(entry);
                self.log.push(StoredLogItem::Entry { seq, entry_index });
            }
            SessionMutation::Record { record } => {
                if !self.lanes.contains_key(&record.lane) {
                    return Err(invalid(&format!("references missing lane {}", record.lane)));
                }
                if self.is_used_id(&record.id) {
                    return Err(invalid(&format!("contains duplicate id {}", record.id)));
                }
                self.sequence = seq;
                let record_index = self.records.len();
                self.record_ids.insert(record.id.clone());
                match &record.payload {
                    RecordPayload::OperationStarted { .. } => {
                        if let Some(open_ids) = self.open_operations_by_lane.get_mut(&record.lane) {
                            open_ids.push(record.id.clone());
                        } else {
                            self.open_operations_by_lane
                                .insert(record.lane.clone(), vec![record.id.clone()]);
                        }
                        self.open_operations_by_id
                            .insert(record.id.clone(), record_index);
                    }
                    RecordPayload::OperationFinished { run_id, .. } => {
                        if let Some(open_ids) = self.open_operations_by_lane.get_mut(&record.lane) {
                            open_ids.retain(|id| id != run_id);
                        }
                        self.open_operations_by_id.remove(run_id);
                    }
                    _ => {}
                }
                if let RecordPayload::UsageRecord { usage, .. } = &record.payload {
                    self.stats.cached_tokens += usage.cache_read as f64;
                    self.stats.uncached_tokens += (usage.input + usage.cache_write) as f64;
                    self.stats.total_tokens += usage.total_tokens as f64;
                    self.stats.cost_total += usage.cost.total;
                }
                self.records.push(record);
                self.log.push(StoredLogItem::Record { seq, record_index });
            }
            SessionMutation::Lane { seq, lane, leaf_id } => {
                if let Some(leaf_id) = &leaf_id
                    && !self.entries_by_id.contains_key(leaf_id)
                {
                    return Err(invalid(&format!(
                        "references missing lane target {leaf_id}"
                    )));
                }
                self.sequence = seq;
                self.lanes.insert(lane.clone(), leaf_id.clone());
                self.log.push(StoredLogItem::Lane { seq, lane, leaf_id });
            }
            SessionMutation::Name { seq, name } => {
                self.sequence = seq;
                self.name = name.clone();
                self.log.push(StoredLogItem::Name { seq, name });
            }
            SessionMutation::Label {
                seq,
                target_id,
                label,
            } => {
                if !self.entries_by_id.contains_key(&target_id) {
                    return Err(invalid(&format!(
                        "references missing label target {target_id}"
                    )));
                }
                self.sequence = seq;
                match &label {
                    Some(label) => {
                        self.labels.insert(target_id.clone(), label.clone());
                    }
                    None => {
                        self.labels.remove(&target_id);
                    }
                }
                self.log.push(StoredLogItem::Label {
                    seq,
                    target_id,
                    label,
                });
            }
        }
        Ok(())
    }

    pub fn get_entry(&self, id: &str) -> Option<&Entry> {
        self.entries_by_id
            .get(id)
            .map(|&index| &self.entries[index])
    }

    pub fn find_entries(&self, query: &EntryQuery) -> Result<Vec<Entry>, SessionError> {
        assert_valid_limit(query.limit)?;
        assert_valid_cursor(query.after_seq)?;
        let mut results = Vec::new();
        for entry in ordered(&self.entries, query.order) {
            if !self.matches_entry_query(entry, query) {
                continue;
            }
            results.push(entry.clone());
            if results.len() == query.limit.unwrap_or(usize::MAX) {
                break;
            }
        }
        Ok(results)
    }

    pub fn find_entries_on_branch(
        &self,
        start: &str,
        query: &EntryQuery,
        bounds: &BranchBounds,
    ) -> Result<Vec<Entry>, SessionError> {
        assert_valid_limit(query.limit)?;
        assert_valid_cursor(query.after_seq)?;
        let mut results = Vec::new();
        let path = self.walk_to_root(Some(start), bounds)?;
        if query.order == Some(EntryOrder::OldestFirst) {
            for &entry in path.iter().rev() {
                let reached_bound = Some(&entry.id) == bounds.stop_at_id.as_ref()
                    || Some(entry.kind()) == bounds.stop_at_kind.as_deref();
                if self.matches_entry_query(entry, query) {
                    results.push(entry.clone());
                }
                if reached_bound || results.len() == query.limit.unwrap_or(usize::MAX) {
                    break;
                }
            }
        } else {
            for &entry in &path {
                if self.matches_entry_query(entry, query) {
                    results.push(entry.clone());
                }
                if results.len() == query.limit.unwrap_or(usize::MAX) {
                    break;
                }
            }
        }
        Ok(results)
    }

    pub fn find_records(&self, query: &RecordQuery) -> Result<Vec<LaneRecord>, SessionError> {
        assert_valid_limit(query.limit)?;
        assert_valid_cursor(query.after_seq)?;
        let mut results = Vec::new();
        for record in ordered(&self.records, query.order) {
            if !self.matches_record_query(record, query) {
                continue;
            }
            results.push(record.clone());
            if results.len() == query.limit.unwrap_or(usize::MAX) {
                break;
            }
        }
        Ok(results)
    }

    /// Most recent unfinished operation id on `lane`, without cloning the record.
    pub fn latest_open_operation_id(&self, lane: &str) -> Option<&str> {
        let open_ids = self.open_operations_by_lane.get(lane)?;
        open_ids
            .iter()
            .rev()
            .find_map(|id| self.open_operations_by_id.get(id).map(|_| id.as_str()))
    }

    /// Unfinished operation starts, newest first (upstream
    /// `findOpenOperations`).
    pub fn find_open_operations(
        &self,
        lane: &str,
        limit: Option<usize>,
    ) -> Result<Vec<LaneRecord>, SessionError> {
        assert_valid_limit(limit)?;
        let Some(open_ids) = self.open_operations_by_lane.get(lane) else {
            return Ok(Vec::new());
        };
        let iter = open_ids
            .iter()
            .rev()
            .filter_map(|id| self.open_operations_by_id.get(id))
            .map(|&index| &self.records[index]);
        Ok(match limit {
            Some(limit) => iter.take(limit).cloned().collect(),
            None => iter.cloned().collect(),
        })
    }

    pub fn get_log(
        &self,
        after_seq: Option<u64>,
        limit: Option<usize>,
    ) -> Result<Vec<LogItem>, SessionError> {
        assert_valid_limit(limit)?;
        assert_valid_cursor(after_seq)?;
        let start = match after_seq {
            Some(after_seq) => self.log.partition_point(|item| item.seq() <= after_seq),
            None => 0,
        };
        let remaining = &self.log[start..];
        let count = limit.map_or(remaining.len(), |limit| remaining.len().min(limit));
        let mut results = Vec::with_capacity(count);
        for item in &remaining[..count] {
            results.push(match item {
                StoredLogItem::Entry { seq, entry_index } => LogItem::Entry {
                    seq: *seq,
                    entry: self.entries[*entry_index].clone(),
                },
                StoredLogItem::Record { seq, record_index } => LogItem::Record {
                    seq: *seq,
                    record: self.records[*record_index].clone(),
                },
                StoredLogItem::Lane { seq, lane, leaf_id } => LogItem::Lane {
                    seq: *seq,
                    lane: lane.clone(),
                    leaf_id: leaf_id.clone(),
                },
                StoredLogItem::Name { seq, name } => LogItem::Name {
                    seq: *seq,
                    name: name.clone(),
                },
                StoredLogItem::Label {
                    seq,
                    target_id,
                    label,
                } => LogItem::Label {
                    seq: *seq,
                    target_id: target_id.clone(),
                    label: label.clone(),
                },
            });
        }
        Ok(results)
    }

    pub fn get_name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn get_label(&self, id: &str) -> Option<&str> {
        self.labels.get(id).map(String::as_str)
    }

    pub fn get_labels(&self, ids: &[&str]) -> Vec<Option<String>> {
        if self.labels.is_empty() {
            return vec![None; ids.len()];
        }
        ids.iter()
            .map(|id| self.labels.get(*id).cloned())
            .collect()
    }

    pub fn get_stats(&self) -> &SessionStats {
        &self.stats
    }

    /// Build fork mutations copying this session (upstream
    /// `createForkMutations`). Sequence numbers restart at 1.
    pub fn create_fork_mutations(
        &self,
        options: &ForkOptions,
    ) -> Result<Vec<SessionMutation>, SessionError> {
        let (copied_entries, fork_lanes): (Vec<&Entry>, Vec<LanePointer>) = match options {
            ForkOptions::Tree => (self.entries.iter().collect(), self.get_lanes()),
            ForkOptions::Branch { entry_id, position } => {
                let selected_entry_id = entry_id.clone().unwrap_or_else(|| {
                    self.require_lane("main").ok().flatten().unwrap_or_default()
                });
                let mut target_id: Option<String> = None;
                if !selected_entry_id.is_empty() {
                    let entry = self.get_entry(&selected_entry_id);
                    let Some(entry) = entry else {
                        return Err(SessionError::new(
                            SessionErrorCode::InvalidForkTarget,
                            format!("Fork target is not a message entry: {selected_entry_id}"),
                        ));
                    };
                    if entry.kind() != "message" {
                        return Err(SessionError::new(
                            SessionErrorCode::InvalidForkTarget,
                            format!("Fork target is not a message entry: {selected_entry_id}"),
                        ));
                    }
                    let default_position = if entry_id.is_none() {
                        ForkPosition::At
                    } else {
                        ForkPosition::Before
                    };
                    let position = position.unwrap_or(default_position);
                    target_id = Some(match position {
                        ForkPosition::At => entry.id.clone(),
                        ForkPosition::Before => entry.parent_id.clone().unwrap_or_default(),
                    });
                }
                let target_id = target_id.filter(|id| !id.is_empty());
                let copied = match &target_id {
                    Some(target_id) => {
                        let mut path =
                            self.walk_to_root(Some(target_id), &BranchBounds::default())?;
                        path.reverse();
                        path
                    }
                    None => Vec::new(),
                };
                (
                    copied,
                    vec![LanePointer {
                        lane: "main".to_owned(),
                        leaf_id: target_id,
                    }],
                )
            }
        };

        let mut mutations = Vec::with_capacity(
            copied_entries.len() + fork_lanes.len() + usize::from(self.name.is_some()),
        );
        let mut sequence = 1u64;
        for &source_entry in &copied_entries {
            let mut cloned = source_entry.clone();
            cloned.seq = sequence;
            sequence += 1;
            mutations.push(SessionMutation::Entry {
                lane: None,
                entry: cloned,
            });
        }
        for pointer in fork_lanes {
            mutations.push(SessionMutation::Lane {
                seq: sequence,
                lane: pointer.lane,
                leaf_id: pointer.leaf_id,
            });
            sequence += 1;
        }
        if let Some(name) = &self.name {
            mutations.push(SessionMutation::Name {
                seq: sequence,
                name: Some(name.clone()),
            });
            sequence += 1;
        }
        if !self.labels.is_empty() {
            for &entry in &copied_entries {
                if let Some(label) = self.labels.get(&entry.id) {
                    mutations.push(SessionMutation::Label {
                        seq: sequence,
                        target_id: entry.id.clone(),
                        label: Some(label.clone()),
                    });
                    sequence += 1;
                }
            }
        }
        Ok(mutations)
    }

    /// Walk from `start` toward the root (upstream `walkToRoot`). Returns
    /// entries leaf-first.
    fn walk_to_root<'a>(
        &'a self,
        start: Option<&str>,
        bounds: &BranchBounds,
    ) -> Result<Vec<&'a Entry>, SessionError> {
        let Some(start) = start else {
            return Ok(Vec::new());
        };
        let mut visited: HashSet<&'a str> = HashSet::new();
        let mut current = self.get_entry(start).ok_or_else(|| {
            SessionError::new(
                SessionErrorCode::NotFound,
                format!("Entry not found: {start}"),
            )
        })?;
        let mut path = Vec::new();
        while !current.id.is_empty() {
            if !visited.insert(current.id.as_str()) {
                return Err(SessionError::new(
                    SessionErrorCode::InvalidEntry,
                    format!("Session branch contains a cycle at {}", current.id),
                ));
            }
            let stop = Some(&current.id) == bounds.stop_at_id.as_ref()
                || Some(current.kind()) == bounds.stop_at_kind.as_deref()
                || current.parent_id.is_none();
            path.push(current);
            if stop {
                break;
            }
            let parent_id = current
                .parent_id
                .as_deref()
                .expect("non-root has parent");
            current = self.get_entry(parent_id).ok_or_else(|| {
                SessionError::new(
                    SessionErrorCode::InvalidEntry,
                    format!("Entry not found: {parent_id}"),
                )
            })?;
        }
        Ok(path)
    }

    fn matches_entry_query(&self, entry: &Entry, query: &EntryQuery) -> bool {
        if query
            .kind
            .as_deref()
            .is_some_and(|kind| entry.kind() != kind)
        {
            return false;
        }
        if query
            .custom_type
            .as_deref()
            .is_some_and(|custom_type| match &entry.payload {
                super::types::EntryPayload::Custom {
                    custom_type: ct, ..
                } => ct != custom_type,
                _ => true,
            })
        {
            return false;
        }
        if let Some(after_seq) = query.after_seq {
            // Upstream cursor semantics: oldestFirst uses seq > afterSeq,
            // newestFirst uses seq < afterSeq.
            if query.order == Some(EntryOrder::OldestFirst) {
                if entry.seq <= after_seq {
                    return false;
                }
            } else if entry.seq >= after_seq {
                return false;
            }
        }
        true
    }

    fn matches_record_query(&self, record: &LaneRecord, query: &RecordQuery) -> bool {
        if query
            .lane
            .as_deref()
            .is_some_and(|lane| record.lane != lane)
        {
            return false;
        }
        if query
            .kind
            .as_deref()
            .is_some_and(|kind| record.kind() != kind)
        {
            return false;
        }
        if let Some(run_id) = &query.run_id {
            let record_run_id = match &record.payload {
                RecordPayload::OperationStarted { .. } => Some(&record.id),
                RecordPayload::AbortRequested { run_id }
                | RecordPayload::OperationFinished { run_id, .. }
                | RecordPayload::StepAttempt { run_id, .. }
                | RecordPayload::ToolStarted { run_id, .. }
                | RecordPayload::WriteDeferred { run_id, .. } => Some(run_id),
                RecordPayload::QueueEnqueued { run_id, .. }
                | RecordPayload::QueueCancelled { run_id, .. }
                | RecordPayload::UsageRecord { run_id, .. } => run_id.as_ref(),
            };
            if record_run_id != Some(run_id) {
                return false;
            }
        }
        if let Some(operation_kind) = &query.operation_kind {
            let matches = match &record.payload {
                RecordPayload::OperationStarted { intent, .. } => {
                    intent_kind_str(intent) == operation_kind.as_str()
                }
                _ => false,
            };
            if !matches {
                return false;
            }
        }
        if let Some(after_seq) = query.after_seq
            && record.seq <= after_seq
        {
            return false;
        }
        true
    }
}

fn intent_kind_str(intent: &super::types::OperationIntent) -> &'static str {
    match intent {
        super::types::OperationIntent::Run { .. } => "run",
        super::types::OperationIntent::Compaction { .. } => "compaction",
        super::types::OperationIntent::Navigation { .. } => "navigation",
    }
}

// OperationOutcome referenced for the finished-record matching shape.
#[allow(dead_code)]
fn _outcome_witness(outcome: OperationOutcome) -> OperationOutcome {
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::session::types::{EntryPayload, OperationIntent, RecordPayload};
    use crate::types::AgentMessage;
    use pillar_ai::types::{Content, Message, UserContent};

    fn custom_entry(id: &str, seq: u64, parent_id: Option<&str>) -> Entry {
        Entry {
            id: id.to_owned(),
            seq,
            parent_id: parent_id.map(str::to_owned),
            timestamp: seq,
            payload: EntryPayload::Custom {
                custom_type: "note".to_owned(),
                data: Some(serde_json::json!({ "seq": seq })),
            },
        }
    }

    fn message_entry(id: &str, seq: u64, parent_id: Option<&str>, text: &str) -> Entry {
        Entry {
            id: id.to_owned(),
            seq,
            parent_id: parent_id.map(str::to_owned),
            timestamp: seq,
            payload: EntryPayload::Message {
                message: AgentMessage::Message(Message::User {
                    content: UserContent::Blocks(vec![Content::text(text)]),
                    timestamp: seq,
                }),
                terminate: false,
            },
        }
    }

    #[test]
    fn ids_are_unique_across_entries_and_records_and_log_cursors_match() {
        let mut state = SessionState::new();
        state
            .apply_mutation(SessionMutation::Entry {
                lane: Some("main".to_owned()),
                entry: message_entry("e1", 1, None, "hello"),
            })
            .unwrap();
        state
            .apply_mutation(SessionMutation::Record {
                record: LaneRecord {
                    id: "r1".to_owned(),
                    seq: 2,
                    lane: "main".to_owned(),
                    timestamp: 2,
                    payload: RecordPayload::OperationStarted {
                        source_leaf_id: Some("e1".to_owned()),
                        intent: OperationIntent::Run {
                            original_prompt: Vec::new(),
                            initial_messages: Vec::new(),
                            system_prompt_override: None,
                            resume_data: None,
                        },
                    },
                },
            })
            .unwrap();
        state
            .apply_mutation(SessionMutation::Label {
                seq: 3,
                target_id: "e1".to_owned(),
                label: Some("bookmark".to_owned()),
            })
            .unwrap();

        assert!(state.validate_unused_id("e1").is_err());
        assert!(state.validate_unused_id("r1").is_err());
        assert!(state.validate_unused_id("fresh").is_ok());

        // Cross-namespace duplicate ids must be rejected in both directions.
        let dup_record = state.apply_mutation(SessionMutation::Record {
            record: LaneRecord {
                id: "e1".to_owned(),
                seq: 4,
                lane: "main".to_owned(),
                timestamp: 4,
                payload: RecordPayload::AbortRequested {
                    run_id: "r1".to_owned(),
                },
            },
        });
        assert!(dup_record.is_err());
        let dup_entry = state.apply_mutation(SessionMutation::Entry {
            lane: Some("main".to_owned()),
            entry: custom_entry("r1", 4, Some("e1")),
        });
        assert!(dup_entry.is_err());

        assert_eq!(state.latest_open_operation_id("main"), Some("r1"));
        assert_eq!(state.find_open_operations("main", Some(1)).unwrap().len(), 1);

        let full_log = state.get_log(None, None).unwrap();
        assert_eq!(full_log.len(), 3);
        assert_eq!(state.get_log(Some(0), None).unwrap().len(), 3);
        let tail = state.get_log(Some(1), Some(1)).unwrap();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].seq(), 2);
        assert!(state.get_log(Some(3), None).unwrap().is_empty());
        assert!(state.get_log(Some(99), None).unwrap().is_empty());

        let fork_tree = state.create_fork_mutations(&ForkOptions::Tree).unwrap();
        assert_eq!(fork_tree.len(), 3);
        let fork_branch = state
            .create_fork_mutations(&ForkOptions::Branch {
                entry_id: Some("e1".to_owned()),
                position: Some(ForkPosition::At),
            })
            .unwrap();
        assert_eq!(fork_branch.len(), 3);
    }
}

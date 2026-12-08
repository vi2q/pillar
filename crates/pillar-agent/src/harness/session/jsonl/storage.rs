//! Port of packages/agent/src/harness/session/jsonl/storage.ts (pi v0.84.3)
//! — file-backed `SessionStorage` over a single JSONL file per session.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};

use super::super::memory::ProvisionedRecord;
use super::super::memory::SessionStorage;
use super::super::state::{SessionMutation, SessionState};
use super::super::types::ProvisionedEntry;
use super::super::types::{
    BranchBounds, Entry, EntryQuery, LanePointer, LaneRecord, LogItem, LogOptions, RecordQuery,
    SessionError, SessionErrorCode, SessionMetadata, SessionStats,
};
use super::codec::{encode_header, encode_mutation, invalid_file, parse_header, parse_mutation};
use super::types::{JsonlSessionMetadata, JsonlV4Header};
use crate::harness::types::{FileError, FileErrorCode, FileSystem};

type AppendFuture = Pin<Box<dyn Future<Output = Result<(), FileError>> + Send>>;

struct AppendReplySlot {
    result: Mutex<Option<Result<(), FileError>>>,
    ready: Condvar,
}

impl AppendReplySlot {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            ready: Condvar::new(),
        }
    }
}

struct ReplySender {
    slot: Arc<AppendReplySlot>,
    sent: bool,
}

impl ReplySender {
    fn send(mut self, result: Result<(), FileError>) {
        self.deliver(result);
    }

    fn deliver(&mut self, result: Result<(), FileError>) {
        if let Ok(mut guard) = self.slot.result.lock() {
            *guard = Some(result);
            self.slot.ready.notify_one();
        }
        self.sent = true;
    }
}

impl Drop for ReplySender {
    fn drop(&mut self) {
        // Ensure a panicking or dropped append task never leaves the waiting caller hung.
        if !self.sent {
            self.deliver(Err(FileError::new(
                FileErrorCode::Unknown,
                "Append task terminated unexpectedly",
                None,
            )));
        }
    }
}

struct AppendJob {
    future: AppendFuture,
    reply: ReplySender,
}

static APPEND_WORKER: OnceLock<Result<tokio::sync::mpsc::UnboundedSender<AppendJob>, String>> =
    OnceLock::new();

fn append_worker() -> Result<&'static tokio::sync::mpsc::UnboundedSender<AppendJob>, FileError> {
    APPEND_WORKER
        .get_or_init(|| {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AppendJob>();
            let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
            std::thread::Builder::new()
                .name("pillar-jsonl-append".to_owned())
                .spawn(move || {
                    match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => {
                            let _ = init_tx.send(Ok(()));
                            runtime.block_on(async move {
                                while let Some(job) = rx.recv().await {
                                    tokio::spawn(async move {
                                        let result = job.future.await;
                                        job.reply.send(result);
                                    });
                                }
                            });
                        }
                        Err(error) => {
                            let _ = init_tx.send(Err(error.to_string()));
                        }
                    }
                })
                .map_err(|error| format!("Failed to spawn append worker: {error}"))?;
            init_rx
                .recv()
                .map_err(|_| "Append worker terminated during startup".to_owned())?
                .map_err(|error| format!("Failed to build append runtime: {error}"))?;
            Ok(tx)
        })
        .as_ref()
        .map_err(|message| FileError::new(FileErrorCode::Unknown, message.clone(), None))
}

/// File-backed session storage (upstream `JsonlSessionStorage`).
/// Generic over the FS backend because `FileSystem` uses RPITIT methods and
/// is not dyn-compatible (docs/INSTRUCTIONS.md #41).
pub struct JsonlSessionStorage<F: FileSystem + ?Sized> {
    fs: Arc<F>,
    metadata: JsonlSessionMetadata,
    path: Arc<str>,
    // Serializes disk appends and sequence assignment without blocking readers on I/O.
    write_lock: Mutex<()>,
    append_reply: Arc<AppendReplySlot>,
    state: RwLock<SessionState>,
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn storage_err(message: impl Into<String>) -> SessionError {
    SessionError::new(SessionErrorCode::Storage, message)
}

impl<FT: FileSystem + ?Sized> JsonlSessionStorage<FT> {
    /// Create a fresh session file with only the header (upstream
    /// `JsonlSessionStorage.create`).
    pub async fn create(
        fs: Arc<FT>,
        path: &str,
        header: &JsonlV4Header,
    ) -> Result<Self, SessionError> {
        fs.write_file(path, encode_header(header).as_bytes())
            .await
            .map_err(|error| {
                storage_err(format!("Failed to initialize session {path}: {error}"))
            })?;
        let info = fs.file_info(path).await.map_err(|error| {
            storage_err(format!("Failed to read session metadata {path}: {error}"))
        })?;
        Ok(Self::new(
            fs,
            metadata_from_header(header, path, info.mtime_ms),
        ))
    }

    /// Load a session file, replaying every mutation line (upstream
    /// `JsonlSessionStorage.load`). A torn final line (truncated append) is
    /// repaired by atomically republishing the valid prefix.
    pub async fn load(fs: Arc<FT>, path: &str) -> Result<Self, SessionError> {
        let content = fs
            .read_text_file(path)
            .await
            .map_err(|error| storage_err(format!("Failed to read session {path}: {error}")))?;

        let mut physical_lines: Vec<&str> = content.split('\n').collect();
        if physical_lines.last() == Some(&"") {
            physical_lines.pop();
        }
        if physical_lines.is_empty() || physical_lines[0].is_empty() {
            return Err(invalid_file(
                path,
                1,
                &super::codec::JsonlDecodeError::schema("is missing a header"),
            ));
        }

        let header =
            parse_header(physical_lines[0]).map_err(|error| invalid_file(path, 1, &error))?;
        let info = fs.file_info(path).await.map_err(|error| {
            storage_err(format!("Failed to read session metadata {path}: {error}"))
        })?;
        let mut state = SessionState::new();
        let last_index = physical_lines.len() - 1;
        for (index, line) in physical_lines.iter().enumerate().skip(1) {
            match parse_mutation(line) {
                Ok(mutation) => {
                    if let Err(error) = state.apply_mutation(mutation) {
                        if error.code == SessionErrorCode::InvalidEntry {
                            return Err(invalid_file(
                                path,
                                index + 1,
                                &super::codec::JsonlDecodeError::schema(&error.message),
                            ));
                        }
                        return Err(error);
                    }
                }
                Err(error) => {
                    let is_torn_tail =
                        index == last_index && error.kind == super::codec::JsonlDecodeKind::Syntax;
                    if is_torn_tail {
                        // Drop the unacknowledged partial append by atomically
                        // publishing the valid prefix.
                        let valid_prefix = format!("{}\n", physical_lines[..index].join("\n"));
                        publish_file_atomically(&*fs, path, &valid_prefix).await?;
                        return Ok(Self::with_state(
                            fs,
                            metadata_from_header(&header, path, info.mtime_ms),
                            state,
                        ));
                    }
                    return Err(invalid_file(path, index + 1, &error));
                }
            }
        }

        if !content.ends_with('\n') {
            fs.append_file(path, b"\n").await.map_err(|error| {
                storage_err(format!(
                    "Failed to repair unterminated session tail {path}: {error}"
                ))
            })?;
        }
        Ok(Self::with_state(
            fs,
            metadata_from_header(&header, path, info.mtime_ms),
            state,
        ))
    }

    fn new(fs: Arc<FT>, metadata: JsonlSessionMetadata) -> Self {
        Self::with_state(fs, metadata, SessionState::new())
    }

    fn with_state(fs: Arc<FT>, metadata: JsonlSessionMetadata, state: SessionState) -> Self {
        let path: Arc<str> = Arc::from(metadata.path.as_str());
        Self {
            fs,
            metadata,
            path,
            write_lock: Mutex::new(()),
            append_reply: Arc::new(AppendReplySlot::new()),
            state: RwLock::new(state),
        }
    }

    fn lock_write(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_lock.lock().expect("session write lock")
    }

    fn read_state(&self) -> std::sync::RwLockReadGuard<'_, SessionState> {
        self.state.read().expect("session state read lock")
    }

    fn write_state(&self) -> std::sync::RwLockWriteGuard<'_, SessionState> {
        self.state.write().expect("session state write lock")
    }

    /// Write a fork file: copy the fork mutations from this session's state
    /// into a fresh file under the new header (upstream `fork`).
    pub async fn fork(
        &self,
        path: &str,
        header: &JsonlV4Header,
        options: &super::super::types::ForkOptions,
    ) -> Result<Self, SessionError> {
        let mutations = {
            let state = self.read_state();
            state.create_fork_mutations(options)?
        };
        let temp_path = format!("{path}.tmp");
        let staged = staged_create(self.fs.clone(), &temp_path, header).await?;
        for mutation in &mutations {
            self.fs
                .append_file(&temp_path, encode_mutation(mutation).as_bytes())
                .await
                .map_err(|error| {
                    storage_err(format!("Failed to append session {temp_path}: {error}"))
                })?;
            staged.write_state().apply_mutation(mutation.clone())?;
        }
        self.fs
            .rename_file(&temp_path, path)
            .await
            .map_err(|error| {
                storage_err(format!("Failed to publish staged file {path}: {error}"))
            })?;
        Self::load(self.fs.clone(), path).await
    }

    /// Wait for all queued writes to complete (upstream `drain`).
    pub async fn drain(&self) {
        // Writes are awaited inline by the caller through `enqueue`; nothing
        // is buffered beyond the in-flight call, so draining is a no-op.
    }

    pub async fn get_metadata(&self) -> JsonlSessionMetadata {
        self.metadata.clone()
    }
}

/// Sized-generic wrapper so `?Sized` storage can stage a fork file.
fn staged_create<FT: FileSystem + ?Sized>(
    fs: Arc<FT>,
    path: &str,
    header: &JsonlV4Header,
) -> impl std::future::Future<Output = Result<JsonlSessionStorage<FT>, SessionError>> {
    JsonlSessionStorage::<FT>::create(fs, path, header)
}

/// Build a complete sibling temporary file, then atomically rename it over
/// the destination (upstream `publishFileAtomically`).
async fn publish_file_atomically<F2: FileSystem + ?Sized>(
    fs: &F2,
    destination_path: &str,
    content: &str,
) -> Result<(), SessionError> {
    let temp_path = format!("{destination_path}.tmp");
    let result = async {
        fs.write_file(&temp_path, content.as_bytes())
            .await
            .map_err(|error| {
                storage_err(format!(
                    "Failed to stage torn-tail repair {destination_path}: {error}"
                ))
            })?;
        fs.rename_file(&temp_path, destination_path)
            .await
            .map_err(|error| {
                storage_err(format!(
                    "Failed to publish staged file {destination_path}: {error}"
                ))
            })?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = fs.remove(&temp_path, false, true).await;
    }
    result
}

/// Build session metadata from a header (upstream `metadataFromHeader`).
pub fn metadata_from_header(
    header: &JsonlV4Header,
    path: &str,
    modified_at: u64,
) -> JsonlSessionMetadata {
    JsonlSessionMetadata {
        id: header.id.clone(),
        created_at: header.created_at,
        parent_session_id: header.parent_session_id.clone(),
        cwd: header.cwd.clone(),
        path: path.to_owned(),
        modified_at,
        source_format: 4,
        legacy_parent_session_path: header.legacy_parent_session_path.clone(),
        metadata: header.metadata.clone(),
    }
}

impl<F: FileSystem + 'static> SessionStorage for JsonlSessionStorage<F> {
    fn metadata_json(&self) -> serde_json::Value {
        serde_json::to_value(&self.metadata).unwrap_or(serde_json::Value::Null)
    }

    fn get_metadata(&self) -> Result<SessionMetadata, SessionError> {
        Ok(SessionMetadata {
            id: self.metadata.id.clone(),
            created_at: self.metadata.created_at,
            parent_session_id: self.metadata.parent_session_id.clone(),
        })
    }

    fn get_lanes(&self) -> Result<Vec<LanePointer>, SessionError> {
        Ok(self.read_state().get_lanes())
    }

    fn create_lane(&self, lane: &str, at: Option<&str>) -> Result<(), SessionError> {
        let _write = self.lock_write();
        let seq = {
            let state = self.read_state();
            state.validate_new_lane(lane)?;
            state.validate_target(at)?;
            state.next_sequence()
        };
        let mutation = SessionMutation::Lane {
            seq,
            lane: lane.to_owned(),
            leaf_id: at.map(str::to_owned),
        };
        let encoded = encode_mutation(&mutation);
        self.append_encoded_blocking(encoded)?;
        self.write_state().apply_mutation(mutation)
    }

    fn move_lane(&self, lane: &str, to: Option<&str>) -> Result<(), SessionError> {
        let _write = self.lock_write();
        let seq = {
            let state = self.read_state();
            state.require_lane(lane)?;
            state.validate_target(to)?;
            state.next_sequence()
        };
        let mutation = SessionMutation::Lane {
            seq,
            lane: lane.to_owned(),
            leaf_id: to.map(str::to_owned),
        };
        let encoded = encode_mutation(&mutation);
        self.append_encoded_blocking(encoded)?;
        self.write_state().apply_mutation(mutation)
    }

    fn append_entry(&self, new_entry: ProvisionedEntry, lane: &str) -> Result<Entry, SessionError> {
        let _write = self.lock_write();
        let (parent_id, seq) = {
            let state = self.read_state();
            let parent_id = state.require_lane(lane)?;
            state.validate_unused_id(&new_entry.id)?;
            (parent_id, state.next_sequence())
        };
        let entry = Entry {
            id: new_entry.id,
            seq,
            parent_id,
            timestamp: now_millis(),
            payload: new_entry.payload,
        };
        let mutation = SessionMutation::Entry {
            lane: Some(lane.to_owned()),
            entry: entry.clone(),
        };
        let encoded = encode_mutation(&mutation);
        self.append_encoded_blocking(encoded)?;
        self.write_state().apply_mutation(mutation)?;
        Ok(entry)
    }

    fn append_record(&self, new_record: ProvisionedRecord) -> Result<LaneRecord, SessionError> {
        let _write = self.lock_write();
        let seq = {
            let state = self.read_state();
            state.require_lane(&new_record.lane)?;
            state.validate_unused_id(&new_record.id)?;
            if matches!(
                new_record.payload,
                super::super::types::RecordPayload::OperationStarted { .. }
            ) && let Some(open_id) = state.latest_open_operation_id(&new_record.lane)
            {
                return Err(storage_err(format!(
                    "Lane {} already has an open operation {}",
                    new_record.lane, open_id
                )));
            }
            state.next_sequence()
        };
        let record = LaneRecord {
            id: new_record.id,
            seq,
            lane: new_record.lane,
            timestamp: now_millis(),
            payload: new_record.payload,
        };
        let mutation = SessionMutation::Record {
            record: record.clone(),
        };
        let encoded = encode_mutation(&mutation);
        self.append_encoded_blocking(encoded)?;
        self.write_state().apply_mutation(mutation)?;
        Ok(record)
    }

    fn get_entry(&self, id: &str) -> Result<Option<Entry>, SessionError> {
        Ok(self.read_state().get_entry(id).cloned())
    }

    fn find_entries(&self, query: &EntryQuery) -> Result<Vec<Entry>, SessionError> {
        self.read_state().find_entries(query)
    }

    fn find_entries_on_branch(
        &self,
        start: &str,
        query: &EntryQuery,
        bounds: &BranchBounds,
    ) -> Result<Vec<Entry>, SessionError> {
        self.read_state()
            .find_entries_on_branch(start, query, bounds)
    }

    fn find_records(&self, query: &RecordQuery) -> Result<Vec<LaneRecord>, SessionError> {
        self.read_state().find_records(query)
    }

    fn find_open_operations(
        &self,
        lane: &str,
        limit: Option<usize>,
    ) -> Result<Vec<LaneRecord>, SessionError> {
        self.read_state().find_open_operations(lane, limit)
    }

    fn get_log(&self, options: &LogOptions) -> Result<Vec<LogItem>, SessionError> {
        self.read_state().get_log(options.after_seq, options.limit)
    }

    fn get_name(&self) -> Result<Option<String>, SessionError> {
        Ok(self.read_state().get_name().map(str::to_owned))
    }

    fn set_name(&self, name: Option<String>) -> Result<(), SessionError> {
        let _write = self.lock_write();
        let seq = self.read_state().next_sequence();
        let mutation = SessionMutation::Name { seq, name };
        let encoded = encode_mutation(&mutation);
        self.append_encoded_blocking(encoded)?;
        self.write_state().apply_mutation(mutation)
    }

    fn get_label(&self, id: &str) -> Result<Option<String>, SessionError> {
        Ok(self.read_state().get_label(id).map(str::to_owned))
    }

    fn get_labels(&self, ids: &[&str]) -> Result<Vec<Option<String>>, SessionError> {
        Ok(self.read_state().get_labels(ids))
    }

    fn set_label(&self, id: &str, label: Option<String>) -> Result<(), SessionError> {
        let _write = self.lock_write();
        let seq = {
            let state = self.read_state();
            state.validate_target(Some(id))?;
            state.next_sequence()
        };
        let mutation = SessionMutation::Label {
            seq,
            target_id: id.to_owned(),
            label,
        };
        let encoded = encode_mutation(&mutation);
        self.append_encoded_blocking(encoded)?;
        self.write_state().apply_mutation(mutation)
    }

    fn get_stats(&self) -> Result<SessionStats, SessionError> {
        Ok(*self.read_state().get_stats())
    }
}

impl<FT: FileSystem + 'static> JsonlSessionStorage<FT> {
    /// Dispatches the async `FileSystem::append_file` onto a persistent
    /// dedicated Tokio worker thread and blocks the caller via a reused
    /// condvar slot. This avoids constructing a new Tokio runtime per append
    /// and avoids touching the caller's Tokio cooperative task budget (which
    /// deadlocks after 128 synchronous polls under `futures::executor::block_on`).
    fn append_encoded_blocking(&self, encoded: String) -> Result<(), SessionError> {
        let tx = append_worker().map_err(|error| {
            storage_err(format!("Failed to append session {}: {error}", self.path))
        })?;
        let fs = self.fs.clone();
        let path = self.path.clone();
        let reply = ReplySender {
            slot: self.append_reply.clone(),
            sent: false,
        };
        let future: AppendFuture =
            Box::pin(async move { fs.append_file(&path, encoded.as_bytes()).await });
        if let Err(mut send_err) = tx.send(AppendJob { future, reply }) {
            send_err.0.reply.sent = true;
            return Err(storage_err(format!(
                "Failed to append session {}: append worker stopped",
                self.path
            )));
        }
        let mut guard = self.append_reply.result.lock().expect("append reply lock");
        let result = loop {
            if let Some(result) = guard.take() {
                break result;
            }
            guard = self
                .append_reply
                .ready
                .wait(guard)
                .expect("append reply condvar");
        };
        result.map_err(|error| {
            storage_err(format!("Failed to append session {}: {error}", self.path))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::env::StdFsExecutionEnv;
    use crate::harness::session::types::EntryPayload;
    use crate::harness::types::FileInfo;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_dir(label: &str) -> String {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pillar-r13-01-test-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.to_string_lossy().into_owned()
    }

    fn test_header(id: &str, cwd: &str) -> JsonlV4Header {
        JsonlV4Header {
            kind: "header".to_owned(),
            version: 4,
            id: id.to_owned(),
            created_at: 1,
            cwd: cwd.to_owned(),
            parent_session_id: None,
            legacy_parent_session_path: None,
            metadata: None,
        }
    }

    fn custom_entry(id: &str) -> ProvisionedEntry {
        ProvisionedEntry {
            id: id.to_owned(),
            payload: EntryPayload::Custom {
                custom_type: "note".to_owned(),
                data: Some(serde_json::json!({ "id": id })),
            },
        }
    }

    struct GatedAppendFs {
        inner: StdFsExecutionEnv,
        append_calls: AtomicUsize,
        gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    }

    impl FileSystem for GatedAppendFs {
        fn cwd(&self) -> &str {
            self.inner.cwd()
        }
        async fn absolute_path(&self, path: &str) -> Result<String, FileError> {
            self.inner.absolute_path(path).await
        }
        async fn join_path(&self, parts: &[&str]) -> Result<String, FileError> {
            self.inner.join_path(parts).await
        }
        async fn read_text_file(&self, path: &str) -> Result<String, FileError> {
            self.inner.read_text_file(path).await
        }
        async fn read_text_lines(
            &self,
            path: &str,
            max_lines: Option<usize>,
        ) -> Result<Vec<String>, FileError> {
            self.inner.read_text_lines(path, max_lines).await
        }
        async fn read_binary_file(&self, path: &str) -> Result<Vec<u8>, FileError> {
            self.inner.read_binary_file(path).await
        }
        async fn write_file(&self, path: &str, content: &[u8]) -> Result<(), FileError> {
            self.inner.write_file(path, content).await
        }
        async fn append_file(&self, path: &str, content: &[u8]) -> Result<(), FileError> {
            let call = self.append_calls.fetch_add(1, Ordering::SeqCst);
            if call == 1
                && let Some((entered, release)) = &self.gate
            {
                entered.notify_one();
                release.notified().await;
            }
            self.inner.append_file(path, content).await
        }
        async fn rename_file(&self, src: &str, dst: &str) -> Result<(), FileError> {
            self.inner.rename_file(src, dst).await
        }
        async fn file_info(&self, path: &str) -> Result<FileInfo, FileError> {
            self.inner.file_info(path).await
        }
        async fn list_dir(&self, path: &str) -> Result<Vec<FileInfo>, FileError> {
            self.inner.list_dir(path).await
        }
        async fn canonical_path(&self, path: &str) -> Result<String, FileError> {
            self.inner.canonical_path(path).await
        }
        async fn exists(&self, path: &str) -> Result<bool, FileError> {
            self.inner.exists(path).await
        }
        async fn create_dir(&self, path: &str, recursive: bool) -> Result<(), FileError> {
            self.inner.create_dir(path, recursive).await
        }
        async fn remove(&self, path: &str, recursive: bool, force: bool) -> Result<(), FileError> {
            self.inner.remove(path, recursive, force).await
        }
        async fn create_temp_dir(&self, prefix: &str) -> Result<String, FileError> {
            self.inner.create_temp_dir(prefix).await
        }
        async fn create_temp_file(&self, prefix: &str, suffix: &str) -> Result<String, FileError> {
            self.inner.create_temp_file(prefix, suffix).await
        }
        async fn cleanup(&self) {
            self.inner.cleanup().await
        }
    }

    #[tokio::test]
    async fn consecutive_sync_appends_past_tokio_coop_budget_do_not_deadlock() {
        let dir = test_dir("coop");
        let path = format!("{dir}/session.jsonl");
        let fs = Arc::new(StdFsExecutionEnv::new(&dir));
        let storage = JsonlSessionStorage::create(fs.clone(), &path, &test_header("coop", &dir))
            .await
            .unwrap();

        // Exceed Tokio's default 128-poll coop budget without yielding to ensure
        // synchronous appends never deadlock on the caller's current-thread runtime.
        for i in 0..200usize {
            storage
                .append_entry(custom_entry(&format!("e{i:03}")), "main")
                .unwrap();
        }
        let reloaded = JsonlSessionStorage::load(fs, &path).await.unwrap();
        assert_eq!(reloaded.find_entries(&EntryQuery::default()).unwrap().len(), 200);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn readers_do_not_block_while_disk_append_is_in_flight() {
        let dir = test_dir("concurrent-read");
        let path = format!("{dir}/session.jsonl");
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let fs = Arc::new(GatedAppendFs {
            inner: StdFsExecutionEnv::new(&dir),
            append_calls: AtomicUsize::new(0),
            gate: Some((entered.clone(), release.clone())),
        });
        let storage = Arc::new(
            JsonlSessionStorage::create(fs, &path, &test_header("read", &dir))
                .await
                .unwrap(),
        );
        storage.append_entry(custom_entry("e1"), "main").unwrap();

        let writer_storage = storage.clone();
        let writer = std::thread::spawn(move || writer_storage.append_entry(custom_entry("e2"), "main"));

        // Wait until the second append is parked inside FileSystem::append_file.
        entered.notified().await;

        // Reads must complete immediately without blocking on the in-flight disk append,
        // and must not observe the uncommitted entry yet.
        assert!(storage.get_entry("e1").unwrap().is_some());
        assert!(storage.get_entry("e2").unwrap().is_none());

        release.notify_one();
        let entry = writer.join().unwrap().unwrap();
        assert_eq!(entry.seq, 2);
        assert!(storage.get_entry("e2").unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_append_outside_tokio_runtime_uses_filesystem() {
        let dir = test_dir("no-tokio");
        let path = format!("{dir}/session.jsonl");
        let fs = Arc::new(GatedAppendFs {
            inner: StdFsExecutionEnv::new(&dir),
            append_calls: AtomicUsize::new(0),
            gate: None,
        });
        let header = test_header("sync", &dir);
        let init_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let storage = init_rt
            .block_on(JsonlSessionStorage::create(fs.clone(), &path, &header))
            .unwrap();
        drop(init_rt);

        storage.append_entry(custom_entry("e1"), "main").unwrap();
        assert_eq!(fs.append_calls.load(Ordering::SeqCst), 1);
        assert!(storage.get_entry("e1").unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

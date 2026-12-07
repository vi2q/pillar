//! Port of packages/session-backends/sqlite-node/src/sqlite
//! search-backend.ts (pi v0.84.3): SQLite FTS5 search over the
//! co-located canonical session database — a trigram external-content
//! FTS table maintained by triggers on `entries`, queried with bm25
//! ranking and joined back to sessions and name facts.
//!
//! divergences: the async generator becomes `Vec<SessionSearchHit>`;
//! AbortSignal handling is dropped (the port is synchronous); the
//! upstream FileSystem env (absolutePath/createDir/exists) collapses
//! into opening a path directly.

use rusqlite::Connection;

use crate::storage::{SqliteSessionMetadata, decode_session_metadata};

/// A search hit (upstream `SqliteSessionSearchHit`).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSearchHit {
    pub session_id: String,
    pub metadata: SqliteSessionMetadata,
    pub entry_id: String,
    pub timestamp: i64,
    /// Lower is better (upstream bm25 sign convention).
    pub score: f64,
}

/// Options for [`search_sessions`] (upstream `SessionSearchOptions`).
#[derive(Debug, Clone, Default)]
pub struct SessionSearchOptions {
    /// Entry kind filter; an empty list yields no hits (upstream
    /// `options.entryTypes?.length === 0` early return).
    pub entry_types: Option<Vec<String>>,
    pub limit: Option<usize>,
}

const SEARCH_SQL_UNFILTERED: &str = "\
SELECT hit.id, hit.created_at, hit.metadata, hit.cwd, hit.parent_session_id,
    name_fact.seq IS NOT NULL AS has_session_name,
    name_fact.value AS session_name,
    hit.entry_id, hit.timestamp, hit.score
FROM (
    SELECT s.id, s.created_at, s.metadata, s.cwd, s.parent_session_id,
        se.id AS entry_id, se.timestamp, bm25(session_search_fts) AS score
    FROM session_search_fts
    JOIN entries AS se ON se.rowid = session_search_fts.rowid
    JOIN sessions AS s ON s.id = se.session_id
    WHERE session_search_fts MATCH ?1
    ORDER BY score
    LIMIT ?2
) AS hit
LEFT JOIN facts AS name_fact
    ON name_fact.session_id = hit.id
    AND name_fact.kind = 'name'
    AND name_fact.key IS NULL
    AND name_fact.seq = (
        SELECT MAX(f.seq)
        FROM facts AS f
        WHERE f.session_id = hit.id AND f.kind = 'name' AND f.key IS NULL
    )
ORDER BY hit.score";

const SEARCH_SQL_SINGLE_TYPE: &str = "\
SELECT hit.id, hit.created_at, hit.metadata, hit.cwd, hit.parent_session_id,
    name_fact.seq IS NOT NULL AS has_session_name,
    name_fact.value AS session_name,
    hit.entry_id, hit.timestamp, hit.score
FROM (
    SELECT s.id, s.created_at, s.metadata, s.cwd, s.parent_session_id,
        se.id AS entry_id, se.timestamp, bm25(session_search_fts) AS score
    FROM session_search_fts
    JOIN entries AS se ON se.rowid = session_search_fts.rowid
    JOIN sessions AS s ON s.id = se.session_id
    WHERE session_search_fts MATCH ?1 AND se.type = ?2
    ORDER BY score
    LIMIT ?3
) AS hit
LEFT JOIN facts AS name_fact
    ON name_fact.session_id = hit.id
    AND name_fact.kind = 'name'
    AND name_fact.key IS NULL
    AND name_fact.seq = (
        SELECT MAX(f.seq)
        FROM facts AS f
        WHERE f.session_id = hit.id AND f.kind = 'name' AND f.key IS NULL
    )
ORDER BY hit.score";

const SCHEMA_READY_SQL: &str = "\
SELECT
    (SELECT COUNT(*) FROM sqlite_master
     WHERE (type = 'table' AND name = 'session_search_fts')
        OR (type = 'trigger' AND name IN (
            'session_search_fts_ai',
            'session_search_fts_ad',
            'session_search_fts_au'
        ))) = 4
    AND EXISTS (SELECT 1 FROM migrations WHERE id = ?1)";

fn apply_migrations_on(db: &Connection) -> Result<(), crate::branch_cache::StorageError> {
    crate::migrations::ensure_migrations_table(db)
        .map_err(|error| crate::branch_cache::StorageError::new("storage", error.to_string()))?;
    let applied = crate::migrations::applied_migrations(db)
        .map_err(|error| crate::branch_cache::StorageError::new("storage", error.to_string()))?;
    for migration in crate::migrations::MIGRATIONS {
        if applied.iter().any(|id| id == migration.id) {
            continue;
        }
        let transaction = db.unchecked_transaction().map_err(|error| {
            crate::branch_cache::StorageError::new("storage", error.to_string())
        })?;
        transaction.execute_batch(migration.sql).map_err(|error| {
            crate::branch_cache::StorageError::new("storage", error.to_string())
        })?;
        transaction
            .execute(
                "INSERT INTO migrations (id, applied_at) VALUES (?, ?)",
                rusqlite::params![migration.id, crate::migrations::now_timestamp()],
            )
            .map_err(|error| {
                crate::branch_cache::StorageError::new("storage", error.to_string())
            })?;
        transaction.commit().map_err(|error| {
            crate::branch_cache::StorageError::new("storage", error.to_string())
        })?;
    }
    Ok(())
}

/// Read-only check so initialized databases never execute DDL or take a write
/// transaction during [`search_sessions`], preserving concurrent WAL readers
/// and supporting read-only connections.
fn search_schema_ready(db: &Connection) -> bool {
    let Some(first_migration) = crate::migrations::MIGRATIONS.first() else {
        return false;
    };
    let Ok(mut stmt) = db.prepare_cached(SCHEMA_READY_SQL) else {
        return false;
    };
    if !stmt
        .query_row([first_migration.id], |row| row.get::<_, i64>(0))
        .is_ok_and(|ready| ready != 0)
    {
        return false;
    }
    if crate::migrations::MIGRATIONS.len() == 1 {
        return true;
    }
    let Ok(mut mig_stmt) =
        db.prepare_cached("SELECT 1 FROM migrations WHERE id = ?1 LIMIT 1")
    else {
        return false;
    };
    crate::migrations::MIGRATIONS[1..]
        .iter()
        .all(|migration| mig_stmt.query_row([migration.id], |_| Ok(())).is_ok())
}

/// Ensure migrations and the FTS5 search schema (virtual table + sync triggers,
/// backfilling existing entries when freshly created) exist on `db`.
///
/// Calling this once after opening a connection avoids any write transaction
/// on the first [`search_sessions`] call.
pub fn ensure_search_schema(db: &Connection) -> rusqlite::Result<()> {
    if search_schema_ready(db) {
        return Ok(());
    }
    apply_migrations_on(db).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, error.into())
    })?;
    let fts_exists: bool = db
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session_search_fts' LIMIT 1",
            [],
            |_| Ok(()),
        )
        .is_ok();
    let entries_exist: bool = db
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'entries' LIMIT 1",
            [],
            |_| Ok(()),
        )
        .is_ok();
    let transaction = db.unchecked_transaction()?;
    transaction.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS session_search_fts USING fts5(
            payload,
            content = 'entries',
            content_rowid = 'rowid',
            tokenize = 'trigram remove_diacritics 1'
        );
        CREATE TRIGGER IF NOT EXISTS session_search_fts_ai AFTER INSERT ON entries BEGIN
            INSERT INTO session_search_fts(rowid, payload) VALUES (new.rowid, new.payload);
        END;
        CREATE TRIGGER IF NOT EXISTS session_search_fts_ad AFTER DELETE ON entries BEGIN
            INSERT INTO session_search_fts(session_search_fts, rowid, payload) VALUES('delete', old.rowid, old.payload);
        END;
        CREATE TRIGGER IF NOT EXISTS session_search_fts_au AFTER UPDATE OF payload ON entries BEGIN
            INSERT INTO session_search_fts(session_search_fts, rowid, payload) VALUES('delete', old.rowid, old.payload);
            INSERT INTO session_search_fts(rowid, payload) VALUES (new.rowid, new.payload);
        END;",
    )?;
    if !fts_exists && entries_exist {
        transaction.execute(
            "INSERT INTO session_search_fts(session_search_fts) VALUES('rebuild')",
            [],
        )?;
    }
    transaction.commit()
}

fn format_fts_phrase_query(query_text: &str) -> String {
    if !query_text.contains('"') {
        let mut query = String::with_capacity(query_text.len() + 2);
        query.push('"');
        query.push_str(query_text);
        query.push('"');
        return query;
    }
    let mut query = String::with_capacity(query_text.len() + 4);
    query.push('"');
    for (idx, part) in query_text.split('"').enumerate() {
        if idx > 0 {
            query.push_str("\"\"");
        }
        query.push_str(part);
    }
    query.push('"');
    query
}

fn map_search_hit(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSearchHit> {
    let session_row = crate::storage::SessionRow {
        id: row.get(0)?,
        created_at: row.get(1)?,
        metadata: row.get(2)?,
        cwd: row.get(3)?,
        parent_session_id: row.get(4)?,
        has_session_name: row.get::<_, i64>(5)? != 0,
        session_name: row.get(6)?,
    };
    let metadata = decode_session_metadata(&session_row, "").map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, error.into())
    })?;
    Ok(SessionSearchHit {
        session_id: session_row.id,
        metadata,
        entry_id: row.get(7)?,
        timestamp: row.get(8)?,
        score: row.get(9)?,
    })
}

fn execute_search_query(
    db: &Connection,
    query: &str,
    options: &SessionSearchOptions,
) -> Result<Vec<SessionSearchHit>, rusqlite::Error> {
    let limit = options.limit.map(|limit| limit as i64).unwrap_or(-1);
    match options.entry_types.as_deref() {
        None => {
            let mut statement = db.prepare_cached(SEARCH_SQL_UNFILTERED)?;
            let rows = statement.query_map(rusqlite::params![query, limit], map_search_hit)?;
            rows.collect()
        }
        Some([single_type]) => {
            let mut statement = db.prepare_cached(SEARCH_SQL_SINGLE_TYPE)?;
            let rows = statement
                .query_map(rusqlite::params![query, single_type, limit], map_search_hit)?;
            rows.collect()
        }
        Some(entry_types) => {
            let mut placeholders = String::with_capacity(entry_types.len() * 4);
            for index in 0..entry_types.len() {
                if index > 0 {
                    placeholders.push_str(", ");
                }
                use std::fmt::Write;
                let _ = write!(&mut placeholders, "?{}", index + 2);
            }
            let limit_param = entry_types.len() + 2;
            let sql = format!(
                "SELECT hit.id, hit.created_at, hit.metadata, hit.cwd, hit.parent_session_id,
                    name_fact.seq IS NOT NULL AS has_session_name,
                    name_fact.value AS session_name,
                    hit.entry_id, hit.timestamp, hit.score
                FROM (
                    SELECT s.id, s.created_at, s.metadata, s.cwd, s.parent_session_id,
                        se.id AS entry_id, se.timestamp, bm25(session_search_fts) AS score
                    FROM session_search_fts
                    JOIN entries AS se ON se.rowid = session_search_fts.rowid
                    JOIN sessions AS s ON s.id = se.session_id
                    WHERE session_search_fts MATCH ?1 AND se.type IN ({placeholders})
                    ORDER BY score
                    LIMIT ?{limit_param}
                ) AS hit
                LEFT JOIN facts AS name_fact
                    ON name_fact.session_id = hit.id
                    AND name_fact.kind = 'name'
                    AND name_fact.key IS NULL
                    AND name_fact.seq = (
                        SELECT MAX(f.seq)
                        FROM facts AS f
                        WHERE f.session_id = hit.id AND f.kind = 'name' AND f.key IS NULL
                    )
                ORDER BY hit.score"
            );
            let mut statement = db.prepare_cached(&sql)?;
            let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(entry_types.len() + 2);
            params.push(&query);
            for entry_type in entry_types {
                params.push(entry_type);
            }
            params.push(&limit);
            let rows = statement.query_map(params.as_slice(), map_search_hit)?;
            rows.collect()
        }
    }
}

fn is_missing_schema_error(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(_, Some(message))
            if message.contains("no such table") || message.contains("no such column")
    )
}

/// Search sessions by entry payload text (upstream
/// `SqliteSessionSearch.search`): FTS MATCH against the trigram
/// index, joined to sessions and their latest name fact, ranked by
/// bm25 (ascending score = best first).
pub fn search_sessions(
    db: &Connection,
    text: &str,
    options: &SessionSearchOptions,
) -> Result<Vec<SessionSearchHit>, rusqlite::Error> {
    let query_text = text.trim();
    if query_text.is_empty() || options.limit.is_some_and(|limit| limit == 0) {
        return Ok(Vec::new());
    }
    if options
        .entry_types
        .as_ref()
        .is_some_and(|types| types.is_empty())
    {
        return Ok(Vec::new());
    }
    let query = format_fts_phrase_query(query_text);
    // Run the read-only search first so initialized connections never scan
    // sqlite_master, issue DDL, or open a write transaction; fall back to
    // initializing migrations + FTS5 only when the schema is absent.
    match execute_search_query(db, &query, options) {
        Ok(hits) => Ok(hits),
        Err(error) if is_missing_schema_error(&error) => {
            ensure_search_schema(db)?;
            execute_search_query(db, &query, options)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::SqliteSessionRepository;
    use pillar_agent::harness::session::memory::SessionStorage;
    use pillar_agent::harness::session::types::{AgentMessage, EntryPayload, ProvisionedEntry};
    use pillar_ai::types::{Content, Message, UserContent};

    fn user_message(text: &str) -> AgentMessage {
        AgentMessage::Message(Message::User {
            content: UserContent::Blocks(vec![Content::text(text)]),
            timestamp: 1,
        })
    }

    fn message_entry(id: &str, text: &str) -> ProvisionedEntry {
        ProvisionedEntry {
            id: id.to_string(),
            payload: EntryPayload::Message {
                message: user_message(text),
                terminate: false,
            },
        }
    }

    #[test]
    fn search_finds_entries_by_payload_text() {
        let repository = SqliteSessionRepository::open_in_memory(Default::default()).unwrap();
        let alpha = repository.create("s1", "/tmp", None, None).unwrap();
        alpha
            .append_entry(message_entry("e1", "the quick brown fox"), "main")
            .unwrap();
        let beta = repository.create("s2", "/tmp", None, None).unwrap();
        beta.append_entry(message_entry("e2", "something else entirely"), "main")
            .unwrap();
        alpha.release().unwrap();
        beta.release().unwrap();
        let guard = repository.db.lock().unwrap();
        let db = guard.as_ref().unwrap();
        let hits = search_sessions(db, "quick brown", &SessionSearchOptions::default()).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, "s1");
        assert_eq!(hits[0].entry_id, "e1");
        // No match: empty.
        let none = search_sessions(db, "zebra", &SessionSearchOptions::default()).unwrap();
        assert!(none.is_empty());
        // Empty query: empty.
        assert!(
            search_sessions(db, "   ", &SessionSearchOptions::default())
                .unwrap()
                .is_empty()
        );
        // Typed filter: only compaction entries -> none here.
        let typed = search_sessions(
            db,
            "quick brown",
            &SessionSearchOptions {
                entry_types: Some(vec!["compaction".to_string()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(typed.is_empty());
        // Empty entry type list yields no hits (upstream early return).
        let empty_types = search_sessions(
            db,
            "quick brown",
            &SessionSearchOptions {
                entry_types: Some(vec![]),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(empty_types.is_empty());
    }

    #[test]
    fn search_decodes_session_metadata_and_name() {
        let repository = SqliteSessionRepository::open_in_memory(Default::default()).unwrap();
        let storage = repository.create("s1", "/work", None, None).unwrap();
        storage.set_name(Some("named session".to_string())).unwrap();
        storage
            .append_entry(message_entry("e1", "searchable haystack"), "main")
            .unwrap();
        storage.release().unwrap();
        let guard = repository.db.lock().unwrap();
        let db = guard.as_ref().unwrap();
        let hits = search_sessions(db, "haystack", &SessionSearchOptions::default()).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].metadata.name.as_deref(), Some("named session"));
        assert_eq!(hits[0].metadata.cwd, "/work");
    }

    #[test]
    fn search_after_new_writes_without_rebuild() {
        // Triggers keep the index current for post-rebuild inserts.
        let repository = SqliteSessionRepository::open_in_memory(Default::default()).unwrap();
        let storage = repository.create("s1", "/tmp", None, None).unwrap();
        storage
            .append_entry(message_entry("e1", "first entry text"), "main")
            .unwrap();
        storage.release().unwrap();
        let guard = repository.db.lock().unwrap();
        let db = guard.as_ref().unwrap();
        // First search creates the FTS schema (rebuild picks up e1).
        assert_eq!(
            search_sessions(db, "first entry", &SessionSearchOptions::default())
                .unwrap()
                .len(),
            1
        );
        // A later entry is indexed by trigger.
        drop(guard);
        let storage = repository.open(&repository.list(None).unwrap()[0]).unwrap();
        storage
            .append_entry(message_entry("e2", "second later note"), "main")
            .unwrap();
        storage.release().unwrap();
        let guard = repository.db.lock().unwrap();
        let db = guard.as_ref().unwrap();
        assert_eq!(
            search_sessions(db, "later note", &SessionSearchOptions::default())
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn search_runs_read_only_without_blocking_active_wal_writer() {
        let dir = std::env::temp_dir().join(format!(
            "pillar_r12_24_wal_ro_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("sessions.db");
        let db_path_str = db_path.to_str().unwrap();

        let repo = SqliteSessionRepository::open_path(db_path_str, Default::default()).unwrap();
        {
            let guard = repo.db.lock().unwrap();
            let db = guard.as_ref().unwrap();
            db.pragma_update(None, "journal_mode", "WAL").unwrap();
        }
        let storage = repo.create("s1", "/work", None, None).unwrap();
        storage
            .append_entry(message_entry("e1", "concurrent reader payload"), "main")
            .unwrap();
        storage.release().unwrap();
        {
            let guard = repo.db.lock().unwrap();
            ensure_search_schema(guard.as_ref().unwrap()).unwrap();
        }

        // Hold an active write transaction on the writer connection while a
        // separate read-only connection searches concurrently.
        let writer_guard = repo.db.lock().unwrap();
        let writer_db = writer_guard.as_ref().unwrap();
        let write_tx = writer_db.unchecked_transaction().unwrap();
        write_tx
            .execute(
                "INSERT INTO facts (session_id, seq, kind, key, value) VALUES ('s1', 999, 'name', NULL, 'uncommitted')",
                [],
            )
            .unwrap();

        let ro_db = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let hits = search_sessions(&ro_db, "concurrent reader", &SessionSearchOptions::default())
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry_id, "e1");

        drop(ro_db);
        write_tx.rollback().unwrap();
        drop(writer_guard);
        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_handles_blank_db_multi_types_and_quoted_queries() {
        // Fresh connection with no migrations applied yet lazily initializes schema.
        let blank = Connection::open_in_memory().unwrap();
        assert!(
            search_sessions(&blank, "anything", &SessionSearchOptions::default())
                .unwrap()
                .is_empty()
        );

        let repo = SqliteSessionRepository::open_in_memory(Default::default()).unwrap();
        let storage = repo.create("s1", "/work", None, None).unwrap();
        storage
            .append_entry(message_entry("e1", r#"quoted "alpha" token"#), "main")
            .unwrap();
        storage.release().unwrap();

        let guard = repo.db.lock().unwrap();
        let db = guard.as_ref().unwrap();
        assert_eq!(format_fts_phrase_query(r#"a"b"c"#), r#""a""b""c""#);
        let multi = search_sessions(
            db,
            r#""text":"quoted"#,
            &SessionSearchOptions {
                entry_types: Some(vec!["custom".to_string(), "message".to_string()]),
                limit: Some(10),
            },
        )
        .unwrap();
        assert_eq!(multi.len(), 1);
        assert_eq!(multi[0].entry_id, "e1");
    }
}

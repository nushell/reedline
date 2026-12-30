use super::{
    base::{CommandLineSearch, JsonFilterValue, SearchDirection, SearchQuery},
    History, HistoryItem, HistoryItemExtraInfo, HistoryItemId, HistorySessionId,
    IgnoreAllExtraInfo,
};
use crate::{
    history::HistoryTimestamp,
    result::{ReedlineError, ReedlineErrorVariants},
    Result,
};
use rusqlite::{
    named_params, params, params_from_iter, types::Value, Connection, ErrorCode, OpenFlags, ToSql,
    TransactionBehavior,
};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
const SQLITE_APPLICATION_ID: i32 = 1151497937;

/// A history that stores the values to an SQLite database.
/// In addition to storing the command, the history can store an additional arbitrary HistoryEntryContext,
/// to add information such as a timestamp, running directory, result...
///
/// ## Required feature:
/// `sqlite` or `sqlite-dynlib`
pub struct SqliteBackedHistory {
    db: rusqlite::Connection,
    session: Option<HistorySessionId>,
    session_timestamp: Option<HistoryTimestamp>,
}

fn deserialize_history_item<E: HistoryItemExtraInfo>(
    row: &rusqlite::Row,
) -> rusqlite::Result<HistoryItem<E>> {
    let x: Option<String> = row.get("more_info")?;
    Ok(HistoryItem {
        id: Some(HistoryItemId::new(row.get("id")?)),
        start_timestamp: row
            .get::<&str, Option<i64>>("start_timestamp")?
            .map(HistoryTimestamp::from_millis),
        command_line: row.get("command_line")?,
        session_id: row
            .get::<&str, Option<i64>>("session_id")?
            .map(HistorySessionId::new),
        hostname: row.get("hostname")?,
        cwd: row.get("cwd")?,
        duration: row
            .get::<&str, Option<i64>>("duration_ms")?
            .map(|e| Duration::from_millis(e as u64)),
        exit_status: row.get("exit_status")?,
        more_info: x
            .map(|x| {
                serde_json::from_str::<E>(&x).map_err(|e| {
                    // hack
                    rusqlite::Error::InvalidColumnType(
                        0,
                        format!("could not deserialize more_info: {e}"),
                        rusqlite::types::Type::Text,
                    )
                })
            })
            .transpose()?,
    })
}

/// Shared implementation of [`SqliteBackedHistory::load_with_extra`], generic over
/// anything that derefs to a [`Connection`] so it can run against either the history's
/// own connection or an in-flight [`rusqlite::Transaction`].
fn load_with_extra_conn<E: HistoryItemExtraInfo>(
    conn: &Connection,
    id: HistoryItemId,
) -> Result<HistoryItem<E>> {
    conn.prepare("select * from history where id = :id")
        .map_err(map_sqlite_err)?
        .query_row(named_params! { ":id": id.0 }, deserialize_history_item::<E>)
        .map_err(map_sqlite_err)
}

/// Shared implementation of [`SqliteBackedHistory::save_with_extra`], generic over
/// anything that derefs to a [`Connection`] so it can run against either the history's
/// own connection or an in-flight [`rusqlite::Transaction`].
fn save_with_extra_conn<E: HistoryItemExtraInfo>(
    conn: &Connection,
    mut entry: HistoryItem<E>,
) -> Result<HistoryItem<E>> {
    let more_info_serialized = entry
        .more_info
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(map_json_err)?;
    let ret: i64 = conn
        .prepare(
            "insert into history
                           (id,  start_timestamp,  command_line,  session_id,  hostname,  cwd,  duration_ms,  exit_status,  more_info)
                    values (:id, :start_timestamp, :command_line, :session_id, :hostname, :cwd, :duration_ms, :exit_status, :more_info)
                on conflict (history.id) do update set
                    start_timestamp = excluded.start_timestamp,
                    command_line = excluded.command_line,
                    session_id = excluded.session_id,
                    hostname = excluded.hostname,
                    cwd = excluded.cwd,
                    duration_ms = excluded.duration_ms,
                    exit_status = excluded.exit_status,
                    more_info = excluded.more_info
                returning id",
        )
        .map_err(map_sqlite_err)?
        .query_row(
            named_params! {
                ":id": entry.id.map(|id| id.0),
                ":start_timestamp": entry.start_timestamp.map(HistoryTimestamp::to_millis),
                ":command_line": entry.command_line,
                ":session_id": entry.session_id.map(|e| e.0),
                ":hostname": entry.hostname,
                ":cwd": entry.cwd,
                ":duration_ms": entry.duration.map(|e| e.as_millis() as i64),
                ":exit_status": entry.exit_status,
                ":more_info": more_info_serialized,
            },
            |row| row.get(0),
        )
        .map_err(map_sqlite_err)?;
    entry.id = Some(HistoryItemId::new(ret));
    Ok(entry)
}

impl History for SqliteBackedHistory {
    fn save(&mut self, entry: HistoryItem) -> Result<HistoryItem> {
        self.save_with_extra(entry)
    }

    fn load(&self, id: HistoryItemId) -> Result<HistoryItem> {
        let entry = self
            .db
            .prepare("select * from history where id = :id")
            .map_err(map_sqlite_err)?
            .query_row(
                named_params! { ":id": id.0 },
                deserialize_history_item::<IgnoreAllExtraInfo>,
            )
            .map_err(map_sqlite_err)?;
        Ok(entry)
    }

    fn count(&self, mut query: SearchQuery) -> Result<i64> {
        // more_info_json is only evaluated by search_with_extra; ignore it here
        query.filter.more_info_json = None;
        // LIMIT on an aggregate query only limits the single output row, not the rows
        // being counted, so take it out of the SQL and clamp the result instead.
        let limit = query.limit.take().filter(|l| *l >= 0);
        let (query, params) = self.construct_query(&query, "coalesce(count(*), 0)");
        let params_borrow: Vec<(&str, &dyn ToSql)> =
            params.iter().map(|e| (e.0.as_str(), &*e.1)).collect();
        let result: i64 = self
            .db
            .prepare(&query)
            .map_err(map_sqlite_err)?
            .query_row(&params_borrow[..], |r| r.get(0))
            .map_err(map_sqlite_err)?;
        Ok(limit.map_or(result, |l| result.min(l)))
    }

    fn search(&self, mut query: SearchQuery) -> Result<Vec<HistoryItem>> {
        // more_info_json is only evaluated by search_with_extra; ignore it here
        query.filter.more_info_json = None;
        let (query, params) = self.construct_query(&query, "*");
        let params_borrow: Vec<(&str, &dyn ToSql)> =
            params.iter().map(|e| (e.0.as_str(), &*e.1)).collect();
        let results: Vec<HistoryItem> = self
            .db
            .prepare(&query)
            .map_err(map_sqlite_err)?
            .query_map(
                &params_borrow[..],
                deserialize_history_item::<IgnoreAllExtraInfo>,
            )
            .map_err(map_sqlite_err)?
            .collect::<rusqlite::Result<Vec<HistoryItem>>>()
            .map_err(map_sqlite_err)?;
        Ok(results)
    }

    fn update(
        &mut self,
        id: HistoryItemId,
        updater: &dyn Fn(HistoryItem) -> HistoryItem,
    ) -> Result<()> {
        // in theory this should run in a transaction
        let item = self.load(id)?;
        // `HistoryItem` here is always `HistoryItem<IgnoreAllExtraInfo>`, which cannot
        // carry a meaningful `more_info` value (it serializes to `null` regardless of
        // what was loaded). So this type-erased path updates every column except
        // `more_info`, leaving whatever a typed caller wrote via `save_with_extra`
        // intact. Callers that need to read/modify typed `more_info` should use
        // [`Self::update_with_extra`] instead.
        self.update_preserving_more_info(updater(item))
    }

    fn clear(&mut self) -> Result<()> {
        self.db
            .execute("delete from history", params![])
            .map_err(map_sqlite_err)?;

        // VACUUM to ensure that sensitive data is completely erased
        // instead of being marked as available for reuse
        self.db
            .execute("VACUUM", params![])
            .map_err(map_sqlite_err)?;

        Ok(())
    }

    fn delete(&mut self, h: HistoryItemId) -> Result<()> {
        let changed = self
            .db
            .execute("delete from history where id = ?", params![h.0])
            .map_err(map_sqlite_err)?;
        if changed == 0 {
            return Err(ReedlineError(ReedlineErrorVariants::HistoryDatabaseError(
                "Could not find item".to_string(),
            )));
        }
        Ok(())
    }

    fn sync(&mut self) -> std::io::Result<()> {
        // no-op (todo?)
        Ok(())
    }

    fn session(&self) -> Option<HistorySessionId> {
        self.session
    }
}

/// Opens `file` for reading only, and says whether it has a history table.
///
/// Even a reader of a WAL database needs the `-shm` file. Where SQLite cannot create it,
/// in a read-only directory or on a full filesystem, the database is opened as immutable
/// instead, which skips the shared memory and all locking. SQLite documents that mode as
/// unsafe for a file that changes underneath it, so it stays the last resort: a running
/// session keeps a `-shm` file around, and with one in place the first open succeeds.
/// An immutable open reads the main file only, which is the whole history after a clean
/// shutdown since that folds the WAL back into it.
fn open_read_only(file: &Path) -> rusqlite::Result<(Connection, bool)> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let has_history = |db: &Connection| {
        db.query_row(
            "select exists(select 1 from sqlite_master where type = 'table' and name = 'history')",
            params![],
            |r| r.get(0),
        )
    };

    let db = Connection::open_with_flags(file, flags)?;
    match has_history(&db) {
        Ok(has) => Ok((db, has)),
        Err(rusqlite::Error::SqliteFailure(err, _)) if cannot_set_up_shared_memory(&err) => {
            drop(db);
            let db = Connection::open_with_flags(
                immutable_uri(file),
                flags | OpenFlags::SQLITE_OPEN_URI,
            )?;
            let has = has_history(&db)?;
            Ok((db, has))
        }
        Err(err) => Err(err),
    }
}

/// Whether `err` says that the `-shm` file could not be created, sized or mapped.
fn cannot_set_up_shared_memory(err: &rusqlite::ffi::Error) -> bool {
    use rusqlite::ffi::{SQLITE_IOERR_SHMMAP, SQLITE_IOERR_SHMOPEN, SQLITE_IOERR_SHMSIZE};
    matches!(err.code, ErrorCode::ReadOnly | ErrorCode::CannotOpen)
        || matches!(
            err.extended_code,
            SQLITE_IOERR_SHMOPEN | SQLITE_IOERR_SHMSIZE | SQLITE_IOERR_SHMMAP
        )
}

/// The `file:` URI that opens `file` as immutable, percent-encoding everything that is
/// not a plain path character.
fn immutable_uri(file: &Path) -> String {
    let bytes = file.as_os_str().as_encoded_bytes();
    let mut uri = String::from("file:");
    // A Windows drive path becomes `file:/C:/...`.
    if cfg!(windows) && bytes.get(1) == Some(&b':') {
        uri.push('/');
    }
    for &byte in bytes {
        match byte {
            b'\\' if cfg!(windows) => uri.push('/'),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                uri.push(byte as char)
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri.push_str("?immutable=1");
    uri
}

fn map_sqlite_err(err: rusqlite::Error) -> ReedlineError {
    // TODO: better error mapping
    ReedlineError(ReedlineErrorVariants::HistoryDatabaseError(format!(
        "{err:?}"
    )))
}

fn map_json_err(err: serde_json::Error) -> ReedlineError {
    ReedlineError(ReedlineErrorVariants::HistoryDatabaseError(format!(
        "could not serialize more_info: {err}"
    )))
}

type BoxedNamedParams<'a> = Vec<(&'static str, Box<dyn ToSql + 'a>)>;
type OwnedNamedParams<'a> = Vec<(String, Box<dyn ToSql + 'a>)>;

impl SqliteBackedHistory {
    /// Creates a new history with an associated history file.
    ///
    ///
    /// **Side effects:** creates all nested directories to the file
    ///
    pub fn with_file(
        file: PathBuf,
        session: Option<HistorySessionId>,
        session_timestamp: Option<HistoryTimestamp>,
    ) -> Result<Self> {
        if let Some(base_dir) = file.parent() {
            std::fs::create_dir_all(base_dir).map_err(|e| {
                ReedlineError(ReedlineErrorVariants::HistoryDatabaseError(format!("{e}")))
            })?;
        }
        let db = Connection::open(&file).map_err(map_sqlite_err)?;
        Self::from_connection(db, session, session_timestamp)
    }
    /// Loads a history database without writing to it.
    ///
    /// Use this when [`SqliteBackedHistory::with_file`] fails because the database cannot
    /// be written, for example on a read-only or full filesystem. The entries of the file
    /// are copied into an in-memory database, so new entries and updates work as usual
    /// but are gone once the history is dropped.
    ///
    /// The history file itself is never modified, created, truncated or locked for
    /// writing. SQLite may create its `-wal` and `-shm` companion files beside it when the
    /// directory allows, as it does for any reader of a WAL database, and leaves them
    /// there.
    ///
    /// On a full filesystem SQLite cannot set up the `-shm` file, and the entries are
    /// read from the main database file alone. An empty `-wal` and a partial `-shm` file
    /// may be left beside it.
    ///
    /// A missing file, or one without a history table, loads as an empty history.
    pub fn with_file_read_only(
        file: PathBuf,
        session: Option<HistorySessionId>,
        session_timestamp: Option<HistoryTimestamp>,
    ) -> Result<Self> {
        let history = Self::from_connection(
            Connection::open_in_memory().map_err(map_sqlite_err)?,
            session,
            session_timestamp,
        )?;
        if !file.exists() {
            return Ok(history);
        }

        history.copy_entries_from(&file)?;
        Ok(history)
    }

    /// Copies every entry of the database `file` into this history, reading only.
    fn copy_entries_from(&self, file: &Path) -> Result<()> {
        let (source, has_history) = open_read_only(file).map_err(map_sqlite_err)?;
        if !has_history {
            return Ok(());
        }

        // Ids are copied too, so they stay the ones the file uses.
        const COLUMNS: &str = "id, command_line, start_timestamp, session_id, hostname, cwd, duration_ms, exit_status, more_info";
        let tx = self.db.unchecked_transaction().map_err(map_sqlite_err)?;
        {
            let mut select = source
                .prepare(&format!("select {COLUMNS} from history"))
                .map_err(map_sqlite_err)?;
            let mut insert = tx
                .prepare(&format!(
                    "insert into history ({COLUMNS}) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
                ))
                .map_err(map_sqlite_err)?;
            let mut rows = select.query(params![]).map_err(map_sqlite_err)?;
            while let Some(row) = rows.next().map_err(map_sqlite_err)? {
                let values = (0..9)
                    .map(|i| row.get::<_, Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(map_sqlite_err)?;
                insert
                    .execute(params_from_iter(values))
                    .map_err(map_sqlite_err)?;
            }
        }
        tx.commit().map_err(map_sqlite_err)
    }

    /// Creates a new history in memory
    pub fn in_memory() -> Result<Self> {
        Self::from_connection(
            Connection::open_in_memory().map_err(map_sqlite_err)?,
            None,
            None,
        )
    }
    /// initialize a new database / migrate an existing one
    fn from_connection(
        db: Connection,
        session: Option<HistorySessionId>,
        session_timestamp: Option<HistoryTimestamp>,
    ) -> Result<Self> {
        // https://phiresky.github.io/blog/2020/sqlite-performance-tuning/
        db.pragma_update(None, "journal_mode", "wal")
            .map_err(map_sqlite_err)?;
        db.pragma_update(None, "synchronous", "normal")
            .map_err(map_sqlite_err)?;
        db.pragma_update(None, "mmap_size", "1000000000")
            .map_err(map_sqlite_err)?;
        db.pragma_update(None, "foreign_keys", "on")
            .map_err(map_sqlite_err)?;
        db.pragma_update(None, "application_id", SQLITE_APPLICATION_ID)
            .map_err(map_sqlite_err)?;
        let db_version: i32 = db
            .query_row(
                "SELECT user_version FROM pragma_user_version",
                params![],
                |r| r.get(0),
            )
            .map_err(map_sqlite_err)?;
        if db_version != 0 {
            return Err(ReedlineError(ReedlineErrorVariants::HistoryDatabaseError(
                format!("Unknown database version {db_version}"),
            )));
        }
        db.execute_batch(
            "
        create table if not exists history (
            id integer primary key autoincrement,
            command_line text not null,
            start_timestamp integer,
            session_id integer,
            hostname text,
            cwd text,
            duration_ms integer,
            exit_status integer,
            more_info text
        ) strict;
        create index if not exists idx_history_time on history(start_timestamp);
        create index if not exists idx_history_cwd on history(cwd); -- suboptimal for many hosts
        create index if not exists idx_history_exit_status on history(exit_status);
        create index if not exists idx_history_cmd on history(command_line);
        create index if not exists idx_history_session on history(session_id);
        -- todo: better indexes
        ",
        )
        .map_err(map_sqlite_err)?;
        Ok(SqliteBackedHistory {
            db,
            session,
            session_timestamp,
        })
    }

    fn construct_query<'a>(
        &self,
        query: &'a SearchQuery,
        select_expression: &str,
    ) -> (String, OwnedNamedParams<'a>) {
        // TODO: this whole function could be done with less allocs
        let (is_asc, asc) = match query.direction {
            SearchDirection::Forward => (true, "asc"),
            SearchDirection::Backward => (false, "desc"),
        };
        let mut wheres = Vec::new();
        let mut params: BoxedNamedParams = Vec::new();
        if let Some(start) = query.start_time {
            wheres.push(if is_asc {
                "start_timestamp > :start_time"
            } else {
                "start_timestamp < :start_time"
            });
            params.push((":start_time", Box::new(start.to_millis())));
        }
        if let Some(end) = query.end_time {
            wheres.push(if is_asc {
                ":end_time >= start_timestamp"
            } else {
                ":end_time <= start_timestamp"
            });
            params.push((":end_time", Box::new(end.to_millis())));
        }
        if let Some(start) = query.start_id {
            wheres.push(if is_asc {
                "id > :start_id"
            } else {
                "id < :start_id"
            });
            params.push((":start_id", Box::new(start.0)));
        }
        if let Some(end) = query.end_id {
            wheres.push(if is_asc {
                ":end_id >= id"
            } else {
                ":end_id <= id"
            });
            params.push((":end_id", Box::new(end.0)));
        }
        let limit = match query.limit {
            Some(l) => {
                params.push((":limit", Box::new(l)));
                "limit :limit"
            }
            None => "",
        };
        if let Some(command_line) = &query.filter.command_line {
            match command_line {
                CommandLineSearch::Exact(e) => {
                    wheres.push("command_line == :command_line");
                    params.push((":command_line", Box::new(e)));
                }
                CommandLineSearch::Prefix(prefix) => {
                    wheres.push("instr(command_line, :command_line) == 1");
                    params.push((":command_line", Box::new(prefix)));
                }
                CommandLineSearch::Substring(cont) => {
                    wheres.push("instr(command_line, :command_line) >= 1");
                    params.push((":command_line", Box::new(cont)));
                }
            };
        }

        if let Some(str) = &query.filter.not_command_line {
            wheres.push("command_line != :not_cmd");
            params.push((":not_cmd", Box::new(str)));
        }
        if let Some(hostname) = &query.filter.hostname {
            wheres.push("hostname = :hostname");
            params.push((":hostname", Box::new(hostname)));
        }
        if let Some(cwd_exact) = &query.filter.cwd_exact {
            wheres.push("cwd = :cwd");
            params.push((":cwd", Box::new(cwd_exact)));
        }
        if let Some(cwd_prefix) = &query.filter.cwd_prefix {
            wheres.push("instr(cwd, :cwd_like) == 1");
            params.push((":cwd_like", Box::new(cwd_prefix)));
        }
        if let Some(exit_successful) = query.filter.exit_successful {
            if exit_successful {
                wheres.push("exit_status = 0");
            } else {
                wheres.push("exit_status != 0");
            }
        }
        if let (Some(session_id), Some(session_timestamp)) =
            (query.filter.session, self.session_timestamp)
        {
            // Filter so that we get rows:
            // - that have the same session_id, or
            // - were executed before our session started, or
            // - have neither a session_id nor a start_timestamp (e.g. imported
            //   from plaintext history)
            wheres.push(
                "(session_id = :session_id OR start_timestamp < :session_timestamp \
                 OR (session_id IS NULL AND start_timestamp IS NULL))",
            );
            params.push((":session_id", Box::new(session_id)));
            params.push((
                ":session_timestamp",
                Box::new(session_timestamp.to_millis()),
            ));
        }

        // Build WHERE string, appending dynamic json_type/json_extract conditions last.
        // Each JsonFilterValue variant generates type-precise SQL so that JSON booleans,
        // integers, and strings cannot collide with each other.
        // Dynamic parameter names (":json_path_N", ":json_val_N") are stored separately
        // since they cannot be &'static str.
        let mut where_string = wheres.join(" and ");
        let mut json_params: Vec<(String, Box<dyn ToSql + 'a>)> = Vec::new();
        if let Some(filters) = &query.filter.more_info_json {
            for (i, (path, value)) in filters.iter().enumerate() {
                if !where_string.is_empty() {
                    where_string.push_str(" and ");
                }
                match value {
                    JsonFilterValue::Null => {
                        where_string
                            .push_str(&format!("json_type(more_info, :json_path_{i}) = 'null'"));
                    }
                    JsonFilterValue::Bool(b) => {
                        let type_str = if *b { "true" } else { "false" };
                        where_string.push_str(&format!(
                            "json_type(more_info, :json_path_{i}) = '{type_str}'"
                        ));
                    }
                    JsonFilterValue::Integer(n) => {
                        where_string.push_str(&format!(
                            "json_type(more_info, :json_path_{i}) = 'integer' \
                             AND json_extract(more_info, :json_path_{i}) = :json_val_{i}"
                        ));
                        json_params.push((format!(":json_val_{i}"), Box::new(*n)));
                    }
                    JsonFilterValue::Real(f) => {
                        where_string.push_str(&format!(
                            "json_type(more_info, :json_path_{i}) = 'real' \
                             AND json_extract(more_info, :json_path_{i}) = :json_val_{i}",
                        ));
                        json_params.push((format!(":json_val_{i}"), Box::new(*f)));
                    }
                    JsonFilterValue::Text(s) => {
                        where_string.push_str(&format!(
                            "json_type(more_info, :json_path_{i}) = 'text' \
                             AND json_extract(more_info, :json_path_{i}) = :json_val_{i}",
                        ));
                        json_params.push((format!(":json_val_{i}"), Box::new(s.clone())));
                    }
                }
                json_params.push((format!(":json_path_{i}"), Box::new(path.clone())));
            }
        }
        if where_string.is_empty() {
            where_string = "true".to_string();
        }
        let query = format!(
            "SELECT {select_expression} \
             FROM history \
             WHERE ({where_string}) \
             ORDER BY id {asc} \
             {limit}"
        );
        let mut all_params: OwnedNamedParams = params
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        all_params.extend(json_params);
        (query, all_params)
    }

    /// Save a history item with typed `more_info`.
    ///
    /// Unlike [`History::save`], this method preserves the full `more_info` type `E`
    /// by serializing it to JSON and storing it in the `more_info` column.
    ///
    /// Note: this method is specific to [`SqliteBackedHistory`]. The [`History`] trait
    /// methods use [`IgnoreAllExtraInfo`] and do not roundtrip custom `more_info`.
    pub fn save_with_extra<E: HistoryItemExtraInfo>(
        &mut self,
        entry: HistoryItem<E>,
    ) -> Result<HistoryItem<E>> {
        save_with_extra_conn(&self.db, entry)
    }

    /// Load a history item by ID with typed `more_info`.
    ///
    /// Unlike [`History::load`], this method deserializes `more_info` into the concrete
    /// type `E` instead of discarding it.
    ///
    /// Note: this method is specific to [`SqliteBackedHistory`]. The [`History`] trait
    /// methods use [`IgnoreAllExtraInfo`] and do not roundtrip custom `more_info`.
    pub fn load_with_extra<E: HistoryItemExtraInfo>(
        &self,
        id: HistoryItemId,
    ) -> Result<HistoryItem<E>> {
        load_with_extra_conn(&self.db, id)
    }

    /// Update every column of an existing row except `more_info`, leaving it as-is.
    ///
    /// Used by the type-erased [`History::update`], which cannot express a meaningful
    /// change to `more_info` (see its implementation for why).
    fn update_preserving_more_info(&mut self, entry: HistoryItem) -> Result<()> {
        let changed = self
            .db
            .prepare(
                "update history set
                    start_timestamp = :start_timestamp,
                    command_line = :command_line,
                    session_id = :session_id,
                    hostname = :hostname,
                    cwd = :cwd,
                    duration_ms = :duration_ms,
                    exit_status = :exit_status
                 where id = :id",
            )
            .map_err(map_sqlite_err)?
            .execute(named_params! {
                ":id": entry.id.map(|id| id.0),
                ":start_timestamp": entry.start_timestamp.map(HistoryTimestamp::to_millis),
                ":command_line": entry.command_line,
                ":session_id": entry.session_id.map(|e| e.0),
                ":hostname": entry.hostname,
                ":cwd": entry.cwd,
                ":duration_ms": entry.duration.map(|e| e.as_millis() as i64),
                ":exit_status": entry.exit_status,
            })
            .map_err(map_sqlite_err)?;
        if changed == 0 {
            return Err(ReedlineError(ReedlineErrorVariants::HistoryDatabaseError(
                "Could not find item".to_string(),
            )));
        }
        Ok(())
    }

    /// Update a history item atomically while preserving typed `more_info`.
    ///
    /// Unlike [`History::update`], this loads and saves through [`Self::load_with_extra`]
    /// and [`Self::save_with_extra`], so `updater` can read and change the typed
    /// `more_info` and have the change persisted.
    ///
    /// Note: this method is specific to [`SqliteBackedHistory`]. It is not part of the
    /// [`History`] trait and so is unavailable through `&dyn History`.
    pub fn update_with_extra<E: HistoryItemExtraInfo>(
        &mut self,
        id: HistoryItemId,
        updater: &dyn Fn(HistoryItem<E>) -> HistoryItem<E>,
    ) -> Result<()> {
        // `Immediate` acquires the write lock up front, so no other connection can
        // interleave a write between the load and the save below.
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite_err)?;
        let item = load_with_extra_conn::<E>(&tx, id)?;
        save_with_extra_conn(&tx, updater(item))?;
        tx.commit().map_err(map_sqlite_err)?;
        Ok(())
    }

    /// Search history items with typed `more_info`.
    ///
    /// Unlike [`History::search`], this method deserializes `more_info` into the concrete
    /// type `E`. It also evaluates [`SearchFilter::more_info_json`] conditions using
    /// SQLite's `json_extract()`.
    ///
    /// Note: this method is specific to [`SqliteBackedHistory`]. The [`History`] trait
    /// methods use [`IgnoreAllExtraInfo`] and ignore [`SearchFilter::more_info_json`].
    ///
    /// [`SearchFilter::more_info_json`]: crate::SearchFilter::more_info_json
    pub fn search_with_extra<E: HistoryItemExtraInfo>(
        &self,
        query: SearchQuery,
    ) -> Result<Vec<HistoryItem<E>>> {
        let (sql, params) = self.construct_query(&query, "*");
        let params_borrow: Vec<(&str, &dyn ToSql)> =
            params.iter().map(|e| (e.0.as_str(), &*e.1)).collect();
        self.db
            .prepare(&sql)
            .map_err(map_sqlite_err)?
            .query_map(&params_borrow[..], deserialize_history_item::<E>)
            .map_err(map_sqlite_err)?
            .collect::<rusqlite::Result<Vec<HistoryItem<E>>>>()
            .map_err(map_sqlite_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::base::{JsonFilterValue, SearchDirection, SearchFilter};
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    struct TestExtra {
        meta_command: bool,
        tag: String,
        count: i64,
    }
    impl HistoryItemExtraInfo for TestExtra {}

    /// Another program may have written any value the column types allow.
    #[test]
    fn rows_out_of_range_do_not_panic() {
        let mut history = SqliteBackedHistory::in_memory().unwrap();
        for n in [i64::MIN, -1, i64::MAX] {
            history
                .db
                .execute(
                    "insert into history values (?1, 'ls', ?1, ?1, null, null, ?1, ?1, '[')",
                    [n],
                )
                .unwrap();
            assert!(
                history.load(HistoryItemId::new(n)).is_err(),
                "broken more_info"
            );
            history
                .db
                .execute("update history set more_info = null", [])
                .unwrap();
            let item = history.load(HistoryItemId::new(n)).unwrap();
            assert_eq!(item.start_timestamp, Some(HistoryTimestamp::from_millis(n)));
            history.save(item).unwrap();
        }
        // No id is left above the last one.
        assert!(history.save(HistoryItem::from_command_line("x")).is_err());
        history
            .db
            .execute("update history set command_line = cast(x'ff' as text)", [])
            .unwrap();
        let everything = || SearchQuery::everything(SearchDirection::Backward, None);
        assert!(history.search(everything()).is_err());
        assert_eq!(history.count(everything()).unwrap(), 3);
    }

    fn item_with_extra(cmd: &str, extra: TestExtra) -> HistoryItem<TestExtra> {
        HistoryItem {
            id: None,
            start_timestamp: None,
            command_line: cmd.to_string(),
            session_id: None,
            hostname: None,
            cwd: None,
            duration: None,
            exit_status: None,
            more_info: Some(extra),
        }
    }

    fn item_no_extra(cmd: &str) -> HistoryItem<TestExtra> {
        HistoryItem {
            id: None,
            start_timestamp: None,
            command_line: cmd.to_string(),
            session_id: None,
            hostname: None,
            cwd: None,
            duration: None,
            exit_status: None,
            more_info: None,
        }
    }

    #[cfg(feature = "_sqlite")]
    #[test]
    fn search_by_time_range_uses_existing_column() -> crate::Result<()> {
        use crate::history::base::SearchQuery;

        let mut db = SqliteBackedHistory::in_memory()?;
        for (cmd, secs) in [("early", 100), ("middle", 200), ("late", 300)] {
            let mut item = HistoryItem::from_command_line(cmd);
            item.start_timestamp = Some(HistoryTimestamp::from_millis(secs * 1000));
            db.save(item)?;
        }

        let query = || SearchQuery {
            start_time: Some(HistoryTimestamp::from_millis(150 * 1000)),
            end_time: Some(HistoryTimestamp::from_millis(250 * 1000)),
            ..SearchQuery::everything(SearchDirection::Forward, None)
        };
        let found: Vec<String> = db
            .search(query())?
            .into_iter()
            .map(|i| i.command_line)
            .collect();
        assert_eq!(found, vec!["middle".to_string()]);
        assert_eq!(db.count(query())?, 1);
        Ok(())
    }

    #[cfg(feature = "_sqlite")]
    #[test]
    fn session_isolation_includes_untagged_entries() -> crate::Result<()> {
        let own_session = HistorySessionId::new(1);
        let other_session = HistorySessionId::new(2);
        let mut db = SqliteBackedHistory::from_connection(
            Connection::open_in_memory().map_err(map_sqlite_err)?,
            Some(own_session),
            Some(HistoryTimestamp::from_millis(100)),
        )?;

        for (cmd, millis, session_id) in [
            ("imported", None, None),
            ("earlier_other", Some(50), Some(other_session)),
            ("earlier_shared", Some(80), None),
            ("at_start_other", Some(100), Some(other_session)),
            ("concurrent_other", Some(110), Some(other_session)),
            ("concurrent_other_no_ts", None, Some(other_session)),
            ("concurrent_shared", Some(120), None),
            ("own_no_ts", None, Some(own_session)),
            ("own_after_start", Some(130), Some(own_session)),
        ] {
            let mut item = HistoryItem::from_command_line(cmd);
            item.start_timestamp = millis.map(HistoryTimestamp::from_millis);
            item.session_id = session_id;
            db.save(item)?;
        }

        let query = || SearchQuery::everything(SearchDirection::Forward, Some(own_session));
        let found: Vec<String> = db
            .search(query())?
            .into_iter()
            .map(|i| i.command_line)
            .collect();
        assert_eq!(
            found,
            vec![
                "imported",
                "earlier_other",
                "earlier_shared",
                "own_no_ts",
                "own_after_start",
            ]
        );
        assert_eq!(db.count(query())?, 5);

        // Verify the parenthesized OR predicate composes properly with other filters.
        let prefix_query = |prefix: &str| SearchQuery {
            filter: SearchFilter::from_text_search(
                CommandLineSearch::Prefix(prefix.to_string()),
                Some(own_session),
            ),
            ..SearchQuery::everything(SearchDirection::Forward, Some(own_session))
        };
        let imported_only: Vec<String> = db
            .search(prefix_query("imp"))?
            .into_iter()
            .map(|i| i.command_line)
            .collect();
        assert_eq!(imported_only, vec!["imported"]);
        assert_eq!(db.count(prefix_query("concurrent"))?, 0);
        Ok(())
    }

    /// The column holds the millis as they are. `i64::MIN`/`MAX` lie outside
    /// any calendar crate's range, where reading back used to swap in "now".
    #[cfg(feature = "_sqlite")]
    #[rstest::rstest]
    #[case::pre_epoch(-86_400_000)]
    #[case::epoch(0)]
    #[case::recent(1_760_000_000_123)]
    #[case::min(i64::MIN)]
    #[case::max(i64::MAX)]
    fn start_timestamp_roundtrips(#[case] millis: i64) -> crate::Result<()> {
        let mut db = SqliteBackedHistory::in_memory()?;
        let mut item = HistoryItem::from_command_line("ls");
        item.start_timestamp = Some(HistoryTimestamp::from_millis(millis));
        let saved = db.save(item)?;

        let loaded = db.load(saved.id.unwrap())?;
        assert_eq!(
            loaded.start_timestamp,
            Some(HistoryTimestamp::from_millis(millis))
        );
        Ok(())
    }

    #[cfg(feature = "_sqlite")]
    #[test]
    fn search_by_cwd_prefix_is_literal_and_case_sensitive() -> crate::Result<()> {
        use crate::history::base::SearchQuery;

        let mut db = SqliteBackedHistory::in_memory()?;
        for (cmd, cwd) in [
            ("underscore", "/home/me/my_project"),
            ("dash", "/home/me/my-project"),
            ("upper", "/Home/Me/My_Project"),
            ("parent", "/home/me"),
        ] {
            let mut item = HistoryItem::from_command_line(cmd);
            item.cwd = Some(cwd.to_string());
            db.save(item)?;
        }

        let by_prefix = |prefix: &str| SearchQuery {
            filter: SearchFilter {
                cwd_prefix: Some(prefix.to_string()),
                ..SearchFilter::anything(None)
            },
            ..SearchQuery::everything(SearchDirection::Forward, None)
        };
        let found = |prefix: &str| -> crate::Result<Vec<String>> {
            Ok(db
                .search(by_prefix(prefix))?
                .into_iter()
                .map(|i| i.command_line)
                .collect())
        };

        // `_` is not a `LIKE` wildcard here, so `my-project` must not match.
        assert_eq!(found("/home/me/my_")?, vec!["underscore".to_string()]);
        // Matching is case sensitive, like the `command_line` filter.
        assert_eq!(found("/Home/Me")?, vec!["upper".to_string()]);
        // A plain prefix still catches the directory and everything below it.
        assert_eq!(
            found("/home/me")?,
            vec![
                "underscore".to_string(),
                "dash".to_string(),
                "parent".to_string()
            ]
        );
        assert_eq!(db.count(by_prefix("/home/me/my_"))?, 1);
        Ok(())
    }

    #[cfg(any(feature = "sqlite", feature = "sqlite-dynlib"))]
    #[test]
    fn save_and_load_with_extra() -> crate::Result<()> {
        let mut db = SqliteBackedHistory::in_memory()?;
        let item = item_with_extra(
            "ls -la",
            TestExtra {
                meta_command: false,
                tag: "test".into(),
                ..Default::default()
            },
        );
        let saved = db.save_with_extra(item.clone())?;
        assert!(saved.id.is_some());
        assert_eq!(saved.more_info, item.more_info);

        let loaded = db.load_with_extra::<TestExtra>(saved.id.unwrap())?;
        assert_eq!(loaded, saved);
        Ok(())
    }

    #[cfg(feature = "_sqlite")]
    #[test]
    fn save_with_extra_null_more_info_roundtrips() -> crate::Result<()> {
        let mut db = SqliteBackedHistory::in_memory()?;
        let item = item_no_extra("pwd");
        let saved = db.save_with_extra(item)?;
        assert!(saved.id.is_some());

        let loaded = db.load_with_extra::<TestExtra>(saved.id.unwrap())?;
        assert_eq!(loaded.more_info, None);
        Ok(())
    }

    #[cfg(feature = "_sqlite")]
    #[test]
    fn search_with_extra_more_info_json_matches() -> crate::Result<()> {
        let mut db = SqliteBackedHistory::in_memory()?;

        let saved_meta = db.save_with_extra(item_with_extra(
            ":help",
            TestExtra {
                meta_command: true,
                tag: "meta".into(),
                ..Default::default()
            },
        ))?;
        let saved_normal = db.save_with_extra(item_with_extra(
            "ls",
            TestExtra {
                meta_command: false,
                tag: "normal".into(),
                ..Default::default()
            },
        ))?;
        db.save_with_extra(item_no_extra("pwd"))?;

        let filter = SearchFilter {
            more_info_json: Some(vec![(
                "$.meta_command".to_string(),
                JsonFilterValue::Bool(true),
            )]),
            ..SearchFilter::anything(None)
        };
        let results = db.search_with_extra::<TestExtra>(SearchQuery {
            filter,
            ..SearchQuery::everything(SearchDirection::Forward, None)
        })?;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, saved_meta.id);

        let filter2 = SearchFilter {
            more_info_json: Some(vec![(
                "$.meta_command".to_string(),
                JsonFilterValue::Bool(false),
            )]),
            ..SearchFilter::anything(None)
        };
        let results2 = db.search_with_extra::<TestExtra>(SearchQuery {
            filter: filter2,
            ..SearchQuery::everything(SearchDirection::Forward, None)
        })?;

        // Only "ls" matches (meta_command: false); "pwd" with NULL more_info does not match
        assert_eq!(results2.len(), 1);
        assert_eq!(results2[0].id, saved_normal.id);
        Ok(())
    }

    #[cfg(feature = "_sqlite")]
    #[test]
    fn search_with_extra_null_more_info_not_matched() -> crate::Result<()> {
        let mut db = SqliteBackedHistory::in_memory()?;
        db.save_with_extra(item_no_extra("pwd"))?;

        let filter = SearchFilter {
            more_info_json: Some(vec![(
                "$.meta_command".to_string(),
                JsonFilterValue::Bool(true),
            )]),
            ..SearchFilter::anything(None)
        };
        let results = db.search_with_extra::<TestExtra>(SearchQuery {
            filter,
            ..SearchQuery::everything(SearchDirection::Forward, None)
        })?;

        assert_eq!(results, vec![]);
        Ok(())
    }

    /// Verify that Bool, Integer, and Text filters do not collide with each other
    /// even when the raw JSON bytes look similar (e.g. `true` vs `1` vs `"1"`).
    #[cfg(feature = "_sqlite")]
    #[test]
    fn json_filter_value_no_type_collisions() -> crate::Result<()> {
        let mut db = SqliteBackedHistory::in_memory()?;

        // Row A: meta_command=true (JSON boolean), count=1 (JSON integer), tag="1" (JSON string)
        db.save_with_extra(item_with_extra(
            "cmd_a",
            TestExtra {
                meta_command: true,
                tag: "1".into(),
                count: 1,
            },
        ))?;
        // Row B: meta_command=false, count=0, tag="true"
        db.save_with_extra(item_with_extra(
            "cmd_b",
            TestExtra {
                meta_command: false,
                tag: "true".into(),
                count: 0,
            },
        ))?;

        let search = |val: JsonFilterValue| -> crate::Result<usize> {
            let filter = SearchFilter {
                more_info_json: Some(vec![("$.meta_command".to_string(), val)]),
                ..SearchFilter::anything(None)
            };
            Ok(db
                .search_with_extra::<TestExtra>(SearchQuery {
                    filter,
                    ..SearchQuery::everything(SearchDirection::Forward, None)
                })?
                .len())
        };

        // Bool(true) must match only row A (meta_command: true), not integer 1 or string "1"
        assert_eq!(search(JsonFilterValue::Bool(true))?, 1);
        // Bool(false) must match only row B (meta_command: false)
        assert_eq!(search(JsonFilterValue::Bool(false))?, 1);
        // Integer(1) must not match the boolean true in meta_command
        assert_eq!(
            search(JsonFilterValue::Integer(1))?,
            0,
            "Integer(1) must not match JSON boolean true"
        );
        // Text("true") must not match the boolean true in meta_command
        assert_eq!(
            search(JsonFilterValue::Text("true".into()))?,
            0,
            r#"Text("true") must not match JSON boolean true"#
        );

        let search_count = |val: JsonFilterValue| -> crate::Result<usize> {
            let filter = SearchFilter {
                more_info_json: Some(vec![("$.count".to_string(), val)]),
                ..SearchFilter::anything(None)
            };
            Ok(db
                .search_with_extra::<TestExtra>(SearchQuery {
                    filter,
                    ..SearchQuery::everything(SearchDirection::Forward, None)
                })?
                .len())
        };

        // Integer(1) must match row A (count: 1) but not row B (count: 0)
        assert_eq!(search_count(JsonFilterValue::Integer(1))?, 1);
        // Bool(true) must not match integer 1 in count
        assert_eq!(
            search_count(JsonFilterValue::Bool(true))?,
            0,
            "Bool(true) must not match JSON integer 1"
        );
        // Text("1") must not match JSON integer 1
        assert_eq!(
            search_count(JsonFilterValue::Text("1".into()))?,
            0,
            r#"Text("1") must not match JSON integer 1"#
        );

        let search_tag = |val: JsonFilterValue| -> crate::Result<usize> {
            let filter = SearchFilter {
                more_info_json: Some(vec![("$.tag".to_string(), val)]),
                ..SearchFilter::anything(None)
            };
            Ok(db
                .search_with_extra::<TestExtra>(SearchQuery {
                    filter,
                    ..SearchQuery::everything(SearchDirection::Forward, None)
                })?
                .len())
        };

        // Text("1") must match row A (tag: "1") but not row B (tag: "true")
        assert_eq!(search_tag(JsonFilterValue::Text("1".into()))?, 1);
        // Text("true") must match row B (tag: "true") but not row A
        assert_eq!(search_tag(JsonFilterValue::Text("true".into()))?, 1);
        // Bool(true) must not match the string "true" in tag
        assert_eq!(
            search_tag(JsonFilterValue::Bool(true))?,
            0,
            r#"Bool(true) must not match JSON string "true""#
        );
        // Integer(1) must not match the string "1" in tag
        assert_eq!(
            search_tag(JsonFilterValue::Integer(1))?,
            0,
            r#"Integer(1) must not match JSON string "1""#
        );

        Ok(())
    }

    /// Verify that Real(f) does not collide with Integer values stored at the same path.
    #[cfg(feature = "_sqlite")]
    #[test]
    fn json_filter_value_real_vs_integer() -> crate::Result<()> {
        // Two structs so we can store the same path ($.score) as either real or integer.
        #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
        struct WithRealScore {
            score: f64,
        }
        impl HistoryItemExtraInfo for WithRealScore {}

        #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
        struct WithIntScore {
            score: i64,
        }
        impl HistoryItemExtraInfo for WithIntScore {}

        let mut db = SqliteBackedHistory::in_memory()?;
        let make_real = |cmd: &str, score: f64| HistoryItem {
            id: None,
            start_timestamp: None,
            command_line: cmd.to_string(),
            session_id: None,
            hostname: None,
            cwd: None,
            duration: None,
            exit_status: None,
            more_info: Some(WithRealScore { score }),
        };
        let make_int = |cmd: &str, score: i64| HistoryItem {
            id: None,
            start_timestamp: None,
            command_line: cmd.to_string(),
            session_id: None,
            hostname: None,
            cwd: None,
            duration: None,
            exit_status: None,
            more_info: Some(WithIntScore { score }),
        };
        // Row A: $.score = 1.5 (JSON real)
        db.save_with_extra(make_real("real_a", 1.5))?;
        // Row B: $.score = 1.0 (JSON real — serde_json always emits decimal point for f64)
        db.save_with_extra(make_real("real_b", 1.0))?;
        // Row C: $.score = 1 (JSON integer — stored via i64 struct)
        db.save_with_extra(make_int("int_c", 1))?;

        let search_score = |val: JsonFilterValue| -> crate::Result<Vec<String>> {
            let filter = SearchFilter {
                more_info_json: Some(vec![("$.score".to_string(), val)]),
                ..SearchFilter::anything(None)
            };
            Ok(db
                .search_with_extra::<WithRealScore>(SearchQuery {
                    filter,
                    ..SearchQuery::everything(SearchDirection::Forward, None)
                })?
                .into_iter()
                .map(|h| h.command_line)
                .collect())
        };

        // Real(1.5) matches only real_a
        assert_eq!(search_score(JsonFilterValue::Real(1.5))?, vec!["real_a"]);
        // Real(1.0) matches real_b but NOT int_c (json_type for int_c is 'integer', not 'real')
        assert_eq!(search_score(JsonFilterValue::Real(1.0))?, vec!["real_b"]);
        // Integer(1) matches int_c but NOT real_a or real_b
        assert_eq!(
            search_score(JsonFilterValue::Integer(1))?,
            vec!["int_c"],
            "Integer(1) must match JSON integer 1 but not JSON reals"
        );

        Ok(())
    }

    /// Verify that Null matches JSON null at a path but not SQL-NULL more_info
    /// or a path that is simply absent from the JSON object.
    #[cfg(feature = "_sqlite")]
    #[test]
    fn json_filter_value_null_vs_missing_path() -> crate::Result<()> {
        #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
        struct WithOptVal {
            val: Option<i64>,
        }
        impl HistoryItemExtraInfo for WithOptVal {}

        // A separate struct without a `val` field to produce JSON that omits $.val entirely.
        #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
        struct WithoutVal {
            other: String,
        }
        impl HistoryItemExtraInfo for WithoutVal {}

        let mut db = SqliteBackedHistory::in_memory()?;
        let make_opt = |cmd: &str, val: Option<i64>| HistoryItem {
            id: None,
            start_timestamp: None,
            command_line: cmd.to_string(),
            session_id: None,
            hostname: None,
            cwd: None,
            duration: None,
            exit_status: None,
            more_info: Some(WithOptVal { val }),
        };
        // Row A: val=null in JSON  (serde serializes None as JSON null)
        db.save_with_extra(make_opt("null_row", None))?;
        // Row B: val=42 in JSON
        db.save_with_extra(make_opt("int_row", Some(42)))?;
        // Row C: SQL NULL more_info — $.val is absent because more_info IS NULL
        db.save_with_extra::<WithOptVal>(HistoryItem {
            id: None,
            start_timestamp: None,
            command_line: "sql_null_row".to_string(),
            session_id: None,
            hostname: None,
            cwd: None,
            duration: None,
            exit_status: None,
            more_info: None,
        })?;
        // Row D: non-null JSON that simply has no `val` key — $.val path is missing
        db.save_with_extra(HistoryItem {
            id: None,
            start_timestamp: None,
            command_line: "missing_path_row".to_string(),
            session_id: None,
            hostname: None,
            cwd: None,
            duration: None,
            exit_status: None,
            more_info: Some(WithoutVal { other: "x".into() }),
        })?;

        let search_val = |val: JsonFilterValue| -> crate::Result<Vec<String>> {
            let filter = SearchFilter {
                more_info_json: Some(vec![("$.val".to_string(), val)]),
                ..SearchFilter::anything(None)
            };
            Ok(db
                .search_with_extra::<WithOptVal>(SearchQuery {
                    filter,
                    ..SearchQuery::everything(SearchDirection::Forward, None)
                })?
                .into_iter()
                .map(|h| h.command_line)
                .collect())
        };

        // Null matches row A (json_type = 'null') only; rows B, C, and D are excluded
        assert_eq!(search_val(JsonFilterValue::Null)?, vec!["null_row"]);
        // Integer(42) matches row B only
        assert_eq!(search_val(JsonFilterValue::Integer(42))?, vec!["int_row"]);

        Ok(())
    }

    #[cfg(feature = "_sqlite")]
    #[test]
    fn typed_and_untyped_interop() -> crate::Result<()> {
        let mut db = SqliteBackedHistory::in_memory()?;
        let item = item_with_extra(
            ":cd /tmp",
            TestExtra {
                meta_command: true,
                ..Default::default()
            },
        );
        let saved = db.save_with_extra(item)?;

        // Load as untyped (IgnoreAllExtraInfo): more_info column is non-NULL but deserialized
        // as Some(IgnoreAllExtraInfo) since IgnoreAllExtraInfo accepts any JSON value
        let untyped = db.load(saved.id.unwrap())?;
        assert_eq!(untyped.command_line, ":cd /tmp");
        assert_eq!(untyped.more_info, Some(IgnoreAllExtraInfo));
        Ok(())
    }

    #[cfg(feature = "_sqlite")]
    #[test]
    fn trait_update_preserves_typed_more_info() -> crate::Result<()> {
        let mut db = SqliteBackedHistory::in_memory()?;
        let saved = db.save_with_extra(item_with_extra(
            "cmd",
            TestExtra {
                meta_command: true,
                tag: "keep-me".into(),
                count: 7,
            },
        ))?;
        let id = saved.id.unwrap();

        // Go through the type-erased `History::update`, e.g. as
        // `Reedline::update_last_command_context` does for post-command bookkeeping.
        History::update(&mut db, id, &|mut e| {
            e.exit_status = Some(0);
            e
        })?;

        let reloaded = db.load_with_extra::<TestExtra>(id)?;
        assert_eq!(reloaded.exit_status, Some(0));
        assert_eq!(
            reloaded.more_info,
            Some(TestExtra {
                meta_command: true,
                tag: "keep-me".into(),
                count: 7,
            })
        );
        Ok(())
    }

    #[cfg(feature = "_sqlite")]
    #[test]
    fn trait_update_missing_id_errors() {
        let mut db = SqliteBackedHistory::in_memory().unwrap();
        let result = History::update(&mut db, HistoryItemId::new(999), &|e| e);
        assert!(result.is_err());
    }

    #[cfg(feature = "_sqlite")]
    #[test]
    fn update_with_extra_modifies_typed_more_info() -> crate::Result<()> {
        let mut db = SqliteBackedHistory::in_memory()?;
        let saved = db.save_with_extra(item_with_extra(
            "cmd",
            TestExtra {
                meta_command: false,
                tag: "before".into(),
                count: 1,
            },
        ))?;
        let id = saved.id.unwrap();

        db.update_with_extra::<TestExtra>(id, &|mut e| {
            if let Some(extra) = e.more_info.as_mut() {
                extra.tag = "after".into();
                extra.count += 1;
            }
            e
        })?;

        let reloaded = db.load_with_extra::<TestExtra>(id)?;
        assert_eq!(
            reloaded.more_info,
            Some(TestExtra {
                meta_command: false,
                tag: "after".into(),
                count: 2,
            })
        );
        Ok(())
    }

    /// `?`, `%` and `#` mean something in a URI, so the immutable fallback has to escape
    /// them to open the right file. Windows does not allow `?` in file names.
    #[cfg(unix)]
    #[test]
    fn immutable_uri_escapes_the_path() -> crate::Result<()> {
        let tmp = tempfile::tempdir().unwrap();
        let histfile = tmp.path().join("odd ?name%2#.db");
        let mut history = SqliteBackedHistory::with_file(histfile.clone(), None, None)?;
        history.save(HistoryItem::from_command_line("ls"))?;
        drop(history);

        let db = Connection::open_with_flags(
            immutable_uri(&histfile),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(map_sqlite_err)?;
        let count: i64 = db
            .query_row("select count(*) from history", params![], |r| r.get(0))
            .map_err(map_sqlite_err)?;
        assert_eq!(count, 1);
        Ok(())
    }

    /// While another session holds the database open, its newest entries may still sit in
    /// the WAL. A read-only history has to see them.
    #[test]
    fn read_only_history_sees_entries_in_the_wal() -> crate::Result<()> {
        let tmp = tempfile::tempdir().unwrap();
        let histfile = tmp.path().join("history.sqlite3");
        let mut writer = SqliteBackedHistory::with_file(histfile.clone(), None, None)?;
        writer.save(HistoryItem::from_command_line("ls"))?;
        assert!(tmp.path().join("history.sqlite3-wal").exists());

        let reader = SqliteBackedHistory::with_file_read_only(histfile, None, None)?;
        assert_eq!(reader.count_all()?, 1);
        drop(writer);
        Ok(())
    }

    /// A session that crashed leaves entries in the `-wal` file. Loading them must not
    /// fold them into the database, which is what a connection that could write does
    /// when it closes.
    #[test]
    fn read_only_history_does_not_checkpoint_a_leftover_wal() -> crate::Result<()> {
        let live = tempfile::tempdir().unwrap();
        let mut writer =
            SqliteBackedHistory::with_file(live.path().join("history.sqlite3"), None, None)?;
        writer.save(HistoryItem::from_command_line("ls"))?;

        // The files as a crash would leave them: copied while the writer is still open.
        let crashed = tempfile::tempdir().unwrap();
        for entry in std::fs::read_dir(live.path()).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), crashed.path().join(entry.file_name())).unwrap();
        }
        let histfile = crashed.path().join("history.sqlite3");
        let wal = crashed.path().join("history.sqlite3-wal");
        let before = (
            std::fs::read(&histfile).unwrap(),
            std::fs::read(&wal).unwrap(),
        );

        let mut reader = SqliteBackedHistory::with_file_read_only(histfile.clone(), None, None)?;
        assert_eq!(reader.count_all()?, 1);
        reader.save(HistoryItem::from_command_line("pwd"))?;
        drop(reader);

        let after = (
            std::fs::read(&histfile).unwrap(),
            std::fs::read(&wal).unwrap(),
        );
        assert!(before == after, "the database or its WAL changed");
        Ok(())
    }

    /// A full filesystem cannot size the `-shm` file, which SQLite reports as an I/O
    /// error rather than as a read-only database.
    #[test]
    fn shared_memory_errors_fall_back_to_immutable() {
        use rusqlite::ffi::{Error, SQLITE_IOERR_READ, SQLITE_IOERR_SHMSIZE, SQLITE_READONLY};
        assert!(cannot_set_up_shared_memory(&Error::new(
            SQLITE_IOERR_SHMSIZE
        )));
        assert!(cannot_set_up_shared_memory(&Error::new(SQLITE_READONLY)));
        assert!(!cannot_set_up_shared_memory(&Error::new(SQLITE_IOERR_READ)));
    }

    #[test]
    fn update_with_extra_blocks_concurrent_writer() -> crate::Result<()> {
        use std::cell::{Cell, RefCell};
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let histfile = tmp.path().join("history.sqlite3");

        let mut writer = SqliteBackedHistory::with_file(histfile.clone(), None, None)?;
        let saved = writer.save_with_extra(item_with_extra(
            "cmd",
            TestExtra {
                meta_command: false,
                tag: "before".into(),
                count: 1,
            },
        ))?;
        let id = saved.id.unwrap();

        // A second connection to the same file. Its busy timeout is set to 0 so a
        // lock conflict surfaces immediately as an error instead of blocking for
        // rusqlite's default 5-second busy handler, keeping this test fast.
        let other = SqliteBackedHistory::with_file(histfile, None, None)?;
        other
            .db
            .busy_timeout(Duration::from_millis(0))
            .map_err(map_sqlite_err)?;
        let other = RefCell::new(other);

        let concurrent_write_blocked = Cell::new(false);
        writer.update_with_extra::<TestExtra>(id, &|mut e| {
            // Runs while `writer`'s immediate transaction still holds the write
            // lock. Without it, this competing write would succeed.
            let result = other.borrow_mut().save_with_extra(item_with_extra(
                "competing",
                TestExtra {
                    meta_command: false,
                    tag: "concurrent".into(),
                    count: 0,
                },
            ));
            let is_locked_error =
                matches!(&result, Err(e) if e.to_string().contains("database is locked"));
            concurrent_write_blocked.set(is_locked_error);

            if let Some(extra) = e.more_info.as_mut() {
                extra.tag = "after".into();
                extra.count += 1;
            }
            e
        })?;

        assert!(
            concurrent_write_blocked.get(),
            "expected the competing writer to fail with a database-locked error while update_with_extra's immediate transaction was held"
        );

        let reloaded = writer.load_with_extra::<TestExtra>(id)?;
        assert_eq!(
            reloaded.more_info,
            Some(TestExtra {
                meta_command: false,
                tag: "after".into(),
                count: 2,
            })
        );
        Ok(())
    }
}

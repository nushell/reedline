use super::HistoryItemId;
use crate::{
    core_editor::LineBuffer, history::HistoryTimestamp, HistoryItem, HistorySessionId, Result,
};

/// Browsing modes for a [`History`]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HistoryNavigationQuery {
    /// `bash` style browsing through the history. Contained `LineBuffer` is used to store the state of manual entry before browsing through the history
    Normal(LineBuffer),
    /// Search for entries starting with a particular string.
    PrefixSearch(String),
    /// Full exact search for all entries containing a string.
    SubstringSearch(String),
    // Suffix Search
    // Fuzzy Search
}

/// Ways to search for a particular command line in the [`History`]
// todo: merge with [HistoryNavigationQuery]
pub enum CommandLineSearch {
    /// Command line starts with the same string
    Prefix(String),
    /// Command line contains the string
    Substring(String),
    /// Command line is the string.
    ///
    /// Useful to gather statistics
    Exact(String),
}

/// Defines how to traverse the history when executing a [`SearchQuery`]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SearchDirection {
    /// From the most recent entry backward
    Backward,
    /// From the least recent entry forward
    Forward,
}

/// A typed expected value for [`SearchFilter::more_info_json`] filters.
///
/// Each variant maps to a JSON scalar type and produces a type-precise SQL comparison
/// using `json_type()` to avoid collisions between JSON booleans, integers, and strings.
/// Arrays and objects are intentionally unsupported.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum JsonFilterValue {
    /// Match a JSON `null` at the given path.
    Null,
    /// Match a JSON boolean (`true` or `false`) at the given path.
    Bool(bool),
    /// Match a JSON integer at the given path. Does not match JSON `true`/`false` or strings.
    Integer(i64),
    /// Match a JSON floating-point number at the given path.
    Real(f64),
    /// Match a JSON string at the given path. Does not match numbers or booleans.
    Text(String),
}

/// Defines additional filters for querying the [`History`]
pub struct SearchFilter {
    /// Query for the command line content
    pub command_line: Option<CommandLineSearch>,
    /// Considered implementation detail for now
    pub(crate) not_command_line: Option<String>, // to skip the currently shown value in up-arrow navigation
    /// Filter based on the executing systems hostname
    pub hostname: Option<String>,
    /// Exact filter for the working directory
    pub cwd_exact: Option<String>,
    /// Prefix filter for the working directory
    pub cwd_prefix: Option<String>,
    /// Filter whether the command completed
    pub exit_successful: Option<bool>,
    /// Filter on the session id
    pub session: Option<HistorySessionId>,
    /// Filter by JSON path in the `more_info` column using SQLite's `json_type()` /
    /// `json_extract()`.
    ///
    /// Each entry is `(json_path, expected_value)`. The [`JsonFilterValue`] variant
    /// determines the exact SQL comparison used, preventing collisions between JSON
    /// booleans, integers, and strings (e.g. `Bool(true)` will not match integer `1`
    /// or string `"true"`).
    ///
    /// Rows where `more_info` is SQL `NULL` or the JSON path does not exist will not match.
    /// Only evaluated by `SqliteBackedHistory::search_with_extra` (`sqlite` feature);
    /// the non-typed [`History`] trait methods and
    /// [`crate::FileBackedHistory`] ignore this field.
    pub more_info_json: Option<Vec<(String, JsonFilterValue)>>,
}

impl SearchFilter {
    /// Create a search filter with a [`CommandLineSearch`]
    pub fn from_text_search(
        cmd: CommandLineSearch,
        session: Option<HistorySessionId>,
    ) -> SearchFilter {
        let mut s = SearchFilter::anything(session);
        s.command_line = Some(cmd);
        s
    }

    /// Create a search filter with a [`CommandLineSearch`] and `cwd`
    pub fn from_text_search_cwd(
        cwd: String,
        cmd: CommandLineSearch,
        session: Option<HistorySessionId>,
    ) -> SearchFilter {
        let mut s = SearchFilter::anything(session);
        s.command_line = Some(cmd);
        s.cwd_exact = Some(cwd);
        s
    }

    /// anything within this session
    pub fn anything(session: Option<HistorySessionId>) -> SearchFilter {
        SearchFilter {
            command_line: None,
            not_command_line: None,
            hostname: None,
            cwd_exact: None,
            cwd_prefix: None,
            exit_successful: None,
            session,
            more_info_json: None,
        }
    }
}

/// Query for search in the potentially rich [`History`]
pub struct SearchQuery {
    /// Direction to search in
    pub direction: SearchDirection,
    /// if given, only get results after/before this time (depending on direction)
    pub start_time: Option<HistoryTimestamp>,
    /// if given, only get results after/before this time (depending on direction)
    pub end_time: Option<HistoryTimestamp>,
    /// if given, only get results after/before this id, without the id itself (depending on direction)
    pub start_id: Option<HistoryItemId>,
    /// if given, only get results before/after this id, without the id itself (depending on direction)
    pub end_id: Option<HistoryItemId>,
    /// How many results to get
    pub limit: Option<i64>,
    /// Additional filters defined with [`SearchFilter`]
    pub filter: SearchFilter,
}

/// Currently `pub` ways to construct a query
impl SearchQuery {
    /// all that contain string in reverse chronological order
    pub fn all_that_contain_rev(contains: String) -> SearchQuery {
        SearchQuery {
            direction: SearchDirection::Backward,
            start_time: None,
            end_time: None,
            start_id: None,
            end_id: None,
            limit: None,
            filter: SearchFilter::from_text_search(CommandLineSearch::Substring(contains), None),
        }
    }

    /// Get the most recent entry matching [`SearchFilter`]
    pub const fn last_with_search(filter: SearchFilter) -> SearchQuery {
        SearchQuery {
            direction: SearchDirection::Backward,
            start_time: None,
            end_time: None,
            start_id: None,
            end_id: None,
            limit: Some(1),
            filter,
        }
    }

    /// Get the most recent entry starting with the `prefix`
    pub fn last_with_prefix(prefix: String, session: Option<HistorySessionId>) -> SearchQuery {
        SearchQuery::last_with_search(SearchFilter::from_text_search(
            CommandLineSearch::Prefix(prefix),
            session,
        ))
    }

    /// Get the most recent entry starting with the `prefix` and `cwd`
    pub fn last_with_prefix_and_cwd(
        prefix: String,
        cwd: String,
        session: Option<HistorySessionId>,
    ) -> SearchQuery {
        let prefix = CommandLineSearch::Prefix(prefix);
        SearchQuery::last_with_search(SearchFilter::from_text_search_cwd(cwd, prefix, session))
    }

    /// Query to get all entries in the given [`SearchDirection`]
    pub fn everything(
        direction: SearchDirection,
        session: Option<HistorySessionId>,
    ) -> SearchQuery {
        SearchQuery {
            direction,
            start_time: None,
            end_time: None,
            start_id: None,
            end_id: None,
            limit: None,
            filter: SearchFilter::anything(session),
        }
    }
}

/// Represents a history file or database
/// Data could be stored e.g. in a plain text file, in a `JSONL` file, in a `SQLite` database
pub trait History: Send {
    /// save a history item to the database
    /// if given id is None, a new id is created and set in the return value
    /// if given id is Some, the existing entry is updated
    fn save(&mut self, h: HistoryItem) -> Result<HistoryItem>;
    /// load a history item by its id
    fn load(&self, id: HistoryItemId) -> Result<HistoryItem>;

    /// count the results of a query
    fn count(&self, query: SearchQuery) -> Result<i64>;
    /// return the total number of history items
    fn count_all(&self) -> Result<i64> {
        self.count(SearchQuery::everything(SearchDirection::Forward, None))
    }
    /// return the results of a query
    fn search(&self, query: SearchQuery) -> Result<Vec<HistoryItem>>;

    /// update an item atomically
    fn update(
        &mut self,
        id: HistoryItemId,
        updater: &dyn Fn(HistoryItem) -> HistoryItem,
    ) -> Result<()>;
    /// delete all history items
    fn clear(&mut self) -> Result<()>;
    /// remove an item from this history
    fn delete(&mut self, h: HistoryItemId) -> Result<()>;
    /// ensure that this history is written to disk
    fn sync(&mut self) -> std::io::Result<()>;
    /// get the history session id
    fn session(&self) -> Option<HistorySessionId>;
}

#[cfg(test)]
mod test {
    use rstest::rstest;

    use crate::history::TestBackend;
    use crate::HistorySessionId;

    fn create_item(session: i64, cwd: &str, cmd: &str, exit_status: i64) -> HistoryItem {
        HistoryItem {
            id: None,
            start_timestamp: None,
            command_line: cmd.to_string(),
            session_id: Some(HistorySessionId::new(session)),
            hostname: Some("foohost".to_string()),
            cwd: Some(cwd.to_string()),
            duration: Some(Duration::from_millis(1000)),
            exit_status: Some(exit_status),
            more_info: None,
        }
    }
    use std::time::Duration;

    use super::*;
    fn create_filled_example_history(backend: TestBackend) -> Result<Box<dyn History>> {
        let mut history = backend.in_memory();
        history.save(create_item(1, "/home/me", "cd ~/Downloads", 0))?; // 1
        history.save(create_item(1, "/home/me/Downloads", "unzp foo.zip", 1))?; // 2
        history.save(create_item(1, "/home/me/Downloads", "unzip foo.zip", 0))?; // 3
        history.save(create_item(1, "/home/me/Downloads", "cd foo", 0))?; // 4
        history.save(create_item(1, "/home/me/Downloads/foo", "ls", 0))?; // 5
        history.save(create_item(1, "/home/me/Downloads/foo", "ls -alh", 0))?; // 6
        history.save(create_item(1, "/home/me/Downloads/foo", "cat x.txt", 0))?; // 7

        history.save(create_item(1, "/home/me", "cd /etc/nginx", 0))?; // 8
        history.save(create_item(1, "/etc/nginx", "ls -l", 0))?; // 9
        history.save(create_item(1, "/etc/nginx", "vim nginx.conf", 0))?; // 10
        history.save(create_item(1, "/etc/nginx", "vim htpasswd", 0))?; // 11
        history.save(create_item(1, "/etc/nginx", "cat nginx.conf", 0))?; // 12
        Ok(history)
    }

    /// File-backed history cannot update entries.
    #[cfg(feature = "_sqlite")]
    #[test]
    fn update_item() -> Result<()> {
        let mut history = create_filled_example_history(TestBackend::Sqlite)?;
        let id = HistoryItemId::new(2);
        let before = history.load(id)?;
        history.update(id, &|mut e| {
            e.exit_status = Some(1);
            e
        })?;
        let after = history.load(id)?;
        assert_eq!(
            after,
            HistoryItem {
                exit_status: Some(1),
                ..before
            }
        );
        Ok(())
    }

    fn search_returned(
        history: &dyn History,
        res: Vec<HistoryItem>,
        wanted: Vec<i64>,
    ) -> Result<()> {
        let wanted = wanted
            .iter()
            .map(|id| history.load(HistoryItemId::new(*id)))
            .collect::<Result<Vec<HistoryItem>>>()?;
        assert_eq!(res, wanted);
        Ok(())
    }

    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn count_all(#[case] backend: TestBackend) -> Result<()> {
        let history = create_filled_example_history(backend)?;
        assert_eq!(history.count_all()?, 12);
        Ok(())
    }

    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn count_respects_limit(#[case] backend: TestBackend) -> Result<()> {
        let history = create_filled_example_history(backend)?;
        for limit in [0_i64, 1, 2, 20] {
            let expected = limit.min(12);
            let count_query = SearchQuery {
                limit: Some(limit),
                ..SearchQuery::everything(SearchDirection::Forward, None)
            };
            let search_query = SearchQuery {
                limit: Some(limit),
                ..SearchQuery::everything(SearchDirection::Forward, None)
            };
            assert_eq!(history.count(count_query)?, expected);
            assert_eq!(history.search(search_query)?.len() as i64, expected);
        }
        Ok(())
    }

    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn get_latest(#[case] backend: TestBackend) -> Result<()> {
        let history = create_filled_example_history(backend)?;
        let res = history.search(SearchQuery::last_with_search(SearchFilter::anything(None)))?;

        search_returned(&*history, res, vec![12])?;
        Ok(())
    }

    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn get_earliest(#[case] backend: TestBackend) -> Result<()> {
        let history = create_filled_example_history(backend)?;
        let res = history.search(SearchQuery {
            limit: Some(1),
            ..SearchQuery::everything(SearchDirection::Forward, None)
        })?;
        search_returned(&*history, res, vec![1])?;
        Ok(())
    }

    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn search_prefix(#[case] backend: TestBackend) -> Result<()> {
        let history = create_filled_example_history(backend)?;
        let res = history.search(SearchQuery {
            filter: SearchFilter::from_text_search(
                CommandLineSearch::Prefix("ls ".to_string()),
                None,
            ),
            ..SearchQuery::everything(SearchDirection::Backward, None)
        })?;
        search_returned(&*history, res, vec![9, 6])?;

        Ok(())
    }

    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn search_prefix_is_case_sensitive(#[case] backend: TestBackend) -> Result<()> {
        // Basic prefix search should preserve case
        //
        // https://github.com/nushell/nushell/issues/10131
        let history = create_filled_example_history(backend)?;
        let res = history.search(SearchQuery {
            filter: SearchFilter::from_text_search(
                CommandLineSearch::Prefix("LS ".to_string()),
                None,
            ),
            ..SearchQuery::everything(SearchDirection::Backward, None)
        })?;
        search_returned(&*history, res, vec![])?;

        Ok(())
    }

    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn search_includes(#[case] backend: TestBackend) -> Result<()> {
        let history = create_filled_example_history(backend)?;
        let res = history.search(SearchQuery {
            filter: SearchFilter::from_text_search(
                CommandLineSearch::Substring("foo.zip".to_string()),
                None,
            ),
            ..SearchQuery::everything(SearchDirection::Forward, None)
        })?;
        search_returned(&*history, res, vec![2, 3])?;
        Ok(())
    }

    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn search_includes_limit(#[case] backend: TestBackend) -> Result<()> {
        let history = create_filled_example_history(backend)?;
        let res = history.search(SearchQuery {
            filter: SearchFilter::from_text_search(
                CommandLineSearch::Substring("c".to_string()),
                None,
            ),
            limit: Some(2),
            ..SearchQuery::everything(SearchDirection::Forward, None)
        })?;
        search_returned(&*history, res, vec![1, 4])?;

        Ok(())
    }

    /// `start_id` and `end_id` are ids, both exclusive, for either backend.
    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn search_between_ids_is_exclusive(#[case] backend: TestBackend) -> Result<()> {
        let history = create_filled_example_history(backend)?;
        let between = |direction, start_id, end_id| SearchQuery {
            start_id: Some(HistoryItemId::new(start_id)),
            end_id: Some(HistoryItemId::new(end_id)),
            ..SearchQuery::everything(direction, None)
        };
        search_returned(
            &*history,
            history.search(between(SearchDirection::Forward, 1, 4))?,
            vec![2, 3],
        )?;
        search_returned(
            &*history,
            history.search(between(SearchDirection::Backward, 4, 1))?,
            vec![3, 2],
        )?;
        Ok(())
    }

    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn clear_history(#[case] backend: TestBackend) -> Result<()> {
        let mut history = create_filled_example_history(backend)?;
        assert_ne!(history.count_all()?, 0);
        history.clear().unwrap();
        assert_eq!(history.count_all()?, 0);

        Ok(())
    }

    // test that clear() works as expected across multiple instances of History
    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn clear_history_with_backing_file(#[case] backend: TestBackend) -> Result<()> {
        let tmp = tempfile::tempdir().unwrap();
        let open_history = || backend.in_dir(tmp.path());

        // create history, add a few entries
        let mut history = open_history();
        history.save(create_item(1, "/home/me", "cd ~/Downloads", 0))?; // 1
        history.save(create_item(1, "/home/me/Downloads", "unzp foo.zip", 1))?; // 2
        assert_eq!(history.count_all()?, 2);
        drop(history);

        // open it again and clear it
        let mut history = open_history();
        assert_eq!(history.count_all()?, 2);
        history.clear().unwrap();
        assert_eq!(history.count_all()?, 0);
        drop(history);

        // open it once more and confirm that the cleared data is gone forever
        let history = open_history();
        assert_eq!(history.count_all()?, 0);

        Ok(())
    }

    /// Snapshot of every file in `dir` with its contents, to prove nothing was written.
    fn dir_contents(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let bytes = std::fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect();
        files.sort();
        files
    }

    /// Sets `dir` and the files in it read-only, or writable again.
    #[cfg(unix)]
    fn set_read_only(dir: &std::path::Path, read_only: bool) {
        use std::os::unix::fs::PermissionsExt;
        let (dir_mode, file_mode) = if read_only {
            (0o555, 0o444)
        } else {
            (0o755, 0o644)
        };
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(file_mode)).unwrap();
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(dir_mode)).unwrap();
    }

    /// The file `backend` keeps its history in, as [`TestBackend::in_dir`] names it.
    fn history_file(backend: TestBackend, dir: &std::path::Path) -> std::path::PathBuf {
        dir.join(match backend {
            TestBackend::File => "history.txt",
            #[cfg(feature = "_sqlite")]
            TestBackend::Sqlite => "history.db",
        })
    }

    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn read_only_history_never_writes(#[case] backend: TestBackend) -> Result<()> {
        let tmp = tempfile::tempdir().unwrap();
        let mut history = backend.in_dir(tmp.path());
        history.save(create_item(1, "/home/me", "cd ~/Downloads", 0))?;
        history.save(create_item(1, "/home/me/Downloads", "unzp foo.zip", 1))?;
        drop(history);

        #[cfg(unix)]
        set_read_only(tmp.path(), true);
        // Permissions do not hold back root, and on other platforms the directory stays
        // writable. SQLite may then put its companion files next to the database.
        let probe = tmp.path().join("probe");
        let writable = std::fs::write(&probe, "").is_ok();
        if writable {
            std::fs::remove_file(&probe).unwrap();
        }
        let before = dir_contents(tmp.path());
        let file_before = std::fs::read(history_file(backend, tmp.path())).unwrap();

        let mut history = backend.read_only_in_dir(tmp.path());
        assert_eq!(history.count_all()?, 2);
        history.save(create_item(1, "/home/me", "ls", 0))?;
        assert_eq!(history.count_all()?, 3);
        let _ = history.sync();
        drop(history);

        let file_after = std::fs::read(history_file(backend, tmp.path())).unwrap();
        assert!(file_before == file_after, "the history file changed");
        if !writable {
            assert_eq!(dir_contents(tmp.path()), before);
        }
        #[cfg(unix)]
        set_read_only(tmp.path(), false);

        // The entry saved while read-only lived in memory only.
        assert_eq!(backend.in_dir(tmp.path()).count_all()?, 2);
        Ok(())
    }

    /// In a directory that can be written nothing stops a stray write, so this is the
    /// test that tells "did not write" from "was not allowed to".
    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn read_only_history_leaves_a_writable_file_alone(#[case] backend: TestBackend) -> Result<()> {
        let tmp = tempfile::tempdir().unwrap();
        let mut history = backend.in_dir(tmp.path());
        history.save(create_item(1, "/home/me", "cd ~/Downloads", 0))?;
        drop(history);
        let file = history_file(backend, tmp.path());
        let before = dir_contents(tmp.path());
        let file_before = std::fs::read(&file).unwrap();

        let mut history = backend.read_only_in_dir(tmp.path());
        assert_eq!(history.count_all()?, 1);
        history.save(create_item(1, "/home/me", "ls", 0))?;
        let _ = history.sync();
        assert!(file_before == std::fs::read(&file).unwrap());
        drop(history);

        assert!(file_before == std::fs::read(&file).unwrap());
        // SQLite may leave its `-wal` and `-shm` files next to the database.
        if backend == TestBackend::File {
            assert_eq!(dir_contents(tmp.path()), before);
        }
        Ok(())
    }

    #[rstest]
    #[case::file(TestBackend::File)]
    #[cfg_attr(feature = "_sqlite", case::sqlite(TestBackend::Sqlite))]
    fn read_only_history_of_missing_file_is_empty(#[case] backend: TestBackend) -> Result<()> {
        let tmp = tempfile::tempdir().unwrap();
        let history = backend.read_only_in_dir(tmp.path());
        assert_eq!(history.count_all()?, 0);
        assert!(dir_contents(tmp.path()).is_empty());
        Ok(())
    }

    #[test]
    fn read_only_file_history_keeps_newest_entries() -> Result<()> {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("history.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();

        let history = crate::FileBackedHistory::with_file_read_only(2, path)?;
        let commands: Vec<_> = history
            .search(SearchQuery::everything(SearchDirection::Forward, None))?
            .into_iter()
            .map(|item| item.command_line)
            .collect();
        assert_eq!(commands, ["two", "three"]);
        Ok(())
    }

    #[test]
    fn history_size_zero() -> Result<()> {
        let mut history = crate::FileBackedHistory::new(0)?;
        history.save(create_item(1, "/home/me", "cd ~/Downloads", 0))?;
        assert_eq!(history.count_all()?, 0);
        let _ = history.sync();
        history.clear()?;
        drop(history);

        Ok(())
    }

    #[test]
    fn create_file_backed_history() {
        use crate::HISTORY_SIZE;

        assert!(crate::FileBackedHistory::new(usize::MAX).is_err());
        assert!(crate::FileBackedHistory::new(HISTORY_SIZE).is_ok());
    }
}

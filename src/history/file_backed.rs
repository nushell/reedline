use super::{
    base::CommandLineSearch, History, HistoryItem, HistoryItemId, SearchDirection, SearchQuery,
};
use crate::{
    result::{ReedlineError, ReedlineErrorVariants},
    HistorySessionId, Result,
};

use std::{
    collections::{HashSet, VecDeque},
    fs::OpenOptions,
    io::{BufRead, BufReader, BufWriter, Seek, SeekFrom, Write},
    path::PathBuf,
};

/// Default size of the [`FileBackedHistory`] used when calling [`FileBackedHistory::default()`]
pub const HISTORY_SIZE: usize = 1000;
pub(super) const NEWLINE_ESCAPE: &str = "<\\n>";

/// The id of the entry at `index`: its position in the history, from 1 as
/// sqlite counts.
fn id_of(index: usize) -> HistoryItemId {
    HistoryItemId::new(i64::try_from(index).map_or(i64::MAX, |index| index + 1))
}

/// The index of the entry `id` names, `None` for one below 1.
fn index_of(id: HistoryItemId) -> Option<usize> {
    usize::try_from(id.0.checked_sub(1)?).ok()
}

/// Stateful history that allows up/down-arrow browsing with an internal cursor.
///
/// Can optionally be associated with a newline separated history file using the [`FileBackedHistory::with_file()`] constructor.
/// Similar to bash's behavior without HISTTIMEFORMAT.
/// (See <https://www.gnu.org/software/bash/manual/html_node/Bash-History-Facilities.html>)
/// If the history is associated to a file all new changes within a given history capacity will be written to disk when History is dropped.
/// Each write takes an exclusive lock on the file so concurrent sessions do not interleave.
/// On a filesystem that cannot lock, such as NFS without a lock daemon, the write goes ahead unlocked.
///
/// An entry's id is its position in the history, from 1: with a file, its line among the
/// newest `capacity` lines that were loaded. Once the history holds `capacity` entries the
/// oldest one goes for each new one, and the ids of the rest move down by one, as the
/// file's lines do once it is synced. A reader that opens the file afresh numbers it the
/// same way.
#[derive(Debug)]
pub struct FileBackedHistory {
    capacity: usize,
    entries: VecDeque<String>,
    file: Option<PathBuf>,
    len_on_disk: usize, // Keep track what was previously written to disk
    session: Option<HistorySessionId>,
}

impl Default for FileBackedHistory {
    /// Creates an in-memory [`History`] with a maximal capacity of [`HISTORY_SIZE`].
    ///
    /// To create a [`History`] that is synchronized with a file use [`FileBackedHistory::with_file()`]
    fn default() -> Self {
        Self::new(HISTORY_SIZE).expect("HISTORY_SIZE is a valid capacity")
    }
}

/// The length of the backslash run when `s` starts with `<`, one or more
/// backslashes and `n>`, which is the shape of [`NEWLINE_ESCAPE`] and of its
/// escaped forms.
fn marker_backslashes(s: &str) -> Option<usize> {
    let rest = s.strip_prefix('<')?;
    let backslashes = rest.bytes().take_while(|b| *b == b'\\').count();
    (backslashes > 0 && rest[backslashes..].starts_with("n>")).then_some(backslashes)
}

/// Appends `<`, `backslashes` backslashes and `n>`.
fn push_marker(out: &mut String, backslashes: usize) {
    out.push('<');
    out.extend(std::iter::repeat_n('\\', backslashes));
    out.push_str("n>");
}

/// Puts an entry on one line: a newline becomes [`NEWLINE_ESCAPE`], and text
/// that already has that shape gains a backslash, so that a `<\n>` the user
/// typed is not read back as a line break.
fn encode_entry(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if c == '\n' {
            out.push_str(NEWLINE_ESCAPE);
            rest = &rest[1..];
        } else if let Some(backslashes) = marker_backslashes(rest) {
            push_marker(&mut out, backslashes + 1);
            rest = &rest[backslashes + 3..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// Reverses [`encode_entry`]. A marker with one backslash is a newline, one
/// with more loses a backslash. Files written before the escaping existed
/// read the same, except for a literal `<\\n>`, which they could store and
/// which now reads as `<\n>`.
fn decode_entry(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if let Some(backslashes) = marker_backslashes(rest) {
            if backslashes == 1 {
                out.push('\n');
            } else {
                push_marker(&mut out, backslashes - 1);
            }
            rest = &rest[backslashes + 3..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

impl History for FileBackedHistory {
    /// only saves a value if it's different than the last value
    fn save(&mut self, h: HistoryItem) -> Result<HistoryItem> {
        let entry = h.command_line;
        // Don't append if the preceding value is identical or the string empty
        let entry_id =
            if (self.entries.back() != Some(&entry)) && !entry.is_empty() && self.capacity > 0 {
                if self.entries.len() == self.capacity {
                    // History is "full", so we delete the oldest entry first,
                    // before adding a new one.
                    self.entries.pop_front();
                    self.len_on_disk = self.len_on_disk.saturating_sub(1);
                }
                self.entries.push_back(entry.to_string());
                Some(id_of(self.entries.len() - 1))
            } else {
                None
            };
        Ok(FileBackedHistory::construct_entry(entry_id, entry))
    }

    fn load(&self, id: HistoryItemId) -> Result<super::HistoryItem> {
        Ok(FileBackedHistory::construct_entry(
            Some(id),
            index_of(id)
                .and_then(|index| self.entries.get(index))
                .ok_or(ReedlineError(ReedlineErrorVariants::OtherHistoryError(
                    "Item does not exist",
                )))?
                .clone(),
        ))
    }

    fn count(&self, query: SearchQuery) -> Result<i64> {
        // todo: this could be done cheaper
        Ok(self.search(query)?.len() as i64)
    }

    fn search(&self, query: SearchQuery) -> Result<Vec<HistoryItem>> {
        if query.start_time.is_some() || query.end_time.is_some() {
            return Err(ReedlineError(
                ReedlineErrorVariants::HistoryFeatureUnsupported {
                    history: "FileBackedHistory",
                    feature: "filtering by time",
                },
            ));
        }

        if query.filter.hostname.is_some()
            || query.filter.cwd_exact.is_some()
            || query.filter.cwd_prefix.is_some()
            || query.filter.exit_successful.is_some()
        {
            return Err(ReedlineError(
                ReedlineErrorVariants::HistoryFeatureUnsupported {
                    history: "FileBackedHistory",
                    feature: "filtering by extra info",
                },
            ));
        }
        // The exclusive id bounds as indices into `entries`, one below the
        // ids. Signed: the index below the first entry is -1.
        let (min_index, max_index) = {
            let start = query.start_id.map(|e| e.0.saturating_sub(1));
            let end = query.end_id.map(|e| e.0.saturating_sub(1));
            if let SearchDirection::Backward = query.direction {
                (end, start)
            } else {
                (start, end)
            }
        };
        // add one to make it inclusive
        let min_index = min_index.map_or(0, |e| e.saturating_add(1).max(0));
        // subtract one to make it inclusive
        let max_index = max_index
            .map(|e| e.saturating_sub(1))
            .unwrap_or(self.entries.len() as i64 - 1);
        if max_index < min_index || max_index < 0 || min_index > self.entries.len() as i64 - 1 {
            return Ok(vec![]);
        }
        let intrinsic_limit = max_index - min_index + 1;
        let limit = if let Some(given_limit) = query.limit {
            std::cmp::min(intrinsic_limit, given_limit) as usize
        } else {
            intrinsic_limit as usize
        };
        let filter = |(idx, cmd): (usize, &String)| {
            if !match &query.filter.command_line {
                Some(CommandLineSearch::Prefix(p)) => cmd.starts_with(p),
                Some(CommandLineSearch::Substring(p)) => cmd.contains(p),
                Some(CommandLineSearch::Exact(p)) => cmd == p,
                None => true,
            } {
                return None;
            }
            if let Some(str) = &query.filter.not_command_line {
                if cmd == str {
                    return None;
                }
            }
            Some(FileBackedHistory::construct_entry(
                Some(id_of(idx)),
                cmd.to_string(), // todo: this copy might be a perf bottleneck
            ))
        };

        let iter = self
            .entries
            .iter()
            .enumerate()
            .skip(min_index as usize)
            .take(intrinsic_limit as usize);
        if let SearchDirection::Backward = query.direction {
            Ok(iter.rev().filter_map(filter).take(limit).collect())
        } else {
            Ok(iter.filter_map(filter).take(limit).collect())
        }
    }

    fn update(
        &mut self,
        _id: super::HistoryItemId,
        _updater: &dyn Fn(super::HistoryItem) -> super::HistoryItem,
    ) -> Result<()> {
        Err(ReedlineError(
            ReedlineErrorVariants::HistoryFeatureUnsupported {
                history: "FileBackedHistory",
                feature: "updating entries",
            },
        ))
    }

    fn clear(&mut self) -> Result<()> {
        self.entries.clear();
        self.len_on_disk = 0;

        if let Some(file) = &self.file {
            if let Err(err) = std::fs::remove_file(file) {
                return Err(ReedlineError(ReedlineErrorVariants::IOError(err)));
            }
        }

        Ok(())
    }

    fn delete(&mut self, _h: super::HistoryItemId) -> Result<()> {
        Err(ReedlineError(
            ReedlineErrorVariants::HistoryFeatureUnsupported {
                history: "FileBackedHistory",
                feature: "removing entries",
            },
        ))
    }

    /// Writes unwritten history contents to disk.
    ///
    /// If file would exceed `capacity` truncates the oldest entries.
    fn sync(&mut self) -> std::io::Result<()> {
        self.sync_without(&HashSet::new())
    }

    fn session(&self) -> Option<HistorySessionId> {
        self.session
    }
}

impl FileBackedHistory {
    /// [`sync`](History::sync), which also leaves every entry of the file that is in
    /// `deleted` out.
    fn sync_without(&mut self, deleted: &HashSet<String>) -> std::io::Result<()> {
        if let Some(fname) = &self.file {
            // The unwritten entries
            let own_entries = self.entries.range(self.len_on_disk..);

            if let Some(base_dir) = fname.parent() {
                std::fs::create_dir_all(base_dir)?;
            }

            let mut opts = OpenOptions::new();
            opts.create(true).write(true).read(true).truncate(false);

            let file = opts.open(fname)?;
            // Any lock error falls through to an unlocked write (#502): a
            // filesystem that cannot lock cannot keep sessions apart anyway.
            cfg_select! {
                target_os = "android" => {
                    let mut f_lock = fd_lock::RwLock::new(&file);
                    let _guard = f_lock.write().ok();
                },
                _ => {
                    let _ = file.lock();
                }
            }

            let mut needs_separator = false;
            let (mut foreign_entries, truncate) = {
                let mut reader = BufReader::new(&file);
                let mut from_file = VecDeque::new();
                let mut line = String::new();
                while reader.read_line(&mut line)? != 0 {
                    // Match lines(), but remember whether the last command ended in a newline.
                    let stripped = line
                        .strip_suffix("\r\n")
                        .or_else(|| line.strip_suffix('\n'));
                    needs_separator = stripped.is_none();
                    from_file.push_back(decode_entry(stripped.unwrap_or(&line)));
                    line.clear();
                }
                let lines = from_file.len();
                from_file.retain(|entry| !deleted.contains(entry));
                if from_file.len() + own_entries.len() > self.capacity {
                    (
                        from_file.split_off(
                            from_file.len() - (self.capacity.saturating_sub(own_entries.len())),
                        ),
                        true,
                    )
                } else {
                    let truncate = from_file.len() < lines;
                    (from_file, truncate)
                }
            };

            {
                let mut writer = BufWriter::new(&file);

                if truncate {
                    writer.rewind()?;

                    for line in &foreign_entries {
                        writer.write_all(encode_entry(line).as_bytes())?;
                        writer.write_all("\n".as_bytes())?;
                    }
                } else {
                    writer.seek(SeekFrom::End(0))?;
                    if needs_separator && own_entries.len() > 0 {
                        writer.write_all(b"\n")?;
                    }
                }
                for line in own_entries {
                    writer.write_all(encode_entry(line).as_bytes())?;
                    writer.write_all("\n".as_bytes())?;
                }
                writer.flush()?;
            }
            if truncate {
                let file_len = (&file).stream_position()?;
                file.set_len(file_len)?;
            }

            let own_entries = self.entries.drain(self.len_on_disk..);
            foreign_entries.extend(own_entries);
            self.entries = foreign_entries;

            self.len_on_disk = self.entries.len();
        }
        Ok(())
    }

    /// Deletes every entry whose command line is one of `command_lines`, from the file too.
    ///
    /// An entry's id changes as the file grows and other sessions write to it, so a command
    /// line is the only safe way to name an entry that was read earlier. Other sessions
    /// drop the entries with their next [`sync`](History::sync).
    pub fn delete_command_lines(&mut self, command_lines: &HashSet<String>) -> Result<()> {
        let keep = |entry: &String| !command_lines.contains(entry);
        self.len_on_disk = self
            .entries
            .range(..self.len_on_disk)
            .filter(|entry| keep(entry))
            .count();
        self.entries.retain(keep);
        self.sync_without(command_lines)
            .map_err(|err| ReedlineError(ReedlineErrorVariants::IOError(err)))
    }

    /// Creates a new in-memory history that remembers `n <= capacity` elements
    ///
    /// A capacity of 0 remembers nothing, which disables history.
    pub fn new(capacity: usize) -> Result<Self> {
        if capacity == usize::MAX {
            return Err(ReedlineError(ReedlineErrorVariants::OtherHistoryError(
                "History capacity too large to be addressed safely",
            )));
        }

        Ok(FileBackedHistory {
            capacity,
            entries: VecDeque::new(),
            file: None,
            len_on_disk: 0,
            session: None,
        })
    }

    /// Creates a new history with an associated history file.
    ///
    /// History file format: commands separated by new lines.
    /// If file exists file will be read otherwise empty file will be created.
    ///
    /// Loading trims the file to `capacity` entries, so a capacity of 0 empties an
    /// existing file. To keep no history, use [`FileBackedHistory::new`] instead.
    ///
    /// **Side effects:** creates all nested directories to the file
    ///
    pub fn with_file(capacity: usize, file: PathBuf) -> Result<Self> {
        let mut hist = Self::new(capacity)?;
        if let Some(base_dir) = file.parent() {
            std::fs::create_dir_all(base_dir)?;
        }
        hist.file = Some(file);
        hist.sync()?;
        Ok(hist)
    }

    /// Loads a history file without ever writing to it.
    ///
    /// Use this when [`FileBackedHistory::with_file`] fails because the file cannot be
    /// written, for example on a read-only or full filesystem. The returned history keeps
    /// the newest `capacity` entries of the file in memory, takes new entries as usual,
    /// and never writes them back: they are gone once the history is dropped.
    ///
    /// The history file is never modified, created, truncated or locked, and no other
    /// file is written. This holds on a full filesystem as well.
    ///
    /// A missing file loads as an empty history.
    pub fn with_file_read_only(capacity: usize, file: PathBuf) -> Result<Self> {
        let mut hist = Self::new(capacity)?;
        let file = match std::fs::File::open(file) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(hist),
            Err(err) => return Err(err.into()),
        };
        for line in BufReader::new(file).lines() {
            let line = line?;
            if hist.entries.len() == capacity {
                if capacity == 0 {
                    break;
                }
                hist.entries.pop_front();
            }
            hist.entries.push_back(decode_entry(&line));
        }
        Ok(hist)
    }

    // this history doesn't store any info except command line
    fn construct_entry(id: Option<HistoryItemId>, command_line: String) -> HistoryItem {
        HistoryItem {
            id,
            start_timestamp: None,
            command_line,
            session_id: None,
            hostname: None,
            cwd: None,
            duration: None,
            exit_status: None,
            more_info: None,
        }
    }
}

impl Drop for FileBackedHistory {
    /// On drop the content of the [`History`] will be written to the file if specified via [`FileBackedHistory::with_file()`].
    fn drop(&mut self) {
        let _res = self.sync();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    #[rstest]
    #[case::plain("ls -la", "ls -la")]
    #[case::newline("ls\n| length", r"ls<\n>| length")]
    #[case::literal_marker(r"print 'lit<\n>eral'", r"print 'lit<\\n>eral'")]
    #[case::escaped_marker(r"a<\\n>b", r"a<\\\n>b")]
    #[case::marker_next_to_a_newline("<\\n>\n<\\n>", r"<\\n><\n><\\n>")]
    #[case::backslash_before_a_newline("a<\\\nn>b", r"a<\<\n>n>b")]
    #[case::unfinished_marker(r"a<\n b<\ c<n>", r"a<\n b<\ c<n>")]
    #[case::non_ascii("é<\\n>ü\n", r"é<\\n>ü<\n>")]
    fn entries_survive_the_file_encoding(#[case] entry: &str, #[case] on_disk: &str) {
        assert_eq!(encode_entry(entry), on_disk);
        assert_eq!(decode_entry(on_disk), entry);
    }

    fn commands(history: &FileBackedHistory) -> Vec<String> {
        let query = SearchQuery::everything(SearchDirection::Forward, None);
        let items = history.search(query).unwrap();
        items.into_iter().map(|item| item.command_line).collect()
    }

    /// Deleting names the command line, so neither a full history nor what another
    /// session wrote in the meantime makes it hit a different entry.
    #[rstest]
    #[case::with_room(10)]
    #[case::full(4)]
    fn deleting_a_command_line_removes_it_everywhere(#[case] capacity: usize) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("history.txt");
        std::fs::write(&file, "secret\nls\nfor<\\n>secret\nsecret").unwrap();
        let open = || FileBackedHistory::with_file(capacity, file.clone()).unwrap();
        let save = |history: &mut FileBackedHistory, command: &str| {
            history
                .save(HistoryItem::from_command_line(command))
                .unwrap();
        };
        let mut other_session = open();
        let mut history = open();
        save(&mut other_session, "pwd");
        other_session.sync().unwrap();
        save(&mut history, "secret");

        let deleted = ["secret", "for\nsecret", "not there"].map(String::from);
        history.delete_command_lines(&deleted.into()).unwrap();

        assert_eq!(commands(&history), ["ls", "pwd"]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "ls\npwd\n");
        save(&mut other_session, "cd");
        other_session.sync().unwrap();
        assert_eq!(commands(&other_session), ["ls", "pwd", "cd"]);
        drop((history, other_session));
        assert_eq!(commands(&open()), ["ls", "pwd", "cd"]);
    }

    /// Without a file, there is only the memory to delete from.
    #[test]
    fn deleting_a_command_line_works_in_memory() {
        let mut history = FileBackedHistory::new(3).unwrap();
        for command in ["one", "two", "one"] {
            history
                .save(HistoryItem::from_command_line(command))
                .unwrap();
        }
        history
            .delete_command_lines(&[String::from("one")].into())
            .unwrap();
        assert_eq!(commands(&history), ["two"]);
    }

    /// Ids, limits and capacities from the host may be anything, and so may
    /// what another program left in the file.
    #[test]
    fn no_query_and_no_file_panics() {
        const ANY: [Option<i64>; 8] = [
            None,
            Some(i64::MIN),
            Some(-1),
            Some(0),
            Some(1),
            Some(2),
            Some(i64::MAX - 1),
            Some(i64::MAX),
        ];
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("history.txt");
        for contents in [
            &b""[..],
            b"a\nb\r\nc",
            b"\n\n",
            b"a\n\xff\n",
            b"\0<\\\\n>\r",
        ] {
            for capacity in [0, 1, 2, usize::MAX - 1] {
                std::fs::write(&file, contents).unwrap();
                let _ = FileBackedHistory::with_file_read_only(capacity, file.clone());
                let Ok(mut history) = FileBackedHistory::with_file(capacity, file.clone()) else {
                    continue;
                };
                for entry in ["x", "y", "y", "z"] {
                    history.save(HistoryItem::from_command_line(entry)).unwrap();
                }
                std::fs::write(&file, contents).unwrap();
                history.sync().unwrap();
                for (start, end) in ANY.iter().flat_map(|a| ANY.iter().map(move |b| (a, b))) {
                    let _ = history.load(HistoryItemId::new(start.unwrap_or(0)));
                    for limit in ANY {
                        for direction in [SearchDirection::Forward, SearchDirection::Backward] {
                            let mut query = SearchQuery::everything(direction, None);
                            query.start_id = start.map(HistoryItemId::new);
                            query.end_id = end.map(HistoryItemId::new);
                            query.limit = limit;
                            history.search(query).unwrap();
                        }
                    }
                }
            }
        }
    }

    /// Lines from before literal markers were escaped decode as they did.
    #[rstest]
    #[case(r"ls<\n>| length", "ls\n| length")]
    #[case(r"<\n><\n>", "\n\n")]
    #[case("echo <n> \\n <tag>", "echo <n> \\n <tag>")]
    fn files_written_without_escaping_read_the_same(#[case] on_disk: &str, #[case] entry: &str) {
        assert_eq!(decode_entry(on_disk), entry);
    }

    /// The report in #1314: the next session read the typed `<\n>` back as a
    /// line break.
    #[test]
    fn a_typed_newline_marker_comes_back_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.txt");
        let typed = r"print 'lit<\n>eral'";
        let multiline = "print 'two\nlines'";

        {
            let mut history = FileBackedHistory::with_file(10, path.clone()).unwrap();
            history
                .save(FileBackedHistory::construct_entry(None, typed.into()))
                .unwrap();
            history
                .save(FileBackedHistory::construct_entry(None, multiline.into()))
                .unwrap();
        }

        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(on_disk.lines().count(), 2, "one line per entry");

        let history = FileBackedHistory::with_file(10, path).unwrap();
        assert_eq!(history.entries, [typed, multiline]);
    }

    fn save_lines(history: &mut FileBackedHistory, lines: &[&str]) {
        for line in lines {
            history
                .save(FileBackedHistory::construct_entry(None, (*line).into()))
                .unwrap();
        }
    }

    #[rstest]
    #[case::unterminated("one")]
    #[case::lf("one\n")]
    #[case::crlf("one\r\n")]
    fn appending_starts_a_new_history_line(#[case] original: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.txt");
        std::fs::write(&path, original).unwrap();

        let mut history = FileBackedHistory::with_file(10, path.clone()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        save_lines(&mut history, &["two"]);
        history.sync().unwrap();

        let fresh = FileBackedHistory::with_file(10, path).unwrap();
        assert_eq!(fresh.entries, ["one", "two"]);
    }

    /// The id and command line of each search result, in the order found.
    fn listed(history: &FileBackedHistory, query: SearchQuery) -> Vec<(i64, String)> {
        history
            .search(query)
            .unwrap()
            .into_iter()
            .map(|item| (item.id.expect("an entry has an id").0, item.command_line))
            .collect()
    }

    fn all() -> SearchQuery {
        SearchQuery::everything(SearchDirection::Forward, None)
    }

    /// Ids are positions from 1, as sqlite counts its rows, so `!n` names
    /// the same entry with either backend.
    #[test]
    fn ids_are_line_numbers_from_one() {
        let mut history = FileBackedHistory::default();
        save_lines(&mut history, &["one", "two", "three"]);

        assert_eq!(
            listed(&history, all()),
            [(1, "one".into()), (2, "two".into()), (3, "three".into())]
        );
        assert_eq!(
            history.load(HistoryItemId::new(1)).unwrap().command_line,
            "one"
        );
        assert!(history.load(HistoryItemId::new(0)).is_err());
        assert!(history.load(HistoryItemId::new(4)).is_err());
    }

    /// `start_id` and `end_id` are ids as well, both exclusive.
    #[test]
    fn a_search_between_ids_counts_from_one() {
        let mut history = FileBackedHistory::default();
        save_lines(&mut history, &["one", "two", "three", "four"]);

        let between = |direction, start_id: i64, end_id: i64| SearchQuery {
            start_id: Some(HistoryItemId::new(start_id)),
            end_id: Some(HistoryItemId::new(end_id)),
            ..SearchQuery::everything(direction, None)
        };
        assert_eq!(
            listed(&history, between(SearchDirection::Forward, 1, 4)),
            [(2, "two".into()), (3, "three".into())]
        );
        assert_eq!(
            listed(&history, between(SearchDirection::Backward, 4, 1)),
            [(3, "three".into()), (2, "two".into())]
        );
    }

    /// Bounds with no id between them find nothing, rather than every entry
    /// past the start.
    #[rstest]
    #[case::the_same_id(SearchDirection::Forward, 2, 2)]
    #[case::adjacent_ids(SearchDirection::Forward, 2, 3)]
    #[case::the_end_before_the_start(SearchDirection::Forward, 3, 1)]
    #[case::backward_the_same_id(SearchDirection::Backward, 2, 2)]
    #[case::backward_the_end_after_the_start(SearchDirection::Backward, 1, 3)]
    fn a_search_between_ids_with_none_between_finds_nothing(
        #[case] direction: SearchDirection,
        #[case] start_id: i64,
        #[case] end_id: i64,
    ) {
        let mut history = FileBackedHistory::default();
        save_lines(&mut history, &["one", "two", "three", "four"]);

        let query = SearchQuery {
            start_id: Some(HistoryItemId::new(start_id)),
            end_id: Some(HistoryItemId::new(end_id)),
            ..SearchQuery::everything(direction, None)
        };
        assert_eq!(listed(&history, query), []);
    }

    /// A full file drops its oldest line for each new one, and every id moves
    /// down by one with it. A reader that opens the file afresh, as nushell's
    /// `history` does to list it, numbers it the same way after a sync.
    #[test]
    fn ids_match_a_fresh_reader_of_a_full_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.txt");
        let mut live = FileBackedHistory::with_file(3, path.clone()).unwrap();
        for line in ["one", "two", "three", "four"] {
            live.save(FileBackedHistory::construct_entry(None, line.into()))
                .unwrap();
            live.sync().unwrap();
        }
        let fresh = FileBackedHistory::with_file(3, path).unwrap();

        assert_eq!(
            listed(&live, all()),
            [(1, "two".into()), (2, "three".into()), (3, "four".into())]
        );
        assert_eq!(listed(&live, all()), listed(&fresh, all()));
    }
}

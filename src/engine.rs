use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    mem,
    ops::ControlFlow,
    path::{Path, PathBuf},
};

use nu_ansi_term::{Color, Style};

use crate::{
    core_editor::LineBuffer, enums::ReedlineRawEvent, external_printer::ExternalOutput,
    CursorConfig,
};
#[cfg(feature = "bashisms")]
use crate::{
    history::SearchFilter,
    utils::selection::{parse_selection_char, Pick, Place},
};
use {
    crate::{
        completion::{Completer, CompletionOrigin, CompletionStatus, DefaultCompleter},
        core_editor::{EditCommandStatus, Editor, RestPolicy, MAX_COUNT},
        edit_mode::{EditMode, Emacs, Input, PendingKeys},
        enums::{EventStatus, ReedlineEvent},
        highlighter::SimpleMatchHighlighter,
        hinter::Hinter,
        history::{
            FileBackedHistory, History, HistoryCursor, HistoryItem, HistoryItemId,
            HistoryNavigationQuery, HistorySessionId, SearchDirection, SearchQuery,
        },
        painting::{
            continue_hint_lines, escape_control, escape_control_keep_sgr, hint_after, FrameClick,
            Painter, PainterSuspendedState, PromptLines, TerminalTakenSignal, W,
        },
        prompt::{PromptEditMode, PromptHelixMode, PromptHistorySearchStatus, PromptViMode},
        result::{ReedlineError, ReedlineErrorVariants},
        terminal_extensions::{
            bracketed_paste::BracketedPasteGuard,
            editor_job, input,
            kitty::KittyProtocolGuard,
            raw_mode,
            semantic_prompt::{Osc133ClickEventsMarkers, SemanticPromptMarkers},
        },
        utils::text_manipulation,
        AbbrExpandContext, AutoPairAction, AutoPairContext, AutoPairs, Direction, EditCommand,
        ExampleHighlighter, Highlighter, Menu, MenuEvent, MotionTarget, MouseButton, Prompt,
        PromptHistorySearch, ReedlineMenu, Signal, StatusLine, StyledText, UndoBehavior,
        ValidationResult, Validator,
    },
    crossterm::{
        cursor::SetCursorStyle,
        event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind},
        terminal, QueueableCommand,
    },
    std::{
        collections::VecDeque,
        fs::{self, OpenOptions},
        io,
        io::Result,
        io::Write,
        process::Command,
        sync::{
            atomic::{fence, AtomicBool, Ordering},
            Arc,
        },
        time::{Duration, SystemTime},
    },
};

// The POLL_WAIT is used to specify for how long the POLL should wait for
// events, to accelerate the handling of compound resize events. Having
// a POLL_WAIT of zero means that every single event is treated as soon as it
// arrives. This doesn't allow for the possibility of more than 1 event
// happening at the same time.
const POLL_WAIT: Duration = Duration::from_millis(100);
/// Default maximum time Reedline will block on input before yielding control
/// for features that require periodic processing (e.g., external printer,
/// idle callback).
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Where history navigation leaves the cursor in the entry it shows.
#[derive(Debug, Clone, Copy)]
enum HistoryLanding {
    /// End of the first line, so the next Up keeps walking history.
    FirstLineEnd,
    /// End of the buffer, so the next Down keeps walking history.
    End,
}

/// Determines if inputs should be used to extend the regular line buffer,
/// traverse the history in the standard prompt or edit the search string in the
/// reverse search
#[derive(Debug, PartialEq, Eq)]
enum InputMode {
    /// Regular input by user typing or previous insertion.
    /// Undo tracking is active
    Regular,
    /// Full reverse search mode with different prompt,
    /// editing affects the search string,
    /// suggestions are provided to be inserted in the line buffer
    HistorySearch,
    /// Hybrid mode indicating that history is walked through in the standard prompt
    /// Either bash style up/down history or fish style prefix search,
    /// Edits directly switch to [`InputMode::Regular`]
    HistoryTraversal,
}

/// Configuration for mouse click-to-cursor support.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum MouseClickMode {
    /// Disable mouse click handling.
    #[default]
    Disabled,
    /// Enable mouse click handling without emitting OSC 133 markers.
    Enabled,
    /// Enable mouse click handling and emit OSC 133 markers with `click_events=1`.
    EnabledWithOsc133,
}

impl MouseClickMode {
    fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled | Self::EnabledWithOsc133)
    }
}

#[derive(Default)]
enum HistoryLastRun {
    Stored(HistoryItemId),
    /// Outlives its `read_line` for Up to recall, but only the call that
    /// submitted it (`current`) may update its context.
    Excluded {
        item: HistoryItem,
        current: bool,
        recalled: bool,
    },
    #[default]
    Empty,
}

impl HistoryLastRun {
    fn set_recalled(&mut self, recalled: bool) {
        if let Self::Excluded { recalled: slot, .. } = self {
            *slot = recalled;
        }
    }

    fn is_recalled(&self) -> bool {
        matches!(self, Self::Excluded { recalled: true, .. })
    }
}

/// Line editor engine
///
/// ## Example usage
/// ```no_run
/// use reedline::{Reedline, Signal, DefaultPrompt};
/// let mut line_editor = Reedline::create();
/// let prompt = DefaultPrompt::default();
///
/// let out = line_editor.read_line(&prompt).unwrap();
/// match out {
///    Signal::Success(content) => {
///        // process content
///    }
///    _ => {
///        eprintln!("Entry aborted!");
///
///    }
/// }
/// ```
pub struct Reedline {
    editor: Editor,

    // History
    history: Box<dyn History>,
    history_cursor: HistoryCursor,
    history_session_id: Option<HistorySessionId>,
    history_last_run: HistoryLastRun,
    history_exclusion_prefix: Option<String>,
    /// Last failed `history.save`, until [`Reedline::take_history_save_error`].
    history_save_error: Option<ReedlineError>,
    input_mode: InputMode,

    // State of the painter after a `ReedlineEvent::ExecuteHostCommand` was requested, used after
    // execution to decide if we can re-use the previous prompt or paint a new one.
    suspended_state: Option<PainterSuspendedState>,

    // Validator
    validator: Option<Box<dyn Validator>>,

    // Stdout
    painter: Painter,

    transient_prompt: Option<Box<dyn Prompt>>,

    // Edit Mode: Vi, Emacs
    edit_mode: Box<dyn EditMode>,
    /// The mode the event being handled was typed in, while a batch runs.
    /// `edit_mode` has read the whole batch by then and may be further on.
    batch_mode: Option<PromptEditMode>,
    /// Standbys: machines a [`ReedlineEvent::SwitchMode`] can swap into
    /// `edit_mode`, offered a target in registration order.
    standby_edit_modes: Vec<Box<dyn EditMode>>,

    // Provides the tab completions
    completer: Box<dyn Completer + Send>,
    quick_completions: bool,
    partial_completions: bool,
    persistent_menus: bool,
    // Completions owed to a menu activation the completer could not answer in time
    deferred_menu_completion: Option<DeferredMenuCompletion>,
    // The line before the open menu changed it, for `MenuCancel`
    menu_origin: Option<MenuOrigin>,
    // Whether the user moved to an entry since the open menu last refiltered.
    // Until then a menu built `with_preselect(false)` has nothing chosen.
    menu_navigated: bool,

    // Optional host hook that intercepts a lone `PasteSystem` paste
    // (see `crate::PasteInterceptor`). `PasteSystem` only exists under
    // `system_clipboard`, so the hook is gated on the same feature.
    #[cfg(feature = "system_clipboard")]
    paste_interceptor: Option<Arc<dyn crate::PasteInterceptor>>,

    // Optional host hook that classifies a rapid key-event stream as a paste
    // burst by timing, reclassifying embedded Enters to newlines and coalescing
    // chunks (see `crate::PasteBurstHook`).
    paste_burst: Option<Arc<dyn crate::PasteBurstHook>>,

    // Highlight the edit buffer
    highlighter: Box<dyn Highlighter>,

    // Style used for visual selection
    visual_selection_style: Style,
    /// A distinct style for the cell under the cursor inside a selection;
    /// `None` leaves the cell on `visual_selection_style`.
    visual_selection_cursor_style: Option<Style>,

    // Showcase hints based on various strategies (history, language-completion, spellcheck, etc)
    hinter: Option<Box<dyn Hinter>>,
    hide_hints: bool,
    // The text and cursor the hinter was last asked about, whose hint it
    // holds. Its buffer is reused from one lookup to the next.
    hinted: Option<(String, usize)>,

    // Commentary on the line, drawn below it (errors, signatures, types).
    // Hidden with the hints on submit, but kept in history traversal.
    status_line: Option<Box<dyn StatusLine>>,

    // Use ansi coloring or not
    use_ansi_coloring: bool,

    // Automatically insert and manage configured character pairs.
    auto_pairs: Option<AutoPairs>,

    // Whether to enable mouse click-to-cursor functionality
    mouse_click_mode: MouseClickMode,

    // Current working directory as defined by the application. If set, it will
    // override the actual working directory of the process.
    cwd: Option<String>,

    // Engine Menus
    menus: Vec<ReedlineMenu>,

    abbreviations: HashMap<String, String>,

    // Text editor used to open the line buffer for editing
    buffer_editor: Option<BufferEditor>,

    // Use different cursors depending on the current edit mode
    cursor_shapes: Option<CursorConfig>,

    // Manage bracketed paste mode
    bracketed_paste: BracketedPasteGuard,

    // Manage optional kitty protocol
    kitty_protocol: KittyProtocolGuard,

    // Whether lines should be accepted immediately
    immediately_accept: bool,

    // External break signal: when set to `true`, `read_line()` will return
    // `Signal::ExternalBreak` with the current buffer contents.
    break_signal: Option<Arc<AtomicBool>>,

    // External repaint signal: when triggered, the prompt is re-evaluated
    // and repainted in place while `read_line()` is running.
    repaint_signal: Option<RepaintSignal>,

    // The keys of a bound sequence typed so far.
    pending_keys: PendingKeys,
    // What the pending keys insert if no sequence comes of them, drawn at the
    // cursor. Empty while a batch runs, so that no line is left behind with it.
    pending_text: String,
    pending_key_style: Style,
    // The count typed so far, drawn as the prompt indicator. Empty like
    // `pending_text` while a batch runs.
    pending_count: Option<usize>,
    // Typed while a key waited that then ended the read.
    unread_input: VecDeque<Input>,

    // Maximum time to block on input before yielding control for features that
    // require periodic processing (external printer, idle callback).
    // Only used when external_printer or idle_callback is configured.
    poll_interval: Duration,

    external_printer: Option<Box<dyn ExternalOutput>>,

    // Callback function that is called periodically while waiting for input.
    // Useful for processing external events (e.g., GUI updates) during idle time.
    idle_callback: Option<Box<dyn FnMut() + Send>>,
}

/// A command to spawn a buffer editor. The arguments may contain template
/// placeholders for the file path and cursor position.
pub struct EditorCommand(Command);

impl EditorCommand {
    const FILE: &str = "{file}";
    const LINE: &str = "{line}";
    const COL: &str = "{col}";

    /// Creates an editor command.
    pub fn new(command: Command) -> EditorCommand {
        EditorCommand(command)
    }
    fn is_template(&self) -> bool {
        self.0.get_args().any(EditorCommand::is_template_arg)
    }

    fn is_template_arg(arg: &OsStr) -> bool {
        let arg = arg.to_string_lossy();
        arg.contains(Self::FILE) || arg.contains(Self::LINE) || arg.contains(Self::COL)
    }

    /// Returns the editor arguments with `{file}`, `{line}`, and `{col}`
    /// placeholders replaced by the supplied values. If no argument contains
    /// the `{file}` placeholder, or exactly matches the path of the passed
    /// file, the file path is appended.
    ///
    /// Line and column numbers are one-based; zero is treated as one.
    /// Columns are counted as graphemes from the start of the line.
    ///
    /// The returned arguments exclude the executable name. Rendering leaves
    /// the stored command unchanged. Only an argument holding a placeholder
    /// is converted to Unicode, lossily; the others and an appended file path
    /// keep their native encoding.
    pub fn render(&self, file: impl AsRef<Path>, line: usize, col: usize) -> Vec<OsString> {
        let mut rendered = Vec::new();

        let file_os_str = file.as_ref().as_os_str();
        let file_str = file.as_ref().to_string_lossy();
        let mut has_file_arg = false;

        // right now, the API is 1-based, so we silently clamp to 1.
        let line = line.max(1).to_string();
        let col = col.max(1).to_string();

        for arg in self.0.get_args() {
            has_file_arg |= arg == file_os_str;
            if !Self::is_template_arg(arg) {
                rendered.push(arg.to_owned());
                continue;
            }
            let arg = arg.to_string_lossy();
            has_file_arg |= arg.contains(Self::FILE);

            let arg = arg
                .replace(Self::FILE, &file_str)
                .replace(Self::LINE, &line)
                .replace(Self::COL, &col);

            rendered.push(arg.into());
        }

        if !has_file_arg {
            rendered.push(file_os_str.to_owned());
        }

        rendered
    }
}

impl From<Command> for EditorCommand {
    fn from(command: Command) -> EditorCommand {
        EditorCommand::new(command)
    }
}

struct BufferEditor {
    command: EditorCommand,
    temp_file: PathBuf,
}

impl BufferEditor {
    fn new(mut command: EditorCommand, temp_file: PathBuf) -> BufferEditor {
        if !command
            .0
            .get_args()
            .any(|arg| EditorCommand::is_template_arg(arg) || arg == temp_file.as_os_str())
        {
            command.0.arg(&temp_file);
        }
        editor_job::prepare(&mut command.0);

        BufferEditor { command, temp_file }
    }

    pub(crate) fn build_command(&self, line_buffer: &LineBuffer) -> Command {
        let mut rendered = Command::new(self.command.0.get_program());

        for (key, value) in self.command.0.get_envs() {
            match value {
                Some(value) => rendered.env(key, value),
                None => rendered.env_remove(key),
            };
        }

        if let Some(dir) = self.command.0.get_current_dir() {
            rendered.current_dir(dir);
        }

        let args = self.command.render(
            &self.temp_file,
            line_buffer.line() + 1,
            line_buffer.col() + 1,
        );
        rendered.args(args);
        editor_job::prepare(&mut rendered);

        rendered
    }
}

/// The buffer editor's temp file for the length of one edit, removed on drop.
struct EditorFile(PathBuf);

impl EditorFile {
    /// writes `contents` to a fresh file at `path`,
    /// in preparation for spawning the buffer editor
    ///
    /// The file is readable by the user alone and removed when this drops,
    /// on error paths too.
    fn create(path: &Path, contents: &str) -> Result<EditorFile> {
        // A file left behind, or planted at the path, is removed rather than
        // written through: `create_new` refuses any existing path, a symlink
        // included, so racing the removal only makes the open fail.
        match fs::remove_file(path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(path)?;

        // Guard first, so a failed write still removes the file.
        let editor_file = EditorFile(path.to_path_buf());
        write!(file, "{contents}")?;
        Ok(editor_file)
    }

    /// reads the buffer from the temp file,
    /// expected to be called after the buffer editor exits
    fn read(&self) -> Result<String> {
        let mut res = fs::read_to_string(&self.0)?;
        let content_len = res.trim_end().len();
        res.truncate(content_len);
        Ok(res)
    }
}

impl Drop for EditorFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// The line from before the open menu changed it, which
/// [`MenuCancel`](ReedlineEvent::MenuCancel) puts back.
///
/// Set when a menu opens and moved forward on every edit the user makes while it is
/// open, so `line` always holds the line as the user left it. `left` is the line as
/// the menu left it after its last splice, `None` while it has spliced nothing: a
/// cancel restores only while the line is still that, since anything else changed it
/// after the menu did.
struct MenuOrigin {
    line: LineBuffer,
    left: Option<String>,
}

impl MenuOrigin {
    fn of(editor: &Editor) -> Self {
        Self {
            line: editor.line_buffer().clone(),
            left: None,
        }
    }
}

/// The completions the [`Menu`](ReedlineEvent::Menu) event could not decide, because the
/// completer had not answered yet.
///
/// Activating a menu immediately inspects its values twice: quick completions accept a
/// lone suggestion, and partial completions splice in the prefix the suggestions share.
/// A completer computing in the background can answer neither yet.
///
/// The snapshot pins the editor state as of the keystroke this was armed on: a result
/// landing after the user has typed on is discarded rather than rewriting the line
/// underneath them.
struct DeferredMenuCompletion {
    menu: String,
    /// The line this was armed on, stamped as a completer stamps its own results.
    origin: CompletionOrigin,
}

impl DeferredMenuCompletion {
    fn new(menu: &ReedlineMenu, editor: &Editor) -> Self {
        Self {
            menu: menu.name().to_string(),
            origin: CompletionOrigin::new(editor.get_buffer(), editor.insertion_point()),
        }
    }

    /// Whether the line is still exactly as it was when this was armed, on the same menu.
    /// Anything else means the user moved on and the decision is void.
    fn still_applies(&self, menu: &ReedlineMenu, editor: &Editor) -> bool {
        self.menu == menu.name()
            && self
                .origin
                .matches(editor.get_buffer(), editor.insertion_point())
    }
}

/// Call [`request_repaint`](RepaintSignal::request_repaint) once
/// new prompt data is ready! The next iteration of the input loop re-evaluates
/// the [`Prompt`] and redraws it without interrupting the current line edit.
#[derive(Clone, Debug, Default)]
pub struct RepaintSignal {
    flag: Arc<AtomicBool>,
}

impl RepaintSignal {
    /// Request that the prompt is re-evaluated and repainted in place.
    pub fn request_repaint(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    /// Consume a pending repaint request.
    fn take(&self) -> bool {
        self.flag.swap(false, Ordering::Relaxed)
    }
}

impl Drop for Reedline {
    fn drop(&mut self) {
        if self.cursor_shapes.is_some() {
            let _ignore = raw_mode::enable();
            let mut stdout = std::io::stdout();
            let _ignore = stdout.queue(SetCursorStyle::DefaultUserShape);
            let _ignore = stdout.flush();
        }
        let _ignore = self.painter.show_cursor();

        // Ensures that the terminal is in a good state if we panic semigracefully
        // Calling `disable_raw_mode()` twice is fine with Linux
        let _ignore = terminal::disable_raw_mode();
    }
}

/// The char a key event contributes to a paste burst: a char press under the
/// modifiers that type text, AltGr's Ctrl-Alt included, since ConPTY reports
/// a pasted `@` or `{` on such layouts that way.
///
/// Release events are skipped. With the kitty keyboard enhancement every key
/// also yields a Release, which reedline's own `try_from` drops, so counting
/// both would double every char.
fn burst_char(event: &Event) -> Option<char> {
    match event {
        Event::Key(KeyEvent {
            code: KeyCode::Char(c),
            modifiers,
            kind,
            ..
        }) if *kind != KeyEventKind::Release && crate::edit_mode::is_text_char(*modifiers) => {
            Some(*c)
        }
        _ => None,
    }
}

/// Move the edits gathered so far into `events`.
fn flush_edits(edits: &mut Vec<EditCommand>, events: &mut Vec<ReedlineEvent>) {
    if !edits.is_empty() {
        events.push(ReedlineEvent::Edit(std::mem::take(edits)));
    }
}

/// Put `decided` in front of `input`, keeping its order.
fn prepend(input: &mut VecDeque<Input>, decided: Vec<Input>) {
    for item in decided.into_iter().rev() {
        input.push_front(item);
    }
}

/// A key press that stands for a newline in pasted text: a bare `Enter` (CR),
/// or `Ctrl-J`, which is how a raw LF arrives in raw mode.
fn is_pasted_newline(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(KeyEvent {
            code: KeyCode::Enter,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            ..
        }) | Event::Key(KeyEvent {
            code: KeyCode::Char('j'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            ..
        })
    )
}

impl Reedline {
    /// Create a new [`Reedline`] engine with a local [`History`] that is not synchronized to a file:
    /// a [`FileBackedHistory`] without a file, kept in memory only.
    #[must_use]
    pub fn create() -> Self {
        let history = Box::<FileBackedHistory>::default();
        #[cfg(not(test))]
        let painter = Painter::new(W::terminal());
        #[cfg(test)]
        let painter = Painter::new(W::sink());
        let buffer_highlighter = Box::<ExampleHighlighter>::default();
        let visual_selection_style = Style::new().on(Color::LightGray);
        let completer = Box::<DefaultCompleter>::default();
        let hinter = None;
        let validator = None;
        let edit_mode = Box::<Emacs>::default();
        let hist_session_id = None;

        Reedline {
            editor: Editor::default(),
            history,
            history_cursor: HistoryCursor::new(
                HistoryNavigationQuery::Normal(LineBuffer::default()),
                hist_session_id,
            ),
            history_session_id: hist_session_id,
            history_last_run: HistoryLastRun::Empty,
            history_exclusion_prefix: None,
            history_save_error: None,
            input_mode: InputMode::Regular,
            suspended_state: None,
            painter,
            transient_prompt: None,
            edit_mode,
            batch_mode: None,
            standby_edit_modes: Vec::new(),
            completer,
            quick_completions: false,
            partial_completions: false,
            persistent_menus: false,
            deferred_menu_completion: None,
            menu_origin: None,
            menu_navigated: false,
            #[cfg(feature = "system_clipboard")]
            paste_interceptor: None,
            paste_burst: None,
            highlighter: buffer_highlighter,
            visual_selection_style,
            visual_selection_cursor_style: None,
            hinter,
            hide_hints: false,
            hinted: None,
            status_line: None,
            validator,
            use_ansi_coloring: true,
            auto_pairs: None,
            mouse_click_mode: MouseClickMode::default(),
            cwd: None,
            menus: Vec::new(),
            abbreviations: HashMap::new(),
            buffer_editor: None,
            cursor_shapes: None,
            bracketed_paste: BracketedPasteGuard::default(),
            kitty_protocol: KittyProtocolGuard::default(),
            immediately_accept: false,
            break_signal: None,
            repaint_signal: None,
            pending_keys: PendingKeys::default(),
            pending_text: String::new(),
            pending_key_style: Style::new().underline(),
            pending_count: None,
            unread_input: VecDeque::new(),
            poll_interval: DEFAULT_POLL_INTERVAL,
            external_printer: None,
            idle_callback: None,
        }
    }

    /// Get a new history session id based on the current time and the first commit datetime of reedline
    pub fn create_history_session_id() -> Option<HistorySessionId> {
        let nanos = match SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
            Ok(n) => n.as_nanos() as i64,
            Err(_) => 0,
        };

        Some(HistorySessionId::new(nanos))
    }

    /// Toggle whether reedline enables bracketed paste to reed copied content
    ///
    /// This currently alters the behavior for multiline pastes as pasting of regular text will
    /// execute after every complete new line as determined by the [`Validator`]. With enabled
    /// bracketed paste all lines will appear in the buffer and can then be submitted with a
    /// separate enter.
    ///
    /// At this point most terminals should support it or ignore the setting of the necessary
    /// flags. For full compatibility, keep it disabled.
    pub fn use_bracketed_paste(mut self, enable: bool) -> Self {
        self.bracketed_paste.set(enable);
        self
    }

    /// Toggle whether reedline uses the kitty keyboard enhancement protocol
    ///
    /// This allows us to disambiguate more events than the traditional standard
    /// Only available with a few terminal emulators.
    /// You can check for that with [`crate::kitty_protocol_available`]
    /// `Reedline` will perform this check internally
    ///
    /// Read more: <https://sw.kovidgoyal.net/kitty/keyboard-protocol/>
    pub fn use_kitty_keyboard_enhancement(mut self, enable: bool) -> Self {
        self.kitty_protocol.set(enable);
        self
    }

    /// Return the previously generated history session id
    pub fn get_history_session_id(&self) -> Option<HistorySessionId> {
        self.history_session_id
    }

    /// Set a new history session id
    /// This should be used in situations where the user initially did not have a history_session_id
    /// and then later realized they want to have one without restarting the application.
    pub fn set_history_session_id(&mut self, session: Option<HistorySessionId>) -> Result<()> {
        self.history_session_id = session;
        Ok(())
    }

    /// A builder to include a [`Hinter`] in your instance of the Reedline engine
    /// # Example
    /// ```rust
    /// //Cargo.toml
    /// //[dependencies]
    /// //nu-ansi-term = "*"
    /// use {
    ///     nu_ansi_term::{Color, Style},
    ///     reedline::{DefaultHinter, Reedline},
    /// };
    ///
    /// let mut line_editor = Reedline::create().with_hinter(Box::new(
    ///     DefaultHinter::default()
    ///     .with_style(Style::new().italic().fg(Color::LightGray)),
    /// ));
    /// ```
    #[must_use]
    pub fn with_hinter(mut self, hinter: Box<dyn Hinter>) -> Self {
        self.hinter = Some(hinter);
        self
    }

    /// Remove current [`Hinter`]
    #[must_use]
    pub fn disable_hints(mut self) -> Self {
        self.hinter = None;
        self
    }

    /// A builder that draws the text of `status_line` below the buffer, above
    /// any open menu, and returns the engine with it set.
    ///
    /// Like the hint, it is hidden in history search and erased before the
    /// line is submitted. Unlike the hint, it stays while Up and Down walk
    /// through history, describing each line they recall.
    #[must_use]
    pub fn with_status_line(mut self, status_line: Box<dyn StatusLine>) -> Self {
        self.status_line = Some(status_line);
        self
    }

    /// Remove current [`StatusLine`], returning the engine without one.
    #[must_use]
    pub fn disable_status_line(mut self) -> Self {
        self.status_line = None;
        self
    }

    /// A builder to configure the tab completion
    /// # Example
    /// ```rust
    /// // Create a reedline object with tab completions support
    ///
    /// use reedline::{DefaultCompleter, Reedline};
    ///
    /// let commands = vec![
    ///   "test".into(),
    ///   "hello world".into(),
    ///   "hello world reedline".into(),
    ///   "this is the reedline crate".into(),
    /// ];
    /// let completer = Box::new(DefaultCompleter::new_with_wordlen(commands.clone(), 2));
    ///
    /// let mut line_editor = Reedline::create().with_completer(completer);
    /// ```
    #[must_use]
    pub fn with_completer(mut self, completer: Box<dyn Completer + Send>) -> Self {
        self.completer = completer;
        self
    }

    /// Turn on quick completions. These completions will auto-select if the completer
    /// ever narrows down to a single entry.
    #[must_use]
    pub fn with_quick_completions(mut self, quick_completions: bool) -> Self {
        self.quick_completions = quick_completions;
        self
    }

    /// Install a paste interceptor. When set, a lone
    /// `EditCommand::PasteSystem` (Ctrl+Shift+V by default) calls
    /// [`PasteInterceptor::on_paste`](crate::PasteInterceptor::on_paste)
    /// instead of the default clipboard-read-and-insert, and reedline inserts
    /// whatever [`PasteAction`](crate::PasteAction) the hook returns. Requires
    /// the `system_clipboard` feature, which is what defines `PasteSystem`.
    #[cfg(feature = "system_clipboard")]
    #[must_use]
    pub fn with_paste_interceptor(mut self, interceptor: Arc<dyn crate::PasteInterceptor>) -> Self {
        self.paste_interceptor = Some(interceptor);
        self
    }

    /// Install a paste-burst timing hook. When set, the read loop feeds each
    /// just-read plain char to the hook at read time, keeps draining while
    /// [`PasteBurstHook::is_burst_active`](crate::PasteBurstHook::is_burst_active)
    /// is true, and reclassifies a bare `Enter` to an inserted newline when
    /// [`PasteBurstHook::enter_is_newline`](crate::PasteBurstHook::enter_is_newline)
    /// returns true. When unset, the read loop behaves exactly as before.
    #[must_use]
    pub fn with_paste_burst(mut self, hook: Arc<dyn crate::PasteBurstHook>) -> Self {
        self.paste_burst = Some(hook);
        self
    }

    /// Control whether the cursor crosses line boundaries on left/right motions
    /// in a block caret (vi normal/visual mode). When `true` (the default), `l`
    /// at the end of a line moves to the next line's first character and `h` at
    /// column 0 to the previous line's last; when `false`, both stop at the line
    /// edge (vim's default `h`/`l`). Has no effect on emacs or vi insert mode,
    /// whose bar caret always moves freely across lines.
    ///
    /// Scope: this steers where the **caret rests** on `h`/`l`, not how far an
    /// operator reaches. Operator motions (`d`/`c`/`y`) delete the literal
    /// grapheme span regardless of this flag, so e.g. `dl` always deletes the
    /// char under the caret and never the line break.
    #[must_use]
    pub fn with_cross_line_cursor(mut self, cross_line_cursor: bool) -> Self {
        self.editor.set_cross_line_cursor(cross_line_cursor);
        self
    }

    /// Turn on partial completions. These completions will fill the buffer with the
    /// smallest common string from all the options
    #[must_use]
    pub fn with_partial_completions(mut self, partial_completions: bool) -> Self {
        self.partial_completions = partial_completions;
        self
    }

    /// Make active menus persist while the line is edited: erasing characters
    /// or emptying the line refilters the menu instead of dismissing it.
    ///
    /// When disabled (the default), an active menu is deactivated by a backspace
    /// when quick completions are on, and by any edit that leaves the line
    /// buffer empty. A persistent menu still closes on Esc, Ctrl-C, or when a
    /// value is accepted.
    #[must_use]
    pub fn with_persistent_menus(mut self, persistent_menus: bool) -> Self {
        self.persistent_menus = persistent_menus;
        self
    }

    /// Whether ANSI coloring should be used for the current terminal.
    ///
    /// ANSI coloring requires both the Reedline configuration to enable it and
    /// terminal support; `TERM=dumb` takes precedence over `with_ansi_colors(true)`.
    /// The painter holds the terminal policy, so the colors and the escapes it
    /// skips cannot disagree.
    fn effective_ansi_coloring(&self) -> bool {
        self.use_ansi_coloring && !self.painter.term_is_dumb()
    }

    /// A builder which enables or disables the use of ansi coloring in the prompt
    /// and in the command line syntax highlighting.
    #[must_use]
    pub fn with_ansi_colors(mut self, use_ansi_coloring: bool) -> Self {
        self.use_ansi_coloring = use_ansi_coloring;
        self
    }

    /// A builder that configures automatic pair insertion for the Reedline engine.
    ///
    /// By default, auto-pairing applies at every position for the configured pairs.
    /// To suppress it in certain syntactic positions (e.g. string literals, or in the
    /// middle of a word), override [`Highlighter::should_auto_pair`].
    ///
    /// For `InsertChar`, the closer is looked up before the opener. A character that
    /// is registered as both a closer of one pair and an opener of another therefore
    /// resolves based on whether that closer currently sits at the cursor, not on the
    /// order the pairs were passed to [`AutoPairs::new`].
    ///
    /// This builder does not touch the terminal's bracketed paste setting.
    /// If bracketed paste is enabled (see [`Self::use_bracketed_paste`]), a paste is
    /// delivered as [`EditCommand::InsertString`](crate::EditCommand::InsertString),
    /// which never goes through auto-pairing. If bracketed paste is disabled, pasted
    /// characters arrive the same way as typed ones and are auto-paired like typing:
    /// pasting text that has an opener without its closer (e.g. `foo(bar`) inserts a
    /// closing character that was never in the clipboard content. For this reason it
    /// is recommended to combine `with_auto_pairs` with
    /// `use_bracketed_paste(cfg!(not(target_os = "windows")))`. On Windows,
    /// stock crossterm reads console input through
    /// the Win32 console API and has no ANSI input parser, so there is no
    /// `Event::Paste` path to enable there (see crossterm-rs/crossterm#737).
    ///
    /// Auto-pairing applies to edits in the regular line buffer. Reverse-history
    /// search edits a separate search query and are not passed through the
    /// auto-pairing machinery. Neither is typing while a menu in
    /// [`InputMode::Diff`](crate::InputMode::Diff) is open, such as a
    /// [`ListMenu`](crate::ListMenu) used for history, since that text is the
    /// menu's query.
    #[must_use]
    pub fn with_auto_pairs(mut self, auto_pairs: AutoPairs) -> Self {
        self.auto_pairs = Some(auto_pairs);
        self
    }

    /// Disable automatic pair insertion.
    #[must_use]
    pub fn disable_auto_pairs(mut self) -> Self {
        self.auto_pairs = None;
        self
    }

    /// Configure mouse click-to-cursor support.
    ///
    /// Use [`MouseClickMode::Enabled`] to handle click events when your host shell
    /// emits OSC 133 markers. Use [`MouseClickMode::EnabledWithOsc133`] to have
    /// Reedline emit OSC 133 markers with `click_events=1` so supporting terminals
    /// can send click events.
    /// See: <https://sw.kovidgoyal.net/kitty/shell-integration/#notes-for-shell-developers>
    #[must_use]
    pub fn with_mouse_click(mut self, mode: MouseClickMode) -> Self {
        self.mouse_click_mode = mode;
        if matches!(mode, MouseClickMode::EnabledWithOsc133) {
            self.painter
                .set_semantic_markers(Some(Osc133ClickEventsMarkers::boxed()));
        }
        self
    }

    /// How many columns stay free to the right of the right prompt, 1 by
    /// default.
    ///
    /// With 0 the right prompt ends on the last column, and its row is as
    /// wide as the screen. A terminal that reflows its lines then wraps
    /// that row onto a second one as soon as the window is a column
    /// narrower. At the top of the screen this pushes a part of the prompt
    /// into scrollback, where it can no longer be erased, and a window that
    /// is dragged narrower leaves one such row per column. A free column
    /// avoids that for each step no wider than the margin.
    #[must_use]
    pub fn with_right_prompt_margin(mut self, columns: u16) -> Self {
        self.painter.set_right_prompt_margin(columns);
        self
    }

    /// Update current working directory.
    #[must_use]
    pub fn with_cwd(mut self, cwd: Option<String>) -> Self {
        self.cwd = cwd;
        self
    }

    /// A builder that configures the highlighter for your instance of the Reedline engine
    /// # Example
    /// ```rust
    /// // Create a reedline object with highlighter support
    ///
    /// use reedline::{ExampleHighlighter, Reedline};
    ///
    /// let commands = vec![
    ///   "test".into(),
    ///   "hello world".into(),
    ///   "hello world reedline".into(),
    ///   "this is the reedline crate".into(),
    /// ];
    /// let mut line_editor =
    /// Reedline::create().with_highlighter(Box::new(ExampleHighlighter::new(commands)));
    /// ```
    #[must_use]
    pub fn with_highlighter(mut self, highlighter: Box<dyn Highlighter>) -> Self {
        self.highlighter = highlighter;
        self
    }

    /// A builder that configures the style used for visual selection
    #[must_use]
    pub fn with_visual_selection_style(mut self, style: Style) -> Self {
        self.visual_selection_style = style;
        self
    }

    /// A builder that configures the style of a character that waits for the
    /// rest of a [sequence](crate::Keybindings::add_sequence), underlined by
    /// default. The highlighter colors it once it is typed.
    #[must_use]
    pub fn with_pending_key_style(mut self, style: Style) -> Self {
        self.pending_key_style = style;
        self
    }

    /// A builder that gives the cell under the cursor its own style inside a
    /// visual selection, the way helix styles its primary cursor distinctly
    /// from the selection around it. Left unset, the cell keeps the plain
    /// selection style, which can paint a flat selection (e.g. reverse video)
    /// over the terminal cursor and hide it.
    #[must_use]
    pub fn with_visual_selection_cursor_style(mut self, style: Style) -> Self {
        self.visual_selection_cursor_style = Some(style);
        self
    }

    /// A builder which configures the history for your instance of the Reedline engine
    ///
    /// To keep no history, pass a [`FileBackedHistory`] without a file and with a capacity
    /// of 0, `FileBackedHistory::new(0)`, which saves nothing.
    /// # Example
    /// ```rust,no_run
    /// // Create a reedline object with history support, including history size limits
    ///
    /// use reedline::{FileBackedHistory, Reedline};
    ///
    /// let history = Box::new(
    /// FileBackedHistory::with_file(5, "history.txt".into())
    ///     .expect("Error configuring history with file"),
    /// );
    /// let mut line_editor = Reedline::create()
    ///     .with_history(history);
    /// ```
    #[must_use]
    pub fn with_history(mut self, history: Box<dyn History>) -> Self {
        self.history = history;
        self
    }

    /// A builder which configures history exclusion for your instance of the Reedline engine
    /// # Example
    /// ```rust,no_run
    /// // Create a reedline instance with history that will *not* include commands starting with a space
    ///
    /// use reedline::{FileBackedHistory, Reedline};
    ///
    /// let history = Box::new(
    /// FileBackedHistory::with_file(5, "history.txt".into())
    ///     .expect("Error configuring history with file"),
    /// );
    /// let mut line_editor = Reedline::create()
    ///     .with_history(history)
    ///     .with_history_exclusion_prefix(Some(" ".into()));
    /// ```
    #[must_use]
    pub fn with_history_exclusion_prefix(mut self, ignore_prefix: Option<String>) -> Self {
        self.history_exclusion_prefix = ignore_prefix;
        self
    }

    /// A builder that configures the validator for your instance of the Reedline engine
    /// # Example
    /// ```rust
    /// // Create a reedline object with validator support
    ///
    /// use reedline::{DefaultValidator, Reedline};
    ///
    /// let mut line_editor =
    /// Reedline::create().with_validator(Box::new(DefaultValidator));
    /// ```
    #[must_use]
    pub fn with_validator(mut self, validator: Box<dyn Validator>) -> Self {
        self.validator = Some(validator);
        self
    }

    /// A builder that configures the alternate text editor used to edit the line buffer
    ///
    /// You are responsible for providing a file path that is unique to this reedline session.
    /// The path is reedline's scratch file: it is created fresh for each edit (mode 0600 on
    /// unix), replacing a file or link already there, and removed afterwards. The command has
    /// to block until editing is done, since the file is read back as soon as it exits.
    ///
    /// # Example
    /// ```rust,no_run
    /// // Create a reedline object with vim as editor
    ///
    /// use reedline::Reedline;
    /// use std::env::temp_dir;
    /// use std::hash::{BuildHasher, RandomState};
    /// use std::process::Command;
    ///
    /// // a name nobody can guess, so nobody can occupy it first
    /// let unique = RandomState::new().hash_one(std::process::id());
    /// let temp = temp_dir().join(format!("reedline-{unique:x}.txt"));
    /// let mut command = Command::new("vim");
    /// // you can provide additional flags:
    /// command.arg("-p"); // open in a new vim tab
    /// // ...and the filename will be appended at the end of the command
    /// let mut line_editor = Reedline::create().with_buffer_editor(command, temp.clone());
    ///
    /// // optionally, {file}, {line}, and {col} placeholders can be used.
    /// // they will be replaced with the filename and the current cursor position,
    /// // both 1-based, with {col} counting graphemes from the line start
    /// let mut command = Command::new("hx");
    /// command.arg("{file}:{line}:{col}");
    /// let mut line_editor = Reedline::create().with_buffer_editor(command, temp.clone());
    ///
    /// // if {file} is omitted, the filename is still appended at the end,
    /// // as in the above example
    /// let mut command = Command::new("emacs");
    /// command.arg("+{line}:{col}");
    /// let mut line_editor = Reedline::create().with_buffer_editor(command, temp);
    /// ```
    ///
    /// A command with placeholders is rebuilt on every `OpenEditor` from its
    /// program, arguments, environment and working directory. Other settings on
    /// the `Command`, such as stdio redirection or `env_clear`, do not carry over.
    /// A command without placeholders is spawned as given.
    #[must_use]
    pub fn with_buffer_editor(
        mut self,
        command: impl Into<EditorCommand>,
        temp_file: PathBuf,
    ) -> Self {
        self.buffer_editor = Some(BufferEditor::new(command.into(), temp_file));
        self
    }

    /// Remove the current [`Validator`]
    #[must_use]
    pub fn disable_validator(mut self) -> Self {
        self.validator = None;
        self
    }

    /// Set a different prompt to be used after submitting each line
    #[must_use]
    pub fn with_transient_prompt(mut self, transient_prompt: Box<dyn Prompt>) -> Self {
        self.transient_prompt = Some(transient_prompt);
        self
    }

    /// A builder that configures semantic prompt markers for terminal integration.
    ///
    /// This enables semantic prompt support for terminals that support it, such as Ghostty.
    /// Use `Osc133Markers::boxed()` for standard terminal support or `Osc633Markers::boxed()`
    /// for VS Code integrated terminal support.
    #[must_use]
    pub fn with_semantic_markers(
        mut self,
        markers: Option<Box<dyn SemanticPromptMarkers>>,
    ) -> Self {
        self.painter.set_semantic_markers(markers);
        self
    }

    /// A builder which configures the edit mode for your instance of the Reedline engine
    #[must_use]
    pub fn with_edit_mode(mut self, edit_mode: Box<dyn EditMode>) -> Self {
        self.edit_mode = edit_mode;
        self
    }

    /// A builder that registers another edit mode as a standby, which a
    /// [`ReedlineEvent::SwitchMode`] can activate. The mode given to
    /// [`with_edit_mode`](Self::with_edit_mode) stays active until then, and
    /// the mode a switch replaces becomes a standby in turn.
    ///
    /// Registering appends, so a host that rebuilds its modes on every prompt
    /// clears them with [`clear_edit_modes`](Self::clear_edit_modes) first.
    #[must_use]
    pub fn with_additional_edit_mode(mut self, edit_mode: Box<dyn EditMode>) -> Self {
        self.standby_edit_modes.push(edit_mode);
        self
    }

    /// A builder that clears the standby edit modes registered with
    /// [`with_additional_edit_mode`](Self::with_additional_edit_mode), leaving
    /// the active one alone.
    #[must_use]
    pub fn clear_edit_modes(mut self) -> Self {
        self.standby_edit_modes.clear();
        self
    }

    /// A builder that adds a menu to the engine
    ///
    /// Menus are looked up by name (see [`ReedlineEvent::Menu`]), so a menu
    /// whose name is already taken replaces that menu, keeping its place in
    /// the order. The last menu added under a name wins, the same as for a
    /// key bound twice in [`crate::Keybindings`].
    #[must_use]
    pub fn with_menu(mut self, menu: ReedlineMenu) -> Self {
        match self
            .menus
            .iter_mut()
            .find(|existing| existing.name() == menu.name())
        {
            Some(existing) => *existing = menu,
            None => self.menus.push(menu),
        }
        self
    }

    /// A builder that clears the list of menus added to the engine
    #[must_use]
    pub fn clear_menus(mut self) -> Self {
        self.menus = Vec::new();
        self
    }

    /// A builder that adds abbreviations to the Reedline engine
    ///
    /// Overwrites any existing abbreviations with the same key.
    ///
    /// Note, by default abbreviations are expanded everywhere. To suppress expansion in certain
    /// syntactic positions (e.g. string literals), override [`Highlighter::should_expand_abbr`].
    ///
    /// Text from a bracketed paste, or one a [`PasteBurstHook`](crate::PasteBurstHook) detects, stays as it is. Any other paste
    /// reaches the engine as single keys, and its abbreviations are expanded like typed ones.
    pub fn with_abbreviations(mut self, abbreviations: HashMap<String, String>) -> Self {
        self.abbreviations.extend(abbreviations);
        self
    }

    /// A builder that adds the history item id
    #[must_use]
    pub fn with_history_session_id(mut self, session: Option<HistorySessionId>) -> Self {
        self.history_session_id = session;
        self
    }

    /// A builder that enables reedline changing the cursor shape based on the current edit mode.
    /// The current implementation sets the cursor shape when drawing the prompt.
    /// Do not use this if the cursor shape is set elsewhere, e.g. in the terminal settings or by ansi escape sequences.
    pub fn with_cursor_config(mut self, cursor_shapes: CursorConfig) -> Self {
        self.cursor_shapes = Some(cursor_shapes);
        self
    }

    /// A builder that configures whether reedline should immediately accept the input.
    pub fn with_immediately_accept(mut self, immediately_accept: bool) -> Self {
        self.immediately_accept = immediately_accept;
        self
    }

    /// A builder that configures an external break signal.
    ///
    /// When the [`AtomicBool`] is set to `true` by an external thread,
    /// [`Reedline::read_line()`] will return [`Signal::ExternalBreak`] with the
    /// current buffer contents. The flag is automatically reset to `false`
    /// after being consumed.
    pub fn with_break_signal(mut self, signal: Arc<AtomicBool>) -> Self {
        self.break_signal = Some(signal);
        self
    }

    /// Get a [`RepaintSignal`] handle that can trigger an in-place repaint of
    /// the prompt from another thread while [`Reedline::read_line()`] is
    /// running, avoiding interfering with current line edit.
    pub fn repaint_signal(&mut self) -> RepaintSignal {
        // The handle is created lazily on the first call; subsequent calls return clones
        self.repaint_signal
            .get_or_insert_with(RepaintSignal::default)
            .clone()
    }

    /// Get a [`TerminalTakenSignal`] for the host's completers to mark when they take the
    /// terminal, as running an interactive picker does.
    ///
    /// Reedline cannot see what a completer writes to the terminal, so it trusts the row
    /// it drew the prompt at until a completer marks the signal. A completer that writes
    /// to the screen or moves the cursor without marking leaves the next paint drawn
    /// from the wrong row. That holds for every host completer: the engine's, and the
    /// one each [`ReedlineMenu::WithCompleter`] menu runs. A host whose completers never
    /// touch the terminal does not need the signal.
    ///
    /// Every call returns a clone of the same handle.
    pub fn terminal_taken_signal(&self) -> TerminalTakenSignal {
        self.painter.terminal_taken_signal()
    }

    /// Returns the corresponding expected prompt style for the given edit mode
    pub fn prompt_edit_mode(&self) -> PromptEditMode {
        self.edit_mode.edit_mode()
    }

    /// Output the complete [`History`] chronologically, one line per entry:
    /// the item ID `!n` recalls it by, a tab and the command. The ID column
    /// is empty for an entry without one.
    pub fn print_history(&mut self) -> Result<()> {
        let history = self
            .history
            .search(SearchQuery::everything(SearchDirection::Forward, None))?;
        self.print_history_entries(&history)
    }

    /// Output the session's [`History`] chronologically, as
    /// [`Reedline::print_history`] does all of it.
    pub fn print_history_session(&mut self) -> Result<()> {
        let history = self.history.search(SearchQuery::everything(
            SearchDirection::Forward,
            self.get_history_session_id(),
        ))?;
        self.print_history_entries(&history)
    }

    /// One line per entry: its item ID, a tab and the command. An entry
    /// without an ID, which only a [`History`] from outside the crate
    /// hands out, gets an empty column: its position would not recall it,
    /// and could be the ID of another entry.
    fn print_history_entries(&mut self, history: &[HistoryItem]) -> Result<()> {
        for entry in history {
            let id = entry.id.map(|id| id.0.to_string()).unwrap_or_default();
            self.print_line(&format!("{id}\t{}", entry.command_line))?;
        }
        Ok(())
    }

    /// Output the history session id to the terminal
    pub fn print_history_session_id(&mut self) -> Result<()> {
        self.print_line(&format!(
            "History Session Id: {:?}",
            self.get_history_session_id()
        ))
    }

    /// Toggle between having a history that uses the history session id and one that does not
    pub fn toggle_history_session_matching(
        &mut self,
        session: Option<HistorySessionId>,
    ) -> Result<()> {
        self.history_session_id = match self.get_history_session_id() {
            Some(_) => None,
            None => session,
        };
        Ok(())
    }

    /// Read-only view of the history
    pub fn history(&self) -> &dyn History {
        &*self.history
    }

    /// Mutable view of the history
    pub fn history_mut(&mut self) -> &mut dyn History {
        &mut *self.history
    }

    /// Update the underlying [`History`] to/from disk
    pub fn sync_history(&mut self) -> std::io::Result<()> {
        // TODO: check for interactions in the non-submitting events
        self.history.sync()
    }

    /// Check if the last [`Reedline::read_line`] submitted a command.
    ///
    /// The context lasts until the next `read_line` starts. A call that returns
    /// anything but a non-empty [`Signal::Success`] leaves it unset, and calling
    /// [`Self::update_last_command_context`] then fails with a "No command run" error.
    pub fn has_last_command_context(&self) -> bool {
        matches!(
            self.history_last_run,
            HistoryLastRun::Stored(_) | HistoryLastRun::Excluded { current: true, .. }
        )
    }

    /// update the last history item with more information
    pub fn update_last_command_context(
        &mut self,
        f: &dyn Fn(HistoryItem) -> HistoryItem,
    ) -> crate::Result<()> {
        match mem::take(&mut self.history_last_run) {
            HistoryLastRun::Excluded {
                item,
                current: true,
                recalled,
            } => {
                self.history_last_run = HistoryLastRun::Excluded {
                    item: f(item),
                    current: true,
                    recalled,
                };
                Ok(())
            }
            HistoryLastRun::Stored(r) => {
                self.history_last_run = HistoryLastRun::Stored(r);
                self.history.update(r, f)
            }
            stale @ (HistoryLastRun::Excluded { current: false, .. } | HistoryLastRun::Empty) => {
                self.history_last_run = stale;
                Err(ReedlineError(ReedlineErrorVariants::OtherHistoryError(
                    "No command run",
                )))
            }
        }
    }

    /// Take the error of the last failed history save, if any.
    ///
    /// [`read_line`](Self::read_line) still returns the line when the [`History`]
    /// refuses to store it; the entry is then treated like an excluded one.
    /// Cleared on read, set at most once per `read_line`.
    pub fn take_history_save_error(&mut self) -> Option<ReedlineError> {
        self.history_save_error.take()
    }

    /// Wait for input and provide the user with a specified [`Prompt`].
    ///
    /// Returns a [`std::io::Result`] in which the `Err` type is [`std::io::Result`]
    /// and the `Ok` variant wraps a [`Signal`] which handles user inputs.
    pub fn read_line(&mut self, prompt: &dyn Prompt) -> Result<Signal> {
        raw_mode::enable()?;
        self.bracketed_paste.enter();
        self.kitty_protocol.enter();

        let result = self.read_line_helper(prompt);
        if result.is_err() {
            // The error is what to report, not a failure to show.
            let _ignore = self.painter.show_cursor();
        }

        self.bracketed_paste.exit();
        self.kitty_protocol.exit();
        // The read's own error is the one to report. On a terminal that went
        // away the mode cannot be put back either, and that failure would
        // replace the reason.
        let restored = terminal::disable_raw_mode();
        let signal = result?;
        restored?;
        Ok(signal)
    }

    /// Returns the current insertion point of the input buffer.
    pub fn current_insertion_point(&self) -> usize {
        self.editor.insertion_point()
    }

    /// Returns the current contents of the input buffer.
    pub fn current_buffer_contents(&self) -> &str {
        self.editor.get_buffer()
    }

    /// Returns the current selection range of the input buffer, otherwise None.
    pub fn current_selection(&self) -> Option<(usize, usize)> {
        self.editor.get_selection()
    }

    /// Writes `msg` to the terminal with a following line break, its control
    /// characters shown rather than sent
    fn print_line(&mut self, msg: &str) -> Result<()> {
        self.painter.paint_line(&escape_control(msg))
    }

    /// Clear the screen by printing enough whitespace to start the prompt or
    /// other output back at the first line of the terminal.
    pub fn clear_screen(&mut self) -> Result<()> {
        self.painter.clear_screen()?;
        self.painter.show_cursor()
    }

    /// Clear the screen and the scrollback buffer of the terminal
    pub fn clear_scrollback(&mut self) -> Result<()> {
        self.painter.clear_scrollback()?;
        self.painter.show_cursor()
    }

    /// Consume a pending external repaint request, returning whether one was
    /// pending. Any number of requests since the last check collapse into one.
    fn take_repaint_request(&self) -> bool {
        self.repaint_signal
            .as_ref()
            .is_some_and(RepaintSignal::take)
    }

    /// Whether the input loop must poll with a timeout instead of blocking
    /// indefinitely, so external triggers (break signal, repaint signal,
    /// external printer, idle callback) are noticed while waiting for input.
    fn input_needs_polling(&self) -> bool {
        self.break_signal.is_some()
            || self
                .repaint_signal
                .as_ref()
                .is_some_and(|sig| Arc::strong_count(&sig.flag) > 1)
            || self
                .external_printer
                .as_ref()
                .is_some_and(|printer| printer.needs_polling())
            || self.idle_callback.is_some()
    }

    /// Reset the per-call state at the start of a `read_line`, before anything
    /// can fail.
    ///
    /// Returns the state of a suspended editor (ExecuteHostCommand or
    /// ExternalBreak) for the painter to resume from.
    fn begin_read(&mut self) -> Option<PainterSuspendedState> {
        self.hide_hints = false;
        self.pending_keys.take();
        self.pending_text.clear();
        self.pending_count = self.edit_mode.pending_count();

        // The last command context belongs to the previous call. Only a
        // submit in this call may set it again, so a host command, Ctrl-C
        // or an empty Enter can't reach back and update an older entry.
        // An excluded item stays, since Up still recalls it.
        if let HistoryLastRun::Excluded { current, .. } = &mut self.history_last_run {
            *current = false;
        } else {
            self.history_last_run = HistoryLastRun::Empty;
        }

        // Repaint requests raised while no read_line was active are stale:
        // the fresh prompt painted below already reflects the latest state.
        self.take_repaint_request();

        self.suspended_state.take()
    }

    /// Helper implementing the logic for [`Reedline::read_line()`] to be wrapped
    /// in a `raw_mode` context.
    fn read_line_helper(&mut self, prompt: &dyn Prompt) -> Result<Signal> {
        input::ensure_tty_alive()?;
        let suspended_state = self.begin_read();
        self.painter
            .initialize_prompt_position(suspended_state.as_ref())?;
        self.repaint(prompt)?;
        if let ControlFlow::Break(signal) = self.process_unread_input(prompt)? {
            return Ok(signal);
        }

        loop {
            // Call idle callback if set (for processing external events like GUI updates)
            if let Some(ref mut callback) = self.idle_callback {
                callback();
                // The callback owns stdout while it runs and may have
                // written or moved the cursor. Re-verify the anchor on
                // the next paint.
                self.painter.invalidate_prompt_start_row();
            }

            if let Some(ref signal) = self.break_signal {
                if signal.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    let signal = signal.clone();
                    // What is typed so far is part of the buffer to hand over.
                    while !self.pending_keys.is_empty() {
                        if let ControlFlow::Break(exit) = self.give_up_pending_keys(prompt)? {
                            signal.store(true, std::sync::atomic::Ordering::Relaxed);
                            return Ok(exit);
                        }
                    }
                    let buffer = self.editor.get_buffer().to_string();
                    self.input_mode = InputMode::Regular;
                    self.suspended_state = Some(self.painter.state_before_suspension());
                    self.editor.reset_undo_stack();
                    return Ok(Signal::ExternalBreak(buffer));
                }
            }

            // Decide whether to poll before taking the repaint request. Nothing
            // wakes a blocked read, so a request must not land between the take
            // and the block. A handle count of 1 means every outside handle was
            // dropped before this read, so none can request after the take. A
            // higher count makes the loop poll and catch a later request on the
            // next pass.
            let needs_polling = self.input_needs_polling();
            // `Arc::strong_count` is a relaxed load and dropping an `Arc` is a
            // release decrement, so this fence makes a dropped handle's
            // `request_repaint` visible to the take below.
            fence(Ordering::Acquire);

            if self.take_repaint_request() {
                self.repaint(prompt)?;
            }

            if let Some(printer) = self.external_printer.as_mut() {
                let messages = printer.drain()?;
                if !messages.is_empty() {
                    self.painter.print_external_message(messages)?;
                    self.repaint(prompt)?;
                }
            }

            // A completion still in flight also forces polling, on top of
            // `needs_polling`, so its result is picked up without a key press.
            let status = self.completer.poll_completion();
            // Anything BUT idle means work is in flight. We need to keep polling.
            let completer_pending = status != CompletionStatus::Idle;

            if status == CompletionStatus::Ready {
                self.settle_completions(prompt)?;
            }

            let mut events: Vec<Event> = vec![];

            if !self.immediately_accept {
                let polling = (needs_polling || completer_pending).then_some(self.poll_interval);
                let sequence = self.pending_keys.wait(self.edit_mode.as_ref());
                if let Some(wait) = polling.into_iter().chain(sequence).min() {
                    if input::poll(wait)? {
                        events.push(input::read()?);
                    }
                } else {
                    // Block until we receive an event
                    events.push(input::read()?);
                }

                // Receive all events in the queue without blocking. Will stop when
                // a line of input is completed.
                while !Self::line_input_completed(&events) && input::poll(Duration::from_millis(0))?
                {
                    events.push(input::read()?);
                }

                // Wait for the rest of a resize before painting, since a resize
                // can query the cursor, when no painted frame is left to
                // follow. A paste is painted as it arrives: a paint writes only
                // the cells that changed (#907).
                let resize_wait = events.iter().any(|e| matches!(e, Event::Resize(_, _)));
                if resize_wait {
                    while !Self::line_input_completed(&events) && input::poll(POLL_WAIT)? {
                        events.push(input::read()?);
                    }
                }

                // Paste-burst oracle. Feed the just-collected plain chars to the
                // burst detector (a multi-char poll(0) batch is itself a paste
                // signal — normal typing yields ~1 char per read-loop iteration),
                // then, while a real burst is coalescing, keep draining the queue
                // past the `line_input_completed()` stop so a multi-line
                // paste lands in one batch. Fully gated on an installed hook, so
                // the no-hook path above is byte-for-byte unchanged.
                if let Some(hook) = self.paste_burst.clone() {
                    for c in events.iter().filter_map(burst_char) {
                        hook.on_char(c);
                    }
                    if hook.is_burst_active() {
                        loop {
                            if input::poll(hook.poll_timeout())? {
                                let event = input::read()?;
                                if let Some(c) = burst_char(&event) {
                                    hook.on_char(c);
                                }
                                events.push(event);
                            } else {
                                // Idle: the burst has settled, but do NOT reset
                                // the detector here — `process_input_batch` below
                                // still needs the live burst flag to reclassify
                                // this batch's embedded Enters as newlines. The
                                // reset happens once after the batch is processed
                                // (see `settle_paste_burst`).
                                break;
                            }
                        }
                    }
                }
            }

            // Process the batch unconditionally: in `immediately_accept` mode
            // `events` stays empty, but `process_input_batch` still pushes the
            // synthetic `Submit` and returns the buffer. Gating this call behind
            // `!immediately_accept` would spin the loop forever.
            let sequence_wait = self.pending_keys.wait(self.edit_mode.as_ref());
            let batch_result = if events.is_empty() && sequence_wait == Some(Duration::ZERO) {
                self.give_up_pending_keys(prompt)?
            } else {
                self.process_input_batch(prompt, events)?
            };
            self.settle_paste_burst();
            if let ControlFlow::Break(signal) = batch_result {
                return Ok(signal);
            }
        }
    }

    /// Returns true if the last collected event ends a line of input and the
    /// batch can be handed to the hosting application.
    ///
    /// Besides a plain `Enter`, a `Ctrl+J` (what a piped LF parses to in raw
    /// mode) also ends a line: without this, several LF-terminated lines that
    /// arrive in one drain merge into a single batch, and every line after the
    /// first is silently dropped when the batch breaks on the first submit.
    ///
    /// `Ctrl+J` is `Enter` in every insert keymap (emacs, vi and helix
    /// insert). In the other vi and helix modes it is unbound, so ending the
    /// drain there only adds a loop iteration and the line is unaffected.
    fn line_input_completed(events: &[Event]) -> bool {
        if let Some(event) = events.last() {
            matches!(
                event,
                Event::Key(KeyEvent {
                    code: KeyCode::Enter,
                    modifiers: KeyModifiers::NONE,
                    ..
                }) | Event::Key(KeyEvent {
                    code: KeyCode::Char('j'),
                    modifiers: KeyModifiers::CONTROL,
                    ..
                })
            )
        } else {
            false
        }
    }

    /// Reset the paste-burst detector once the batch that held a burst has been
    /// processed, which releases the burst flag before the next independent line
    /// (so a later human Enter submits instead of being absorbed).
    ///
    /// A batch without a burst does not reset it: the detector tells typing from
    /// a paste by its own clock. Some event sources hand over a single event per
    /// loop iteration, and resetting after each of those batches would keep the
    /// detector from ever counting up to its threshold.
    ///
    /// Kept out of the input loop so it is reachable from tests, which cannot
    /// drive the loop itself.
    fn settle_paste_burst(&self) {
        if let Some(hook) = &self.paste_burst {
            if hook.is_burst_active() {
                hook.settle();
            }
        }
    }

    /// Fold a finished completion request into the active menu, and honor the completions
    /// owed from when the request was made.
    ///
    /// Called when the completer reports [`CompletionStatus::Ready`]. Kept out of the
    /// input loop so it is reachable from tests, which cannot drive the loop itself.
    fn settle_completions(&mut self, prompt: &dyn Prompt) -> Result<()> {
        let Some(menu_index) = self.menus.iter().position(|menu| menu.is_active()) else {
            // No menu to answer to, so nothing can still be owed.
            self.deferred_menu_completion = None;
            return Ok(());
        };

        let menu = &mut self.menus[menu_index];
        // The request this menu was waiting on finished, so repopulate it.
        menu.update_values(
            &mut self.editor,
            self.completer.as_mut(),
            self.history.as_ref(),
        );
        // The new values put the selection back on the first entry, so a move
        // made over the old ones, or before any were shown, chose none of these.
        self.menu_navigated = false;
        let menu = &self.menus[menu_index];
        let still_provisional = menu.results_are_provisional();

        let owed = self
            .deferred_menu_completion
            .as_ref()
            .is_some_and(|deferred| deferred.still_applies(menu, &self.editor));

        // Values were just refreshed above, so the menu must not re-fetch them.
        let accept_lone_value =
            owed && !still_provisional && self.decide_menu_completion(menu_index, true);

        // Spent once a final answer had its say, so it cannot act on a later one.
        // Provisional results decided nothing, so the arm outlives them.
        if !still_provisional {
            self.deferred_menu_completion = None;
        }

        if accept_lone_value {
            // With a menu active this replaces in the buffer and deactivates, rather than
            // submitting the line.
            self.accept_lone_value(prompt)?;
        }

        // One paint for every outcome, since painting the menu and then the accepted or
        // extended line would flicker on each completion.
        self.repaint(prompt)
    }

    /// Accept the active menu's lone suggestion, through the `Enter` that replaces it in
    /// the buffer and closes the menu. A lone suggestion counts as chosen, so a menu
    /// built `with_preselect(false)` takes it too instead of submitting the line.
    fn accept_lone_value(&mut self, prompt: &dyn Prompt) -> io::Result<EventStatus> {
        self.menu_navigated = true;
        self.handle_editor_event(prompt, ReedlineEvent::Enter)
    }

    /// Let the open menu draw its selection only once an entry is chosen. Called
    /// before each paint.
    fn sync_menu_selection(&mut self) {
        if let Some(index) = self.menus.iter().position(|menu| menu.is_active()) {
            let shown = !self.menu_choice_pending(index);
            self.menus[index].set_selection_shown(shown);
        }
    }

    /// Move through the open menu, which chooses the entry the move ends on.
    ///
    /// With nothing chosen yet, a move that `lands_on_first` only chooses the
    /// first entry, where the selection already rests, instead of going past
    /// it. Without an open menu the key stays free for another binding.
    fn move_in_menu(&mut self, event: MenuEvent, lands_on_first: bool) -> EventStatus {
        let Some(index) = self.menus.iter().position(|menu| menu.is_active()) else {
            return EventStatus::Inapplicable;
        };
        if !(lands_on_first && self.menu_choice_pending(index)) {
            self.menus[index].menu_event(event);
        }
        self.menu_navigated = true;
        EventStatus::Handled
    }

    /// Whether the active menu at `index` has no entry chosen: built
    /// `with_preselect(false)`, and the user has not moved to one since it last
    /// refiltered.
    fn menu_choice_pending(&self, index: usize) -> bool {
        !self.menus[index].settings().preselects() && !self.menu_navigated
    }

    /// The completion an opening menu applies to the line: a lone suggestion is accepted
    /// outright, otherwise the prefix the suggestions share is spliced in. Returns whether
    /// the caller should accept that lone suggestion.
    ///
    /// Both the [`Menu`](ReedlineEvent::Menu) event and the deferred replay in
    /// [`settle_completions`](Self::settle_completions) decide this, and they have to
    /// decide it identically. `values_updated` says whether the caller already refreshed
    /// the menu's values, so they are not fetched twice.
    fn decide_menu_completion(&mut self, menu_index: usize, values_updated: bool) -> bool {
        let menu = &mut self.menus[menu_index];

        let accept_lone_value = if self.quick_completions && menu.can_quick_complete() {
            if !values_updated {
                menu.update_values(
                    &mut self.editor,
                    self.completer.as_mut(),
                    self.history.as_ref(),
                );
            }
            // Accepting a lone *stale* value is refused downstream, since its span
            // belongs to another line, so the menu would close over a completion that
            // never happened.
            menu.get_values().len() == 1 && !menu.results_are_provisional()
        } else {
            false
        };

        if !accept_lone_value {
            self.partially_complete(menu_index, values_updated || self.quick_completions);
        }

        accept_lone_value
    }

    /// Splice the prefix the menu's values share into the line, when partial
    /// completions are on, and note it as the menu's for a
    /// [`MenuCancel`](ReedlineEvent::MenuCancel) to take back. Every partial
    /// completion goes through here, so none is missed. Returns whether the line
    /// changed.
    fn partially_complete(&mut self, menu_index: usize, values_updated: bool) -> bool {
        if !self.partial_completions {
            return false;
        }
        let spliced = self.menus[menu_index].can_partially_complete(
            values_updated,
            &mut self.editor,
            self.completer.as_mut(),
            self.history.as_ref(),
        );
        if spliced {
            if let Some(origin) = &mut self.menu_origin {
                origin.left = Some(self.editor.get_buffer().to_string());
            }
        }
        spliced
    }

    /// Translate and run a batch of input.
    ///
    /// A [`ReedlineEvent::SwitchMode`] moves the mode only when it runs, so the
    /// keys after one wait until then and are read in the mode it lands in.
    fn process_input_batch(
        &mut self,
        prompt: &dyn Prompt,
        events: Vec<Event>,
    ) -> Result<ControlFlow<Signal>> {
        self.process_input(prompt, events.into_iter().map(Input::Fresh).collect())
    }

    fn process_input(
        &mut self,
        prompt: &dyn Prompt,
        mut input: VecDeque<Input>,
    ) -> Result<ControlFlow<Signal>> {
        let mut waited = self.pending_keys.len();
        let keys_waited = waited > 0;
        loop {
            let flow = self.process_input_until_switch(prompt, &mut input, &mut waited)?;
            if flow.is_break() && keys_waited {
                // Typed after a key that ends the read, though that key had
                // not run yet, so they are for the next line.
                self.unread_input = input;
                return Ok(flow);
            }
            if flow.is_break() || input.is_empty() {
                return Ok(flow);
            }
        }
    }

    fn process_unread_input(&mut self, prompt: &dyn Prompt) -> Result<ControlFlow<Signal>> {
        let input = std::mem::take(&mut self.unread_input);
        if input.is_empty() {
            return Ok(ControlFlow::Continue(()));
        }
        self.process_input(prompt, input)
    }

    /// Stop waiting for the rest of a key sequence, and run what the pending
    /// keys mean without it.
    fn give_up_pending_keys(&mut self, prompt: &dyn Prompt) -> Result<ControlFlow<Signal>> {
        let input = self.pending_keys.give_up(self.edit_mode.as_ref());
        self.process_input(prompt, input.into())
    }

    /// The [`pending_text`](Self::pending_text) of the keys pending now. None in
    /// a mode where a character is a command.
    fn text_of_pending_keys(&self) -> String {
        if self.edit_mode.edit_mode().rest_policy() != RestPolicy::Between {
            return String::new();
        }
        self.pending_keys.text(self.edit_mode.as_ref())
    }

    /// Hand an event from the terminal to the edit mode, or `None` when a key
    /// sequence takes it. What that decides goes back in front of `input`.
    fn parse_fresh(&mut self, event: Event, input: &mut VecDeque<Input>) -> Option<ReedlineEvent> {
        // Reclassify a newline key (bare `Enter`, or `Ctrl-J` for a raw LF)
        // that the oracle judges paste-embedded into a newline even when a
        // full burst was NOT detected (a short fast paste, e.g. `aa\nbb`,
        // whose lines never reach the burst char threshold), so it does not
        // submit mid-paste. Only a `Press` is reclassified (the kitty
        // enhancement also emits a Release); a Release is rejected by
        // `ReedlineRawEvent::try_from` and inserts nothing.
        let pasted_newline = is_pasted_newline(&event)
            && self
                .paste_burst
                .as_ref()
                .is_some_and(|hook| hook.enter_is_newline());
        // These have no place in a sequence, so one that is pending ends
        // before them. A resize or a focus change is not the user's answer to
        // it.
        let ends_sequence = pasted_newline
            || matches!(
                event,
                Event::Paste(_)
                    | Event::Mouse(MouseEvent {
                        kind: MouseEventKind::Down(_),
                        ..
                    })
            );
        if ends_sequence && !self.pending_keys.is_empty() {
            input.push_front(Input::Fresh(event));
            prepend(input, self.pending_keys.give_up(self.edit_mode.as_ref()));
            return None;
        }
        if pasted_newline {
            self.edit_mode.take_count();
            return Some(ReedlineEvent::Edit(vec![EditCommand::InsertNewline]));
        }
        match ReedlineRawEvent::try_from(event).ok()?.into() {
            Event::Key(key) => {
                prepend(
                    input,
                    self.pending_keys.advance(key, self.edit_mode.as_ref()),
                );
                None
            }
            event => Some(self.parse_event(event)),
        }
    }

    /// Translate and run `input` up to and including the first key bound to a
    /// [`ReedlineEvent::SwitchMode`], leaving the rest in the queue.
    ///
    /// `waited` is how many keys are left that waited for a sequence. They run
    /// one by one and are painted before what comes after them, as if they had
    /// not waited: a click or a key that moves in an open menu needs the screen
    /// with them on it.
    fn process_input_until_switch(
        &mut self,
        prompt: &dyn Prompt,
        input: &mut VecDeque<Input>,
        waited: &mut usize,
    ) -> Result<ControlFlow<Signal>> {
        // Convert `Event` into `ReedlineEvent`. Also, fuse consecutive
        // `ReedlineEvent::EditCommand` into one. Also, if there're multiple
        // `ReedlineEvent::Resize`, only keep one, at the place of the first and with the size of
        // the last: events after it see the screen as resized, and none is judged by a layout
        // that is gone.
        let mut reedline_events: Vec<ReedlineEvent> = vec![];
        let drawn = std::mem::take(&mut self.pending_text);
        let drawn_count = self.pending_count.take();
        let mut sequence_completed = false;
        let mode_before = self.edit_mode.edit_mode();
        // Where in `reedline_events` the batch switches the mode, and to which.
        let mut mode_switches: Vec<(usize, PromptEditMode)> = vec![];
        // A detected paste burst is handled as ONE unit, bypassing the per-event
        // parse below. Routing each pasted char through `parse_event` is fragile:
        // any event that maps to a non-`Edit` reedline event (a `/` slash-menu
        // trigger, a menu/history action, an un-reclassified Enter) hits the
        // fusing branch that FLUSHES the accumulated raw edits mid-loop
        // (`std::mem::take`), committing raw pasted text to the buffer before a
        // placeholder can replace it — the raw-text-leak + stray-newline bug.
        // Instead, collect the whole burst's content directly (chars + embedded
        // newlines, in order) and emit exactly one `InsertString`: a placeholder
        // from the host, or the raw text if the host declines to reference-ify
        // it. Fully gated on `burst_batch` (only true when a hook is installed
        // AND a real burst was detected), so normal typing and the no-hook path
        // are byte-for-byte unchanged.
        let burst_batch = self
            .paste_burst
            .as_ref()
            .is_some_and(|h| h.is_burst_active());
        // A resize is kept whichever arm parses the batch: the burst drain
        // pushes every event it reads, so a resize arriving mid-paste lands in
        // the burst batch too and must not be swallowed there. A burst only
        // inserts text, so its resize follows the insert.
        let mut resize = None;
        if burst_batch {
            let mut coalesced = String::new();
            // The start of the paste may look like the start of a sequence.
            // Other keys are not part of it and run first.
            let mode = self.edit_mode.as_ref();
            let pending = if self.pending_keys.text(mode).is_empty() {
                for input in self.pending_keys.give_up(mode) {
                    reedline_events.push(match input {
                        Input::Fresh(event) => self.parse_event(event),
                        Input::Single(key) => self.parse_event(Event::Key(key)),
                        Input::Bound(event) => event.repeated(self.edit_mode.take_count()),
                    });
                }
                vec![]
            } else {
                self.pending_keys.take()
            };
            // A paste is not what a count was typed for.
            self.edit_mode.take_count();
            // Every Enter drained into this batch is coalesced as an embedded
            // newline, never a submit. An Enter only reaches this loop by
            // being drained while `is_burst_active` stayed latched true, which
            // only happens inside the poll-timeout idle window that keeps the
            // burst coalescing (see the drain loop above) — i.e. it arrived at
            // machine paste speed, not from a human keypress. A real human
            // submit Enter, typed after the paste, lands past that idle
            // window: the drain loop has already stopped and `settle` has
            // already run by the time it is read, so it starts the *next*
            // batch instead, where it is handled as an ordinary submit.
            for input in pending.into_iter().chain(input.drain(..)) {
                let event = match input {
                    Input::Fresh(event) => event,
                    Input::Single(key) => Event::Key(key),
                    Input::Bound(event) => {
                        reedline_events.push(event);
                        continue;
                    }
                };
                if let Some(c) = burst_char(&event) {
                    coalesced.push(c);
                    continue;
                }
                if is_pasted_newline(&event) {
                    coalesced.push('\n');
                    continue;
                }
                match event {
                    // A pasted tab is part of the text. Left to the catch-all
                    // below it would be dropped from the insert.
                    Event::Key(KeyEvent {
                        code: KeyCode::Tab,
                        modifiers: KeyModifiers::NONE,
                        kind: KeyEventKind::Press,
                        ..
                    }) => {
                        coalesced.push('\t');
                    }
                    Event::Resize(x, y) => resize = Some((x, y)),
                    // Release events and any other keys are paste artifacts here.
                    _ => {}
                }
            }
            if !coalesced.is_empty() {
                let insert = self
                    .paste_burst
                    .clone()
                    .and_then(|h| h.resolve_burst(&coalesced))
                    .unwrap_or(coalesced);
                reedline_events.push(ReedlineEvent::Edit(vec![EditCommand::InsertString(insert)]));
            }
        } else {
            let mut edits = vec![];
            let menu_open = self.active_menu().is_some();
            self.edit_mode.set_menu_open(menu_open);
            // Where the batch's resize is among `reedline_events`, once there is one.
            let mut resize_at: Option<usize> = None;
            while let Some(next) = input.pop_front() {
                let mode = self.edit_mode.edit_mode();
                let event = match next {
                    Input::Fresh(event) => match self.parse_fresh(event, input) {
                        Some(event) => event,
                        None => continue,
                    },
                    Input::Single(key) => self.parse_event(Event::Key(key)),
                    Input::Bound(event) => {
                        sequence_completed = true;
                        event.repeated(self.edit_mode.take_count())
                    }
                };
                let switches_when_run = event.contains_switch_mode();
                let switched = self.edit_mode.edit_mode() != mode;
                if switched {
                    // What was typed so far belongs to the mode being left.
                    flush_edits(&mut edits, &mut reedline_events);
                    mode_switches.push((reedline_events.len(), self.edit_mode.edit_mode()));
                }
                match event {
                    ReedlineEvent::Edit(edit) if !switched => {
                        if self.abbreviations.is_empty() {
                            edits.extend(edit);
                        } else {
                            // Flush right after `InsertChar(' ')` so space-triggered
                            // abbreviation expansion runs at each word boundary even when
                            // multiple keystrokes arrive in one coalesced batch.
                            for cmd in edit {
                                let is_space = matches!(cmd, EditCommand::InsertChar(' '));
                                edits.push(cmd);
                                if is_space {
                                    flush_edits(&mut edits, &mut reedline_events);
                                }
                            }
                        }
                    }
                    ReedlineEvent::Resize(x, y) => match resize_at {
                        // Later sizes replace the first, which keeps its place.
                        Some(at) => reedline_events[at] = ReedlineEvent::Resize(x, y),
                        None => {
                            flush_edits(&mut edits, &mut reedline_events);
                            resize_at = Some(reedline_events.len());
                            reedline_events.push(ReedlineEvent::Resize(x, y));
                        }
                    },
                    event => {
                        flush_edits(&mut edits, &mut reedline_events);
                        reedline_events.push(event);
                    }
                }
                if *waited > 0 {
                    *waited -= 1;
                    break;
                }
                if switches_when_run {
                    break;
                }
            }
            flush_edits(&mut edits, &mut reedline_events);
        }
        if let Some((x, y)) = resize {
            reedline_events.push(ReedlineEvent::Resize(x, y));
        }
        // The synthetic `Submit` of `immediately_accept` mode is pushed after
        // both arms: nothing is read in that mode, so `events` is empty and the
        // burst arm would insert nothing, but a hook that reports
        // `is_burst_active()` before anything was fed to it must still not
        // keep `read_line` spinning without a submit.
        if self.immediately_accept {
            reedline_events.push(ReedlineEvent::Submit);
        }

        // The mode machine has parsed the whole batch. Each event runs under
        // the rest policy of the mode it was typed in: text typed before an
        // `Esc` must not have its caret pulled back by vi normal mode. The key
        // that switches already runs under the new policy, so a command it
        // issued (e.g. the Esc→normal grapheme step-back) resolves there. This
        // does not commit the cursor — the commands settle it, and the
        // pre-paint `set_edit_mode` below still clamps no-command switches.
        let mode_after = self.edit_mode.edit_mode();
        let mut mode = mode_before;
        let mut mode_switches = mode_switches.into_iter().peekable();
        self.editor.sync_edit_mode(mode.clone());

        // Handle reedline events.
        let mut need_repaint = false;
        // A sequence takes its keys off the line before it runs, and a key the
        // count typed for it, since it may leave the editor without another
        // paint.
        let count_used = drawn_count.is_some() && self.edit_mode.pending_count().is_none();
        if (sequence_completed && !drawn.is_empty()) || count_used {
            self.repaint(prompt)?;
        }
        for (index, event) in reedline_events.into_iter().enumerate() {
            // Once an event has switched the mode itself, that one counts.
            if self.edit_mode.edit_mode() == mode_after {
                // Settle the cursor after what ran so far, as the repaint
                // between two batches would.
                self.editor.set_edit_mode(mode.clone());
                while let Some((_, next)) = mode_switches.next_if(|&(at, _)| at <= index) {
                    self.editor.sync_edit_mode(next.clone());
                    mode = next;
                }
                self.batch_mode = Some(mode.clone());
            }
            let status = self.handle_event(prompt, event);
            self.batch_mode = None;
            match status? {
                EventStatus::Exits(signal) => {
                    // Check if we are merely suspended (to process an ExecuteHostCommand event)
                    // or if we're about to quit the editor.
                    if self.suspended_state.is_none() {
                        // We are about to quit the editor, move the cursor below the input
                        // area, for external commands or new read_line call
                        self.painter.move_cursor_to_end()?;
                    }
                    // A clear earlier in this batch left it hidden and no
                    // paint follows. The exit is what to report, so a failed
                    // show must not turn it into an error.
                    let _ignore = self.painter.show_cursor();
                    return Ok(ControlFlow::Break(signal));
                }
                EventStatus::Handled => {
                    need_repaint = true;
                }
                EventStatus::Inapplicable => {
                    // Nothing changed, no need to repaint
                }
            }
        }
        self.editor.sync_edit_mode(self.edit_mode.edit_mode());
        // A command-less mode transition adopts a new rest policy via
        // `sync_edit_mode` but emits nothing to commit the cursor. Force the
        // settle (and a repaint) so it doesn't stay unsettled until the next
        // command.
        if self.editor.policy_unsettled() {
            need_repaint = true;
        }
        self.pending_text = self.text_of_pending_keys();
        self.pending_count = self.edit_mode.pending_count();
        need_repaint |= self.pending_text != drawn || self.pending_count != drawn_count;
        if need_repaint {
            // Sync the editor's edit mode before painting so the cursor is
            // normalized under the current rest policy. A mode change that
            // bypasses the command path (e.g. Esc → Vi normal) otherwise
            // wouldn't clamp until the next command, painting the cursor past
            // the last grapheme for a frame.
            let mode = self.edit_mode.edit_mode();
            self.editor.set_edit_mode(mode);
            self.repaint(prompt)?;
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Have the edit mode translate an event no key sequence took.
    fn parse_event(&mut self, event: Event) -> ReedlineEvent {
        match ReedlineRawEvent::try_from(event) {
            Ok(event) => self.edit_mode.parse_event(event),
            Err(()) => ReedlineEvent::None,
        }
    }

    fn handle_event(&mut self, prompt: &dyn Prompt, event: ReedlineEvent) -> Result<EventStatus> {
        if self.input_mode == InputMode::HistorySearch {
            self.handle_history_search_event(prompt, event)
        } else {
            self.handle_editor_event(prompt, event)
        }
    }

    fn handle_history_search_event(
        &mut self,
        prompt: &dyn Prompt,
        event: ReedlineEvent,
    ) -> io::Result<EventStatus> {
        match event {
            ReedlineEvent::Repeat { count, event } => self.repeat_event(prompt, count, *event),
            ReedlineEvent::Multiple(events) => {
                // vi and helix send `Esc` as a list. Each event goes to
                // whoever takes input by the time it is its turn: once one
                // of them has left the search, the rest are for the line.
                let mut latest_signal = EventStatus::Inapplicable;
                let mut events = events.into_iter();
                while let Some(event) = events.next() {
                    // An edit the search has no use for leaves it and is
                    // dropped. In a list that is the wrong reading: vi and
                    // helix send `Enter` from normal mode behind an edit that
                    // tidies the line, and leaving on that edit would hand
                    // `Enter` to the line and submit what was there before
                    // the search. Such an edit is skipped, so only an event
                    // the search knows how to end on ends it.
                    if self.input_mode == InputMode::HistorySearch
                        && matches!(&event, ReedlineEvent::Edit(commands)
                            if !edits_history_search_query(commands))
                    {
                        continue;
                    }
                    match self.handle_event(prompt, event)? {
                        EventStatus::Handled => latest_signal = EventStatus::Handled,
                        EventStatus::Inapplicable => {}
                        EventStatus::Exits(signal) => {
                            self.switch_modes_after_exit(events);
                            return Ok(EventStatus::Exits(signal));
                        }
                    }
                }
                Ok(latest_signal)
            }
            ReedlineEvent::UntilFound(events) => {
                for event in events {
                    match self.handle_history_search_event(prompt, event)? {
                        EventStatus::Inapplicable => {
                            // Try again with the next event handler
                        }
                        success => {
                            return Ok(success);
                        }
                    }
                }
                // No candidate applied, so nothing changed: report that, which
                // also lets an enclosing `UntilFound` keep trying.
                Ok(EventStatus::Inapplicable)
            }
            ReedlineEvent::CtrlD => {
                if self.editor.is_empty() {
                    self.input_mode = InputMode::Regular;
                    self.editor.reset_undo_stack();
                    Ok(EventStatus::Exits(Signal::CtrlD))
                } else {
                    self.run_history_commands(&[EditCommand::Delete])?;
                    Ok(EventStatus::Handled)
                }
            }
            ReedlineEvent::CtrlC => {
                self.input_mode = InputMode::Regular;
                // The line from before the search, not the search query. It is
                // abandoned like any other, so the next read starts empty.
                self.cancel_line(prompt)
            }
            ReedlineEvent::ClearScreen => {
                self.painter.clear_screen()?;
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::ClearScrollback => {
                self.painter.clear_scrollback()?;
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::Enter
            | ReedlineEvent::HistoryHintComplete
            | ReedlineEvent::Submit
            | ReedlineEvent::SubmitOrNewline => {
                if let Some(string) = self.history_cursor.string_at_cursor() {
                    self.editor
                        .set_buffer(string, UndoBehavior::CreateUndoPoint);
                }

                self.input_mode = InputMode::Regular;
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::ExecuteHostCommand(host_command) => {
                self.suspended_state = Some(self.painter.state_before_suspension());
                Ok(EventStatus::Exits(Signal::HostCommand(host_command)))
            }
            ReedlineEvent::Edit(commands) => {
                self.run_history_commands(&commands)?;
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::Mouse {
                column,
                row,
                button,
            } => {
                if button == MouseButton::Left {
                    self.handle_mouse_click(column, row)?;
                }
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::Resize(width, height) => {
                self.painter.handle_resize(width, height);
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::Repaint => {
                // A handled Event causes a repaint
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::PreviousHistory | ReedlineEvent::Up | ReedlineEvent::SearchHistory => {
                self.history_cursor.back(self.history.as_ref())?;
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::NextHistory | ReedlineEvent::Down => {
                self.history_cursor.forward(self.history.as_ref())?;
                // Hacky way to ensure that we don't fall of into failed search going forward
                if self.history_cursor.string_at_cursor().is_none() {
                    self.history_cursor.back(self.history.as_ref())?;
                }
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::Esc => {
                self.input_mode = InputMode::Regular;
                Ok(EventStatus::Handled)
            }
            // TODO: Check if events should be handled
            ReedlineEvent::Right
            | ReedlineEvent::Left
            | ReedlineEvent::ToStart
            | ReedlineEvent::ToEnd
            | ReedlineEvent::FirstHistory
            | ReedlineEvent::LeaveHistory
            | ReedlineEvent::None
            | ReedlineEvent::HistoryHintWordComplete
            | ReedlineEvent::OpenEditor
            | ReedlineEvent::Menu(_)
            | ReedlineEvent::MenuAccept
            | ReedlineEvent::MenuCancel
            | ReedlineEvent::MenuNext
            | ReedlineEvent::MenuPrevious
            | ReedlineEvent::MenuUp
            | ReedlineEvent::MenuDown
            | ReedlineEvent::MenuLeft
            | ReedlineEvent::MenuRight
            | ReedlineEvent::MenuPageNext
            | ReedlineEvent::MenuPagePrevious
            | ReedlineEvent::SwitchMode(_) => Ok(EventStatus::Inapplicable),
        }
    }

    /// Run `event` `count` times for [`ReedlineEvent::Repeat`], whose docs
    /// carry the rules.
    fn repeat_event(
        &mut self,
        prompt: &dyn Prompt,
        count: usize,
        event: ReedlineEvent,
    ) -> io::Result<EventStatus> {
        if !event.repeats() {
            return self.handle_event(prompt, event);
        }
        let searching = self.input_mode == InputMode::HistorySearch;
        let (count, event) = match event {
            ReedlineEvent::Edit(mut commands)
                if !searching && matches!(commands.as_slice(), [command] if command.cuts()) =>
            {
                let command = Box::new(commands.remove(0));
                let repeat = EditCommand::Repeat { count, command };
                (1, ReedlineEvent::Edit(vec![repeat]))
            }
            event => (count.min(MAX_COUNT), event),
        };

        let mut status = EventStatus::Inapplicable;
        for _ in 0..count {
            match self.handle_event(prompt, event.clone())? {
                EventStatus::Handled => status = EventStatus::Handled,
                EventStatus::Inapplicable => break,
                exits => return Ok(exits),
            }
            // The rest was meant for the search this run has left.
            if searching && self.input_mode != InputMode::HistorySearch {
                break;
            }
        }
        Ok(status)
    }

    /// Run what is left of a `Multiple` once one of its events has ended the
    /// read: the `SwitchMode` events and nothing else.
    ///
    /// The exit already decided what goes back to the host, so an edit after
    /// it would land in the buffer of the next prompt and a second exit would
    /// replace the first. A mode switch is the one thing still worth doing,
    /// since a binding like `[ExecuteHostCommand, SwitchMode]` means to come
    /// back from the command in that mode (#1070).
    fn switch_modes_after_exit(&mut self, rest: impl Iterator<Item = ReedlineEvent>) {
        for event in rest {
            if matches!(event, ReedlineEvent::SwitchMode(_)) {
                self.change_edit_mode(event);
            }
        }
    }

    fn handle_editor_event(
        &mut self,
        prompt: &dyn Prompt,
        event: ReedlineEvent,
    ) -> io::Result<EventStatus> {
        match event {
            ReedlineEvent::Menu(name) => {
                if self.active_menu().is_none() {
                    if let Some(index) = self.menus.iter().position(|menu| menu.name() == name) {
                        self.menu_origin = Some(MenuOrigin::of(&self.editor));
                        self.menu_navigated = false;
                        self.menus[index].menu_event(MenuEvent::Activate(self.quick_completions));

                        if self.decide_menu_completion(index, false) {
                            return self.accept_lone_value(prompt);
                        }

                        // A final answer already had its say above, so only a
                        // provisional one leaves anything owed. With neither option set
                        // nothing queried the completer, so this reads the default
                        // `false` and the menu paints as it always has.
                        if self.menus[index].results_are_provisional() {
                            self.deferred_menu_completion = Some(DeferredMenuCompletion::new(
                                &self.menus[index],
                                &self.editor,
                            ));
                        }

                        return Ok(EventStatus::Handled);
                    }
                }
                Ok(EventStatus::Inapplicable)
            }
            ReedlineEvent::MenuAccept => {
                // Where a menu's claim on a keypress is decided, for the submit
                // events that offer it one as much as for a binding that wants
                // the accept alone. A menu declines the keypress unless it can
                // splice something: with no suggestions there is nothing to
                // take, and a *stale* value is refused downstream because its
                // span belongs to another line, so accepting one would close
                // the menu over a completion that never happened. Declining
                // leaves the key to reach the line instead of appearing dead.
                // A menu built `with_preselect(false)` declines too while the
                // user has not moved to an entry, so Enter submits the line.
                let Some(index) = self.menus.iter().position(|menu| menu.is_active()) else {
                    return Ok(EventStatus::Inapplicable);
                };
                if self.menu_choice_pending(index) {
                    return Ok(EventStatus::Inapplicable);
                }
                let menu = &mut self.menus[index];
                if menu.get_values().is_empty() || menu.results_are_provisional() {
                    return Ok(EventStatus::Inapplicable);
                }
                menu.replace_in_buffer(&mut self.editor);
                menu.menu_event(MenuEvent::Deactivate);
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::MenuCancel => {
                if self.active_menu().is_none() {
                    return Ok(EventStatus::Inapplicable);
                }
                let origin = self.menu_origin.take();
                self.deactivate_menus();
                if let Some(MenuOrigin {
                    line,
                    left: Some(left),
                }) = origin
                {
                    if self.editor.get_buffer() == left {
                        self.editor
                            .set_line_buffer(line, UndoBehavior::CreateUndoPoint);
                    }
                }
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::MenuNext => {
                if let Some(index) = self.menus.iter().position(|menu| menu.is_active()) {
                    let menu = &self.menus[index];
                    // The second route to the lone-value accept, so it carries the same
                    // provisional guard as `decide_menu_completion`: accepting a lone
                    // *stale* value is refused downstream, but the `Enter` would still
                    // deactivate the menu, closing it over a completion that never
                    // happened.
                    if menu.get_values().len() == 1
                        && menu.can_quick_complete()
                        && !menu.results_are_provisional()
                    {
                        self.accept_lone_value(prompt)
                    } else {
                        self.partially_complete(index, self.quick_completions);
                        Ok(self.move_in_menu(MenuEvent::NextElement, true))
                    }
                } else {
                    Ok(EventStatus::Inapplicable)
                }
            }
            ReedlineEvent::MenuPrevious => Ok(self.move_in_menu(MenuEvent::PreviousElement, false)),
            ReedlineEvent::MenuUp => Ok(self.move_in_menu(MenuEvent::MoveUp, false)),
            ReedlineEvent::MenuDown => Ok(self.move_in_menu(MenuEvent::MoveDown, true)),
            ReedlineEvent::MenuLeft => Ok(self.move_in_menu(MenuEvent::MoveLeft, false)),
            ReedlineEvent::MenuRight => Ok(self.move_in_menu(MenuEvent::MoveRight, true)),
            ReedlineEvent::MenuPageNext => Ok(self.move_in_menu(MenuEvent::NextPage, false)),
            ReedlineEvent::MenuPagePrevious => {
                Ok(self.move_in_menu(MenuEvent::PreviousPage, false))
            }
            ReedlineEvent::HistoryHintComplete => Ok(self.accept_history_hint(true)),
            ReedlineEvent::HistoryHintWordComplete => Ok(self.accept_history_hint(false)),
            ReedlineEvent::Esc => {
                // Nothing to cancel is reported as such, so a binding like
                // `UntilFound([Esc, ExecuteHostCommand(..)])` can fall through.
                let had_menu = self.active_menu().is_some();
                let had_selection = self.editor.cursor_is_a_selection();
                self.deactivate_menus();
                self.editor.clear_selection();
                Ok(if had_menu || had_selection {
                    EventStatus::Handled
                } else {
                    EventStatus::Inapplicable
                })
            }
            ReedlineEvent::CtrlD => {
                if self.editor.is_empty() {
                    self.editor.reset_undo_stack();
                    Ok(EventStatus::Exits(Signal::CtrlD))
                } else {
                    self.run_edit_commands(&[EditCommand::Delete]);
                    Ok(EventStatus::Handled)
                }
            }
            ReedlineEvent::CtrlC => {
                self.deactivate_menus();
                self.cancel_line(prompt)
            }
            ReedlineEvent::ClearScreen => {
                self.deactivate_menus();
                self.painter.clear_screen()?;
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::ClearScrollback => {
                self.deactivate_menus();
                self.painter.clear_scrollback()?;
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::Enter => {
                if self.menu_took_the_key(prompt)? {
                    return Ok(EventStatus::Handled);
                }
                #[cfg(feature = "bashisms")]
                if let Some(event) = self.parse_bang_command() {
                    return self.handle_editor_event(prompt, event);
                }
                if let Some(event) = self.try_expand_abbreviation_at_cursor(true) {
                    self.handle_editor_event(prompt, event)?;
                }

                let buffer = self.editor.get_buffer().to_string();
                match self.validator.as_mut().map(|v| v.validate(&buffer)) {
                    None | Some(ValidationResult::Complete) => Ok(self.submit_buffer(prompt)?),
                    Some(ValidationResult::Incomplete) => {
                        self.run_edit_commands(&[EditCommand::InsertNewline]);

                        Ok(EventStatus::Handled)
                    }
                }
            }
            ReedlineEvent::Submit => {
                if self.menu_took_the_key(prompt)? {
                    return Ok(EventStatus::Handled);
                }
                #[cfg(feature = "bashisms")]
                if let Some(event) = self.parse_bang_command() {
                    return self.handle_editor_event(prompt, event);
                }
                if let Some(event) = self.try_expand_abbreviation_at_cursor(true) {
                    self.handle_editor_event(prompt, event)?;
                }

                Ok(self.submit_buffer(prompt)?)
            }
            ReedlineEvent::SubmitOrNewline => {
                if self.menu_took_the_key(prompt)? {
                    return Ok(EventStatus::Handled);
                }
                #[cfg(feature = "bashisms")]
                if let Some(event) = self.parse_bang_command() {
                    return self.handle_editor_event(prompt, event);
                }
                if let Some(event) = self.try_expand_abbreviation_at_cursor(true) {
                    self.handle_editor_event(prompt, event)?;
                }

                let cursor_position_in_buffer = self.editor.insertion_point();
                let buffer = self.editor.get_buffer().to_string();
                if cursor_position_in_buffer < buffer.len() {
                    self.run_edit_commands(&[EditCommand::InsertNewline]);
                    return Ok(EventStatus::Handled);
                }
                match self.validator.as_mut().map(|v| v.validate(&buffer)) {
                    None | Some(ValidationResult::Complete) => Ok(self.submit_buffer(prompt)?),
                    Some(ValidationResult::Incomplete) => {
                        self.run_edit_commands(&[EditCommand::InsertNewline]);

                        Ok(EventStatus::Handled)
                    }
                }
            }
            ReedlineEvent::ExecuteHostCommand(host_command) => {
                self.suspended_state = Some(self.painter.state_before_suspension());
                Ok(EventStatus::Exits(Signal::HostCommand(host_command)))
            }
            ReedlineEvent::Edit(commands) => {
                // Intercept a lone `PasteSystem` when a paste interceptor
                // is installed. The hook reads the clipboard itself and decides
                // what to insert (a reference placeholder, the raw text, or
                // nothing) — bypassing the default clipboard-read-and-insert.
                // Only a lone `PasteSystem` command is intercepted; any other
                // edit (or a compound batch) falls through to the normal path
                // unchanged. `PasteSystem` only exists under `system_clipboard`,
                // so gate the whole interception on that feature. The text the
                // hook returns is run as an ordinary `InsertString` through the
                // rest of this arm, so an open menu sees the edit exactly as it
                // would for a plain `PasteSystem`; a `Noop` changes nothing and
                // is done here.
                #[cfg(feature = "system_clipboard")]
                let commands = match (commands.as_slice(), self.paste_interceptor.clone()) {
                    ([EditCommand::PasteSystem], Some(interceptor)) => match interceptor.on_paste()
                    {
                        crate::PasteAction::InsertText(s) => vec![EditCommand::InsertString(s)],
                        crate::PasteAction::Noop => return Ok(EventStatus::Handled),
                    },
                    _ => commands,
                };

                let status = self.run_edit_commands_with_status(&commands);

                // Ahead of everything below, which would otherwise ask a
                // completer about a word the user has already left, or return
                // through the abbreviation expansion without ever looking.
                if status == EditCommandStatus::Applied {
                    self.close_a_menu_past_its_word(&commands);
                }

                // Check if a space was just inserted and try to expand abbreviations.
                // Check `last()` rather than `first()` because `process_input_batch`
                // coalesces consecutive typed characters into one `Edit` batch and
                // flushes at each space boundary.
                if status == EditCommandStatus::Applied
                    && matches!(commands.last(), Some(EditCommand::InsertChar(' ')))
                {
                    if let Some(event) = self.try_expand_abbreviation_at_cursor(false) {
                        return self.handle_editor_event(prompt, event);
                    }
                }

                if let Some(index) = self.menus.iter().position(|menu| menu.is_active()) {
                    let menu = &mut self.menus[index];
                    let quick_complete = self.quick_completions && menu.can_quick_complete();
                    // Dismissing a menu handles the event even when the cursor didn't move.
                    if quick_complete
                        && !self.persistent_menus
                        && matches!(
                            commands.first(),
                            Some(EditCommand::Backspace)
                                | Some(EditCommand::BackspaceWord)
                                | Some(EditCommand::MoveToLineStart { select: false })
                        )
                    {
                        menu.menu_event(MenuEvent::Deactivate);
                        return Ok(EventStatus::Handled);
                    }
                    if status == EditCommandStatus::Inapplicable {
                        return Ok(EventStatus::Inapplicable);
                    }
                    // What the user typed with a menu open is theirs, which a cancel
                    // keeps. The menu refilters on it, so an entry chosen before is
                    // no longer the one under the selection.
                    self.menu_origin = Some(MenuOrigin::of(&self.editor));
                    self.menu_navigated = false;
                    let menu = &mut self.menus[index];
                    if quick_complete {
                        menu.menu_event(MenuEvent::Edit(self.quick_completions));
                        menu.update_values(
                            &mut self.editor,
                            self.completer.as_mut(),
                            self.history.as_ref(),
                        );
                        if let Some(&EditCommand::Complete) = commands.first() {
                            if menu.get_values().len() == 1 {
                                return self.accept_lone_value(prompt);
                            } else if self.partially_complete(index, self.quick_completions) {
                                return Ok(EventStatus::Handled);
                            }
                        }
                    }
                    let menu = &mut self.menus[index];
                    if !self.persistent_menus && self.editor.line_buffer().get_buffer().is_empty() {
                        menu.menu_event(MenuEvent::Deactivate);
                    } else {
                        menu.menu_event(MenuEvent::Edit(self.quick_completions));
                    }
                }
                Ok(status.into())
            }
            ReedlineEvent::OpenEditor => self.open_editor().map(|_| EventStatus::Handled),
            ReedlineEvent::Resize(width, height) => {
                self.painter.handle_resize(width, height);
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::Repaint => {
                // A handled Event causes a repaint
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::PreviousHistory => {
                self.previous_history()?;
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::NextHistory => {
                self.next_history()?;
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::FirstHistory => self.first_history(),
            ReedlineEvent::LeaveHistory => Ok(self.leave_history()),
            ReedlineEvent::Up => self.up_command(),
            ReedlineEvent::Down => self.down_command(),
            ReedlineEvent::Left | ReedlineEvent::Right => {
                let command = if event == ReedlineEvent::Left {
                    EditCommand::MoveLeft { select: false }
                } else {
                    EditCommand::MoveRight { select: false }
                };
                Ok(self.run_edit_commands_with_status(&[command]).into())
            }
            ReedlineEvent::ToStart | ReedlineEvent::ToEnd => {
                let initial_cursor = self.editor.line_buffer().cursor();
                // Keep these aliases outside the edit-command path: they do not
                // create undo points or end history traversal.
                if event == ReedlineEvent::ToStart {
                    self.editor.move_to_start(false);
                } else {
                    self.editor.move_to_end(false);
                }
                // Compare after settling under the rest policy, including vi's
                // block caret resting on the last grapheme rather than past it.
                self.editor.commit_cursor();
                Ok(if self.editor.line_buffer().cursor() == initial_cursor {
                    EventStatus::Inapplicable
                } else {
                    EventStatus::Handled
                })
            }
            ReedlineEvent::SearchHistory => {
                self.enter_history_search();
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::Repeat { count, event } => self.repeat_event(prompt, count, *event),
            ReedlineEvent::Multiple(events) => {
                let mut latest_signal = EventStatus::Inapplicable;
                let mut events = events.into_iter();
                while let Some(event) = events.next() {
                    match self.handle_editor_event(prompt, event)? {
                        EventStatus::Handled => {
                            latest_signal = EventStatus::Handled;
                        }
                        EventStatus::Inapplicable => {
                            // NO OP
                        }
                        EventStatus::Exits(signal) => {
                            self.switch_modes_after_exit(events);
                            return Ok(EventStatus::Exits(signal));
                        }
                    }
                }

                Ok(latest_signal)
            }
            ReedlineEvent::UntilFound(events) => {
                for event in events {
                    match self.handle_editor_event(prompt, event)? {
                        EventStatus::Inapplicable => {
                            // Try again with the next event handler
                        }
                        success => {
                            return Ok(success);
                        }
                    }
                }
                // No candidate applied, so nothing changed: report that, which
                // also lets an enclosing `UntilFound` keep trying.
                Ok(EventStatus::Inapplicable)
            }
            ReedlineEvent::SwitchMode(_) => Ok(self.change_edit_mode(event)),
            ReedlineEvent::Mouse {
                column,
                row,
                button,
            } => {
                if button == MouseButton::Left {
                    self.handle_mouse_click(column, row)?;
                }
                Ok(EventStatus::Handled)
            }
            ReedlineEvent::None => Ok(EventStatus::Inapplicable),
        }
    }

    /// Route a `SwitchMode` event to the machine that accepts it, make that
    /// machine the active one, then repair the cursor the flip left behind.
    ///
    /// Routing: a target naming the state the active machine already reports
    /// is not a move, so it is declined before any machine is asked. Otherwise
    /// the active machine is offered the target first, then the standbys in
    /// registration order; the first to accept is swapped in. When none
    /// accepts nothing changes either. Both `Inapplicable` answers let an
    /// enclosing `UntilFound` keep trying, which is what makes
    /// `UntilFound([SwitchMode(A), SwitchMode(B)])` a toggle.
    ///
    /// Repair: a machine's own transitions emit their repairs as events, the way `i`
    /// collapses the selection on the way into helix insert. An event-driven
    /// flip never reaches that path, so the repair has to happen here. What
    /// bites is a selection arriving in a mode that has none: a block policy
    /// rests as a min-width-1 selection and a bar caret can carry a
    /// shift-selection, and either way `insert_char` and every vi operator
    /// consume a live selection, so the first keystroke would eat text. It
    /// collapses onto the caret, where the machines' own `Esc` leaves it.
    ///
    /// Stated over the `RestPolicy` being entered rather than per machine, so
    /// emacs, both insert modes and vi normal are one rule instead of four
    /// cases, and a future machine inherits it.
    fn change_edit_mode(&mut self, event: ReedlineEvent) -> EventStatus {
        if let ReedlineEvent::SwitchMode(target) = &event {
            if *target == self.edit_mode.edit_mode() {
                return EventStatus::Inapplicable;
            }
        }

        let before = self.edit_mode.edit_mode();
        let mut status = self.edit_mode.handle_mode_specific_event(event.clone());
        if matches!(status, EventStatus::Inapplicable) {
            // Offering is not a query: the standby that accepts has already
            // moved into the target state, and `EditMode` asks the ones that
            // decline to stay as they were.
            for standby in &mut self.standby_edit_modes {
                if let EventStatus::Handled = standby.handle_mode_specific_event(event.clone()) {
                    std::mem::swap(&mut self.edit_mode, standby);
                    status = EventStatus::Handled;
                    break;
                }
            }
        }

        let after = self.edit_mode.edit_mode();
        if matches!(status, EventStatus::Handled) && !after.rest_policy().is_block() {
            // Collapse first, while the editor still holds the mode being left
            // and so knows where its caret shows. Adopting the new policy
            // afterwards leaves the settle to the pre-paint commit; a commit
            // under the block policy being left would re-widen the point.
            self.editor.clear_selection();
            self.editor.sync_edit_mode(after.clone());
        }
        if matches!(status, EventStatus::Handled) {
            // What runs after the switch, in the same event too, belongs to
            // the new mode.
            self.batch_mode = None;
            // Leaving vi insert steps the caret back, as `Esc` does.
            if before == PromptEditMode::Vi(PromptViMode::Insert)
                && after == PromptEditMode::Vi(PromptViMode::Normal)
            {
                self.run_edit_commands(&[EditCommand::Move(MotionTarget::Grapheme(
                    Direction::Backward,
                ))]);
            }
        }
        status
    }

    fn handle_mouse_click(&mut self, column: u16, row: u16) -> Result<()> {
        if self.input_mode != InputMode::Regular || !self.mouse_click_mode.is_enabled() {
            return Ok(());
        }

        // A click comes with its screen row, and a prompt drawn from the
        // cursor has not asked for its own until now.
        self.painter.settle_floating_anchor();
        let buffer = self.editor.get_buffer();
        // The frame on screen says what is under the pointer.
        match self.painter.click_in_frame(column, row, buffer) {
            Some(FrameClick::Buffer(offset)) => self.editor.edit_buffer(
                |buf| buf.set_insertion_point(offset),
                UndoBehavior::MoveCursor,
            ),
            Some(FrameClick::Menu {
                column,
                row,
                columns,
                rows,
            }) => self.accept_menu_click(column, row, columns, rows),
            Some(FrameClick::Nothing) | None => {}
        }
        Ok(())
    }

    fn accept_menu_click(
        &mut self,
        column: u16,
        menu_row: u16,
        terminal_columns: u16,
        available_lines: u16,
    ) {
        let Some(menu) = self.menus.iter_mut().find(|menu| menu.is_visible()) else {
            return;
        };
        let Some(index) = menu.selection_at(column, menu_row, terminal_columns, available_lines)
        else {
            return;
        };

        menu.set_selection(index);
        // A click chooses the entry it lands on.
        self.menu_navigated = true;
    }

    fn active_menu(&mut self) -> Option<&mut ReedlineMenu> {
        self.menus.iter_mut().find(|menu| menu.is_active())
    }

    fn deactivate_menus(&mut self) {
        // Nothing is left to complete into, nor to cancel back to.
        self.deferred_menu_completion = None;
        self.menu_origin = None;
        self.menu_navigated = false;
        self.menus
            .iter_mut()
            .for_each(|menu| menu.menu_event(MenuEvent::Deactivate));
    }

    fn previous_history(&mut self) -> io::Result<()> {
        self.history_last_run.set_recalled(false);
        if self.input_mode != InputMode::HistoryTraversal {
            self.input_mode = InputMode::HistoryTraversal;
            self.history_cursor = HistoryCursor::new(
                self.get_history_navigation_based_on_line_buffer(),
                self.get_history_session_id(),
            );

            if matches!(self.history_last_run, HistoryLastRun::Excluded { .. }) {
                self.history_last_run.set_recalled(true);
            }
        }

        if !self.history_last_run.is_recalled() {
            // On `Err` the next press retries on the fresh cursor; no rollback.
            self.history_cursor.back(self.history.as_ref())?;
        }
        self.show_history_entry(HistoryLanding::FirstLineEnd);
        Ok(())
    }

    /// Puts the history cursor's entry (or the draft past the newest one) in
    /// the buffer, with the cursor where `landing` says.
    fn show_history_entry(&mut self, landing: HistoryLanding) {
        self.update_buffer_from_history();
        match landing {
            HistoryLanding::FirstLineEnd => {
                self.editor.move_to_start(false);
                self.editor.move_to_line_end(false);
            }
            HistoryLanding::End => self.editor.move_to_end(false),
        }
        // History navigation positions the cursor outside the command path, so
        // settle it under the rest policy (vi-normal must not rest past the line).
        self.editor.commit_cursor();
        self.editor
            .update_undo_state(UndoBehavior::HistoryNavigation);
    }

    fn first_history(&mut self) -> io::Result<EventStatus> {
        if self.input_mode != InputMode::HistoryTraversal {
            self.history_cursor = HistoryCursor::new(
                self.get_history_navigation_based_on_line_buffer(),
                self.get_history_session_id(),
            );
        }
        if !self.history_cursor.jump_to_oldest(self.history.as_ref())? {
            return Ok(EventStatus::Inapplicable);
        }

        self.input_mode = InputMode::HistoryTraversal;
        self.history_last_run.set_recalled(false);
        self.show_history_entry(HistoryLanding::FirstLineEnd);
        Ok(EventStatus::Handled)
    }

    fn leave_history(&mut self) -> EventStatus {
        if self.input_mode != InputMode::HistoryTraversal {
            return EventStatus::Inapplicable;
        }

        self.history_cursor.past_newest();
        self.history_last_run.set_recalled(false);
        self.input_mode = InputMode::Regular;
        self.show_history_entry(HistoryLanding::End);
        EventStatus::Handled
    }

    fn next_history(&mut self) -> io::Result<()> {
        if self.input_mode != InputMode::HistoryTraversal {
            self.input_mode = InputMode::HistoryTraversal;
            self.history_cursor = HistoryCursor::new(
                self.get_history_navigation_based_on_line_buffer(),
                self.get_history_session_id(),
            );
        }

        if self.history_last_run.is_recalled() {
            self.history_last_run.set_recalled(false);
        } else {
            let cursor_was_on_item = self.history_cursor.string_at_cursor().is_some();
            self.history_cursor.forward(self.history.as_ref())?;

            if cursor_was_on_item
                && self.history_cursor.string_at_cursor().is_none()
                && matches!(self.history_last_run, HistoryLastRun::Excluded { .. })
            {
                self.history_last_run.set_recalled(true);
            }
        }

        if self.history_cursor.string_at_cursor().is_none() && !self.history_last_run.is_recalled()
        {
            self.input_mode = InputMode::Regular;
        }
        self.show_history_entry(HistoryLanding::End);
        Ok(())
    }

    /// Enable the search and navigation through the history from the line buffer prompt
    ///
    /// Enables either prefix search with output in the line buffer or simple traversal
    fn get_history_navigation_based_on_line_buffer(&self) -> HistoryNavigationQuery {
        if self.editor.is_empty() || !self.editor.is_cursor_at_buffer_end() {
            // Perform bash-style basic up/down entry walking
            HistoryNavigationQuery::Normal(
                // Hack: Tight coupling point to be able to restore previously typed input
                self.editor.line_buffer().clone(),
            )
        } else {
            // Prefix search like found in fish, zsh, etc.
            // Search string is set once from the current buffer
            // Current setup (code in other methods)
            // Continuing with typing will leave the search
            // but next invocation of this method will start the next search
            let buffer = self.editor.get_buffer().to_string();
            HistoryNavigationQuery::PrefixSearch(buffer)
        }
    }

    /// Switch into reverse history search mode
    ///
    /// This mode uses a separate prompt and handles keybindings slightly differently!
    fn enter_history_search(&mut self) {
        self.history_cursor = HistoryCursor::new(
            HistoryNavigationQuery::SubstringSearch("".to_string()),
            self.get_history_session_id(),
        );
        self.input_mode = InputMode::HistorySearch;
    }

    /// Dispatches the applicable [`EditCommand`] actions for editing the history search string.
    ///
    /// Any command other than the ones [`edits_history_search_query`] names
    /// leaves the search. Keep the two in step.
    ///
    /// Only modifies internal state, does not perform regular output!
    fn run_history_commands(&mut self, commands: &[EditCommand]) -> io::Result<()> {
        for command in commands {
            match command {
                EditCommand::InsertChar(c) => {
                    let navigation = self.history_cursor.get_navigation();
                    if let HistoryNavigationQuery::SubstringSearch(mut substring) = navigation {
                        substring.push(*c);
                        self.history_cursor = HistoryCursor::new(
                            HistoryNavigationQuery::SubstringSearch(substring),
                            self.get_history_session_id(),
                        );
                    } else {
                        self.history_cursor = HistoryCursor::new(
                            HistoryNavigationQuery::SubstringSearch(String::from(*c)),
                            self.get_history_session_id(),
                        );
                    }
                    self.history_cursor.back(self.history.as_mut())?;
                }
                EditCommand::Backspace => {
                    let navigation = self.history_cursor.get_navigation();

                    if let HistoryNavigationQuery::SubstringSearch(substring) = navigation {
                        let new_substring = text_manipulation::remove_last_grapheme(&substring);

                        self.history_cursor = HistoryCursor::new(
                            HistoryNavigationQuery::SubstringSearch(new_substring.to_string()),
                            self.get_history_session_id(),
                        );
                        self.history_cursor.back(self.history.as_mut())?
                    }
                }
                _ => {
                    self.input_mode = InputMode::Regular;
                }
            }
        }
        Ok(())
    }

    /// Set the buffer contents for history traversal/search in the standard prompt
    ///
    /// When using the up/down traversal or fish/zsh style prefix search update the main line buffer accordingly.
    /// Not used for the separate modal reverse search!
    fn update_buffer_from_history(&mut self) {
        if self.history_last_run.is_recalled() {
            if let HistoryLastRun::Excluded { item, .. } = &self.history_last_run {
                self.editor
                    .set_buffer(item.command_line.clone(), UndoBehavior::HistoryNavigation);
            }
            return;
        }

        match self.history_cursor.get_navigation() {
            HistoryNavigationQuery::Normal(original) => {
                if let Some(buffer_to_paint) = self.history_cursor.string_at_cursor() {
                    self.editor
                        .set_buffer(buffer_to_paint, UndoBehavior::HistoryNavigation);
                } else {
                    // Hack
                    self.editor
                        .set_line_buffer(original, UndoBehavior::HistoryNavigation);
                }
            }
            HistoryNavigationQuery::PrefixSearch(prefix)
            | HistoryNavigationQuery::SubstringSearch(prefix) => {
                let buffer = self.history_cursor.string_at_cursor().unwrap_or(prefix);
                self.editor
                    .set_buffer(buffer, UndoBehavior::HistoryNavigation);
            }
        }
    }

    /// Executes [`EditCommand`] actions by modifying the internal state appropriately. Does not output itself.
    pub fn run_edit_commands(&mut self, commands: &[EditCommand]) {
        self.run_edit_commands_with_status(commands);
    }

    fn run_edit_commands_with_status(&mut self, commands: &[EditCommand]) -> EditCommandStatus {
        let status = self.apply_edit_commands(commands);
        if status == EditCommandStatus::Applied && self.input_mode == InputMode::HistoryTraversal {
            self.input_mode = InputMode::Regular;
        }
        status
    }

    /// Relay the mode the running event was typed in to the editor.
    fn sync_editor_to_running_mode(&mut self) {
        let mode = match &self.batch_mode {
            Some(mode) => mode.clone(),
            None => self.edit_mode.edit_mode(),
        };
        self.editor.sync_edit_mode(mode);
    }

    /// [`run_edit_commands`](Self::run_edit_commands) without ending history
    /// traversal, for the engine's own line moves inside a recalled entry.
    fn apply_edit_commands(&mut self, commands: &[EditCommand]) -> EditCommandStatus {
        // Adopt the current edit mode's rest policy so these commands resolve
        // under it (e.g. block-caret selection geometry) — but *without*
        // committing the cursor first. A commit here would apply the policy's
        // resting rule (e.g. `OnGrapheme` pulling an at-end point back) before
        // the commands run, double-stepping a mode-transition backstep like the
        // vi `Esc`→normal `MoveLeft`. The commands settle the cursor themselves,
        // and the pre-paint `set_edit_mode` makes the final commit.
        self.sync_editor_to_running_mode();

        // Run every command, but report the edit as applied if any command applied.
        // This mirrors `Multiple`, where any handled event wins.
        let mut status = EditCommandStatus::Inapplicable;

        for command in commands {
            if let Some(command) = self.auto_pair_command(command) {
                if self.editor.run_edit_command(&command) == EditCommandStatus::Applied {
                    status = EditCommandStatus::Applied;
                }
                continue;
            }

            if self.editor.run_edit_command(command) == EditCommandStatus::Applied {
                status = EditCommandStatus::Applied;
            }
        }

        status
    }

    fn auto_pair_command(&self, command: &EditCommand) -> Option<EditCommand> {
        let auto_pairs = self.auto_pairs.as_ref()?;

        // A menu in `Diff` mode reads what is typed after it opened as its
        // query, not as code, so a pair would end up in the search.
        let query_menu_open = self.menus.iter().any(|menu| {
            menu.is_active()
                && menu.settings().effective_input_mode() == crate::menu::InputMode::Diff
        });
        if query_menu_open {
            return None;
        }

        // Resolve which auto-pair action (if any) `command` would trigger, along
        // with the pair it acts on and the `EditCommand` that would replace it.
        // The search order matters: for `InsertChar`, closers are checked before
        // openers, so a character that is configured as both a closer of one pair
        // and an opener of another resolves based on whether the cursor currently
        // sits on the closer, not on the order pairs were registered in.
        let (pair, action, converted) = match command {
            EditCommand::InsertChar(ch) => {
                let closer_at_cursor = auto_pairs
                    .closing_pair(*ch)
                    .filter(|(_, close)| self.editor.is_auto_pair_closer_at_cursor(*close));

                if let Some(pair) = closer_at_cursor {
                    (
                        pair,
                        AutoPairAction::SkipExistingCloser,
                        EditCommand::MoveRight { select: false },
                    )
                } else if let Some((open, close)) = auto_pairs.opening_pair(*ch) {
                    (
                        (open, close),
                        AutoPairAction::Open,
                        EditCommand::InsertPair { open, close },
                    )
                } else {
                    return None;
                }
            }
            EditCommand::Backspace => {
                let pair = auto_pairs.pairs().find(|(open, close)| {
                    self.editor.is_empty_auto_pair_at_cursor(*open, *close)
                })?;
                (
                    pair,
                    AutoPairAction::BackspacePair,
                    EditCommand::BackspacePair {
                        open: pair.0,
                        close: pair.1,
                    },
                )
            }
            _ => return None,
        };

        // Give the highlighter a chance to veto the action before committing to
        // it. All three actions pass through this same gate: returning `false`
        // means "run the original command verbatim", handled by the caller
        // treating `None` from this function as a pass-through.
        let buffer = self.editor.get_buffer();
        let insertion_point = self.editor.insertion_point();
        let selection = self.editor.get_selection().map(|(start, end)| start..end);
        let context = AutoPairContext::new(buffer, insertion_point, pair, selection, action);

        if self.highlighter.should_auto_pair(&context) {
            Some(converted)
        } else {
            None
        }
    }

    /// Move the cursor up a line, or from the first line walk back into
    /// history. Reports `Inapplicable` when there was nowhere to go: the
    /// cursor on the first line and history already at its oldest entry, or
    /// empty. An honest report is what lets a binding built on
    /// [`ReedlineEvent::UntilFound`] fall through to its next event, as
    /// `Left` and `Right` already do at the edges of the line.
    fn up_command(&mut self) -> io::Result<EventStatus> {
        // If we're at the top, then:
        if self.editor.is_cursor_at_first_line() {
            // If we're at the top, move to previous history
            self.walk_and_report(Self::previous_history)
        } else {
            // Through `apply_edit_commands` so the cursor settles under the mode's
            // rest policy — a bare `editor.move_line_up` skips the commit boundary,
            // leaving a vi-normal caret past the last grapheme on a short line.
            Ok(self
                .apply_edit_commands(&[EditCommand::MoveLineUp { select: false }])
                .into())
        }
    }

    /// Move the cursor down a line, or from the last line walk forward through
    /// history. Reports `Inapplicable` when there was nowhere to go: the cursor
    /// on the last line of the line being typed, with nothing newer below it.
    /// See [`up_command`](Self::up_command).
    fn down_command(&mut self) -> io::Result<EventStatus> {
        // If we're at the bottom, then:
        if self.editor.is_cursor_at_last_line() {
            // If we're at the bottom, move to next history
            self.walk_and_report(Self::next_history)
        } else {
            // See `up_command`: settle under the rest policy via the commit boundary.
            Ok(self
                .apply_edit_commands(&[EditCommand::MoveLineDown { select: false }])
                .into())
        }
    }

    /// Run a history walk and report whether it moved anything: the buffer's
    /// text, or the cursor within it. The walk itself says nothing, since at
    /// either end of history it is a no-op by design, so the answer is read
    /// off the editor before and after.
    fn walk_and_report(
        &mut self,
        walk: fn(&mut Self) -> io::Result<()>,
    ) -> io::Result<EventStatus> {
        let text_before = self.editor.get_buffer().to_string();
        let cursor_before = self.editor.insertion_point();
        walk(self)?;
        let unmoved = self.editor.get_buffer() == text_before
            && self.editor.insertion_point() == cursor_before;
        Ok(if unmoved {
            EventStatus::Inapplicable
        } else {
            EventStatus::Handled
        })
    }

    /// Checks if hints should be displayed and are able to be completed
    fn hints_active(&self) -> bool {
        !self.hide_hints && matches!(self.input_mode, InputMode::Regular)
    }

    /// Accept the history hint, all of it when `whole`, else its next word.
    /// `Handled` only when a non-empty hint applies: hints active, no menu
    /// open, and the cursor either at the buffer end or, for a hinter that
    /// continues the text before the cursor, followed only by auto-pair
    /// closers the hint closes.
    ///
    /// At the buffer end the text is appended, positioned past the last
    /// grapheme first: a block caret (vi normal) rests *on* it, so a plain
    /// insert would split it. Before trailing closers the text goes in at the
    /// cursor: the closers it closes, as the highlighter says, are replaced by
    /// the ones it contains, and the others stay after the cursor.
    fn accept_history_hint(&mut self, whole: bool) -> EventStatus {
        if !self.hints_active() || self.active_menu().is_some() {
            return EventStatus::Inapplicable;
        }
        // Checked before the buffer end: a block caret resting on the last
        // closer counts as at the end, but the text belongs before it.
        let closers = self.trailing_closers_for_hint().map(str::to_owned);
        // Within the line no hint can be accepted. The keys that move there
        // try this first, so leave before a lookup, often a history search.
        if closers.is_none() && !self.editor.is_cursor_at_buffer_end() {
            return EventStatus::Inapplicable;
        }
        // Reuse the last lookup even if shared history has changed. An
        // earlier key in this batch may have changed the text or cursor
        // before the next repaint. The lookup alone does not mean the hint
        // was visible: trailing closers still have to be checked below.
        let asking = (self.hinted_text(), self.editor.insertion_point());
        let same_input = self
            .hinted
            .as_ref()
            .is_some_and(|(text, cursor)| (text.as_str(), *cursor) == asking);
        if !same_input {
            self.look_up_hint(self.effective_ansi_coloring());
        }
        let Some(hinter) = self.hinter.as_ref() else {
            return EventStatus::Inapplicable;
        };
        let full = hinter.complete_hint();
        let accepted = if whole {
            full.clone()
        } else {
            hinter.next_hint_token()
        };
        if accepted.is_empty() {
            return EventStatus::Inapplicable;
        }

        if let Some(closers) = closers {
            let offsets = closer_offsets_for_hint(
                self.highlighter.as_ref(),
                self.editor.get_buffer(),
                self.editor.insertion_point(),
                &full,
                &closers,
            );
            // A partial acceptance must be a prefix of the hint to know which
            // closers it has reached.
            let Some(offsets) = offsets.filter(|_| full.starts_with(&accepted)) else {
                return EventStatus::Inapplicable;
            };
            let closed = offsets.iter().filter(|&&at| at < accepted.len()).count();
            let left_over = closers
                .char_indices()
                .nth(closed)
                .map_or("", |(index, _)| &closers[index..]);
            self.sync_editor_to_running_mode();
            self.editor.replace_to_line_end(&accepted, left_over);
            return EventStatus::Handled;
        }

        self.editor.prepare_append_at_buffer_end();
        self.run_edit_commands(&[EditCommand::InsertString(accepted)]);
        EventStatus::Handled
    }

    /// The text the hinter is asked about. With only auto-pair closers after
    /// the cursor, as in `(gs|)`, a hinter that continues the text before the
    /// cursor is asked about that text alone, else about the whole line.
    fn hinted_text(&self) -> &str {
        let buffer = self.editor.get_buffer();
        match self.trailing_closers_for_hint() {
            Some(_) => &buffer[..self.editor.insertion_point()],
            None => buffer,
        }
    }

    /// Asks the hinter for the hint at the cursor about
    /// [`Self::hinted_text`], styled as it is drawn, or `None` without a
    /// hinter.
    ///
    /// The hinter keeps this hint for accepting it, so a hint is looked up
    /// for each paint and again before it is accepted, if the text or the
    /// cursor has changed since.
    fn look_up_hint(&mut self, use_ansi_coloring: bool) -> Option<String> {
        let cursor = self.editor.insertion_point();
        let line = &self.editor.get_buffer()[..self.hinted_text().len()];
        let hinter = self.hinter.as_mut()?;
        match &mut self.hinted {
            Some((text, at)) => {
                text.clear();
                text.push_str(line);
                *at = cursor;
            }
            None => self.hinted = Some((line.to_owned(), cursor)),
        }
        let cwd = self.cwd.clone().unwrap_or_else(|| {
            std::env::current_dir()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        });
        Some(hinter.handle(line, cursor, self.history.as_ref(), use_ansi_coloring, &cwd))
    }

    /// The text after the cursor when it is nothing but closers of the
    /// configured auto-pairs, like the `)` in `(gs|)`.
    fn trailing_auto_pair_closers(&self) -> Option<&str> {
        let auto_pairs = self.auto_pairs.as_ref()?;
        let after = &self.editor.get_buffer()[self.editor.insertion_point()..];
        let only_closers = after.chars().all(|c| auto_pairs.closing_pair(c).is_some());
        (!after.is_empty() && only_closers).then_some(after)
    }

    /// The trailing auto-pair closers a history hint may stand in for: those
    /// of [`Self::trailing_auto_pair_closers`], when the hinter continues the
    /// text before the cursor and nothing else claims the cursor area, which a
    /// selection or an open menu does.
    fn trailing_closers_for_hint(&self) -> Option<&str> {
        let hinter = self.hinter.as_ref()?;
        let free = hinter.continues_text_before_cursor()
            && self.hints_active()
            && !self.menus.iter().any(|menu| menu.is_active())
            && !self.editor.cursor_is_a_selection();
        free.then(|| self.trailing_auto_pair_closers()).flatten()
    }

    /// Repaint of either the buffer or the parts for reverse history search
    fn repaint(&mut self, prompt: &dyn Prompt) -> io::Result<()> {
        // A window that is being resized is ahead of the events that say
        // so. Everything below is laid out for the width the painter holds,
        // so that is brought up to the terminal's first.
        self.painter.catch_up_with_terminal();
        self.sync_menu_selection();
        // A paint without hints supersedes the previous lookup. In particular,
        // Esc and Right can leave search and accept before the next paint.
        if !self.hints_active() {
            self.hinted = None;
        }
        // Repainting
        if self.input_mode == InputMode::HistorySearch {
            self.history_search_paint(prompt)
        } else {
            self.buffer_paint(prompt)
        }
    }

    /// Expands an abbreviation at the word before the cursor, if any exists
    ///
    /// Calls [`Highlighter::should_expand_abbr`] with [`AbbrExpandContext::WordAbbreviation`]
    /// to decide whether expansion is permitted at the cursor position
    fn try_expand_abbreviation_at_cursor(&mut self, submitted: bool) -> Option<ReedlineEvent> {
        let buffer = self.editor.get_buffer();
        let cursor_position_in_buffer = self.editor.insertion_point();
        if cursor_position_in_buffer == 0 {
            return None;
        }

        let (offset, suffix) = match submitted {
            true => (0, ""),   // expand on <enter>
            false => (1, " "), // expand on <space>
        };

        // `offset` is a raw byte count (0 on <enter>, 1 on <space>), so
        // `cursor_position_in_buffer - offset` can land inside a multi-byte
        // UTF-8 char sitting just before the cursor (e.g. pasted CJK text).
        // Floor it down to the nearest char boundary before slicing to avoid
        // a panic.
        let word_end = buffer.floor_char_boundary(cursor_position_in_buffer - offset);
        let prefix = &buffer[..word_end];
        let word_start = prefix
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace())
            .map(|(idx, ch)| idx + ch.len_utf8())
            .unwrap_or(0); // byte offset of word start

        if word_start >= word_end {
            // The first char in the buffer is a space or there are consecutive spaces
            return None;
        }

        if submitted
            && buffer[word_end..]
                .chars()
                .next()
                .is_some_and(|ch| !ch.is_whitespace())
        {
            // The cursor is in the middle of a word, e.g. "hello|world"
            return None;
        }

        if !self.highlighter.should_expand_abbr(
            buffer,
            word_start,
            AbbrExpandContext::WordAbbreviation,
        ) {
            return None;
        }

        let word = &buffer[word_start..word_end];
        if let Some(expansion) = self.abbreviations.get(word) {
            return Some(ReedlineEvent::Edit(vec![
                EditCommand::MoveToPosition {
                    position: word_start,
                    select: false,
                },
                EditCommand::MoveToPosition {
                    // Select through the cursor, not just the end of the word, so
                    // the triggering space (already inserted on a <space> expansion)
                    // is replaced rather than left beside the inserted suffix.
                    position: cursor_position_in_buffer,
                    select: true,
                },
                EditCommand::InsertString(format!("{}{}", expansion, suffix)),
            ]));
        }

        None
    }

    #[cfg(feature = "bashisms")]
    /// The edit that puts in place of a `!` designator at the end of the line what it picks
    /// from the history: `!!`, `!$`, `!3`, `!-2`, `!git`.
    fn parse_bang_command(&mut self) -> Option<ReedlineEvent> {
        let buffer = self.editor.get_buffer();
        let parsed = parse_selection_char(buffer, '!');
        let (marker, pick) = parsed.marked?;
        // A designator is a word of its own.
        if parsed
            .remainder
            .chars()
            .last()
            .is_some_and(|last| last != ' ')
            || !self.highlighter.should_expand_abbr(
                buffer,
                parsed.remainder.len(),
                AbbrExpandContext::BangExpansion,
            )
        {
            return None;
        }

        let session = self.get_history_session_id();
        let search = |query| self.history.search(query).unwrap_or_default();
        // A place past any a history has picks nothing.
        let counted = |direction, count: usize| {
            Some(SearchQuery {
                limit: Some(i64::try_from(count).ok()?),
                ..SearchQuery::everything(direction, session)
            })
        };
        let line = |item: HistoryItem| item.command_line;
        let picked = match pick {
            Pick::Last => search(counted(SearchDirection::Backward, 1)?)
                .into_iter()
                .next()
                .map(line),
            Pick::At(Place::FromLast(count)) => search(counted(SearchDirection::Backward, count)?)
                .into_iter()
                .nth(count.checked_sub(1)?)
                .map(line),
            // An item ID is read off a listing, which shows every session, so it is loaded
            // from whichever session holds it.
            Pick::At(Place::Numbered(id)) => {
                let id = HistoryItemId::new(i64::try_from(id).ok()?);
                self.history.load(id).ok().map(line)
            }
            // The bare marker has no ID, and recalls the oldest entry the session sees, as the
            // relative forms keep to it.
            Pick::First => search(counted(SearchDirection::Forward, 1)?)
                .into_iter()
                .next()
                .map(line),
            //BUGBUG: This returns the wrong results with paths with spaces in them
            Pick::LastWord => search(SearchQuery::last_with_search(SearchFilter::anything(
                session,
            )))
            .first()
            .and_then(|item| item.command_line.split_whitespace().next_back())
            .map(str::to_owned),
            // What was run here comes first, and then what was run anywhere.
            Pick::Prefixed(prefix) => {
                let cwd = self.cwd.clone().unwrap_or_else(|| {
                    let cwd = std::env::current_dir().unwrap_or_default();
                    cwd.to_string_lossy().to_string()
                });
                let here = SearchQuery::last_with_prefix_and_cwd(prefix.to_owned(), cwd, session);
                let anywhere = SearchQuery::last_with_prefix(prefix.to_owned(), session);
                (search(here).into_iter().next())
                    .or_else(|| search(anywhere).into_iter().next())
                    .map(line)
            }
        }?;
        Some(ReedlineEvent::Edit(vec![
            EditCommand::MoveToPosition {
                position: parsed.remainder.len(),
                select: false,
            },
            EditCommand::ReplaceChars(marker.len(), picked),
        ]))
    }

    fn open_editor(&mut self) -> Result<()> {
        let Some(buffer_editor) = &mut self.buffer_editor else {
            return Ok(());
        };

        let editor_file = EditorFile::create(&buffer_editor.temp_file, self.editor.get_buffer())?;

        // Capture the prompt's screen range so that an editor
        // that leaves the cursor untouched (e.g. an editor that
        // uses the alternate screen only) re-uses the existing
        // prompt rows instead of starting a new prompt a row
        // below the old one.
        let suspended_state = self.painter.state_before_suspension();

        // The editor is about to own the tty; invalidate eagerly so
        // any `?` early-return below still leaves the
        // painter in a safe state.
        self.painter.invalidate_prompt_start_row();
        let mut rendered;
        let command = if buffer_editor.command.is_template() {
            rendered = buffer_editor.build_command(self.editor.line_buffer());
            &mut rendered
        } else {
            &mut buffer_editor.command.0
        };
        editor_job::run(command)?;

        let res = editor_file.read()?;
        self.editor.set_buffer(res, UndoBehavior::CreateUndoPoint);

        // The terminal can hang up while the editor has it, and then the
        // host, in the background, gets no `SIGHUP`. Asking a dead terminal
        // where the cursor is spins in crossterm until its timeout.
        input::ensure_tty_alive()?;

        // On the success path, re-initialize position and size
        // (covers a resize-during-editor with no SIGWINCH). If
        // the editor moved the cursor out of the prompt's rows
        // (it printed output), a fresh prompt starts below that
        // output. On query failure, the eager invalidate above
        // is our floor: losing the size refresh is acceptable.
        let _ = self
            .painter
            .initialize_prompt_position(Some(&suspended_state));

        Ok(())
    }

    /// Repaint logic for the history reverse search
    ///
    /// Overwrites the prompt indicator and highlights the search string
    /// separately from the result buffer.
    fn history_search_paint(&mut self, prompt: &dyn Prompt) -> Result<()> {
        let use_ansi_coloring = self.effective_ansi_coloring();
        let navigation = self.history_cursor.get_navigation();

        if let HistoryNavigationQuery::SubstringSearch(substring) = navigation {
            let status =
                if !substring.is_empty() && self.history_cursor.string_at_cursor().is_none() {
                    PromptHistorySearchStatus::Failing
                } else {
                    PromptHistorySearchStatus::Passing
                };

            // The prompt passes through raw, but the search term is typed or
            // pasted, not the host's.
            let term = format!("{substring}{}", self.pending_text);
            let prompt_history_search =
                PromptHistorySearch::new(status, escape_control(&term).into_owned());

            let res_string = self.history_cursor.string_at_cursor().unwrap_or_default();

            // Highlight matches
            let res_string = if use_ansi_coloring {
                let match_highlighter = SimpleMatchHighlighter::new(substring);
                let styled = match_highlighter.highlight(&res_string, 0);
                styled.render_simple()
            } else {
                escape_control(&res_string).into_owned()
            };

            let lines = PromptLines::new(
                prompt,
                self.prompt_edit_mode(),
                Some(prompt_history_search),
                &res_string,
                "",
                "",
            );

            self.painter.repaint_buffer(
                prompt,
                &lines,
                self.prompt_edit_mode(),
                None,
                use_ansi_coloring,
                &self.cursor_shapes,
            )?;
        } else {
            // Nothing to paint, but a commit just before may have left its
            // frame open and its bytes unsent, waiting for this repaint.
            self.painter.finish_frame()?;
        }

        Ok(())
    }

    /// Triggers a full repaint including the prompt parts
    ///
    /// Includes the highlighting and hinting calls.
    fn buffer_paint(&mut self, prompt: &dyn Prompt) -> Result<()> {
        let use_ansi_coloring = self.effective_ansi_coloring();
        // Looked up first, as the hinter is asked through `self` and the
        // buffer is borrowed for the rest of the paint.
        let looked_up_hint = if self.hints_active() {
            self.look_up_hint(use_ansi_coloring)
        } else {
            None
        };
        let cursor_position_in_buffer = self.editor.insertion_point();
        let buffer_to_paint = self.editor.get_buffer();

        let mut styled_text = self
            .highlighter
            .highlight(buffer_to_paint, cursor_position_in_buffer);
        if let Some((from, to)) = self.editor.get_selection() {
            // With a cursor-cell style configured, the head cell gets it and
            // the selection style covers the rest of the range.
            match self
                .visual_selection_cursor_style
                .zip(self.editor.selection_head_cell())
            {
                Some((cursor_style, (cell_start, cell_end))) => {
                    if from < cell_start {
                        styled_text.style_range(from, cell_start, self.visual_selection_style);
                    }
                    styled_text.style_range(cell_start, cell_end, cursor_style);
                    if cell_end < to {
                        styled_text.style_range(cell_end, to, self.visual_selection_style);
                    }
                }
                None => styled_text.style_range(from, to, self.visual_selection_style),
            }
        }

        let (mut before_cursor, after_cursor) = styled_text.render_around_insertion_point(
            cursor_position_in_buffer,
            prompt,
            use_ansi_coloring,
            self.painter.semantic_markers(),
        );
        // The frame layout puts the continuation in itself, so that it takes
        // no buffer index.
        let (mut bare_before, bare_after) =
            styled_text.render_buffer_around(cursor_position_in_buffer, use_ansi_coloring);

        // Drawn only, so that nothing else takes it for typed text.
        let pending_text = self.pending_text.as_str();
        if !pending_text.is_empty() {
            let mut pending = StyledText::new();
            pending.push((self.pending_key_style, pending_text.to_string()));
            before_cursor.push_str(&if use_ansi_coloring {
                pending.render_simple()
            } else {
                escape_control(pending_text).into_owned()
            });
            let (spans, _) = pending.render_buffer_around(pending_text.len(), use_ansi_coloring);
            bare_before.extend(spans);
        }

        // With only auto-pair closers after the cursor, as in `(gs|)`, a
        // hinter that continues the text before it hints from that text and
        // its hint is drawn in place of the closers. A hint the highlighter
        // does not see closing them would drop them on accept, so none shows.
        let trailing_closers = self.trailing_closers_for_hint().map(str::to_owned);

        // Decided from the hint this paint looked up, never a stale one: the
        // paint that submit makes with hints hidden must draw the closers.
        let mut hint_replaces_closers = false;
        // Escaped here rather than in each hinter, so a host's own hinter is
        // covered too. SGR is kept only while coloring is on: hinters style
        // their own output, and with coloring off any SGR came from history.
        let hint: String = if let Some(hint) = looked_up_hint {
            self.hinter.as_ref().map_or_else(String::new, |hinter| {
                let hint = if use_ansi_coloring {
                    escape_control_keep_sgr(&hint).into_owned()
                } else {
                    escape_control(&hint).into_owned()
                };
                // The hint goes on where the pending text ends, or it is not
                // a hint for this line.
                let Some(hint) = hint_after(hint, pending_text) else {
                    return String::new();
                };
                let hint = continue_hint_lines(
                    hint,
                    prompt,
                    use_ansi_coloring,
                    self.painter.semantic_markers(),
                );
                let Some(closers) = trailing_closers.as_deref() else {
                    return hint;
                };
                // The raw hint, not the escaped one: the closers' offsets
                // index what accepting inserts.
                let full = hinter.complete_hint();
                hint_replaces_closers = !full.is_empty()
                    && closer_offsets_for_hint(
                        self.highlighter.as_ref(),
                        buffer_to_paint,
                        cursor_position_in_buffer,
                        &full,
                        closers,
                    )
                    .is_some();
                if hint_replaces_closers {
                    hint
                } else {
                    String::new()
                }
            })
        } else {
            String::new()
        };

        let lines = if hint_replaces_closers {
            // The exit path reprints what follows the cursor, which is still
            // the closers, not the hint drawn over them.
            PromptLines::new(
                prompt,
                self.prompt_edit_mode(),
                None,
                &before_cursor,
                "",
                &hint,
            )
            .with_exit_after_cursor(&after_cursor)
        } else {
            PromptLines::new(
                prompt,
                self.prompt_edit_mode(),
                None,
                &before_cursor,
                &after_cursor,
                &hint,
            )
        };
        let lines = match self.pending_count {
            Some(count) => lines.with_indicator(prompt.render_prompt_count_indicator(count)),
            None => lines,
        };
        let lines = if hint_replaces_closers {
            // Drawn in place of the closers, as above.
            lines.with_bare_buffer(&bare_before, &[])
        } else {
            lines.with_bare_buffer(&bare_before, &bare_after)
        };
        // What an active menu is told below, the cursor and the rows it
        // has, comes from the frame this paint draws above it. Visible or
        // not yet: a menu that turns visible in its update shows its
        // indicator from the next paint on.
        let block_under_menu = self.menus.iter().find(|menu| menu.is_active()).map(|menu| {
            let indicator = menu.is_visible().then(|| menu.indicator());
            // As the menu stood after the last paint. One that opens
            // on this paint has no rectangle yet, thus the status line
            // is sized for a menu on rows of its own this once.
            let placement = menu.placement(use_ansi_coloring);
            self.painter.measure_block_under_menu(
                prompt,
                &lines,
                indicator,
                placement,
                use_ansi_coloring,
            )
        });
        // History search paints elsewhere, so only submit hides the status
        // line and the prompt footer here. Measured only with one to show,
        // since the measure walks the whole buffer.
        let screen_width = self.painter.screen_width();
        let footer = prompt.render_prompt_footer(screen_width);
        let status_room = if (self.status_line.is_some() || !footer.is_empty()) && !self.hide_hints
        {
            // An open menu hides the hint, so measure the block the painter
            // draws above it. Active, not visible: a menu opening on this
            // paint turns visible only in its update below. One that stays
            // hidden gets its status line checked again by the painter.
            let block_rows = match block_under_menu {
                Some(block) => block.rows,
                None => self
                    .painter
                    .measure_block_rows(prompt, &lines, use_ansi_coloring),
            };
            self.painter.status_room(block_rows)
        } else {
            0
        };
        // Not asked without a row to draw it on: it gives way to a buffer
        // that fills the screen.
        let status = match self.status_line.as_mut() {
            Some(status_line) if status_room > 0 => status_line.status(
                buffer_to_paint,
                cursor_position_in_buffer,
                screen_width,
                use_ansi_coloring,
            ),
            _ => String::new(),
        };
        let footer = if status_room > 0 { footer } else { "".into() };
        // The footer goes on the rows after the status line. The two stay
        // apart up to the painter, so the footer gives way first, to the
        // buffer here and to a menu there.
        let mut lines = lines
            .with_status(&status, use_ansi_coloring)
            .with_footer(&footer, use_ansi_coloring);
        // Before the menus size themselves below the status line. Counted
        // as the frame counts them.
        let status_rows = self.painter.frame_rows_of(&lines.status);
        let footer_rows = self.painter.frame_rows_of(&lines.footer);
        self.painter
            .reserve_status_and_footer_rows(status_rows, footer_rows, status_room);

        // Updating the working details of the active menu
        for menu in self.menus.iter_mut() {
            if let (true, Some(block)) = (menu.is_active(), block_under_menu) {
                // A menu still waiting on its first answer stays off screen, so a Tab
                // resolving to one suggestion never draws a menu it takes away again.
                let was_visible = menu.is_visible();
                if was_visible {
                    lines.prompt_indicator = menu.indicator().to_owned().into();
                }
                // If the menu requires the cursor position, update it (ide menu)
                menu.set_cursor_pos(block.cursor);

                menu.update_working_details(
                    &mut self.editor,
                    self.completer.as_mut(),
                    self.history.as_ref(),
                    &self.painter,
                );

                // That update is where a first answer lands and ends the opening phase,
                // so ask again: the painter picks the menu to draw below, and an
                // indicator saying otherwise would draw its rows under the ordinary
                // prompt. Reading it twice is the price of the loop: the indicator sets
                // the prompt width that positions the cursor, which the update consumes.
                if menu.is_visible() {
                    lines.prompt_indicator = menu.indicator().to_owned().into();
                    // A menu that turned visible in that update was told the cursor
                    // of a prompt with the indicator it replaces. The cursor is
                    // worked out again with its own, and the menu places itself
                    // once more: its event is spent, so nothing is asked of the
                    // completer twice. Otherwise a menu that hangs from the
                    // cursor, as the IDE menu does, opens where the cursor was and
                    // moves by the difference on the next paint.
                    if !was_visible {
                        let cursor_pos = self
                            .painter
                            .measure_block_under_menu(
                                prompt,
                                &lines,
                                None,
                                menu.placement(use_ansi_coloring),
                                use_ansi_coloring,
                            )
                            .cursor;
                        menu.set_cursor_pos(cursor_pos);
                        menu.update_working_details(
                            &mut self.editor,
                            self.completer.as_mut(),
                            self.history.as_ref(),
                            &self.painter,
                        );
                    }
                }
            }
        }

        let menu = self.menus.iter().find(|menu| menu.is_visible());

        self.painter.repaint_buffer(
            prompt,
            &lines,
            self.prompt_edit_mode(),
            menu,
            use_ansi_coloring,
            &self.cursor_shapes,
        )
    }

    /// Adds an external printer
    ///
    /// While [`read_line`](Self::read_line) waits for input it checks the
    /// printer for text every [poll interval](Self::with_poll_interval), for as
    /// long as [`ExternalOutput::needs_polling`] returns `true`.
    pub fn with_external_printer(mut self, printer: impl ExternalOutput + 'static) -> Self {
        self.external_printer = Some(Box::new(printer));
        self
    }

    /// Sets the poll interval used when features that require periodic processing
    /// are active (e.g., external printer, idle callback).
    ///
    /// This controls how frequently Reedline yields control back to these features
    /// while waiting for user input. The default is 100ms.
    ///
    /// Common values are 33ms (~30fps) for UI updates or 100ms for less frequent tasks.
    ///
    /// Note: This setting only takes effect while something needs polling: an
    /// idle callback, a break signal, a live repaint handle, or an external
    /// printer whose [`ExternalOutput::needs_polling`] returns `true`. Otherwise
    /// Reedline blocks until input is received.
    ///
    /// # Example
    /// ```no_run
    /// use std::time::Duration;
    /// use reedline::Reedline;
    ///
    /// let editor = Reedline::create()
    ///     .with_poll_interval(Duration::from_millis(50));
    /// ```
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Set how long to wait for the next key of a bound
    /// [sequence](crate::Keybindings::add_sequence), 500 ms by default. `None`
    /// waits until a key decides it.
    ///
    /// With `j` `k` bound in an insert mode, a lone `j` becomes text after this
    /// time. A sequence that starts with a key that does nothing on its own,
    /// like an unbound `Ctrl-x`, waits for the rest without a limit.
    pub fn with_key_sequence_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.pending_keys.timeout = timeout;
        self
    }

    /// Sets an idle callback that is called periodically while waiting for user input.
    ///
    /// This is useful for applications that need to process external events
    /// (such as GUI updates, network events, or timer-based operations) while
    /// the user is typing or the editor is waiting for input.
    ///
    /// Use [`with_poll_interval`](Self::with_poll_interval) to control how frequently
    /// the callback is invoked (default: 100ms).
    ///
    /// # Example
    /// ```no_run
    /// use std::time::Duration;
    /// use reedline::Reedline;
    ///
    /// let editor = Reedline::create()
    ///     .with_poll_interval(Duration::from_millis(33))
    ///     .with_idle_callback(Box::new(|| {
    ///         // Process external events here
    ///     }));
    /// ```
    pub fn with_idle_callback(mut self, callback: Box<dyn FnMut() + Send>) -> Self {
        self.idle_callback = Some(callback);
        self
    }

    /// Offer an open menu first refusal on a keypress that would otherwise
    /// submit, and report whether it took it.
    fn menu_took_the_key(&mut self, prompt: &dyn Prompt) -> io::Result<bool> {
        let pending = self
            .menus
            .iter()
            .position(|menu| menu.is_active())
            .is_some_and(|index| self.menu_choice_pending(index));
        let took_it = matches!(
            self.handle_editor_event(prompt, ReedlineEvent::MenuAccept)?,
            EventStatus::Handled
        );
        // A menu with nothing chosen leaves the key to the line, and the line
        // is done with the menu either way: a submit closes it, and so must
        // the newline an unfinished line gets instead, which would otherwise
        // leave it open over a word the cursor has left.
        if pending && !took_it {
            self.deactivate_menus();
        }
        Ok(took_it)
    }

    /// Close an active menu when a typed character ends the word it was opened
    /// for. Menus without word characters, and persistent menus, live on as
    /// they always have.
    ///
    /// Every command in the batch is read, not just the first: a burst of
    /// typing arrives as one `Edit` with several `InsertChar`s, and the word
    /// can end anywhere in it. A newline ends the word too, whether it came
    /// as `InsertChar('\n')` or as `InsertNewline`, the command the default
    /// `Alt+Enter` and `Shift+Enter` bindings emit.
    fn close_a_menu_past_its_word(&mut self, commands: &[EditCommand]) {
        if self.persistent_menus {
            return;
        }
        let Some(menu) = self.menus.iter_mut().find(|menu| menu.is_active()) else {
            return;
        };
        let word_ended = commands.iter().any(|command| match command {
            EditCommand::InsertChar(c) => menu.settings().word_ends_at(*c),
            EditCommand::InsertNewline => menu.settings().word_ends_at('\n'),
            _ => false,
        });
        if word_ended {
            menu.menu_event(MenuEvent::Deactivate);
        }
    }

    /// The last paint of a line the editor is done with, submitted or
    /// cancelled: the transient prompt when there is one, no hint, and the
    /// cursor at the end. What stays in the scrollback is this paint.
    fn paint_the_line_left_behind(&mut self, prompt: &dyn Prompt) -> io::Result<()> {
        self.hide_hints = true;
        // A buffer taller than the screen is shown down to its cursor's
        // row, and scrollback holds the rows above the screen. A cursor
        // moved up among them would leave them on the screen below their
        // copy in scrollback, so the last paint has it at the end of the
        // buffer (#948). Only for that paint: the host still reads the
        // cursor where it was.
        let kept = self.editor.line_buffer().clone();
        let line_buffer = self.editor.line_buffer_mut();
        line_buffer.set_cursor(crate::core_editor::Cursor::point(line_buffer.len()));
        let painted = if let Some(transient_prompt) = self.transient_prompt.take() {
            let painted = self.repaint(transient_prompt.as_ref());
            self.transient_prompt = Some(transient_prompt);
            painted
        } else {
            self.repaint(prompt)
        };
        *self.editor.line_buffer_mut() = kept;
        painted
    }

    /// Abandon the line for `Ctrl+C`: leave it behind as a submitted one is,
    /// return modal edit modes (`Vi` / `Helix`) to insert mode, then hand the
    /// buffer to the host and start the next read empty.
    fn cancel_line(&mut self, prompt: &dyn Prompt) -> io::Result<EventStatus> {
        self.paint_the_line_left_behind(prompt)?;
        let buffer = self.editor.get_buffer().to_string();
        self.run_edit_commands(&[EditCommand::Clear]);
        self.editor.reset_undo_stack();
        let insert_mode = match self.edit_mode.edit_mode() {
            PromptEditMode::Vi(PromptViMode::Normal | PromptViMode::Visual) => {
                Some(PromptEditMode::Vi(PromptViMode::Insert))
            }
            PromptEditMode::Helix(PromptHelixMode::Normal | PromptHelixMode::Select) => {
                Some(PromptEditMode::Helix(PromptHelixMode::Insert))
            }
            _ => None,
        };
        if let Some(insert_mode) = insert_mode {
            if matches!(
                self.edit_mode
                    .handle_mode_specific_event(ReedlineEvent::SwitchMode(insert_mode)),
                EventStatus::Handled
            ) {
                self.editor.clear_selection();
                self.editor.set_edit_mode(self.edit_mode.edit_mode());
            }
        }
        Ok(EventStatus::Exits(Signal::CtrlC(buffer)))
    }

    fn submit_buffer(&mut self, prompt: &dyn Prompt) -> io::Result<EventStatus> {
        // A menu that let the submit through (no suggestions to accept) must
        // not stay active into the next line's editing.
        self.deactivate_menus();
        #[cfg_attr(not(feature = "system_clipboard"), allow(unused_mut))]
        let mut buffer = self.editor.get_buffer().to_string();
        // Let an installed paste interceptor replace the line at submit (e.g.
        // expand paste-reference placeholders — the compact form is only for
        // composing). Done before the repaint below so reedline itself paints
        // the expanded (possibly multi-line) buffer with correct
        // wrapping/continuation; the replacement is also what `Signal::Success`
        // returns and what history records. A host may leave non-text
        // placeholders (e.g. an image reference) intact, since a terminal
        // cannot render them. The `and_then` yields an owned `Option<String>`,
        // releasing the immutable borrow of `self.paste_interceptor` before the
        // `&mut self` `run_edit_commands`.
        #[cfg(feature = "system_clipboard")]
        if let Some(expanded) = self
            .paste_interceptor
            .as_ref()
            .and_then(|i| i.expand_on_submit(&buffer))
        {
            self.run_edit_commands(&[
                EditCommand::Clear,
                EditCommand::InsertString(expanded.clone()),
            ]);
            buffer = expanded;
        }
        self.paint_the_line_left_behind(prompt)?;
        if !buffer.is_empty() {
            let mut entry = HistoryItem::from_command_line(&buffer);
            entry.session_id = self.get_history_session_id();

            let excluded = self
                .history_exclusion_prefix
                .as_ref()
                .is_some_and(|prefix| buffer.starts_with(prefix));

            let saved = if excluded {
                None
            } else {
                match self.history.save(entry.clone()) {
                    Ok(saved) => Some(saved),
                    Err(err) => {
                        // Ran but not stored: the excluded shape. Keep the line,
                        // stash the error for `take_history_save_error`.
                        self.history_save_error = Some(err);
                        None
                    }
                }
            };

            match saved {
                Some(saved) => {
                    self.history_last_run = saved
                        .id
                        .map_or(HistoryLastRun::Empty, HistoryLastRun::Stored)
                }
                None => {
                    self.history_last_run = HistoryLastRun::Excluded {
                        item: entry,
                        current: true,
                        recalled: false,
                    }
                }
            }
        }
        self.run_edit_commands(&[EditCommand::Clear]);
        self.editor.reset_undo_stack();

        Ok(EventStatus::Exits(Signal::Success(buffer)))
    }
}

/// Whether one of `commands` edits the history search's query. Any other
/// command means nothing to the search, see [`Reedline::run_history_commands`].
fn edits_history_search_query(commands: &[EditCommand]) -> bool {
    commands
        .iter()
        .any(|command| matches!(command, EditCommand::InsertChar(_) | EditCommand::Backspace))
}

/// Asks `highlighter` how `candidate`, a hint for the text before `cursor` in
/// `line`, closes `closers`, the text after the cursor. The answer counts only
/// if it is sound: one strictly increasing offset per closer, each at a
/// character of `candidate` that is that closer.
fn closer_offsets_for_hint(
    highlighter: &dyn Highlighter,
    line: &str,
    cursor: usize,
    candidate: &str,
    closers: &str,
) -> Option<Vec<usize>> {
    let offsets = highlighter.hint_closer_offsets(line, cursor, candidate, closers)?;
    let mut previous = None;
    let sound = offsets.len() == closers.chars().count()
        && offsets
            .iter()
            .zip(closers.chars())
            .all(|(&offset, closer)| {
                let ascending = previous.is_none_or(|previous| offset > previous);
                previous = Some(offset);
                ascending
                    && candidate.get(offset..).and_then(|rest| rest.chars().next()) == Some(closer)
            });
    sound.then_some(offsets)
}

#[cfg(test)]
mod frame_tests;
#[cfg(test)]
mod key_sequences;
#[cfg(test)]
mod random_events;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_extensions::semantic_prompt::PromptKind;
    use crate::{
        ColumnarMenu, CompletionOrigin, CompletionResult, DefaultPrompt, Direction, FindStop,
        ListMenu, MenuBuilder, Span, Suggestion,
    };
    use rstest::rstest;
    use std::borrow::Cow;
    use std::path::Path;

    fn seam_engine(edit_mode: Box<dyn EditMode>) -> Reedline {
        let mut rl = Reedline::create().with_edit_mode(edit_mode);
        rl.painter.force_prompt_anchored_for_test(0);
        rl
    }

    /// Emacs with one binding added to its default table.
    fn emacs_with(
        modifiers: KeyModifiers,
        code: KeyCode,
        event: ReedlineEvent,
    ) -> Box<dyn EditMode> {
        let mut emacs = crate::default_emacs_keybindings();
        emacs.add_binding(modifiers, code, event);
        Box::new(crate::Emacs::new(emacs))
    }

    /// A vi or helix machine with `Alt-<c>` bound to `SwitchMode(target)` in
    /// every table, so the switch fires from whichever state a test lands in.
    fn machine_switching_on_alt(helix: bool, c: char, target: PromptEditMode) -> Box<dyn EditMode> {
        let bind = |mut table: crate::Keybindings| {
            table.add_binding(
                KeyModifiers::ALT,
                KeyCode::Char(c),
                ReedlineEvent::SwitchMode(target.clone()),
            );
            table
        };
        if helix {
            Box::new(
                crate::Helix::default()
                    .with_insert_keybindings(bind(crate::default_helix_insert_keybindings()))
                    .with_normal_keybindings(bind(crate::default_helix_normal_keybindings()))
                    .with_select_keybindings(bind(crate::default_helix_select_keybindings())),
            )
        } else {
            Box::new(crate::Vi::new(
                bind(crate::default_vi_insert_keybindings()),
                bind(crate::default_vi_normal_keybindings()),
                bind(crate::default_vi_visual_keybindings()),
            ))
        }
    }

    fn drive(rl: &mut Reedline, keys: &[KeyEvent]) {
        let prompt = short_prompt();
        let events = keys.iter().copied().map(Event::Key).collect();
        let _ = rl.process_input_batch(&prompt, events).expect("batch ok");
    }

    fn ch(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Drive each key as its own input batch, so vi mode transitions settle
    /// between presses the way real keystrokes arrive.
    fn type_each(rl: &mut Reedline, keys: &[KeyEvent]) {
        for k in keys {
            drive(rl, &[*k]);
        }
    }

    fn auto_pair_engine(pairs: &[(char, char)]) -> Reedline {
        Reedline::create().with_auto_pairs(AutoPairs::new(pairs.iter().copied()))
    }

    #[test]
    fn line_input_completed_treats_ctrl_j_as_line_ending() {
        // A plain Enter still completes the batch.
        assert!(Reedline::line_input_completed(&[Event::Key(key(
            KeyCode::Enter
        ))]));
        // A piped LF arrives as Ctrl+J in raw mode; it must also end the
        // batch, otherwise several LF-terminated lines that land in one drain
        // merge into a single batch and every line after the first is silently
        // dropped when the batch breaks on the first submit (issue #1262).
        assert!(Reedline::line_input_completed(&[Event::Key(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL)
        )]));
        // Ordinary keys do not complete the batch.
        assert!(!Reedline::line_input_completed(&[Event::Key(ch('a'))]));
        // Alt+J is not a line ending.
        assert!(!Reedline::line_input_completed(&[Event::Key(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT)
        )]));
        // An empty batch is not complete either.
        assert!(!Reedline::line_input_completed(&[]));
    }

    #[test]
    fn auto_pairs_disabled_keeps_literal_typing() {
        let mut rl = Reedline::create();
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);

        assert_eq!(rl.editor.get_buffer(), "(");
        assert_eq!(rl.editor.insertion_point(), 1);
    }

    #[test]
    fn auto_pairs_ignore_unconfigured_openers() {
        let mut rl = auto_pair_engine(&[('[', ']')]);
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);

        assert_eq!(rl.editor.get_buffer(), "(");
        assert_eq!(rl.editor.insertion_point(), 1);
    }

    #[test]
    fn auto_pairs_insert_pair_and_continue_inside() {
        let mut rl = auto_pair_engine(&[('(', ')')]);
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);

        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 1);

        rl.run_edit_commands(&[EditCommand::InsertChar('a')]);

        assert_eq!(rl.editor.get_buffer(), "(a)");
        assert_eq!(rl.editor.insertion_point(), 2);
    }

    #[test]
    fn auto_pairs_skip_existing_closer() {
        let mut rl = auto_pair_engine(&[('(', ')')]);
        rl.run_edit_commands(&[EditCommand::InsertChar('('), EditCommand::InsertChar(')')]);

        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 2);
    }

    #[test]
    fn auto_pairs_backspace_removes_empty_pair_as_one_undo_step() {
        let mut rl = auto_pair_engine(&[('(', ')')]);
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);

        rl.run_edit_commands(&[EditCommand::Backspace]);

        assert_eq!(rl.editor.get_buffer(), "");
        assert_eq!(rl.editor.insertion_point(), 0);

        rl.run_edit_commands(&[EditCommand::Undo]);

        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 1);
    }

    #[test]
    fn auto_pairs_backspace_after_buffer_replacement_removes_empty_pair() {
        let mut rl = auto_pair_engine(&[('(', ')')]);

        // A history/menu replacement bypasses the key event that originally
        // created the pair. Backspace must still inspect the live buffer and
        // remove the empty pair as one operation.
        rl.run_edit_commands(&[
            EditCommand::InsertString("stale input".into()),
            EditCommand::Clear,
            EditCommand::InsertString("()".into()),
            EditCommand::MoveLeft { select: false },
        ]);
        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 1);

        rl.run_edit_commands(&[EditCommand::Backspace]);

        assert_eq!(rl.editor.get_buffer(), "");
        assert_eq!(rl.editor.insertion_point(), 0);
    }

    #[test]
    fn auto_pairs_backspace_after_pair_newline_keeps_closer() {
        let mut rl = auto_pair_engine(&[('(', ')')]);
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);
        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 1);

        // The newline separates the pair, so Backspace must remove only the
        // newline rather than treating the surrounding characters as an empty
        // pair.
        rl.run_edit_commands(&[EditCommand::InsertNewline]);
        assert_eq!(rl.editor.get_buffer(), "(\n)");
        assert_eq!(rl.editor.insertion_point(), 2);

        rl.run_edit_commands(&[EditCommand::Backspace]);

        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 1);
    }

    #[test]
    fn auto_pairs_wrap_selection_with_opener() {
        let mut rl = auto_pair_engine(&[('(', ')')]);
        rl.run_edit_commands(&[
            EditCommand::InsertString("abc".into()),
            EditCommand::MoveToStart { select: false },
            EditCommand::MoveRight { select: true },
            EditCommand::MoveRight { select: true },
            EditCommand::MoveRight { select: true },
            EditCommand::InsertChar('('),
        ]);

        assert_eq!(rl.editor.get_buffer(), "(abc)");
        assert_eq!(rl.editor.get_selection(), None);
        assert_eq!(rl.editor.insertion_point(), 5);
    }

    #[test]
    fn auto_pairs_do_not_rewrite_insert_string() {
        let mut rl = auto_pair_engine(&[('(', ')')]);
        rl.run_edit_commands(&[EditCommand::InsertString("()".into())]);

        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 2);
    }

    #[test]
    fn auto_pairs_support_same_character_pairs() {
        let mut rl = auto_pair_engine(&[('"', '"')]);
        rl.run_edit_commands(&[EditCommand::InsertChar('"')]);

        assert_eq!(rl.editor.get_buffer(), "\"\"");
        assert_eq!(rl.editor.insertion_point(), 1);

        rl.run_edit_commands(&[EditCommand::InsertChar('"')]);

        assert_eq!(rl.editor.get_buffer(), "\"\"");
        assert_eq!(rl.editor.insertion_point(), 2);

        rl.run_edit_commands(&[
            EditCommand::MoveLeft { select: false },
            EditCommand::Backspace,
        ]);

        assert_eq!(rl.editor.get_buffer(), "");
        assert_eq!(rl.editor.insertion_point(), 0);
    }

    // --- `Highlighter::should_auto_pair` veto -------------------------------

    /// Vetoes exactly one [`AutoPairAction`], letting the other two proceed
    /// unmodified — used to prove the three actions are gated independently.
    struct VetoActionHighlighter(AutoPairAction);

    impl Highlighter for VetoActionHighlighter {
        fn highlight(&self, _line: &str, _cursor: usize) -> crate::StyledText {
            crate::StyledText::new()
        }

        fn should_auto_pair(&self, context: &AutoPairContext<'_>) -> bool {
            context.action() != self.0
        }
    }

    fn auto_pair_engine_with_veto(pairs: &[(char, char)], vetoed: AutoPairAction) -> Reedline {
        auto_pair_engine(pairs).with_highlighter(Box::new(VetoActionHighlighter(vetoed)))
    }

    #[test]
    fn auto_pairs_veto_open_falls_back_to_literal_insert_char() {
        let mut rl = auto_pair_engine_with_veto(&[('(', ')')], AutoPairAction::Open);
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);

        // Fallback must be exactly `InsertChar('(')`, not `InsertPair`.
        assert_eq!(rl.editor.get_buffer(), "(");
        assert_eq!(rl.editor.insertion_point(), 1);
    }

    #[test]
    fn auto_pairs_veto_open_does_not_affect_skip_over_or_backspace_pair() {
        let mut rl = auto_pair_engine_with_veto(&[('(', ')')], AutoPairAction::Open);

        // Build "(a)" directly (bypassing the vetoed `Open` action) and place
        // the cursor right before the closer.
        rl.run_edit_commands(&[
            EditCommand::InsertString("(a)".into()),
            EditCommand::MoveLeft { select: false },
        ]);
        assert_eq!(rl.editor.insertion_point(), 2);

        // `SkipExistingCloser` is not vetoed here, so it must still fire.
        rl.run_edit_commands(&[EditCommand::InsertChar(')')]);
        assert_eq!(rl.editor.get_buffer(), "(a)");
        assert_eq!(rl.editor.insertion_point(), 3);

        // Rebuild an empty pair the same way and confirm `BackspacePair` still
        // collapses it as one step even though `Open` is vetoed.
        rl.run_edit_commands(&[
            EditCommand::Clear,
            EditCommand::InsertString("()".into()),
            EditCommand::MoveLeft { select: false },
            EditCommand::Backspace,
        ]);
        assert_eq!(rl.editor.get_buffer(), "");
        assert_eq!(rl.editor.insertion_point(), 0);
    }

    #[test]
    fn auto_pairs_veto_skip_existing_closer_falls_back_to_literal_insert_char() {
        let mut rl = auto_pair_engine_with_veto(&[('(', ')')], AutoPairAction::SkipExistingCloser);

        rl.run_edit_commands(&[
            EditCommand::InsertString("(a)".into()),
            EditCommand::MoveLeft { select: false },
        ]);
        assert_eq!(rl.editor.insertion_point(), 2);

        // Decision order: even though the cursor sits on an existing closer
        // (which would normally win unconditionally), the veto is consulted
        // and a literal `)` is inserted instead of skipping over.
        rl.run_edit_commands(&[EditCommand::InsertChar(')')]);
        assert_eq!(rl.editor.get_buffer(), "(a))");
        assert_eq!(rl.editor.insertion_point(), 3);

        // `Open` is unaffected by this veto.
        rl.run_edit_commands(&[EditCommand::Clear, EditCommand::InsertChar('(')]);
        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 1);
    }

    #[test]
    fn auto_pairs_veto_backspace_pair_falls_back_to_plain_backspace() {
        let mut rl = auto_pair_engine_with_veto(&[('(', ')')], AutoPairAction::BackspacePair);

        // `Open` is not vetoed, so this still produces a real empty pair.
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);
        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 1);

        // `BackspacePair` is vetoed: fallback is a plain `Backspace`, deleting
        // only the grapheme to the left of the cursor.
        rl.run_edit_commands(&[EditCommand::Backspace]);
        assert_eq!(rl.editor.get_buffer(), ")");
        assert_eq!(rl.editor.insertion_point(), 0);
    }

    #[test]
    fn auto_pairs_veto_open_with_selection_replaces_selection_literally() {
        let mut rl = auto_pair_engine_with_veto(&[('(', ')')], AutoPairAction::Open);
        rl.run_edit_commands(&[
            EditCommand::InsertString("abc".into()),
            EditCommand::MoveToStart { select: false },
            EditCommand::MoveRight { select: true },
            EditCommand::MoveRight { select: true },
            EditCommand::MoveRight { select: true },
            EditCommand::InsertChar('('),
        ]);

        // Contrast with `auto_pairs_wrap_selection_with_opener` (no veto),
        // which produces "(abc)" with the cursor at 5: vetoing `Open` must
        // instead replace the selection with a literal '(', same as ordinary
        // typing over a selection.
        assert_eq!(rl.editor.get_buffer(), "(");
        assert_eq!(rl.editor.get_selection(), None);
        assert_eq!(rl.editor.insertion_point(), 1);
    }

    #[test]
    fn auto_pairs_veto_sees_buffer_and_cursor_after_preceding_commands_in_batch() {
        // The context passed to `should_auto_pair` must reflect live state —
        // not a stale snapshot taken before other commands in the same batch
        // (e.g. a history navigation or completion insert) ran.
        let seen: std::sync::Arc<std::sync::Mutex<Vec<(String, usize, AutoPairAction)>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        struct RecordingHighlighter {
            seen: std::sync::Arc<std::sync::Mutex<Vec<(String, usize, AutoPairAction)>>>,
        }

        impl Highlighter for RecordingHighlighter {
            fn highlight(&self, _line: &str, _cursor: usize) -> crate::StyledText {
                crate::StyledText::new()
            }

            fn should_auto_pair(&self, context: &AutoPairContext<'_>) -> bool {
                self.seen.lock().unwrap().push((
                    context.buffer().to_string(),
                    context.insertion_point(),
                    context.action(),
                ));
                true
            }
        }

        let mut rl = auto_pair_engine(&[('(', ')')])
            .with_highlighter(Box::new(RecordingHighlighter { seen: seen.clone() }));

        // Replace the whole buffer (as a history navigation or menu accept
        // would) and immediately type an opener in the same batch.
        rl.run_edit_commands(&[
            EditCommand::Clear,
            EditCommand::InsertString("echo hi".into()),
            EditCommand::InsertChar('('),
        ]);

        let recorded = seen.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, "echo hi");
        assert_eq!(recorded[0].1, "echo hi".len());
        assert_eq!(recorded[0].2, AutoPairAction::Open);
    }

    // Regression: `auto_pair_command` used to derive the context's selection
    // by comparing `selection_anchor()` against `insertion_point()` directly.
    // Under a forward vi-normal (block) selection those two disagree with the
    // actual selected range: `insertion_point()` is the *caret*, one grapheme
    // back from the cursor's `head` (see `Editor::insertion_point` /
    // `Cursor::caret`), while `Editor::get_selection()` — the range
    // `insert_pair` (and thus the real `InsertPair` wrap) actually uses —
    // reports `cursor.start()..cursor.end()` with `end()` at the widened
    // `head`. The old code silently dropped the selection's last grapheme
    // from the context it handed to `should_auto_pair`.
    //
    // This mirrors the exact selection shape pinned by
    // `vi_normal_selection_cut_is_inclusive` in `core_editor::editor`'s own
    // tests: from "hello" at position 0, two forward `MoveRight { select:
    // true }` steps land the head on 'l' (byte 2) but widen the selection to
    // byte 3 to cover it.
    #[test]
    fn auto_pairs_context_selection_matches_vi_block_forward_selection() {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<std::ops::Range<usize>>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        struct RecordingSelectionHighlighter {
            seen: std::sync::Arc<std::sync::Mutex<Vec<std::ops::Range<usize>>>>,
        }

        impl Highlighter for RecordingSelectionHighlighter {
            fn highlight(&self, _line: &str, _cursor: usize) -> crate::StyledText {
                crate::StyledText::new()
            }

            fn should_auto_pair(&self, context: &AutoPairContext<'_>) -> bool {
                if let Some(selection) = context.selection() {
                    self.seen.lock().unwrap().push(selection);
                }
                true
            }
        }

        // A fixed `EditMode` that always reports Vi-normal, so `run_edit_commands`'s
        // `sync_edit_mode` (which re-adopts `Reedline`'s own edit mode on every
        // call, independent of whatever `Editor::set_edit_mode` was last told)
        // does not flip the block-caret rest policy back to `Bar` behind our
        // back between the selection setup below and the `InsertChar` that
        // exercises `auto_pair_command`.
        struct AlwaysViNormal;
        impl EditMode for AlwaysViNormal {
            fn parse_event(&mut self, _e: ReedlineRawEvent) -> ReedlineEvent {
                ReedlineEvent::None
            }
            fn edit_mode(&self) -> PromptEditMode {
                PromptEditMode::Vi(PromptViMode::Normal)
            }
        }

        let mut rl = auto_pair_engine(&[('(', ')')])
            .with_highlighter(Box::new(RecordingSelectionHighlighter {
                seen: seen.clone(),
            }))
            .with_edit_mode(Box::new(AlwaysViNormal));

        rl.run_edit_commands(&[EditCommand::InsertString("hello".into())]);
        rl.editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 0,
            select: false,
        });
        rl.editor
            .run_edit_command(&EditCommand::MoveRight { select: true });
        rl.editor
            .run_edit_command(&EditCommand::MoveRight { select: true });

        // Sanity-check the premise: a forward block selection whose head sits
        // one grapheme past what `insertion_point()` alone would suggest.
        assert_eq!(rl.editor.insertion_point(), 2);
        let expected_selection = rl.editor.get_selection().expect("selection active");
        assert_eq!(expected_selection, (0, 3));

        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);

        let recorded = seen.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0],
            expected_selection.0..expected_selection.1,
            "context selection must match Editor::get_selection(), not a range \
             derived from insertion_point()"
        );

        // `insert_pair` wraps the exact same range `get_selection()` reported,
        // so the buffer confirms the context wasn't merely coincidentally
        // correct: 'l' at byte 2 must be inside the pair.
        assert_eq!(rl.editor.get_buffer(), "(hel)lo");
    }

    /// A small context-sensitive policy used to exercise the consumer-facing
    /// `Highlighter` hook. It demonstrates that syntax-aware consumers can
    /// veto opening a pair while leaving the other auto-pair actions alone.
    struct ContextAwareAutoPairHighlighter;

    impl ContextAwareAutoPairHighlighter {
        fn inside_unclosed_quote(buffer: &str, point: usize, quote: char) -> bool {
            let mut in_quote = false;
            let mut escaped = false;
            for ch in buffer[..point].chars() {
                if escaped {
                    escaped = false;
                    continue;
                }
                match ch {
                    '\\' => escaped = true,
                    c if c == quote => in_quote = !in_quote,
                    _ => {}
                }
            }
            in_quote
        }
    }

    impl Highlighter for ContextAwareAutoPairHighlighter {
        fn highlight(&self, _line: &str, _cursor: usize) -> crate::StyledText {
            crate::StyledText::new()
        }

        fn should_auto_pair(&self, context: &AutoPairContext<'_>) -> bool {
            if context.action() != AutoPairAction::Open {
                return true;
            }

            let (open, close) = context.pair();
            let buffer = context.buffer();
            let point = context.insertion_point();

            !(open == close && Self::inside_unclosed_quote(buffer, point, open))
        }
    }

    fn context_aware_auto_pair_engine() -> Reedline {
        auto_pair_engine(&[('(', ')'), ('"', '"')])
            .with_highlighter(Box::new(ContextAwareAutoPairHighlighter))
    }

    #[test]
    fn context_policy_allows_non_quote_pair_inside_unclosed_region() {
        let mut rl = context_aware_auto_pair_engine();
        rl.run_edit_commands(&[EditCommand::InsertString("\"abc".into())]);

        // A non-quote pair is allowed even inside an unclosed region.
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);
        assert_eq!(rl.editor.get_buffer(), "\"abc()");
        assert_eq!(rl.editor.insertion_point(), 5);
    }

    #[test]
    fn context_policy_vetoes_same_delimiter_inside_unclosed_region() {
        let mut rl = context_aware_auto_pair_engine();
        rl.run_edit_commands(&[EditCommand::InsertString("\"".into())]);
        assert_eq!(rl.editor.insertion_point(), 1);

        // Typing the same quote again would normally open a new pair (cursor
        // is at the end of the buffer), but we are inside an unclosed string
        // of that same quote kind, so it must close it literally instead.
        rl.run_edit_commands(&[EditCommand::InsertChar('"')]);
        assert_eq!(rl.editor.get_buffer(), "\"\"");
        assert_eq!(rl.editor.insertion_point(), 2, "literal insert advances past the closing quote, unlike a paired insert which would leave the cursor at 1");
    }

    // --- undo granularity across all six action x veto combinations --------

    #[test]
    fn auto_pairs_undo_granularity_open_not_vetoed() {
        let mut rl = auto_pair_engine(&[('(', ')')]);
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);
        assert_eq!(rl.editor.get_buffer(), "()");

        rl.run_edit_commands(&[EditCommand::Undo]);
        assert_eq!(rl.editor.get_buffer(), "");
        assert_eq!(rl.editor.insertion_point(), 0);
    }

    #[test]
    fn auto_pairs_undo_granularity_open_vetoed() {
        let mut rl = auto_pair_engine_with_veto(&[('(', ')')], AutoPairAction::Open);
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);
        assert_eq!(rl.editor.get_buffer(), "(");

        rl.run_edit_commands(&[EditCommand::Undo]);
        assert_eq!(rl.editor.get_buffer(), "");
        assert_eq!(rl.editor.insertion_point(), 0);
    }

    #[test]
    fn auto_pairs_undo_granularity_skip_existing_closer_not_vetoed() {
        let mut rl = auto_pair_engine(&[('(', ')')]);
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);
        rl.run_edit_commands(&[EditCommand::InsertChar(')')]);
        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 2);

        // The skip-over is a plain cursor move (`MoveRight`), and cursor
        // moves never open their own undo boundary in reedline — they merge
        // into whatever edit precedes them (verified directly against plain
        // `InsertChar` + `MoveLeft` with no auto-pairing involved). So one
        // `Undo` here reverts the *pair insertion* too, landing back at the
        // pre-`Open` empty buffer, not at the interim "()" state.
        rl.run_edit_commands(&[EditCommand::Undo]);
        assert_eq!(rl.editor.get_buffer(), "");
        assert_eq!(rl.editor.insertion_point(), 0);
    }

    #[test]
    fn auto_pairs_undo_granularity_skip_existing_closer_vetoed() {
        let mut rl = auto_pair_engine_with_veto(&[('(', ')')], AutoPairAction::SkipExistingCloser);
        rl.run_edit_commands(&[
            EditCommand::InsertString("(a)".into()),
            EditCommand::MoveLeft { select: false },
        ]);
        rl.run_edit_commands(&[EditCommand::InsertChar(')')]);
        assert_eq!(rl.editor.get_buffer(), "(a))");

        rl.run_edit_commands(&[EditCommand::Undo]);
        assert_eq!(rl.editor.get_buffer(), "(a)");
        assert_eq!(rl.editor.insertion_point(), 2);
    }

    #[test]
    fn auto_pairs_undo_granularity_backspace_pair_not_vetoed() {
        let mut rl = auto_pair_engine(&[('(', ')')]);
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);
        rl.run_edit_commands(&[EditCommand::Backspace]);
        assert_eq!(rl.editor.get_buffer(), "");

        rl.run_edit_commands(&[EditCommand::Undo]);
        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 1);
    }

    #[test]
    fn auto_pairs_undo_granularity_backspace_pair_vetoed() {
        let mut rl = auto_pair_engine_with_veto(&[('(', ')')], AutoPairAction::BackspacePair);
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);
        rl.run_edit_commands(&[EditCommand::Backspace]);
        assert_eq!(rl.editor.get_buffer(), ")");

        rl.run_edit_commands(&[EditCommand::Undo]);
        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 1);
    }

    // --- edge cases: same-char pairs, overlaps, multi-line, grapheme -------

    #[test]
    fn auto_pairs_overlapping_pair_definitions_resolve_by_search_order() {
        // 'b' is both a closer (of `a`/`b`) and an opener (of `b`/`c`).
        // Closers are searched before openers, but only the cursor-at-closer
        // check short-circuits to a skip; otherwise the opener check runs.
        let mut rl = auto_pair_engine(&[('a', 'b'), ('b', 'c')]);

        // Not sitting on an existing 'b' closer (buffer is empty), so 'b' is
        // treated as an opener of the second pair.
        rl.run_edit_commands(&[EditCommand::InsertChar('b')]);
        assert_eq!(rl.editor.get_buffer(), "bc");
        assert_eq!(rl.editor.insertion_point(), 1);

        // Now place the cursor right before an existing 'b', which is also
        // configured as the closer of the first pair — skip-over wins.
        rl.run_edit_commands(&[
            EditCommand::Clear,
            EditCommand::InsertString("ab".into()),
            EditCommand::MoveLeft { select: false },
        ]);
        assert_eq!(rl.editor.insertion_point(), 1);

        rl.run_edit_commands(&[EditCommand::InsertChar('b')]);
        assert_eq!(rl.editor.get_buffer(), "ab");
        assert_eq!(rl.editor.insertion_point(), 2);
    }

    #[test]
    fn auto_pairs_multiline_and_crlf_buffer() {
        let mut rl = auto_pair_engine(&[('(', ')')]);
        rl.run_edit_commands(&[EditCommand::InsertString("line1\r\nline2".into())]);
        rl.run_edit_commands(&[EditCommand::InsertChar('(')]);

        assert_eq!(rl.editor.get_buffer(), "line1\r\nline2()");
        assert_eq!(rl.editor.insertion_point(), "line1\r\nline2(".len());
    }

    #[test]
    fn auto_pairs_skip_over_grapheme_with_combining_mark_after_closer() {
        // The adjacency check (`grapheme_right().starts_with(close)`) is
        // exercised here with the closer immediately followed by a combining
        // mark, so `close` and the mark form a single grapheme cluster.
        // This pins current behaviour; see written report for whether this
        // is considered correct.
        let mut rl = auto_pair_engine(&[('(', ')')]);
        let combining_acute = '\u{0301}';
        rl.run_edit_commands(&[EditCommand::InsertString(format!("(){combining_acute}"))]);
        // The trailing ')' + combining mark form a single grapheme cluster,
        // so one `MoveLeft` from the end lands right before it.
        rl.run_edit_commands(&[EditCommand::MoveLeft { select: false }]);
        assert_eq!(rl.editor.insertion_point(), 1);

        rl.run_edit_commands(&[EditCommand::InsertChar(')')]);

        // The whole grapheme cluster (closer + combining mark) is skipped
        // over in one motion, landing the cursor at the end of the buffer.
        assert_eq!(rl.editor.get_buffer(), format!("(){combining_acute}"));
        assert_eq!(
            rl.editor.insertion_point(),
            format!("(){combining_acute}").len()
        );
    }

    // --- vi / helix InsertChar replay ---------------------------------------

    #[test]
    fn vi_insert_mode_auto_pair_routes_through_veto() {
        let mut rl = seam_engine(Box::<crate::Vi>::default())
            .with_auto_pairs(AutoPairs::new([('(', ')')]))
            .with_highlighter(Box::new(VetoActionHighlighter(AutoPairAction::Open)));

        type_each(&mut rl, &[ch('(')]);

        assert_eq!(rl.editor.get_buffer(), "(");
        assert_eq!(rl.editor.insertion_point(), 1);
    }

    #[test]
    fn vi_insert_mode_auto_pair_still_pairs_when_not_vetoed() {
        let mut rl =
            seam_engine(Box::<crate::Vi>::default()).with_auto_pairs(AutoPairs::new([('(', ')')]));

        type_each(&mut rl, &[ch('(')]);

        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 1);
    }

    #[test]
    fn helix_insert_mode_auto_pair_routes_through_veto() {
        let mut rl = seam_engine(Box::<crate::Helix>::default())
            .with_auto_pairs(AutoPairs::new([('(', ')')]))
            .with_highlighter(Box::new(VetoActionHighlighter(AutoPairAction::Open)));

        type_each(&mut rl, &[ch('(')]);

        assert_eq!(rl.editor.get_buffer(), "(");
        assert_eq!(rl.editor.insertion_point(), 1);
    }

    #[test]
    fn helix_insert_mode_auto_pair_still_pairs_when_not_vetoed() {
        let mut rl = seam_engine(Box::<crate::Helix>::default())
            .with_auto_pairs(AutoPairs::new([('(', ')')]));

        type_each(&mut rl, &[ch('(')]);

        assert_eq!(rl.editor.get_buffer(), "()");
        assert_eq!(rl.editor.insertion_point(), 1);
    }

    // --- `Event::Paste` must never be rewritten -----------------------------

    #[test]
    fn auto_pairs_balanced_paste_event_is_not_rewritten() {
        let mut rl = auto_pair_engine(&[('(', ')')]);
        rl.painter.force_prompt_anchored_for_test(0);
        let prompt = DefaultPrompt::default();
        let _ = rl
            .process_input_batch(&prompt, vec![Event::Paste("(a)".into())])
            .expect("batch ok");

        assert_eq!(rl.editor.get_buffer(), "(a)");
        assert_eq!(rl.editor.insertion_point(), 3);
    }

    #[test]
    fn auto_pairs_unbalanced_paste_event_is_not_rewritten() {
        let mut rl = auto_pair_engine(&[('(', ')')]);
        rl.painter.force_prompt_anchored_for_test(0);
        let prompt = DefaultPrompt::default();
        let _ = rl
            .process_input_batch(&prompt, vec![Event::Paste("(a".into())])
            .expect("batch ok");

        // Pasted text is inserted verbatim via `InsertString`, which never
        // goes through `auto_pair_command` — even though the pasted opener
        // has no matching closer.
        assert_eq!(rl.editor.get_buffer(), "(a");
        assert_eq!(rl.editor.insertion_point(), 2);
    }

    #[test]
    fn auto_pairs_do_not_rewrite_reverse_history_search_query() {
        let mut rl = auto_pair_engine(&[('(', ')')]);
        rl.enter_history_search();

        rl.handle_event(
            &DefaultPrompt::default(),
            ReedlineEvent::Edit(vec![EditCommand::InsertChar('(')]),
        )
        .expect("history search event handled");

        assert_eq!(rl.input_mode, InputMode::HistorySearch);
        assert_eq!(rl.editor.get_buffer(), "");
        assert_eq!(
            rl.history_cursor.get_navigation(),
            HistoryNavigationQuery::SubstringSearch("(".into())
        );
    }

    /// An auto-pairing engine with a history menu open in `mode`, over the
    /// buffer `setup` leaves behind.
    fn auto_pair_engine_with_open_menu(mode: crate::InputMode, setup: &[EditCommand]) -> Reedline {
        let mut rl = seam_engine(Box::<crate::Emacs>::default())
            .with_auto_pairs(AutoPairs::new([('(', ')')]))
            .with_menu(ReedlineMenu::HistoryMenu(Box::new(
                ListMenu::default()
                    .with_name("history_menu")
                    .with_input_mode(mode),
            )));
        rl.history
            .save(HistoryItem::from_command_line("(gstat).branch"))
            .expect("history ok");
        rl.run_edit_commands(setup);
        rl.handle_event(
            &DefaultPrompt::default(),
            ReedlineEvent::Menu("history_menu".into()),
        )
        .expect("menu opens");
        assert!(menu_is_active(&rl), "setup: menu is open");
        rl
    }

    // A menu in `Diff` mode searches with what is typed after it opened, so a
    // pair would put the closer in the query (nushell's Ctrl-R history menu).
    // The other modes complete against the real buffer, where a pair is code.
    #[rstest]
    #[case::diff(crate::InputMode::Diff, "(")]
    #[case::cursor_prefix(crate::InputMode::CursorPrefix, "()")]
    #[case::full_buffer(crate::InputMode::FullBuffer, "()")]
    fn auto_pairs_stay_out_of_a_query_menu(#[case] mode: crate::InputMode, #[case] expected: &str) {
        let mut rl = auto_pair_engine_with_open_menu(mode, &[]);

        drive(&mut rl, &[ch('(')]);

        assert_eq!(rl.editor.get_buffer(), expected);
    }

    // Skipping a closer is an auto-pair action too: in the query a typed `)`
    // is text, not a step over the `)` that was there before the menu opened.
    #[test]
    fn auto_pairs_do_not_skip_a_closer_in_a_query_menu() {
        let mut rl = auto_pair_engine_with_open_menu(
            crate::InputMode::Diff,
            &[
                EditCommand::InsertString("()".into()),
                EditCommand::MoveLeft { select: false },
            ],
        );

        drive(&mut rl, &[ch(')')]);

        assert_eq!(rl.editor.get_buffer(), "())");
    }

    #[test]
    fn auto_pairs_resume_after_the_query_menu_closes() {
        let mut rl = auto_pair_engine_with_open_menu(crate::InputMode::Diff, &[]);
        drive(&mut rl, &[ch('(')]);

        drive(&mut rl, &[key(KeyCode::Esc)]);
        assert!(!menu_is_active(&rl), "Esc closes the menu");
        drive(&mut rl, &[ch('(')]);

        assert_eq!(rl.editor.get_buffer(), "(()");
    }

    // FLIP SAFETY NET (Group C) — visual operability at the engine seam.
    // RED until the cursor-as-truth flip: `v` emits Esc which clears the
    // selection, so visual mode starts anchorless and `d` cuts nothing. The
    // flip makes the cursor an always-present range, so `v` then `d` deletes
    // the grapheme under the cursor. Valid under both models, so never wasted.
    #[test]
    fn v_then_d_deletes_cursor_grapheme() {
        let mut rl = seam_engine(Box::<crate::Vi>::default());
        type_each(
            &mut rl,
            &[ch('a'), ch('b'), key(KeyCode::Esc), ch('v'), ch('d')],
        );
        assert_eq!(rl.editor.get_buffer(), "a");
    }

    #[test]
    fn v_extend_left_then_d_deletes_selection() {
        // Visual mode is min-width-1 and motions extend it: from "abc" the cursor
        // rests on 'c'; `v` selects it, `h` grows the selection left over 'b',
        // and `d` deletes both — leaving "a".
        let mut rl = seam_engine(Box::<crate::Vi>::default());
        type_each(
            &mut rl,
            &[
                ch('a'),
                ch('b'),
                ch('c'),
                key(KeyCode::Esc),
                ch('v'),
                ch('h'),
                ch('d'),
            ],
        );
        assert_eq!(rl.editor.get_buffer(), "a");
    }

    struct FlipToNormal {
        switched: bool,
    }
    impl EditMode for FlipToNormal {
        fn parse_event(&mut self, _e: ReedlineRawEvent) -> ReedlineEvent {
            self.switched = true;
            ReedlineEvent::None
        }
        fn edit_mode(&self) -> PromptEditMode {
            if self.switched {
                PromptEditMode::Vi(PromptViMode::Normal)
            }
            // OnGrapheme
            else {
                PromptEditMode::Vi(PromptViMode::Insert)
            }
        }
    }

    #[test]
    fn command_less_mode_transition_settles_cursor() {
        let mut rl = seam_engine(Box::new(FlipToNormal { switched: false }));
        rl.editor
            .set_buffer("ab".into(), UndoBehavior::CreateUndoPoint);
        rl.editor
            .edit_buffer(|b| b.set_insertion_point(2), UndoBehavior::MoveCursor); // at len, legal under Between
        drive(&mut rl, &[ch('x')]); // flipts to OnGrapheme, emits nothing
        assert_eq!(rl.current_insertion_point(), 1);
        assert_eq!(rl.current_selection(), None);
    }

    #[test]
    fn harness_drives_typed_chars_into_buffer() {
        // Smoke test: proves the seam harness runs the real batch pipeline
        // (parse_event -> handle_event -> repaint-to-sink) headlessly.
        let mut rl = seam_engine(Box::<crate::Emacs>::default());
        drive(&mut rl, &[ch('h'), ch('i')]);
        assert_eq!(rl.editor.get_buffer(), "hi");
        assert_eq!(rl.current_insertion_point(), 2);
        assert_eq!(rl.current_selection(), None);
    }

    #[test]
    fn test_current_selection() {
        let mut rl = seam_engine(Box::<crate::Emacs>::default());
        drive(
            &mut rl,
            &[
                ch('h'),
                ch('i'),
                KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
            ],
        );
        assert_eq!(rl.editor.get_buffer(), "hi");
        assert_eq!(rl.current_insertion_point(), 1);
        assert_eq!(rl.current_selection(), Some((1, 2)));
    }

    #[test]
    fn immediately_accept_submits_without_hanging() {
        // Regression: the batch-processing call (which pushes the synthetic
        // Submit and returns the buffer) must run even in immediately_accept
        // mode. When it was gated behind `!immediately_accept`, read_line spun
        // forever instead of submitting.
        let mut rl = seam_engine(Box::<crate::Emacs>::default());
        rl.immediately_accept = true;
        rl.run_edit_commands(&[EditCommand::InsertString("hi".into())]);
        let prompt = DefaultPrompt::default();
        match rl.process_input_batch(&prompt, vec![]).expect("batch ok") {
            ControlFlow::Break(Signal::Success(buf)) => assert_eq!(buf, "hi"),
            other => panic!("expected immediate submit, got {other:?}"),
        }
    }

    // Stub paste interceptor: records whether `on_paste` fired and returns a
    // fixed action, so the opt-in interception path can be exercised headlessly.
    #[cfg(feature = "system_clipboard")]
    struct StubInterceptor {
        paste_calls: std::sync::atomic::AtomicUsize,
        action: crate::PasteAction,
        expand: Option<String>,
    }
    #[cfg(feature = "system_clipboard")]
    impl crate::PasteInterceptor for StubInterceptor {
        fn on_paste(&self) -> crate::PasteAction {
            self.paste_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.action.clone()
        }
        fn expand_on_submit(&self, _buffer: &str) -> Option<String> {
            self.expand.clone()
        }
    }

    #[test]
    fn no_paste_hooks_installed_by_default() {
        // The two hooks are strictly opt-in: a freshly built engine carries
        // neither, so the read loop and edit dispatch behave exactly as before.
        let rl = Reedline::create();
        #[cfg(feature = "system_clipboard")]
        assert!(rl.paste_interceptor.is_none());
        assert!(rl.paste_burst.is_none());
    }

    #[cfg(feature = "system_clipboard")]
    #[test]
    fn with_paste_interceptor_installs_and_intercepts() {
        // Installing an interceptor makes a bare `PasteSystem` edit call
        // `on_paste` and insert the returned text instead of reading the OS
        // clipboard.
        let interceptor = Arc::new(StubInterceptor {
            paste_calls: std::sync::atomic::AtomicUsize::new(0),
            action: crate::PasteAction::InsertText("XY".into()),
            expand: None,
        });
        let mut rl =
            seam_engine(Box::<crate::Emacs>::default()).with_paste_interceptor(interceptor.clone());
        assert!(rl.paste_interceptor.is_some());

        let prompt = DefaultPrompt::default();
        rl.handle_event(&prompt, ReedlineEvent::Edit(vec![EditCommand::PasteSystem]))
            .expect("edit ok");
        assert_eq!(
            interceptor
                .paste_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert_eq!(rl.editor.get_buffer(), "XY");
    }

    #[cfg(feature = "system_clipboard")]
    #[test]
    fn paste_interceptor_noop_inserts_nothing() {
        // A `Noop` action fires the hook but leaves the buffer untouched.
        let interceptor = Arc::new(StubInterceptor {
            paste_calls: std::sync::atomic::AtomicUsize::new(0),
            action: crate::PasteAction::Noop,
            expand: None,
        });
        let mut rl =
            seam_engine(Box::<crate::Emacs>::default()).with_paste_interceptor(interceptor.clone());
        let prompt = DefaultPrompt::default();
        rl.handle_event(&prompt, ReedlineEvent::Edit(vec![EditCommand::PasteSystem]))
            .expect("edit ok");
        assert_eq!(
            interceptor
                .paste_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert_eq!(rl.editor.get_buffer(), "");
    }

    #[cfg(feature = "system_clipboard")]
    #[test]
    fn paste_interceptor_expands_on_submit() {
        // On submit, an installed interceptor may replace the buffer (compact
        // placeholder -> full text); the replacement is what `Signal::Success`
        // returns.
        let interceptor = Arc::new(StubInterceptor {
            paste_calls: std::sync::atomic::AtomicUsize::new(0),
            action: crate::PasteAction::Noop,
            expand: Some("expanded text".into()),
        });
        let mut rl =
            seam_engine(Box::<crate::Emacs>::default()).with_paste_interceptor(interceptor);
        rl.run_edit_commands(&[EditCommand::InsertString("[ref #1]".into())]);
        let prompt = DefaultPrompt::default();
        match rl.submit_buffer(&prompt).expect("submit ok") {
            EventStatus::Exits(Signal::Success(buf)) => assert_eq!(buf, "expanded text"),
            _ => panic!("expected successful submit with expanded buffer"),
        }
        assert_eq!(rl.editor.get_buffer(), "");
    }

    // Stub burst hook: a fixed oracle whose `enter_is_newline` and
    // `is_burst_active` return configured constants, so both the short-paste
    // Enter-reclassification seam and the full burst-coalescing seam can be
    // exercised without real arrival timing.
    pub(super) struct StubBurst {
        pub(super) enter_newline: bool,
        pub(super) active: bool,
    }
    impl crate::PasteBurstHook for StubBurst {
        fn on_char(&self, _c: char) {}
        fn enter_is_newline(&self) -> bool {
            self.enter_newline
        }
        fn is_burst_active(&self) -> bool {
            self.active
        }
        fn poll_timeout(&self) -> Duration {
            Duration::from_millis(1)
        }
        fn settle(&self) {}
        fn resolve_burst(&self, _coalesced: &str) -> Option<String> {
            None
        }
    }

    #[test]
    fn with_paste_burst_installs_hook() {
        let rl =
            seam_engine(Box::<crate::Emacs>::default()).with_paste_burst(Arc::new(StubBurst {
                enter_newline: false,
                active: false,
            }));
        assert!(rl.paste_burst.is_some());
    }

    #[test]
    fn paste_burst_reclassifies_enter_as_newline() {
        // With a burst hook whose oracle says a bare Enter is paste-embedded,
        // the Enter inserts a newline instead of submitting the line.
        let mut rl =
            seam_engine(Box::<crate::Emacs>::default()).with_paste_burst(Arc::new(StubBurst {
                enter_newline: true,
                active: false,
            }));
        rl.run_edit_commands(&[EditCommand::InsertString("ab".into())]);
        drive(&mut rl, &[key(KeyCode::Enter)]);
        assert_eq!(rl.editor.get_buffer(), "ab\n");
    }

    #[test]
    fn paste_burst_embedded_enters_coalesce_without_submit() {
        // In the coalescing path, when the oracle judges every Enter to be
        // paste-embedded, a multi-line burst folds into one insertion with its
        // newlines preserved and does NOT submit.
        let mut rl =
            seam_engine(Box::<crate::Emacs>::default()).with_paste_burst(Arc::new(StubBurst {
                enter_newline: true,
                active: true,
            }));
        let prompt = DefaultPrompt::default();
        let result = rl
            .process_input_batch(
                &prompt,
                vec![
                    Event::Key(ch('a')),
                    Event::Key(key(KeyCode::Enter)),
                    Event::Key(ch('b')),
                ],
            )
            .expect("batch ok");
        assert!(matches!(result, ControlFlow::Continue(())));
        assert_eq!(rl.editor.get_buffer(), "a\nb");
    }

    #[test]
    fn paste_burst_enter_coalesces_as_newline_without_submit() {
        // An Enter drained into an active burst batch is always coalesced as
        // an embedded newline, never a submit: a detected burst never
        // consults the oracle for its Enters (see `enter_is_newline`'s docs),
        // it treats every one of them as paste-embedded. The coalescing path
        // inserts the pasted chars with the Enter folded in as `\n`, and the
        // line stays unsubmitted.
        let mut rl =
            seam_engine(Box::<crate::Emacs>::default()).with_paste_burst(Arc::new(StubBurst {
                enter_newline: true,
                active: true,
            }));
        let prompt = DefaultPrompt::default();
        let result = rl
            .process_input_batch(
                &prompt,
                vec![
                    Event::Key(ch('h')),
                    Event::Key(ch('i')),
                    Event::Key(key(KeyCode::Enter)),
                ],
            )
            .expect("batch ok");
        assert!(matches!(result, ControlFlow::Continue(())));
        assert_eq!(rl.editor.get_buffer(), "hi\n");
    }

    #[test]
    fn paste_burst_batch_keeps_a_resize() {
        // The burst drain pushes every event it reads, so a resize arriving
        // mid-paste lands in the burst batch. It must reach the painter like
        // it does on the ordinary path, not be dropped as a paste artifact.
        let mut rl =
            seam_engine(Box::<crate::Emacs>::default()).with_paste_burst(Arc::new(StubBurst {
                enter_newline: true,
                active: true,
            }));
        let prompt = DefaultPrompt::default();
        let result = rl
            .process_input_batch(
                &prompt,
                vec![
                    Event::Key(ch('a')),
                    Event::Resize(120, 40),
                    Event::Key(ch('b')),
                ],
            )
            .expect("batch ok");
        assert!(matches!(result, ControlFlow::Continue(())));
        assert_eq!(rl.editor.get_buffer(), "ab");
        assert_eq!(
            (rl.painter.screen_width(), rl.painter.screen_height()),
            (120, 40)
        );
    }

    #[test]
    fn paste_burst_settles_only_after_a_burst_batch() {
        // `settle` follows a batch that held a burst and no other: a batch
        // without one leaves the detector's count alone, so an event source
        // that delivers one event per batch can still reach the threshold.
        struct CountingBurst {
            active: bool,
            settles: std::sync::atomic::AtomicUsize,
        }
        impl crate::PasteBurstHook for CountingBurst {
            fn on_char(&self, _c: char) {}
            fn enter_is_newline(&self) -> bool {
                false
            }
            fn is_burst_active(&self) -> bool {
                self.active
            }
            fn poll_timeout(&self) -> Duration {
                Duration::from_millis(1)
            }
            fn settle(&self) {
                self.settles
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            fn resolve_burst(&self, _coalesced: &str) -> Option<String> {
                None
            }
        }
        fn settles_after_one_batch(active: bool) -> usize {
            let hook = Arc::new(CountingBurst {
                active,
                settles: std::sync::atomic::AtomicUsize::new(0),
            });
            let mut rl = seam_engine(Box::<crate::Emacs>::default()).with_paste_burst(hook.clone());
            drive(&mut rl, &[ch('a')]);
            rl.settle_paste_burst();
            assert_eq!(rl.editor.get_buffer(), "a");
            hook.settles.load(std::sync::atomic::Ordering::Relaxed)
        }

        assert_eq!(settles_after_one_batch(false), 0, "batch without a burst");
        assert_eq!(settles_after_one_batch(true), 1, "burst batch");
    }

    #[test]
    fn paste_burst_typed_line_still_submits() {
        // With no `settle` after a batch without a burst, the detector's timing
        // carries into the next batch. A detector that keeps its window below
        // human typing speed, like the `paste_burst` example's, must still let
        // a typed line submit; only an Enter inside the window is a newline.
        // The clock is passed in, and `on_char` is fed by hand, since the read
        // loop that feeds it needs a terminal.
        use crate::PasteBurstHook;

        const GAP: Duration = Duration::from_millis(10);

        #[derive(Default)]
        struct ClockedBurst {
            // (now, when the last char arrived)
            clock: std::sync::Mutex<(Duration, Option<Duration>)>,
        }
        impl ClockedBurst {
            fn advance(&self, by: Duration) {
                self.clock.lock().unwrap().0 += by;
            }
        }
        impl PasteBurstHook for ClockedBurst {
            fn on_char(&self, _c: char) {
                let mut clock = self.clock.lock().unwrap();
                clock.1 = Some(clock.0);
            }
            fn enter_is_newline(&self) -> bool {
                let (now, last) = *self.clock.lock().unwrap();
                last.is_some_and(|last| now - last < GAP)
            }
            fn is_burst_active(&self) -> bool {
                false
            }
            fn poll_timeout(&self) -> Duration {
                Duration::from_millis(1)
            }
            fn settle(&self) {
                self.clock.lock().unwrap().1 = None;
            }
            fn resolve_burst(&self, _coalesced: &str) -> Option<String> {
                None
            }
        }

        // Type `ls` at 100ms a key, one batch per key, then press Enter `wait`
        // after the last one.
        fn type_ls_then_enter(wait: Duration) -> (Reedline, Option<Signal>) {
            let hook = Arc::new(ClockedBurst::default());
            let mut rl = seam_engine(Box::<crate::Emacs>::default()).with_paste_burst(hook.clone());
            for c in ['l', 's'] {
                hook.advance(Duration::from_millis(100));
                hook.on_char(c);
                drive(&mut rl, &[ch(c)]);
                rl.settle_paste_burst();
            }
            hook.advance(wait);
            let signal = drive_until_signal(&mut rl, &[key(KeyCode::Enter)]);
            (rl, signal)
        }

        let (_, signal) = type_ls_then_enter(Duration::from_millis(100));
        assert!(matches!(signal, Some(Signal::Success(ref line)) if line == "ls"));

        let (rl, signal) = type_ls_then_enter(Duration::from_millis(2));
        assert!(signal.is_none(), "an Enter inside the window inserts");
        assert_eq!(rl.editor.get_buffer(), "ls\n");
    }

    #[test]
    fn paste_burst_batch_keeps_a_tab() {
        // A tab inside a burst batch is pasted text, so it is coalesced into
        // the insert as `\t` rather than dropped as a paste artifact.
        let mut rl =
            seam_engine(Box::<crate::Emacs>::default()).with_paste_burst(Arc::new(StubBurst {
                enter_newline: true,
                active: true,
            }));
        let prompt = DefaultPrompt::default();
        let result = rl
            .process_input_batch(
                &prompt,
                vec![
                    Event::Key(ch('a')),
                    Event::Key(key(KeyCode::Tab)),
                    Event::Key(ch('b')),
                ],
            )
            .expect("batch ok");
        assert!(matches!(result, ControlFlow::Continue(())));
        assert_eq!(rl.editor.get_buffer(), "a\tb");
    }

    // ConPTY reports an AltGr char as Ctrl-Alt, and a raw LF arrives as
    // Ctrl-J. Both are pasted text, inside a burst and, for the newline, also
    // outside one when the oracle calls it embedded.
    #[rstest]
    #[case::altgr_in_burst(true, KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL | KeyModifiers::ALT), "a@b")]
    #[case::lf_in_burst(true, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL), "a\nb")]
    #[case::lf_outside_burst(
        false,
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        "a\nb"
    )]
    fn paste_burst_keeps_the_pasted_key(
        #[case] active: bool,
        #[case] pasted: KeyEvent,
        #[case] expected: &str,
    ) {
        let mut rl =
            seam_engine(Box::<crate::Emacs>::default()).with_paste_burst(Arc::new(StubBurst {
                enter_newline: true,
                active,
            }));
        let prompt = DefaultPrompt::default();
        let result = rl
            .process_input_batch(
                &prompt,
                vec![Event::Key(ch('a')), Event::Key(pasted), Event::Key(ch('b'))],
            )
            .expect("batch ok");
        assert!(matches!(result, ControlFlow::Continue(())));
        assert_eq!(rl.editor.get_buffer(), expected);
    }

    #[test]
    fn immediately_accept_submits_with_a_burst_hook_reporting_active() {
        // Nothing is read in `immediately_accept` mode, so the burst arm has
        // nothing to insert; the synthetic `Submit` must still be pushed, or a
        // hook that reports an active burst leaves `read_line` spinning.
        let mut rl =
            seam_engine(Box::<crate::Emacs>::default()).with_paste_burst(Arc::new(StubBurst {
                enter_newline: true,
                active: true,
            }));
        rl.immediately_accept = true;
        rl.run_edit_commands(&[EditCommand::InsertString("hi".into())]);
        let prompt = DefaultPrompt::default();
        match rl.process_input_batch(&prompt, vec![]).expect("batch ok") {
            ControlFlow::Break(Signal::Success(buf)) => assert_eq!(buf, "hi"),
            other => panic!("expected immediate submit, got {other:?}"),
        }
    }

    #[cfg(feature = "system_clipboard")]
    #[test]
    fn intercepted_paste_reaches_an_open_menu() {
        // The text an interceptor returns is applied as an ordinary edit, so
        // an open completion menu is sent `MenuEvent::Edit` for it the same
        // way it is for a plain `PasteSystem`. The queued event is what the
        // paint cycle reloads the values from (`update_working_details`), so
        // that is where the difference shows: without the event the menu
        // keeps the values it had before the paste.
        fn active_menu_values(rl: &Reedline) -> usize {
            rl.menus
                .iter()
                .find(|menu| menu.is_active())
                .expect("menu open")
                .get_values()
                .len()
        }

        let interceptor = Arc::new(StubInterceptor {
            paste_calls: std::sync::atomic::AtomicUsize::new(0),
            action: crate::PasteAction::InsertText("r".into()),
            expand: None,
        });
        let completer = Box::new(DefaultCompleter::new_with_wordlen(
            vec![
                String::from("carpet"),
                String::from("cattle"),
                String::from("dog"),
            ],
            1,
        ));
        let completion_menu = ReedlineMenu::EngineCompleter(Box::new(
            ColumnarMenu::default().with_name("completion_menu"),
        ));
        let mut rl = Reedline::create()
            .with_completer(completer)
            .with_menu(completion_menu)
            .with_paste_interceptor(interceptor);
        let prompt = DefaultPrompt::default();
        rl.run_edit_commands(&[EditCommand::InsertString(String::from("ca"))]);
        rl.handle_event(
            &prompt,
            ReedlineEvent::Menu(String::from("completion_menu")),
        )
        .expect("menu opens");
        apply_menu_paint_cycle(&mut rl);
        assert_eq!(
            active_menu_values(&rl),
            2,
            "\"ca\" matches both carpet and cattle"
        );

        rl.handle_event(&prompt, ReedlineEvent::Edit(vec![EditCommand::PasteSystem]))
            .expect("edit ok");
        assert_eq!(rl.editor.get_buffer(), "car");
        apply_menu_paint_cycle(&mut rl);
        assert_eq!(active_menu_values(&rl), 1, "narrowed to \"carpet\"");
    }

    /// Menus are found by name, so adding a second menu under a taken name
    /// replaces the first (in its place) instead of hiding behind it.
    #[test]
    fn with_menu_replaces_a_menu_of_the_same_name() {
        let menu = |name: &str, marker: &str| {
            ReedlineMenu::EngineCompleter(Box::new(
                ColumnarMenu::default().with_name(name).with_marker(marker),
            ))
        };
        let mut rl = Reedline::create()
            .with_completer(Box::new(DefaultCompleter::new_with_wordlen(
                vec![String::from("carpet")],
                1,
            )))
            .with_menu(menu("completion_menu", "first> "))
            .with_menu(menu("history_menu", "history> "))
            .with_menu(menu("completion_menu", "second> "));

        let names: Vec<&str> = rl.menus.iter().map(|menu| menu.name()).collect();
        assert_eq!(
            names,
            ["completion_menu", "history_menu"],
            "the replacement keeps the original's place"
        );

        rl.run_edit_commands(&[EditCommand::InsertString(String::from("ca"))]);
        rl.handle_event(
            &DefaultPrompt::default(),
            ReedlineEvent::Menu(String::from("completion_menu")),
        )
        .expect("menu opens");
        let opened = rl
            .menus
            .iter()
            .find(|menu| menu.is_active())
            .expect("a menu is open");
        assert_eq!(opened.indicator(), "second> ", "the later menu answers");
    }

    #[test]
    fn paste_burst_resolve_burst_inserts_placeholder() {
        // When the hook's `resolve_burst` reference-ifies the coalesced burst
        // text, the read loop inserts the placeholder it returned instead of
        // the raw pasted text.
        struct PlaceholderBurst;
        impl crate::PasteBurstHook for PlaceholderBurst {
            fn on_char(&self, _c: char) {}
            fn enter_is_newline(&self) -> bool {
                true
            }
            fn is_burst_active(&self) -> bool {
                true
            }
            fn poll_timeout(&self) -> Duration {
                Duration::from_millis(1)
            }
            fn settle(&self) {}
            fn resolve_burst(&self, _coalesced: &str) -> Option<String> {
                Some("[Pasted text #1 +2 lines]".into())
            }
        }

        let mut rl = seam_engine(Box::<crate::Emacs>::default())
            .with_paste_burst(Arc::new(PlaceholderBurst));
        let prompt = DefaultPrompt::default();
        let result = rl
            .process_input_batch(
                &prompt,
                vec![
                    Event::Key(ch('a')),
                    Event::Key(key(KeyCode::Enter)),
                    Event::Key(ch('b')),
                    Event::Key(key(KeyCode::Enter)),
                    Event::Key(ch('c')),
                ],
            )
            .expect("batch ok");
        assert!(matches!(result, ControlFlow::Continue(())));
        assert_eq!(rl.editor.get_buffer(), "[Pasted text #1 +2 lines]");
    }

    #[test]
    fn no_burst_hook_enter_submits() {
        // Without a burst hook, a bare Enter submits as before — the opt-in
        // no-op default guard.
        let mut rl = seam_engine(Box::<crate::Emacs>::default());
        rl.run_edit_commands(&[EditCommand::InsertString("ab".into())]);
        let prompt = DefaultPrompt::default();
        match rl
            .process_input_batch(&prompt, vec![Event::Key(key(KeyCode::Enter))])
            .expect("batch ok")
        {
            ControlFlow::Break(Signal::Success(buf)) => assert_eq!(buf, "ab"),
            other => panic!("expected submit, got {other:?}"),
        }
    }

    #[test]
    fn reedline_is_send() {
        // `Reedline` must stay `Send` so it can be moved across threads.
        // The `Send` bound lives on the stored `Box<dyn Completer + Send>`
        // (engine + `ReedlineMenu`), not on the `Completer`/`Menu` traits
        // themselves, so this guards against that bound being dropped.
        fn assert_send<T: Send>() {}
        assert_send::<Reedline>();
    }

    #[test]
    fn test_cursor_position_after_multiline_history_navigation() {
        // Test for https://github.com/nushell/reedline/pull/899
        // Ensure that after navigating to a multiline history entry and then
        // running edit commands, the cursor doesn't jump unexpectedly.
        // The fix prevents set_buffer() from being called unnecessarily,
        // which would reset the insertion point.

        let mut reedline = Reedline::create();

        // Add a multiline entry to history
        let multiline_command = "echo 'line 1'\necho 'line 2'\necho 'line 3'";
        let history_item = HistoryItem::from_command_line(multiline_command);
        reedline
            .history
            .save(history_item)
            .expect("Failed to save history");

        // Navigate to previous history
        reedline.previous_history().expect("history ok");

        // Get the initial insertion point after history navigation
        let initial_insertion_point = reedline.current_insertion_point();

        // The buffer should contain our multiline command
        assert_eq!(reedline.current_buffer_contents(), multiline_command);

        // After the fix, previous_history() positions cursor at end of first line
        // (after move_to_start + move_to_line_end)
        let first_line_end = multiline_command.find('\n').unwrap();
        assert_eq!(initial_insertion_point, first_line_end);

        // Now simulate pressing the right arrow key, which should move cursor right
        // Without the fix, set_buffer() would be called and reset the insertion point,
        // causing the cursor to jump unexpectedly. With the fix, it stays where it is
        // and moves correctly.
        reedline.run_edit_commands(&[EditCommand::MoveRight { select: false }]);

        let after_move_insertion_point = reedline.current_insertion_point();

        // The cursor should have moved right by 1 from where it was
        assert_eq!(after_move_insertion_point, initial_insertion_point + 1);

        // The buffer should still be unchanged
        assert_eq!(reedline.current_buffer_contents(), multiline_command);
    }

    // --- history walk across a recalled multi-line entry (#1109 regression) ---

    /// History holds `older` then `one\ntwo` (newest).
    fn two_entry_history_engine() -> Reedline {
        let mut rl = seam_engine(Box::<Emacs>::default());
        for cmd in ["older", "one\ntwo"] {
            rl.history
                .save(HistoryItem::from_command_line(cmd))
                .expect("save history");
        }
        rl
    }

    #[test]
    fn down_inside_recalled_multiline_entry_keeps_walking_forward() {
        let mut rl = two_entry_history_engine();
        drive(&mut rl, &[key(KeyCode::Up)]);
        assert_eq!(rl.editor.get_buffer(), "one\ntwo", "setup");
        assert_eq!(rl.editor.insertion_point(), 3, "setup: end of line 1");

        drive(&mut rl, &[key(KeyCode::Down)]);
        assert_eq!(rl.editor.get_buffer(), "one\ntwo", "moves to line 2 first");
        assert!(rl.editor.insertion_point() > 3, "setup: on line 2");

        drive(&mut rl, &[key(KeyCode::Down)]);
        assert_eq!(
            rl.editor.get_buffer(),
            "",
            "from the last line, Down walks forward to the empty draft"
        );
    }

    #[test]
    fn up_inside_recalled_multiline_entry_keeps_walking_back() {
        let mut rl = two_entry_history_engine();
        drive(&mut rl, &[key(KeyCode::Up), key(KeyCode::Down)]);
        assert_eq!(rl.editor.get_buffer(), "one\ntwo", "setup");
        assert!(rl.editor.insertion_point() > 3, "setup: on line 2");

        drive(&mut rl, &[key(KeyCode::Up)]);
        assert_eq!(rl.editor.get_buffer(), "one\ntwo", "moves to line 1 first");
        assert!(rl.editor.insertion_point() <= 3, "setup: on line 1");

        drive(&mut rl, &[key(KeyCode::Up)]);
        assert_eq!(
            rl.editor.get_buffer(),
            "older",
            "from the first line, Up walks back to the older entry"
        );
    }

    // --- Up and Down report what they did ---

    /// What an event reports when the engine handles it.
    fn status_of(rl: &mut Reedline, event: ReedlineEvent) -> EventStatus {
        rl.handle_editor_event(&DefaultPrompt::default(), event)
            .expect("event ok")
    }

    /// On the line being typed, with nothing newer below it, Down has nowhere
    /// to go. It says so, and a binding built on `UntilFound` gets to try its
    /// next event — the way `Left` and `Right` already report at the edges.
    #[test]
    fn down_on_the_line_being_typed_is_inapplicable() {
        let mut rl = two_entry_history_engine();
        rl.run_edit_commands(&[EditCommand::InsertString("typed".into())]);
        assert!(matches!(
            status_of(&mut rl, ReedlineEvent::Down),
            EventStatus::Inapplicable
        ));
        assert_eq!(rl.editor.get_buffer(), "typed", "and nothing moved");
    }

    /// With history to walk, Down is handled: forward an entry, then to the
    /// draft, and only then inapplicable — and it stays so.
    #[test]
    fn down_walks_forward_through_history_and_is_handled_until_it_cannot() {
        let mut rl = two_entry_history_engine();
        drive(&mut rl, &[key(KeyCode::Up), key(KeyCode::Up)]);
        assert_eq!(rl.editor.get_buffer(), "older", "setup");
        assert!(matches!(
            status_of(&mut rl, ReedlineEvent::Down),
            EventStatus::Handled
        ));
        assert_eq!(rl.editor.get_buffer(), "one\ntwo", "forward one entry");
        assert!(
            matches!(
                status_of(&mut rl, ReedlineEvent::Down),
                EventStatus::Handled
            ),
            "to the draft"
        );
        assert_eq!(rl.editor.get_buffer(), "");
        assert!(
            matches!(
                status_of(&mut rl, ReedlineEvent::Down),
                EventStatus::Inapplicable
            ),
            "nothing below the draft"
        );
        assert!(
            matches!(
                status_of(&mut rl, ReedlineEvent::Down),
                EventStatus::Inapplicable
            ),
            "and it stays that way"
        );
    }

    /// Inside a multi-line buffer, Down is handled while it moves the cursor:
    /// down a line, then to the end of the last one. Only then, with the
    /// cursor at the end of the line being typed, has it nowhere to go.
    #[test]
    fn down_inside_a_multiline_buffer_is_handled_while_the_cursor_moves() {
        let mut rl = seam_engine(Box::<Emacs>::default());
        rl.run_edit_commands(&[
            EditCommand::InsertString("one\ntwo".into()),
            EditCommand::MoveToStart { select: false },
        ]);
        assert!(
            matches!(
                status_of(&mut rl, ReedlineEvent::Down),
                EventStatus::Handled
            ),
            "to line 2"
        );
        assert!(
            matches!(
                status_of(&mut rl, ReedlineEvent::Down),
                EventStatus::Handled
            ),
            "to its end"
        );
        assert_eq!(rl.editor.insertion_point(), 7);
        assert!(matches!(
            status_of(&mut rl, ReedlineEvent::Down),
            EventStatus::Inapplicable
        ));
    }

    /// Up mirrors Down: handled while there is an older entry, inapplicable
    /// at the oldest, and with no history at all.
    #[test]
    fn up_is_inapplicable_once_history_is_exhausted() {
        let mut rl = two_entry_history_engine();
        assert!(matches!(
            status_of(&mut rl, ReedlineEvent::Up),
            EventStatus::Handled
        ));
        assert_eq!(rl.editor.get_buffer(), "one\ntwo", "the newest entry");
        assert!(
            matches!(status_of(&mut rl, ReedlineEvent::Up), EventStatus::Handled),
            "to the oldest"
        );
        assert_eq!(rl.editor.get_buffer(), "older");
        assert!(
            matches!(
                status_of(&mut rl, ReedlineEvent::Up),
                EventStatus::Inapplicable
            ),
            "nothing older"
        );
        assert_eq!(rl.editor.get_buffer(), "older", "and nothing moved");

        let mut empty = seam_engine(Box::<Emacs>::default());
        assert!(
            matches!(
                status_of(&mut empty, ReedlineEvent::Up),
                EventStatus::Inapplicable
            ),
            "no history at all"
        );
    }

    /// The report is what `UntilFound` consults: Down on the line being typed
    /// falls through to the next event in the binding.
    #[test]
    fn until_found_falls_through_down_on_the_line_being_typed() {
        let mut rl = two_entry_history_engine();
        rl.run_edit_commands(&[EditCommand::InsertString("typed".into())]);
        let status = rl
            .handle_editor_event(
                &DefaultPrompt::default(),
                ReedlineEvent::UntilFound(vec![
                    ReedlineEvent::Down,
                    ReedlineEvent::Edit(vec![EditCommand::InsertString("!".into())]),
                ]),
            )
            .expect("event ok");
        assert!(matches!(status, EventStatus::Handled));
        assert_eq!(rl.editor.get_buffer(), "typed!", "the second event ran");
    }

    // --- a history that refuses to save ---

    struct RefusingHistory;

    impl History for RefusingHistory {
        fn save(&mut self, _h: HistoryItem) -> crate::Result<HistoryItem> {
            Err(ReedlineError(ReedlineErrorVariants::OtherHistoryError(
                "refused",
            )))
        }
        fn load(&self, _id: HistoryItemId) -> crate::Result<HistoryItem> {
            unreachable!("not used")
        }
        fn count(&self, _query: SearchQuery) -> crate::Result<i64> {
            Ok(0)
        }
        fn search(&self, _query: SearchQuery) -> crate::Result<Vec<HistoryItem>> {
            Ok(vec![])
        }
        fn update(
            &mut self,
            _id: HistoryItemId,
            _updater: &dyn Fn(HistoryItem) -> HistoryItem,
        ) -> crate::Result<()> {
            unreachable!("not used")
        }
        fn clear(&mut self) -> crate::Result<()> {
            Ok(())
        }
        fn delete(&mut self, _h: HistoryItemId) -> crate::Result<()> {
            Ok(())
        }
        fn sync(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn session(&self) -> Option<HistorySessionId> {
            None
        }
    }

    fn refusing_history_engine() -> Reedline {
        let mut rl = seam_engine(Box::<Emacs>::default()).with_history(Box::new(RefusingHistory));
        rl.painter.force_prompt_anchored_for_test(0);
        rl
    }

    #[test]
    fn failed_history_save_still_returns_the_line_and_stashes_the_error() {
        let mut rl = refusing_history_engine();
        let signal = drive_until_signal(&mut rl, &[ch('l'), ch('s'), key(KeyCode::Enter)]);
        assert!(
            matches!(signal, Some(Signal::Success(ref s)) if s == "ls"),
            "got {signal:?}"
        );
        let err = rl.take_history_save_error();
        assert!(err.is_some(), "the save error is stashed");
        assert!(rl.take_history_save_error().is_none(), "cleared on read");
    }

    #[test]
    fn failed_history_save_keeps_the_entry_reachable() {
        let mut rl = refusing_history_engine();
        drive_until_signal(&mut rl, &[ch('l'), ch('s'), key(KeyCode::Enter)]);

        drive(&mut rl, &[key(KeyCode::Up)]);
        assert_eq!(rl.editor.get_buffer(), "ls", "Up recalls the unsaved entry");

        rl.update_last_command_context(&|mut item| {
            item.exit_status = Some(7);
            item
        })
        .expect("context update works off the store");
        assert!(matches!(
            rl.history_last_run,
            HistoryLastRun::Excluded {
                item: HistoryItem {
                    exit_status: Some(7),
                    ..
                },
                ..
            }
        ));
    }

    // nushell#19188 for an excluded line: the next read drops its context
    // but keeps the item, since Up still recalls it.
    #[test]
    fn a_read_after_an_excluded_submit_keeps_only_the_recall() {
        let mut rl = seam_engine(Box::new(crate::Emacs::default()))
            .with_history_exclusion_prefix(Some(" ".into()));
        drive_until_signal(&mut rl, &[ch(' '), ch('l'), ch('s'), key(KeyCode::Enter)]);
        assert!(rl.has_last_command_context(), "the submit sets the context");

        rl.begin_read();
        drive_until_signal(
            &mut rl,
            &[KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)],
        );
        assert!(!rl.has_last_command_context());
        assert!(rl.update_last_command_context(&|item| item).is_err());

        drive(&mut rl, &[key(KeyCode::Up)]);
        assert_eq!(rl.editor.get_buffer(), " ls", "Up still recalls it");
    }

    // nushell#19188: a `read_line` that ends without a submit must not leave
    // the previous call's context behind, or the host writes its metadata
    // onto the older entry.
    #[rstest]
    #[case::host_command(&[KeyEvent::new(KeyCode::Char('h'), KeyModifiers::ALT)], "HostCommand")]
    #[case::ctrl_c(&[KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)], "CtrlC")]
    #[case::empty_enter(&[key(KeyCode::Enter)], "Success")]
    fn a_read_without_a_submit_has_no_command_context(
        #[case] keys: &[KeyEvent],
        #[case] expected: &str,
    ) {
        let mut rl = seam_engine(emacs_with(
            KeyModifiers::ALT,
            KeyCode::Char('h'),
            ReedlineEvent::ExecuteHostCommand("cmd".into()),
        ));
        drive_until_signal(&mut rl, &[ch('l'), ch('s'), key(KeyCode::Enter)]);
        assert!(rl.has_last_command_context(), "the submit sets the context");

        rl.begin_read();
        let signal = drive_until_signal(&mut rl, keys).expect("the read exits");
        let name = match signal {
            Signal::HostCommand(_) => "HostCommand",
            Signal::CtrlC(_) => "CtrlC",
            Signal::Success(ref s) if s.is_empty() => "Success",
            ref other => panic!("unexpected {other:?}"),
        };
        assert_eq!(name, expected);
        assert!(!rl.has_last_command_context());
    }

    // The painter resumes from a host command's suspended state on the next
    // read only, so `begin_read` hands it over once.
    #[test]
    fn begin_read_hands_over_the_suspended_state_once() {
        let mut rl = seam_engine(emacs_with(
            KeyModifiers::ALT,
            KeyCode::Char('h'),
            ReedlineEvent::ExecuteHostCommand("cmd".into()),
        ));
        assert!(rl.begin_read().is_none(), "nothing suspended yet");

        let signal = drive_until_signal(
            &mut rl,
            &[KeyEvent::new(KeyCode::Char('h'), KeyModifiers::ALT)],
        );
        assert!(matches!(signal, Some(Signal::HostCommand(_))));
        assert!(rl.begin_read().is_some(), "the host command suspended");
        assert!(rl.begin_read().is_none(), "a second read starts fresh");
    }

    #[test]
    fn thread_safe() {
        fn f<S: Send>(_: S) {}
        f(Reedline::create());
    }

    #[test]
    fn thread_safe_with_idle_callback() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        fn f<S: Send>(_: S) {}

        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();

        let reedline = Reedline::create()
            .with_poll_interval(Duration::from_millis(100))
            .with_idle_callback(Box::new(move || {
                counter_clone.fetch_add(1, Ordering::SeqCst);
            }));

        // Verify that Reedline with idle_callback is still Send
        f(reedline);
    }

    #[test]
    fn idle_callback_builder_pattern() {
        // Test that with_idle_callback can be chained with other builder methods
        let _reedline = Reedline::create()
            .with_quick_completions(true)
            .with_poll_interval(Duration::from_millis(33))
            .with_idle_callback(Box::new(|| {}))
            .with_partial_completions(true);
    }

    #[test]
    fn mouse_click_osc133_sets_semantic_markers() {
        let reedline = Reedline::create().with_mouse_click(MouseClickMode::EnabledWithOsc133);
        let markers = reedline
            .painter
            .semantic_markers()
            .expect("expected semantic markers");

        assert_eq!(
            markers.prompt_start(PromptKind::Primary).as_ref(),
            "\x1b]133;A;k=i;click_events=1\x1b\\"
        );
    }

    /// Drive one key per batch, stopping at the first `Signal`.
    fn drive_until_signal(rl: &mut Reedline, keys: &[KeyEvent]) -> Option<Signal> {
        let prompt = DefaultPrompt::default();
        for k in keys {
            match rl
                .process_input_batch(&prompt, vec![Event::Key(*k)])
                .expect("batch ok")
            {
                ControlFlow::Break(signal) => return Some(signal),
                ControlFlow::Continue(()) => {}
            }
        }
        None
    }

    // #1231: Ctrl-D exits without a repaint (Enter and Ctrl-C paint the line
    // they leave behind), so after a clear in the same batch the exit has to
    // show the cursor itself. Ctrl-C stays in as the paint's own check. The
    // re-anchor stands in for the clear, whose `terminal::size()` needs a tty.
    #[rstest]
    #[case::ctrl_c('c', r#"CtrlC("")"#)]
    #[case::ctrl_d('d', "CtrlD")]
    fn exit_before_the_next_paint_shows_the_cursor(#[case] key: char, #[case] expected: &str) {
        let mut rl = Reedline::create();
        rl.painter
            .initialize_prompt_position_with_size((80, 24), None)
            .unwrap();
        assert!(rl.painter.cursor_hidden_for_test());

        let signal = drive_until_signal(&mut rl, &[ctrl(key)]).expect("expected an exit");

        assert_eq!(format!("{signal:?}"), expected);
        assert!(!rl.painter.cursor_hidden_for_test());
    }

    /// A cancelled line is left behind under the transient prompt, as a
    /// submitted one is, from the line and from a history search alike.
    #[rstest]
    #[case::from_the_line(false)]
    #[case::from_a_history_search(true)]
    fn ctrl_c_paints_the_line_under_the_transient_prompt(#[case] searching: bool) {
        let transient = DefaultPrompt::new(
            crate::DefaultPromptSegment::Basic(String::from("transient")),
            crate::DefaultPromptSegment::Empty,
        );
        let mut rl = Reedline::create().with_transient_prompt(Box::new(transient));
        rl.painter = Painter::new(W::capture());
        rl.painter.handle_resize(80, 24);
        rl.painter.force_prompt_anchored_for_test(0);
        rl.run_edit_commands(&[EditCommand::InsertString("abc".into())]);
        if searching {
            send(&mut rl, ReedlineEvent::SearchHistory);
            assert_eq!(rl.input_mode, InputMode::HistorySearch, "setup");
        }
        let painted =
            |rl: &Reedline| String::from_utf8_lossy(rl.painter.captured_for_test()).into_owned();
        assert!(!painted(&rl).contains("transient"), "setup");

        let signal = drive_until_signal(&mut rl, &[ctrl('c')]).expect("expected an exit");

        assert_eq!(format!("{signal:?}"), r#"CtrlC("abc")"#);
        assert!(painted(&rl).contains("transient"));
    }

    /// `DefaultValidator` reads an unclosed `"` as incomplete, so `Enter` breaks
    /// the line instead of submitting it and leaves the buffer inspectable.
    fn helix_engine_with_validator() -> Reedline {
        let mut rl = Reedline::create()
            .with_edit_mode(Box::<crate::Helix>::default())
            .with_validator(Box::new(crate::DefaultValidator));
        rl.painter.force_prompt_anchored_for_test(0);
        rl
    }

    // --- submitting from helix normal mode ---
    //
    // The resting cursor is a selection and outlives the `next_mode` flip to
    // insert, so anything on the `Enter` path that opens with `delete_selection`
    // eats the covered grapheme. `InsertNewline` does, which makes the incomplete
    // branch the one that can observe it: a submitted buffer is cleared before
    // anything can be asserted about it.

    #[test]
    fn helix_normal_submit_keeps_the_grapheme_under_the_cursor() {
        let mut rl = helix_engine_with_validator();
        let signal = drive_until_signal(
            &mut rl,
            &[
                ch('"'),
                ch('a'),
                ch('b'),
                ch('c'),
                key(KeyCode::Esc),
                key(KeyCode::Enter),
            ],
        );
        assert!(signal.is_none(), "incomplete input must not submit");
        // Not `"ab\n`: the cursor rests *on* the `c`, which is not a selection
        // the break should consume.
        assert_eq!(rl.editor.get_buffer(), "\"abc\n");
    }

    #[test]
    fn helix_normal_submit_breaks_at_the_cursor_not_past_it() {
        let mut rl = helix_engine_with_validator();
        // `hh` walks the caret back onto the `a`.
        let signal = drive_until_signal(
            &mut rl,
            &[
                ch('"'),
                ch('a'),
                ch('b'),
                ch('c'),
                key(KeyCode::Esc),
                ch('h'),
                ch('h'),
                key(KeyCode::Enter),
            ],
        );
        assert!(signal.is_none(), "incomplete input must not submit");
        // The head already sits past the covered `a`, so collapsing forward
        // breaks there. A vi-style `MoveRight` would step one further and give
        // `"ab\nc`; a plain deselect would land before it, at `"\nabc`.
        assert_eq!(rl.editor.get_buffer(), "\"a\nbc");
    }

    /// Helix rests *on* the line terminator under `BlockOverNewline`, which vi
    /// never does, so a break from there is a case vi's handling never answers.
    #[test]
    fn helix_normal_submit_breaks_from_a_terminator() {
        let mut rl = helix_engine_with_validator();
        let signal = drive_until_signal(
            &mut rl,
            &[
                ch('"'),
                ch('a'),
                key(KeyCode::Esc),
                key(KeyCode::Enter),
                key(KeyCode::Esc),
                key(KeyCode::Enter),
            ],
        );
        assert!(signal.is_none(), "incomplete input must not submit");
        assert_eq!(rl.editor.get_buffer(), "\"a\n\n");
    }

    /// A keybinding flip into insert must collapse the resting selection first,
    /// exactly as `i` does. The helix block cursor *is* a one-grapheme
    /// selection, and `insert_char` deletes the selection before inserting, so
    /// without the collapse the first keystroke replaces the covered grapheme.
    #[test]
    fn switch_mode_into_insert_keeps_the_covered_grapheme() {
        let mut bindings = crate::default_helix_normal_keybindings();
        bindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Char('z'),
            ReedlineEvent::SwitchMode(PromptEditMode::Helix(PromptHelixMode::Insert)),
        );
        let mut rl = Reedline::create()
            .with_edit_mode(Box::new(
                crate::Helix::default().with_normal_keybindings(bindings),
            ))
            .with_validator(Box::new(crate::DefaultValidator));
        rl.painter.force_prompt_anchored_for_test(0);
        // `hh` walks the caret back onto the `a`, so the cursor covers a
        // grapheme with buffer on both sides of it.
        let signal = drive_until_signal(
            &mut rl,
            &[
                ch('"'),
                ch('a'),
                ch('b'),
                ch('c'),
                key(KeyCode::Esc),
                ch('h'),
                ch('h'),
                ch('z'),
                ch('X'),
            ],
        );
        assert!(signal.is_none(), "incomplete input must not submit");
        // Not `"Xbc`: the covered `a` is a resting cursor, not a selection the
        // insert should consume.
        assert_eq!(rl.editor.get_buffer(), "\"Xabc");
    }

    /// Vi visual rests min-width-1 under `RestPolicy::Block` just as helix does,
    /// so the same rule has to cover a `SwitchMode` flip out of it. Without the
    /// collapse the visual selection is still live and the first keystroke
    /// replaces it. The binding sits in the visual table, the one consulted
    /// once `v` has been pressed.
    #[test]
    fn switch_mode_out_of_vi_visual_keeps_the_covered_grapheme() {
        let mut bindings = crate::default_vi_visual_keybindings();
        bindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Char('z'),
            ReedlineEvent::SwitchMode(PromptEditMode::Vi(PromptViMode::Insert)),
        );
        let mut rl = Reedline::create()
            .with_edit_mode(Box::new(crate::Vi::new(
                crate::default_vi_insert_keybindings(),
                crate::default_vi_normal_keybindings(),
                bindings,
            )))
            .with_validator(Box::new(crate::DefaultValidator));
        rl.painter.force_prompt_anchored_for_test(0);
        // `hh` walks back onto the `a`, `v` enters visual covering it.
        let signal = drive_until_signal(
            &mut rl,
            &[
                ch('"'),
                ch('a'),
                ch('b'),
                ch('c'),
                key(KeyCode::Esc),
                ch('h'),
                ch('h'),
                ch('v'),
                ch('z'),
                ch('X'),
            ],
        );
        assert!(signal.is_none(), "incomplete input must not submit");
        assert_eq!(rl.editor.get_buffer(), "\"Xabc");
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// Registering a standby machine does not activate it.
    #[test]
    fn additional_edit_mode_stays_inactive_until_switched() {
        let rl = Reedline::create()
            .with_edit_mode(Box::<crate::Vi>::default())
            .with_additional_edit_mode(Box::<crate::Helix>::default());
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Vi(PromptViMode::Insert)
        );
    }

    /// A `SwitchMode` whose target names a standby machine activates it: the
    /// emacs binding fires, and the following keys are read by helix normal,
    /// where `h` is a motion rather than text.
    #[test]
    fn switch_mode_activates_a_standby_machine() {
        let mut rl = seam_engine(emacs_with(
            KeyModifiers::CONTROL,
            KeyCode::Char('h'),
            ReedlineEvent::SwitchMode(PromptEditMode::Helix(PromptHelixMode::Normal)),
        ))
        .with_additional_edit_mode(Box::<crate::Helix>::default())
        .with_validator(Box::new(crate::DefaultValidator));

        drive_until_signal(&mut rl, &[ch('a'), ch('b'), ch('c'), ctrl('h')]);
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Helix(PromptHelixMode::Normal)
        );
        // The block caret has nothing to the right at the buffer end, so the
        // commit covers the last grapheme `c`. `h` steps onto `b`, `i`
        // collapses in front of it, and `X` lands there.
        drive_until_signal(&mut rl, &[ch('h'), ch('i'), ch('X')]);
        assert_eq!(rl.editor.get_buffer(), "aXbc");
    }

    /// The block-caret repair is stated over the rest policy, so it covers a
    /// switch *between* machines too: leaving helix normal for emacs must not
    /// hand emacs a live one-grapheme selection to overwrite.
    #[test]
    fn switch_mode_between_machines_keeps_the_covered_grapheme() {
        let mut normal = crate::default_helix_normal_keybindings();
        normal.add_binding(
            KeyModifiers::NONE,
            KeyCode::Char('z'),
            ReedlineEvent::SwitchMode(PromptEditMode::Emacs),
        );
        let mut rl = seam_engine(Box::new(
            crate::Helix::default().with_normal_keybindings(normal),
        ))
        .with_additional_edit_mode(Box::<crate::Emacs>::default())
        .with_validator(Box::new(crate::DefaultValidator));

        let signal = drive_until_signal(
            &mut rl,
            &[
                ch('"'),
                ch('a'),
                ch('b'),
                ch('c'),
                key(KeyCode::Esc),
                ch('h'),
                ch('h'),
                ch('z'),
                ch('X'),
            ],
        );
        assert!(signal.is_none(), "incomplete input must not submit");
        assert_eq!(rl.prompt_edit_mode(), PromptEditMode::Emacs);
        assert_eq!(rl.editor.get_buffer(), "\"Xabc");
    }

    /// The target names the state, not just the machine: coming back to vi
    /// lands in the state the binding asked for, not where vi was left.
    #[test]
    fn switch_mode_lands_in_the_named_state() {
        let mut vi_insert = crate::default_vi_insert_keybindings();
        vi_insert.add_binding(
            KeyModifiers::CONTROL,
            KeyCode::Char('h'),
            ReedlineEvent::SwitchMode(PromptEditMode::Helix(PromptHelixMode::Normal)),
        );
        let mut helix_normal = crate::default_helix_normal_keybindings();
        helix_normal.add_binding(
            KeyModifiers::CONTROL,
            KeyCode::Char('v'),
            ReedlineEvent::SwitchMode(PromptEditMode::Vi(PromptViMode::Normal)),
        );
        let mut rl = seam_engine(Box::new(crate::Vi::new(
            vi_insert,
            crate::default_vi_normal_keybindings(),
            crate::default_vi_visual_keybindings(),
        )))
        .with_additional_edit_mode(Box::new(
            crate::Helix::default().with_normal_keybindings(helix_normal),
        ));

        drive_until_signal(&mut rl, &[ch('a'), ctrl('h')]);
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Helix(PromptHelixMode::Normal)
        );
        drive_until_signal(&mut rl, &[ctrl('v')]);
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Vi(PromptViMode::Normal)
        );
    }

    /// The shape from #1070: come back from a host command in normal mode.
    #[test]
    fn a_mode_switch_after_an_exit_in_a_list_still_runs() {
        let mut rl = seam_engine(Box::new(crate::Vi::default()));
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Vi(PromptViMode::Insert),
            "setup"
        );

        let status = send(
            &mut rl,
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::ExecuteHostCommand("cd foo".into()),
                ReedlineEvent::SwitchMode(PromptEditMode::Vi(PromptViMode::Normal)),
            ]),
        );

        assert!(
            matches!(&status, EventStatus::Exits(Signal::HostCommand(command)) if command == "cd foo"),
            "{status:?}"
        );
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Vi(PromptViMode::Normal)
        );
    }

    /// The exit has decided what the host gets. An edit after it would show up
    /// in the next prompt's buffer, and a second exit would clear the line the
    /// host command is meant to come back to.
    #[test]
    fn nothing_but_a_mode_switch_runs_after_an_exit_in_a_list() {
        let mut rl = seam_engine(Box::new(crate::Emacs::default()));
        rl.run_edit_commands(&[EditCommand::InsertString("echo hi".into())]);

        let status = send(
            &mut rl,
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::ExecuteHostCommand("cd foo".into()),
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('!')]),
                ReedlineEvent::CtrlC,
            ]),
        );

        assert!(
            matches!(&status, EventStatus::Exits(Signal::HostCommand(command)) if command == "cd foo"),
            "{status:?}"
        );
        assert_eq!(rl.current_buffer_contents(), "echo hi");
    }

    /// The history search takes a list one event at a time as well, and an
    /// exit from it leaves the same rest.
    #[test]
    fn a_mode_switch_after_an_exit_from_history_search_still_runs() {
        let mut rl = engine_in_history_search(Box::new(crate::Vi::default()));

        let status = send(
            &mut rl,
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::CtrlC,
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('!')]),
                ReedlineEvent::SwitchMode(PromptEditMode::Vi(PromptViMode::Normal)),
            ]),
        );

        assert!(
            matches!(status, EventStatus::Exits(Signal::CtrlC(_))),
            "{status:?}"
        );
        assert_eq!(rl.current_buffer_contents(), "");
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Vi(PromptViMode::Normal)
        );
    }

    fn alt(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT)
    }

    /// Switching into emacs from any state leaves the cursor where it was: a
    /// bar caret stays put, a block caret collapses onto the grapheme it covers.
    /// `setup` walks the caret from the end of `abcd` back to between `b` and
    /// `c` (or onto `c` for a block) before Alt-e fires from that table.
    #[rstest]
    #[case::vi_insert(&[key(KeyCode::Left), key(KeyCode::Left)], false)]
    #[case::vi_normal(&[key(KeyCode::Esc), ch('h')], false)]
    #[case::vi_visual(&[key(KeyCode::Esc), ch('h'), ch('v')], false)]
    #[case::helix_insert(&[key(KeyCode::Left), key(KeyCode::Left)], true)]
    #[case::helix_normal(&[key(KeyCode::Esc), ch('h')], true)]
    #[case::helix_select(&[key(KeyCode::Esc), ch('h'), ch('v')], true)]
    fn switch_mode_into_emacs_keeps_the_cursor_in_place(
        #[case] setup: &[KeyEvent],
        #[case] helix: bool,
    ) {
        let mut rl = seam_engine(machine_switching_on_alt(helix, 'e', PromptEditMode::Emacs))
            .with_additional_edit_mode(Box::<crate::Emacs>::default())
            .with_validator(Box::new(crate::DefaultValidator));

        drive_until_signal(&mut rl, &[ch('a'), ch('b'), ch('c'), ch('d')]);
        drive_until_signal(&mut rl, setup);
        drive_until_signal(&mut rl, &[alt('e')]);
        assert_eq!(rl.prompt_edit_mode(), PromptEditMode::Emacs);
        assert_eq!(rl.editor.insertion_point(), 2);
        drive_until_signal(&mut rl, &[ch('X')]);
        assert_eq!(rl.editor.get_buffer(), "abXcd");
    }

    fn shift(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::SHIFT)
    }

    /// The visual table's navigation keys grow the selection they are pressed
    /// in, so the operator that follows takes all of it. Starts from `abcde`
    /// with `v` on `a`.
    #[rstest]
    #[case::right_then_d(&[key(KeyCode::Right), ch('d')], "cde")]
    #[case::end_then_d(&[key(KeyCode::End), ch('d')], "")]
    #[case::right_then_delete(&[key(KeyCode::Right), key(KeyCode::Delete)], "cde")]
    fn vi_visual_navigation_keys_feed_the_operator(
        #[case] keys: &[KeyEvent],
        #[case] left_over: &str,
    ) {
        let mut rl = seam_engine(Box::<crate::Vi>::default())
            .with_validator(Box::new(crate::DefaultValidator));

        drive_until_signal(&mut rl, &[ch('a'), ch('b'), ch('c'), ch('d'), ch('e')]);
        drive_until_signal(&mut rl, &[key(KeyCode::Esc), ch('0'), ch('v')]);
        drive_until_signal(&mut rl, keys);

        assert_eq!(rl.editor.get_buffer(), left_over);
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Vi(PromptViMode::Normal)
        );
    }

    /// Changing the case can change the length: `İ` takes two bytes, its lower
    /// case three, and `ẞ` goes from three to two. With the cursor behind the
    /// last word, that word is the one changed.
    #[rstest]
    #[case("İ", "i\u{307}")]
    #[case("ẞ", "ß")]
    fn alt_l_ends_behind_a_word_that_changed_its_length(
        #[case] word: &str,
        #[case] lowered: &str,
        #[values("", "one ")] before: &str,
    ) {
        let mut rl = seam_engine(Box::<crate::Emacs>::default());
        rl.run_edit_commands(&[EditCommand::InsertString(format!("{before}{word}"))]);

        drive_until_signal(
            &mut rl,
            &[KeyEvent::new(KeyCode::Char('l'), KeyModifiers::ALT)],
        );

        assert_eq!(rl.editor.get_buffer(), format!("{before}{lowered}"));
        assert_eq!(rl.editor.insertion_point(), before.len() + lowered.len());
    }

    /// `D` on a selection deletes its lines whole, as `X` does and as vim
    /// does for both. Starts from `one two` over `three` with the cursor on `two`.
    #[rstest]
    #[case::one_line(&[ch('v')], "three")]
    #[case::to_the_buffer_end(&[ch('v'), ch('j'), ch('$')], "")]
    #[case::on_the_last_line(&[ch('j'), ch('v'), ch('$')], "one two")]
    #[case::over_the_line_break(&[ch('v'), ch('$')], "three")]
    #[case::backward(&[ch('j'), ch('v'), ch('k')], "")]
    fn vi_visual_d_deletes_the_selected_lines(
        #[values('D', 'X')] operator: char,
        #[case] keys: &[KeyEvent],
        #[case] left_over: &str,
    ) {
        let mut rl = seam_engine(Box::<crate::Vi>::default())
            .with_validator(Box::new(crate::DefaultValidator));
        rl.run_edit_commands(&[
            EditCommand::InsertString("one two\nthree".into()),
            EditCommand::MoveToPosition {
                position: 5,
                select: false,
            },
        ]);
        drive_until_signal(&mut rl, &[key(KeyCode::Esc)]);
        drive_until_signal(&mut rl, keys);
        drive_until_signal(&mut rl, &[shift(KeyCode::Char(operator))]);

        assert_eq!(rl.editor.get_buffer(), left_over);
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Vi(PromptViMode::Normal)
        );
    }

    /// `Esc` drops a selection without moving the caret. Under a bar caret the
    /// caret is the head on either side of the anchor; reading a forward head
    /// as a block's far edge would step it back a grapheme.
    #[rstest]
    #[case::selected_leftward(&[shift(KeyCode::Left), shift(KeyCode::Left)], 2)]
    #[case::selected_rightward(
        &[key(KeyCode::Home), key(KeyCode::Right), shift(KeyCode::Right), shift(KeyCode::Right)],
        3
    )]
    fn esc_clears_a_bar_selection_without_moving_the_caret(
        #[case] select: &[KeyEvent],
        #[case] caret: usize,
    ) {
        let mut rl = seam_engine(Box::<crate::Emacs>::default())
            .with_validator(Box::new(crate::DefaultValidator));

        drive_until_signal(&mut rl, &[ch('a'), ch('b'), ch('c'), ch('d'), ch('e')]);
        drive_until_signal(&mut rl, &[key(KeyCode::Left)]);
        drive_until_signal(&mut rl, select);
        assert!(
            rl.editor.get_selection().is_some(),
            "setup: a live selection"
        );
        assert_eq!(rl.editor.insertion_point(), caret);

        drive_until_signal(&mut rl, &[key(KeyCode::Esc)]);
        assert_eq!(rl.editor.get_selection(), None);
        assert_eq!(rl.editor.insertion_point(), caret);
    }

    /// Vi normal has no notion of a selection, so one carried in from a bar
    /// caret must not survive the switch: every operator would read it as its
    /// range and the first keystroke would delete text. Both directions are
    /// covered since the head sits on a different edge in each, and either way
    /// the caret stays where the user left it.
    #[rstest]
    #[case::selected_leftward(&[shift(KeyCode::Left), shift(KeyCode::Left), shift(KeyCode::Left)], 1)]
    #[case::selected_rightward(
        &[key(KeyCode::Home), key(KeyCode::Right), shift(KeyCode::Right), shift(KeyCode::Right)],
        3
    )]
    fn switch_mode_into_vi_normal_drops_a_bar_selection(
        #[case] select: &[KeyEvent],
        #[case] caret: usize,
    ) {
        let mut rl = seam_engine(emacs_with(
            KeyModifiers::ALT,
            KeyCode::Char('n'),
            ReedlineEvent::SwitchMode(PromptEditMode::Vi(PromptViMode::Normal)),
        ))
        .with_additional_edit_mode(Box::<crate::Vi>::default())
        .with_validator(Box::new(crate::DefaultValidator));

        drive_until_signal(&mut rl, &[ch('a'), ch('b'), ch('c'), ch('d'), ch('e')]);
        drive_until_signal(&mut rl, &[key(KeyCode::Left)]);
        drive_until_signal(&mut rl, select);
        assert!(
            rl.editor.get_selection().is_some(),
            "setup: a live selection"
        );

        drive_until_signal(&mut rl, &[alt('n')]);
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Vi(PromptViMode::Normal)
        );
        assert_eq!(rl.editor.get_selection(), None);
        assert_eq!(rl.editor.insertion_point(), caret);
        // `x` takes the one grapheme under the caret, not the old selection.
        drive_until_signal(&mut rl, &[ch('x')]);
        assert_eq!(rl.editor.get_buffer().len(), 4);
    }

    /// A selection wider than one grapheme collapses onto the caret, where the
    /// machine's own `Esc` leaves it, rather than onto the selection's start.
    /// `setup` selects `abc` forward from the start of `abcd`, caret on `c`.
    #[rstest]
    #[case::vi_visual_into_vi_normal(
        false,
        &[key(KeyCode::Esc), ch('0'), ch('v'), ch('l'), ch('l')],
        PromptEditMode::Vi(PromptViMode::Normal)
    )]
    #[case::vi_visual_into_emacs(
        false,
        &[key(KeyCode::Esc), ch('0'), ch('v'), ch('l'), ch('l')],
        PromptEditMode::Emacs
    )]
    #[case::helix_select_into_emacs(
        true,
        &[key(KeyCode::Esc), ch('g'), ch('h'), ch('v'), ch('l'), ch('l')],
        PromptEditMode::Emacs
    )]
    #[case::helix_select_into_helix_insert(
        true,
        &[key(KeyCode::Esc), ch('g'), ch('h'), ch('v'), ch('l'), ch('l')],
        PromptEditMode::Helix(PromptHelixMode::Insert)
    )]
    fn switch_mode_collapses_a_wide_selection_onto_the_caret(
        #[case] helix: bool,
        #[case] setup: &[KeyEvent],
        #[case] target: PromptEditMode,
    ) {
        let mut rl = seam_engine(machine_switching_on_alt(helix, 't', target.clone()))
            .with_additional_edit_mode(Box::<crate::Emacs>::default())
            .with_validator(Box::new(crate::DefaultValidator));

        drive_until_signal(&mut rl, &[ch('a'), ch('b'), ch('c'), ch('d')]);
        drive_until_signal(&mut rl, setup);
        assert_eq!(rl.editor.insertion_point(), 2, "setup: caret on `c`");

        drive_until_signal(&mut rl, &[alt('t')]);
        assert_eq!(rl.prompt_edit_mode(), target);
        assert_eq!(rl.editor.get_selection(), None);
        assert_eq!(rl.editor.insertion_point(), 2);
    }

    /// A target naming the state the active machine is already in is not a
    /// move: the engine declines it before any machine is asked, so nothing is
    /// repaired and a live selection survives.
    #[test]
    fn switch_mode_into_the_active_state_is_inapplicable() {
        let mut rl = seam_engine(Box::<crate::Emacs>::default())
            .with_additional_edit_mode(Box::<crate::Vi>::default());
        drive_until_signal(&mut rl, &[ch('a'), ch('b'), ch('c'), ch('d'), ch('e')]);
        drive_until_signal(&mut rl, &[shift(KeyCode::Left), shift(KeyCode::Left)]);
        assert_eq!(
            rl.editor.get_selection(),
            Some((3, 5)),
            "setup: a live selection"
        );

        assert!(matches!(
            status_of(&mut rl, ReedlineEvent::SwitchMode(PromptEditMode::Emacs)),
            EventStatus::Inapplicable
        ));
        assert_eq!(rl.prompt_edit_mode(), PromptEditMode::Emacs);
        assert_eq!(
            rl.editor.get_selection(),
            Some((3, 5)),
            "and nothing was repaired"
        );

        // The same rule inside a machine with several states: only a move
        // between them is handled.
        let mut vi = seam_engine(Box::<crate::Vi>::default());
        drive_until_signal(&mut vi, &[ch('a'), key(KeyCode::Esc)]);
        assert!(matches!(
            status_of(
                &mut vi,
                ReedlineEvent::SwitchMode(PromptEditMode::Vi(PromptViMode::Normal))
            ),
            EventStatus::Inapplicable
        ));
        assert!(matches!(
            status_of(
                &mut vi,
                ReedlineEvent::SwitchMode(PromptEditMode::Vi(PromptViMode::Insert))
            ),
            EventStatus::Handled
        ));
    }

    /// The honest answer is what makes a toggle: with both targets in one
    /// `UntilFound`, the one already active falls through to the other.
    #[test]
    fn until_found_toggles_between_two_switch_targets() {
        let toggle = ReedlineEvent::UntilFound(vec![
            ReedlineEvent::SwitchMode(PromptEditMode::Vi(PromptViMode::Normal)),
            ReedlineEvent::SwitchMode(PromptEditMode::Emacs),
        ]);
        let mut vi_normal = crate::default_vi_normal_keybindings();
        vi_normal.add_binding(KeyModifiers::ALT, KeyCode::Char('t'), toggle.clone());
        let mut rl = seam_engine(emacs_with(KeyModifiers::ALT, KeyCode::Char('t'), toggle))
            .with_additional_edit_mode(Box::new(crate::Vi::new(
                crate::default_vi_insert_keybindings(),
                vi_normal,
                crate::default_vi_visual_keybindings(),
            )));

        drive_until_signal(&mut rl, &[alt('t')]);
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Vi(PromptViMode::Normal)
        );
        drive_until_signal(&mut rl, &[alt('t')]);
        assert_eq!(rl.prompt_edit_mode(), PromptEditMode::Emacs);
        drive_until_signal(&mut rl, &[alt('t')]);
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Vi(PromptViMode::Normal)
        );
    }

    /// A bar selection carried into a block mode keeps the text it covers.
    /// Emacs holds `bc` of `abcde` as the span `(1, 3)` with the caret after
    /// `c`; a block mode reads the same span as `v` on `b` then `l`, caret on
    /// `c`, so the operator that follows takes exactly what was shown. A
    /// backward span already has its caret on a grapheme and moves nothing.
    #[rstest]
    #[case::forward_into_vi_visual(
        &[key(KeyCode::Home), key(KeyCode::Right), shift(KeyCode::Right), shift(KeyCode::Right)],
        PromptEditMode::Vi(PromptViMode::Visual),
        (1, 3),
        2,
        "ade"
    )]
    #[case::forward_into_helix_select(
        &[key(KeyCode::Home), key(KeyCode::Right), shift(KeyCode::Right), shift(KeyCode::Right)],
        PromptEditMode::Helix(PromptHelixMode::Select),
        (1, 3),
        2,
        "ade"
    )]
    #[case::forward_into_helix_normal(
        &[key(KeyCode::Home), key(KeyCode::Right), shift(KeyCode::Right), shift(KeyCode::Right)],
        PromptEditMode::Helix(PromptHelixMode::Normal),
        (1, 3),
        2,
        "ade"
    )]
    #[case::backward_into_vi_visual(
        &[shift(KeyCode::Left), shift(KeyCode::Left)],
        PromptEditMode::Vi(PromptViMode::Visual),
        (3, 5),
        3,
        "abc"
    )]
    #[case::backward_into_helix_select(
        &[shift(KeyCode::Left), shift(KeyCode::Left)],
        PromptEditMode::Helix(PromptHelixMode::Select),
        (3, 5),
        3,
        "abc"
    )]
    #[case::backward_into_helix_normal(
        &[shift(KeyCode::Left), shift(KeyCode::Left)],
        PromptEditMode::Helix(PromptHelixMode::Normal),
        (3, 5),
        3,
        "abc"
    )]
    fn switch_mode_into_a_block_mode_keeps_the_selected_text(
        #[case] select: &[KeyEvent],
        #[case] target: PromptEditMode,
        #[case] selection: (usize, usize),
        #[case] caret: usize,
        #[case] after_d: &str,
    ) {
        let mut rl = seam_engine(emacs_with(
            KeyModifiers::ALT,
            KeyCode::Char('b'),
            ReedlineEvent::SwitchMode(target.clone()),
        ))
        .with_additional_edit_mode(Box::<crate::Vi>::default())
        .with_additional_edit_mode(Box::<crate::Helix>::default())
        .with_validator(Box::new(crate::DefaultValidator));

        drive_until_signal(&mut rl, &[ch('a'), ch('b'), ch('c'), ch('d'), ch('e')]);
        drive_until_signal(&mut rl, select);
        assert_eq!(rl.editor.get_selection(), Some(selection), "setup");

        drive_until_signal(&mut rl, &[alt('b')]);
        assert_eq!(rl.prompt_edit_mode(), target);
        assert_eq!(rl.editor.get_selection(), Some(selection));
        assert_eq!(rl.editor.insertion_point(), caret);
        drive_until_signal(&mut rl, &[ch('d')]);
        assert_eq!(rl.editor.get_buffer(), after_d);
    }

    /// The demo's bindings, driven as the keys a terminal sends: a function
    /// key into the active machine changes nothing, one into helix normal
    /// carries the selection over.
    #[test]
    fn function_key_switches_through_the_emacs_parser_keep_an_emacs_selection() {
        let mut emacs = crate::default_emacs_keybindings();
        emacs.add_binding(
            KeyModifiers::NONE,
            KeyCode::F(5),
            ReedlineEvent::SwitchMode(PromptEditMode::Emacs),
        );
        emacs.add_binding(
            KeyModifiers::NONE,
            KeyCode::F(7),
            ReedlineEvent::SwitchMode(PromptEditMode::Helix(PromptHelixMode::Normal)),
        );
        let mut rl = seam_engine(Box::new(crate::Emacs::new(emacs)))
            .with_additional_edit_mode(Box::<crate::Vi>::default())
            .with_additional_edit_mode(Box::<crate::Helix>::default())
            .with_validator(Box::new(crate::DefaultValidator));

        drive_until_signal(&mut rl, &[ch('a'), ch('b'), ch('c'), ch('d'), ch('e')]);
        drive_until_signal(&mut rl, &[shift(KeyCode::Left), shift(KeyCode::Left)]);
        assert_eq!(rl.editor.get_selection(), Some((3, 5)), "setup");

        drive_until_signal(&mut rl, &[key(KeyCode::F(5))]);
        assert_eq!(rl.prompt_edit_mode(), PromptEditMode::Emacs);
        assert_eq!(rl.editor.get_selection(), Some((3, 5)), "F5 in emacs");

        drive_until_signal(&mut rl, &[key(KeyCode::F(7))]);
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Helix(PromptHelixMode::Normal)
        );
        assert_eq!(rl.editor.get_selection(), Some((3, 5)), "F7 into helix");
    }

    /// A switch while the history menu is open neither moves the cursor nor
    /// touches the buffer the menu is querying with.
    #[test]
    fn switch_mode_under_an_open_history_menu_keeps_the_cursor() {
        let mut normal = crate::default_helix_normal_keybindings();
        normal.add_binding(
            KeyModifiers::ALT,
            KeyCode::Char('e'),
            ReedlineEvent::SwitchMode(PromptEditMode::Emacs),
        );
        let mut rl = seam_engine(Box::new(
            crate::Helix::default().with_normal_keybindings(normal),
        ))
        .with_additional_edit_mode(Box::<crate::Emacs>::default())
        .with_menu(ReedlineMenu::HistoryMenu(Box::new(
            crate::ListMenu::default().with_name("history_menu"),
        )));
        rl.history
            .save(HistoryItem::from_command_line("abcd x"))
            .expect("history ok");
        let prompt = DefaultPrompt::default();

        // Caret on `c`, then open the menu over that buffer.
        drive_until_signal(
            &mut rl,
            &[
                ch('a'),
                ch('b'),
                ch('c'),
                ch('d'),
                key(KeyCode::Esc),
                ch('h'),
            ],
        );
        rl.handle_event(&prompt, ReedlineEvent::Menu("history_menu".into()))
            .expect("menu opens");
        assert!(menu_is_active(&rl), "setup: history menu is open");

        drive_until_signal(&mut rl, &[alt('e')]);
        assert_eq!(rl.prompt_edit_mode(), PromptEditMode::Emacs);
        assert_eq!(rl.editor.get_buffer(), "abcd");
        assert_eq!(rl.editor.insertion_point(), 2);
        assert!(menu_is_active(&rl), "the menu outlives the switch");
    }

    /// No registered machine accepts the target: nothing changes, and the
    /// `Inapplicable` lets `UntilFound` fall through to the next candidate.
    #[test]
    fn switch_mode_to_an_unregistered_machine_falls_through() {
        let mut rl = seam_engine(emacs_with(
            KeyModifiers::CONTROL,
            KeyCode::Char('h'),
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::SwitchMode(PromptEditMode::Helix(PromptHelixMode::Normal)),
                ReedlineEvent::Edit(vec![EditCommand::InsertString("!".into())]),
            ]),
        ));

        drive_until_signal(&mut rl, &[ctrl('h')]);
        assert_eq!(rl.prompt_edit_mode(), PromptEditMode::Emacs);
        assert_eq!(rl.editor.get_buffer(), "!");
    }

    /// `clear_edit_modes` drops the standbys and leaves the active machine, so
    /// a host that rebuilds its set every prompt does not accumulate one.
    #[test]
    fn clear_edit_modes_drops_the_standbys_and_keeps_the_active_machine() {
        let mut rl = seam_engine(emacs_with(
            KeyModifiers::CONTROL,
            KeyCode::Char('h'),
            ReedlineEvent::SwitchMode(PromptEditMode::Helix(PromptHelixMode::Normal)),
        ))
        .with_additional_edit_mode(Box::<crate::Helix>::default())
        .clear_edit_modes();

        assert!(rl.standby_edit_modes.is_empty());
        drive_until_signal(&mut rl, &[ctrl('h')]);
        assert_eq!(rl.prompt_edit_mode(), PromptEditMode::Emacs);
    }

    /// A host-defined machine is reached through the name it reports, so two
    /// custom machines are told apart by `PromptEditMode::Custom`.
    #[test]
    fn switch_mode_reaches_a_custom_machine_by_name() {
        struct Named(&'static str);
        impl EditMode for Named {
            fn parse_event(&mut self, _e: ReedlineRawEvent) -> ReedlineEvent {
                ReedlineEvent::None
            }
            fn edit_mode(&self) -> PromptEditMode {
                PromptEditMode::Custom(self.0.into())
            }
            fn handle_mode_specific_event(&mut self, event: ReedlineEvent) -> EventStatus {
                match event {
                    ReedlineEvent::SwitchMode(PromptEditMode::Custom(name)) if name == self.0 => {
                        EventStatus::Handled
                    }
                    _ => EventStatus::Inapplicable,
                }
            }
        }
        let prompt = DefaultPrompt::default();
        let mut rl = Reedline::create()
            .with_edit_mode(Box::new(Named("fish")))
            .with_additional_edit_mode(Box::new(Named("shark")));

        let status = rl
            .handle_event(
                &prompt,
                ReedlineEvent::SwitchMode(PromptEditMode::Custom("shark".into())),
            )
            .expect("switching does not touch the terminal");
        assert!(matches!(status, EventStatus::Handled));
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Custom("shark".into())
        );

        let status = rl
            .handle_event(
                &prompt,
                ReedlineEvent::SwitchMode(PromptEditMode::Custom("eel".into())),
            )
            .expect("switching does not touch the terminal");
        assert!(matches!(status, EventStatus::Inapplicable));
        assert_eq!(
            rl.prompt_edit_mode(),
            PromptEditMode::Custom("shark".into())
        );
    }

    /// The submitted path cannot assert on the buffer (`submit_buffer` clears
    /// it), so pin it through the returned signal instead.
    #[test]
    fn helix_normal_submit_returns_the_whole_buffer() {
        let mut rl = Reedline::create().with_edit_mode(Box::<crate::Helix>::default());
        rl.painter.force_prompt_anchored_for_test(0);
        let signal = drive_until_signal(
            &mut rl,
            &[
                ch('a'),
                ch('b'),
                ch('c'),
                key(KeyCode::Esc),
                key(KeyCode::Enter),
            ],
        );
        match signal {
            Some(Signal::Success(buffer)) => assert_eq!(buffer, "abc"),
            other => panic!("expected a submitted buffer, got {other:?}"),
        }
    }

    // --- `j` / `k` ---
    //
    // These lower to `ReedlineEvent::Up`/`Down` rather than a `MotionTarget`,
    // since which of line movement and history traversal applies is decided
    // against the whole buffer, above where a motion resolves.

    /// Two lines, built through the incomplete branch since a bare Enter would
    /// submit. Leaves the caret on the second line, in insert mode.
    fn two_line_helix_engine() -> Reedline {
        let mut rl = helix_engine_with_validator();
        drive_until_signal(
            &mut rl,
            &[
                ch('"'),
                ch('a'),
                ch('b'),
                ch('c'),
                key(KeyCode::Esc),
                key(KeyCode::Enter),
                ch('d'),
                ch('e'),
                ch('f'),
            ],
        );
        // `"abc` is 0..4, the terminator 4, `def` 5..8. Both lines are wide
        // enough for a column-preserving move to differ from a line-start one.
        assert_eq!(rl.editor.get_buffer(), "\"abc\ndef", "setup");
        rl
    }

    #[test]
    fn helix_normal_k_moves_a_line_before_it_reaches_history() {
        let mut rl = two_line_helix_engine();
        drive_until_signal(&mut rl, &[key(KeyCode::Esc), ch('k')]);
        assert!(
            rl.editor.insertion_point() < 4,
            "expected the caret on the first line, got {}",
            rl.editor.insertion_point()
        );
        assert_eq!(
            rl.editor.get_buffer(),
            "\"abc\ndef",
            "history must not load yet"
        );
    }

    #[test]
    fn helix_normal_k_recalls_history_at_the_first_line() {
        let mut rl = seam_engine(Box::<crate::Helix>::default());
        let signal = drive_until_signal(
            &mut rl,
            &[
                ch('o'),
                ch('n'),
                ch('e'),
                key(KeyCode::Esc),
                key(KeyCode::Enter),
            ],
        );
        assert!(
            matches!(signal, Some(Signal::Success(ref b)) if b == "one"),
            "setup: expected a submit, got {signal:?}"
        );
        // The buffer is empty now, so there is no line above to move to.
        drive_until_signal(&mut rl, &[key(KeyCode::Esc), ch('k')]);
        assert_eq!(rl.editor.get_buffer(), "one");
    }

    #[test]
    fn helix_select_extends_with_arrow_keys() {
        // The original report: `v` then arrows moved the caret but dropped the
        // anchor, since the arrows resolved through the mode-blind normal
        // table to `MoveRight { select: false }`.
        let mut rl = helix_engine_with_validator();
        drive_until_signal(
            &mut rl,
            &[
                ch('"'),
                ch('a'),
                ch('b'),
                ch('c'),
                key(KeyCode::Esc),
                ch('g'),
                ch('h'),
                ch('v'),
            ],
        );
        drive_until_signal(&mut rl, &[key(KeyCode::Right), key(KeyCode::Right)]);
        assert_eq!(
            rl.editor.get_selection(),
            Some((0, 3)),
            "arrows must extend like `l` does"
        );
    }

    #[test]
    fn helix_select_j_extends_to_the_column_normal_mode_would_land_on() {
        let mut rl = two_line_helix_engine();
        // `k` from the `f` (column 2) lands on the `b`, also column 2.
        drive_until_signal(&mut rl, &[key(KeyCode::Esc), ch('k')]);
        assert_eq!(rl.editor.insertion_point(), 2, "setup: expected the `b`");

        drive_until_signal(&mut rl, &[ch('v'), ch('j')]);
        assert_eq!(
            rl.editor.get_buffer(),
            "\"abc\ndef",
            "select mode must not traverse history"
        );
        let (start, end) = rl.editor.get_selection().expect("expected a selection");
        // Down from column 2 is the `f` at 7, not the line start at 5: the
        // extension has to stop where a normal-mode `j` would land.
        assert_eq!(
            (start, end),
            (2, 8),
            "expected the selection to reach the `f`, not the line start"
        );
    }

    #[test]
    fn helix_tilde_switches_case_and_keeps_the_selection() {
        let mut rl = seam_engine(Box::<crate::Helix>::default());
        drive_until_signal(&mut rl, &[ch('a'), ch('b'), key(KeyCode::Esc), ch('%')]);
        assert_eq!(rl.editor.get_selection(), Some((0, 2)), "setup");

        drive_until_signal(&mut rl, &[ch('~')]);
        assert_eq!(rl.editor.get_buffer(), "AB");
        // Still selected, so a second `~` acts on the same span.
        assert_eq!(rl.editor.get_selection(), Some((0, 2)));
        drive_until_signal(&mut rl, &[ch('~')]);
        assert_eq!(rl.editor.get_buffer(), "ab");
    }

    #[test]
    fn helix_backtick_lowercases_and_alt_backtick_uppercases() {
        let alt_backtick = KeyEvent::new(KeyCode::Char('`'), KeyModifiers::ALT);

        let mut rl = seam_engine(Box::<crate::Helix>::default());
        drive_until_signal(&mut rl, &[ch('A'), ch('b'), key(KeyCode::Esc), ch('%')]);
        assert_eq!(rl.editor.get_selection(), Some((0, 2)), "setup");

        drive_until_signal(&mut rl, &[ch('`')]);
        assert_eq!(rl.editor.get_buffer(), "ab");
        drive_until_signal(&mut rl, &[alt_backtick]);
        assert_eq!(rl.editor.get_buffer(), "AB");
        // Both keep the span, so they can be applied in sequence.
        assert_eq!(rl.editor.get_selection(), Some((0, 2)));
    }

    // --- `%`, `A`, `I` ---

    #[test]
    fn helix_percent_selects_the_whole_buffer() {
        let mut rl = seam_engine(Box::<crate::Helix>::default());
        drive_until_signal(
            &mut rl,
            &[ch('a'), ch('b'), ch('c'), key(KeyCode::Esc), ch('%')],
        );
        assert_eq!(rl.editor.get_selection(), Some((0, 3)));
    }

    /// `#1190`: `%` and `x` both leave a forward selection wider than one
    /// grapheme, and a backward extend from one used to move the caret two
    /// cells per press.
    #[rstest]
    #[case::select_all_h(ch('%'), ch('h'))]
    #[case::select_all_left(ch('%'), key(KeyCode::Left))]
    #[case::select_line_h(ch('x'), ch('h'))]
    #[case::select_line_left(ch('x'), key(KeyCode::Left))]
    fn helix_select_left_walks_one_cell_after_a_wide_selection(
        #[case] select: KeyEvent,
        #[case] left: KeyEvent,
    ) {
        let mut rl = seam_engine(Box::<crate::Helix>::default());
        drive_until_signal(
            &mut rl,
            &[
                ch('a'),
                ch('b'),
                ch('c'),
                ch('d'),
                key(KeyCode::Esc),
                select,
                ch('v'),
            ],
        );
        assert_eq!(rl.editor.get_selection(), Some((0, 4)));
        assert_eq!(
            rl.editor.insertion_point(),
            3,
            "caret rests on the final `d`"
        );
        for expected in [2, 1, 0] {
            drive_until_signal(&mut rl, &[left]);
            assert_eq!(
                rl.editor.insertion_point(),
                expected,
                "one cell per press, not two"
            );
        }
    }

    /// Appending has to land *past* the last grapheme: the block cursor rests on
    /// it, while insert mode sits between graphemes.
    #[test]
    fn helix_capital_a_appends_past_the_last_grapheme() {
        use crate::PromptHelixMode;

        let mut rl = seam_engine(Box::<crate::Helix>::default());
        drive_until_signal(
            &mut rl,
            &[ch(' '), ch('h'), ch('i'), key(KeyCode::Esc), ch('A')],
        );
        assert_eq!(rl.editor.insertion_point(), 3);
        assert!(matches!(
            rl.prompt_edit_mode(),
            PromptEditMode::Helix(PromptHelixMode::Insert)
        ));
        // Typing lands at the end rather than one grapheme short.
        drive_until_signal(&mut rl, &[ch('!')]);
        assert_eq!(rl.editor.get_buffer(), " hi!");
    }

    /// The leading space is what separates this from a plain line start.
    #[test]
    fn helix_capital_i_inserts_at_the_first_non_blank() {
        let mut rl = seam_engine(Box::<crate::Helix>::default());
        drive_until_signal(
            &mut rl,
            &[ch(' '), ch('h'), ch('i'), key(KeyCode::Esc), ch('I')],
        );
        assert_eq!(rl.editor.insertion_point(), 1);
        drive_until_signal(&mut rl, &[ch('!')]);
        assert_eq!(rl.editor.get_buffer(), " !hi");
    }

    #[test]
    fn with_edit_mode_builder_accepts_custom_helix_mode() {
        use crate::PromptHelixMode;

        let reedline = Reedline::create().with_edit_mode(Box::new(crate::Helix::default()));

        assert!(matches!(
            reedline.prompt_edit_mode(),
            PromptEditMode::Helix(PromptHelixMode::Insert)
        ));
    }

    #[test]
    fn break_signal_builder_pattern() {
        let signal = Arc::new(AtomicBool::new(false));
        let _reedline = Reedline::create()
            .with_quick_completions(true)
            .with_break_signal(signal)
            .with_partial_completions(true);
    }

    #[test]
    fn break_signal_is_send() {
        fn f<S: Send>(_: S) {}
        let signal = Arc::new(AtomicBool::new(false));
        f(Reedline::create().with_break_signal(signal));
    }

    #[test]
    fn take_repaint_request_is_false_without_a_handle() {
        let reedline = Reedline::create();
        assert!(!reedline.take_repaint_request());
        assert!(!reedline.take_repaint_request());
    }

    #[test]
    fn take_repaint_request_consumes_the_request() {
        let mut reedline = Reedline::create();
        let signal = reedline.repaint_signal();

        signal.request_repaint();
        assert!(reedline.take_repaint_request());
        // Consumed: no repaint left pending
        assert!(!reedline.take_repaint_request());

        // A new request is honored again
        signal.request_repaint();
        assert!(reedline.take_repaint_request());
        assert!(!reedline.take_repaint_request());
    }

    #[test]
    fn repaint_signal_switches_input_loop_to_polling() {
        let mut reedline = Reedline::create();
        assert!(
            !reedline.input_needs_polling(),
            "without external triggers the loop should block on input"
        );

        let _signal = reedline.repaint_signal();
        assert!(
            reedline.input_needs_polling(),
            "a repaint handle must switch the loop to polling so requests are noticed"
        );
    }

    /// An external printer whose `needs_polling` answer the test sets.
    struct SwitchablePrinter(Arc<AtomicBool>);

    impl ExternalOutput for SwitchablePrinter {
        fn drain(&mut self) -> io::Result<Vec<String>> {
            Ok(Vec::new())
        }

        fn needs_polling(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn external_printer_polls_only_while_it_expects_text() {
        let expects_text = Arc::new(AtomicBool::new(false));
        let reedline =
            Reedline::create().with_external_printer(SwitchablePrinter(Arc::clone(&expects_text)));
        assert!(
            !reedline.input_needs_polling(),
            "a printer that expects no text must let the loop block on input"
        );

        expects_text.store(true, Ordering::Relaxed);
        assert!(
            reedline.input_needs_polling(),
            "a printer that expects text must switch the loop to polling"
        );
    }

    #[test]
    fn channel_printer_keeps_polling() {
        let reedline =
            Reedline::create().with_external_printer(crate::ExternalPrinter::<String>::default());
        assert!(
            reedline.input_needs_polling(),
            "a printer without its own answer must keep the loop polling"
        );
    }

    #[test]
    fn request_survives_the_last_handle_being_dropped() {
        // The input loop reads the handle count, then takes the request, then
        // blocks if the count was 1. This checks the state that order relies
        // on: once the last handle has requested a repaint and dropped, the
        // loop chooses to block and the request is still there to take. It
        // does not drive the loop or exercise the race itself.
        let mut reedline = Reedline::create();
        let signal = reedline.repaint_signal();

        std::thread::spawn(move || signal.request_repaint())
            .join()
            .expect("worker thread panicked");

        assert!(!reedline.input_needs_polling());
        assert!(reedline.take_repaint_request());
        assert!(!reedline.take_repaint_request());
    }

    #[test]
    fn repaint_request_during_active_read_survives_while_stale_ones_are_dropped() {
        // Emulates the loop's consumption pattern: read_line_helper drains any
        // stale pre-read_line request before painting the initial prompt, so
        // only requests raised afterwards trigger an extra repaint.
        let mut reedline = Reedline::create();
        let signal = reedline.repaint_signal();

        // Raised while no read_line is active -> dropped by the initial drain
        signal.request_repaint();
        reedline.take_repaint_request();
        assert!(!reedline.take_repaint_request());

        // Raised "mid-edit" -> observed by the next loop iteration
        signal.request_repaint();
        assert!(reedline.take_repaint_request());
    }

    #[test]
    fn repaint_signal_handles_share_one_flag() {
        // Every handle returned by `repaint_signal()` (and its clones) must
        // observe the same underlying flag, so a request from any of them is
        // seen exactly once by the loop.
        let mut reedline = Reedline::create();
        let a = reedline.repaint_signal();
        let b = reedline.repaint_signal();
        let c = a.clone();

        b.request_repaint();
        assert!(reedline.take_repaint_request());
        assert!(!reedline.take_repaint_request());

        // A request made through the clone is also observed.
        c.request_repaint();
        assert!(reedline.take_repaint_request());
    }

    #[test]
    fn repaint_signal_survives_behind_an_arc() {
        // This is what a shell would be using...
        // handed to a worker that knows nothing about `Reedline`.
        use std::sync::Arc;
        let mut reedline = Reedline::create();
        let shared: Arc<RepaintSignal> = Arc::new(reedline.repaint_signal());

        let worker = shared.clone();
        std::thread::spawn(move || worker.request_repaint())
            .join()
            .expect("worker thread panicked");

        assert!(reedline.take_repaint_request());
    }

    #[test]
    fn repaint_request_collapses_rapid_fire() {
        // Many requests arriving between two loop iterations must collapse into
        // a single repaint, not N. `take` is a swap(false), so only one take
        // should observe the request regardless of how many were raised.
        let mut reedline = Reedline::create();
        let signal = reedline.repaint_signal();

        for _ in 0..1_000 {
            signal.request_repaint();
        }
        assert!(reedline.take_repaint_request());
        assert!(!reedline.take_repaint_request());
    }

    #[test]
    fn repaint_signal_is_independent_of_break_signal() {
        // The two out-of-band triggers must not interfere: arming a repaint
        // request must not be mistaken for a break, and vice versa.
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let mut reedline = Reedline::create().with_break_signal(Arc::new(AtomicBool::new(false)));
        let repaint = reedline.repaint_signal();

        repaint.request_repaint();
        assert!(reedline.take_repaint_request());
        assert!(
            !reedline
                .break_signal
                .as_ref()
                .unwrap()
                .load(std::sync::atomic::Ordering::Relaxed),
            "repaint must not toggle the break flag"
        );

        reedline
            .break_signal
            .as_ref()
            .unwrap()
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(
            reedline
                .break_signal
                .as_ref()
                .unwrap()
                .swap(false, std::sync::atomic::Ordering::Relaxed),
            "break flag must be independently observable"
        );
        assert!(
            !reedline.take_repaint_request(),
            "break must not leave a repaint pending"
        );
    }
    #[test]
    fn signal_external_break_pattern_match() {
        let buffer_content = "some partial input".to_string();
        let signal = Signal::ExternalBreak(buffer_content.clone());
        match signal {
            Signal::ExternalBreak(buf) => assert_eq!(buf, buffer_content),
            _ => panic!("Expected Signal::ExternalBreak"),
        }
    }

    fn reedline_with_abbrevs_and_string_lit_override(abbrevs: &[(&str, &str)]) -> Reedline {
        let map = abbrevs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Reedline::create()
            .with_highlighter(Box::new(ExampleHighlighter::default()))
            .with_abbreviations(map)
    }

    fn reedline_with_abbrevs_and_default_string_lit_check(abbrevs: &[(&str, &str)]) -> Reedline {
        let map = abbrevs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Reedline::create()
            .with_highlighter(Box::new(SimpleMatchHighlighter::default()))
            .with_abbreviations(map)
    }

    fn set_buffer_at_end(reedline: &mut Reedline, text: &str) {
        reedline.run_edit_commands(&[
            EditCommand::Clear,
            EditCommand::InsertString(text.to_string()),
        ]);
    }

    #[test]
    fn abbreviation_expands_on_submit() {
        let mut reedline =
            reedline_with_abbrevs_and_default_string_lit_check(&[("gc", "git commit")]);
        set_buffer_at_end(&mut reedline, "gc");
        let event = reedline.try_expand_abbreviation_at_cursor(true);
        assert!(event.is_some(), "expected expansion on submit");
        reedline.run_edit_commands(&match event.unwrap() {
            ReedlineEvent::Edit(cmds) => cmds,
            _ => panic!("expected Edit event"),
        });
        assert_eq!(reedline.current_buffer_contents(), "git commit");
    }

    #[test]
    fn abbreviation_expands_on_space_without_double_space() {
        let mut reedline =
            reedline_with_abbrevs_and_default_string_lit_check(&[("gc", "git commit")]);
        // When expansion is triggered by <space>, the triggering space has
        // already been inserted into the buffer before the expansion runs.
        set_buffer_at_end(&mut reedline, "gc ");
        let event = reedline.try_expand_abbreviation_at_cursor(false);
        assert!(event.is_some(), "expected expansion on space");
        reedline.run_edit_commands(&match event.unwrap() {
            ReedlineEvent::Edit(cmds) => cmds,
            _ => panic!("expected Edit event"),
        });
        // Exactly one trailing space: the triggering space must be replaced,
        // not left in place alongside the inserted suffix space.
        assert_eq!(reedline.current_buffer_contents(), "git commit ");
    }

    #[test]
    fn abbreviation_no_match_returns_none() {
        let mut reedline =
            reedline_with_abbrevs_and_default_string_lit_check(&[("gc", "git commit")]);
        set_buffer_at_end(&mut reedline, "gx");
        assert!(reedline.try_expand_abbreviation_at_cursor(true).is_none());
    }

    #[test]
    fn abbreviation_empty_buffer_returns_none() {
        let mut reedline =
            reedline_with_abbrevs_and_default_string_lit_check(&[("gc", "git commit")]);
        assert!(reedline.try_expand_abbreviation_at_cursor(true).is_none());
    }

    #[test]
    fn abbreviation_expands_last_word_only() {
        let mut reedline =
            reedline_with_abbrevs_and_default_string_lit_check(&[("gc", "git commit")]);
        set_buffer_at_end(&mut reedline, "sudo gc");
        let event = reedline.try_expand_abbreviation_at_cursor(true);
        assert!(event.is_some());
        reedline.run_edit_commands(&match event.unwrap() {
            ReedlineEvent::Edit(cmds) => cmds,
            _ => panic!("expected Edit event"),
        });
        assert_eq!(reedline.current_buffer_contents(), "sudo git commit");
    }

    #[rstest]
    #[case("\"hello gc", false)]
    #[case("'hello gc", false)]
    #[case("\"hello\" gc", true)]
    #[case("'Сегодня хороший gc", false)]
    #[case("'Сегодня' gc", true)]
    #[case("'今日はいい日だ gc", false)]
    #[case("'🔥🎉 gc", false)]
    #[case("'a\\' gc", true)]
    fn abbreviation_string_detection_with_override(
        #[case] buffer: &str,
        #[case] should_expand: bool,
    ) {
        let mut reedline = reedline_with_abbrevs_and_string_lit_override(&[("gc", "git commit")]);
        set_buffer_at_end(&mut reedline, buffer);
        assert_eq!(
            reedline.try_expand_abbreviation_at_cursor(true).is_some(),
            should_expand
        );
    }

    #[rstest]
    #[case("\"hello gc")]
    #[case("'hello gc")]
    #[case("\"hello\" gc")]
    #[case("'Сегодня хороший gc")]
    #[case("'Сегодня' gc")]
    #[case("'今日はいい日だ gc")]
    #[case("'🔥🎉 gc")]
    fn abbreviation_string_detection_default(#[case] buffer: &str) {
        let mut reedline =
            reedline_with_abbrevs_and_default_string_lit_check(&[("gc", "git commit")]);
        set_buffer_at_end(&mut reedline, buffer);
        assert!(
            reedline.try_expand_abbreviation_at_cursor(true).is_some(),
            "must expand when highlighter does not override should_expand_abbr"
        );
    }

    #[test]
    fn abbreviation_non_ascii_key_and_expansion() {
        let mut reedline =
            reedline_with_abbrevs_and_default_string_lit_check(&[("café", "coffee shop")]);
        set_buffer_at_end(&mut reedline, "café");
        let event = reedline.try_expand_abbreviation_at_cursor(true);
        assert!(event.is_some(), "expected expansion for non-ASCII key");
        reedline.run_edit_commands(&match event.unwrap() {
            ReedlineEvent::Edit(cmds) => cmds,
            _ => panic!("expected Edit event"),
        });
        assert_eq!(reedline.current_buffer_contents(), "coffee shop");
    }

    #[test]
    fn try_expand_abbreviation_survives_multibyte_char_before_cursor() {
        // Regression: `word_end` was a raw byte subtraction of `offset` from the
        // byte cursor position. With a multi-byte char (e.g. pasted CJK) right
        // before the cursor, `word_end` could land inside that char, so slicing
        // the buffer panicked with "byte index N is not a char boundary".
        let mut reedline =
            reedline_with_abbrevs_and_default_string_lit_check(&[("gc", "git commit")]);
        set_buffer_at_end(&mut reedline, "中");
        // Place the cursor at byte offset 1, inside the 3-byte '中'. Pre-patch,
        // `&buffer[..1]` would panic here.
        let mut line_buffer = LineBuffer::new();
        line_buffer.set_buffer("中".to_string());
        line_buffer.set_insertion_point(1);
        reedline
            .editor
            .set_line_buffer(line_buffer, UndoBehavior::CreateUndoPoint);
        // Must return without panicking (no match, so `None` is expected).
        assert!(reedline.try_expand_abbreviation_at_cursor(true).is_none());
    }

    #[test]
    fn abbreviation_leading_spaces_returns_none() {
        let mut reedline =
            reedline_with_abbrevs_and_default_string_lit_check(&[("gc", "git commit")]);
        set_buffer_at_end(&mut reedline, "   ");
        assert!(reedline.try_expand_abbreviation_at_cursor(true).is_none());
    }

    #[test]
    fn abbreviation_mid_word_cursor_on_submit_returns_none() {
        let mut reedline =
            reedline_with_abbrevs_and_default_string_lit_check(&[("gc", "git commit")]);
        set_buffer_at_end(&mut reedline, "gcsomething");
        reedline.run_edit_commands(&[EditCommand::MoveToPosition {
            position: 2,
            select: false,
        }]);
        assert!(
            reedline.try_expand_abbreviation_at_cursor(true).is_none(),
            "must not expand the prefix of a word when the cursor is mid-word"
        );
    }

    #[test]
    fn abbreviation_expands_before_trailing_text_on_submit() {
        let mut reedline =
            reedline_with_abbrevs_and_default_string_lit_check(&[("gc", "git commit")]);
        set_buffer_at_end(&mut reedline, "gc rest");
        reedline.run_edit_commands(&[EditCommand::MoveToPosition {
            position: 2,
            select: false,
        }]);
        let event = reedline.try_expand_abbreviation_at_cursor(true);
        assert!(
            event.is_some(),
            "expected expansion at a real word boundary"
        );
        reedline.run_edit_commands(&match event.unwrap() {
            ReedlineEvent::Edit(cmds) => cmds,
            _ => panic!("expected Edit event"),
        });
        assert_eq!(reedline.current_buffer_contents(), "git commit rest");
    }

    // Feed one key as its own batch, mirroring real interactive input where each
    // keypress drives a separate `process_input_batch`.
    fn step_key(rl: &mut Reedline, k: KeyEvent) -> ControlFlow<Signal> {
        rl.process_input_batch(&DefaultPrompt::default(), vec![Event::Key(k)])
            .expect("batch ok")
    }

    #[test]
    fn abbreviation_expands_on_enter_in_vi_normal() {
        // Regression: a vi-normal block caret rests *on* the last grapheme, so
        // before the caret-release on Enter the submit-time scan saw `g` instead
        // of `gc` and silently skipped expansion.
        let mut abbreviations = HashMap::new();
        abbreviations.insert("gc".to_string(), "git commit".to_string());
        let mut rl = seam_engine(Box::<crate::Vi>::default()).with_abbreviations(abbreviations);

        let _ = step_key(&mut rl, ch('g'));
        let _ = step_key(&mut rl, ch('c'));
        let _ = step_key(&mut rl, key(KeyCode::Esc)); // vi normal, caret on 'c'
        match step_key(&mut rl, key(KeyCode::Enter)) {
            ControlFlow::Break(Signal::Success(buf)) => assert_eq!(buf, "git commit"),
            other => panic!("expected submit, got {other:?}"),
        }
    }

    /// A count goes to the binding typed after it, in vi and helix alike.
    ///
    /// `<` stands for the left arrow, `^` for `Home`, and `q` is bound to
    /// `event`.
    #[rstest]
    #[case::an_arrow(ReedlineEvent::None, "abcdef\u{1b}3<", "abcdef", 2)]
    #[case::two_digits(ReedlineEvent::None, "abcdefghijklm\u{1b}10<", "abcdefghijklm", 2)]
    #[case::the_next_key_has_none(ReedlineEvent::None, "abcdef\u{1b}3<<", "abcdef", 1)]
    #[case::not_what_an_argument_left_over(ReedlineEvent::None, "abcdef\u{1b}3f<", "abcdef", 4)]
    #[case::a_letter(
        ReedlineEvent::Edit(vec![EditCommand::MoveLeft { select: false }]),
        "abcdef\u{1b}3q", "abcdef", 2
    )]
    #[case::cuts_stay_together(
        ReedlineEvent::Edit(vec![EditCommand::CutWordLeft]),
        "a b cd\u{1b}2qP^", "a b cd", 0
    )]
    #[case::once_with_more_than_edits(
        ReedlineEvent::Multiple(vec![
            ReedlineEvent::Edit(vec![EditCommand::MoveLeft { select: false }]),
            ReedlineEvent::SearchHistory,
            ReedlineEvent::Esc,
        ]),
        "abcdef\u{1b}3q", "abcdef", 4
    )]
    fn a_count_goes_to_a_binding(
        #[case] event: ReedlineEvent,
        #[case] keys: &str,
        #[case] buffer: &str,
        #[case] cursor: usize,
        #[values(false, true)] helix: bool,
    ) {
        let bind = |mut table: crate::Keybindings| {
            table.add_binding(KeyModifiers::NONE, KeyCode::Char('q'), event.clone());
            table
        };
        let mut rl = seam_engine(if helix {
            Box::new(
                crate::Helix::default()
                    .with_normal_keybindings(bind(crate::default_helix_normal_keybindings())),
            )
        } else {
            Box::new(crate::Vi::new(
                crate::default_vi_insert_keybindings(),
                bind(crate::default_vi_normal_keybindings()),
                crate::default_vi_visual_keybindings(),
            ))
        });

        let keys: Vec<KeyEvent> = keys
            .chars()
            .map(|c| match c {
                '\u{1b}' => key(KeyCode::Esc),
                '<' => key(KeyCode::Left),
                '^' => key(KeyCode::Home),
                c if c.is_uppercase() => KeyEvent::new(KeyCode::Char(c), KeyModifiers::SHIFT),
                c => ch(c),
            })
            .collect();
        type_each(&mut rl, &keys);

        assert_eq!(rl.current_buffer_contents(), buffer);
        assert_eq!(rl.current_insertion_point(), cursor);
    }

    /// The rest of a binding that switches runs in the mode it switched to,
    /// where the caret cannot pass the last grapheme.
    #[test]
    fn an_edit_after_a_switch_in_one_binding_runs_in_the_new_mode() {
        let mut insert = crate::default_vi_insert_keybindings();
        insert.add_binding(
            KeyModifiers::ALT,
            KeyCode::Char('q'),
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::SwitchMode(PromptEditMode::Vi(PromptViMode::Normal)),
                ReedlineEvent::Edit(vec![EditCommand::MoveRight { select: false }]),
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('x')]),
            ]),
        );
        let mut rl = seam_engine(Box::new(crate::Vi::new(
            insert,
            crate::default_vi_normal_keybindings(),
            crate::default_vi_visual_keybindings(),
        )));

        type_each(&mut rl, &[ch('a'), ch('b')]);
        drive(
            &mut rl,
            &[KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT)],
        );

        assert_eq!(rl.current_buffer_contents(), "axb");
    }

    /// Keys that arrive together do what they do one at a time, also when one
    /// of them switches the mode.
    #[rstest]
    #[case::esc_after_text(Box::<crate::Vi>::default(), "ab\u{1b}", "ab", 1)]
    #[case::change(Box::<crate::Vi>::default(), "one two\u{1b}cwx\u{1b}", "one twx", 6)]
    #[case::visual(Box::<crate::Vi>::default(), "abcd\u{1b}hvhdix", "axd", 2)]
    #[case::helix_cut(Box::<crate::Helix>::default(), "ab\u{1b}d", "a", 0)]
    #[case::bound_switch(
        machine_switching_on_alt(false, 'q', PromptEditMode::Vi(PromptViMode::Normal)),
        "abcd\u{1b}hix\u{11}x",
        "abcd",
        2
    )]
    #[case::helix_bound_switch(
        machine_switching_on_alt(true, 'q', PromptEditMode::Helix(PromptHelixMode::Normal)),
        "ab\u{11}d",
        "a",
        0
    )]
    fn a_batch_may_switch_the_mode(
        #[case] edit_mode: Box<dyn EditMode>,
        #[case] keys: &str,
        #[case] buffer: &str,
        #[case] cursor: usize,
        #[values(1, 100)] batch: usize,
    ) {
        let mut rl = seam_engine(edit_mode);
        let events: Vec<Event> = keys
            .chars()
            .map(|c| match c {
                '\u{1b}' => Event::Key(key(KeyCode::Esc)),
                '\u{11}' => Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT)),
                c => Event::Key(ch(c)),
            })
            .collect();

        for events in events.chunks(batch) {
            rl.process_input_batch(&DefaultPrompt::default(), events.to_vec())
                .map(|flow| assert!(matches!(flow, ControlFlow::Continue(()))))
                .unwrap();
        }

        assert_eq!(rl.current_buffer_contents(), buffer);
        assert_eq!(rl.current_insertion_point(), cursor);
    }

    /// Keys that arrive in one batch expand abbreviations as typed ones do.
    #[rstest]
    #[case::before_enter("gst ", false, "git status ")]
    #[case::mid_batch("gst -s", false, "git status -s")]
    #[case::two_in_a_batch("gc && gst ", false, "git commit && git status ")]
    #[case::allowed_by_the_highlighter("gst -s", true, "git status -s")]
    #[case::vetoed_by_the_highlighter("echo gst ", true, "echo gst ")]
    fn abbreviations_expand_in_a_batch(
        #[case] typed: &str,
        #[case] first_word_only: bool,
        #[case] submitted: &str,
    ) {
        struct FirstWordOnly;
        impl Highlighter for FirstWordOnly {
            fn highlight(&self, line: &str, _cursor: usize) -> crate::StyledText {
                let mut styled = crate::StyledText::new();
                styled.push((nu_ansi_term::Style::new(), line.to_string()));
                styled
            }

            fn should_expand_abbr(
                &self,
                _line: &str,
                cursor: usize,
                _context: AbbrExpandContext,
            ) -> bool {
                cursor == 0
            }
        }

        let abbreviations = HashMap::from([
            ("gc".to_string(), "git commit".to_string()),
            ("gst".to_string(), "git status".to_string()),
        ]);
        let mut rl = seam_engine(Box::<crate::Vi>::default()).with_abbreviations(abbreviations);
        if first_word_only {
            rl = rl.with_highlighter(Box::new(FirstWordOnly));
        }
        let mut events: Vec<Event> = typed.chars().map(|c| Event::Key(ch(c))).collect();
        events.push(Event::Key(key(KeyCode::Enter)));

        match rl
            .process_input_batch(&DefaultPrompt::default(), events)
            .expect("batch ok")
        {
            ControlFlow::Break(Signal::Success(buf)) => assert_eq!(buf, submitted),
            other => panic!("expected submit, got {other:?}"),
        }
    }

    #[test]
    fn abbreviation_does_not_expand_on_pasted_text_with_spaces() {
        let abbreviations = HashMap::from([("gst".to_string(), "git status".to_string())]);
        let mut rl = seam_engine(Box::<crate::Vi>::default()).with_abbreviations(abbreviations);
        let flow = rl
            .process_input_batch(
                &DefaultPrompt::default(),
                vec![Event::Paste("gst -s".to_string())],
            )
            .expect("batch ok");
        assert!(matches!(flow, ControlFlow::Continue(())));
        assert_eq!(rl.current_buffer_contents(), "gst -s");
    }

    #[test]
    fn vi_normal_enter_inserts_newline_at_end_not_mid_word() {
        // Regression: the same stranded block caret made an incomplete-input
        // newline land one grapheme short, splitting the last word (`ab` -> `a\nb`).
        struct AlwaysIncomplete;
        impl crate::Validator for AlwaysIncomplete {
            fn validate(&self, _line: &str) -> ValidationResult {
                ValidationResult::Incomplete
            }
        }
        let mut rl =
            seam_engine(Box::<crate::Vi>::default()).with_validator(Box::new(AlwaysIncomplete));

        let _ = step_key(&mut rl, ch('a'));
        let _ = step_key(&mut rl, ch('b'));
        let _ = step_key(&mut rl, key(KeyCode::Esc)); // vi normal, caret on 'b'
        let _ = step_key(&mut rl, key(KeyCode::Enter)); // incomplete -> insert newline
        assert_eq!(rl.editor.get_buffer(), "ab\n");
    }

    #[cfg(feature = "bashisms")]
    fn reedline_with_history_and_string_lit_check(entries: &[&str]) -> Reedline {
        let mut reedline =
            Reedline::create().with_highlighter(Box::new(ExampleHighlighter::default()));
        for entry in entries {
            reedline
                .history
                .save(HistoryItem::from_command_line(*entry))
                .expect("failed to save history");
        }
        reedline
    }

    #[cfg(feature = "bashisms")]
    fn reedline_with_history_default(entries: &[&str]) -> Reedline {
        let mut reedline =
            Reedline::create().with_highlighter(Box::new(SimpleMatchHighlighter::default()));
        for entry in entries {
            reedline
                .history
                .save(HistoryItem::from_command_line(*entry))
                .expect("failed to save history");
        }
        reedline
    }

    #[rstest]
    #[case("!!", true)]
    #[case("\"echo !!", false)]
    #[case("'echo !!", false)]
    #[case("'echo' !!", true)]
    #[case("\"echo !git", false)]
    #[case("'echo !git", false)]
    #[case("'Сегодня !!", false)]
    #[case("'今日は !!", false)]
    #[case("'🔥 !!", false)]
    #[cfg(feature = "bashisms")]
    fn bang_string_detection_with_override(#[case] buffer: &str, #[case] should_expand: bool) {
        let mut reedline = reedline_with_history_and_string_lit_check(&["git status"]);
        set_buffer_at_end(&mut reedline, buffer);
        assert_eq!(reedline.parse_bang_command().is_some(), should_expand);
    }

    #[rstest]
    #[case("\"echo !!")]
    #[case("'echo !!")]
    #[case("'echo' !!")]
    #[case("\"echo !git")]
    #[case("'echo !git")]
    #[case("'Сегодня !!")]
    #[case("'今日は !!")]
    #[case("'🔥 !!")]
    #[cfg(feature = "bashisms")]
    fn bang_always_expands_without_override(#[case] buffer: &str) {
        let mut reedline = reedline_with_history_default(&["git status"]);
        set_buffer_at_end(&mut reedline, buffer);
        assert!(
            reedline.parse_bang_command().is_some(),
            "must expand when highlighter does not override should_expand_abbr"
        );
    }

    // An explicit ID recalls its entry whatever the session filter would
    // hide; `!-n` counts back through what the session sees.
    #[rstest]
    #[case::shared(false, "echo other session")]
    #[case::isolated(true, "echo previous")]
    #[cfg(all(feature = "bashisms", feature = "_sqlite"))]
    fn sqlite_numbered_bang_recall_uses_item_id(#[case] isolated: bool, #[case] three_back: &str) {
        use crate::{HistoryTimestamp, SqliteBackedHistory};

        let temp = tempfile::tempdir().unwrap();
        let own_session = HistorySessionId::new(1);
        let session = isolated.then_some(own_session);
        let mut history = SqliteBackedHistory::with_file(
            temp.path().join("history.sqlite3"),
            session,
            Some(HistoryTimestamp::from_millis(100)),
        )
        .unwrap();
        let entries = [
            ("echo imported", None, None),
            ("echo deleted", Some(20), None),
            ("echo previous", Some(30), None),
            (
                "echo other session",
                Some(110),
                Some(HistorySessionId::new(2)),
            ),
            ("echo selected", Some(120), Some(own_session)),
            ("echo latest", Some(130), Some(own_session)),
        ];
        for (index, (line, time, item_session)) in entries.into_iter().enumerate() {
            let mut item = HistoryItem::from_command_line(line);
            item.start_timestamp = time.map(HistoryTimestamp::from_millis);
            item.session_id = item_session;
            assert_eq!(
                history.save(item).unwrap().id,
                Some(HistoryItemId::new(index as i64 + 1))
            );
        }
        history.delete(HistoryItemId::new(2)).unwrap();
        let mut reedline = Reedline::create()
            .with_history(Box::new(history))
            .with_history_session_id(session);

        for (input, expected) in [
            ("!5", "echo selected"),
            ("!2", "!2"),
            ("!1", "echo imported"),
            ("!4", "echo other session"),
            ("!-2", "echo selected"),
            ("!-3", three_back),
            ("!0", "!0"),
            ("!7", "!7"),
            ("!18446744073709551617", "!18446744073709551617"),
        ] {
            set_buffer_at_end(&mut reedline, input);
            if let Some(ReedlineEvent::Edit(edits)) = reedline.parse_bang_command() {
                reedline.run_edit_commands(&edits);
            }
            assert_eq!(reedline.editor.get_buffer(), expected, "{input}");
        }
    }

    // The file-backed history numbers its lines from 1, as sqlite does.
    #[test]
    #[cfg(feature = "bashisms")]
    fn file_backed_numbered_bang_recall_uses_item_id() {
        let mut history = FileBackedHistory::default();
        for line in ["echo one", "echo two", "echo three"] {
            history.save(HistoryItem::from_command_line(line)).unwrap();
        }
        let mut reedline = Reedline::create().with_history(Box::new(history));

        for (input, expected) in [
            ("!0", "!0"),
            ("!1", "echo one"),
            ("!2", "echo two"),
            ("!3", "echo three"),
            ("!4", "!4"),
            ("!18446744073709551617", "!18446744073709551617"),
        ] {
            set_buffer_at_end(&mut reedline, input);
            if let Some(ReedlineEvent::Edit(edits)) = reedline.parse_bang_command() {
                reedline.run_edit_commands(&edits);
            }
            assert_eq!(reedline.editor.get_buffer(), expected, "{input}");
        }
    }

    /// The entry a designator picks by its number, which counts from `1`, or counted back from
    /// the last, and none for one the history does not have, however large.
    #[rstest]
    #[case::the_first("!1", Some("first"))]
    #[case::the_last_from_the_first("!3", Some("third"))]
    #[case::before_the_first_number("!0", None)]
    #[case::past_the_last("!4", None)]
    #[case::past_any_place("!99999999999999999999999", None)]
    #[case::the_last_from_the_last("!-1", Some("third"))]
    #[case::the_first_from_the_last("!-3", Some("first"))]
    #[case::before_the_first("!-4", None)]
    #[case::the_last("!!", Some("third"))]
    #[cfg(feature = "bashisms")]
    fn a_designator_picks_by_its_place(#[case] buffer: &str, #[case] picked: Option<&str>) {
        let mut reedline = reedline_with_history_default(&["first", "second", "third"]);
        set_buffer_at_end(&mut reedline, buffer);
        let replaced = match reedline.parse_bang_command() {
            Some(ReedlineEvent::Edit(commands)) => {
                commands.into_iter().find_map(|command| match command {
                    EditCommand::ReplaceChars(_, text) => Some(text),
                    _ => None,
                })
            }
            _ => None,
        };
        assert_eq!(replaced.as_deref(), picked);
    }

    #[rstest]
    #[case("")]
    #[case("line of text")]
    #[case(
        "longgggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggg line of text"
    )]
    fn test_move_to_line_start(#[case] input: &str) {
        let mut reedline = Reedline::create();

        // Write the string, and then move to the start of the line.
        let insertion = EditCommand::InsertString(String::from(input));
        reedline.run_edit_commands(&[insertion]);

        let move_to_start = EditCommand::MoveToLineStart { select: false };
        reedline.run_edit_commands(&[move_to_start]);

        assert_eq!(reedline.editor.line_buffer().insertion_point(), 0);
    }

    #[rstest]
    #[case("")]
    #[case("line of text")]
    #[case(
        "longgggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggg line of text"
    )]
    fn test_move_to_line_start_history(#[case] input: &str) {
        let mut reedline = Reedline::create();

        // Enter the string into history, then scroll back up and move to the start of the line.
        let history = HistoryItem::from_command_line(input);
        reedline.history.save(history).unwrap();

        reedline.previous_history().expect("history ok");

        let move_to_start = EditCommand::MoveToLineStart { select: false };
        reedline.run_edit_commands(&[move_to_start]);

        assert_eq!(reedline.editor.line_buffer().insertion_point(), 0);
    }

    #[rstest]
    #[case("a\nb", 2)]
    #[case("123456789\n123456789\n123456789", 20)]
    #[case("0\n1\n2\n3\n4\n5\n6\n7\n8\n9", 18)]
    fn test_move_to_line_start_multiline(#[case] input: &str, #[case] last_line_start: usize) {
        let mut reedline = Reedline::create();

        // Write the string, and then move to the start of the last line.
        let insertion = EditCommand::InsertString(String::from(input));
        reedline.run_edit_commands(&[insertion]);

        let move_to_start = EditCommand::MoveToLineStart { select: false };
        reedline.run_edit_commands(&[move_to_start]);

        assert_eq!(
            reedline.editor.line_buffer().insertion_point(),
            last_line_start
        );
    }

    #[rstest]
    #[case("a\nb")]
    #[case("123456789\n123456789\n123456789")]
    #[case("0\n1\n2\n3\n4\n5\n6\n7\n8\n9")]
    fn test_move_to_line_start_multiline_history_up_start(#[case] input: &str) {
        let mut reedline = Reedline::create();

        // Enter the string into history, then scroll back up and move to the start of the line.
        let history = HistoryItem::from_command_line(input);
        reedline.history.save(history).unwrap();

        reedline.previous_history().expect("history ok");

        let move_to_start = EditCommand::MoveToLineStart { select: false };
        reedline.run_edit_commands(&[move_to_start]);

        assert_eq!(reedline.editor.line_buffer().insertion_point(), 0);
    }

    #[rstest]
    #[case("a\nb", 2)]
    #[case("123456789\n123456789\n123456789", 10)]
    #[case("0\n1\n2\n3\n4\n5\n6\n7\n8\n9", 2)]
    fn test_move_to_line_start_multiline_history_up_down_start(
        #[case] input: &str,
        #[case] second_line_start: usize,
    ) {
        let mut reedline = Reedline::create();

        // Enter the string again, then scroll up in history, move down one line,
        // and move to the start of the second line.
        let history = HistoryItem::from_command_line(input);
        reedline.history.save(history).unwrap();

        reedline.previous_history().expect("history ok");

        reedline.down_command().expect("history ok");

        let move_to_start = EditCommand::MoveToLineStart { select: false };
        reedline.run_edit_commands(&[move_to_start]);

        assert_eq!(
            reedline.editor.line_buffer().insertion_point(),
            second_line_start
        );
    }

    #[rstest]
    #[case("a\nb", 2)]
    #[case("123456789\n123456789\n123456789", 20)]
    #[case("0\n1\n2\n3\n4\n5\n6\n7\n8\n9", 18)]
    fn test_move_to_line_start_multiline_history_up_end_start(
        #[case] input: &str,
        #[case] last_line_start: usize,
    ) {
        let mut reedline = Reedline::create();

        // Enter the string again, then scroll up in history, move to the end of the text,
        // and move to the start of the last line.
        let history = HistoryItem::from_command_line(input);
        reedline.history.save(history).unwrap();

        reedline.previous_history().expect("history ok");

        let move_to_end = EditCommand::MoveToEnd { select: false };
        reedline.run_edit_commands(&[move_to_end]);

        let move_to_start = EditCommand::MoveToLineStart { select: false };
        reedline.run_edit_commands(&[move_to_start]);

        assert_eq!(
            reedline.editor.line_buffer().insertion_point(),
            last_line_start
        );
    }

    #[test]
    fn test_complete_line_from_history() {
        let completer = Box::new(DefaultCompleter::new(Vec::from([String::from("67")])));
        let completion_menu = ReedlineMenu::EngineCompleter(Box::new(
            ColumnarMenu::default().with_name("completion_menu"),
        ));
        let mut reedline = Reedline::create()
            .with_quick_completions(true)
            .with_completer(completer)
            .with_menu(completion_menu);

        // Save "6" to the history and scroll back to it
        let history = HistoryItem::from_command_line("6");
        reedline.history.save(history).unwrap();
        reedline.previous_history().expect("history ok");
        assert_eq!(reedline.current_buffer_contents(), "6");

        // Perform quick completion
        let prompt = DefaultPrompt::default();
        let completion = ReedlineEvent::Menu(String::from("completion_menu"));
        reedline.handle_event(&prompt, completion).unwrap();
        assert_eq!(reedline.current_buffer_contents(), "67");

        // Insert the "x" to the prompt
        let insertion = EditCommand::InsertString(String::from("x"));
        reedline.run_edit_commands(&[insertion]);
        assert_eq!(reedline.current_buffer_contents(), "67x");
    }

    /// A completer that computes in the background: the first request cannot be answered
    /// for the line on screen, and only later ones carry its values. This is what a cold
    /// cache looks like from the engine's side (nushell/reedline#1142).
    struct DeferredCompleter {
        first_answer: CompletionResult,
        values: Vec<String>,
        dispatched: bool,
    }

    impl DeferredCompleter {
        /// A cold cache: nothing to show at all until the background work lands.
        fn pending(values: &[&str]) -> Self {
            Self::new(CompletionResult::Pending, values)
        }

        /// A warm-but-wrong cache: `stale` is answered from a neighbouring entry, so the
        /// value is real but its span belongs to `origin_buffer` rather than the line.
        fn stale(stale: &str, origin_buffer: &str, values: &[&str]) -> Self {
            let first_answer = CompletionResult::Stale {
                suggestions: vec![Suggestion {
                    value: stale.to_string(),
                    span: Span {
                        start: 0,
                        end: origin_buffer.len(),
                    },
                    ..Default::default()
                }]
                .into(),
                origin: CompletionOrigin::new(origin_buffer, origin_buffer.len()),
                partial: None,
            };
            Self::new(first_answer, values)
        }

        fn new(first_answer: CompletionResult, values: &[&str]) -> Self {
            Self {
                first_answer,
                values: values.iter().map(|value| value.to_string()).collect(),
                dispatched: false,
            }
        }
    }

    impl Completer for DeferredCompleter {
        fn complete(&mut self, _line: &str, pos: usize) -> CompletionResult {
            if !self.dispatched {
                self.dispatched = true;
                return self.first_answer.clone();
            }
            CompletionResult::fresh(
                self.values
                    .iter()
                    .map(|value| Suggestion {
                        value: value.clone(),
                        span: Span { start: 0, end: pos },
                        ..Default::default()
                    })
                    .collect::<Vec<_>>(),
            )
        }

        fn poll_completion(&mut self) -> CompletionStatus {
            if self.dispatched {
                CompletionStatus::Ready
            } else {
                CompletionStatus::Idle
            }
        }
    }

    /// [`engine_awaiting`] with partial completions off.
    fn engine_awaiting_completions(values: &[&str], buffer: &str, quick: bool) -> Reedline {
        engine_awaiting(values, buffer, quick, false)
    }

    /// Engine with `quick` and `partial` completions and a background completer over
    /// `values`, with `buffer` typed and the completion menu activated — the state right
    /// after Tab, while the completer is still working.
    fn engine_awaiting(values: &[&str], buffer: &str, quick: bool, partial: bool) -> Reedline {
        let (reedline, _) = activate_menu_over(
            Box::new(DeferredCompleter::pending(values)),
            buffer,
            quick,
            partial,
        );

        // Nothing could be decided yet, the premise of every test below.
        assert_eq!(reedline.current_buffer_contents(), buffer);
        reedline
    }

    /// Type `buffer` and press Tab, against a completer that answers however the test
    /// needs it to. Returns the engine and how the menu activation was handled.
    fn activate_menu_over(
        completer: Box<dyn Completer + Send>,
        buffer: &str,
        quick: bool,
        partial: bool,
    ) -> (Reedline, EventStatus) {
        let completion_menu = ReedlineMenu::EngineCompleter(Box::new(
            ColumnarMenu::default().with_name("completion_menu"),
        ));
        let mut reedline = Reedline::create()
            .with_completer(completer)
            .with_menu(completion_menu)
            .with_quick_completions(quick)
            .with_partial_completions(partial);

        // Settling repaints, which needs a painter that believes it is on a terminal.
        // Size first: `handle_resize` invalidates the anchor the next line pins.
        reedline.painter.handle_resize(80, 24);
        reedline.painter.force_prompt_anchored_for_test(0);

        reedline.run_edit_commands(&[EditCommand::InsertString(buffer.to_string())]);
        let status = reedline
            .handle_event(
                &DefaultPrompt::default(),
                ReedlineEvent::Menu(String::from("completion_menu")),
            )
            .unwrap();

        (reedline, status)
    }

    fn settle(reedline: &mut Reedline) {
        reedline
            .settle_completions(&DefaultPrompt::default())
            .unwrap();
    }

    /// An empty query goes through paging. Neither a cached row from another line
    /// nor an empty pending page may decide what the first page contains.
    #[rstest]
    #[case::stale(DeferredCompleter::stale("console", "co", &["first", "second"]))]
    #[case::pending(DeferredCompleter::pending(&["first", "second"]))]
    fn paged_list_waits_for_fresh_rows(#[case] completer: DeferredCompleter) {
        let mut reedline = Reedline::create()
            .with_completer(Box::new(completer))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(
                ListMenu::default().with_name("list"),
            )));
        send(&mut reedline, ReedlineEvent::Menu("list".into()));
        let opening = repaint_output(&mut reedline);

        let status = send(&mut reedline, ReedlineEvent::MenuAccept);
        assert!(matches!(status, EventStatus::Inapplicable));
        assert_eq!(reedline.current_buffer_contents(), "");
        assert!(!opening.contains("console"));
        let menu = &reedline.menus[0];
        assert!(menu.is_awaiting_first_answer());
        assert!(menu.results_are_provisional());
        assert!(menu.get_values().is_empty());

        settle(&mut reedline);

        let menu = &reedline.menus[0];
        assert!(menu.is_visible());
        assert!(!menu.results_are_provisional());
        assert_eq!(menu.get_values().len(), 2);
        assert!(repaint_output(&mut reedline).contains("second"));
        send(&mut reedline, ReedlineEvent::MenuAccept);
        assert_eq!(reedline.current_buffer_contents(), "first");
    }

    /// Answers each request with the next of `answers`, and every later one
    /// with the last.
    struct ScriptedCompleter(std::collections::VecDeque<CompletionResult>);

    impl ScriptedCompleter {
        fn new(answers: impl IntoIterator<Item = CompletionResult>) -> Self {
            Self(answers.into_iter().collect())
        }
    }

    impl Completer for ScriptedCompleter {
        fn complete(&mut self, _line: &str, pos: usize) -> CompletionResult {
            let answer = match self.0.len() {
                1 => self.0[0].clone(),
                _ => self.0.pop_front().unwrap(),
            };
            match answer {
                // The span covers the line it is asked about, as a fresh one does.
                CompletionResult::Fresh { suggestions, .. } => CompletionResult::fresh(
                    suggestions
                        .iter()
                        .cloned()
                        .map(|suggestion| Suggestion {
                            span: Span { start: 0, end: pos },
                            ..suggestion
                        })
                        .collect::<Vec<_>>(),
                ),
                other => other,
            }
        }
    }

    fn fresh_rows(values: &[&str]) -> CompletionResult {
        CompletionResult::fresh(
            values
                .iter()
                .map(|value| Suggestion {
                    value: value.to_string(),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )
    }

    /// A row left over from completing `co`.
    fn stale_row() -> CompletionResult {
        DeferredCompleter::stale("console", "co", &[]).first_answer
    }

    /// Engine with `menu`, named `menu`, opened over an empty line and painted.
    fn engine_with_open_menu(
        menu: Box<dyn Menu>,
        answers: impl IntoIterator<Item = CompletionResult>,
    ) -> Reedline {
        let mut reedline = Reedline::create()
            .with_completer(Box::new(ScriptedCompleter::new(answers)))
            .with_menu(ReedlineMenu::EngineCompleter(menu));
        send(&mut reedline, ReedlineEvent::Menu("menu".into()));
        repaint_output(&mut reedline);
        reedline
    }

    /// Typing on in an open menu can leave it with rows of another line until
    /// the answer for this one is in. None of them may be accepted.
    #[rstest]
    #[case::columnar(Box::new(ColumnarMenu::default().with_name("menu")))]
    #[case::ide(Box::new(crate::IdeMenu::default().with_name("menu")))]
    #[case::list(Box::new(ListMenu::default().with_name("menu")))]
    #[case::description(Box::new(crate::DescriptionMenu::default().with_name("menu")))]
    fn an_open_menu_accepts_no_row_of_another_line(#[case] menu: Box<dyn Menu>) {
        let mut reedline = engine_with_open_menu(
            menu,
            [
                fresh_rows(&["first", "second"]),
                stale_row(),
                fresh_rows(&["xylophone", "xylem"]),
            ],
        );
        send_edit(&mut reedline, EditCommand::InsertChar('x'));
        repaint_output(&mut reedline);

        let status = send(&mut reedline, ReedlineEvent::MenuAccept);
        assert!(matches!(status, EventStatus::Inapplicable));
        assert_eq!(reedline.current_buffer_contents(), "x");
        assert!(menu_is_active(&reedline));

        settle(&mut reedline);
        send(&mut reedline, ReedlineEvent::MenuAccept);
        assert_eq!(reedline.current_buffer_contents(), "xylophone");
    }

    /// The same while a menu opens: nothing is shown or taken before the first
    /// answer about this line.
    #[rstest]
    fn an_opening_menu_waits_for_its_first_answer(
        #[values(
            Box::new(ColumnarMenu::default().with_name("menu")) as Box<dyn Menu>,
            Box::new(crate::IdeMenu::default().with_name("menu")),
            Box::new(ListMenu::default().with_name("menu")),
            Box::new(crate::DescriptionMenu::default().with_name("menu"))
        )]
        menu: Box<dyn Menu>,
        #[values(CompletionResult::Pending, stale_row())] opening: CompletionResult,
    ) {
        let mut reedline = engine_with_open_menu(menu, [opening, fresh_rows(&["first", "second"])]);

        assert!(!reedline.menus[0].is_visible());
        let status = send(&mut reedline, ReedlineEvent::MenuAccept);
        assert!(matches!(status, EventStatus::Inapplicable));
        assert_eq!(reedline.current_buffer_contents(), "");

        settle(&mut reedline);
        assert!(reedline.menus[0].is_visible());
        send(&mut reedline, ReedlineEvent::MenuAccept);
        assert_eq!(reedline.current_buffer_contents(), "first");
    }

    /// `!1` names a row, also when it is typed before there are any.
    #[rstest]
    #[case::pending(CompletionResult::Pending)]
    #[case::stale(stale_row())]
    fn a_list_row_picked_before_the_first_answer_is_the_one_accepted(
        #[case] opening: CompletionResult,
    ) {
        let mut reedline = engine_with_open_menu(
            Box::new(ListMenu::default().with_name("menu")),
            [
                opening.clone(),
                opening,
                fresh_rows(&["first", "second", "third"]),
            ],
        );
        send_edit(&mut reedline, EditCommand::InsertString("!1".into()));
        repaint_output(&mut reedline);

        settle(&mut reedline);
        send(&mut reedline, ReedlineEvent::MenuAccept);
        assert_eq!(reedline.current_buffer_contents(), "second");
    }

    /// The page and the selection were made for the rows a late answer replaces.
    #[test]
    fn a_late_answer_gets_a_list_page_of_its_own() {
        let mut reedline = engine_with_open_menu(
            Box::new(ListMenu::default().with_name("menu")),
            [
                fresh_rows(&["first", "second"]),
                stale_row(),
                fresh_rows(&["xa", "xb", "xc"]),
            ],
        );
        send_edit(&mut reedline, EditCommand::InsertChar('x'));
        repaint_output(&mut reedline);
        settle(&mut reedline);

        let painted = repaint_output(&mut reedline);
        for row in ["xa", "xb", "xc"] {
            assert!(painted.contains(row), "{row} is missing from {painted:?}");
        }
    }

    /// Turning a page asks for the same line again, so an answer that comes
    /// late to it replaces no rows of another line and keeps the page.
    #[rstest]
    #[case::pending_then_fresh(true)]
    #[case::always_stale(false)]
    fn a_late_answer_to_a_page_turn_keeps_the_page(#[case] settles: bool) {
        let rows: Vec<String> = (0..60).map(|row| format!("row{row}")).collect();
        let rows: Vec<&str> = rows.iter().map(String::as_str).collect();
        let fresh = fresh_rows(&rows);
        let late = if settles {
            CompletionResult::Pending
        } else {
            CompletionResult::Stale {
                suggestions: fresh.clone().into_shared().unwrap(),
                origin: CompletionOrigin::new("x", 1),
                partial: None,
            }
        };
        let turns = 3;
        // The first row of each page, over a list searched for `x`.
        let pages = |answers: Vec<CompletionResult>, settles: bool| -> Vec<String> {
            let menu = Box::new(ListMenu::default().with_name("menu"));
            let mut reedline = engine_with_open_menu(menu, answers);
            send_edit(&mut reedline, EditCommand::InsertChar('x'));
            repaint_output(&mut reedline);
            (0..turns)
                .map(|_| {
                    send(&mut reedline, ReedlineEvent::MenuPageNext);
                    repaint_output(&mut reedline);
                    if settles {
                        settle(&mut reedline);
                        repaint_output(&mut reedline);
                    }
                    reedline.menus[0].get_values()[0].value.clone()
                })
                .collect()
        };

        let expected = pages(vec![fresh.clone()], false);
        assert_ne!(expected.first(), expected.last());

        let mut answers = vec![fresh.clone(), fresh.clone()];
        for _ in 0..turns {
            answers.push(late.clone());
            if settles {
                answers.push(fresh.clone());
            }
        }
        assert_eq!(pages(answers, settles), expected);
    }

    /// Closing a menu forgets its last answer, so it opens like the first time.
    #[rstest]
    #[case::list(Box::new(ListMenu::default().with_name("menu")))]
    #[case::description(Box::new(crate::DescriptionMenu::default().with_name("menu")))]
    fn a_reopened_menu_waits_for_its_first_answer(#[case] menu: Box<dyn Menu>) {
        let rows = fresh_rows(&["first", "second"]);
        let mut reedline =
            engine_with_open_menu(menu, [rows.clone(), CompletionResult::Pending, rows]);
        assert!(reedline.menus[0].is_visible());

        send(&mut reedline, ReedlineEvent::Esc);
        send(&mut reedline, ReedlineEvent::Menu("menu".into()));
        repaint_output(&mut reedline);
        assert!(!reedline.menus[0].is_visible());

        settle(&mut reedline);
        assert!(reedline.menus[0].is_visible());
    }

    /// A move in the same batch as the opening must not take the place of the
    /// request for the first rows.
    #[rstest]
    #[case::list(Box::new(ListMenu::default().with_name("menu")))]
    #[case::description(Box::new(crate::DescriptionMenu::default().with_name("menu")))]
    fn a_move_before_the_first_paint_still_opens_the_menu(#[case] menu: Box<dyn Menu>) {
        let mut reedline = Reedline::create()
            .with_completer(Box::new(ScriptedCompleter::new([fresh_rows(&[
                "first", "second",
            ])])))
            .with_menu(ReedlineMenu::EngineCompleter(menu));
        send(&mut reedline, ReedlineEvent::Menu("menu".into()));
        send(&mut reedline, ReedlineEvent::MenuNext);
        repaint_output(&mut reedline);

        assert!(reedline.menus[0].is_visible());
    }

    /// The regression: a lone suggestion that arrives after the menu opened must still be
    /// accepted, exactly as a synchronous completer's would have been.
    #[test]
    fn quick_completion_accepts_a_lone_suggestion_that_arrives_late() {
        let mut reedline = engine_awaiting_completions(&["crates"], "cr", true);

        settle(&mut reedline);

        assert_eq!(reedline.current_buffer_contents(), "crates");
        assert!(!menu_is_active(&reedline), "accepting closes the menu");
    }

    /// The decision belongs to the keystroke that asked for it. Once the user has typed
    /// on, a late result must not rewrite the line underneath them.
    #[test]
    fn a_late_lone_suggestion_is_dropped_once_the_line_moved_on() {
        let mut reedline = engine_awaiting_completions(&["crates"], "cr", true);

        send_edit(&mut reedline, EditCommand::InsertChar('a'));
        settle(&mut reedline);

        assert_eq!(reedline.current_buffer_contents(), "cra");
    }

    /// Arming happens before the count is final, so settling has to re-check it: several
    /// suggestions mean a menu, not an acceptance.
    #[test]
    fn late_results_with_several_suggestions_only_populate_the_menu() {
        let mut reedline = engine_awaiting_completions(&["test", "this", "that"], "t", true);

        settle(&mut reedline);

        assert_eq!(reedline.current_buffer_contents(), "t");
        assert!(menu_is_active(&reedline));
    }

    /// An arm is spent by the result that settles it, so a later request cannot inherit it.
    #[test]
    fn an_unsatisfied_arm_does_not_fire_on_a_later_result() {
        let mut reedline = engine_awaiting_completions(&["test", "this", "that"], "t", true);

        settle(&mut reedline);
        assert!(reedline.deferred_menu_completion.is_none(), "arm is spent");

        // A second round of results, now down to one value, with no Tab in between.
        reedline.completer = Box::new(DeferredCompleter::pending(&["test"]));
        reedline.completer.complete("t", 1);
        settle(&mut reedline);

        assert_eq!(reedline.current_buffer_contents(), "t");
    }

    /// The other half of the same Tab: partial completions read the same empty menu the
    /// quick check did, so a shared prefix must be spliced in when the values land.
    #[test]
    fn late_results_splice_the_shared_prefix() {
        let mut reedline = engine_awaiting(&["nu-cmd-base", "nu-cmd-lang"], "nu-cm", true, true);

        settle(&mut reedline);

        assert_eq!(reedline.current_buffer_contents(), "nu-cmd-");
    }

    /// A shared prefix is spliced under `partial` alone, with no quick completions.
    #[test]
    fn late_results_splice_the_shared_prefix_without_quick_completions() {
        let mut reedline = engine_awaiting(&["nu-cmd-base", "nu-cmd-lang"], "nu-cm", false, true);

        settle(&mut reedline);

        assert_eq!(reedline.current_buffer_contents(), "nu-cmd-");
    }

    /// Accepting a lone value wins over splicing, as it does on activation.
    #[test]
    fn a_lone_late_suggestion_is_accepted_rather_than_spliced() {
        let mut reedline = engine_awaiting(&["crates"], "cr", true, true);

        settle(&mut reedline);

        assert_eq!(reedline.current_buffer_contents(), "crates");
        assert!(!menu_is_active(&reedline));
    }

    /// Splicing is owed to a keystroke too, and is void once the line moved on.
    #[test]
    fn a_late_shared_prefix_is_dropped_once_the_line_moved_on() {
        let mut reedline = engine_awaiting(&["nu-cmd-base", "nu-cmd-lang"], "nu-cm", true, true);

        send_edit(&mut reedline, EditCommand::InsertChar('d'));
        settle(&mut reedline);

        assert_eq!(reedline.current_buffer_contents(), "nu-cmd");
    }

    /// With quick completions off, late results populate the menu and nothing else.
    #[test]
    fn late_results_never_auto_accept_without_quick_completions() {
        let mut reedline = engine_awaiting_completions(&["crates"], "cr", false);

        settle(&mut reedline);

        assert_eq!(reedline.current_buffer_contents(), "cr");
        assert!(menu_is_active(&reedline));
    }

    /// A lone *stale* suggestion looks like a lone fresh one to the quick completion
    /// check, but accepting it is a no-op. The Tab must still be honoured once the real
    /// answer lands.
    #[test]
    fn a_lone_stale_suggestion_does_not_swallow_the_completion() {
        let (mut reedline, _) = activate_menu_over(
            Box::new(DeferredCompleter::stale("console", "co", &["crates"])),
            "cr",
            true,
            false,
        );

        // The stale span is refused, so the buffer is untouched.
        assert_eq!(reedline.current_buffer_contents(), "cr");

        settle(&mut reedline);

        assert_eq!(
            reedline.current_buffer_contents(),
            "crates",
            "the fresh result was dropped because the stale one closed the menu first"
        );
    }

    /// The same lone stale value through the second route: `MenuNext` with the menu
    /// already open. The accept is refused downstream either way, but the `Enter` it
    /// rode on would still deactivate the menu, so the pending completion had nothing
    /// left to land in.
    #[test]
    fn menu_next_does_not_close_the_menu_over_a_lone_stale_value() {
        let (mut reedline, _) = activate_menu_over(
            Box::new(DeferredCompleter::stale("console", "co", &["crates"])),
            "cr",
            true,
            false,
        );
        assert!(menu_is_active(&reedline), "setup");

        reedline
            .handle_event(&DefaultPrompt::default(), ReedlineEvent::MenuNext)
            .unwrap();

        assert!(
            menu_is_active(&reedline),
            "MenuNext accepted a provisional lone value and closed the menu"
        );
        assert_eq!(reedline.current_buffer_contents(), "cr");

        // With the menu still open, the arm from the activation is still owed.
        settle(&mut reedline);
        assert_eq!(reedline.current_buffer_contents(), "crates");
    }

    /// The flicker: a menu opened over an answer that is not about this line stays off
    /// screen, so a Tab that resolves to one suggestion never draws a menu at all.
    #[test]
    fn an_opening_menu_is_not_visible_until_answered() {
        let (reedline, _) = activate_menu_over(
            Box::new(DeferredCompleter::stale("console", "co", &["crates"])),
            "cr",
            true,
            false,
        );

        let menu = reedline
            .menus
            .iter()
            .find(|menu| menu.is_active())
            .expect("the menu is open");
        assert!(
            menu.is_awaiting_first_answer(),
            "it would only be taken away again once the real answer lands"
        );
    }

    fn menu_is_active(reedline: &Reedline) -> bool {
        reedline.menus.iter().any(|menu| menu.is_active())
    }

    /// Engine with a completion menu activated on a "th" buffer. "th" matches
    /// two words, so quick completions don't auto-select on activation.
    fn engine_with_active_menu(quick: bool, persistent: bool) -> Reedline {
        let completer = Box::new(DefaultCompleter::new_with_wordlen(
            vec![
                String::from("test"),
                String::from("this"),
                String::from("that"),
            ],
            1,
        ));
        let completion_menu = ReedlineMenu::EngineCompleter(Box::new(
            ColumnarMenu::default().with_name("completion_menu"),
        ));
        let mut reedline = Reedline::create()
            .with_completer(completer)
            .with_menu(completion_menu)
            .with_quick_completions(quick)
            .with_persistent_menus(persistent);

        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("th"))]);
        reedline
            .handle_event(
                &DefaultPrompt::default(),
                ReedlineEvent::Menu(String::from("completion_menu")),
            )
            .unwrap();
        assert!(menu_is_active(&reedline));
        reedline
    }

    /// The menu maintenance the paint cycle runs between keystrokes — value
    /// refresh only, no layout (the headless test painter has no width) — so
    /// an assertion after a typed character sees what a user would on screen.
    fn apply_menu_maintenance(reedline: &mut Reedline) {
        for menu in reedline.menus.iter_mut() {
            if menu.is_active() {
                menu.update_values(
                    &mut reedline.editor,
                    reedline.completer.as_mut(),
                    reedline.history.as_ref(),
                );
            }
        }
    }

    // --- a stale menu must not intercept Enter ---
    //
    // The completion menu stays active while the user types past it, and any
    // Enter while a menu is active is routed to the menu. Left unguarded that
    // turns Enter into a dead key (empty menu) or an insertion of whatever the
    // menu last highlighted (non-empty menu) at the end of a finished line.

    /// `Enter`, `Submit` and `SubmitOrNewline` all reach the line through
    /// `MenuAccept`, so an open menu takes all three the same way.
    #[rstest]
    #[case::enter(ReedlineEvent::Enter)]
    #[case::submit(ReedlineEvent::Submit)]
    #[case::submit_or_newline(ReedlineEvent::SubmitOrNewline)]
    fn every_submit_event_accepts_an_open_menu(#[case] event: ReedlineEvent) {
        let mut reedline = engine_with_active_menu(false, false);
        reedline.painter.force_prompt_anchored_for_test(0);
        apply_menu_maintenance(&mut reedline);
        let prompt = DefaultPrompt::default();

        let status = reedline.handle_event(&prompt, event).unwrap();

        assert!(
            matches!(status, EventStatus::Handled),
            "the menu takes the keypress"
        );
        assert!(!menu_is_active(&reedline), "and closes behind the accept");
        assert_ne!(
            reedline.editor.get_buffer(),
            "th",
            "the selection reached the buffer"
        );
    }

    /// And once the menu declines, all three mean what they always meant.
    #[rstest]
    #[case::enter(ReedlineEvent::Enter)]
    #[case::submit(ReedlineEvent::Submit)]
    #[case::submit_or_newline(ReedlineEvent::SubmitOrNewline)]
    fn every_submit_event_passes_an_empty_menu(#[case] event: ReedlineEvent) {
        let mut reedline = engine_with_active_menu(false, false);
        reedline.painter.force_prompt_anchored_for_test(0);
        let prompt = DefaultPrompt::default();
        // "thz" matches nothing; the menu refilters to empty but stays active.
        reedline
            .handle_event(
                &prompt,
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('z')]),
            )
            .unwrap();
        apply_menu_maintenance(&mut reedline);
        assert!(menu_is_active(&reedline));

        let status = reedline.handle_event(&prompt, event).unwrap();

        assert!(
            matches!(status, EventStatus::Exits(Signal::Success(ref s)) if s == "thz"),
            "the line ran"
        );
    }

    /// A menu whose filtered suggestions are empty has nothing to accept:
    /// Enter must close it and submit the line, not be swallowed.
    #[test]
    fn enter_with_an_empty_menu_submits_the_line() {
        let mut reedline = engine_with_active_menu(false, false);
        reedline.painter.force_prompt_anchored_for_test(0);
        let prompt = DefaultPrompt::default();
        // "thz" matches nothing; the menu refilters to empty but stays active.
        reedline
            .handle_event(
                &prompt,
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('z')]),
            )
            .unwrap();
        apply_menu_maintenance(&mut reedline);
        assert!(menu_is_active(&reedline));

        let status = reedline
            .handle_event(&prompt, ReedlineEvent::Enter)
            .unwrap();
        assert!(
            matches!(status, EventStatus::Exits(Signal::Success(ref s)) if s == "thz"),
            "Enter was swallowed by an empty menu"
        );
        assert!(!menu_is_active(&reedline));
    }

    /// The full shape of the report this fixes: Tab opens the menu mid-line,
    /// the user types the rest of the statement and hits Enter. Before the
    /// fix the Enter was consumed by the stale menu instead of submitting.
    #[test]
    fn typing_past_a_completion_then_enter_runs_the_line() {
        let mut reedline = engine_with_active_menu(false, false);
        reedline.painter.force_prompt_anchored_for_test(0);
        let prompt = DefaultPrompt::default();
        for c in " more words".chars() {
            reedline
                .handle_event(
                    &prompt,
                    ReedlineEvent::Edit(vec![EditCommand::InsertChar(c)]),
                )
                .unwrap();
        }
        apply_menu_maintenance(&mut reedline);

        let status = reedline
            .handle_event(&prompt, ReedlineEvent::Enter)
            .unwrap();
        assert!(
            matches!(status, EventStatus::Exits(Signal::Success(ref s)) if s == "th more words"),
            "the line was not submitted intact"
        );
    }

    /// A completion menu open over "th", closing at the end of the word for
    /// the given word characters.
    fn engine_with_word_bounded_menu(word_chars: &str, persistent: bool) -> Reedline {
        let completer = Box::new(DefaultCompleter::new_with_wordlen(
            vec![
                String::from("test"),
                String::from("this"),
                String::from("that"),
            ],
            1,
        ));
        let completion_menu = ReedlineMenu::EngineCompleter(Box::new(
            ColumnarMenu::default()
                .with_name("completion_menu")
                .with_word_chars(word_chars),
        ));
        let mut reedline = Reedline::create()
            .with_completer(completer)
            .with_menu(completion_menu)
            .with_persistent_menus(persistent);

        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("th"))]);
        reedline
            .handle_event(
                &DefaultPrompt::default(),
                ReedlineEvent::Menu(String::from("completion_menu")),
            )
            .unwrap();
        assert!(menu_is_active(&reedline));
        reedline
    }

    /// The menu half of the paint cycle the input loop runs between keypresses:
    /// queued menu events are applied and the layout refreshed.
    fn apply_menu_paint_cycle(reedline: &mut Reedline) {
        let Reedline {
            menus,
            editor,
            completer,
            history,
            painter,
            ..
        } = reedline;
        for menu in menus.iter_mut().filter(|menu| menu.is_active()) {
            menu.update_working_details(editor, completer.as_mut(), history.as_ref(), painter);
        }
    }

    fn insert(reedline: &mut Reedline, c: char) {
        reedline
            .handle_event(
                &DefaultPrompt::default(),
                ReedlineEvent::Edit(vec![EditCommand::InsertChar(c)]),
            )
            .unwrap();
    }

    /// A character that cannot extend the word ends the menu opened for it;
    /// one that can leaves the menu to refilter.
    #[rstest]
    #[case::space(' ', true)]
    #[case::statement_end(';', true)]
    #[case::close_paren(')', true)]
    #[case::letter('e', false)]
    #[case::underscore('_', false)]
    #[case::qualifier('.', false)]
    fn a_word_boundary_closes_the_menu(#[case] typed: char, #[case] closes: bool) {
        let mut reedline = engine_with_word_bounded_menu("_.", false);
        insert(&mut reedline, typed);
        assert_eq!(!menu_is_active(&reedline), closes, "inserting {typed:?}");
    }

    /// A newline ends the word however it arrives: the default `Alt+Enter`
    /// and `Shift+Enter` bindings emit `InsertNewline`, not `InsertChar`, and
    /// a menu that outlived it would hold `Enter` on the next line of a
    /// multi-line statement.
    #[test]
    fn a_newline_command_closes_the_menu() {
        let mut reedline = engine_with_word_bounded_menu("_.", false);
        reedline
            .handle_event(
                &DefaultPrompt::default(),
                ReedlineEvent::Edit(vec![EditCommand::InsertNewline]),
            )
            .unwrap();
        assert!(!menu_is_active(&reedline));
    }

    /// The word characters are the caller's to choose: a path completer keeps
    /// its menu across the separators an identifier completer ends on.
    #[rstest]
    #[case::path_separator('/', false)]
    #[case::dash('-', false)]
    #[case::space(' ', true)]
    fn word_chars_decide_where_the_word_ends(#[case] typed: char, #[case] closes: bool) {
        let mut reedline = engine_with_word_bounded_menu("_-./", false);
        insert(&mut reedline, typed);
        assert_eq!(!menu_is_active(&reedline), closes, "inserting {typed:?}");
    }

    /// Left unset, a menu still lives for the rest of the line.
    #[rstest]
    #[case::space(' ')]
    #[case::statement_end(';')]
    fn a_menu_without_word_chars_outlives_the_word(#[case] typed: char) {
        let mut reedline = engine_with_active_menu(false, false);
        insert(&mut reedline, typed);
        assert!(menu_is_active(&reedline), "inserting {typed:?}");
    }

    /// A persistent menu is persistent: the word ending does not close it.
    #[test]
    fn a_persistent_menu_survives_the_end_of_the_word() {
        let mut reedline = engine_with_word_bounded_menu("_.", true);
        insert(&mut reedline, ';');
        assert!(menu_is_active(&reedline));
    }

    /// Only typing ends a word. Text arriving whole — a paste, a macro — is
    /// not the user walking off the end of the completion.
    #[test]
    fn inserted_text_does_not_end_the_word() {
        let mut reedline = engine_with_word_bounded_menu("_.", false);
        reedline
            .handle_event(
                &DefaultPrompt::default(),
                ReedlineEvent::Edit(vec![EditCommand::InsertString(String::from("is; "))]),
            )
            .unwrap();
        assert!(menu_is_active(&reedline));
    }

    /// A menu that filters on whole command lines rather than a word — the
    /// history menu `examples/demo.rs` pairs with the completion menu — has no
    /// word to end, and is left alone while its neighbour closes.
    #[test]
    fn a_menu_without_word_chars_is_left_alone() {
        let mut reedline = Reedline::create()
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(
                ColumnarMenu::default()
                    .with_name("completion_menu")
                    .with_word_chars("_."),
            )))
            .with_menu(ReedlineMenu::HistoryMenu(Box::new(
                ListMenu::default().with_name("history_menu"),
            )));
        let prompt = DefaultPrompt::default();

        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("git"))]);
        reedline
            .handle_event(&prompt, ReedlineEvent::Menu(String::from("history_menu")))
            .unwrap();
        assert!(menu_is_active(&reedline));

        insert(&mut reedline, ' ');

        assert!(
            menu_is_active(&reedline),
            "a history search is a line, not a word"
        );
    }

    /// The space that ends a word also triggers abbreviation expansion, which
    /// returns out of the edit before the menu is looked at again. The word
    /// ends first, so the menu does not outlive the expansion.
    #[test]
    fn an_abbreviation_expanded_on_the_space_still_ends_the_word() {
        let mut reedline = engine_with_word_bounded_menu("_.", false)
            .with_abbreviations(HashMap::from([(String::from("th"), String::from("there"))]));

        insert(&mut reedline, ' ');

        assert_eq!(reedline.editor.get_buffer(), "there ");
        assert!(!menu_is_active(&reedline), "the space ended the word");
    }

    /// A completer that counts how often it is asked.
    struct CountingCompleter {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Completer for CountingCompleter {
        fn complete(&mut self, _line: &str, _pos: usize) -> CompletionResult {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            CompletionResult::fresh(Vec::new())
        }
    }

    /// The character that ends the word closes the menu before anything asks
    /// the completer to refilter it: the answer would be thrown away.
    #[test]
    fn the_completer_is_not_asked_about_a_word_that_has_ended() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let calls = Arc::new(AtomicUsize::new(0));
        let completion_menu = ReedlineMenu::EngineCompleter(Box::new(
            ColumnarMenu::default()
                .with_name("completion_menu")
                .with_word_chars("_."),
        ));
        let mut reedline = Reedline::create()
            .with_completer(Box::new(CountingCompleter {
                calls: Arc::clone(&calls),
            }))
            .with_menu(completion_menu)
            .with_quick_completions(true);
        let prompt = DefaultPrompt::default();

        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("th"))]);
        reedline
            .handle_event(
                &prompt,
                ReedlineEvent::Menu(String::from("completion_menu")),
            )
            .unwrap();
        calls.store(0, Ordering::Relaxed);

        insert(&mut reedline, ' ');

        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(!menu_is_active(&reedline));
    }

    /// Typed fast enough, the rest of a statement arrives as one `Edit` of
    /// several `InsertChar`s. The word still ends inside it.
    #[test]
    fn a_word_ends_inside_a_burst_of_typing() {
        let mut reedline = engine_with_word_bounded_menu("_.", false);

        reedline
            .handle_event(
                &DefaultPrompt::default(),
                ReedlineEvent::Edit(vec![
                    EditCommand::InsertChar('i'),
                    EditCommand::InsertChar('s'),
                    EditCommand::InsertChar(';'),
                    EditCommand::InsertChar(' '),
                ]),
            )
            .unwrap();

        assert!(!menu_is_active(&reedline), "the ';' ended the word");
    }

    /// A completer that always has something to offer, the way a grammar-driven
    /// SQL completer suggests next-statement keywords after a ';'. A menu fed by
    /// one of these is never empty, so nothing but the end of the word takes its
    /// claim on `Enter` away.
    struct AlwaysSuggests;

    impl Completer for AlwaysSuggests {
        fn complete(&mut self, _line: &str, pos: usize) -> CompletionResult {
            CompletionResult::fresh(vec![Suggestion {
                value: String::from("table"),
                span: Span {
                    start: pos,
                    end: pos,
                },
                ..Default::default()
            }])
        }
    }

    /// The report this comes from, byte for byte: `show tab`, Tab to open the
    /// menu, then `les;` and Enter. The ';' ends the word, so Enter runs the
    /// statement instead of appending the highlighted "table" to it.
    #[test]
    fn the_end_of_a_word_returns_enter_to_the_line() {
        let completion_menu = ReedlineMenu::EngineCompleter(Box::new(
            ColumnarMenu::default()
                .with_name("completion_menu")
                .with_word_chars("_."),
        ));
        let mut reedline = Reedline::create()
            .with_completer(Box::new(AlwaysSuggests))
            .with_menu(completion_menu);
        reedline.painter.force_prompt_anchored_for_test(0);
        let prompt = DefaultPrompt::default();

        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("show tab"))]);
        reedline
            .handle_event(
                &prompt,
                ReedlineEvent::Menu(String::from("completion_menu")),
            )
            .unwrap();
        assert!(menu_is_active(&reedline));

        for c in "les;".chars() {
            insert(&mut reedline, c);
        }
        assert!(!menu_is_active(&reedline), "';' ends the word");

        let status = reedline
            .handle_event(&prompt, ReedlineEvent::Enter)
            .unwrap();
        assert!(
            matches!(status, EventStatus::Exits(Signal::Success(ref s)) if s == "show tables;"),
            "the statement runs with no stray word appended"
        );
    }

    /// Engine with a completion menu open over "th" and partial completions on, so
    /// `MenuNext` reaches the completer through `can_partially_complete`.
    fn engine_with_partial_completion_menu() -> Reedline {
        engine_with_partial_menu_over(&["this", "that"], "th", Box::<crate::Emacs>::default())
    }

    /// Engine in `edit_mode` with a completion menu over `words` opened on `typed`,
    /// partial completions on.
    fn engine_with_partial_menu_over(
        words: &[&str],
        typed: &str,
        edit_mode: Box<dyn EditMode>,
    ) -> Reedline {
        let completer = Box::new(DefaultCompleter::new_with_wordlen(
            words.iter().map(|word| word.to_string()).collect(),
            1,
        ));
        let completion_menu = ReedlineMenu::EngineCompleter(Box::new(
            ColumnarMenu::default().with_name("completion_menu"),
        ));
        let mut reedline = Reedline::create()
            .with_edit_mode(edit_mode)
            .with_completer(completer)
            .with_menu(completion_menu)
            .with_partial_completions(true);

        reedline.run_edit_commands(&[EditCommand::InsertString(typed.into())]);
        send(
            &mut reedline,
            ReedlineEvent::Menu(String::from("completion_menu")),
        );
        assert!(menu_is_active(&reedline), "setup");
        reedline
    }

    // The shared prefix moves the cursor on, here into the next argument.
    // Opening the menu should still offer the original values until the line
    // is edited, also when one value is the prefix itself or the only one,
    // and without asking the completer again for the line the prefix made.
    #[rstest]
    #[case::columnar(ColumnarMenu::default().with_name("choices"))]
    #[case::ide(crate::IdeMenu::default().with_name("choices"))]
    fn partial_completion_keeps_choices(
        #[case] menu: impl crate::Menu + 'static,
        #[values(false, true)] quick: bool,
        // The values for `foo `, the line after the prefix, and the line
        // after the menu's next value is taken.
        #[values(
            (&["a b", "a c"][..], "foo a ", "foo a c"),
            (&["a b", "a b c"][..], "foo a b", "foo a b c"),
            (&["a b"][..], "foo a b", "foo a b")
        )]
        (values, prefixed, taken): (&'static [&'static str], &str, &str),
    ) {
        use std::sync::{Arc, Mutex};

        struct ContextCompleter(Arc<Mutex<Vec<String>>>, &'static [&'static str]);

        impl Completer for ContextCompleter {
            fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
                self.0.lock().unwrap().push(line.to_owned());
                // Any other line is the next argument, which the values of
                // `foo ` must not be swapped for.
                let candidates: &[&str] = match line {
                    "foo " => self.1,
                    _ => &["file.txt"],
                };
                CompletionResult::fresh(
                    candidates
                        .iter()
                        .map(|value| Suggestion {
                            value: (*value).to_owned(),
                            span: Span::new(pos, pos),
                            ..Default::default()
                        })
                        .collect::<Vec<_>>(),
                )
            }
        }

        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut reedline = Reedline::create()
            .with_completer(Box::new(ContextCompleter(Arc::clone(&calls), values)))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(menu)))
            .with_partial_completions(true)
            .with_quick_completions(quick);
        reedline.painter = Painter::new(W::screen(60, 10));
        reedline.painter.handle_resize(60, 10);
        reedline.painter.force_prompt_anchored_for_test(0);
        let prompt = DefaultPrompt::default();
        reedline.run_edit_commands(&[EditCommand::InsertString("foo ".into())]);

        reedline
            .handle_event(&prompt, ReedlineEvent::Menu("choices".into()))
            .unwrap();
        reedline.repaint(&prompt).unwrap();
        assert_eq!(reedline.editor.get_buffer(), prefixed);
        assert_eq!(*calls.lock().unwrap(), ["foo "]);
        // Quick completions take a lone value and close the menu.
        let menu_open = reedline.menus.iter().any(|menu| menu.is_active());
        assert_eq!(menu_open, !(quick && values.len() == 1));
        if !menu_open {
            return;
        }

        reedline
            .handle_event(&prompt, ReedlineEvent::MenuNext)
            .unwrap();
        reedline.repaint(&prompt).unwrap();
        assert_eq!(*calls.lock().unwrap(), ["foo "]);
        // The next press takes a lone value and closes the menu itself.
        if values.len() > 1 {
            reedline
                .handle_event(&prompt, ReedlineEvent::Enter)
                .unwrap();
        }
        assert!(!reedline.menus.iter().any(|menu| menu.is_active()));
        assert_eq!(reedline.editor.get_buffer(), taken);
    }

    fn send_edit(reedline: &mut Reedline, command: EditCommand) {
        reedline
            .handle_event(
                &DefaultPrompt::default(),
                ReedlineEvent::Edit(vec![command]),
            )
            .unwrap();
    }

    #[rstest]
    #[case::up_at_first_line(
        EditCommand::MoveLineUp { select: false },
        0,
        "!a\nb",
        1
    )]
    #[case::up_from_second_line(
        EditCommand::MoveLineUp { select: false },
        3,
        "a\nb",
        1
    )]
    #[case::down_at_last_line(
        EditCommand::MoveLineDown { select: false },
        3,
        "a\nb!",
        4
    )]
    #[case::down_from_first_line(
        EditCommand::MoveLineDown { select: false },
        0,
        "a\nb",
        2
    )]
    #[case::left_at_buffer_start(EditCommand::MoveLeft { select: false }, 0, "!a\nb", 1)]
    #[case::right_from_buffer_start(EditCommand::MoveRight { select: false }, 0, "a\nb", 1)]
    #[case::line_start_at_line_start(
        EditCommand::MoveToLineStart { select: false },
        2,
        "a\n!b",
        3
    )]
    #[case::line_end_from_line_start(
        EditCommand::MoveToLineEnd { select: false },
        0,
        "a\nb",
        1
    )]
    #[case::extend_missing_find(
        EditCommand::Extend(MotionTarget::Find {
            ch: 'z',
            direction: Direction::Forward,
            stop: FindStop::On,
        }),
        0,
        "!a\nb",
        1
    )]
    fn until_found_move_status(
        #[case] command: EditCommand,
        #[case] start: usize,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: usize,
    ) {
        let mut reedline = Reedline::create();
        reedline.run_edit_commands(&[
            EditCommand::InsertString("a\nb".into()),
            EditCommand::MoveToPosition {
                position: start,
                select: false,
            },
        ]);

        let status = send(
            &mut reedline,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Edit(vec![command]),
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('!')]),
            ]),
        );

        assert!(matches!(status, EventStatus::Handled));
        assert_eq!(reedline.current_buffer_contents(), expected_buffer);
        assert_eq!(reedline.editor.insertion_point(), expected_cursor);
    }

    #[rstest]
    #[case(ReedlineEvent::Left, 0, "!a", 1)]
    #[case(ReedlineEvent::Left, 1, "a", 0)]
    #[case(ReedlineEvent::Right, 0, "a", 1)]
    #[case(ReedlineEvent::Right, 1, "a!", 2)]
    #[case(ReedlineEvent::ToStart, 0, "!a", 1)]
    #[case(ReedlineEvent::ToStart, 1, "a", 0)]
    #[case(ReedlineEvent::ToEnd, 0, "a", 1)]
    #[case(ReedlineEvent::ToEnd, 1, "a!", 2)]
    fn until_found_horizontal_alias_status(
        #[case] event: ReedlineEvent,
        #[case] start: usize,
        #[case] expected: &str,
        #[case] expected_cursor: usize,
    ) {
        let mut reedline = Reedline::create();
        reedline.run_edit_commands(&[
            EditCommand::InsertChar('a'),
            EditCommand::MoveToPosition {
                position: start,
                select: false,
            },
        ]);
        let status = send(
            &mut reedline,
            ReedlineEvent::UntilFound(vec![
                event,
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('!')]),
            ]),
        );
        assert!(matches!(status, EventStatus::Handled));
        assert_eq!(reedline.current_buffer_contents(), expected);
        assert_eq!(reedline.editor.insertion_point(), expected_cursor);
    }

    #[rstest]
    #[case(ReedlineEvent::ToStart, 0)]
    #[case(ReedlineEvent::ToEnd, 3)]
    fn buffer_edge_alias_preserves_history_traversal(
        #[case] event: ReedlineEvent,
        #[case] destination: usize,
        #[values(0, 3)] start: usize,
    ) {
        let mut reedline = Reedline::create();
        reedline
            .history
            .save(HistoryItem::from_command_line("abc"))
            .unwrap();
        reedline.previous_history().unwrap();
        reedline.editor.line_buffer_mut().set_insertion_point(start);

        let status = send(&mut reedline, event);

        assert_eq!(matches!(status, EventStatus::Handled), start != destination);
        assert_eq!(reedline.editor.insertion_point(), destination);
        assert_eq!(reedline.input_mode, InputMode::HistoryTraversal);
    }

    #[rstest]
    #[case(ReedlineEvent::ToStart)]
    #[case(ReedlineEvent::ToEnd)]
    fn buffer_edge_alias_preserves_redo(
        #[case] event: ReedlineEvent,
        #[values(0, 3)] start: usize,
    ) {
        let mut reedline = Reedline::create();
        reedline.run_edit_commands(&[
            EditCommand::InsertString("abc".into()),
            EditCommand::InsertString("x".into()),
            EditCommand::Undo,
        ]);
        assert_eq!(reedline.current_buffer_contents(), "abc");
        reedline.editor.line_buffer_mut().set_insertion_point(start);

        send(&mut reedline, event);
        reedline.run_edit_commands(&[EditCommand::Redo]);

        assert_eq!(reedline.current_buffer_contents(), "abcx");
    }

    #[rstest]
    #[case(ReedlineEvent::ToStart, 1, 0)]
    #[case(ReedlineEvent::ToEnd, 0, 1)]
    fn buffer_edge_alias_clearing_selection_is_handled(
        #[case] event: ReedlineEvent,
        #[case] anchor: usize,
        #[case] head: usize,
    ) {
        let mut reedline = Reedline::create();
        reedline.run_edit_commands(&[
            EditCommand::InsertChar('a'),
            EditCommand::MoveToPosition {
                position: anchor,
                select: false,
            },
            EditCommand::MoveToPosition {
                position: head,
                select: true,
            },
        ]);

        assert!(matches!(send(&mut reedline, event), EventStatus::Handled));
        assert_eq!(reedline.editor.insertion_point(), head);
        assert_eq!(reedline.editor.get_selection(), None);
    }

    #[rstest]
    #[case(EditCommand::MoveLeft { select: false })]
    #[case(EditCommand::MoveLineUp { select: false })]
    #[case(EditCommand::MoveLineDown { select: false })]
    fn until_found_noop_move_preserves_redo(#[case] command: EditCommand) {
        let mut reedline = Reedline::create();
        reedline.run_edit_commands(&[EditCommand::InsertString("abc".into()), EditCommand::Undo]);
        assert_eq!(reedline.current_buffer_contents(), "");

        let status = send(
            &mut reedline,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Edit(vec![command]),
                ReedlineEvent::Edit(vec![EditCommand::Redo]),
            ]),
        );

        assert!(matches!(status, EventStatus::Handled));
        assert_eq!(reedline.current_buffer_contents(), "abc");
    }

    #[test]
    fn until_found_noop_move_preserves_history_traversal() {
        let mut reedline = Reedline::create();
        for entry in ["first", "second"] {
            reedline
                .history
                .save(HistoryItem::from_command_line(entry))
                .unwrap();
        }

        for (command, fallback, expected) in [
            (
                EditCommand::MoveLineUp { select: false },
                ReedlineEvent::PreviousHistory,
                ["second", "first"],
            ),
            (
                EditCommand::MoveLineDown { select: false },
                ReedlineEvent::NextHistory,
                ["second", ""],
            ),
        ] {
            for buffer in expected {
                let status = send(
                    &mut reedline,
                    ReedlineEvent::UntilFound(vec![
                        ReedlineEvent::Edit(vec![command.clone()]),
                        fallback.clone(),
                    ]),
                );
                assert!(matches!(status, EventStatus::Handled));
                assert_eq!(reedline.current_buffer_contents(), buffer);
            }
        }
    }

    fn history_jump_engine() -> Reedline {
        let mut reedline = Reedline::create();
        for entry in ["echo hi", "git status", "ls", "git log"] {
            reedline
                .history
                .save(HistoryItem::from_command_line(entry))
                .unwrap();
        }
        reedline
    }

    #[test]
    fn first_history_jumps_to_the_oldest_entry() {
        let mut reedline = history_jump_engine();

        assert!(matches!(
            send(&mut reedline, ReedlineEvent::FirstHistory),
            EventStatus::Handled
        ));
        assert_eq!(reedline.current_buffer_contents(), "echo hi");
        assert!(matches!(
            send(&mut reedline, ReedlineEvent::FirstHistory),
            EventStatus::Inapplicable
        ));
        assert_eq!(reedline.current_buffer_contents(), "echo hi");

        send(&mut reedline, ReedlineEvent::NextHistory);
        assert_eq!(reedline.current_buffer_contents(), "git status");
    }

    #[test]
    fn first_history_honors_the_typed_prefix_and_leave_history_restores_it() {
        let mut reedline = history_jump_engine();
        reedline.run_edit_commands(&[EditCommand::InsertString("git".into())]);

        send(&mut reedline, ReedlineEvent::FirstHistory);
        assert_eq!(reedline.current_buffer_contents(), "git status");

        assert!(matches!(
            send(&mut reedline, ReedlineEvent::LeaveHistory),
            EventStatus::Handled
        ));
        assert_eq!(reedline.current_buffer_contents(), "git");
        assert!(matches!(
            send(&mut reedline, ReedlineEvent::LeaveHistory),
            EventStatus::Inapplicable
        ));
    }

    #[test]
    fn leave_history_restores_the_draft_after_walking_back() {
        let mut reedline = history_jump_engine();
        reedline.run_edit_commands(&[
            EditCommand::InsertString("draft".into()),
            EditCommand::MoveToStart { select: false },
        ]);

        send(&mut reedline, ReedlineEvent::PreviousHistory);
        send(&mut reedline, ReedlineEvent::PreviousHistory);
        assert_eq!(reedline.current_buffer_contents(), "ls");

        send(&mut reedline, ReedlineEvent::LeaveHistory);
        assert_eq!(reedline.current_buffer_contents(), "draft");
    }

    #[test]
    fn page_keys_jump_through_history_without_a_menu() {
        let keybindings = crate::default_emacs_keybindings();
        let page_up = keybindings
            .find_binding(KeyModifiers::NONE, KeyCode::PageUp)
            .unwrap();
        let page_down = keybindings
            .find_binding(KeyModifiers::NONE, KeyCode::PageDown)
            .unwrap();
        let mut reedline = history_jump_engine();
        reedline.run_edit_commands(&[EditCommand::InsertString("git".into())]);

        send(&mut reedline, page_up);
        assert_eq!(reedline.current_buffer_contents(), "git status");
        send(&mut reedline, page_down);
        assert_eq!(reedline.current_buffer_contents(), "git");
    }

    #[test]
    fn first_history_without_a_match_leaves_the_line_alone() {
        let mut reedline = history_jump_engine();
        reedline.run_edit_commands(&[EditCommand::InsertString("zzz".into())]);

        assert!(matches!(
            send(&mut reedline, ReedlineEvent::FirstHistory),
            EventStatus::Inapplicable
        ));
        assert_eq!(reedline.current_buffer_contents(), "zzz");
        assert!(matches!(
            send(&mut reedline, ReedlineEvent::LeaveHistory),
            EventStatus::Inapplicable
        ));
    }

    #[test]
    fn until_found_noop_move_that_clears_selection_is_applied() {
        let mut reedline = Reedline::create();
        reedline.run_edit_commands(&[
            EditCommand::InsertString("a\nb".into()),
            EditCommand::MoveToPosition {
                position: 1,
                select: false,
            },
            EditCommand::MoveToStart { select: true },
        ]);

        send(
            &mut reedline,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Edit(vec![EditCommand::MoveLineUp { select: false }]),
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('!')]),
            ]),
        );

        assert_eq!(reedline.current_buffer_contents(), "a\nb");
        assert_eq!(reedline.editor.insertion_point(), 0);
        assert_eq!(reedline.editor.get_selection(), None);
    }

    #[rstest]
    #[case::local_without_selection(EditCommand::CopySelection, false)]
    #[case::local_with_selection(EditCommand::CopySelection, true)]
    #[cfg_attr(
        feature = "system_clipboard",
        case::system_without_selection(EditCommand::CopySelectionSystem, false)
    )]
    #[cfg_attr(
        feature = "system_clipboard",
        case::system_with_selection(EditCommand::CopySelectionSystem, true)
    )]
    fn until_found_copy_selection_status(
        #[case] command: EditCommand,
        #[case] with_selection: bool,
    ) {
        let mut reedline = seam_engine(Box::<crate::Emacs>::default());
        let mut setup = vec![EditCommand::InsertString("abc".into())];

        if with_selection {
            setup.extend([
                EditCommand::MoveToStart { select: false },
                EditCommand::MoveRight { select: true },
            ]);
        }

        reedline.run_edit_commands(&setup);

        let status = send(
            &mut reedline,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Edit(vec![command]),
                ReedlineEvent::CtrlC,
            ]),
        );

        if with_selection {
            assert!(matches!(status, EventStatus::Handled));
        } else {
            assert!(matches!(status, EventStatus::Exits(Signal::CtrlC(_))));
        }
    }

    #[test]
    fn edit_status_is_applied_when_any_command_applies() {
        let mut reedline = Reedline::create();

        let status = send(
            &mut reedline,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Edit(vec![
                    EditCommand::InsertString("abc".into()),
                    EditCommand::CopySelection,
                ]),
                ReedlineEvent::CtrlC,
            ]),
        );

        assert!(matches!(status, EventStatus::Handled));
        assert_eq!(reedline.current_buffer_contents(), "abc");
    }

    #[rstest]
    #[case(false, false)]
    #[case(false, true)]
    #[case(true, false)]
    #[case(true, true)]
    fn test_menu_persistence_while_erasing(#[case] quick: bool, #[case] persistent: bool) {
        let mut reedline = engine_with_active_menu(quick, persistent);

        // quick completions close the menu on any backspace unless menus are persistent
        send_edit(&mut reedline, EditCommand::Backspace);
        assert_eq!(reedline.current_buffer_contents(), "t");
        assert_eq!(menu_is_active(&reedline), persistent || !quick);

        // emptying the buffer closes the menu unless menus are persistent
        send_edit(&mut reedline, EditCommand::Backspace);
        assert!(reedline.current_buffer_contents().is_empty());
        assert_eq!(menu_is_active(&reedline), persistent);
    }

    #[rstest]
    #[case(EditCommand::BackspaceWord)]
    #[case(EditCommand::MoveToLineStart { select: false })]
    fn test_menu_persistence_covers_all_quick_dismissal_commands(#[case] command: EditCommand) {
        for persistent in [false, true] {
            let mut reedline = engine_with_active_menu(true, persistent);
            send_edit(&mut reedline, command.clone());
            assert_eq!(menu_is_active(&reedline), persistent);
        }
    }

    #[rstest]
    #[case(EditCommand::MoveToLineStart { select: false }, true)]
    #[case(EditCommand::MoveLeft { select: false }, false)]
    #[case(EditCommand::MoveLineUp { select: false }, false)]
    #[case(EditCommand::MoveLineDown { select: false }, false)]
    fn noop_moves_only_dismiss_eligible_quick_menus(
        #[case] command: EditCommand,
        #[case] can_dismiss: bool,
        #[values(false, true)] quick: bool,
        #[values(false, true)] persistent: bool,
    ) {
        let mut reedline = engine_with_active_menu(quick, persistent);
        reedline.run_edit_commands(&[EditCommand::MoveToLineStart { select: false }]);
        assert!(menu_is_active(&reedline));

        let status = send(&mut reedline, ReedlineEvent::Edit(vec![command]));

        let dismissed = can_dismiss && quick && !persistent;
        assert_eq!(menu_is_active(&reedline), !dismissed);
        assert_eq!(matches!(status, EventStatus::Handled), dismissed);
        assert_eq!(reedline.current_buffer_contents(), "th");
        assert_eq!(reedline.editor.insertion_point(), 0);
    }

    fn send(reedline: &mut Reedline, event: ReedlineEvent) -> EventStatus {
        reedline
            .handle_event(&DefaultPrompt::default(), event)
            .unwrap()
    }

    #[test]
    fn ctrl_c_hands_back_the_buffer_and_clears_it() {
        let mut reedline = seam_engine(Box::<crate::Emacs>::default());
        reedline.run_edit_commands(&[EditCommand::InsertString("half typed".into())]);

        let status = send(&mut reedline, ReedlineEvent::CtrlC);

        let EventStatus::Exits(Signal::CtrlC(buffer)) = status else {
            panic!("Ctrl+C did not exit with CtrlC");
        };
        assert_eq!(buffer, "half typed");
        assert_eq!(reedline.current_buffer_contents(), "");
        assert_eq!(reedline.prompt_edit_mode(), PromptEditMode::Emacs);
    }

    /// `Ctrl+C` in modal edit modes (`Vi` / `Helix`) leaves the next prompt in
    /// insert mode, consistent with submitting a line with `Enter`.
    #[rstest]
    #[case::vi_insert(false, &[], PromptEditMode::Vi(PromptViMode::Insert), PromptEditMode::Vi(PromptViMode::Insert))]
    #[case::vi_normal(false, &[key(KeyCode::Esc)], PromptEditMode::Vi(PromptViMode::Normal), PromptEditMode::Vi(PromptViMode::Insert))]
    #[case::vi_visual(false, &[key(KeyCode::Esc), ch('v')], PromptEditMode::Vi(PromptViMode::Visual), PromptEditMode::Vi(PromptViMode::Insert))]
    #[case::helix_insert(true, &[], PromptEditMode::Helix(PromptHelixMode::Insert), PromptEditMode::Helix(PromptHelixMode::Insert))]
    #[case::helix_normal(true, &[key(KeyCode::Esc)], PromptEditMode::Helix(PromptHelixMode::Normal), PromptEditMode::Helix(PromptHelixMode::Insert))]
    #[case::helix_select(true, &[key(KeyCode::Esc), ch('v')], PromptEditMode::Helix(PromptHelixMode::Select), PromptEditMode::Helix(PromptHelixMode::Insert))]
    fn ctrl_c_in_modal_edit_mode_resets_to_insert(
        #[case] helix: bool,
        #[case] enter_mode: &[KeyEvent],
        #[case] before_mode: PromptEditMode,
        #[case] after_mode: PromptEditMode,
    ) {
        let edit_mode: Box<dyn EditMode> = if helix {
            Box::<crate::Helix>::default()
        } else {
            Box::<crate::Vi>::default()
        };
        let mut reedline = seam_engine(edit_mode);
        type_each(&mut reedline, &[ch('s'), ch('h')]);
        type_each(&mut reedline, enter_mode);
        assert_eq!(reedline.prompt_edit_mode(), before_mode);

        let signal = drive_until_signal(
            &mut reedline,
            &[KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)],
        );
        assert!(matches!(signal, Some(Signal::CtrlC(ref b)) if b == "sh"));
        assert_eq!(reedline.current_buffer_contents(), "");
        assert_eq!(reedline.prompt_edit_mode(), after_mode);
        assert!(!reedline.editor.policy_unsettled());

        // The next prompt accepts typed characters immediately in Insert mode.
        drive(&mut reedline, &[ch('x')]);
        assert_eq!(reedline.current_buffer_contents(), "x");
    }

    #[rstest]
    #[case::vi_delete(
        false,
        'd',
        PromptEditMode::Vi(PromptViMode::Normal),
        PromptEditMode::Vi(PromptViMode::Insert)
    )]
    #[case::vi_change(
        false,
        'c',
        PromptEditMode::Vi(PromptViMode::Normal),
        PromptEditMode::Vi(PromptViMode::Insert)
    )]
    #[case::vi_find(
        false,
        'f',
        PromptEditMode::Vi(PromptViMode::Normal),
        PromptEditMode::Vi(PromptViMode::Insert)
    )]
    #[case::helix_goto(
        true,
        'g',
        PromptEditMode::Helix(PromptHelixMode::Normal),
        PromptEditMode::Helix(PromptHelixMode::Insert)
    )]
    #[case::helix_find(
        true,
        'f',
        PromptEditMode::Helix(PromptHelixMode::Normal),
        PromptEditMode::Helix(PromptHelixMode::Insert)
    )]
    fn ctrl_c_with_pending_sequence_resets_to_insert_and_clears_sequence(
        #[case] helix: bool,
        #[case] pending: char,
        #[case] before_mode: PromptEditMode,
        #[case] after_mode: PromptEditMode,
    ) {
        let edit_mode: Box<dyn EditMode> = if helix {
            Box::<crate::Helix>::default()
        } else {
            Box::<crate::Vi>::default()
        };
        let mut reedline = seam_engine(edit_mode);
        type_each(
            &mut reedline,
            &[ch('h'), ch('i'), key(KeyCode::Esc), ch(pending)],
        );
        assert_eq!(reedline.prompt_edit_mode(), before_mode);

        let signal = drive_until_signal(
            &mut reedline,
            &[KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)],
        );
        assert!(matches!(signal, Some(Signal::CtrlC(ref b)) if b == "hi"));
        assert_eq!(reedline.current_buffer_contents(), "");
        assert_eq!(reedline.prompt_edit_mode(), after_mode);

        // No stale operator/motion survives into the next prompt.
        type_each(
            &mut reedline,
            &[ch('a'), ch('b'), key(KeyCode::Esc), ch('w')],
        );
        assert_eq!(reedline.current_buffer_contents(), "ab");
    }

    #[test]
    fn ctrl_c_does_not_swap_custom_edit_mode_to_standby_vi() {
        struct CustomViNormal;
        impl EditMode for CustomViNormal {
            fn parse_event(&mut self, _event: ReedlineRawEvent) -> ReedlineEvent {
                ReedlineEvent::None
            }
            fn edit_mode(&self) -> PromptEditMode {
                PromptEditMode::Vi(PromptViMode::Normal)
            }
        }

        let mut reedline = seam_engine(Box::new(CustomViNormal))
            .with_additional_edit_mode(Box::<crate::Vi>::default());
        let status = send(&mut reedline, ReedlineEvent::CtrlC);
        assert!(matches!(status, EventStatus::Exits(Signal::CtrlC(_))));
        assert_eq!(
            reedline.prompt_edit_mode(),
            PromptEditMode::Vi(PromptViMode::Normal)
        );
    }

    #[test]
    fn ctrl_c_in_history_search_hands_back_the_line_not_the_query() {
        let mut reedline = engine_in_history_search(Box::<crate::Emacs>::default());

        let status = send(&mut reedline, ReedlineEvent::CtrlC);

        let EventStatus::Exits(Signal::CtrlC(buffer)) = status else {
            panic!("Ctrl+C did not exit with CtrlC");
        };
        assert_eq!(buffer, "the line");
        assert_eq!(reedline.current_buffer_contents(), "");
    }

    /// An engine searching its history for `q`, over the buffer `the line`
    fn engine_in_history_search(edit_mode: Box<dyn EditMode>) -> Reedline {
        let mut reedline = Reedline::create().with_edit_mode(edit_mode);
        reedline.painter.force_prompt_anchored_for_test(0);
        reedline.run_edit_commands(&[EditCommand::InsertString("the line".into())]);
        send(&mut reedline, ReedlineEvent::SearchHistory);
        send(
            &mut reedline,
            ReedlineEvent::Edit(vec![EditCommand::InsertChar('q')]),
        );
        assert_eq!(reedline.input_mode, InputMode::HistorySearch, "setup");
        reedline
    }

    /// vi and helix send `Esc` wrapped in a `Multiple`, since leaving insert
    /// mode takes more than the one event.
    #[rstest]
    #[case::emacs(Box::new(crate::Emacs::default()))]
    #[case::vi(Box::new(crate::Vi::default()))]
    #[case::helix(Box::new(crate::Helix::default()))]
    fn the_esc_key_leaves_history_search(#[case] edit_mode: Box<dyn EditMode>) {
        let mut reedline = engine_in_history_search(edit_mode);

        drive(&mut reedline, &[key(KeyCode::Esc)]);

        assert_eq!(reedline.input_mode, InputMode::Regular);
        assert_eq!(reedline.current_buffer_contents(), "the line");
    }

    /// Once an event in the list has left the search, the ones after it are
    /// meant for the line, as vi's step back onto the last character is.
    #[test]
    fn events_after_the_one_leaving_history_search_reach_the_editor() {
        let mut reedline = engine_in_history_search(Box::new(crate::Emacs::default()));

        let status = send(
            &mut reedline,
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Esc,
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('!')]),
            ]),
        );

        assert!(matches!(status, EventStatus::Handled));
        assert_eq!(reedline.input_mode, InputMode::Regular);
        assert_eq!(reedline.current_buffer_contents(), "the line!");
    }

    #[test]
    fn a_list_of_events_that_stays_in_history_search_edits_the_query() {
        let mut reedline = engine_in_history_search(Box::new(crate::Emacs::default()));

        send(
            &mut reedline,
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('r')]),
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('s')]),
            ]),
        );

        assert_eq!(reedline.input_mode, InputMode::HistorySearch);
        assert_eq!(
            reedline.history_cursor.get_navigation(),
            HistoryNavigationQuery::SubstringSearch("qrs".into())
        );
        assert_eq!(reedline.current_buffer_contents(), "the line");
    }

    /// vi and helix send `Enter` from normal mode behind an edit that tidies
    /// the line. That edit must not leave the search, or `Enter` reaches the
    /// line and submits what was there before the search.
    #[rstest]
    #[case::vi(Box::new(crate::Vi::default()))]
    #[case::helix(Box::new(crate::Helix::default()))]
    fn enter_in_normal_mode_takes_the_history_search_match(#[case] edit_mode: Box<dyn EditMode>) {
        let mut reedline = Reedline::create().with_edit_mode(edit_mode);
        reedline.painter.force_prompt_anchored_for_test(0);
        reedline
            .history
            .save(HistoryItem::from_command_line("echo found"))
            .unwrap();
        reedline.run_edit_commands(&[EditCommand::InsertString("the line".into())]);
        let ctrl_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);

        // `Esc` for normal mode, `Ctrl-r` to open the search and once more to
        // step onto the newest entry.
        let signal = drive_until_signal(
            &mut reedline,
            &[key(KeyCode::Esc), ctrl_r, ctrl_r, key(KeyCode::Enter)],
        );

        assert!(signal.is_none(), "submitted {signal:?}");
        assert_eq!(reedline.input_mode, InputMode::Regular);
        assert_eq!(reedline.current_buffer_contents(), "echo found");
    }

    /// A list of edits that mean nothing to the search is ignored as a whole.
    /// Leaving on the first would run the others on the line, so vi's `3x`
    /// would cut two characters of a line the search never showed.
    #[test]
    fn a_list_of_line_edits_does_not_leave_history_search() {
        let mut reedline = engine_in_history_search(Box::new(crate::Emacs::default()));

        let status = send(
            &mut reedline,
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![EditCommand::Clear]),
                ReedlineEvent::Edit(vec![EditCommand::InsertString("ls".into())]),
            ]),
        );

        assert!(matches!(status, EventStatus::Inapplicable));
        assert_eq!(reedline.input_mode, InputMode::HistorySearch);
        assert_eq!(reedline.current_buffer_contents(), "the line");
    }

    /// Engine with a completion menu opened over "th" by a completer that has no
    /// word starting with it, so the menu is active but holds no values.
    fn engine_with_empty_menu() -> Reedline {
        let completer = Box::new(DefaultCompleter::new_with_wordlen(
            vec![String::from("xylophone")],
            1,
        ));
        let completion_menu = ReedlineMenu::EngineCompleter(Box::new(
            ColumnarMenu::default().with_name("completion_menu"),
        ));
        let mut reedline = Reedline::create()
            .with_completer(completer)
            .with_menu(completion_menu)
            .with_quick_completions(true);

        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("th"))]);
        send(
            &mut reedline,
            ReedlineEvent::Menu(String::from("completion_menu")),
        );
        assert!(menu_is_active(&reedline), "setup");
        assert!(reedline.menus[0].get_values().is_empty(), "setup");
        reedline
    }

    #[test]
    fn menu_accept_splices_the_selection_and_closes_the_menu() {
        let mut reedline = engine_with_active_menu(true, false);

        let status = send(&mut reedline, ReedlineEvent::MenuAccept);

        assert!(matches!(status, EventStatus::Handled));
        assert_eq!(reedline.current_buffer_contents(), "that");
        assert!(!menu_is_active(&reedline));
    }

    /// A completion menu opened over `typed` with partial completions on, by a
    /// completer whose words share the prefix `fooba`.
    fn engine_with_partial_menu(typed: &str) -> Reedline {
        engine_with_partial_menu_in(typed, Box::<crate::Emacs>::default())
    }

    /// [`engine_with_partial_menu`] in `edit_mode`, anchored so keys can be
    /// driven through a paint.
    fn engine_with_partial_menu_in(typed: &str, edit_mode: Box<dyn EditMode>) -> Reedline {
        let mut reedline = engine_with_partial_menu_over(&["foobar", "foobaz"], typed, edit_mode);
        reedline.painter.force_prompt_anchored_for_test(0);
        reedline
    }

    #[test]
    fn menu_cancel_closes_the_menu_and_keeps_a_line_it_did_not_change() {
        let mut reedline = engine_with_active_menu(false, false);

        let status = send(&mut reedline, ReedlineEvent::MenuCancel);

        assert!(matches!(status, EventStatus::Handled));
        assert_eq!(reedline.current_buffer_contents(), "th");
        assert!(!menu_is_active(&reedline));
    }

    /// #767: `echo f` over `foobar` and `foobaz` splices in `fooba` as the menu
    /// opens, and a cancel gives back `echo f`.
    #[test]
    fn menu_cancel_puts_back_the_line_from_before_the_menu_spliced_into_it() {
        let mut reedline = engine_with_partial_menu("echo f");
        assert_eq!(reedline.current_buffer_contents(), "echo fooba", "setup");

        let status = send(&mut reedline, ReedlineEvent::MenuCancel);

        assert!(matches!(status, EventStatus::Handled));
        assert_eq!(reedline.current_buffer_contents(), "echo f");
        assert_eq!(reedline.current_insertion_point(), 6);
        assert!(!menu_is_active(&reedline));
    }

    #[test]
    fn menu_cancel_keeps_what_was_typed_with_the_menu_open() {
        let mut reedline = engine_with_partial_menu("echo f");
        send(
            &mut reedline,
            ReedlineEvent::Edit(vec![EditCommand::InsertChar('b')]),
        );
        assert_eq!(reedline.current_buffer_contents(), "echo foobab", "setup");

        send(&mut reedline, ReedlineEvent::MenuCancel);

        assert_eq!(reedline.current_buffer_contents(), "echo foobab");
    }

    /// #767: in vi insert mode the first `Esc` closes the menu and stays in
    /// insert, the second leaves for normal mode as before.
    #[rstest]
    #[case::vi(
        Box::<crate::Vi>::default(),
        PromptEditMode::Vi(PromptViMode::Insert),
        PromptEditMode::Vi(PromptViMode::Normal)
    )]
    #[case::helix(
        Box::<crate::Helix>::default(),
        PromptEditMode::Helix(PromptHelixMode::Insert),
        PromptEditMode::Helix(PromptHelixMode::Normal)
    )]
    fn insert_esc_closes_a_menu_before_it_leaves_insert_mode(
        #[case] edit_mode: Box<dyn EditMode>,
        #[case] insert: PromptEditMode,
        #[case] normal: PromptEditMode,
    ) {
        let mut reedline = engine_with_partial_menu_in("echo f", edit_mode);
        assert_eq!(reedline.edit_mode.edit_mode(), insert, "setup");

        drive_until_signal(&mut reedline, &[key(KeyCode::Esc)]);

        assert!(!menu_is_active(&reedline));
        assert_eq!(reedline.current_buffer_contents(), "echo f");
        assert_eq!(reedline.edit_mode.edit_mode(), insert);

        drive_until_signal(&mut reedline, &[key(KeyCode::Esc)]);

        assert_eq!(reedline.edit_mode.edit_mode(), normal);
    }

    #[test]
    fn emacs_ctrl_g_cancels_a_menu_and_redoes_without_one() {
        let ctrl_g = ctrl('g');
        let mut reedline = engine_with_partial_menu("echo f");

        drive_until_signal(&mut reedline, &[ctrl_g]);

        assert!(!menu_is_active(&reedline));
        assert_eq!(reedline.current_buffer_contents(), "echo f");

        let ctrl_z = ctrl('z');
        drive_until_signal(&mut reedline, &[ctrl_z]);
        let undone = reedline.current_buffer_contents().to_string();
        assert_ne!(undone, "echo f", "setup: the undo changed the line");

        drive_until_signal(&mut reedline, &[ctrl_g]);

        assert_eq!(reedline.current_buffer_contents(), "echo f");
    }

    #[test]
    fn menu_cancel_without_an_open_menu_falls_through_until_found() {
        let mut reedline = Reedline::create();
        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("th"))]);

        let status = send(
            &mut reedline,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::MenuCancel,
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('x')]),
            ]),
        );

        assert!(matches!(status, EventStatus::Handled));
        assert_eq!(reedline.current_buffer_contents(), "thx");
    }

    #[test]
    fn menu_accept_without_an_open_menu_is_inapplicable() {
        let mut reedline = Reedline::create();
        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("th"))]);

        let status = send(&mut reedline, ReedlineEvent::MenuAccept);

        assert!(matches!(status, EventStatus::Inapplicable));
        assert_eq!(reedline.current_buffer_contents(), "th");
    }

    /// Engine with a completion menu built `with_preselect(false)` opened over
    /// "th", holding several values.
    fn engine_with_unpreselected_menu() -> Reedline {
        engine_with_unpreselected_menu_over("th")
    }

    /// The same menu opened at the end of `line`, which has to end in "th".
    fn engine_with_unpreselected_menu_over(line: &str) -> Reedline {
        let completer = Box::new(DefaultCompleter::new_with_wordlen(
            vec![
                String::from("that"),
                String::from("this"),
                String::from("there"),
            ],
            1,
        ));
        let completion_menu = ReedlineMenu::EngineCompleter(Box::new(
            ColumnarMenu::default()
                .with_name("completion_menu")
                .with_preselect(false),
        ));
        let mut reedline = Reedline::create()
            .with_completer(completer)
            .with_menu(completion_menu)
            .with_quick_completions(true);

        reedline.run_edit_commands(&[EditCommand::InsertString(String::from(line))]);
        send(
            &mut reedline,
            ReedlineEvent::Menu(String::from("completion_menu")),
        );
        assert!(menu_is_active(&reedline), "setup");
        assert!(reedline.menus[0].get_values().len() > 1, "setup");
        reedline
    }

    /// An unfinished line gets a newline from Enter instead of being run. The
    /// menu with nothing chosen closes all the same, since the cursor has left
    /// the word it was opened for.
    #[rstest]
    #[case::enter(ReedlineEvent::Enter)]
    #[case::submit_or_newline(ReedlineEvent::SubmitOrNewline)]
    fn unpreselected_menu_closes_when_enter_breaks_an_unfinished_line(
        #[case] event: ReedlineEvent,
    ) {
        let mut reedline = engine_with_unpreselected_menu_over("( th")
            .with_validator(Box::new(crate::DefaultValidator));

        let status = send(&mut reedline, event);

        assert!(matches!(status, EventStatus::Handled), "{status:?}");
        assert_eq!(reedline.current_buffer_contents(), "( th\n");
        assert!(!menu_is_active(&reedline));
    }

    // Enter goes through `MenuAccept`, so declining it submits the line as typed.
    #[test]
    fn unpreselected_menu_declines_the_accept_until_an_entry_is_chosen() {
        let mut reedline = engine_with_unpreselected_menu();

        let status = send(&mut reedline, ReedlineEvent::MenuAccept);

        assert!(matches!(status, EventStatus::Inapplicable));
        assert_eq!(reedline.current_buffer_contents(), "th");
    }

    #[test]
    fn unpreselected_menu_forgets_the_choice_when_typing_refilters_it() {
        let mut reedline = engine_with_unpreselected_menu();

        send(&mut reedline, ReedlineEvent::MenuNext);
        insert(&mut reedline, 'i');
        let status = send(&mut reedline, ReedlineEvent::MenuAccept);

        assert!(matches!(status, EventStatus::Inapplicable));
        assert_eq!(reedline.current_buffer_contents(), "thi");
    }

    #[test]
    fn unpreselected_menu_shows_no_selection_until_one_is_chosen() {
        let mut reedline = engine_with_unpreselected_menu();

        reedline.sync_menu_selection();
        assert!(!reedline.menus[0].settings().selection_shown);

        send(&mut reedline, ReedlineEvent::MenuNext);
        reedline.sync_menu_selection();
        assert!(reedline.menus[0].settings().selection_shown);
    }

    /// All three submit events reach the line through `MenuAccept`, so with
    /// nothing chosen each of them runs the line as typed and closes the menu.
    #[rstest]
    #[case::enter(ReedlineEvent::Enter)]
    #[case::submit(ReedlineEvent::Submit)]
    #[case::submit_or_newline(ReedlineEvent::SubmitOrNewline)]
    fn unpreselected_menu_leaves_every_submit_event_to_the_line(#[case] event: ReedlineEvent) {
        let mut reedline = engine_with_unpreselected_menu();
        reedline.painter.force_prompt_anchored_for_test(0);

        let status = send(&mut reedline, event);

        assert!(
            matches!(status, EventStatus::Exits(Signal::Success(ref line)) if line == "th"),
            "{status:?}"
        );
        assert!(!menu_is_active(&reedline));
    }

    /// #1396: text typed over the open menu refilters it onto an entry the
    /// user never moved to, and Enter runs what they typed.
    #[test]
    fn unpreselected_menu_runs_the_text_typed_over_it() {
        let mut reedline = engine_with_unpreselected_menu();
        reedline.painter.force_prompt_anchored_for_test(0);

        insert(&mut reedline, 'i');
        apply_menu_maintenance(&mut reedline);
        assert_eq!(reedline.menus[0].get_values().len(), 1, "setup");
        let status = send(&mut reedline, ReedlineEvent::Enter);

        assert!(
            matches!(status, EventStatus::Exits(Signal::Success(ref line)) if line == "thi"),
            "{status:?}"
        );
    }

    /// Down and Right step onto the first entry from nothing chosen, like
    /// `MenuNext`, so no key has to go past it and back.
    #[rstest]
    #[case::next(ReedlineEvent::MenuNext)]
    #[case::down(ReedlineEvent::MenuDown)]
    #[case::right(ReedlineEvent::MenuRight)]
    fn unpreselected_menu_steps_forward_onto_the_first_entry(#[case] step: ReedlineEvent) {
        let mut reedline = engine_with_unpreselected_menu();
        reedline.painter.force_prompt_anchored_for_test(0);
        let first = reedline.menus[0].get_values()[0].value.clone();

        send(&mut reedline, step);
        let status = send(&mut reedline, ReedlineEvent::Enter);

        assert!(matches!(status, EventStatus::Handled), "{status:?}");
        assert_eq!(reedline.current_buffer_contents(), first);
        assert!(!menu_is_active(&reedline));
    }

    /// A menu left at the default keeps taking Enter for its top entry. The
    /// history menu filters on what is typed, so that text is a query and
    /// never the line to run.
    #[test]
    fn a_preselecting_menu_still_takes_enter_for_its_top_entry() {
        let mut reedline = Reedline::create().with_menu(ReedlineMenu::HistoryMenu(Box::new(
            ListMenu::default().with_name("history_menu"),
        )));
        for line in ["cargo build", "git status", "git push"] {
            reedline
                .history
                .save(HistoryItem::from_command_line(line))
                .unwrap();
        }
        reedline.painter.force_prompt_anchored_for_test(0);
        send(
            &mut reedline,
            ReedlineEvent::Menu(String::from("history_menu")),
        );
        apply_menu_maintenance(&mut reedline);
        send(
            &mut reedline,
            ReedlineEvent::Edit(vec![EditCommand::InsertString(String::from("stat"))]),
        );
        apply_menu_maintenance(&mut reedline);

        let status = send(&mut reedline, ReedlineEvent::Enter);

        assert!(matches!(status, EventStatus::Handled), "{status:?}");
        assert_eq!(reedline.current_buffer_contents(), "git status");
    }

    /// A click chooses the entry it lands on, so the next Enter takes it.
    #[test]
    fn unpreselected_menu_takes_a_clicked_entry() {
        let mut reedline = engine_with_unpreselected_menu();
        reedline.painter.force_prompt_anchored_for_test(0);
        apply_menu_paint_cycle(&mut reedline);
        let first = reedline.menus[0].get_values()[0].value.clone();

        reedline.accept_menu_click(0, 0, 80, 10);
        let status = send(&mut reedline, ReedlineEvent::Enter);

        assert!(matches!(status, EventStatus::Handled), "{status:?}");
        assert_eq!(reedline.current_buffer_contents(), first);
    }

    /// Nothing to splice, so the keypress is not spent on closing the menu; the
    /// event falls through to whatever the binding lists next.
    #[test]
    fn menu_accept_over_an_empty_menu_is_inapplicable_and_leaves_it_open() {
        let mut reedline = engine_with_empty_menu();

        let status = send(&mut reedline, ReedlineEvent::MenuAccept);

        assert!(matches!(status, EventStatus::Inapplicable));
        assert!(menu_is_active(&reedline));
        assert_eq!(reedline.current_buffer_contents(), "th");
    }

    /// A *stale* answer is refused downstream — its span belongs to the line it
    /// was answered from — so there is nothing to splice and the keypress is not
    /// spent closing the menu over a completion that never happened.
    #[test]
    fn menu_accept_over_a_stale_menu_is_inapplicable_and_leaves_it_open() {
        let (mut reedline, _) = activate_menu_over(
            Box::new(DeferredCompleter::stale("console", "co", &["crates"])),
            "cr",
            true,
            false,
        );
        assert!(menu_is_active(&reedline), "setup");
        assert!(
            reedline.menus[0].results_are_provisional(),
            "setup: the answer is stale"
        );

        let status = send(&mut reedline, ReedlineEvent::MenuAccept);

        assert!(matches!(status, EventStatus::Inapplicable));
        assert!(menu_is_active(&reedline));
        assert_eq!(reedline.current_buffer_contents(), "cr");
    }

    /// The same refusal seen from `Enter`: the line runs as typed rather than
    /// the key dying against a menu that could not have accepted anything.
    #[test]
    fn enter_over_a_stale_menu_runs_the_line() {
        let (mut reedline, _) = activate_menu_over(
            Box::new(DeferredCompleter::stale("console", "co", &["crates"])),
            "cr",
            true,
            false,
        );
        reedline.painter.force_prompt_anchored_for_test(0);

        let status = reedline
            .handle_event(&DefaultPrompt::default(), ReedlineEvent::Enter)
            .unwrap();

        assert!(
            matches!(status, EventStatus::Exits(Signal::Success(ref line)) if line == "cr"),
            "the line ran as typed, with no stale value spliced into it"
        );
    }

    /// The binding this exists for: space accepts the highlighted completion and
    /// then types itself, and stays a plain space when no menu is open.
    #[test]
    fn menu_accept_chains_with_an_edit_as_a_space_binding() {
        let space_binding = || {
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::MenuAccept,
                ReedlineEvent::Edit(vec![EditCommand::InsertChar(' ')]),
            ])
        };

        let mut reedline = engine_with_active_menu(true, false);
        send(&mut reedline, space_binding());
        assert_eq!(reedline.current_buffer_contents(), "that ");
        assert!(!menu_is_active(&reedline));

        let mut reedline = Reedline::create();
        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("th"))]);
        send(&mut reedline, space_binding());
        assert_eq!(reedline.current_buffer_contents(), "th ");
    }

    /// The same pair under `UntilFound` is "accept, or else type a space": the
    /// chain stops at the first event that applies, so an accepted completion is
    /// not followed by the space, and a menu with nothing to accept is skipped
    /// over like no menu at all.
    #[test]
    fn menu_accept_under_until_found_yields_to_the_next_event_only_when_inapplicable() {
        let space_binding = || {
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::MenuAccept,
                ReedlineEvent::Edit(vec![EditCommand::InsertChar(' ')]),
            ])
        };

        let mut reedline = engine_with_active_menu(true, false);
        send(&mut reedline, space_binding());
        assert_eq!(reedline.current_buffer_contents(), "that");
        assert!(!menu_is_active(&reedline));

        let mut reedline = Reedline::create();
        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("th"))]);
        send(&mut reedline, space_binding());
        assert_eq!(reedline.current_buffer_contents(), "th ");

        let mut reedline = engine_with_empty_menu();
        send(&mut reedline, space_binding());
        assert_eq!(reedline.current_buffer_contents(), "th ");
    }

    #[test]
    fn esc_closing_a_menu_is_handled() {
        let mut reedline = engine_with_active_menu(true, false);

        let status = send(&mut reedline, ReedlineEvent::Esc);

        assert!(matches!(status, EventStatus::Handled));
        assert!(!menu_is_active(&reedline));
    }

    #[test]
    fn esc_clearing_a_selection_is_handled() {
        let mut reedline = Reedline::create();
        reedline.run_edit_commands(&[
            EditCommand::InsertString(String::from("th")),
            EditCommand::SelectAll,
        ]);

        let status = send(&mut reedline, ReedlineEvent::Esc);

        assert!(matches!(status, EventStatus::Handled));
        assert_eq!(reedline.current_selection(), None);
    }

    #[test]
    fn esc_with_nothing_to_cancel_is_inapplicable() {
        let mut reedline = Reedline::create();
        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("th"))]);

        let status = send(&mut reedline, ReedlineEvent::Esc);

        assert!(matches!(status, EventStatus::Inapplicable));
        assert_eq!(reedline.current_buffer_contents(), "th");
    }

    /// Esc can fall back to a custom action: it closes an open menu, and only
    /// with nothing to cancel does the chain move on to the next event.
    #[test]
    fn esc_under_until_found_yields_to_the_next_event_only_when_inapplicable() {
        let esc_binding = || {
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Esc,
                ReedlineEvent::Edit(vec![EditCommand::Clear]),
            ])
        };

        let mut reedline = engine_with_active_menu(true, false);
        send(&mut reedline, esc_binding());
        assert!(!menu_is_active(&reedline));
        assert_eq!(reedline.current_buffer_contents(), "th");

        let mut reedline = Reedline::create();
        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("th"))]);
        send(&mut reedline, esc_binding());
        assert_eq!(reedline.current_buffer_contents(), "");
    }

    /// A hinter that always offers a fixed suggestion, so the completion flow can
    /// be driven without the paint cycle that normally refreshes the hint.
    struct FixedHinter(&'static str);
    impl Hinter for FixedHinter {
        fn handle(&mut self, _: &str, _: usize, _: &dyn History, _: bool, _: &str) -> String {
            self.0.to_string()
        }
        fn complete_hint(&self) -> String {
            self.0.to_string()
        }
        fn next_hint_token(&self) -> String {
            self.0.to_string()
        }
    }

    /// Paints `echo ` with a host hinter offering `hint`, returning the engine
    /// and what reached the terminal. A host hinter, not one of ours: the
    /// engine escapes whatever it returns.
    fn paint_with_hint(hint: &'static str, use_ansi_coloring: bool) -> (Reedline, String) {
        let mut rl = Reedline::create()
            .with_ansi_colors(use_ansi_coloring)
            .with_hinter(Box::new(FixedHinter(hint)));
        // A capturing painter, anchored as `seam_engine` anchors its sink.
        rl.painter = Painter::new(W::capture());
        // Sized, as a terminal is: only the rows that fit on it are drawn.
        rl.painter.handle_resize(80, 24);
        rl.painter.force_prompt_anchored_for_test(0);
        rl.run_edit_commands(&[EditCommand::InsertString("echo ".into())]);
        rl.repaint(&short_prompt()).unwrap();
        let painted = String::from_utf8_lossy(rl.painter.captured_for_test()).into_owned();
        (rl, painted)
    }

    /// A prompt of a few columns. The default one shows the working
    /// directory, and a long one wraps the line a test looks for in the
    /// painted bytes.
    fn short_prompt() -> DefaultPrompt {
        DefaultPrompt::new(
            crate::DefaultPromptSegment::Basic(String::from("p")),
            crate::DefaultPromptSegment::Empty,
        )
    }

    #[test]
    fn a_hint_shows_its_escape_sequences_but_completes_them_raw() {
        let (mut rl, painted) = paint_with_hint("\x1b[2Khi", true);
        assert!(painted.contains("^[[2Khi"), "hint not shown: {painted:?}");
        assert!(!painted.contains("\x1b[2Khi"), "sent an erase: {painted:?}");

        send(&mut rl, ReedlineEvent::HistoryHintComplete);
        assert_eq!(rl.current_buffer_contents(), "echo \x1b[2Khi");
    }

    #[test]
    fn a_hint_keeps_its_sgr_only_while_coloring_is_on() {
        let (_, painted) = paint_with_hint("\x1b[8mhidden", true);
        assert!(
            painted.contains("\x1b[8mhidden"),
            "lost its style: {painted:?}"
        );

        let (_, painted) = paint_with_hint("\x1b[8mhidden", false);
        assert!(
            painted.contains("^[[8mhidden"),
            "hint not shown: {painted:?}"
        );
        assert!(!painted.contains("\x1b[8m"), "sent a conceal: {painted:?}");
    }

    /// Each line a hint continues onto starts with the multiline indicator, as
    /// the buffer's own lines do (#530), and accepting it inserts the hint raw.
    #[test]
    fn a_multi_line_hint_paints_the_multiline_indicator() {
        let mut rl = Reedline::create()
            .with_ansi_colors(false)
            .with_hinter(Box::new(FixedHinter("a\nb")));
        rl.painter = Painter::new(W::screen(40, 10));
        // Sized, or the painter takes every buffer for one too tall to show.
        rl.painter.handle_resize(40, 10);
        rl.painter.force_prompt_anchored_for_test(0);
        rl.run_edit_commands(&[EditCommand::InsertString("echo ".into())]);
        rl.repaint(&short_prompt()).unwrap();
        let rows = rl.painter.screen_rows_for_test();
        assert!(rows[0].ends_with("echo a"), "no hint: {rows:?}");
        assert_eq!(rows[1], "::: b");

        send(&mut rl, ReedlineEvent::HistoryHintComplete);
        assert_eq!(rl.current_buffer_contents(), "echo a\nb");
    }

    /// The engine hands the frame the buffer without its continuation, and
    /// the layout draws one after each newline: once, not twice.
    #[test]
    fn through_the_frame_a_buffer_line_starts_with_one_multiline_indicator() {
        let mut rl = Reedline::create().with_ansi_colors(false);
        rl.painter = Painter::new(W::screen(40, 10));
        rl.painter.handle_resize(40, 10);
        rl.painter.force_prompt_anchored_for_test(0);
        rl.run_edit_commands(&[EditCommand::InsertString("ab\ncd".into())]);
        rl.repaint(&short_prompt()).unwrap();
        let rows = rl.painter.screen_rows_for_test();
        assert!(rows[0].ends_with("ab"), "no first line: {rows:?}");
        assert_eq!(rows[1], "::: cd");
    }

    /// A buffer taller than the screen, submitted with the cursor moved up
    /// to rows that are in scrollback already, leaves each of its rows there
    /// once. The host still reads the cursor where it was (#948).
    #[test]
    fn a_tall_buffer_submitted_with_the_cursor_up_leaves_each_row_once() {
        let mut rl = Reedline::create().with_ansi_colors(false);
        rl.painter = Painter::new(W::screen(20, 3));
        rl.painter.handle_resize(20, 3);
        rl.painter.force_prompt_anchored_for_test(0);
        // The empty prompt first, as a session paints it: a paste is sent
        // to scrollback by a paint that has a frame before it.
        rl.repaint(&short_prompt()).unwrap();
        rl.run_edit_commands(&[EditCommand::InsertString("1\n2\n3\n4\n5".into())]);
        rl.repaint(&short_prompt()).unwrap();
        rl.run_edit_commands(&[EditCommand::MoveToStart { select: false }]);
        rl.repaint(&short_prompt()).unwrap();

        rl.submit_buffer(&short_prompt()).unwrap();
        rl.painter.move_cursor_to_end().unwrap();

        let rows = rl.painter.screen_history_for_test();
        let ends: Vec<_> = rows.iter().filter_map(|row| row.chars().last()).collect();
        assert_eq!(ends, ['1', '2', '3', '4', '5'], "{rows:?}");
        assert_eq!(rl.current_insertion_point(), 0);
    }

    fn vi_with_hint(hint: &'static str) -> Reedline {
        seam_engine(Box::<crate::Vi>::default()).with_hinter(Box::new(FixedHinter(hint)))
    }

    /// The block caret on the space before `"c d"` covers that space, so `mim`
    /// takes the parens around it. Searching from the block's right edge took
    /// the quotes opening just after it.
    #[rstest]
    #[case::caret_before_the_quotes("F]l", (6, 17))]
    #[case::caret_inside_the_quotes("bbb", (13, 16))]
    fn helix_mim_takes_the_pair_around_the_block_caret(
        #[case] keys: &str,
        #[case] selected: (usize, usize),
    ) {
        let mut rl = seam_engine(Box::<crate::Helix>::default());
        rl.run_edit_commands(&[EditCommand::InsertString("echo (a [b] \"c d\")".into())]);
        drive(&mut rl, &[key(KeyCode::Esc)]);
        let keys: Vec<KeyEvent> = keys.chars().chain("mim".chars()).map(ch).collect();
        type_each(&mut rl, &keys);
        assert_eq!(rl.editor.get_selection(), Some(selected));
    }

    fn helix_after(buffer: &str, keys: &str) -> Reedline {
        let mut rl = seam_engine(Box::<crate::Helix>::default());
        rl.run_edit_commands(&[EditCommand::InsertString(buffer.into())]);
        drive(&mut rl, &[key(KeyCode::Esc)]);
        let keys: Vec<KeyEvent> = keys.chars().map(ch).collect();
        type_each(&mut rl, &keys);
        rl
    }

    /// `md` and `mr` take the pair `mi` would select: the one around the
    /// grapheme under the block caret, not one opening just after it.
    #[rstest]
    #[case::delete("F]lmdm", "echo a [b] \"c d\"")]
    #[case::replace("F]lmrm{", "echo {a [b] \"c d\"}")]
    fn helix_md_and_mr_take_the_pair_around_the_block_caret(
        #[case] keys: &str,
        #[case] buffer: &str,
    ) {
        let rl = helix_after("echo (a [b] \"c d\")", keys);
        assert_eq!(rl.editor.get_buffer(), buffer);
    }

    /// Selecting a pair again takes the pair around that one. `Fbhl` leaves
    /// the block caret alone on `b`.
    #[rstest]
    #[case::around_once("Fbhlma(", (5, 9))]
    #[case::around_twice("Fbhlma(ma(", (2, 12))]
    #[case::around_any_pair_twice("Fbhlmammam", (2, 12))]
    #[case::inside_once("Fbhlmi(", (6, 8))]
    #[case::inside_twice("Fbhlmi(mi(", (3, 11))]
    fn helix_selecting_a_pair_again_grows_the_selection(
        #[case] keys: &str,
        #[case] selected: (usize, usize),
    ) {
        let rl = helix_after("x (a (bc) d)", keys);
        assert_eq!(rl.editor.get_selection(), Some(selected));
    }

    /// The closing quote of one string and the opening quote of the next
    /// are no pair.
    #[test]
    fn helix_mdm_between_two_strings_leaves_their_quotes() {
        let rl = helix_after("ls \"a\" | x \"b\"", "F|mdm");
        assert_eq!(rl.editor.get_buffer(), "ls \"a\" | x \"b\"");
    }

    fn helix_with_hint(hint: &'static str) -> Reedline {
        seam_engine(Box::<crate::Helix>::default()).with_hinter(Box::new(FixedHinter(hint)))
    }

    #[test]
    fn vi_normal_history_hint_appends_at_buffer_end() {
        // The reported bug: a block caret rests on the last grapheme, so the
        // completion must append *after* it, not split it.
        let mut rl = vi_with_hint("def");
        rl.run_edit_commands(&[EditCommand::InsertString("abc".into())]);
        drive(&mut rl, &[key(KeyCode::Esc)]); // vi normal, caret on 'c' at the end
        rl.handle_event(
            &DefaultPrompt::default(),
            ReedlineEvent::HistoryHintComplete,
        )
        .unwrap();
        assert_eq!(rl.editor.get_buffer(), "abcdef");
    }

    #[test]
    fn vi_visual_selection_blocks_hint_completion() {
        // A hint completing over a selection would run through `delete_selection`
        // and clobber it — the empty-cursor guard must suppress it.
        let mut rl = vi_with_hint("def");
        rl.run_edit_commands(&[EditCommand::InsertString("abc".into())]);
        drive(&mut rl, &[key(KeyCode::Esc), ch('v')]); // visual: selection covers 'c' to len
        rl.handle_event(
            &DefaultPrompt::default(),
            ReedlineEvent::HistoryHintComplete,
        )
        .unwrap();
        assert_eq!(rl.editor.get_buffer(), "abc");
    }

    /// Helix normal rests as a min-width-1 block, not an empty point. The
    /// buffer-end guard must read that as a resting caret, not a selection, or
    /// a history hint never completes in normal mode.
    #[test]
    fn helix_normal_history_hint_appends_at_buffer_end() {
        let mut rl = helix_with_hint("def");
        type_each(&mut rl, &[ch('a'), ch('b'), ch('c'), key(KeyCode::Esc)]);
        assert!(
            !rl.editor.line_buffer().cursor().is_empty(),
            "setup: the helix block caret is a one-grapheme range"
        );
        rl.handle_event(
            &DefaultPrompt::default(),
            ReedlineEvent::HistoryHintComplete,
        )
        .unwrap();
        assert_eq!(rl.editor.get_buffer(), "abcdef");
    }

    /// Regression test for nushell/reedline#1185: `l` accepts the hint like
    /// Right does, and only where a hint applies; mid-line it still moves.
    #[test]
    fn helix_normal_l_accepts_hint_only_at_buffer_end() {
        let mut rl = helix_with_hint("def");
        type_each(&mut rl, &[ch('a'), ch('b'), ch('c'), key(KeyCode::Esc)]);
        type_each(&mut rl, &[ch('l')]);
        assert_eq!(rl.editor.get_buffer(), "abcdef");

        let mut rl = helix_with_hint("def");
        type_each(
            &mut rl,
            &[ch('a'), ch('b'), ch('c'), key(KeyCode::Esc), ch('h')],
        );
        let before = rl.editor.insertion_point();
        type_each(&mut rl, &[ch('l')]);
        assert_eq!(rl.editor.get_buffer(), "abc");
        assert_eq!(rl.editor.insertion_point(), before + 1);
    }

    /// A `v`-started helix selection is still protected, like vi visual.
    #[test]
    fn helix_select_selection_blocks_hint_completion() {
        let mut rl = helix_with_hint("def");
        type_each(
            &mut rl,
            &[ch('a'), ch('b'), ch('c'), key(KeyCode::Esc), ch('v')],
        );
        rl.handle_event(
            &DefaultPrompt::default(),
            ReedlineEvent::HistoryHintComplete,
        )
        .unwrap();
        assert_eq!(rl.editor.get_buffer(), "abc");
    }

    /// The line and position a hinter was last asked about.
    type Asked = Arc<std::sync::Mutex<(String, usize)>>;

    /// Offers `hint` whole and its first word the way `DefaultHinter` does
    /// (or `token`, when set), and records what it was last asked about.
    struct RecordingHinter {
        hint: &'static str,
        token: Option<&'static str>,
        continues_text_before_cursor: bool,
        asked: Asked,
    }
    impl RecordingHinter {
        fn new(hint: &'static str, asked: &Asked) -> Self {
            Self {
                hint,
                token: None,
                continues_text_before_cursor: true,
                asked: Arc::clone(asked),
            }
        }
    }
    impl Hinter for RecordingHinter {
        fn handle(&mut self, line: &str, pos: usize, _: &dyn History, _: bool, _: &str) -> String {
            *self.asked.lock().unwrap() = (line.to_string(), pos);
            self.hint.to_string()
        }
        fn complete_hint(&self) -> String {
            self.hint.to_string()
        }
        fn next_hint_token(&self) -> String {
            self.token
                .map_or_else(|| crate::hinter::get_first_token(self.hint), str::to_owned)
        }
        fn continues_text_before_cursor(&self) -> bool {
            self.continues_text_before_cursor
        }
    }

    /// Answers `hint_closer_offsets` with a fixed table, whatever the line,
    /// instead of parsing a language.
    struct ClosingOffsets(Option<Vec<usize>>);
    impl Highlighter for ClosingOffsets {
        fn highlight(&self, line: &str, _cursor: usize) -> crate::StyledText {
            let mut text = crate::StyledText::new();
            text.push((nu_ansi_term::Style::new(), line.to_string()));
            text
        }

        fn hint_closer_offsets(&self, _: &str, _: usize, _: &str, _: &str) -> Option<Vec<usize>> {
            self.0.clone()
        }
    }

    /// An engine pairing `()` and offering `hinter`'s hint, after `typed` is
    /// typed in `edit_mode`, which auto-pairs each `(`.
    fn paired_line(
        edit_mode: Box<dyn EditMode>,
        typed: &str,
        hinter: RecordingHinter,
        highlighter: Box<dyn Highlighter>,
    ) -> Reedline {
        let mut rl = seam_engine(edit_mode)
            .with_auto_pairs(AutoPairs::new([('(', ')')]))
            .with_highlighter(highlighter)
            .with_hinter(Box::new(hinter));
        drive(&mut rl, &typed.chars().map(ch).collect::<Vec<_>>());
        rl
    }

    /// An emacs engine that hints `hint` with the closers' offsets in it given
    /// by `offsets`, after `typed` is typed.
    fn paired_line_with_hint(
        typed: &str,
        hint: &'static str,
        offsets: Option<&[usize]>,
    ) -> (Reedline, Asked) {
        let asked = Asked::default();
        let rl = paired_line(
            Box::<crate::Emacs>::default(),
            typed,
            RecordingHinter::new(hint, &asked),
            Box::new(ClosingOffsets(offsets.map(<[usize]>::to_vec))),
        );
        (rl, asked)
    }

    fn accept_hint(rl: &mut Reedline, whole: bool) {
        let event = if whole {
            ReedlineEvent::HistoryHintComplete
        } else {
            ReedlineEvent::HistoryHintWordComplete
        };
        rl.handle_event(&DefaultPrompt::default(), event).unwrap();
    }

    fn buffer_and_cursor(rl: &Reedline) -> (&str, usize) {
        (rl.editor.get_buffer(), rl.editor.insertion_point())
    }

    /// What one repaint writes to the terminal.
    fn repaint_output(rl: &mut Reedline) -> String {
        rl.painter = Painter::new(W::capture());
        // Sized, as a terminal is: only the rows that fit on it are drawn.
        rl.painter.handle_resize(80, 24);
        rl.painter.force_prompt_anchored_for_test(0);
        rl.repaint(&short_prompt()).unwrap();
        String::from_utf8_lossy(rl.painter.captured_for_test()).into_owned()
    }

    // With only auto-pair closers after the cursor, a hinter that continues the
    // text before the cursor is asked about that text alone: history holds
    // `(gstat).branch`, not `(gs)...`.
    #[test]
    fn history_hint_looks_up_the_text_before_trailing_closers() {
        let (_, asked) = paired_line_with_hint("(gs", "tat).branch", Some(&[3]));
        assert_eq!(*asked.lock().unwrap(), ("(gs".to_string(), 3));
    }

    // Any other hinter keeps being asked about the whole buffer, and its hint,
    // drawn after the buffer, is out of reach from before the closers.
    #[test]
    fn hinter_that_does_not_continue_the_text_gets_the_whole_buffer() {
        let asked = Asked::default();
        let mut hinter = RecordingHinter::new("tat).branch", &asked);
        hinter.continues_text_before_cursor = false;
        let mut rl = paired_line(
            Box::<crate::Emacs>::default(),
            "(gs",
            hinter,
            Box::new(ClosingOffsets(Some(vec![3]))),
        );
        assert_eq!(*asked.lock().unwrap(), ("(gs)".to_string(), 3));
        assert!(repaint_output(&mut rl).contains("branch"));

        accept_hint(&mut rl, true);

        assert_eq!(buffer_and_cursor(&rl), ("(gs)", 3));
    }

    // Without a highlighter that says how the hint closes them, the closers
    // are left alone: no hint is drawn over them and none is accepted.
    #[test]
    fn default_highlighter_leaves_trailing_closers_alone() {
        let asked = Asked::default();
        let mut rl = paired_line(
            Box::<crate::Emacs>::default(),
            "(gs",
            RecordingHinter::new("tat).branch", &asked),
            Box::<ExampleHighlighter>::default(),
        );
        assert!(!repaint_output(&mut rl).contains("branch"));

        accept_hint(&mut rl, true);

        assert_eq!(buffer_and_cursor(&rl), ("(gs)", 3));
    }

    // Accepting before trailing closers puts the hint in at the cursor: the
    // closers it closes, by the highlighter's offsets, are the ones in it, and
    // the rest stay after the cursor. A `)` inside a string closes nothing, so
    // it is never mistaken for the closer after the cursor.
    #[rstest]
    #[case::whole_hint("(gs", "tat).branch", &[3], true, "(gstat).branch", 14)]
    #[case::word_before_the_closer("(gs", "tat).branch", &[3], false, "(gstat)", 6)]
    #[case::word_is_the_closer("(gs", ") | lines", &[0], false, "(gs)", 4)]
    #[case::nested_whole("((a", ") c)", &[0, 3], true, "((a) c)", 7)]
    #[case::nested_word_keeps_the_outer("((a", ") c)", &[0, 3], false, "((a))", 4)]
    #[case::closer_in_a_string_whole("f(", r#"")")"#, &[3], true, r#"f(")")"#, 6)]
    #[case::closer_in_a_string_word(r#"f(""#, r#")")"#, &[2], false, r#"f("))"#, 4)]
    fn history_hint_accepts_before_trailing_closers(
        #[case] typed: &str,
        #[case] hint: &'static str,
        #[case] offsets: &[usize],
        #[case] whole: bool,
        #[case] buffer: &str,
        #[case] cursor: usize,
    ) {
        let (mut rl, _) = paired_line_with_hint(typed, hint, Some(offsets));

        accept_hint(&mut rl, whole);

        assert_eq!(buffer_and_cursor(&rl), (buffer, cursor));
    }

    // Offsets that do not hold for the hint are as good as none.
    #[rstest]
    #[case::too_few("(gs", "tat)", &[])]
    #[case::too_many("(gs", "tat)", &[3, 4])]
    #[case::not_the_closer("(gs", "tat)", &[2])]
    #[case::out_of_bounds("(gs", "tat)", &[9])]
    #[case::inside_a_character("(gs", "é)", &[1])]
    #[case::not_increasing("((a", "b))", &[2, 2])]
    fn history_hint_is_refused_for_unsound_offsets(
        #[case] typed: &str,
        #[case] hint: &'static str,
        #[case] offsets: &[usize],
    ) {
        let (mut rl, _) = paired_line_with_hint(typed, hint, Some(offsets));
        let (buffer, cursor) = (
            rl.editor.get_buffer().to_owned(),
            rl.editor.insertion_point(),
        );
        assert!(!repaint_output(&mut rl).contains(hint));

        accept_hint(&mut rl, true);

        assert_eq!(buffer_and_cursor(&rl), (buffer.as_str(), cursor));
    }

    // A word that is not the start of the hint cannot be told apart from the
    // closers' offsets, which index the hint.
    #[test]
    fn history_hint_word_must_start_the_hint() {
        let asked = Asked::default();
        let mut hinter = RecordingHinter::new("tat).branch", &asked);
        hinter.token = Some("branch");
        let mut rl = paired_line(
            Box::<crate::Emacs>::default(),
            "(gs",
            hinter,
            Box::new(ClosingOffsets(Some(vec![3]))),
        );

        accept_hint(&mut rl, false);

        assert_eq!(buffer_and_cursor(&rl), ("(gs)", 3));
    }

    /// Closes each closer with the next character of the hint that is that
    /// closer, as a highlighter that finds no strings or comments in it would.
    struct FirstMatchingClosers;
    impl Highlighter for FirstMatchingClosers {
        fn highlight(&self, line: &str, _cursor: usize) -> crate::StyledText {
            let mut text = crate::StyledText::new();
            text.push((nu_ansi_term::Style::new(), line.to_string()));
            text
        }

        fn hint_closer_offsets(
            &self,
            _: &str,
            _: usize,
            candidate: &str,
            closers: &str,
        ) -> Option<Vec<usize>> {
            let mut from = 0;
            closers
                .chars()
                .map(|closer| {
                    let at = from + candidate[from..].find(closer)?;
                    from = at + closer.len_utf8();
                    Some(at)
                })
                .collect()
        }
    }

    // Keys read together are handled before the one paint of their batch,
    // which is where the hint used to be looked up. A later key must accept
    // the hint for the line as the earlier keys left it, not the one an
    // earlier key already accepted: two keys behave the same whether they
    // come in one batch or in two.
    #[rstest]
    #[case::whole_at_the_end("hello world more", "hel", KeyModifiers::NONE, "hello world more", 16)]
    // The second word is a new hint: one that was only dropped would leave
    // the second key nothing to accept.
    #[case::word_at_the_end("hello world more", "hel", KeyModifiers::CONTROL, "hello world", 11)]
    #[case::whole_before_closers("f(hello)", "f(hel", KeyModifiers::NONE, "f(hello)", 8)]
    #[case::word_before_closers("f(hello)", "f(hel", KeyModifiers::CONTROL, "f(hello)", 8)]
    fn history_hint_accepted_twice_in_one_batch(
        #[case] history: &str,
        #[case] typed: &str,
        #[case] modifiers: KeyModifiers,
        #[case] buffer: &str,
        #[case] cursor: usize,
    ) {
        for batched in [false, true] {
            let mut rl = seam_engine(Box::<crate::Emacs>::default())
                .with_auto_pairs(AutoPairs::new([('(', ')')]))
                .with_highlighter(Box::new(FirstMatchingClosers))
                .with_hinter(Box::new(crate::DefaultHinter::default()));
            rl.history
                .save(HistoryItem::from_command_line(history))
                .unwrap();
            drive(&mut rl, &typed.chars().map(ch).collect::<Vec<_>>());

            let right = KeyEvent::new(KeyCode::Right, modifiers);
            if batched {
                drive(&mut rl, &[right, right]);
            } else {
                drive(&mut rl, &[right]);
                drive(&mut rl, &[right]);
            }

            assert_eq!(
                buffer_and_cursor(&rl),
                (buffer, cursor),
                "batched: {batched}"
            );
        }
    }

    // Accepting takes the hint on the screen, even when the history it came
    // from has changed since, as one shared with another session does. Only
    // when an earlier key of the same batch has left a different line or
    // cursor than that paint saw is the hint looked up again.
    #[rstest]
    #[case::history_changed_after_the_paint(&["hello world more"], &["help me"], vec![])]
    #[case::changed_nothing_in_the_same_batch(
        &["hello world more"],
        &["help me"],
        vec![key(KeyCode::Delete)]
    )]
    #[case::edited_back_in_the_same_batch(
        &["hello world more"],
        &["help me"],
        vec![ch('x'), key(KeyCode::Backspace)]
    )]
    #[case::typed_in_the_same_batch(&["hello world more", "help me"], &[], vec![ch('l')])]
    fn history_hint_accepted_as_shown(
        #[case] before: &[&str],
        #[case] after: &[&str],
        #[case] mut keys: Vec<KeyEvent>,
    ) {
        let mut rl = seam_engine(Box::<crate::Emacs>::default())
            .with_hinter(Box::new(crate::DefaultHinter::default()));
        for line in before {
            rl.history
                .save(HistoryItem::from_command_line(*line))
                .unwrap();
        }
        drive(&mut rl, &[ch('h'), ch('e'), ch('l')]);
        for line in after {
            rl.history
                .save(HistoryItem::from_command_line(*line))
                .unwrap();
        }

        keys.push(key(KeyCode::Right));
        drive(&mut rl, &keys);

        assert_eq!(buffer_and_cursor(&rl), ("hello world more", 16));
    }

    #[test]
    fn leaving_history_search_and_accepting_in_one_batch_refreshes_the_hint() {
        let mut rl = seam_engine(Box::<crate::Emacs>::default())
            .with_hinter(Box::new(crate::DefaultHinter::default()));
        rl.history
            .save(HistoryItem::from_command_line("hello world"))
            .unwrap();
        drive(&mut rl, &[ch('h'), ch('e'), ch('l')]);
        drive(&mut rl, &[ctrl('r')]);

        // Another session adds a match while the search prompt is on screen.
        rl.history
            .save(HistoryItem::from_command_line("help me"))
            .unwrap();
        drive(&mut rl, &[key(KeyCode::Esc), key(KeyCode::Right)]);
        assert_eq!(buffer_and_cursor(&rl), ("help me", 7));
    }

    /// Counts its lookups, which for a history hinter are searches.
    struct CountingHinter(Arc<std::sync::atomic::AtomicUsize>);
    impl Hinter for CountingHinter {
        fn handle(&mut self, _: &str, _: usize, _: &dyn History, _: bool, _: &str) -> String {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.complete_hint()
        }
        fn complete_hint(&self) -> String {
            " more".to_string()
        }
        fn next_hint_token(&self) -> String {
            self.complete_hint()
        }
        fn continues_text_before_cursor(&self) -> bool {
            true
        }
    }

    // Moving within the line tries the hint first, on every key. Where none
    // can be accepted, the hinter is asked only for the paint of the batch.
    #[rstest]
    #[case::by_character("hello world", KeyModifiers::NONE, 3)]
    #[case::by_word("one two three four", KeyModifiers::CONTROL, 13)]
    // The closer follows other text, so the hint cannot go in its place.
    #[case::before_text_and_a_closer("(hello", KeyModifiers::NONE, 3)]
    fn moving_within_the_line_looks_up_no_hint(
        #[case] typed: &str,
        #[case] modifiers: KeyModifiers,
        #[case] cursor: usize,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let lookups = Arc::new(AtomicUsize::new(0));
        let mut rl = seam_engine(Box::<crate::Emacs>::default())
            .with_auto_pairs(AutoPairs::new([('(', ')')]))
            .with_hinter(Box::new(CountingHinter(Arc::clone(&lookups))));
        drive(&mut rl, &typed.chars().map(ch).collect::<Vec<_>>());
        lookups.store(0, Ordering::Relaxed);

        let right = KeyEvent::new(KeyCode::Right, modifiers);
        drive(&mut rl, &[key(KeyCode::Home), right, right, right]);

        assert_eq!(lookups.load(Ordering::Relaxed), 1);
        assert_eq!(rl.editor.insertion_point(), cursor);
    }

    // The exit path reprints what follows the cursor. While the hint is drawn
    // over the closers that is still the closers, and the paint submit makes
    // with hints hidden must not act on the hint the hinter still holds.
    #[test]
    fn trailing_closers_survive_the_exit_reprint() {
        // The text carries the highlighter's styling, so look for the closer.
        let keeps_the_closer = |rl: &Reedline| {
            rl.painter
                .exit_after_cursor_for_test()
                .is_some_and(|text| text.contains(')'))
        };
        let (mut rl, _) = paired_line_with_hint("(gs", "tat).branch", Some(&[3]));
        assert!(repaint_output(&mut rl).contains("branch"), "hint showing");
        assert!(keeps_the_closer(&rl), "hint showing");

        rl.hide_hints = true;
        rl.repaint(&DefaultPrompt::default()).unwrap();
        assert!(keeps_the_closer(&rl), "hints hidden");
    }

    // An open menu owns the area under the cursor and the painter draws no
    // hint with it, so the closers must stay in the line, not be left to a
    // hint that never shows.
    #[test]
    fn open_menu_keeps_trailing_closers_out_of_the_hint() {
        let (mut rl, asked) = paired_line_with_hint("(gs", "tat).branch", Some(&[3]));
        rl = rl.with_menu(ReedlineMenu::HistoryMenu(Box::new(
            ListMenu::default().with_name("history_menu"),
        )));
        rl.handle_event(
            &DefaultPrompt::default(),
            ReedlineEvent::Menu("history_menu".into()),
        )
        .unwrap();
        assert!(menu_is_active(&rl), "setup: menu is open");

        let output = repaint_output(&mut rl);
        assert_eq!(*asked.lock().unwrap(), ("(gs)".to_string(), 3));
        assert!(output.contains(')'), "closers dropped: {output:?}");

        accept_hint(&mut rl, true);
        assert_eq!(buffer_and_cursor(&rl), ("(gs)", 3));
    }

    #[test]
    fn one_undo_takes_back_a_hint_accepted_before_closers() {
        let (mut rl, _) = paired_line_with_hint("(gs", "tat).branch", Some(&[3]));
        accept_hint(&mut rl, true);

        rl.run_edit_commands(&[EditCommand::Undo]);

        assert_eq!(buffer_and_cursor(&rl), ("(gs)", 3));
    }

    // Vi normal rests a block caret on the closer itself; the word goes in
    // before it all the same.
    #[test]
    fn vi_normal_accepts_a_hint_word_before_trailing_closers() {
        let asked = Asked::default();
        let mut rl = paired_line(
            Box::<crate::Vi>::default(),
            "(gs",
            RecordingHinter::new("tat).branch", &asked),
            Box::new(ClosingOffsets(Some(vec![3]))),
        );
        type_each(&mut rl, &[key(KeyCode::Esc), ch('l')]);
        assert_eq!(
            buffer_and_cursor(&rl),
            ("(gs)", 3),
            "setup: caret on the closer"
        );

        accept_hint(&mut rl, false);

        assert_eq!(rl.editor.get_buffer(), "(gstat)");
    }

    #[test]
    fn selection_blocks_hint_completion_before_trailing_closers() {
        let (mut rl, _) = paired_line_with_hint("(gs", "tat).branch", Some(&[3]));
        rl.run_edit_commands(&[
            EditCommand::MoveLeft { select: false },
            EditCommand::MoveRight { select: true },
        ]);

        accept_hint(&mut rl, true);

        assert_eq!(rl.editor.get_buffer(), "(gs)");
    }

    /// A retained motion selection in helix *normal* (here `b` sweeping back
    /// over the word) is multi-grapheme, so it blocks completion even though
    /// normal is not a selection mode.
    #[test]
    fn helix_normal_motion_selection_blocks_hint_completion() {
        let mut rl = helix_with_hint("def");
        type_each(
            &mut rl,
            &[ch('a'), ch('b'), ch('c'), key(KeyCode::Esc), ch('b')],
        );
        let cursor = rl.editor.line_buffer().cursor();
        assert!(
            cursor.end() - cursor.start() > 1,
            "setup: `b` leaves a multi-grapheme selection standing"
        );
        rl.handle_event(
            &DefaultPrompt::default(),
            ReedlineEvent::HistoryHintComplete,
        )
        .unwrap();
        assert_eq!(rl.editor.get_buffer(), "abc");
    }

    /// The issue as filed pressed a key, not an event: `Right` reaches
    /// `HistoryHintComplete` through the keymap's `UntilFound` chain, so this
    /// covers the wiring the event-level tests above skip past.
    #[test]
    fn helix_normal_right_key_completes_the_hint() {
        let mut rl = helix_with_hint("def");
        type_each(&mut rl, &[ch('a'), ch('b'), ch('c'), key(KeyCode::Esc)]);
        drive(&mut rl, &[key(KeyCode::Right)]);
        assert_eq!(rl.editor.get_buffer(), "abcdef");
    }

    /// The prefix-search side of the same guard: helix normal's resting block
    /// still counts as "at buffer end", so `k` prefix-searches history like vi
    /// normal instead of walking it plainly.
    #[test]
    fn helix_normal_k_uses_prefix_search() {
        let mut rl = seam_engine(Box::<crate::Helix>::default());
        for entry in ["ls -la", "ls /tmp", "echo hi"] {
            rl.history
                .save(HistoryItem::from_command_line(entry))
                .unwrap();
        }
        type_each(&mut rl, &[ch('l'), ch('s'), key(KeyCode::Esc)]);
        drive(&mut rl, &[ch('k')]);
        assert_eq!(rl.editor.get_buffer(), "ls /tmp");
    }

    #[test]
    fn undo_removes_accepted_history_hint() {
        let mut rl = vi_with_hint("def");
        rl.run_edit_commands(&[EditCommand::InsertString("abc".into())]);
        drive(&mut rl, &[key(KeyCode::Esc)]);
        rl.handle_event(
            &DefaultPrompt::default(),
            ReedlineEvent::HistoryHintComplete,
        )
        .unwrap();
        assert_eq!(rl.editor.get_buffer(), "abcdef");
        rl.run_edit_commands(&[EditCommand::Undo]);
        assert_eq!(rl.editor.get_buffer(), "abc");
    }

    #[test]
    fn vi_normal_down_rests_on_last_grapheme() {
        // Down onto a shorter last line must rest *on* the last grapheme, not the
        // gap past it: `down_command` has to settle under the `OnGrapheme` policy.
        let mut rl = seam_engine(Box::<crate::Vi>::default());
        rl.run_edit_commands(&[EditCommand::InsertString("abc\nd".into())]); // a0 b1 c2 \n3 d4
        drive(&mut rl, &[key(KeyCode::Esc)]); // vi normal
        rl.run_edit_commands(&[
            EditCommand::MoveToStart { select: false },
            EditCommand::MoveRight { select: false },
            EditCommand::MoveRight { select: false },
        ]); // caret on 'c' (col 2 of line 1)
        rl.down_command().expect("history ok");
        assert_eq!(rl.editor.insertion_point(), 4); // on 'd', not 5 (past it)
    }

    #[test]
    fn vi_normal_to_end_rests_on_last_grapheme() {
        // `Alt+>` (ToEnd) is bound in vi normal; it must land on the last char.
        let mut rl = seam_engine(Box::<crate::Vi>::default());
        rl.run_edit_commands(&[EditCommand::InsertString("abc".into())]);
        drive(&mut rl, &[key(KeyCode::Esc)]);
        rl.run_edit_commands(&[EditCommand::MoveToStart { select: false }]); // 'a'
        drive(
            &mut rl,
            &[KeyEvent::new(KeyCode::Char('>'), KeyModifiers::ALT)],
        );
        assert_eq!(rl.editor.insertion_point(), 2); // 'c', not 3 (past it)
        assert!(matches!(
            send(&mut rl, ReedlineEvent::ToEnd),
            EventStatus::Inapplicable
        ));
    }

    #[test]
    fn vi_normal_single_line_down_rests_on_last_grapheme() {
        // Single-line buffer: `down` hits the last line and routes to history nav,
        // which positions the cursor outside the command path. It must still
        // settle on the last grapheme, not the gap past it.
        let mut rl = seam_engine(Box::<crate::Vi>::default());
        rl.run_edit_commands(&[EditCommand::InsertString("abc".into())]);
        drive(&mut rl, &[key(KeyCode::Esc)]); // vi normal, on 'c'
        rl.down_command().expect("history ok"); // last line -> next_history (no forward entry -> draft)
        assert_eq!(rl.editor.insertion_point(), 2); // 'c', not 3 (past it)
    }

    #[test]
    fn vi_normal_end_of_line_rests_on_last_grapheme() {
        // `$` on an interior line lands ON the last char, not the gap before `\n`.
        let mut rl = seam_engine(Box::<crate::Vi>::default());
        rl.run_edit_commands(&[EditCommand::InsertString("abc\ndef".into())]); // a0 b1 c2 \n3
        drive(&mut rl, &[key(KeyCode::Esc)]);
        rl.run_edit_commands(&[
            EditCommand::MoveToStart { select: false },
            EditCommand::MoveToLineEnd { select: false },
        ]);
        assert_eq!(rl.editor.insertion_point(), 2); // 'c', not 3 (the newline gap)
    }

    #[test]
    fn vi_normal_k_uses_prefix_search() {
        // `j`/`k` in vi normal mode should use prefix search instead of plain
        // history traversal
        let mut rl = seam_engine(Box::<crate::Vi>::default());

        let success_cond = "ls /tmp";

        rl.history
            .save(HistoryItem::from_command_line("ls -la"))
            .unwrap();
        rl.history
            .save(HistoryItem::from_command_line(success_cond))
            .unwrap();
        rl.history
            .save(HistoryItem::from_command_line("echo hi"))
            .unwrap();

        type_each(&mut rl, &[ch('l'), ch('s'), key(KeyCode::Esc)]);
        drive(&mut rl, &[ch('k')]);

        assert_eq!(rl.editor.get_buffer(), success_cond);
    }

    #[test]
    fn vi_normal_k_off_end_uses_plain_walk() {
        // The complement of the prefix case: once the caret leaves the buffer
        // end (here `h` steps it onto 'l'), history nav falls back to plain
        // bash-style traversal and returns the most recent entry overall, not a
        // prefix match.
        let mut rl = seam_engine(Box::<crate::Vi>::default());

        rl.history
            .save(HistoryItem::from_command_line("ls -la"))
            .unwrap();
        rl.history
            .save(HistoryItem::from_command_line("ls /tmp"))
            .unwrap();
        rl.history
            .save(HistoryItem::from_command_line("echo hi"))
            .unwrap();

        type_each(&mut rl, &[ch('l'), ch('s'), key(KeyCode::Esc)]);
        drive(&mut rl, &[ch('h')]); // caret off the end, onto 'l'
        drive(&mut rl, &[ch('k')]);

        assert_eq!(rl.editor.get_buffer(), "echo hi");
    }

    #[test]
    fn vi_hl_cross_newline_at_engine_seam() {
        // `h`/`l` keys, driven through the vi parser, cross the line terminator
        // under the default cross-line policy. Buffer "ab\ncd".
        let mut rl = seam_engine(Box::<crate::Vi>::default());
        rl.run_edit_commands(&[EditCommand::InsertString("ab\ncd".into())]);
        drive(&mut rl, &[key(KeyCode::Esc)]); // vi normal
        rl.run_edit_commands(&[EditCommand::MoveToLineStart { select: false }]);
        assert_eq!(rl.editor.insertion_point(), 3); // 'c', start of line 2
        drive(&mut rl, &[ch('h')]); // crosses up to 'b' (end of line 1)
        assert_eq!(rl.editor.insertion_point(), 1);
        drive(&mut rl, &[ch('l')]); // crosses down to 'c' (start of line 2)
        assert_eq!(rl.editor.insertion_point(), 3);
    }

    fn editor_command_from_strs(command: &[&str], current_dir: impl AsRef<Path>) -> EditorCommand {
        let (program, args) = command.split_first().unwrap();
        let mut command = Command::new(program);
        command.args(args);
        command.current_dir(current_dir);
        command.env("REEDLINE_TEST_KEEP", "kept");
        command.env_remove("REEDLINE_TEST_DROP");
        EditorCommand::new(command)
    }

    fn command_into_string(command: Command) -> String {
        use std::iter::once;

        once(command.get_program())
            .chain(command.get_args())
            .map(|os_str| os_str.to_str().unwrap())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[rstest]
    #[case(&["nano"], "nano foo.rs", false)]
    #[case(&["nano", "file.rs"], "nano file.rs foo.rs", false)]
    #[case(&["vim", "foo.rs"], "vim foo.rs", false)]
    #[case(&["code", "--goto", "{file}:{line}:{col}"], "code --goto foo.rs:2:4", true)]
    #[case(&["hx", "{file}:{line}:{col}"], "hx foo.rs:2:4", true)]
    #[case(&["nvim", "{file}", "\"call cursor({line}, {col})\""], "nvim foo.rs \"call cursor(2, 4)\"", true)]
    #[case(&["vim", "+{line}", "{file}"], "vim +2 foo.rs", true)]
    #[case(&["emacs", "+{line}:{col}", "{file}"], "emacs +2:4 foo.rs", true)]
    #[case(&["emacs", "+{line}:{col}"], "emacs +2:4 foo.rs", true)]
    #[case(&["emacs", "+{line}:{col}", "foo.rs"], "emacs +2:4 foo.rs", true)]
    fn render_editor_command_with_template(
        #[case] command: &[&str],
        #[case] expected: &str,
        #[case] is_template: bool,
    ) {
        let current_dir = "test-dir";

        let line_editor = Reedline::create().with_buffer_editor(
            editor_command_from_strs(command, current_dir),
            PathBuf::from("foo.rs"),
        );
        let buffer_editor = line_editor.buffer_editor.as_ref().unwrap();

        assert_eq!(buffer_editor.command.is_template(), is_template);

        let line_buffer = {
            let mut line_buffer = LineBuffer::new();
            line_buffer.insert_str("a mulatto\n");
            line_buffer.insert_str("an albino\n");
            line_buffer.insert_str("a mosquito\n");
            line_buffer.insert_str("my libido\n");
            // Second line, just past the space in "an albino".
            line_buffer.set_insertion_point("a mulatto\nan ".len());
            line_buffer
        };

        let actual = buffer_editor.build_command(&line_buffer);

        let current_dir = current_dir.as_ref();
        assert_eq!(actual.get_current_dir(), Some(current_dir));

        // nushell hands its `$env` to the editor through `envs`, so the
        // rendered command has to keep both overrides and removals.
        let envs: Vec<_> = actual.get_envs().collect();
        assert!(envs.contains(&(OsStr::new("REEDLINE_TEST_KEEP"), Some(OsStr::new("kept")))));
        assert!(envs.contains(&(OsStr::new("REEDLINE_TEST_DROP"), None)));

        assert_eq!(command_into_string(actual), expected);
    }

    /// Only an argument holding a placeholder goes through a string, so the
    /// others reach the editor byte for byte.
    #[cfg(unix)]
    #[test]
    fn render_keeps_arguments_without_placeholders_as_given() {
        use std::os::unix::ffi::OsStrExt;

        let raw = OsStr::from_bytes(b"--dir=\xff");
        let mut command = Command::new("vim");
        command.arg(raw).arg("+{line}");

        let rendered = EditorCommand::new(command).render("foo.rs", 2, 1);

        assert_eq!(rendered, [raw, OsStr::new("+2"), OsStr::new("foo.rs")]);
    }

    const STATUS_TEXT: &str = "status-from-the-host";

    /// Answers [`STATUS_TEXT`] and counts the times it is asked.
    struct CountingStatus(Arc<std::sync::atomic::AtomicUsize>);

    impl StatusLine for CountingStatus {
        fn status(&mut self, _line: &str, _pos: usize, _columns: u16, _color: bool) -> String {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            STATUS_TEXT.to_string()
        }
    }

    /// An engine with `ls` typed and a [`CountingStatus`], with its count.
    fn engine_with_status_line() -> (Reedline, Arc<std::sync::atomic::AtomicUsize>) {
        let asked = Arc::default();
        let mut rl = seam_engine(Box::<crate::Emacs>::default())
            .with_status_line(Box::new(CountingStatus(Arc::clone(&asked))));
        drive(&mut rl, &[ch('l'), ch('s')]);
        (rl, asked)
    }

    /// What one repaint writes to an 80-column terminal `height` rows tall.
    fn repaint_output_on(rl: &mut Reedline, height: u16) -> String {
        repaint_output_with(rl, &short_prompt(), height)
    }

    /// [`repaint_output_on`] with `prompt` in place of the default one.
    fn repaint_output_with(rl: &mut Reedline, prompt: &dyn Prompt, height: u16) -> String {
        rl.painter = Painter::new(W::capture());
        // Size first: `handle_resize` invalidates the anchor the next line pins.
        rl.painter.handle_resize(80, height);
        rl.painter.force_prompt_anchored_for_test(0);
        rl.repaint(prompt).unwrap();
        String::from_utf8_lossy(rl.painter.captured_for_test()).into_owned()
    }

    // The status line describes the line in the buffer, a recalled one too.
    // Submit hides it with the hint, and history search paints neither.
    #[rstest]
    #[case::editing(|_: &mut Reedline| {}, true)]
    #[case::walking_history(|rl: &mut Reedline| rl.input_mode = InputMode::HistoryTraversal, true)]
    #[case::submitting(|rl: &mut Reedline| rl.hide_hints = true, false)]
    #[case::history_search(Reedline::enter_history_search, false)]
    fn status_line_shows_except_on_submit_and_in_history_search(
        #[case] enter: fn(&mut Reedline),
        #[case] shown: bool,
    ) {
        let (mut rl, _) = engine_with_status_line();

        enter(&mut rl);

        assert_eq!(repaint_output_on(&mut rl, 24).contains(STATUS_TEXT), shown);
    }

    // A buffer filling the screen leaves no row for the status line, so the
    // host is not asked for text that would be thrown away.
    #[test]
    fn status_line_is_not_asked_for_without_a_row_to_draw_it() {
        let (mut rl, asked) = engine_with_status_line();
        let before = asked.load(std::sync::atomic::Ordering::Relaxed);

        let output = repaint_output_on(&mut rl, 1);

        assert!(!output.contains(STATUS_TEXT));
        assert_eq!(asked.load(std::sync::atomic::Ordering::Relaxed), before);
    }

    #[test]
    fn disabled_status_line_is_never_asked() {
        let asked = Arc::default();
        let mut rl = seam_engine(Box::<crate::Emacs>::default())
            .with_status_line(Box::new(CountingStatus(Arc::clone(&asked))))
            .disable_status_line();

        let output = repaint_output_on(&mut rl, 24);

        assert!(!output.contains(STATUS_TEXT));
        assert_eq!(asked.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    // Sixty completions in four columns make a grid of 15 rows, taller than
    // the screen. It is cut to the 7 rows below the status line, rather than
    // take them back and paint as a large buffer, which draws no status line.
    #[test]
    fn status_line_stays_above_a_columnar_menu_taller_than_the_screen() {
        let words = (0..60).map(|index| format!("ls{index:02}")).collect();
        let (rl, _) = engine_with_status_line();
        // Plain, so each entry reaches the output in one piece.
        let mut rl = rl
            .with_ansi_colors(false)
            .with_completer(Box::new(DefaultCompleter::new(words)))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(
                ColumnarMenu::default().with_name("completion_menu"),
            )));
        rl.handle_event(
            &short_prompt(),
            ReedlineEvent::Menu("completion_menu".to_string()),
        )
        .expect("menu opens");

        let output = repaint_output_on(&mut rl, 10);

        assert!(output.contains(STATUS_TEXT));
        assert!(output.contains("ls27"));
        assert!(!output.contains("ls28"));
    }

    /// An open menu hides the hint, so a hint wrapping over rows must not
    /// shorten the menu cut below the status line.
    #[test]
    fn columnar_menu_below_the_status_line_ignores_the_hidden_hint() {
        let words = (0..60).map(|index| format!("ls{index:02}")).collect();
        let hint: &'static str = "x".repeat(200).leak();
        let (rl, _) = engine_with_status_line();
        let mut rl = rl
            .with_ansi_colors(false)
            .with_hinter(Box::new(FixedHinter(hint)))
            .with_completer(Box::new(DefaultCompleter::new(words)))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(
                ColumnarMenu::default().with_name("completion_menu"),
            )));
        rl.handle_event(
            &short_prompt(),
            ReedlineEvent::Menu("completion_menu".to_string()),
        )
        .expect("menu opens");

        let output = repaint_output_on(&mut rl, 10);

        assert!(output.contains(STATUS_TEXT));
        assert!(!output.contains(hint));
        assert!(output.contains("ls27"));
        assert!(!output.contains("ls28"));
    }

    /// The case settling has to cover with no menu open: the menu that asked for
    /// completions closed while the request ran, and the background work ran a
    /// picker that scrolled the screen up to make room below the prompt, as
    /// `fzf --height` does, put the cursor back on the prompt (#1130) and marked
    /// the signal. The next keystroke has to find the prompt where it moved to, not
    /// draw a second one at the row it left.
    #[test]
    fn a_picker_scrolling_after_the_menu_closed_moves_the_prompt() {
        let mut reedline = Reedline::create()
            .with_ansi_colors(false)
            .with_completer(Box::new(DeferredCompleter::pending(&["crates"])))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(
                ColumnarMenu::default().with_name("completion_menu"),
            )));
        reedline.painter = Painter::new(W::screen(30, 6));
        reedline.painter.handle_resize(30, 6);
        let prompt = DefaultPrompt::new(
            crate::DefaultPromptSegment::Basic(String::from("p")),
            crate::DefaultPromptSegment::Empty,
        );
        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("c"))]);
        reedline.painter.force_prompt_anchored_for_test(4);
        reedline
            .handle_event(
                &prompt,
                ReedlineEvent::Menu(String::from("completion_menu")),
            )
            .unwrap();
        reedline.repaint(&prompt).unwrap();
        reedline.handle_event(&prompt, ReedlineEvent::Esc).unwrap();
        reedline.painter.force_prompt_anchored_for_test(4);
        reedline.repaint(&prompt).unwrap();
        assert!(!menu_is_active(&reedline));

        // Three rows of room made at the bottom, the cursor back on the prompt.
        reedline
            .painter
            .host_output_for_test(b"\x1b[6;1H\n\n\n\x1b[2;5H");
        reedline.terminal_taken_signal().took_terminal();
        reedline.settle_completions(&prompt).unwrap();
        reedline
            .handle_event(
                &prompt,
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('r')]),
            )
            .unwrap();
        reedline.repaint(&prompt).unwrap();

        let rows = reedline.painter.screen_rows_for_test();
        assert_eq!(rows[1], "p> cr", "{rows:?}");
        assert_eq!(
            rows.iter().filter(|row| row.starts_with("p> ")).count(),
            1,
            "{rows:?}"
        );
    }

    /// A completer over fixed words that, given a signal, marks it on every call, as a
    /// completer running an interactive picker on each call would.
    struct PickerCompleter {
        words: DefaultCompleter,
        signal: Option<TerminalTakenSignal>,
    }

    impl Completer for PickerCompleter {
        fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
            if let Some(signal) = &self.signal {
                signal.took_terminal();
            }
            self.words.complete(line, pos)
        }
    }

    /// How a host's completers tell reedline about the terminal in
    /// [`typing_under_a_menu_queries_the_cursor`].
    #[derive(Clone, Copy, Debug)]
    enum TerminalUse {
        /// The completer never marks the signal, as one that only computes.
        Untouched,
        /// The completer marks the signal on every call.
        Taken,
    }

    /// An engine on a 30x6 screen with a completion menu open over "c", its prompt
    /// anchored at row 4, and a [`PickerCompleter`] set up for `terminal_use`.
    fn engine_with_picker_menu(terminal_use: TerminalUse, prompt: &dyn Prompt) -> Reedline {
        let mut reedline =
            Reedline::create()
                .with_ansi_colors(false)
                .with_menu(ReedlineMenu::EngineCompleter(Box::new(
                    ColumnarMenu::default().with_name("completion_menu"),
                )));
        reedline.painter = Painter::new(W::screen(30, 6));
        reedline.painter.handle_resize(30, 6);
        let signal = match terminal_use {
            TerminalUse::Untouched => None,
            TerminalUse::Taken => Some(reedline.terminal_taken_signal()),
        };
        let mut reedline = reedline.with_completer(Box::new(PickerCompleter {
            words: DefaultCompleter::new_with_wordlen(
                vec![String::from("crates"), String::from("crash")],
                1,
            ),
            signal,
        }));
        reedline.run_edit_commands(&[EditCommand::InsertString(String::from("c"))]);
        reedline.painter.force_prompt_anchored_for_test(4);
        // The cursor where the prompt is, for the paint that measures it.
        reedline.painter.host_output_for_test(b"\x1b[5;1H");
        reedline
            .handle_event(prompt, ReedlineEvent::Menu(String::from("completion_menu")))
            .unwrap();
        reedline.repaint(prompt).unwrap();
        assert!(menu_is_active(&reedline));
        assert_eq!(reedline.painter.screen_rows_for_test()[4], "p| c");
        reedline
    }

    fn picker_prompt() -> DefaultPrompt {
        DefaultPrompt::new(
            crate::DefaultPromptSegment::Basic(String::from("p")),
            crate::DefaultPromptSegment::Empty,
        )
    }

    /// Each keystroke under an open menu runs the completer as the menu repaints. Only
    /// a call that marked the signal costs a cursor query.
    #[rstest]
    #[case::untouched(TerminalUse::Untouched, 0)]
    #[case::taken(TerminalUse::Taken, 2)]
    fn typing_under_a_menu_queries_the_cursor(
        #[case] terminal_use: TerminalUse,
        #[case] queries: usize,
    ) {
        let prompt = picker_prompt();
        let mut reedline = engine_with_picker_menu(terminal_use, &prompt);
        let before = reedline.painter.cursor_queries_for_test();

        for c in ['r', 'a'] {
            reedline
                .handle_event(
                    &prompt,
                    ReedlineEvent::Edit(vec![EditCommand::InsertChar(c)]),
                )
                .unwrap();
            reedline.repaint(&prompt).unwrap();
        }

        assert!(menu_is_active(&reedline));
        assert_eq!(
            reedline.painter.cursor_queries_for_test() - before,
            queries,
            "{terminal_use:?}"
        );
    }

    /// The case the signal exists for: a completer running a picker that scrolled the
    /// screen up and put the cursor back on the prompt, as `fzf --height` does (#1130).
    /// The completer runs while the menu repaints, after the keystroke was handled, so
    /// the mark has to reach that same paint.
    #[test]
    fn a_picker_marking_the_signal_moves_the_prompt() {
        let prompt = picker_prompt();
        let mut reedline = engine_with_picker_menu(TerminalUse::Taken, &prompt);

        // Three rows of room made at the bottom, the cursor back on the prompt.
        reedline
            .painter
            .host_output_for_test(b"\x1b[6;1H\n\n\n\x1b[2;5H");
        reedline
            .handle_event(
                &prompt,
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('r')]),
            )
            .unwrap();
        reedline.repaint(&prompt).unwrap();

        let rows = reedline.painter.screen_rows_for_test();
        assert_eq!(rows[1], "p| cr", "{rows:?}");
        assert_eq!(
            rows.iter().filter(|row| row.starts_with("p| ")).count(),
            1,
            "{rows:?}"
        );
    }

    /// A mark left from before a line started costs nothing: measuring the prompt's
    /// position for the new line already reflects it.
    #[test]
    fn a_mark_before_the_line_starts_is_already_measured() {
        let mut reedline = Reedline::create();
        reedline.painter = Painter::new(W::screen(30, 6));
        let signal = reedline.terminal_taken_signal();
        signal.took_terminal();

        reedline
            .painter
            .initialize_prompt_position_with_size((30, 6), None)
            .unwrap();
        let measured = reedline.painter.cursor_queries_for_test();
        reedline.repaint(&DefaultPrompt::default()).unwrap();

        assert_eq!(reedline.painter.cursor_queries_for_test(), measured);
    }

    /// Settling a request that outlived its menu trusts the anchor, since a completer
    /// that took the terminal would have marked the signal.
    #[test]
    fn settling_without_a_menu_trusts_the_anchor() {
        let mut reedline = Reedline::create()
            .with_completer(Box::new(DeferredCompleter::pending(&["crates"])))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(
                ColumnarMenu::default().with_name("completion_menu"),
            )));
        reedline.painter.force_prompt_anchored_for_test(0);

        reedline
            .settle_completions(&DefaultPrompt::default())
            .unwrap();

        assert!(reedline.painter.prompt_anchor_is_verified_for_test());
    }

    /// A menu event leaves the anchor alone, whether it runs the completer or not: the
    /// painter reads the signal before it draws. `MenuNext` splices a partial
    /// completion and queries, `MenuPrevious` only moves.
    #[rstest]
    #[case::next_queries_the_completer(ReedlineEvent::MenuNext)]
    #[case::previous_only_moves(ReedlineEvent::MenuPrevious)]
    #[case::next_page(ReedlineEvent::MenuPageNext)]
    fn menu_events_leave_the_anchor_to_the_signal(#[case] event: ReedlineEvent) {
        let mut reedline = engine_with_partial_completion_menu();
        reedline.painter.force_prompt_anchored_for_test(0);

        reedline
            .handle_event(&DefaultPrompt::default(), event)
            .unwrap();

        assert!(reedline.painter.prompt_anchor_is_verified_for_test());
    }

    const FOOTER_TEXT: &str = "footer-from-the-prompt";

    /// [`DefaultPrompt`] with the second field as its footer.
    struct FooterPrompt(DefaultPrompt, &'static str);

    impl Prompt for FooterPrompt {
        fn render_prompt_left(&self) -> Cow<'_, str> {
            self.0.render_prompt_left()
        }
        fn render_prompt_right(&self) -> Cow<'_, str> {
            self.0.render_prompt_right()
        }
        fn render_prompt_indicator(&self, mode: PromptEditMode) -> Cow<'_, str> {
            self.0.render_prompt_indicator(mode)
        }
        fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
            self.0.render_prompt_multiline_indicator()
        }
        fn render_prompt_history_search_indicator(
            &self,
            search: PromptHistorySearch,
        ) -> Cow<'_, str> {
            self.0.render_prompt_history_search_indicator(search)
        }
        fn render_prompt_footer(&self, screen_width: u16) -> Cow<'_, str> {
            // `{width}` stands in for the width the footer is asked with.
            self.1.replace("{width}", &screen_width.to_string()).into()
        }
    }

    /// A [`FooterPrompt`] with [`FOOTER_TEXT`] as its footer.
    fn footer_prompt() -> FooterPrompt {
        FooterPrompt(short_prompt(), FOOTER_TEXT)
    }

    /// Whether the status line, the last menu entry and the footer's last
    /// line are drawn, with `menu` open below a status line, on a screen
    /// `height` rows tall.
    fn status_menu_footer_drawn(
        menu: ReedlineMenu,
        footer: &'static str,
        height: u16,
    ) -> (bool, bool, bool) {
        let words = ["ls01", "ls02", "ls03"].map(String::from).to_vec();
        let (rl, _) = engine_with_status_line();
        let mut rl = rl
            .with_ansi_colors(false)
            .with_completer(Box::new(DefaultCompleter::new(words)))
            .with_menu(menu);
        let prompt = FooterPrompt(short_prompt(), footer);
        rl.handle_event(&prompt, ReedlineEvent::Menu("completion_menu".to_string()))
            .expect("menu opens");

        let output = repaint_output_with(&mut rl, &prompt, height);

        (
            output.contains(STATUS_TEXT),
            output.contains("ls03"),
            output.contains("foot2"),
        )
    }

    /// A footer never costs the status line or a menu their rows: when a menu
    /// needs them back, the footer gives way first, at every height. It shows
    /// once the screen has its own rows to spare above what the status line
    /// needs, however tall the menu.
    #[rstest]
    #[case::ide(|| ReedlineMenu::EngineCompleter(Box::new(
        crate::IdeMenu::default().with_name("completion_menu"),
    )))]
    #[case::columnar(|| ReedlineMenu::EngineCompleter(Box::new(
        ColumnarMenu::default().with_name("completion_menu"),
    )))]
    #[case::list(|| ReedlineMenu::EngineCompleter(Box::new(
        ListMenu::default().with_name("completion_menu"),
    )))]
    #[case::description(|| ReedlineMenu::EngineCompleter(Box::new(
        crate::DescriptionMenu::default().with_name("completion_menu"),
    )))]
    fn footer_gives_way_to_the_status_line_and_a_menu(#[case] menu: fn() -> ReedlineMenu) {
        for height in 3..=30 {
            let (status, entry, _) = status_menu_footer_drawn(menu(), "", height);
            let (status_with_footer, entry_with_footer, _) =
                status_menu_footer_drawn(menu(), "foot1\nfoot2", height);
            assert_eq!(
                (status_with_footer, entry_with_footer),
                (status, entry),
                "status line and menu at height {height}"
            );
        }
        let status_from = (3..=30).find(|&height| status_menu_footer_drawn(menu(), "", height).0);
        let footer_from =
            (3..=30).find(|&height| status_menu_footer_drawn(menu(), "foot1\nfoot2", height).2);
        assert!(
            status_from.is_some(),
            "status line drawn once there is room"
        );
        assert_eq!(footer_from, status_from.map(|height| height + 2));
    }

    /// The footer takes the row after the status line.
    #[test]
    fn footer_is_drawn_below_the_status_line() {
        let (mut rl, _) = engine_with_status_line();
        let rl = &mut rl;
        let output = repaint_output_with(rl, &footer_prompt(), 10);

        let status_at = output.find(STATUS_TEXT).expect("status drawn");
        let footer_at = output.find(FOOTER_TEXT).expect("footer drawn");
        assert_eq!(&output[status_at + STATUS_TEXT.len()..footer_at], "\r\n");
    }

    #[test]
    fn footer_is_asked_with_the_screen_width() {
        let (mut rl, _) = engine_with_status_line();
        let prompt = FooterPrompt(short_prompt(), "width={width}");

        let output = repaint_output_with(&mut rl, &prompt, 10);

        assert!(output.contains("width=80"), "{output:?}");
    }

    #[test]
    fn footer_is_drawn_without_a_status_line() {
        let mut rl = seam_engine(Box::<crate::Emacs>::default());
        drive(&mut rl, &[ch('l'), ch('s')]);

        let output = repaint_output_with(&mut rl, &footer_prompt(), 10);

        assert!(output.contains(FOOTER_TEXT));
    }

    /// One row free below the buffer: the status line keeps it.
    #[test]
    fn footer_gives_way_to_the_status_line_first() {
        let (mut rl, _) = engine_with_status_line();

        let output = repaint_output_with(&mut rl, &footer_prompt(), 3);

        assert!(output.contains(STATUS_TEXT));
        assert!(!output.contains(FOOTER_TEXT));
    }

    /// A menu taller than the screen is cut below both, as it is below the
    /// status line alone, a row shorter.
    #[test]
    fn columnar_menu_is_cut_below_status_line_and_footer() {
        let words = (0..60).map(|index| format!("ls{index:02}")).collect();
        let (rl, _) = engine_with_status_line();
        let mut rl = rl
            .with_ansi_colors(false)
            .with_completer(Box::new(DefaultCompleter::new(words)))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(
                ColumnarMenu::default().with_name("completion_menu"),
            )));
        rl.handle_event(
            &footer_prompt(),
            ReedlineEvent::Menu("completion_menu".to_string()),
        )
        .expect("menu opens");

        let output = repaint_output_with(&mut rl, &footer_prompt(), 10);

        assert!(output.contains(STATUS_TEXT));
        assert!(output.contains(FOOTER_TEXT));
        assert!(output.contains("ls23"));
        assert!(!output.contains("ls24"));
    }

    #[test]
    fn footer_is_hidden_once_the_line_is_submitted() {
        let (mut rl, _) = engine_with_status_line();
        rl.hide_hints = true;

        let output = repaint_output_with(&mut rl, &footer_prompt(), 10);

        assert!(!output.contains(FOOTER_TEXT));
    }

    /// Typing below a status line, with and without a footer, writes the
    /// key over the previous paint: nothing is erased before it, and the
    /// status line stays as it is, not written again.
    #[rstest]
    #[case::status_line_only("")]
    #[case::with_a_footer("foot1\nfoot2")]
    fn typing_under_a_status_line_draws_in_place(#[case] footer: &'static str) {
        let (mut rl, _) = engine_with_status_line();
        let prompt = FooterPrompt(short_prompt(), footer);
        repaint_output_with(&mut rl, &prompt, 10);
        let start = rl.painter.captured_for_test().len();

        drive(&mut rl, &[ch('x')]);
        rl.repaint(&prompt).unwrap();

        let paint = String::from_utf8_lossy(&rl.painter.captured_for_test()[start..]).into_owned();
        let typed_at = paint.find('x').expect("key drawn");
        assert!(!paint[..typed_at].contains("\x1b[J"), "{paint:?}");
        assert!(!paint.contains(STATUS_TEXT), "{paint:?}");
        assert_eq!(paint.contains("foot2"), !footer.is_empty(), "{paint:?}");
    }

    #[test]
    fn the_editor_file_lives_for_one_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buffer.nu");

        let file = EditorFile::create(&path, "ls | length\n\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "mode {mode:o}");
        }
        assert_eq!(file.read().unwrap(), "ls | length");

        drop(file);
        assert!(!path.exists(), "the buffer outlived the edit");
    }

    #[test]
    fn a_stale_editor_file_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buffer.nu");
        fs::write(&path, "left over from a crash").unwrap();

        let file = EditorFile::create(&path, "fresh").unwrap();
        assert_eq!(file.read().unwrap(), "fresh");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_at_the_editor_path_is_not_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::write(&target, "untouched").unwrap();
        let path = dir.path().join("buffer.nu");
        std::os::unix::fs::symlink(&target, &path).unwrap();

        let _file = EditorFile::create(&path, "buffer").unwrap();
        assert!(!fs::symlink_metadata(&path).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");
    }

    /// A click that comes after a resize in the same batch was made on the
    /// resized screen. The layout of the last paint says nothing about it, so
    /// it moves no cursor, whichever sizes follow it.
    #[rstest]
    #[case::alone(&[], &[], 1)]
    #[case::before_a_resize(&[], &[(30, 10)], 1)]
    #[case::after_a_resize(&[(30, 10)], &[], 5)]
    #[case::between_two(&[(30, 10)], &[(40, 10)], 5)]
    fn a_click_is_mapped_by_the_layout_it_was_made_on(
        #[case] before: &[(u16, u16)],
        #[case] after: &[(u16, u16)],
        #[case] insertion_point: usize,
    ) {
        let mut rl =
            seam_engine(Box::<crate::Emacs>::default()).with_mouse_click(MouseClickMode::Enabled);
        rl.run_edit_commands(&[EditCommand::InsertString("hello".into())]);
        repaint_output(&mut rl);
        // The prompt is `p` and its indicator, and the click is on the `e`.
        let column = u16::try_from("p> h".len()).unwrap();
        let click = Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        let resize = |sizes: &[(u16, u16)]| {
            let events = sizes.iter().map(|(x, y)| Event::Resize(*x, *y));
            events.collect::<Vec<_>>()
        };

        let events = [resize(before), vec![click], resize(after)].concat();
        let _ = rl.process_input_batch(&short_prompt(), events).unwrap();

        assert_eq!(rl.current_insertion_point(), insertion_point);
        if let Some((width, _)) = before.iter().chain(after).next_back() {
            assert_eq!(rl.painter.screen_width(), *width);
        }
    }
}

// Show everything reedline can draw in one program.
// cargo run --example demo
// cargo run --example demo -- --vi --anchor=bottom
//
// Flags, in any order:
//   --vi | --helix   the edit mode to start in (emacs without one)
//   --anchor=<row>   hold the prompt to a screen row: `top`, `bottom`, a row
//                    counted from 0, or from the last one, which is -1 (below
//                    the output without one)
//
// Type `help` at the prompt for the keys and for the commands that change the
// prompt, the status line and the footer while the demo runs.

use std::borrow::Cow;
use std::env::temp_dir;
use std::hash::{BuildHasher, RandomState};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use {
    crossterm::{
        cursor::SetCursorStyle,
        event::{KeyCode, KeyModifiers},
    },
    nu_ansi_term::{Color, Style},
    reedline::{
        default_emacs_keybindings, default_vi_insert_keybindings, default_vi_normal_keybindings,
        default_vi_visual_keybindings, ColumnarMenu, DefaultHinter, DefaultValidator, EditCommand,
        EditMode, Emacs, ExampleHighlighter, Keybindings, ListMenu, Reedline, ReedlineEvent,
        ReedlineMenu, Signal, Vi,
    },
};

#[cfg(not(feature = "_sqlite"))]
use reedline::FileBackedHistory;
#[cfg(feature = "_sqlite")]
use reedline::HistoryTimestamp;
use reedline::{
    default_helix_insert_keybindings, default_helix_normal_keybindings,
    default_helix_select_keybindings, Helix,
};
use reedline::{Completer, CompletionResult, Span, Suggestion};
use reedline::{CursorConfig, MenuBuilder, OutputMode};
use reedline::{DescriptionMenu, History, HistorySessionId, IdeMenu, MouseClickMode, StatusLine};
use reedline::{Prompt, PromptAnchor, PromptHistorySearch, PromptHistorySearchStatus};
use reedline::{PromptEditMode, PromptHelixMode, PromptViMode};

/// Words the completer offers and the highlighter colours, each with the
/// description the menus show next to it.
const WORDS: &[(&str, &str)] = &[
    ("test", "the word the highlighter colours"),
    ("clear", "clear the screen and the scrollback"),
    ("exit", "leave the demo"),
    ("history 1", "a history entry"),
    ("history 2", "a history entry"),
    ("history 3", "a history entry"),
    ("history 4", "a history entry"),
    ("history 5", "a history entry"),
    ("logout", "leave the demo"),
    ("login", "start a session"),
    ("hello world", "a greeting"),
    ("hello world reedline", "a greeting for this crate"),
    ("hello world something", "a greeting for something"),
    ("hello world another", "a greeting for another"),
    ("hello world 1", "the first greeting"),
    ("hello world 2", "the second greeting"),
    ("hello world 3", "the third greeting"),
    ("hello world 4", "the fourth greeting"),
    (
        "hello another very large option for hello word that will force one column",
        "a suggestion too wide for more than one column",
    ),
    ("this is the reedline crate", "a sentence"),
    ("abaaacas", "shares the prefix `abaaa`"),
    ("abaaac", "shares the prefix `abaaa`"),
    ("abaaaxyc", "shares the prefix `abaaa`"),
    ("abaaarabc", "shares the prefix `abaaa`"),
    ("こんにちは世界", "wide characters: hello, world"),
    ("こんばんは世界", "wide characters: good evening, world"),
    ("emoji-😀", "an emoji in a suggestion"),
    ("emoji-🎉 party", "another emoji, then a space"),
    // Enough entries under one prefix to fill more than one menu page.
    ("git add", "add file contents to the index"),
    ("git am", "apply patches from a mailbox"),
    ("git bisect", "find the commit that introduced a bug"),
    ("git blame", "show who last changed each line"),
    ("git branch", "list, create or delete branches"),
    ("git checkout", "switch branches or restore files"),
    ("git cherry-pick", "apply the changes of existing commits"),
    ("git clean", "remove untracked files"),
    ("git clone", "clone a repository into a new directory"),
    ("git commit", "record changes to the repository"),
    ("git config", "get and set options"),
    ("git describe", "name a commit after the nearest tag"),
    ("git diff", "show changes between commits"),
    ("git fetch", "download objects and refs"),
    ("git grep", "print lines matching a pattern"),
    ("git init", "create an empty repository"),
    ("git log", "show commit logs"),
    ("git merge", "join two or more histories"),
    ("git mv", "move or rename a file"),
    ("git pull", "fetch and integrate another branch"),
    ("git push", "update remote refs"),
    ("git rebase", "reapply commits on top of another base"),
    ("git reflog", "show where the refs have been"),
    ("git remote", "manage the tracked repositories"),
    ("git reset", "reset the current HEAD"),
    ("git restore", "restore working tree files"),
    ("git revert", "revert existing commits"),
    ("git rm", "remove files from the tree and the index"),
    ("git show", "show an object"),
    ("git stash", "set the changes of a dirty tree aside"),
    ("git status", "show the working tree status"),
    ("git switch", "switch branches"),
    ("git tag", "create, list or delete tags"),
    ("git worktree", "manage several working trees"),
];

/// Commands that change the demo while it runs. The completer offers them too.
const DEMO_COMMANDS: &[(&str, &str)] = &[
    ("help", "print these commands and the keys"),
    ("prompt one", "left prompt on one row"),
    ("prompt two", "left prompt on two rows"),
    ("prompt newline", "left prompt ending in a newline"),
    ("right first", "right prompt on the first prompt row"),
    ("right last", "right prompt on the last prompt row"),
    ("right off", "no right prompt"),
    ("status on", "show the status line"),
    ("status off", "hide the status line"),
    ("footer on", "show the prompt footer"),
    ("footer off", "hide the prompt footer"),
    ("fill tabs", "next buffer: a line with tabs"),
    ("fill wide", "next buffer: emoji and CJK"),
    ("fill long", "next buffer: 300 characters"),
    ("fill lines", "next buffer: a block of five lines"),
    ("fill control", "next buffer: control characters"),
];

/// The key bindings the demo adds, for the banner and `help`.
const KEYS: &[(&str, &str)] = &[
    (
        "Tab / Shift-Tab",
        "columnar completion menu, forward / backward",
    ),
    ("F2", "IDE completion menu"),
    ("F3", "description menu"),
    ("Ctrl-X", "history menu, again for its next page"),
    ("Ctrl-R", "reverse history search"),
    ("Alt-Enter", "newline in the buffer"),
    ("Ctrl-O", "edit the buffer in `$VISUAL`, `$EDITOR` or `vi`"),
    ("F5 / F6 / F7", "switch to emacs / vi normal / helix normal"),
    (
        "mouse click",
        "move the cursor (terminals with OSC 133 clicks)",
    ),
    ("Ctrl-D", "quit"),
];

/// The edit mode the demo starts in.
#[derive(Clone, Copy)]
enum StartMode {
    Emacs,
    Vi,
    Helix,
}

/// What the command line asked for.
struct Options {
    mode: StartMode,
    anchor: PromptAnchor,
}

/// A row to start on counted from 0, or one to end on counted from the last
/// one, which is -1.
fn parse_row(row: &str) -> Option<PromptAnchor> {
    match row.strip_prefix('-') {
        Some(from_last) => {
            let free = from_last.parse::<u16>().ok()?.checked_sub(1)?;
            Some(PromptAnchor::Bottom(free))
        }
        None => row.parse().ok().map(PromptAnchor::Row),
    }
}

/// Reads the flags in any order. Two mode flags or an unknown one is an error.
fn parse_args(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut mode = None;
    let mut anchor = PromptAnchor::Flow;
    for arg in args {
        if let Some(row) = arg.strip_prefix("--anchor=") {
            anchor = match row {
                "top" => PromptAnchor::Row(0),
                "bottom" => PromptAnchor::Bottom(0),
                row => parse_row(row)
                    .ok_or_else(|| format!("`{row}` is no row to anchor the prompt to"))?,
            };
            continue;
        }
        let requested = match arg.as_str() {
            "--vi" => StartMode::Vi,
            "--helix" => StartMode::Helix,
            _ => return Err(format!("unknown argument `{arg}`")),
        };
        if mode.replace(requested).is_some() {
            return Err("`--vi` and `--helix` exclude each other".into());
        }
    }
    Ok(Options {
        mode: mode.unwrap_or(StartMode::Emacs),
        anchor,
    })
}

/// The rows the left prompt takes.
enum LeftPrompt {
    OneRow,
    TwoRows,
    /// One row of prompt, then the indicator alone on the next.
    TrailingNewline,
}

/// Where the right prompt goes.
enum RightPrompt {
    FirstRow,
    LastRow,
    Off,
}

/// A coloured prompt whose layout the demo commands change between lines.
struct DemoPrompt {
    left: LeftPrompt,
    right: RightPrompt,
    footer: bool,
    entered: usize,
}

impl Prompt for DemoPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        let name = Color::Green.bold().paint("reedline");
        let cwd = std::env::current_dir()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let cwd = Color::Blue.paint(cwd);
        match self.left {
            LeftPrompt::OneRow => format!("{name} {cwd} "),
            LeftPrompt::TwoRows => format!("{name} {cwd}\n{} ", Color::Green.paint("demo")),
            LeftPrompt::TrailingNewline => format!("{name} {cwd}\n"),
        }
        .into()
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        if matches!(self.right, RightPrompt::Off) {
            return "".into();
        }
        let time = jiff::ZonedDateTime::now().strftime("%m/%d/%Y %I:%M:%S %p");
        Color::Yellow.paint(time.to_string()).to_string().into()
    }

    fn render_prompt_indicator(&self, mode: PromptEditMode) -> Cow<'_, str> {
        let (color, text) = match mode {
            PromptEditMode::Default | PromptEditMode::Emacs => (Color::Magenta, "> ".into()),
            PromptEditMode::Vi(PromptViMode::Insert) => (Color::Green, "vi: ".into()),
            PromptEditMode::Vi(PromptViMode::Normal) => (Color::Yellow, "vi> ".into()),
            PromptEditMode::Vi(PromptViMode::Visual) => (Color::Cyan, "vi| ".into()),
            PromptEditMode::Helix(PromptHelixMode::Insert) => (Color::Green, "hx: ".into()),
            PromptEditMode::Helix(PromptHelixMode::Normal) => (Color::Yellow, "hx> ".into()),
            PromptEditMode::Helix(PromptHelixMode::Select) => (Color::Cyan, "hx| ".into()),
            PromptEditMode::Custom(name) => (Color::Magenta, format!("({name}) ")),
        };
        color.bold().paint(text).to_string().into()
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Color::DarkGray.paint("::: ").to_string().into()
    }

    fn render_prompt_history_search_indicator(
        &self,
        history_search: PromptHistorySearch,
    ) -> Cow<'_, str> {
        let prefix = match history_search.status {
            PromptHistorySearchStatus::Passing => "",
            PromptHistorySearchStatus::Failing => "failing ",
        };
        format!("({prefix}reverse-search: {}) ", history_search.term).into()
    }

    fn right_prompt_on_last_line(&self) -> bool {
        matches!(self.right, RightPrompt::LastRow)
    }

    fn render_prompt_footer(&self, screen_width: u16) -> Cow<'_, str> {
        if !self.footer {
            return "".into();
        }
        let entered = Color::Cyan.paint(format!("{} lines entered", self.entered));
        // One column short of the edge, since a line reaching the margin wraps
        // on some terminals.
        let hint = "`help` lists keys and commands";
        let pad = usize::from(screen_width)
            .saturating_sub(hint.len())
            .saturating_sub(1);
        let hint = Style::new().dimmed().paint(format!("{:pad$}{hint}", ""));
        format!("{entered}\n{hint}").into()
    }
}

/// The short prompt that replaces the full one on lines already submitted.
struct TransientPrompt;

impl Prompt for TransientPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        "".into()
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        "".into()
    }

    fn render_prompt_indicator(&self, _mode: PromptEditMode) -> Cow<'_, str> {
        "! ".into()
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        ": ".into()
    }

    fn render_prompt_history_search_indicator(
        &self,
        _history_search: PromptHistorySearch,
    ) -> Cow<'_, str> {
        "? ".into()
    }
}

/// A status line with the size of the buffer and the place of the cursor,
/// which `status on` and `status off` switch through the shared flag.
struct BufferInfo {
    enabled: Arc<AtomicBool>,
}

impl StatusLine for BufferInfo {
    fn status(&mut self, line: &str, pos: usize, _columns: u16, use_ansi_coloring: bool) -> String {
        // An empty status draws no row at all.
        if line.is_empty() || !self.enabled.load(Ordering::Relaxed) {
            return String::new();
        }
        let text = format!(
            "status: {} chars, {} lines, cursor at byte {pos}",
            line.chars().count(),
            line.split('\n').count(),
        );
        if use_ansi_coloring {
            Color::Cyan.paint(text).to_string()
        } else {
            text
        }
    }
}

/// Completes the words typed before the cursor against [`WORDS`] and
/// [`DEMO_COMMANDS`], with their descriptions.
struct DemoCompleter;

impl Completer for DemoCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        let line = line.get(..pos).unwrap_or(line);
        // The entries hold spaces, so the text to complete can start at any
        // word: `hello wo` offers `world` for `wo` and `hello world` for all
        // of it. The nearest word comes first.
        let word_starts = line
            .char_indices()
            .filter(|(_, c)| c.is_whitespace())
            .map(|(index, c)| index + c.len_utf8());
        let mut starts: Vec<usize> = std::iter::once(0).chain(word_starts).collect();
        starts.reverse();

        let mut suggestions = vec![];
        for start in starts {
            let typed = &line[start..];
            // Nothing typed after a space completes nothing. An empty line
            // offers every entry, so a menu opened on it has something to
            // show.
            if typed.is_empty() && !line.is_empty() {
                continue;
            }
            let mut matches: Vec<_> = WORDS
                .iter()
                .chain(DEMO_COMMANDS)
                .filter(|(word, _)| word.len() > typed.len() && word.starts_with(typed))
                .map(|(word, description)| Suggestion {
                    value: (*word).to_string(),
                    description: Some((*description).to_string()),
                    span: Span::new(start, pos),
                    ..Suggestion::default()
                })
                .collect();
            matches.sort_by(|a, b| a.value.cmp(&b.value));
            suggestions.append(&mut matches);
        }
        CompletionResult::fresh(suggestions)
    }
}

fn main() -> reedline::Result<()> {
    let options = match parse_args(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}\nusage: demo [--vi | --helix] [--anchor=top|bottom|<row>]");
            std::process::exit(2);
        }
    };
    print_banner(&options);

    // Setting history_per_session to true will allow the history to be isolated to the current session
    // Setting history_per_session to false will allow the history to be shared across all sessions
    let history_per_session = true;
    let mut history_session_id = if history_per_session {
        Reedline::create_history_session_id()
    } else {
        None
    };

    let status_enabled = Arc::new(AtomicBool::new(true));
    let mut line_editor = create_editor(
        &options,
        open_history(history_session_id)?,
        history_session_id,
        Arc::clone(&status_enabled),
    );
    let mut prompt = DemoPrompt {
        left: LeftPrompt::OneRow,
        right: RightPrompt::FirstRow,
        footer: true,
        entered: 0,
    };

    loop {
        let sig = line_editor.read_line(&prompt);

        match sig {
            Ok(Signal::CtrlD) => {
                break;
            }
            Ok(Signal::Success(buffer)) => {
                prompt.entered += 1;
                #[cfg(feature = "_sqlite")]
                let start = std::time::Instant::now();
                // save timestamp, cwd, hostname to history
                #[cfg(feature = "_sqlite")]
                if !buffer.is_empty() {
                    line_editor
                        .update_last_command_context(&|mut c: reedline::HistoryItem| {
                            c.start_timestamp = Some(HistoryTimestamp::now());
                            c.hostname =
                                Some(gethostname::gethostname().to_string_lossy().to_string());
                            c.cwd = std::env::current_dir()
                                .ok()
                                .map(|e| e.to_string_lossy().to_string());
                            c
                        })
                        .expect("todo: error handling");
                }
                let command = buffer.trim();
                if (command == "exit") || (command == "logout") {
                    break;
                }
                if run_history_command(command, &mut line_editor, &mut history_session_id)?
                    || run_demo_command(command, &mut line_editor, &mut prompt, &status_enabled)
                {
                    continue;
                }
                println!("Our buffer: {buffer}");
                #[cfg(feature = "_sqlite")]
                if !buffer.is_empty() {
                    line_editor
                        .update_last_command_context(&|mut c| {
                            c.duration = Some(start.elapsed());
                            c.exit_status = Some(0);
                            c
                        })
                        .expect("todo: error handling");
                }
            }
            Ok(Signal::CtrlC(_)) => {
                // Prompt has been cleared and should start on the next line
            }
            Ok(_) => {}
            Err(err) => {
                println!("Error: {err:?}");
            }
        }
    }

    println!();
    Ok(())
}

/// Says which edit mode is active and how to drive the demo.
fn print_banner(options: &Options) {
    let mode = match options.mode {
        StartMode::Emacs => "emacs",
        StartMode::Vi => "vi (--vi)",
        StartMode::Helix => "helix (--helix)",
    };
    println!("reedline demo");
    println!("  edit mode: {mode}");
    print_table(KEYS);
    println!("Type `help` for the commands that change the prompt while it runs.");
}

/// Prints the demo commands and the key bindings.
fn print_help() {
    println!("Commands:");
    print_table(DEMO_COMMANDS);
    print_table(&[
        ("clear", "clear the screen and the scrollback"),
        ("history", "print the history; also `history session`"),
        ("exit", "leave the demo"),
    ]);
    println!("Keys:");
    print_table(KEYS);
}

/// Prints `rows` as two aligned columns.
fn print_table(rows: &[(&str, &str)]) {
    for (name, description) in rows {
        println!("  {name:<16} {description}");
    }
}

/// Opens the history the feature set selects: sqlite or a plain file.
fn open_history(
    #[cfg_attr(not(feature = "_sqlite"), allow(unused_variables))] session: Option<
        HistorySessionId,
    >,
) -> reedline::Result<Box<dyn History>> {
    #[cfg(feature = "_sqlite")]
    let history = Box::new(
        reedline::SqliteBackedHistory::with_file(
            "history.sqlite3".into(),
            session,
            Some(HistoryTimestamp::now()),
        )
        .map_err(std::io::Error::other)?,
    );
    #[cfg(not(feature = "_sqlite"))]
    let history = Box::new(FileBackedHistory::with_file(50, "history.txt".into())?);
    Ok(history)
}

/// Builds the editor with every region reedline can draw switched on.
fn create_editor(
    options: &Options,
    history: Box<dyn History>,
    history_session_id: Option<HistorySessionId>,
    status_enabled: Arc<AtomicBool>,
) -> Reedline {
    let words = WORDS
        .iter()
        .chain(DEMO_COMMANDS)
        .map(|(word, _)| (*word).to_string())
        .collect();

    let line_editor = Reedline::create()
        .with_prompt_anchor(options.anchor)
        .with_history_session_id(history_session_id)
        .with_history(history)
        .with_history_exclusion_prefix(Some(" ".to_string()))
        .with_completer(Box::new(DemoCompleter))
        .with_quick_completions(true)
        .with_partial_completions(true)
        .with_cursor_config(cursor_config())
        .use_bracketed_paste(true)
        .use_kitty_keyboard_enhancement(true)
        .with_highlighter(Box::new(ExampleHighlighter::new(words)))
        .with_hinter(Box::new(
            DefaultHinter::default().with_style(Style::new().fg(Color::DarkGray)),
        ))
        .with_validator(Box::new(DefaultValidator))
        .with_status_line(Box::new(BufferInfo {
            enabled: status_enabled,
        }))
        .with_transient_prompt(Box::new(TransientPrompt))
        // Emits the OSC 133 prompt markers too, with click events requested.
        .with_mouse_click(MouseClickMode::EnabledWithOsc133)
        .with_ansi_colors(true);

    let line_editor = add_menus(line_editor);
    let line_editor = add_edit_modes(line_editor, options.mode);
    add_buffer_editor(line_editor)
}

/// Each mode names its shape. `None` would mean "leave the terminal as
/// is", which after a switch keeps the previous mode's shape.
fn cursor_config() -> CursorConfig {
    CursorConfig {
        emacs: Some(SetCursorStyle::BlinkingBar),
        vi_insert: Some(SetCursorStyle::BlinkingBar),
        vi_normal: Some(SetCursorStyle::SteadyBlock),
        vi_visual: Some(SetCursorStyle::SteadyUnderScore),
        hx_insert: Some(SetCursorStyle::BlinkingBar),
        hx_normal: Some(SetCursorStyle::SteadyBlock),
        hx_select: Some(SetCursorStyle::SteadyUnderScore),
    }
}

/// Registers the four menus under the names the key bindings open.
fn add_menus(line_editor: Reedline) -> Reedline {
    line_editor
        .with_menu(ReedlineMenu::EngineCompleter(Box::new(
            ColumnarMenu::default().with_name("completion_menu"),
        )))
        .with_menu(ReedlineMenu::EngineCompleter(Box::new(
            IdeMenu::default().with_name("ide_menu"),
        )))
        .with_menu(ReedlineMenu::EngineCompleter(Box::new(
            // By default this menu completes only what is typed after it
            // opens. Like the other two it takes the word before the cursor.
            DescriptionMenu::default()
                .with_name("description_menu")
                .with_only_buffer_difference(false),
        )))
        .with_menu(ReedlineMenu::HistoryMenu(Box::new(
            ListMenu::default()
                .with_name("history_menu")
                .with_output_mode(OutputMode::FullBuffer),
        )))
}

/// Every machine is registered so the F5 / F6 / F7 bindings can switch
/// between them; `start` only picks which one starts active.
fn add_edit_modes(line_editor: Reedline, start: StartMode) -> Reedline {
    let (active, standby) = match start {
        StartMode::Vi => (vi_edit_mode(), [emacs_edit_mode(), helix_edit_mode()]),
        StartMode::Helix => (helix_edit_mode(), [emacs_edit_mode(), vi_edit_mode()]),
        StartMode::Emacs => (emacs_edit_mode(), [vi_edit_mode(), helix_edit_mode()]),
    };
    standby.into_iter().fold(
        line_editor.with_edit_mode(active),
        Reedline::with_additional_edit_mode,
    )
}

/// Adds the editor Ctrl-O opens the buffer in: `$VISUAL`, else `$EDITOR`,
/// else `vi`, which not every system has. The variable may carry
/// arguments, as in `code --wait`.
fn add_buffer_editor(line_editor: Reedline) -> Reedline {
    let unique = RandomState::new().hash_one(std::process::id());
    let temp_file = temp_dir().join(format!("reedline-demo-{unique:x}.nu"));
    let editor = ["VISUAL", "EDITOR"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|editor| !editor.trim().is_empty())
        .unwrap_or_else(|| "vi".into());
    let mut words = editor.split_whitespace();
    let mut command = Command::new(words.next().unwrap_or("vi"));
    command.args(words);
    command.arg(&temp_file);
    line_editor.with_buffer_editor(command, temp_file)
}

/// Runs `command` if it is one of the history commands and says whether it
/// was.
fn run_history_command(
    command: &str,
    line_editor: &mut Reedline,
    history_session_id: &mut Option<HistorySessionId>,
) -> reedline::Result<bool> {
    match command {
        "clear" => line_editor.clear_scrollback()?,
        // Get the full history
        "history" => line_editor.print_history()?,
        // Get the history only pertinent to the current session
        "history session" => line_editor.print_history_session()?,
        // Get this history session identifier
        "history sessionid" => line_editor.print_history_session_id()?,
        // Toggle between the full history and the history pertinent to the current session
        "toggle history_session" => {
            // If we never created a history session ID, create one now
            if history_session_id.is_none() {
                *history_session_id = Reedline::create_history_session_id();
            }
            line_editor.toggle_history_session_matching(*history_session_id)?;
        }
        "clear-history" => line_editor
            .history_mut()
            .clear()
            .map_err(std::io::Error::other)?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// Runs `command` if it is one of [`DEMO_COMMANDS`] and says whether it was.
/// What it changes shows from the next prompt on.
fn run_demo_command(
    command: &str,
    line_editor: &mut Reedline,
    prompt: &mut DemoPrompt,
    status_enabled: &AtomicBool,
) -> bool {
    match command {
        "help" => print_help(),
        "prompt one" => prompt.left = LeftPrompt::OneRow,
        "prompt two" => prompt.left = LeftPrompt::TwoRows,
        "prompt newline" => prompt.left = LeftPrompt::TrailingNewline,
        "right first" => prompt.right = RightPrompt::FirstRow,
        "right last" => prompt.right = RightPrompt::LastRow,
        "right off" => prompt.right = RightPrompt::Off,
        "status on" => status_enabled.store(true, Ordering::Relaxed),
        "status off" => status_enabled.store(false, Ordering::Relaxed),
        "footer on" => prompt.footer = true,
        "footer off" => prompt.footer = false,
        _ => {
            let Some(text) = command.strip_prefix("fill ").and_then(fill_text) else {
                return false;
            };
            // The editor keeps what is inserted between two `read_line` calls,
            // so the next prompt opens with this text in its buffer.
            line_editor.run_edit_commands(&[EditCommand::InsertString(text)]);
        }
    }
    true
}

/// Text that is awkward to type and to paint, for `fill <what>`.
fn fill_text(what: &str) -> Option<String> {
    Some(match what {
        "tabs" => "one\ttwo\t\tthree\tend".into(),
        "wide" => "emoji 😀🎉👍 family 👨‍👩‍👧 CJK こんにちは世界 mixed 日本語 text".into(),
        "long" => "0123456789".repeat(30),
        "lines" => (1..=5)
            .map(|n| format!("line {n} of 5"))
            .collect::<Vec<_>>()
            .join("\n"),
        "control" => "bell \u{7} ctrl-a \u{1} end".into(),
        _ => return None,
    })
}

fn emacs_edit_mode() -> Box<dyn EditMode> {
    let mut keybindings = default_emacs_keybindings();
    add_menu_keybindings(&mut keybindings);
    add_switch_mode_keybindings(&mut keybindings);
    add_newline_keybinding(&mut keybindings);

    Box::new(Emacs::new(keybindings))
}

fn vi_edit_mode() -> Box<dyn EditMode> {
    let mut normal_keybindings = default_vi_normal_keybindings();
    let mut insert_keybindings = default_vi_insert_keybindings();
    let mut visual_keybindings = default_vi_visual_keybindings();

    for keybindings in [
        &mut normal_keybindings,
        &mut insert_keybindings,
        &mut visual_keybindings,
    ] {
        add_menu_keybindings(keybindings);
        add_switch_mode_keybindings(keybindings);
    }

    add_newline_keybinding(&mut insert_keybindings);

    Box::new(Vi::new(
        insert_keybindings,
        normal_keybindings,
        visual_keybindings,
    ))
}

fn helix_edit_mode() -> Box<dyn EditMode> {
    let mut normal_keybindings = default_helix_normal_keybindings();
    let mut insert_keybindings = default_helix_insert_keybindings();
    let mut select_keybindings = default_helix_select_keybindings();

    for keybindings in [
        &mut normal_keybindings,
        &mut insert_keybindings,
        &mut select_keybindings,
    ] {
        add_menu_keybindings(keybindings);
        add_switch_mode_keybindings(keybindings);
    }

    add_newline_keybinding(&mut insert_keybindings);

    Box::new(
        Helix::default()
            .with_insert_keybindings(insert_keybindings)
            .with_normal_keybindings(normal_keybindings)
            .with_select_keybindings(select_keybindings),
    )
}

/// F5, F6 and F7 jump to emacs, vi normal and helix normal from any table.
/// Function keys, since Alt arrives as an escape prefix on some terminals.
fn add_switch_mode_keybindings(keybindings: &mut Keybindings) {
    for (key, target) in [
        (KeyCode::F(5), PromptEditMode::Emacs),
        (KeyCode::F(6), PromptEditMode::Vi(PromptViMode::Normal)),
        (
            KeyCode::F(7),
            PromptEditMode::Helix(PromptHelixMode::Normal),
        ),
    ] {
        keybindings.add_binding(KeyModifiers::NONE, key, ReedlineEvent::SwitchMode(target));
    }
}

/// Tab, F2 and F3 open the three completion menus and Ctrl-X the history
/// menu. No default table binds a function key, so F2 and F3 are free in
/// every mode.
fn add_menu_keybindings(keybindings: &mut Keybindings) {
    keybindings.add_binding(
        KeyModifiers::CONTROL,
        KeyCode::Char('x'),
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::Menu("history_menu".to_string()),
            ReedlineEvent::MenuPageNext,
        ]),
    );

    keybindings.add_binding(
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        KeyCode::Char('x'),
        ReedlineEvent::MenuPagePrevious,
    );

    keybindings.add_binding(
        KeyModifiers::NONE,
        KeyCode::Tab,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::Menu("completion_menu".to_string()),
            ReedlineEvent::MenuNext,
            ReedlineEvent::Edit(vec![EditCommand::Complete]),
        ]),
    );

    keybindings.add_binding(
        KeyModifiers::SHIFT,
        KeyCode::BackTab,
        ReedlineEvent::MenuPrevious,
    );

    for (key, menu) in [
        (KeyCode::F(2), "ide_menu"),
        (KeyCode::F(3), "description_menu"),
    ] {
        keybindings.add_binding(
            KeyModifiers::NONE,
            key,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Menu(menu.to_string()),
                ReedlineEvent::MenuNext,
            ]),
        );
    }
}

fn add_newline_keybinding(keybindings: &mut Keybindings) {
    // This doesn't work for macOS
    keybindings.add_binding(
        KeyModifiers::ALT,
        KeyCode::Enter,
        ReedlineEvent::Edit(vec![EditCommand::InsertNewline]),
    );
}

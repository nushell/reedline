//! Random paints, resizes and host values against the painter. Nothing is
//! asserted about what is drawn, only that no mix of them panics.

use super::*;
use crate::menu::{Menu, MenuEvent, MenuSettings};
use crate::terminal_extensions::semantic_prompt::Osc133Markers;
use crate::{Completer, Editor, MenuPlacement, PromptHistorySearch, StyledText, Suggestion};
use nu_ansi_term::{Color, Style};
use std::borrow::Cow;

/// xorshift, so a failing seed can be run again.
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % end
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    /// Mostly tiny, now and then as large as it gets.
    fn number(&mut self) -> u16 {
        match self.below(12) {
            0 => u16::MAX,
            1 => u16::MAX - self.below(4) as u16,
            2 => self.below(100) as u16,
            _ => self.below(6) as u16,
        }
    }

    fn size(&mut self) -> (u16, u16) {
        let mut side = || match self.below(40) {
            0 => u16::MAX,
            1..=8 => 10 + self.below(20) as u16,
            _ => self.below(6) as u16,
        };
        (side(), side())
    }

    fn text(&mut self) -> String {
        const PIECES: &[&str] = &[
            "a",
            "word ",
            " ",
            "\n",
            "\n",
            "\r\n",
            "\r",
            "\t",
            "\0",
            "\x07",
            "\x7f",
            "\u{9b}",
            "あ",
            "\u{200b}",
            "\u{301}",
            "e\u{301}",
            "\u{feff}",
            "\u{202e}",
            "👨\u{200d}👩\u{200d}👧",
            "🇦🇹",
            "🇦",
            "1\u{fe0f}\u{20e3}",
            "👍🏽",
            // One grapheme eight columns wide.
            "\u{1100}\u{1100}\u{1100}\u{1100}",
            "\u{fdfd}",
            "\x1b",
            "\x1b[",
            "\x1b[31m",
            "\x1b[0m",
            "\x1b[7m",
            "\x1b[2J",
            "\x1b[5;5H",
            "\x1b]8;;http://x\x1b\\",
            "\x1b]8;;\x07",
            "\x1b]0;never closed",
            "\x1bあ",
            "\x1b[é",
            "\x1b(",
            "0123456789abcdef",
        ];
        let pieces = match self.below(10) {
            0 => 60,
            1..=3 => 0,
            _ => 1 + self.below(8),
        };
        (0..pieces)
            .map(|_| PIECES[self.below(PIECES.len())])
            .collect()
    }

    fn style(&mut self) -> Style {
        match self.below(4) {
            0 => Style::new().reverse(),
            1 => Style::new().fg(Color::Red),
            2 => Style::new().underline().on(Color::Blue),
            _ => Style::new(),
        }
    }
}

#[derive(Default)]
struct RandomPrompt {
    parts: [String; 4],
    right_on_last_line: bool,
}

impl Prompt for RandomPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.parts[0])
    }
    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.parts[1])
    }
    fn render_prompt_indicator(&self, _: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed(&self.parts[2])
    }
    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.parts[3])
    }
    fn render_prompt_history_search_indicator(&self, _: PromptHistorySearch) -> Cow<'_, str> {
        Cow::Borrowed(&self.parts[2])
    }
    fn right_prompt_on_last_line(&self) -> bool {
        self.right_on_last_line
    }
}

/// A host's menu, whose answers need not agree with each other.
struct RandomMenu {
    settings: MenuSettings,
    text: String,
    required: u16,
    min: u16,
    placement: MenuPlacement,
}

impl Menu for RandomMenu {
    fn settings(&self) -> &MenuSettings {
        &self.settings
    }
    fn is_active(&self) -> bool {
        true
    }
    fn set_active(&mut self, _: bool) {}
    fn clear_input(&mut self) {}
    fn menu_event(&mut self, _: MenuEvent) {}
    fn can_quick_complete(&self) -> bool {
        false
    }
    fn can_partially_complete(&mut self, _: bool, _: &mut Editor, _: &mut dyn Completer) -> bool {
        false
    }
    fn update_values(&mut self, _: &mut Editor, _: &mut dyn Completer) {}
    fn reset_position(&mut self) {}
    fn update_working_details(&mut self, _: &mut Editor, _: &mut dyn Completer, _: &Painter) {}
    fn replace_in_buffer(&self, _: &mut Editor) {}
    fn menu_required_lines(&self, _: u16) -> u16 {
        self.required
    }
    fn menu_string(&self, _: u16, _: bool) -> String {
        self.text.clone()
    }
    fn min_rows(&self) -> u16 {
        self.min
    }
    fn get_values(&self) -> &[Suggestion] {
        &[]
    }
    fn placement(&self, _: bool) -> MenuPlacement {
        self.placement
    }
}

/// What a paint draws, kept from one to the next so that most of a frame is
/// on screen already, as while typing.
#[derive(Default)]
struct Scene {
    prompt: RandomPrompt,
    runs: Vec<(Style, String)>,
    tail: [String; 3],
}

impl Scene {
    /// Change a part of it, or now and then nothing.
    fn change(&mut self, random: &mut Random) {
        match random.below(8) {
            0 => self.prompt.parts = std::array::from_fn(|_| random.text()),
            1 => self.prompt.right_on_last_line ^= true,
            2 => self.prompt.parts[random.below(4)] = random.text(),
            3 => self.tail = std::array::from_fn(|_| random.text()),
            4 => self.runs.clear(),
            5 if !self.runs.is_empty() => {
                let at = random.below(self.runs.len());
                self.runs.remove(at);
            }
            6 => {}
            _ => self.runs.push((random.style(), random.text())),
        }
    }
}

fn paint(painter: &mut Painter, scene: &mut Scene, random: &mut Random) {
    scene.change(random);
    let Scene { prompt, runs, tail } = &*scene;
    let coloring = random.one_in(2);
    let mut buffer = StyledText::new();
    for run in runs {
        buffer.push(run.clone());
    }
    let len = buffer.raw_string().len();
    // Any byte, also past the end and inside a character.
    let (at, from, to) = (
        random.below(len + 3),
        random.below(len + 3),
        random.below(len + 3),
    );
    buffer.style_range(from, to, random.style());
    let markers = painter.semantic_markers();
    let (before, after) = buffer.render_around_insertion_point(at, prompt, coloring, markers);
    let hint = crate::painting::continue_hint_lines(tail[0].clone(), prompt, coloring, markers);
    let (bare_before, bare_after) = buffer.render_buffer_around(at, coloring);
    let mut lines = PromptLines::new(
        prompt,
        PromptEditMode::Default,
        None,
        &before,
        &after,
        &hint,
    )
    .with_status(&tail[1], coloring)
    .with_footer(&tail[2], coloring);
    if !random.one_in(4) {
        lines = lines.with_bare_buffer(&bare_before, &bare_after);
    }
    let menu = random.one_in(3).then(|| {
        ReedlineMenu::EngineCompleter(Box::new(RandomMenu {
            settings: MenuSettings::default(),
            text: random.text(),
            required: random.number(),
            min: random.number(),
            placement: match random.one_in(2) {
                true => MenuPlacement::Block,
                false => MenuPlacement::Anchored {
                    column: random.number(),
                    width: random.number(),
                },
            },
        }))
    });

    // As the engine prepares a paint.
    let block_rows = match &menu {
        Some(menu) => {
            painter
                .measure_block_under_menu(
                    prompt,
                    &lines,
                    Some("m"),
                    menu.placement(coloring),
                    coloring,
                )
                .rows
        }
        None => painter.measure_block_rows(prompt, &lines, coloring),
    };
    let room = painter.status_room(block_rows);
    let (status, footer) = (
        painter.frame_rows_of(&lines.status),
        painter.frame_rows_of(&lines.footer),
    );
    painter.reserve_status_and_footer_rows(status, footer, room);
    let min = random.number();
    let _ = painter.menu_room_below_status(min);
    let _ = painter.kept_menu_rows(min);
    let _ = (painter.remaining_lines(), painter.remaining_lines_real());
    let _ = painter.repaint_buffer(
        prompt,
        &lines,
        PromptEditMode::Default,
        menu.as_ref(),
        coloring,
        &None,
    );
    let _ = painter.click_in_frame(random.number(), random.number(), &buffer.raw_string());
}

fn session(seed: u64) {
    let random = &mut Random::new(seed);
    let mut painter = Painter::new(W::sink());
    painter.term_is_dumb = random.one_in(8);
    painter.term_reflows = random.one_in(2);
    painter.right_prompt_margin = random.number();
    if random.one_in(2) {
        painter.set_semantic_markers(Some(Osc133Markers::boxed()));
    }
    let size = random.size();
    let _ = painter.initialize_prompt_position_with_size(size, None);
    let mut scene = Scene::default();

    for _ in 0..12 {
        // The terminal answers a cursor query, or it does not.
        painter.stdout.output = match random.below(20) {
            0..=8 => Output::Sink(std::io::sink(), None),
            9 => Output::FailOnce {
                captured: Vec::new(),
                remaining: random.below(200),
                failed: false,
            },
            10 => Output::Sink(std::io::sink(), Some((u16::MAX, u16::MAX))),
            _ => Output::Sink(std::io::sink(), Some((random.number(), random.number()))),
        };
        match random.below(16) {
            0 | 1 => {
                let (width, height) = random.size();
                painter.handle_resize(width, height);
            }
            // The window changed before the event of it is read.
            2 => {
                painter.stdout.terminal_is_now(random.size());
                painter.catch_up_with_terminal();
            }
            3 => {
                let messages = (0..random.below(4)).map(|_| random.text()).collect();
                let _ = painter.print_external_message(messages);
            }
            4 => {
                let state = painter.state_before_suspension();
                let state = random.one_in(2).then_some(&state);
                let _ = painter.initialize_prompt_position_with_size(random.size(), state);
            }
            5 => painter.terminal_taken_signal().took_terminal(),
            6 => painter.invalidate_prompt_start_row(),
            7 => {
                let _ = painter.move_cursor_to_end();
            }
            8 => painter.settle_floating_anchor(),
            9 if painter.painted_frame.is_some() => {
                painter.age_painted_frame_for_test(Duration::from_secs(2));
            }
            10 => {
                let _ = painter.paint_line(&random.text());
            }
            _ => {}
        }
        paint(&mut painter, &mut scene, random);
    }
}

#[test]
fn no_mix_of_sizes_and_host_values_panics() {
    for seed in 0..500 {
        // Shown with a failure, to run that session alone.
        println!("seed {seed}");
        session(seed);
    }
}

/// The cursor's row measured by one resize and the next one reporting no
/// rows: the prompt then has a row on a screen without any.
#[test]
fn a_resize_to_no_rows_after_a_measured_one_paints() {
    let mut painter = Painter::new(W::sink_with_cursor_at((0, 5)));
    painter.term_is_dumb = false;
    painter.handle_resize(20, 10);
    painter.stdout.output = Output::Sink(std::io::sink(), None);
    painter.handle_resize(20, 0);
    let prompt = crate::DefaultPrompt::default();
    let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, "ls", "", "");
    painter
        .repaint_buffer(&prompt, &lines, PromptEditMode::Default, None, false, &None)
        .unwrap();
}

/// A buffer of more rows than `u16` counts, with the cursor on its first
/// rows, on its last ones and between.
#[test]
fn a_buffer_of_more_rows_than_u16_counts_paints() {
    let mut painter = Painter::new(W::sink());
    painter.term_is_dumb = false;
    painter
        .initialize_prompt_position_with_size((20, 10), None)
        .unwrap();
    let prompt = crate::DefaultPrompt::default();
    let long = "\n".repeat(usize::from(u16::MAX) + 9);
    for at in [0, 40_000, 65_530, long.len()] {
        let (before, after) = long.split_at(at);
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, before, after, "");
        // In full, and over the frame of the paint before.
        painter.handle_resize(20, 10);
        for _ in 0..2 {
            painter
                .repaint_buffer(&prompt, &lines, PromptEditMode::Default, None, false, &None)
                .unwrap();
        }
        let frame = &painter.painted_frame.as_ref().unwrap().frame;
        assert!(frame.cursor().row < frame.height());
    }
}

#[test]
fn a_cursor_reply_of_zero_is_no_answer() {
    for reply in [(u16::MAX, u16::MAX), (3, u16::MAX), (u16::MAX, 3)] {
        let stdout = W::sink_with_cursor_at(reply);
        assert!(cursor_position_for_term(&stdout, false).is_err());
    }
}

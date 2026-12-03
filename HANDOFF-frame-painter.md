# Frame painter v2: handoff

Working notes for `feat/frame-painter-v2`. Drop this file before the PR
merges.

State as of 2026-12-03, with `upstream/main` (`6608dde`) merged in and
menus drawn through the frame (P7). The
branch takes `main` by merge from here on, never by rebase: a rebase needs
a force push. The hint reaches the layout as a plain `&str` since #1340,
the buffer as runs of the editor's text (see below), and the frame needs
no `\r` of its own: it moves the cursor to each row, but for a row the
text wrapped onto (see "Built: a wrapped line is one line to the
terminal").

## Decision: switch first, then remove

This replaces the earlier "replace, not flag". The frame painter lands on
`main` in pieces, off by default, behind the public builder
`Reedline::with_frame_painter(bool)`. No env var, in tests or anywhere
else. Nushell has an experimental option that calls the builder.

`Painter::paints_frames` is the one gate. It starts off, the builder sets
it through `Painter::set_paints_frames`, and with it on every paint is a
frame paint: `Painter::frame_can_paint` refuses nothing else since the
menus went in (P7). The function stays as the place a paint the frame
cannot draw would be named. The switch and the streaming painter go
together at the very end, and with them `print_small_buffer`, `print_large_buffer`,
`compute_layout`, `skip_buffer_lines`, `render_snapshot` and
`screen_to_buffer_offset`.

With the switch off a paint emits the streaming painter's bytes, pinned by
`without_the_switch_a_paint_emits_what_the_streaming_painter_does`. The
existing painter tests run against the streaming painter again, as they do
on `main`. A test of the frame opts in with `set_paints_frames(true)`, and
`both_painters` sets both modes itself. A painter swapped into a `Reedline`
in a test starts with the switch off, so call `with_frame_painter` after
the swap.

## Decision: one grapheme, several cells, one index

A grapheme may be drawn as several cells that share its buffer index.
Decided for control characters shown as `^X`, and it holds for a tab, which
is the blanks up to its stop. `Frame::hit` answers with that index for
each of the cells, so a click anywhere on them finds the grapheme. Nothing
may assume one cell per index.

## Built: every cell knows its source

`Cell::source` is a `Source`: `Prompt`, `Indicator`, `Continuation`,
`Buffer(n)`, `BufferEnd`, `Hint`, `Status`, `Footer`, `RightPrompt`,
`Escape`, `Mark`, `Menu`. What a click on a cell means comes from the tag
alone. The row ranges on `Frame` (`status`, `footer`, the menu's area, and
the block before them) are for the vertical budget only. `Menu` carries no
item: a wrapped menu draws text, and only the menu knows which entry is
where in it. Three matches name every variant with no wildcard: `click_offset`, `Source::letter` for the region map and, for
`LayoutInput`, `layout`. A new source or part does not compile until it is
handled there.

Three variants are not in the shape first agreed:

- `BufferEnd`, a cell of no width after the last grapheme. It is what a
  click past the last line finds, and all there is on an empty buffer.
- `Escape`, for every escape cell whichever text it was in. No column
  finds one, so the tag is never the answer to a click. Only a sequence
  that sets no style is such a cell, see "Built: every cell has its
  style".
- `Mark`, a semantic prompt marker. To a click and to the columns it is an
  escape, and `Row::hit` skips both. It has a variant so the region map
  can tell a marker from another escape, and since a cell diff will have to: a
  rewritten cell needs the marker in force sent before it, see "Lessons
  from the OSC 133 bug". No payload. Which marker it is, its place says.

### The region map

`Frame::region_map()` in `frame/map.rs` renders a frame as text, for tests
and for a `dbg!`. Nothing draws it and nothing public reaches it. A block
of lines per row:

```text
 0 |~ > ab         RIGHT|     the row as drawn, without its escapes
   |PPIIBB.........RRRRR|     the source of the cell on each column
   |M   M $        M|         the cells of no width, where they sit
 1 |status|
   |SSSSSS|
```

- Line 1: the row number, then the graphemes that take a column.
- Line 2: one letter per screen column, a wide grapheme on both: `P`
  prompt, `I` indicator, `C` continuation, `B` buffer, `H` hint, `S`
  status line, `F` footer, `R` right prompt, `N` menu, `.` a column no
  cell covers (the gap before the right prompt or before a sub-frame at
  a column). Nothing after the row's last cell. The map is the row as it
  shows: where an aside is over text, it has the aside.
- Line 3, only on a row that has such cells: each cell of no width under
  the column the next cell starts on. `^` an escape kept as a cell, `M`
  semantic mark, `B` the cell of a newline, `$` the end of the buffer. A
  second one before the same column goes on a further line, in the order
  written. A style is no cell and shows nowhere in this map.
- Every line ends in `|` right after what it holds, so a trailing blank
  shows.

Tests write the map they expect as a literal indented with the code and
pass it through `region_map_of`, which cuts each line back to its row
number. `Painter::frame_map_for_test()` hands out the map of the frame on
screen, for the painter and the engine tests. `frame/tests/map.rs` is the
description of the format.

`Frame::style_map()` (tests only, same file) is the view of the styles, a
line per row, apart from the region map so those stay short:

```text
 0 |{92}~ {92 96}> {}ls {1;31 4}-l    {35}12:00|
 1 |{@http://x}link|
```

A tag stands wherever the style changes and holds the parameters of each
SGR sequence in effect, then `@` and the address of a hyperlink. `{}` is
the default, which every row starts in. Cells of no width do not show.
It goes through `region_map_of` like the other.

### Buffer indices are the editor's

The frame no longer gets the buffer as a rendered string. An `ESC` the user
typed and one the highlighter wrote look the same in a string, so the layout
could not draw the caret forms itself. `StyledText::render_buffer_around`
returns runs of the editor's own text, a `Span` each (`prefix`, `text`,
`suffix`, `newline_shows`), and `put_span` in `layout.rs` draws each line
of a run as the streaming painter does: prefix, text, the newline's cell,
suffix, row break, continuation.

- **Caret forms.** `Builder::put_raw` draws a control character as the
  graphemes `escape_control` shows it as, each cell with the character's
  index.
- **The newline's cell.** `Builder::newline_cell`: a cell of no width on
  the row the newline ends, tagged with the newline's index. With
  `Span::newline_shows` it is the blank of a selected newline instead, one
  column wide, and still the newline's one cell. The renderer says so per
  run, from `shows_on_a_blank_cell(style)`, and a real trailing space is a
  grapheme in `text`, so the two cannot be confused.
- History search and the painter's own tests still hand over a finished
  string (`BufferText::Drawn`). Its indices count what is drawn, which is
  only the editor's count while nothing was escaped. Clicks are off in
  history search. Finished text gets nothing added: no continuation after
  its newlines and no marker for one, as the streaming painter draws a
  match of several lines. A `Session` in `screen_tests.rs` hands its buffer
  over drawn too, so a test of the continuation there has to set
  `with_bare_buffer`.
- **A grapheme in two runs is one.** A highlighter may change style
  between a `\r` and its `\n` or inside a flag. `Count` in `layout.rs`
  finds the graphemes once in the whole buffer and cuts each run where
  they end (`Count::take`), and `Builder::put_grapheme` draws a part with
  the index of the whole. Counting run by run also pairs code points the
  buffer does not: after a lone `🇩`, `🇪🇫🇷` reads `🇪🇫`.

`styled_text.rs` is `main`'s file again plus `render_buffer_around`: the
streaming painter renders through unchanged code.

### Clicks

`Frame::hit(Position)` answers `Hit::On(source)` for the cell covering a
column, found by adding up widths, or `Hit::After(source)` past the end of
a row, with the row's last cell that is not an escape. `click_offset(hit,
buffer)` in `frame/click.rs` turns that into a byte of the raw buffer:

- on `Buffer(n)`: the first byte of grapheme n
- on or after `Hint` or `BufferEnd`: the end of the buffer
- after `Buffer(n)`: after grapheme n, but before it when it is the line
  break, which is the end of that line
- anything else, a menu included: nothing

`Painter::click_in_frame` is what the engine's `handle_mouse_click` asks
first. It answers a `FrameClick`: `Buffer(byte)`, `Menu { column, row,
columns, rows }` or `Nothing`. `None` says the screen does not show a
frame paint, and the `RenderSnapshot` path runs as on `main`. For a click
on a menu see "Built: a menu is rows of the frame".

### The kept frame is never forgotten by hand

The painter keeps the last frame as `PaintedFrame { frame, shown, anchor,
size }`, and `Painter::painted_frame()` is the only way to it. It hands the
frame out only while `prompt_start_row` is `Verified(anchor)` or
`Stale(anchor)` and the terminal size is `size`. Everything that draws
outside a paint already has to move or invalidate the anchor (external
messages, a resize, a new prompt), so none of them has a second thing to
remember, which is where v1 needed `forget_frame()` at seven sites.
`repaint_buffer` sets the field to `None` before either painter runs, so a
streaming paint on the same anchor drops it too.

`Stale` with the same row still counts: an idle callback invalidates the
anchor on every poll, and clicks have to survive that.

The engine's `last_render_snapshot` is now set from this paint's
`last_layout` or cleared, on every `buffer_paint`. Before, a frame paint
left the snapshot of the last streaming paint in place.

## Built: every cell has its style

Decided: per-cell style now, before menus, as v1 (#1299) had it. Opaque,
no SGR parser, no color type, no styling API.

Before, every escape sequence was a cell of no width where it was written,
so a style was a property of the byte stream: it held for whatever was
written next, wherever on screen. Three things followed, all fixed:

- a background left on was carried into the cleared rest of its row, and
  into the rows cleared below the frame
- a style turned on in a row above the first one shown was lost, since
  the writer skips those rows
- the right prompt took the style of the prompt row it was written after,
  and its reset ended that style for the prompt rows below it

**What a style is.** `CellStyle` in `frame/style.rs`: `sgr`, the SGR
sequences since the last reset, one after the other as written, and
`link`, the OSC 8 sequence that opened the hyperlink in effect. Both
`Arc<str>`, empty for none, compared by value. Every `Cell` has one,
cells of no width too. Two spellings of one look are two styles, which
costs bytes and nothing on screen.

**The tracker.** `StyleTracker::apply(seq)` in the builder, one for the
whole walk. `ESC[m` and `ESC[0m` clear the SGR state, `ESC[0;...m`
replaces it with itself, any other SGR sequence is appended. OSC 8 sets
the link, or ends it when it names no address. SGR is recognized as
`ESC [`, digits with `;` or `:`, `m`: a private CSI that ends in `m`
(`ESC[>4;2m`) is not taken, which v1 did take.

**What stays a cell.** Every other escape sequence, as `Source::Escape`
where it was written, and the semantic marks as `Source::Mark`. They
hold the style in effect like any cell, and the writer sends them in it:
an erase kept in a prompt string acts on the style it was written in.
`Builder::escape` is the one door, and `Builder::escapes` takes the
prefix and suffix of a `Span` through it, sequence by sequence.

**Where a style ends.** Where the text ends it, and where rows of another
source start. One style runs through the block in the order the streaming
painter prints: left prompt, indicator, buffer with its continuations,
hint. The status line and the footer each start plain
(`Builder::put_rows`). The resets inside the block are in the strings the
painter hands over (`PromptParts`, `reserved_rows_text`):

| Boundary | What ends the style | Same as streaming |
|---|---|---|
| left prompt to indicator | nothing: the indicator adds its color | yes |
| indicator to buffer | the reset `PromptParts` puts after the indicator (coloring on) | yes |
| buffer line to continuation | the run's own suffix | yes |
| continuation to buffer | the reset in the painted continuation | yes |
| buffer to hint | nothing | yes |
| hint to status line | `put_rows` starts plain | no: streaming carries the hint's style on |
| status line to footer | `put_rows` starts plain, and the reset `reserved_rows_text` adds | no: streaming sends one reset after both |
| right prompt | laid out by a builder of its own, starts plain, ends in its reset | no: streaming draws it in what the left prompt left on |

The status block starting plain was decided on 2026-12-03 (Martin: the
leak from the hint "sounds like a bug"), as v1 had it with `put_block`.
`only_the_streaming_painter_takes_a_style_the_hint_leaves_open_into_the_status_line`
pins both painters. The three "no" rows are bug fixes that stand.

**A change of style sends only what was added** when the new style starts
with the one drawn (`CellStyle::write_change_to`). Sequences are appended
until a reset, so without it a prompt that changes color per path segment
and never resets, nushell's default, sent every earlier color again at
each change: about twice the streaming painter's bytes on an eight segment
path. Found by running nushell in a pty, not by a test: the screen is the
same either way.

With coloring off no reset is added anywhere, so a color a host leaves on
in its prompt string runs on through the buffer in both painters.

**The writer.** `Styled` in `write.rs` sends each cell after
`CellStyle::write_change_to`: a reset when the style left had SGR, then
the new sequences, and the link's end or start. Cells that send nothing
change nothing. Every row ends in the default style before its clear or
its `ECH`, and so does an aside, thus every row is drawn from its own
cells alone. `write_frame` expects the terminal in the default style,
which the reset at the start of `begin_paint` gives it. A paint without
styles sends the bytes it did before.

`Frame::right_prompt().text`, for the exit path, is the aside's cells
through the same code (`text_of`).

**Coloring off and `TERM=dumb`** behave as before: styles a host put into
its strings are sent. Stripping them is undecided. It would be one
condition: `Builder::escape` dropping a sequence the tracker took in
place of keeping it as style, or `Styled::put` skipping
`write_change_to`.

Measured on one keystroke repaint through the engine (colored prompt and
right prompt, three highlighted runs over two lines, a styled hint, OSC
133): 267 bytes before, 253 after. The streaming painter sends 250.

### Tests that see color

- `TestScreen::styled_rows()`: the screen's rows with a tag wherever the
  style changes, read from `vt100`:
  `{bright_green}~ {bright_cyan}> {}ls {bold red on white}-l`.
  Attributes, then foreground, then `on` background. A cell that was
  erased shows its background alone, as a terminal keeps it, so a color
  carried into a clear is a run of blanks at the end of the row. Blanks
  in the default style are trimmed.
- `styles_of_both_painters` and `styles_of_a_paint` in `screen_tests.rs`,
  with `Session::paint_colored` and `Colored`: both painters, coloring
  on, styled rows, and the frame session must have painted a frame.
- `styles_through_both` in `engine/frame_tests.rs`: the same through the
  engine with the `StyledInRuns` highlighter, which is where the buffer
  arrives as `Span`s.
- `frame/tests/style.rs` the tracker and `write_change_to`,
  `frame/tests/cell_style.rs` the styles across each boundary on
  `style_map`, `frame/tests/write.rs` the writer's bytes.

## Built: the status line and the footer are frame rows

`LayoutInput::status` and `footer` are put on rows of their own below the
block with `Builder::put_rows`, tagged `Status` and `Footer`. The block
ends on `max(last row drawn, cursor row)`, so an empty last line of the
buffer is a row of it.

The reserved row counts from `reserve_status_and_footer_rows` only say
whether each is drawn (0 means no, as in history search). The frame counts
the rows itself.

### The viewport: rows that must stay visible

`Frame::viewport(screen_rows) -> Range<u16>` replaces `viewport_top`. The
cursor's row must stay. The rest is given up in this order:

1. the footer, whole
2. the status line, whole
3. rows of the block below the cursor's, from the bottom
4. rows of the block above the cursor's, from the top

The status line and the footer are shown only with a row to spare below
them, which is the streaming painter's `status_room` (its large-buffer
path starts at a block that fills the screen). The shown rows are always
next to each other, so `write_frame` takes the range.

With a menu the first `MenuArea::min` rows of the menu stay too, and the
layout has done steps 1 to 3 already, since it needs the screen's height
to choose the menu's area. What is left for the viewport is step 4, and
only for the menu's minimum. See "Built: a menu is rows of the frame".

### The guard against an undrawn part

`repaint_frame` destructures `PromptLines` with no `..`, and `layout` does
the same with `LayoutInput`. A field added to either does not compile until
it is drawn, kept for the exit path, or named as refused by
`frame_can_paint`.

## Built: the right prompt is an aside of its row (P6)

A `Row` holds the right prompt apart from its other cells, as an `Aside`
in `Row::asides` with `column`, `after` and `cells` tagged `RightPrompt`.
(One `Option<Aside>` until P7 made it a list, see "The placement
mechanism".) Not in the one list of cells, for two reasons:

- The gap. In one list the columns between the text and the right prompt
  need cells, and a click on them has to stay what it is on any other row,
  past the end of the text. With the aside no cell covers the gap,
  `Row::source_at` looks the aside up from its own column, and `Row::hit`
  falls through to `Hit::After` as before.
- The write order. `Aside::after` is how many of the row's cells are
  written before it, which is the prompt's. `write_frame` writes those,
  moves to `column`, writes the aside, moves back and writes the rest. The
  streaming painter prints the right prompt between the indicator and the
  buffer, and the markers need that: the input start has to follow the
  whole prompt and reach the terminal with the cursor on the buffer's
  first column (OSC 633 takes the command's start from it).

After such a row `write_frame` erases the gap with `ECH` (`CSI n X`) in
place of the clear to the end of the row, which would take the aside.

`layout` notes the row and the slot right after the prompt and the
indicator are put, and `put_right_prompt` decides once the row is whole.

- **Row.** The prompt's first row, or with `right_prompt_on_last_line` the
  row the buffer starts on (`Builder::row()` after the indicator).
- **Collision.** The streaming rule is `compute_right_prompt`: hidden when
  `input_width > start_position`, with `start_position = screen_width -
  line_width(right)` and no column kept free, so the text may touch the
  right prompt. `input_width` is `estimate_right_prompt_line_width`: the
  whole first line of prompt, indicator, buffer and hint, wraps included.
  The frame takes it on the row: shown while `row.width() <= column`, and
  hidden on a row the text wrapped off (`Builder::wraps`), which covers the
  one case a row is short of full, a wide grapheme that did not fit.
- **Its cells.** Laid out by a builder of its own, so a tab counts from
  the right prompt's first column. Only its first line. One of no width,
  or wider than the screen, is not drawn.
- **Color.** `PromptParts::right` is the right prompt in its color with a
  reset after. Its cells hold that style and no other: it is laid out
  apart, so nothing of the left prompt's style is on it.
- **Exit.** `Frame::right_prompt()` gives `record_frame_exit` the place and
  the text for `exit_right_prompt`, only for a row that is on screen.
  `move_cursor_to_end` is shared and unchanged.
- **`TERM=dumb`.** No right prompt, as from the streaming painter.

## Built: the semantic markers are cells (P8)

Decided: markers are cells of the frame, chosen by the logic the streaming
painter uses. `LayoutInput::marks` is an `Option<Marks>` of four
sequences, and the layout puts each as a `Mark` cell of no width where the
streaming painter prints it:

| Marker | OSC 133 | Where | When |
|---|---|---|---|
| prompt start | `A;k=i` | before the first cell of the prompt | once per prompt |
| repaint | `P;k=i` | same place | every paint after |
| right prompt | `P;k=r` | first cell of the aside | with the right prompt |
| input start | `B` | after the prompt, the right prompt included | every paint |
| continuation | `A;k=s` | start of each row a newline of the buffer opens | every paint |
| input start | `B` | after each continuation | every paint |

Nothing is sent on the exit path by either painter beyond what
`after_cursor` carries: `move_cursor_to_end` prints the text after the
cursor as the streaming render left it, markers in it, and the right
prompt without one.

- `Painter::paint_marks()` builds the four. The first is
  `primary_prompt_marker()`, so `prompt_marked` and `remark_prompt()`
  decide as before, and OSC 633 keeps its `A` on every paint.
- The layout runs before `begin_paint`, and the reconcile in there can
  call `remark_prompt()`. `repaint_frame` asks `paint_marks()` again after
  it and lays the frame out a second time when the answer changed. The
  marks take no column, so nothing else about the frame changes.
- `prompt_marked` is set only when the paint wrote frame row 0
  (`shown.contains(&0)`).
- A paint that starts below the prompt skips the row with the input start.
  `Frame::mark_above(shown.start)` says what the terminal was last told,
  and when that is the input start `repaint_frame` sends it ahead of
  `write_frame`. A skipped prompt start is not sent. The streaming painter
  does the same: `print_large_buffer` sends no prompt start while
  `extra_rows > 0` and always sends `B`.
- The hint's markers are not `Mark` cells. `continue_hint_lines` writes
  them into the hint string in the engine, and they reach the frame as
  `Escape` cells in the right place.

`painting::semantic_marks(bytes)` in `test_screen.rs` reads a paint's
bytes as the markers in order with the text after each, which is what the
marker tests compare between the painters.

## Built: a menu is rows of the frame (P7)

Decided: a menu is a function from its area to cells. The four menus are
wrapped, not changed: `Menu::menu_string` is the one renderer, the size
comes from `menu_required_lines` and `min_rows`, a click is answered by
`selection_at`. No new trait method and no public type. A menu that
draws its own cells comes after the public drawing surface is decided.

### How a menu enters the frame

`LayoutInput::menu` is an `Option<MenuSlot>`, and `LayoutInput::height`
the rows of the screen. The frame module sees no `Menu`:

```rust
pub(crate) struct MenuSlot<'a> {
    pub(crate) wanted: u16,                         // menu_required_lines
    pub(crate) min: u16,                            // min_rows
    pub(crate) draw: &'a dyn Fn(u16, u16) -> String, // (rows, columns)
}
```

`repaint_frame` builds it around the real menu. `draw` is `menu_string`,
through `plain_menu_text` while coloring is off, as `print_menu` does.
With a menu, `layout`:

1. Puts the prompt and the buffer, and keeps the rows down to the
   cursor's (`Builder::keep_rows`). The rows of the buffer below it are
   not in the frame, nor is the hint. The text after the cursor on its
   own row stays.
2. Puts the status line and the footer below the cursor's row, then
   takes back what does not fit: both need a row to spare below the rows
   the menu books (`MenuSlot::rows_above`, which is `fit_status_rows`
   with `height - block - wanted - 1`). The footer goes first.
3. Chooses the area (`put_menu`): from the row after those, as wide as
   the screen. It asks for `height - first row`, the rows the screen has
   left with the frame drawn from the top row, and for the menu's minimum
   where that is less. The minimum is `min_rows`, cut to what the menu
   books and to `height - 1`, so the cursor's row always stays.
4. Lays the text that comes back out with a builder of its own
   (`sub_frame`), cells tagged `Source::Menu`, cut to the rows asked
   for. A trailing line break opens no row. A row wider than the screen
   wraps and counts as the rows it takes.
5. Records `Frame::menu`, a `MenuArea { rows, column, width, asked, min }`.
   The area has the rows the menu booked while the screen has them, drawn
   on or not, and every row it drew past them.

`Frame::viewport` with a menu shows up to the end of the frame, and skips
rows above the cursor's only to keep `min` rows of the menu on screen.
The paint makes room for the rows shown, as for any frame.

### The placement mechanism

A rectangle is a run of cells per row. `Frame::place(rows, (width, fill),
placement, screen_width)` puts a sub-frame in and returns its
`Rectangle`:

- `Placement::Block(row)`: rows of its own from `row` down, as wide as
  the screen, in place of what the frame had from there. The cells are
  the rows' own. Every wrapped menu is a block, since it places itself
  inside rows as wide as the screen (the IDE menu by left padding).
- `Placement::Anchored(position)`: an `Aside` on each row it reaches,
  over what the row holds, each run filled to the sub-frame's width with
  blanks tagged `fill`. Rows the frame lacks are opened. Past the right
  margin it is moved left until it ends on it, as the IDE menu moves its
  box. Wider than the screen, it starts on column 0 and is cut.

`Row::aside` was generalized, not given a sibling: `Row::asides` is a
list, and an aside may be over the row's own cells or over an earlier
aside. The right prompt and a row of a sub-frame need the same things: a
column, a gap no cell covers, a place in the write order, an erase that
spares what is right of it.

The cells under an aside stay in `Row::cells`. `Row::width`, `Row::hit`
past the end of the row and the cursor are what they were. The overlap is
resolved where the row is read, by `Row::shown`, which returns the row in
`Stretch`es: the row's own cells where nothing is over them, each aside
where no later one is. A wide grapheme with one column under an aside is
a blank in its style on the other. A cell of no width goes with the cell
before it, so an escape in covered text is not sent. `Row::source_at`
asks the asides first, the last one put first.

`write_frame` writes a row with asides stretch by stretch
(`write_row_with_asides`): each from a move unless the cursor is there,
the row's own in order with a style that holds across a move, an aside
before the first own cell it is not `after` and ending plain. Then the
gaps are erased by `ECH` and the rest of the row cleared. A row without
an aside goes through the code it did, and a row with the right prompt
sends the bytes it did (the writer tests did not change).

`frame/tests/place.rs` holds the anchored half: on rows of its own,
beside styled text, past the margin, a wide grapheme cut by either edge,
two runs on a row, the bytes written.

### A menu says where it goes: `MenuPlacement`

Public since 2026-12-03, and all a menu gets to say: `Menu::placement(
use_ansi_coloring) -> MenuPlacement`, a default method that answers
`Block`. `Anchored { column, width }` names the screen columns that are
the menu's on every row of `menu_string`. No frame type is public, and
`menu_string` stays what it was: rows of the screen from its first
column, so the streaming painter prints an anchored menu as before and
`selection_at` still takes the screen column of a click.

`repaint_frame` carries the answer in `MenuSlot::columns`. With lines of
the buffer below the cursor's, `layout` keeps them, the status line and
the footer below them, and `put_menu_over` cuts the rectangle out of
each row the menu drew (`from_column`, then `fit` in `Frame::place`) and
hangs it from the row under the cursor's as asides. Without such lines
an anchored menu is laid out as a block, below the status line: there is
nothing to draw it over, and the two painters agree as before.

The IDE menu answers `Anchored` with its box, its description and the
column of the plain marker where that is outside both. Without values
it answers `Block`, for its message.

`measure_block_under_menu` takes `anchored`, so the rows it returns to
the engine for the status room count the lines that stay. The engine
asks the menu before its update, thus a menu opening on this paint is
measured as a block that once.

Not decided: whether the lines below should stay visible. To look at it,
`cargo run --example demo -- --frame`, a buffer of several lines
(Alt-Enter), the cursor on an upper one after a word, F2. To have the
IDE menu hide them again, drop `IdeMenu::placement`.

The tests: `only_the_frame_draws_an_ide_menu_over_the_lines_below_the_cursor`,
`a_click_on_an_ide_menu_over_the_buffer_selects_the_entry_under_it`,
`an_ide_menu_under_the_last_line_takes_rows_of_its_own`.

### Where a menu's numbers come from

Before a paint the engine calls `set_cursor_pos` and
`update_working_details(.., &painter)` on an active menu, and the menu
asks the painter for rows. With the switch on, `buffer_paint` first calls
`Painter::measure_block_under_menu`: one layout of the prompt and the
buffer as the paint will draw them above a menu (a `MenuSlot` of no
rows), only on a paint with an active menu. From that frame:

| What the menu or the engine reads | Frame paint | Streaming paint |
|---|---|---|
| `set_cursor_pos` | the frame's cursor | `PromptLines::cursor_pos` |
| `remaining_lines_after_scroll()` | `height - rows down to the cursor's` | `height - prompt_height` of the paint before |
| `status_room(block_rows)` in the engine | block rows of the frame | `required_lines` less the menu's |
| rows of the status line and footer set aside | `Painter::frame_rows_of` | `estimate_required_lines` |
| `menu_room_below_status()`, `reserved_status_rows()` | from the two above | from the two above |
| `prompt_height` (`remaining_lines_real()`) | this paint's | the paint before's |
| `screen_width()`, `screen_height()` | the same | the same |
| `kept_menu_rows(min)`, where the block leaves no row | `kept_menu_rows` of the layout | `remaining_lines()`, capped at `min` |

The last row was `remaining_lines()` for both until 2026-12-03, which
counts from the anchor the paint before left. Below a buffer that fills
the screen the IDE menu was told every row it needs while `put_menu`
drew it on half the screen, and the selection walked off the rows drawn.
`available_lines` in `menu_functions.rs` now asks
`Painter::kept_menu_rows`, and `put_menu` takes its minimum from the same
function. `the_selection_stays_on_the_rows_drawn_below_a_buffer_that_fills_the_screen`.

A menu that turns visible in its update (the first answer of a
completer) was told the cursor of a prompt with the indicator it then
replaces, and the IDE menu moved its box by the difference one paint
later, under both painters. The engine now works the cursor out again
under the menu's indicator and has the menu place itself once more, in
both painters: the fix is in `buffer_paint`, which they share, and a
fix for the frame alone broke 39 parity tests. The second update costs
no completer call, since each menu takes its event on the first.
`a_menu_opened_on_the_last_row_scrolls_into_view_through_both_painters`
holds the two paints equal. The status room of that one paint is still
from the first measure, which is off only if the menu's indicator
changes where the line wraps.

Still not the frame's:

- The description menu sizes its description from `remaining_lines()`,
  the rows below the anchor the paint before left, and the list menu
  its pages from `screen_height() - 2`, whatever the buffer takes. Both
  are the menus' own arithmetic under both painters. Asking for the
  rows after the scroll instead would change how they open near the
  bottom of the screen, so it is a change to the menus, for `main`.
- A paint without an active menu still gets its status room from
  `required_lines`, see "Open".

`a_menu_is_told_the_rows_and_the_cursor_of_the_frame_it_is_drawn_in` in
`screen_tests.rs` pins the agreement, and says per case whether the
estimate agrees: it does not for a buffer of several rows, a line that
wraps or fills the width, an empty last line, a wide grapheme at the
margin, a tab, and a prompt ending in a newline.

### Clicks on a menu

`Frame::hit` answers `Hit::On(Source::Menu)` anywhere inside the
`MenuArea`, also on the blank end of a row and on a row the menu booked
and left empty. `Painter::click_in_frame` turns that into
`FrameClick::Menu { column, row, columns, rows }`: the screen column,
the row counted from the area's first, the screen's width, and
`MenuArea::asked`, which is what `menu_string` was called with. The
engine passes them to `accept_menu_click`, which asks
`Menu::selection_at` and sets the selection, as after a streaming paint.

While a menu is in the frame a click anywhere else is
`FrameClick::Nothing`: the buffer does not take the cursor, as under the
streaming painter. `click_offset` returns nothing for `Menu`.

A frame paint clears `last_layout`, so the engine keeps no snapshot, and
a streaming paint drops the kept frame: neither is asked after the other
painted. `a_click_on_a_menu_maps_through_the_paint_on_screen`.

## What `frame_can_paint` refuses

Nothing but a paint with the switch off. A paint with a menu, a right
prompt, colors and OSC 133 is a frame paint:
`a_paint_with_a_menu_open_is_a_frame_paint` and
`a_paint_with_a_right_prompt_and_osc_133_is_a_frame_paint` in
`engine/frame_tests.rs`. The tests that need a streaming paint turn the
switch off for it (`paint_streaming`).

## What exists

`src/painting/frame/`, pure, no terminal:

| File | What |
|---|---|
| `token.rs` | `tokens(text)`: escapes and graphemes |
| `grid.rs` | `Frame`, `Row`, `Aside`, `Stretch`, `Cell`, `Source`, `Hit`, `Position { row, col }`, `RightPrompt`, `MenuArea`, `Placement`, `Rectangle`. In a row: slot (place in `cells`), column (on screen), index (buffer grapheme). `Frame::hit`, `Frame::viewport`, `Frame::right_prompt`, `Frame::mark_above`, `Frame::menu_area`, `Frame::place`, `Row::shown` |
| `builder.rs` | the one grapheme walk. `position()` resolves a pending wrap, `rows_drawn()` leaves out the row a last newline opened, `tab()` draws a tab as blanks, `put_raw()` the editor's text, `put_grapheme()` one grapheme or a part of one, `newline_cell()`, `buffer_end()`, `semantic_mark()`, `put_rows()`, `keep_rows()`, `cells_on()`, `wraps()` |
| `layout.rs` | `LayoutInput` (left, indicator, continuation, before, after, hint, status, footer, right prompt and its row, marks, menu, width, height), `BufferText`, `Span`, `Marks`, `MenuSlot`, `Count`, `layout()`, `sub_frame()`, `put_menu()`, `rows_of()` |
| `click.rs` | `click_offset(hit, buffer)` |
| `style.rs` | `CellStyle { sgr, link }`, `CellStyle::write_change_to`, `StyleTracker::apply` |
| `map.rs` | `Frame::region_map()` and, for tests, `Frame::style_map()` and `region_map_of(literal)` |
| `write.rs` | `write_frame(frame, shown, anchor, width, height, out)`, full redraw from the anchor, each cell in its style; `write_row_with_asides` for a row that has any; `text_of(cells)`; `make_room(anchor, visible, height) -> Room { scroll, anchor }` |

Painter side:

- `StyledText::render_buffer_around`: the buffer as runs of its own text.
  The public `render_around_insertion_point` keeps its output.
- `PromptLines::continuation`, `with_bare_buffer`, `frame_buffer()`. The
  engine renders the runs only while `paints_frames` is on, so the second
  pass costs nothing with the switch off.
- `src/painting/painter/frame.rs`: `frame_can_paint`, `repaint_frame`,
  `PromptParts`, `PaintMarks`, `paint_marks`, `PaintedFrame`,
  `painted_frame`, `frame_hit`, `click_in_frame` and `FrameClick`,
  `measure_block_under_menu` and `BlockUnderMenu`, `frame_rows_of`,
  `record_frame_exit`, `frame_map_for_test`, `frame_menu_for_test`.
- `Painter::block_under_menu`: what the measure left for
  `remaining_lines_after_scroll`, taken by the next `repaint_buffer`.
- `fit_status_rows` moved to `painting/utils.rs`, since the viewport uses
  it too.
- `Painter::begin_paint(prompt_rows, rows_before_cursor)` in `painter.rs`:
  what both paint paths start with. Reset and hide, the prompt height,
  `resolve_resize`, `reconcile_stale_anchor` and the assert on an anchor
  never set. Each path passes its own row counts.

`repaint_frame` order, which has to hold: prompt parts, the menu's slot,
the marks, layout and the viewport, which write nothing, then
`begin_paint` with `cursor.row - shown.start + 1` rows before the cursor,
the marks again and a second layout if they changed, or if the height grew
under a menu, whose area depends on it, the viewport again, then
`make_room`, scroll, `mark_verified`, the input start a tall frame
skipped, `write_frame`, `prompt_marked`, exit state, the kept frame,
cursor shape and show, `end_frame`, flush. The reset and the hide are the
first bytes out, and nothing is drawn before the terminal queries finish.
No synchronized update of its own (#1302).

The cursor shape and show at the end are the same lines in both paths and
still written twice.

Screen tests at the end of `painter/screen_tests.rs`. `both_painters` paints
the same thing through both painters and compares rows, scrollback and
cursor; six cases match, three more after a resize, and seven with a tab.
The resize tests start from the block as the terminal reflowed it, since
`TestScreen` cannot reflow. `both_painters_through_the_frame` also asserts
that the frame session ended on a frame paint: without that a paint that
fell back compares the streaming painter with itself and passes for
nothing, which the status tests did before `frame_can_paint` let them
through.

`src/engine/frame_tests.rs` runs both painters through the whole engine,
which is where the buffer is highlighted, selected and rendered. The click
tests live there, since a `Session` hands the painter a finished string.

## Built: a wrapped line is one line to the terminal

Found on 2026-12-03 by running nushell in tmux, not by a test: the screen
is the same either way. `write_frame` started every row with a move, so a
line that wrapped reached the terminal as rows that have nothing to do
with each other. A terminal takes two rows for one line only when it
wrapped between them itself. After a frame paint a long command was not
joined again when the window got wider, and copying it out of the
scrollback gave a line break at every margin. tmux's `capture-pane -J`
shows it, and the resize tests assumed a reflow the frame never got.

`Row::wrapped` says the row goes on from the one above, set by
`Builder::glyph` where a grapheme does not fit. `wraps_onto` in `write.rs`
decides per pair of rows, and the writer then starts the lower one with no
move: its first cell lands there by the wrap the row above left pending.

- **One cell goes through the wrap.** After it the writer moves to the
  column the frame has, and writes the rest from there. A terminal that
  measures a grapheme of the row above differently gets that cell wrong
  and not the row. This bounds the open point about the cursor, it does
  not close it.
- **Only after a row that fills the width.** A row a wide grapheme did not
  fit on is a column short and stays a line of its own. `vt100` and tmux
  do not take such rows for one line either, and the terminals differ.
- **Not after an escape kept as a cell** that follows the last grapheme of
  the row above: it is sent while the wrap is pending and may end it. A
  style and a semantic mark do not.
- **Not on a row with an aside**, above or below. A wrapped row hides the
  right prompt, so today that is no case. An anchored sub-frame over a
  wrapped line will make its rows lines of their own while it is open.
- **The first row shown** always starts from a move.
- A menu row wider than the screen wraps the same way, as it does when the
  streaming painter leaves it to the terminal.

`TestScreen::wrapped_rows()` reads the terminal's own flag per row.
`the_terminal_takes_a_wrapped_line_for_one_after_either_painter` in
`screen_tests.rs` holds both painters to it, over two paints, and "Rows
the text wrapped onto" in `frame/tests/write.rs` has the bytes and the
cases above.

For the row diff: a rewrite of the lower row alone starts from a move and
must not cost the upper row its flag. Most terminals keep it, none
promises to, so a wrapped pair is best rewritten from the upper row's
last cell on.

## Tabs

A tab reaches the layout as it is: `escape_control` lets it through in the
buffer and the hint, and nothing escapes the prompt strings. The builder
draws it as the blanks up to the next stop of 8 (`TAB_STOP` in `utils.rs`),
counted on the screen row, never as a cell of its own. A terminal only
moves its cursor for a tab and draws nothing, which breaks what a frame
relies on: every cell draws over its columns, and a row is as wide as its
cells. Before, the tab was one cell of width 1, the cursor landed short of
the text after it, and a row redrawn from a tab kept what the paint before
had under it.

The blanks wrap at the margin like text. A terminal stops a tab on the last
column instead, so where the next stop lies past the margin the painters
differ: `abcdefghi\tj` on ten columns is `abcdefghij` through the streaming
painter, the tab gone, and `abcdefghi` then six blanks and `j` through the
frame. `a_tab_whose_stop_is_past_the_margin_wraps_in_the_frame_only` pins
each. Everywhere else they agree.

The streaming painter's width estimates give a tab no width at all (see
`expand_tabs`), so its row counts are off for a line a tab pushes past the
margin. Not looked into, since the frame does not use them.

## Scope: parity on the merits

No API redesign in this PR. Where the two painters differ, the one that is
wrong gets fixed: a streaming painter bug goes to `main` as its own PR, so
`both_painters` stays an honest oracle and the fix ships before the frame.

## Where the streaming painter is wrong

All three on a buffer taller than the screen, found with the resize tests.
The frame is right in each. The first is fixed upstream, so a tall-buffer
test can compare the two painters again as long as it stays clear of the
other two.

- **An empty indicator scrolls a row out on every paint.** `compute_layout`
  counts `prompt_indicator.lines()`, which is 0 for `""`, so `extra_rows`
  comes out one short and the paint emits one row too many. Prompt `"> "`,
  no indicator, `1\n2\n3\n4\n5` on three rows: scrollback gains a `2` per
  paint. Same family as the ignored
  `large_buffer_of_one_wrapped_line_stays_on_screen`.
- **A paint that jumps straight to a tall buffer draws over the host output
  above it.** The large-buffer branch sets the anchor to row 0 and clears
  from there. The frame scrolls those rows into scrollback first.
- **A tall buffer ending in a newline loses its last row.** `lines()` drops
  the trailing empty line: the screen shows `2 3 4` with the cursor on the
  `4` row, where the frame shows `3 4` and the cursor on the empty row.

The first is fixed on `main` since #1338. The other two go deeper into
`print_large_buffer` and are left to the frame.

Found with the click and status tests, each pinned per painter and none
sent to `main` yet:

- **Clicks under a continuation indicator are off by its width** on every
  line but the first. `screen_to_buffer_offset` walks the raw buffer as if
  nothing were drawn after a newline. With `: `, a click on the `d` of the
  second line finds nothing, and one on the indicator's first column lands
  on `c`. `under_a_continuation_only_the_frame_finds_the_grapheme_clicked`.
- **A newline is no place to click.** Past the end of a line that is not
  the last, on an empty line, and on the blank of a selected newline the
  streaming painter finds nothing. The frame puts the cursor at the end of
  that line. `only_the_frame_puts_a_click_at_the_end_of_a_line`,
  `a_click_on_the_blank_of_a_selected_newline_goes_to_the_end_of_its_line`.
- **The status line is drawn on an empty last line of the buffer** while
  the cursor is above it: `required_lines` counts with `lines`, which drops
  that line. With a continuation indicator the status line is printed over
  the indicator. The frame starts the status line below the row.
  `only_the_frame_keeps_an_empty_last_line_above_the_status_line`.
- **A style the status line leaves open colors the footer**, since one
  reset follows both. The frame resets after each.
  `only_the_streaming_painter_takes_a_style_the_status_line_leaves_open_into_the_footer`.

Found with the styles, each pinned per painter:

- **The right prompt is drawn in what the left prompt leaves on** besides
  its foreground, bold or a background: its color is printed before the
  reset that ends the prompt's. The frame draws it in its own color.
  `only_the_streaming_painter_draws_the_right_prompt_in_what_the_left_prompt_leaves_open`
  and the two tests after it.
- **A style a drawn buffer turned on in a line above the screen is lost**:
  the lines above are cut out of the text, the escape with them.
  `only_the_frame_keeps_a_style_a_drawn_buffer_opened_in_a_line_above_the_screen`.
- **The first continuation shown of a buffer taller than the screen has
  no color**, for the same reason.
  `only_the_frame_colors_the_first_continuation_of_a_buffer_taller_than_the_screen`.

Found with the menus (P7), each pinned per painter. In all of them the
frame's behaviour stands:

- **The streaming painter scrolls for the buffer and the menu added up.**
  It makes room for the whole buffer and the menu, though the menu is
  drawn over the lines below the cursor, and leaves that many rows empty
  under it. The frame makes room for the taller of the two, see "Settled
  on 2026-12-03" below.
  `only_the_frame_scrolls_for_no_more_than_the_taller_of_buffer_and_menu`.
- **Above a buffer that fills the screen the menu is drawn over the
  cursor's line**, and the cursor is left on a row of the menu. The frame
  keeps the cursor's row and the rows the menu needs below it.
  `only_the_frame_keeps_the_cursors_row_of_a_tall_buffer_above_a_menu`,
  `only_the_frame_keeps_the_cursors_line_of_a_tall_buffer_above_a_menu`
  for the four menus.
- **A menu row wider than the screen is wrapped by the terminal behind
  the painter's back.** The banner of the list menu on 30 columns: the
  cursor ends a row below the buffer and the next paint leaves a copy of
  the prompt row. The frame wraps the row itself.
  `only_the_frame_counts_the_rows_a_menu_wraps_onto`.
- **A menu that draws more rows than it was asked for scrolls the
  terminal.** The frame cuts it to its area.
  `only_the_frame_cuts_a_menu_that_draws_past_the_rows_it_was_asked_for`.
- **A right prompt is hidden for a hint that is not drawn** under a menu,
  since the width estimate counts the hint.
  `only_the_frame_keeps_a_right_prompt_that_a_hint_not_drawn_would_reach`.
- **A style the buffer leaves on colors the menu.** The frame lays the
  menu out apart.
  `only_the_streaming_painter_takes_a_style_the_buffer_leaves_open_into_a_menu`.
- **A menu is told rows and a cursor that are estimates**, see "Where a
  menu's numbers come from": below a buffer of several rows a menu lets
  the selection leave the rows drawn, and after a tab the IDE menu hangs
  its box left of the cursor.
  `only_the_frame_tells_a_menu_the_rows_left_below_a_buffer_of_several_lines`,
  `only_the_frame_tells_a_menu_the_rows_left_below_a_line_that_wraps`,
  `only_the_frame_tells_the_ide_menu_the_column_of_a_cursor_after_a_tab`.
- **The room for a status line counts the lines a menu covers**, so a
  status line that has room under the cursor's row is not drawn.
  `only_the_frame_measures_the_room_for_a_status_line_without_the_lines_a_menu_covers`.

Settled on 2026-12-03:

- **A menu's minimum ends at half the screen** (`put_menu` in
  `layout.rs`). The IDE menu says it needs every row it has (`min_rows`
  is `get_rows`), and the rows a menu needs stay whatever the block
  takes, so a long one took the whole screen below the cursor's row and
  pushed a two-row prompt or the start of a wrapped line off the top.
  Martin saw it in the demo and asked for a cap. Rows above the cursor's
  now go only where the line being edited leaves the menu less than half
  the screen, and then just enough of them. The menus themselves are not
  changed, since the streaming painter reads the same `min_rows`.
  `a_long_ide_menu_leaves_the_wrapped_line_above_it_on_screen`,
  `a_long_ide_menu_takes_half_the_screen_from_a_line_that_fills_it`.
- **The screen scrolls once, when a menu opens.** A menu covers the
  lines below the cursor's, and they are drawn again when it closes.
  `repaint_frame` lays the paint out a second time without the menu and
  makes room for the taller of the two frames, so closing the menu
  scrolls nothing. Martin's call: scrolling first, not on the way out.
  Before, the frame made room for what it drew, and a buffer with more
  lines under the cursor than the menu had rows scrolled on Esc. Over a
  buffer taller than the screen the prompt goes to the top row as the
  menu opens, where that buffer is drawn once the menu is gone. The host
  output above goes into the scrollback, it is not drawn over. One more
  layout on a paint with a menu open. The second frame has the hint,
  the status line and the footer as this paint was handed them, which is
  what the next paint draws unless the engine finds other room for them.
  `closing_a_menu_over_lines_of_the_buffer_scrolls_nothing`,
  `a_menu_over_a_buffer_taller_than_the_screen_moves_the_prompt_to_the_top`.

Found with the right prompt, each pinned per painter in
`screen_tests.rs` under "Where the painters differ on the right prompt".
The streaming painter measures whole lines of the text where the frame
looks at the row:

- **A left prompt that wraps hides a right prompt on its last row**, which
  has room. `estimate_right_prompt_line_width` takes the prompt's last
  line whole.
- **After a prompt ending in a newline the right prompt "on the last
  line" is drawn a row up**, on the prompt's text and not on the row the
  buffer starts on. The ignored
  `right_prompt_on_last_line_after_a_prompt_ending_in_newline` is this.
- **A right prompt wider than the screen is printed on an empty row** and
  wraps. The frame draws none.
- **A buffer taller than the screen drops the right prompt with the first
  prompt row**, also when it is on a later prompt row still on screen.
- **A tab gets no width**, in the buffer (the row runs into the right
  prompt and is printed over it) and in the right prompt (it starts too
  far right). The frame counts the blanks.
- **A right prompt of two lines is measured as one and printed with its
  line break.** The frame draws its first line. A choice, not parity:
  nothing says what such a right prompt should do.

Found with the markers, pinned per painter:

- **Without coloring the continuation loses its markers.**
  `render_around_insertion_point` strips every escape from the buffer
  with `strip_ansi`, the `A;k=s` and `B` of the continuation with them,
  while the painter still sends the prompt's own. The frame sends them
  whatever the coloring. `only_the_frame_marks_a_continuation_without_coloring`.
- **One line wrapping onto more rows than the screen has gets its prompt
  start**, for a prompt the same paint scrolls out: `compute_layout`
  counts lines and not rows. The frame holds it back as both painters do
  for a buffer of many lines.
  `only_the_frame_holds_back_the_prompt_start_of_a_wrapped_line_taller_than_the_screen`.

One place where the frame is the one that differs, and arguably the worse:

- **With the right prompt on the first of several prompt rows**, the frame
  writes it after that row and before the rest of the prompt, since it
  writes row by row. The markers and their order are the streaming
  painter's, but the later prompt rows are written while `P;k=r` is the
  last marker, where the streaming painter writes the whole left prompt
  under `A;k=i` and jumps back up. Terminals tag both as prompt. Fixing it
  means writing an aside out of row order, or a repaint marker after it.
  `a_right_prompt_above_the_last_prompt_row_is_written_in_row_order_by_the_frame`.

## Settled along the way

- A newline that ends the prompt adds no prompt row. That row is the
  buffer's, and the right prompt "on the last line" goes there. The
  streaming painter does that only with an indicator on the row. Without
  one it draws the right prompt a row up, see "Where the streaming painter
  is wrong".
- Only the parts the `Prompt` trait already gives go into `LayoutInput`.
  No header/before/after parts and no new public trait until the layout has
  rules for them (#526).
- `top` is a frame row, `anchor` a screen row; frame row `r` is drawn on
  screen row `anchor + r - top`.
- `large_buffer` after a frame paint is `frame.height() > height`. Every
  reader of the field is streaming code that sets it again before reading,
  so it goes with the streaming painter.
- A tall frame keeps its top while the cursor's row fits below it, as the
  streaming painter does: the viewport skips rows only to bring the
  cursor's row onto the last screen row. It used to show the bottom of the
  frame up to the cursor's row, which dropped the first prompt row of a
  frame one row too tall. `a_large_buffer_keeps_the_prompts_trailing_newline`
  caught it. With a menu the viewport also keeps the rows the menu needs,
  see "Built: a menu is rows of the frame".
- A menu that draws more rows than it books, as the IDE menu does for a
  long description, has all of them in the frame, and the paint makes
  room for them. The streaming painter scrolls for the rows booked and
  lets the menu have what happens to be left below.

## What turning the switch on took

From when the frame was on by default, kept for when the switch goes. Ten
lib tests failed. One was the viewport rule above. The rest:

- Five hint tests in `engine.rs` painted on an unsized painter, 0 by 0,
  where the frame draws nothing. They are sized now and use a short prompt,
  since a working directory long enough to wrap splits the bytes they
  search. The real start path turns an unreported size into 80 by 24; a
  `Resize(0, 0)` event still reaches the painter as it is.
- Byte assertions on the streaming painter's output moved to `TestScreen`,
  or pin the streaming painter with `set_paints_frames(false)` where the
  bytes are the point (erasing first for a line of uncertain width).

## What putting it behind the switch took

One test failed with the default off,
`the_frame_draws_the_continuation_after_each_buffer_newline`. Two more
frame tests passed on the streaming painter and would have gone on testing
the wrong one: `a_frame_growing_past_the_last_row_scrolls_by_what_it_lacks`
and `a_frame_taller_than_the_screen_shows_its_bottom_from_the_top_row`. All
three opt in now. After any change of the default, look for tests that
still pass and no longer test what their name says.

`a_paint_that_reserves_nothing_draws_no_status_rows` has the assertion from
`main` again, which expects a streaming layout. The hint tests in
`engine.rs` stay sized and on the short prompt and run on the default
painter. `through_the_frame_a_buffer_line_starts_with_one_multiline_indicator`
is the one engine test of the frame: it fails with the continuation drawn
twice if the engine stops handing over the bare buffer.

## Next

1. Done: the resize screen tests. `top` in the `resolve_resize` argument is
   not pinned by them: the saturating subtraction gives the same anchor
   without it unless the terminal's cursor sits lower than the frame expects.
2. Done: the frame is behind `Reedline::with_frame_painter`, off by default.
3. Done (P3): source tags, exact buffer indices, clicks through the frame.
4. Done: the regions, one `frame_can_paint` condition each. Status line
   and footer (P5), right prompt (P6), semantic markers (P8), the style
   per cell, and menus with their clicks (P7).
5. Done: the open points of P7. The IDE menu's minimum is capped at half
   the screen, and the frame scrolls for the buffer lines a menu covers
   when the menu opens. Left for a follow-up on `main`, since they change
   the menus under both painters: the list menu's page size and the
   description menu's rows, see "Where a menu's numbers come from".
6. Done, the placement half: `Menu::placement` and `MenuPlacement`, see
   "A menu says where it goes". Left for after the streaming painter is
   gone: a surface for menus that draw their own cells (`measure` and
   `render` as default methods on `Menu`), whose cells can carry the
   entry they show, which `Source::Menu` does not.
7. Real terminal testing with the switch on: the four menus in nushell,
   a tall buffer, a narrow window, clicks on entries, tmux.
8. Delete the streaming painter and the switch, `with_frame_painter`
   included, in one go.

The row diff comes after this PR: the streaming painter redraws in full
too, so it is not parity. `CellStyle` is what it will compare, and a
rewritten run of cells can start anywhere on a row now, since no cell
depends on what was written before it.

## Open

- **A window resized faster than the prompt repaints left copies of the
  prompt above it.** Reported on 2026-12-03 in rio under niri, which
  animates the width, with a buffer wrapped over four rows. Both
  painters did it. The anchor after a resize is the cursor row the
  terminal reports less the cursor's row in the new layout. A resize
  event carries the size at its signal, so a paint was laid out for a
  width the terminal had left, its cursor went on the row of that
  layout, and the next event took the row for one of its own layout.
  Fixed for a terminal that says its size truthfully: `handle_resize`
  takes the size from the terminal (`W::size`) and reads it again after
  the cursor answered, and `Reedline::repaint` starts with
  `Painter::catch_up_with_terminal`, for a paint that comes before the
  event. `a_resize_event_behind_the_terminal_does_not_move_the_block`
  fails with the copy above the prompt when the terminal's answer is
  taken away. Not checked in rio: the sandbox has no display.
  Still there in tmux at 24 width steps 0.15 s apart, clean at 0.3 s:
  tmux hands the pty its new size up to 250 ms late (`terminal::size()`
  read 91 columns on a screen of 88), which nothing here can see past.
  What is left everywhere is a resize between the size read and the
  terminal taking the paint.
- **The frame places the cursor by its own column count.** `write_frame`
  ends with a `MoveTo` to the column the layout worked out. The streaming
  painter leaves the cursor where the terminal put it after printing, or
  saves and restores it, so it stays right on a terminal that measures a
  grapheme differently (ambiguous-width characters, some emoji). On such a
  terminal the frame's cursor lands a column off, and a row the frame
  thinks is full wraps early. Not seen on a real terminal yet; the
  `an_ambiguous_width` case shows the bytes. One way out for the common
  case: write the cursor's row last and skip the move when the cursor sits
  at the end of it.
- Multi-line hints get their continuation from `continue_hint_lines` in the
  engine. Harmless in the frame (hint cells take no index), but the layout
  could own it like the buffer's.
- The hint's continuation markers reach the frame as `Escape` cells, not
  `Mark`, since the engine writes them into the hint string. The region
  map shows them as `^`. Ends when the layout owns the hint's
  continuation.
- A paint whose marks changed in `begin_paint` is laid out twice. Only
  after a re-anchor onto another row, so not per keystroke.
- `TERM=dumb` needs no fallback. Probed on 2026-12-02, ten paints on both
  painters: the same screen in all, and the cursor right in the frame where
  the streaming painter leaves it after its last print (mid line, a hint,
  a status line, a multi-line buffer). Both still send cursor moves and
  clears there, and both put the prompt on the bottom row for want of a
  cursor query. The probe was not kept as tests yet.
- The engine sizes `status_room` from `PromptLines::required_lines`, the
  streaming painter's estimate, for a frame paint without an active menu.
  Where the estimate is a row short (an empty last line) the frame may
  give up a footer the engine thought had room. With an active menu the
  room is the frame's, see "Where a menu's numbers come from". The same
  measure would do for every frame paint with a status line or a footer,
  at the price of one more layout on each.
- `measure_block_under_menu` and `repaint_frame` each fill in a
  `LayoutInput`. The measure names only the parts above a menu, so a part
  added to the block has to be added in both.
- `FrameClick::Menu` passes the screen column on. Right for a block,
  which starts on column 0. A menu anchored at a column will want it
  counted from its area.
- Styles a host put into its strings are sent with coloring off and on
  `TERM=dumb`, as before. Whether to strip them is undecided.
- An SGR sequence that resets in the middle (`ESC[1;0;31m`) is appended
  like any other. Right on screen, since the whole run of sequences is
  replayed, but the style does not compare equal to plain red.
- A style that never resets grows by every sequence, and each row that
  starts in it sends all of it. nushell's default prompt does this within
  one row, which the tail rule above covers; a prompt that carries such a
  style over many rows would still pay per row.
- `Room` has no doc of its own; `make_room`'s covers both fields.
- **Prompt scroll over ssh to Windows: fix committed, not yet confirmed.**
  Daren's recording (macOS, `ssh` to Windows, nu 0.117.1, two-row prompt
  with a right prompt) scrolls one row per keystroke once the prompt sits
  on the bottom row, leaving a copy of the first prompt row each paint.
  Seen with both painters. Turning off `shell_integration.osc133` was the
  only thing that changed it, which ruled out the right-prompt-in-the-last-
  column lead. Cause, as far as we can tell: the painter sent OSC 133 `A`
  on every paint. `A` starts a fresh line when the cursor is off column 0,
  and ConPTY passes it through ahead of the cursor move written before it.
  `2fe8f94` (and `1e8c302` on v1, #1299) sends `A` once per prompt and
  `P;k=i` on repaints. Still open:
  - Daren reruns with the fix. His `osc133` toggle also turned off mouse
    click mode and the per-keystroke `B` and `P;k=r`. If the scroll
    survives, those are next.
  - Which terminal he uses on the Mac. Ghostty does a fresh-line on `A`,
    Kitty does not. The bytes would settle it:
    `script -q ~/rprompt.log ssh windows`.

## Lessons from the OSC 133 bug

v1's frame copied the streaming painter's per-paint `A`, and the tests
could not see it. Written before the semantic markers region was built.
What P8 did with each is in "Built: the semantic markers are cells": the
markers are cells by decision, the state of the terminal's mark is still
the painter's `prompt_marked`, and the tests read the bytes as markers
with `semantic_marks`. `TestScreen` was not taught OSC 133.

- **Marks are terminal state, not cells.** `A` starts a fresh line, arms
  `click_events` and leaves a mark on its row. Track "the terminal holds
  the prompt mark on row R" in the painter (`prompt_marked` today),
  separate from any frame cache. Change it only on events that move or
  wipe the mark, never when the cache is lost. v1 re-sent `A` from every
  `forget_frame`, so on every idle poll.
- **The marker belongs to the rewrite of the prompt's cells.** A diffed
  frame that leaves the prompt row alone sends no marker. One that rewrites
  prompt cells sends one before them, since Ghostty tags each cell with
  the semantic state the cursor has when it is written, and after `B`
  that is input. The lifecycle above only picks which: `A` for a new or
  moved prompt, `P` otherwise. Whatever the paint rewrote, the last marker
  it sends is `B`, so the next keystroke's text counts as input.
- **`write_frame` emits nothing that moves the cursor except its own
  moves.** List the exceptions and keep them off the per-paint path: `A`
  (fresh line), a cell in the last column (pending wrap), `\r\n`. A test
  that scans one paint's bytes for them is cheap.
- **`both_painters` is the wrong oracle for markers.** It treats the
  streaming painter as correct, and `vt100` drops OSC 133, so the test
  screen never shows a fresh line from `A`. Test markers against the
  protocol instead: one `A` per prompt, and the cursor in column 0 when
  it arrives. Better, teach `TestScreen` OSC 133 (row marks and Ghostty's
  fresh-line on `A`), so a stray scroll shows up as a screen diff.
- **Seen with both painters means shared code.** Look at markers, the
  `Prompt` trait and the prompt rendering before either painter's layout.
  The right-prompt lead was a layout theory, and layout is what the two
  painters do not share.

## Pushed and not pushed

The fork holds the branch up to `38bb30b`, checked on 2026-12-03: the
soft wrap, the menu fixes and the scroll on opening are all there. Not
pushed: `MenuPlacement` and this note's update, which sit on top, so a
plain `git push origin feat/frame-painter-v2` does it, no force.

`c2e1e42` is this branch's own copy of the OSC 133 fix. #1352 carries the
same fix to `main`. The two are not reconciled yet: when #1352 merges, the
next merge of `main` has to settle them.

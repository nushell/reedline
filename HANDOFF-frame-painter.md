# Frame painter v2: handoff

Working notes for `feat/frame-painter-v2`. Drop this file before the PR
merges.

State as of 2026-12-03, with `upstream/main` (`6608dde`) merged in. The
branch takes `main` by merge from here on, never by rebase: a rebase needs
a force push. The hint reaches the layout as a plain `&str` since #1340,
the buffer as runs of the editor's text (see below), and the frame needs
no `\r` of its own: it moves the cursor to each row.

## Decision: switch first, then remove

This replaces the earlier "replace, not flag". The frame painter lands on
`main` in pieces, off by default, behind the public builder
`Reedline::with_frame_painter(bool)`. No env var, in tests or anywhere
else. Nushell has an experimental option that calls the builder.

`Painter::paints_frames` is the one gate. It starts off, the builder sets
it through `Painter::set_paints_frames`, and with it on
`Painter::frame_can_paint` still sends every paint the frame cannot draw
yet to the streaming painter. Each region the frame learns removes one
condition from it. The switch and the streaming painter go together at the
very end, and with them `print_small_buffer`, `print_large_buffer`,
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
`Escape`, `Mark`. What a click on a cell means comes from the tag alone.
The row ranges on `Frame` (`status`, `footer`, and the block before them)
are for the vertical budget only. `Menu(item)` gets its variant with the
package that draws it (P7). Three matches name every variant with no
wildcard: `click_offset`, `Source::letter` for the region map and, for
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
  status line, `F` footer, `R` right prompt, `.` a column no cell covers
  (the gap before the right prompt). Nothing after the row's last cell.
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
- anything else: nothing

`Painter::click_in_frame` is what the engine's `handle_mouse_click` asks
first. Its outer `None` says the screen does not show a frame paint, and
the `RenderSnapshot` path runs as on `main`.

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

### The guard against an undrawn part

`repaint_frame` destructures `PromptLines` with no `..`, and `layout` does
the same with `LayoutInput`. A field added to either does not compile until
it is drawn, kept for the exit path, or named as refused by
`frame_can_paint`.

## Built: the right prompt is an aside of its row (P6)

A `Row` holds the right prompt apart from its other cells, as
`Row::aside: Option<Aside>` with `column`, `after` and `cells` tagged
`RightPrompt`. Not in the one list of cells, for two reasons:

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

## What `frame_can_paint` still refuses

A menu, and nothing else. A paint with a right prompt, colors and OSC 133
is a frame paint: `a_paint_with_a_right_prompt_and_osc_133_is_a_frame_paint`
in `engine/frame_tests.rs`.

## What exists

`src/painting/frame/`, pure, no terminal:

| File | What |
|---|---|
| `token.rs` | `tokens(text)`: escapes and graphemes |
| `grid.rs` | `Frame`, `Row`, `Aside`, `Cell`, `Source`, `Hit`, `Position { row, col }`, `RightPrompt`. In a row: slot (place in `cells`), column (on screen), index (buffer grapheme). `Frame::hit`, `Frame::viewport`, `Frame::right_prompt`, `Frame::mark_above` |
| `builder.rs` | the one grapheme walk. `position()` resolves a pending wrap, `rows_drawn()` leaves out the row a last newline opened, `tab()` draws a tab as blanks, `put_raw()` the editor's text, `put_grapheme()` one grapheme or a part of one, `newline_cell()`, `buffer_end()`, `semantic_mark()`, `put_rows()`, `cells_on()`, `wraps()` |
| `layout.rs` | `LayoutInput` (left, indicator, continuation, before, after, hint, status, footer, right prompt and its row, marks, width), `BufferText`, `Span`, `Marks`, `Count` and `layout()` |
| `click.rs` | `click_offset(hit, buffer)` |
| `style.rs` | `CellStyle { sgr, link }`, `CellStyle::write_change_to`, `StyleTracker::apply` |
| `map.rs` | `Frame::region_map()` and, for tests, `Frame::style_map()` and `region_map_of(literal)` |
| `write.rs` | `write_frame(frame, shown, anchor, width, height, out)`, full redraw from the anchor, each cell in its style, an aside written after the prompt's cells; `text_of(cells)`; `make_room(anchor, visible, height) -> Room { scroll, anchor }` |

Painter side:

- `StyledText::render_buffer_around`: the buffer as runs of its own text.
  The public `render_around_insertion_point` keeps its output.
- `PromptLines::continuation`, `with_bare_buffer`, `frame_buffer()`. The
  engine renders the runs only while `paints_frames` is on, so the second
  pass costs nothing with the switch off.
- `src/painting/painter/frame.rs`: `frame_can_paint`, `repaint_frame`,
  `PromptParts`, `PaintMarks`, `paint_marks`, `PaintedFrame`,
  `painted_frame`, `frame_hit`, `click_in_frame`, `record_frame_exit`,
  `frame_map_for_test`.
- `fit_status_rows` moved to `painting/utils.rs`, since the viewport uses
  it too.
- `Painter::begin_paint(prompt_rows, rows_before_cursor)` in `painter.rs`:
  what both paint paths start with. Reset and hide, the prompt height,
  `resolve_resize`, `reconcile_stale_anchor` and the assert on an anchor
  never set. Each path passes its own row counts.

`repaint_frame` order, which has to hold: prompt parts, the marks, layout
and the viewport, which write nothing, then `begin_paint` with
`cursor.row - shown.start + 1` rows before the cursor, the marks again and
a second layout if they changed, height and the viewport again, then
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
  caught it. Revisit when menus become frame rows: the viewport then has to
  keep some menu rows on screen too, as `large_buffer_offset` does today.
  That is one more step in the order `Frame::viewport` lists, and one more
  row range on `Frame`.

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
4. Regions, one `frame_can_paint` condition each, each first as a
   `both_painters_through_the_frame` case. Done: status line and footer
   (P5), right prompt (P6), semantic markers (P8), and the style per cell
   that menus need. Left: menus and menu clicks (P7). Menus keep returning
   their painted strings through the `Menu` trait. The frame lays one out
   as a sub-frame, by a builder of its own as the right prompt is, so its
   styles are its own, and composites it as runs of cells per row: a
   block of rows below the buffer, or anchored at a column. `Row::aside`
   is the first such run and the shape to generalize: a column, cells,
   and a place in the write order. With the style in the cell a run can
   sit over or beside styled text, and the writer already ends each run
   in the default style. A click on a menu still goes through the
   `RenderSnapshot`, since a paint with a menu is a streaming paint. For
   P7:
   - The viewport has to keep menu rows on screen, see "Settled along the
     way".
   - A menu is the only way left to make a paint fall back, and the tests
     that need a fallback open one: `open_menu` in `engine/frame_tests.rs`
     and the `a_paint_by_the_streaming_painter` case in `screen_tests.rs`.
     They go, or change meaning, with P7.
   - With a menu open the streaming painter draws no hint and the status
     line above the menu, and the status rows shrink for it
     (`fit_status_rows`, `menu_room`).
5. Delete the streaming painter and the switch, `with_frame_painter`
   included, in one go.

The row diff comes after this PR: the streaming painter redraws in full
too, so it is not parity. `CellStyle` is what it will compare, and a
rewritten run of cells can start anywhere on a row now, since no cell
depends on what was written before it.

## Open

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
  streaming painter's estimate, also for a frame paint. Where the estimate
  is a row short (an empty last line) the frame may give up a footer the
  engine thought had room.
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

The fork holds the branch up to `17570b7`, on `5004447`. Not pushed: the
merge of `upstream/main` (`9c4fb60`) and what came after it, the switch
(`f12dfc9`), `begin_paint` (`12bd324`), the tabs (`a4ef1bc`), P3
(`9524789`, `c893b56`, `9187fa7`), P5 (`67a8727`, `532c2c4`), the region
map (`513364c`), the two fixes after it (the two commits up to `9123fe9`), P6
(`553db3b`, `4ea3bcb`), P8 (`a76fa07`, `52f7c17`), the styles (`1daaa0c`,
`1017b1f`, `58c3d67`, `7015e1f`) and the updates of the handoff. They sit on top of what the fork has, so a plain
`git push origin feat/frame-painter-v2` does it, no force.

`c2e1e42` is this branch's own copy of the OSC 133 fix. #1352 carries the
same fix to `main`. The two are not reconciled yet: when #1352 merges, the
next merge of `main` has to settle them.

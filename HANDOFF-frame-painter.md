# Frame painter v2: handoff

Working notes for `feat/frame-painter-v2`. Drop this file before the PR
merges.

State as of 2026-12-01, with `upstream/main` (`6608dde`) merged in. The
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
`Buffer(n)`, `BufferEnd`, `Hint`, `Status`, `Footer`, `Escape`. What a
click on a cell means comes from the tag alone. The row ranges on `Frame`
(`status`, `footer`, and the block before them) are for the vertical
budget only. `Menu(item)` and the right prompt get their variants with the
packages that draw them (P7, P6). Two matches name every variant with no
wildcard, `click_offset` and, for `LayoutInput`, `layout`, so a new source
or part does not compile until it is handled there.

Two variants are not in the shape first agreed:

- `BufferEnd`, a cell of no width after the last grapheme. It is what a
  click past the last line finds, and all there is on an empty buffer.
- `Escape`, for every escape cell whichever text it was in. No column
  finds one, so the tag is never the answer to a click.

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
  history search.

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

## What exists

`src/painting/frame/`, pure, no terminal:

| File | What |
|---|---|
| `token.rs` | `tokens(text)`: escapes and graphemes |
| `grid.rs` | `Frame`, `Row`, `Cell`, `Source`, `Hit`, `Position { row, col }`. In a row: slot (place in `cells`), column (on screen), index (buffer grapheme). `Frame::hit`, `Frame::viewport` |
| `builder.rs` | the one grapheme walk. `position()` resolves a pending wrap, `rows_drawn()` leaves out the row a last newline opened, `tab()` draws a tab as blanks, `put_raw()` the editor's text, `newline_cell()`, `buffer_end()`, `put_rows()` |
| `layout.rs` | `LayoutInput` (left, indicator, continuation, before, after, hint, status, footer, width), `BufferText`, `Span` and `layout()` |
| `click.rs` | `click_offset(hit, buffer)` |
| `write.rs` | `write_frame(frame, shown, anchor, width, height, out)`, full redraw from the anchor; `make_room(anchor, visible, height) -> Room { scroll, anchor }` |

Painter side:

- `StyledText::render_buffer_around`: the buffer as runs of its own text.
  The public `render_around_insertion_point` keeps its output.
- `PromptLines::continuation`, `with_bare_buffer`, `frame_buffer()`. The
  engine renders the runs only while `paints_frames` is on, so the second
  pass costs nothing with the switch off.
- `src/painting/painter/frame.rs`: `frame_can_paint`, `repaint_frame`,
  `PromptParts`, `PaintedFrame`, `painted_frame`, `frame_hit`,
  `click_in_frame`, `record_frame_exit`.
- `fit_status_rows` moved to `painting/utils.rs`, since the viewport uses
  it too.
- `Painter::begin_paint(prompt_rows, rows_before_cursor)` in `painter.rs`:
  what both paint paths start with. Reset and hide, the prompt height,
  `resolve_resize`, `reconcile_stale_anchor` and the assert on an anchor
  never set. Each path passes its own row counts.

`repaint_frame` order, which has to hold: prompt parts, layout and the
viewport, which write nothing, then `begin_paint` with
`cursor.row - shown.start + 1` rows before the cursor, height and the
viewport again, then `make_room`, scroll, `mark_verified`, `write_frame`,
exit state, the kept frame, cursor shape and show, `end_frame`, flush. The reset and the hide are the first bytes out, and
nothing is drawn before the terminal queries finish. No synchronized
update of its own (#1302).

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
  reset follows both. The frame resets after each. Not pinned: the test
  screen compares no colors.

## Settled along the way

- A newline that ends the prompt adds no prompt row. That row is the
  buffer's, and the right prompt "on the last line" goes there, as the
  streaming painter places it today.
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
   `both_painters_through_the_frame` case. Done (P5): status line and
   footer. Left: right prompt (P6), menus and menu clicks (P7), semantic
   markers (P8, OSC 133 as marks). Menus keep returning their painted
   strings through the `Menu` trait; the frame lays those out as rows. A
   click on a menu still goes through the `RenderSnapshot`, since a paint
   with a menu is a streaming paint.
5. Delete the streaming painter and the switch, `with_frame_painter`
   included, in one go.

`CellStyle` and the row diff come after this PR: the streaming painter
redraws in full too, so neither is parity.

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
- **A `\r` and its `\n` in two different styled runs** count as two
  graphemes in the frame and as one in the editor, so every index after
  them is one too high. The same holds for any grapheme cluster a
  highlighter splits between two runs. Counting bytes instead of graphemes
  would end this, now that the frame gets the editor's own text, but
  `Buffer(n)` as a grapheme count is the agreed shape.
- **History search through the frame draws the continuation** after each
  newline of a multi-line match, since `layout` puts it after every newline
  of `BufferText::Drawn` too. The streaming painter draws none there. Read
  from the code, not tested.
- The engine sizes `status_room` from `PromptLines::required_lines`, the
  streaming painter's estimate, also for a frame paint. Where the estimate
  is a row short (an empty last line) the frame may give up a footer the
  engine thought had room.
- A row whose cells leave a background color open is cleared to its end
  in that color by `write_frame`. True of the prompt before, and now of a
  status line of several lines styled across its line break.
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
could not see it. Before the semantic markers region (Next, step 4):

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
(`9524789`, `c893b56`, `9187fa7`), P5 (`67a8727`, `532c2c4`) and the
updates of the handoff. They sit on top of what the fork has, so a plain
`git push origin feat/frame-painter-v2` does it, no force.

`c2e1e42` is this branch's own copy of the OSC 133 fix. #1352 carries the
same fix to `main`. The two are not reconciled yet: when #1352 merges, the
next merge of `main` has to settle them.

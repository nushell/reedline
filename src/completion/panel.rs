//! The rows completions are shown in, under the line and its status.

use super::{Completions, Pick, Preview, Suggestion};
use crate::painting::{clip, escape_row, escape_row_keep_sgr, strip_ansi, text_width};
use nu_ansi_term::{Color, Style};
use std::{ops::Range, sync::Arc};
use unicode_segmentation::UnicodeSegmentation;

/// What a [`Panel`] draws.
#[derive(Clone, Copy)]
pub struct View<'a> {
    /// The completions shown, best first. Empty when the panel shows only the
    /// [`preview`](Self::preview) of the token under the cursor, as it does in
    /// the normal modes of vi and helix, which have nothing to insert.
    pub completions: &'a Completions,
    /// The one selected, if any. While nothing is, the panel only shows what
    /// a Tab would offer.
    pub selected: Option<usize>,
    /// The screen column where the word the completions replace starts, on
    /// the row of the cursor. A panel may draw from here, to sit under the
    /// word instead of at the edge of the screen.
    pub anchor: u16,
    /// Columns each row may take, counted from the edge of the screen.
    pub width: u16,
    /// The most rows the panel may take, preview included. With one, there is
    /// only room for a strip.
    pub rows: u16,
    /// The most rows the list may take. A preview popped out beside it may
    /// run to `rows`.
    pub list_rows: u16,
    /// The rows the panel may take without the screen scrolling. A panel taller than this
    /// moves the line up to make room, and the line jumps when the panel grows past it, as a
    /// preview opening would make it: a preview is best kept to the list's height or this,
    /// whichever is more.
    pub still_rows: u16,
    /// The preview of the selected item, while there is one to show, or of
    /// the token under the cursor when `completions` is empty.
    pub preview: Option<&'a Preview>,
    /// Whether the preview is unfolded: the panel draws
    /// [`Preview::shown`]`(unfolded)` and the fold's
    /// [label](Preview::fold_label).
    pub unfolded: bool,
    /// The first item of the list drawn on the last paint, which the engine keeps from one paint
    /// to the next: the window of the list stays where it is until the selection comes near its
    /// edge. A panel draws from here through [`scroll_list`], and reports the window it drew
    /// through [`Panel::list_window`], which becomes the next offset. It is what the panel's
    /// hit-testing answers by too, so that what is clicked is what is drawn there.
    pub list_offset: usize,
    /// The rows the selection is kept from the edge of the list's window, if it can be:
    /// [`scroll_list`] scrolls ahead of it by this much. 0 after a click, which would otherwise
    /// move the row under the pointer.
    pub list_scrolloff: usize,
    /// The first of the preview's rows to draw, once it is scrolled. A panel
    /// draws from here as far as it has room, through [`scroll_window`].
    pub preview_offset: usize,
    /// The part of the preview reached with Alt+Up and Alt+Down, if any, which Enter or a Tab
    /// takes: a panel draws its rows in the style of the selected item. They index
    /// [`Preview::shown`]`(unfolded)`, as [`Hit::Preview`] does, and the engine has scrolled
    /// the preview so that they are in view.
    pub pick: Option<&'a Pick>,
    /// Whether styling may be used.
    pub use_ansi_coloring: bool,
}

/// What a mouse click landed on in a [`Panel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// A row of the list: the index of its item.
    Item(usize),
    /// A row of the selected item's preview: its index among the rows the
    /// preview shows, [`Preview::shown`], counted from its first row however
    /// far it is scrolled. What clicking one means is up to the completer,
    /// through [`Completer::preview_clicked`](crate::Completer::preview_clicked).
    Preview(usize),
    /// The label of the preview's fold.
    Fold,
    /// The panel's frame or padding: part of the panel, with nothing to act
    /// on.
    Frame,
}

/// The part of a [`Panel`] a position belongs to, which decides what the mouse wheel turns there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    /// The list of completions, its frame and its blank cells included: the wheel moves the
    /// selection.
    List,
    /// The preview of the selected item, its frame and its blank cells included: the wheel
    /// scrolls it.
    Preview,
}

/// Draws completions as rows of text, which may carry SGR styling.
///
/// Reedline's [`DefaultPanel`] draws a plain list. A host draws its own to
/// match the rest of its output, reading what its completer put in
/// [`Completions::data`].
pub trait Panel: Send {
    /// The rows for `view`, at most `view.rows`, each at most `view.width`
    /// columns wide; a wider one is cut. A view with no completions and a
    /// preview is to be drawn as that preview alone, framed as a preview is
    /// beside a list, and one with neither as no rows.
    fn render(&mut self, view: &View<'_>) -> Vec<String>;

    /// Text for the end of the status line, such as the description of the
    /// selected item, drawn dimmed unless it is styled, and cut to what the
    /// line has room for. Only its first line is used.
    /// Asked for the frame's `view` before it is laid out, so `anchor` is 0
    /// and `rows` is as many as the list could take. The default has none.
    fn hint(&mut self, view: &View<'_>) -> Option<String> {
        let _ = view;
        None
    }

    /// The item drawn at `row` of the last render, `column` columns in, for
    /// mouse selection.
    fn item_at(&self, row: u16, column: u16) -> Option<usize> {
        let _ = (row, column);
        None
    }

    /// What was drawn at `row` of the last render, `column` columns in, for a
    /// mouse click: `None` where the panel drew nothing, which a click
    /// closes it from. The default knows only [`item_at`](Self::item_at).
    fn hit_at(&self, row: u16, column: u16) -> Option<Hit> {
        self.item_at(row, column).map(Hit::Item)
    }

    /// The part of the panel `row` of the last render, `column` columns in, belongs to, for the
    /// wheel: unlike [`hit_at`](Self::hit_at) it answers for the frame and the blank cells too,
    /// so that the wheel over the border of the preview scrolls the preview, and over the border
    /// of the list moves the selection. `None` where the panel does not know, which the wheel
    /// treats as the list. The default derives it from [`hit_at`](Self::hit_at), which knows
    /// nothing of a frame.
    fn region_at(&self, row: u16, column: u16) -> Option<Region> {
        match self.hit_at(row, column)? {
            Hit::Item(_) => Some(Region::List),
            Hit::Preview(_) | Hit::Fold => Some(Region::Preview),
            Hit::Frame => None,
        }
    }

    /// The items of the list drawn in the last render, as indices into
    /// [`Completions::items`]. Reedline adopts its start as the [`View::list_offset`] of the
    /// next paint, so that the panel's window and the clicks it answers are one thing. `None`,
    /// which is what the default says, leaves the offset at 0.
    fn list_window(&self) -> Option<Range<usize>> {
        None
    }

    /// The rows of the preview drawn in the last render, as indices into
    /// [`Preview::shown`], not counting the fold's label. Reedline reads the offset the panel
    /// really drew from, which the panel holds back to fill its room, so that scrolling and the
    /// pick count from what is on screen. `None`, which is what the default says, leaves reedline
    /// to its own estimate of the room.
    fn preview_window(&self) -> Option<Range<usize>> {
        None
    }

    /// The columns a preview may take for `view`, which holds no preview, the
    /// panel's own frame included. Asked before the preview is, and passed on
    /// as the width of [`Completer::preview`](crate::Completer::preview), so
    /// that the completer wraps its rows to what the panel has room for
    /// rather than the panel clipping them. The default is the whole width.
    fn preview_room(&mut self, view: &View<'_>) -> u16 {
        view.width
    }
}

/// Styles of the [`DefaultPanel`].
#[derive(Debug, Clone)]
pub struct PanelStyle {
    /// An item's value.
    pub text: Style,
    /// The selected item.
    pub selected: Style,
    /// An item's description.
    pub description: Style,
    /// The characters the typed text matched.
    pub matched: Style,
}

impl Default for PanelStyle {
    fn default() -> Self {
        Self {
            text: Style::new(),
            selected: Style::new().reverse(),
            description: Style::new().fg(Color::DarkGray),
            matched: Style::new().underline(),
        }
    }
}

/// A list of values with their descriptions beside them, the selected one
/// reversed. With one row it is a strip of values. A preview pops out beside
/// the list, or under it when the screen is too narrow for both, and is left
/// out when the screen is too narrow or short to give it readable rows. With
/// no list, only a preview, it draws just the preview.
#[derive(Debug, Default)]
pub struct DefaultPanel {
    style: PanelStyle,
    /// Whether each row of the list shows its number, which a row selector such as `!2`
    /// typed after the word picks.
    numbered: bool,
    /// What the list remembers of the answer it draws.
    listing: Listing,
    /// The items the list drew in the last render.
    listed: Range<usize>,
    /// Where the last render drew the preview.
    placed: Option<Placed>,
}

/// What the list remembers of an answer while it is scrolled: the columns it took, which only
/// grow, so that moving through the list does not make the box jitter. Where its window is
/// belongs to the view.
#[derive(Debug, Default, Clone)]
struct Listing {
    answer: Option<Arc<[Suggestion]>>,
    /// The width of the screen it was drawn for.
    width: u16,
    /// Columns of the values.
    value_cols: u16,
    /// Columns of the widest row, the label of the rest included.
    cols: u16,
}

/// Where the preview went in the last render.
#[derive(Debug, Clone)]
struct Placed {
    /// The row it starts on.
    top: u16,
    /// The column it starts at.
    left: u16,
    /// The rows of the preview drawn, as indices into the rows it shows.
    window: Range<usize>,
    /// Whether the fold's label follows them.
    label: bool,
}

impl DefaultPanel {
    /// A panel drawn in `style`.
    pub fn new(style: PanelStyle) -> Self {
        Self {
            style,
            ..Self::default()
        }
    }

    /// Shows the number of each row of the list before it, counted from 0, the number a row
    /// selector typed after the word picks: `!2` highlights the row numbered 2, and taking it
    /// puts it in place of the word and the selector. Selectors work without the numbers too.
    #[must_use]
    pub fn with_numbers(mut self, numbered: bool) -> Self {
        self.numbered = numbered;
        self
    }

    /// The rows of `preview` that fit `room` rows, scrolled to its offset, with the fold plainly
    /// as the last one and the pick in the style of the selected item, each cut to the width.
    /// The rows of the preview they are, too.
    fn preview_rows(
        &self,
        view: &View<'_>,
        preview: &Preview,
        room: u16,
    ) -> (Vec<String>, Range<usize>, bool) {
        let label = preview.fold_label(view.unfolded);
        let shown = preview.shown(view.unfolded);
        let room = usize::from(room).saturating_sub(usize::from(label.is_some()));
        let window = scroll_window(shown.len(), view.preview_offset, room);
        let picked = |index: usize| view.pick.filter(|pick| pick.rows.contains(&index));
        let cols = shown[window.clone()]
            .iter()
            .map(|row| text_width(&strip_ansi(row)))
            .max()
            .unwrap_or(0);
        let mut rows: Vec<String> = shown[window.clone()]
            .iter()
            .enumerate()
            .map(|(offset, row)| match picked(window.start + offset) {
                // Plain text, padded to a block, so that the style runs the same way through it.
                Some(_) if view.use_ansi_coloring => {
                    let plain = strip_ansi(row);
                    let pad = usize::from(cols.saturating_sub(text_width(&plain)));
                    paint(
                        Some(self.style.selected),
                        &format!("{plain}{}", " ".repeat(pad)),
                    )
                }
                _ => row.clone(),
            })
            .collect();
        let has_label = label.is_some();
        if let Some(label) = label {
            let style = view.use_ansi_coloring.then_some(self.style.description);
            rows.push(paint(style, &label));
        }
        // A preview row is one terminal row: control text, a completer's included, is shown
        // rather than obeyed, and only SGR is kept.
        let rows = rows
            .iter()
            .map(|row| clip(&escape_row_keep_sgr(row), view.width))
            .collect();
        (rows, window, has_label)
    }

    /// The list of `view` in at most `rows` rows.
    fn list(&mut self, view: &View<'_>, rows: u16) -> Vec<String> {
        let items = &view.completions.items;
        let style = |style: Style| view.use_ansi_coloring.then_some(style);
        let listing = &mut self.listing;
        let same = listing.width == view.width
            && listing
                .answer
                .as_ref()
                .is_some_and(|answer| Arc::ptr_eq(answer, items));
        if !same {
            *listing = Listing {
                answer: Some(Arc::clone(items)),
                width: view.width,
                ..Listing::default()
            };
        }
        // The window stays where it was until the selection comes near its edge.
        let window = scroll_list(
            items.len(),
            usize::from(rows),
            view.list_offset,
            view.selected,
            view.list_scrolloff,
        );
        let (first, rows) = (window.start, window.len());
        self.listed = window;
        let shown = &items[first..first + rows];
        let value_cols = shown
            .iter()
            .map(|item| text_width(&escape_row(item.display_value())))
            .max()
            .unwrap_or(0);
        let value_cols = listing.value_cols.max(value_cols).min(view.width / 2);
        listing.value_cols = value_cols;
        // The numbers line up on the widest, the last row's.
        let digits = if self.numbered {
            (items.len() - 1).to_string().len()
        } else {
            0
        };
        let gutter = u16::try_from(digits).map_or(0, |digits| digits + u16::from(digits > 0));

        let mut lines: Vec<String> = shown
            .iter()
            .enumerate()
            .map(|(offset, item)| {
                let selected = view.selected == Some(first + offset);
                let mut line = String::from(if selected { "> " } else { "  " });
                if self.numbered {
                    let number = format!("{:>digits$} ", first + offset);
                    line.push_str(&paint(style(self.style.description), &number));
                }
                let value_style = if selected {
                    style(self.style.selected)
                } else {
                    style(item.style.unwrap_or(self.style.text))
                };
                let (value, cols) =
                    highlighted(item, value_cols, value_style, style(self.style.matched));
                line.push_str(&value);
                line.extend(std::iter::repeat_n(' ', usize::from(value_cols - cols)));
                if let Some(description) = &item.description {
                    let room = view.width.saturating_sub(value_cols + 4 + gutter);
                    // Less than a few columns would be an ellipsis alone.
                    let description = cut(&escape_row(&one_line(description)), room);
                    if room >= MIN_DESCRIPTION && !description.is_empty() {
                        line.push_str("  ");
                        line.push_str(&paint(style(self.style.description), &description));
                    }
                }
                line
            })
            .collect();

        let after = items.len() - (first + rows);
        if after > 0 {
            if let Some(last) = lines.last_mut() {
                let more = format!(" +{after}");
                if text_width(last) + text_width(&more) <= view.width {
                    last.push_str(&paint(style(self.style.description), &more));
                }
            }
        }
        // The box does not shrink while the same answer is scrolled.
        let cols = columns(&lines);
        listing.cols = listing.cols.max(cols).min(view.width);
        if let Some(first) = lines.first_mut().filter(|_| cols < listing.cols) {
            let pad = listing.cols.saturating_sub(text_width(first));
            first.extend(std::iter::repeat_n(' ', usize::from(pad)));
        }
        lines
    }
}

impl Panel for DefaultPanel {
    fn render(&mut self, view: &View<'_>) -> Vec<String> {
        let items = &view.completions.items;
        self.listed = 0..0;
        self.placed = None;
        if view.rows == 0 || view.width == 0 {
            return Vec::new();
        }
        let preview = view.preview.filter(|preview| !preview.is_empty());
        if items.is_empty() {
            // No list: the preview of the token under the cursor, on its own.
            let Some(preview) = preview else {
                return Vec::new();
            };
            let (rows, window, label) = self.preview_rows(view, preview, view.rows);
            self.placed = Some(Placed {
                top: 0,
                left: 0,
                window,
                label,
            });
            return rows;
        }
        if view.rows == 1 {
            return vec![strip(items, view.selected, view.width, &self.style, view)];
        }

        let before = self.listing.clone();
        let mut lines = self.list(view, view.list_rows.clamp(1, view.rows));
        // The list comes first: a screen too narrow to give a preview a
        // readable row, or too short to give both a few rows, shows only it.
        let preview = preview.filter(|_| view.width >= MIN_PREVIEW_WIDTH);
        let Some(preview) = preview else {
            return lines;
        };
        // Beside the list, the preview runs as far as the list does, or as the screen has room
        // for without the line moving up, so that opening it does not shift the screen.
        let beside = u16::try_from(lines.len())
            .unwrap_or(u16::MAX)
            .max(view.still_rows)
            .min(view.rows);
        let (mut rows, mut window, mut label) = self.preview_rows(view, preview, beside);
        let (mut top, mut left) = (0, columns(&lines).saturating_add(GAP));
        // Without room beside the list, the preview goes under it, which
        // takes half of the rows.
        if !fits_beside(columns(&lines), &rows, view.width) {
            if view.rows < MIN_ROWS_UNDER {
                return lines;
            }
            self.listing = before;
            lines = self.list(view, (view.rows / 2).clamp(1, view.list_rows.max(1)));
            let room = view
                .rows
                .saturating_sub(u16::try_from(lines.len()).unwrap_or(u16::MAX));
            (rows, window, label) = self.preview_rows(view, preview, room);
            (top, left) = (u16::try_from(lines.len()).unwrap_or(u16::MAX), 0);
        }
        self.placed = Some(Placed {
            top,
            left,
            window,
            label,
        });
        pop_out(lines, &rows, 0, view.width, view.rows)
    }

    fn hint(&mut self, view: &View<'_>) -> Option<String> {
        let message = view.completions.message.as_deref()?.lines().next()?.trim();
        // Italic, as a host's hint line is, to tell it from the dim of the rows.
        let style = view
            .use_ansi_coloring
            .then(|| self.style.description.italic());
        let message = escape_row(message);
        (!message.is_empty()).then(|| paint(style, &format!("  {message}")))
    }

    fn item_at(&self, row: u16, _column: u16) -> Option<usize> {
        let at = self.listed.start.checked_add(usize::from(row))?;
        self.listed.contains(&at).then_some(at)
    }

    fn hit_at(&self, row: u16, column: u16) -> Option<Hit> {
        if let Some(placed) = &self.placed {
            if row >= placed.top && column >= placed.left {
                let at = usize::from(row - placed.top);
                if at < placed.window.len() {
                    return Some(Hit::Preview(placed.window.start + at));
                }
                if placed.label && at == placed.window.len() {
                    return Some(Hit::Fold);
                }
            }
        }
        self.item_at(row, column).map(Hit::Item)
    }

    /// The preview owns everything from its corner down and right, the blank cells beside the
    /// list and below it included; the list owns the rest.
    fn region_at(&self, row: u16, column: u16) -> Option<Region> {
        Some(match &self.placed {
            Some(placed) if row >= placed.top && column >= placed.left => Region::Preview,
            _ => Region::List,
        })
    }

    fn list_window(&self) -> Option<Range<usize>> {
        (!self.listed.is_empty()).then(|| self.listed.clone())
    }

    fn preview_window(&self) -> Option<Range<usize>> {
        self.placed.as_ref().map(|placed| placed.window.clone())
    }
}

/// The rows of a preview `len` rows long to draw in `room` rows, scrolled to
/// `offset`: from `offset`, held back so that the last rows fill the room
/// rather than leave it part empty.
pub fn scroll_window(len: usize, offset: usize, room: usize) -> std::ops::Range<usize> {
    let start = offset.min(len.saturating_sub(room));
    start..len.min(start.saturating_add(room))
}

/// The rows of a list of `len` items to draw in `rows` rows, kept from the last paint's `offset`
/// and moved only as far as `selected` needs: no nearer than `scrolloff` rows to the edge of the
/// window, unless the edge of the list is there, so that the rows around the selection are in
/// view as it moves. The offset is held to the last rows filling the room, and the margin to what
/// a window of this many rows can keep on both sides of one row.
pub fn scroll_list(
    len: usize,
    rows: usize,
    offset: usize,
    selected: Option<usize>,
    scrolloff: usize,
) -> Range<usize> {
    let count = rows.min(len);
    let last = len - count;
    let mut first = offset.min(last);
    if let Some(selected) = selected.map(|selected| selected.min(len.saturating_sub(1))) {
        let margin = scrolloff.min(count.saturating_sub(1) / 2);
        first = first.min(selected.saturating_sub(margin));
        first = first
            .max((selected + margin + 1).saturating_sub(count))
            .min(last);
    }
    first..first + count
}

/// Columns between a list and the preview popped out beside it.
const GAP: u16 = 1;

/// The narrowest screen a preview is drawn on, beside the list or under it.
const MIN_PREVIEW_WIDTH: u16 = 24;

/// The fewest rows a preview goes under the list in: a few of each.
const MIN_ROWS_UNDER: u16 = 4;

/// The fewest columns a description is cut to rather than dropped.
const MIN_DESCRIPTION: u16 = 4;

/// The columns of the widest of `rows`.
fn columns(rows: &[String]) -> u16 {
    rows.iter().map(|row| text_width(row)).max().unwrap_or(0)
}

/// Whether `preview` fits beside a list `list_cols` wide on a screen `width`
/// columns wide.
pub fn fits_beside(list_cols: u16, preview: &[String], width: u16) -> bool {
    let cols = columns(preview);
    cols > 0 && list_cols.saturating_add(GAP).saturating_add(cols) <= width
}

/// `list` with `preview` popped out beside it, top-aligned, when it
/// [fits beside](fits_beside) it on a screen `width` columns wide, and under
/// it otherwise, `left` columns in to line up with the list, as far as `rows`
/// allow.
pub fn pop_out(
    mut list: Vec<String>,
    preview: &[String],
    left: u16,
    width: u16,
    rows: u16,
) -> Vec<String> {
    let rows = usize::from(rows);
    let list_cols = columns(&list);
    if !fits_beside(list_cols, preview, width) {
        let room = rows.saturating_sub(list.len());
        let margin = " ".repeat(usize::from(left));
        let cols = width.saturating_sub(left);
        list.extend(
            preview
                .iter()
                .take(room)
                .map(|row| format!("{margin}{}", clip(row, cols))),
        );
        return list;
    }
    let height = list.len().max(preview.len()).min(rows);
    (0..height)
        .map(|row| {
            let mut line = list.get(row).cloned().unwrap_or_default();
            if let Some(popped) = preview.get(row) {
                let pad = list_cols
                    .saturating_add(GAP)
                    .saturating_sub(text_width(&line));
                line.extend(std::iter::repeat_n(' ', usize::from(pad)));
                line.push_str(popped);
            }
            line
        })
        .collect()
}

/// The values on one row, the selected one in its style, with a count of
/// those that did not fit.
fn strip(
    items: &[Suggestion],
    selected: Option<usize>,
    width: u16,
    styles: &PanelStyle,
    view: &View<'_>,
) -> String {
    let style = |style: Style| view.use_ansi_coloring.then_some(style);
    let mut line = String::new();
    let mut used = 0;
    // Start where the selection is visible, and at the first item if a host names one that is
    // not there.
    let first = selected
        .filter(|&selected| selected < items.len())
        .unwrap_or(0);
    let order = (first..items.len()).chain(0..first);
    for (shown, index) in order.enumerate() {
        let value = escape_row(items[index].display_value()).into_owned();
        let cols = text_width(&value) + 2;
        let more = format!(" +{}", items.len() - shown - 1);
        if used + cols + text_width(&more) > width && shown > 0 {
            let rest = format!(" +{}", items.len() - shown);
            if used + text_width(&rest) <= width {
                line.push_str(&paint(style(styles.description), &rest));
            }
            break;
        }
        let item_style = if selected == Some(index) {
            styles.selected
        } else {
            items[index].style.unwrap_or(styles.text)
        };
        line.push(' ');
        line.push_str(&paint(
            style(item_style),
            &cut(&value, width.saturating_sub(used + 2)),
        ));
        line.push(' ');
        used += cols;
    }
    line
}

/// `item`'s shown value cut to `cols`, in `style` with the matched characters
/// also in `matched`, and the columns it took.
fn highlighted(
    item: &Suggestion,
    cols: u16,
    style: Option<Style>,
    matched: Option<Style>,
) -> (String, u16) {
    let value = item.display_value();
    let escaped = escape_row(value);
    let shown = cut(&escaped, cols);
    let indices = item.match_indices.as_deref().unwrap_or_default();
    // The indices count the graphemes of the value as given, and escaping shows
    // a control character as two, so each shown grapheme is traced back to the
    // one of the value it came from. An ellipsis standing for a cut is no match.
    let from: Vec<usize> = value
        .graphemes(true)
        .enumerate()
        .flat_map(|(index, grapheme)| {
            std::iter::repeat_n(index, escape_row(grapheme).graphemes(true).count())
        })
        .collect();
    let ellipsis = (shown != escaped)
        .then(|| shown.graphemes(true).count().checked_sub(1))
        .flatten();
    // The matched style is the row's with the match's marks; a run of graphemes
    // in one of the two is painted once, not a grapheme at a time.
    let matched_style = match (style, matched) {
        (Some(style), Some(matched)) => Some(Style {
            is_underline: matched.is_underline,
            is_bold: matched.is_bold || style.is_bold,
            foreground: matched.foreground.or(style.foreground),
            ..style
        }),
        _ => None,
    };
    let mut out = String::new();
    let mut run = String::new();
    let mut run_matched = false;
    for (index, grapheme) in shown.graphemes(true).enumerate() {
        let here = matched_style.is_some()
            && ellipsis != Some(index)
            && from.get(index).is_some_and(|from| indices.contains(from));
        if !run.is_empty() && here != run_matched {
            let style = if run_matched { matched_style } else { style };
            out.push_str(&paint(style, &run));
            run.clear();
        }
        run_matched = here;
        run.push_str(grapheme);
    }
    if !run.is_empty() {
        let style = if run_matched { matched_style } else { style };
        out.push_str(&paint(style, &run));
    }
    (out, text_width(&shown))
}

/// `text` on one row: each line break, a `\r\n` included, as a space.
fn one_line(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains('\n') {
        std::borrow::Cow::Owned(text.replace("\r\n", " ").replace('\n', " "))
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// `text` in `style`, or bare without one.
fn paint(style: Option<Style>, text: &str) -> String {
    match style {
        Some(style) => style.paint(text).to_string(),
        None => text.to_owned(),
    }
}

/// `text` cut to `cols` columns, an ellipsis standing for what was cut.
fn cut(text: &str, cols: u16) -> String {
    if text_width(text) <= cols {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let width = text_width(grapheme);
        if used + width + 1 > cols {
            break;
        }
        out.push_str(grapheme);
        used += width;
    }
    if cols > 0 {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Span;
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;

    fn completions(values: &[&str]) -> Completions {
        values
            .iter()
            .map(|value| Suggestion {
                value: (*value).to_owned(),
                description: Some(format!("about {value}")),
                span: Span::new(0, 0),
                ..Suggestion::default()
            })
            .collect::<Vec<_>>()
            .into()
    }

    fn view<'a>(completions: &'a Completions, selected: Option<usize>, rows: u16) -> View<'a> {
        View {
            completions,
            selected,
            anchor: 0,
            width: 40,
            rows,
            list_rows: rows,
            still_rows: u16::MAX,
            preview: None,
            unfolded: false,
            list_offset: 0,
            list_scrolloff: 0,
            preview_offset: 0,
            pick: None,
            use_ansi_coloring: false,
        }
    }

    fn rows_of(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|text| (*text).to_owned()).collect()
    }

    /// The graphemes `match_indices` name are the value's own, escaped or not:
    /// a control character shown as two does not move the highlight off what
    /// matched, and the ellipsis of a cut is never highlighted.
    #[rstest::rstest]
    #[case::ascii("foobar", vec![2, 3], 20, "fo\x1b[4mob\x1b[0mar")]
    #[case::accented("numéro.txt", vec![4, 5], 20, "numé\x1b[4mro\x1b[0m.txt")]
    #[case::after_a_crlf("a\r\nb", vec![2], 20, "a^M^J\x1b[4mb\x1b[0m")]
    #[case::the_crlf_itself("a\r\nb", vec![1], 20, "a\x1b[4m^M^J\x1b[0mb")]
    #[case::cut_before_the_match("abcdefgh", vec![6, 7], 5, "abcd…")]
    fn matches_are_highlighted_on_the_values_own_graphemes(
        #[case] value: &str,
        #[case] indices: Vec<usize>,
        #[case] cols: u16,
        #[case] expected: &str,
    ) {
        let item = Suggestion {
            value: value.to_owned(),
            match_indices: Some(indices),
            ..Suggestion::default()
        };
        let (shown, _) = highlighted(
            &item,
            cols,
            Some(Style::new()),
            Some(Style::new().underline()),
        );
        assert_eq!(shown, expected);
    }

    /// With numbers on, each row of the list shows the number a row selector picks it by,
    /// lined up on the widest, and its description still fits.
    #[test]
    fn numbered_rows_show_the_number_a_selector_picks() {
        let values: Vec<String> = (0..12).map(|index| format!("v{index}")).collect();
        let values: Vec<&str> = values.iter().map(String::as_str).collect();
        let items = completions(&values);
        let mut panel = DefaultPanel::default().with_numbers(true);
        let rows = panel.render(&view(&items, Some(1), 12));
        assert!(rows[0].starts_with("   0 v0 "), "{rows:?}");
        assert!(rows[1].starts_with(">  1 v1 "), "{rows:?}");
        assert!(rows[0].trim_end().ends_with("about v0"), "{rows:?}");
        assert!(rows.iter().all(|row| text_width(row) <= 40), "{rows:?}");

        let plain = DefaultPanel::default().render(&view(&items, Some(1), 12));
        assert!(plain[0].starts_with("  v0 "), "{plain:?}");
    }

    /// A description is one row: its line breaks, a `\r\n` included, show as
    /// spaces, not as `^M^J` (nushell/nushell#19617).
    #[test]
    fn a_description_with_line_breaks_is_drawn_on_one_row() {
        let mut items = completions(&["ls"]);
        Arc::make_mut(&mut items.items)[0].description = Some("list\r\nthe files\nhere".into());
        let rows = DefaultPanel::default().render(&view(&items, None, 4));
        assert!(rows[0].ends_with("list the files here"), "{rows:?}");
    }

    #[test]
    fn the_default_panel_hints_the_message_of_an_empty_answer() {
        let mut panel = DefaultPanel::default();
        let empty = Completions::default();
        assert_eq!(panel.hint(&view(&empty, None, 4)), None);

        let said = Completions::default().with_message("no host answered\nor so");
        assert_eq!(
            panel.hint(&view(&said, None, 4)).as_deref(),
            Some("  no host answered")
        );
    }

    #[test]
    fn a_preview_pops_out_beside_the_list_when_it_fits() {
        let list = rows_of(&["  alpha", "  beta"]);
        let preview = rows_of(&["one", "two", "three"]);
        assert_eq!(
            pop_out(list, &preview, 0, 20, 8),
            vec!["  alpha one", "  beta  two", "        three"]
        );
    }

    #[test]
    fn a_preview_goes_under_the_list_when_it_does_not_fit_beside() {
        let list = rows_of(&["  alpha", "  beta"]);
        let preview = rows_of(&["one", "two", "three"]);
        assert_eq!(
            pop_out(list, &preview, 2, 10, 4),
            vec!["  alpha", "  beta", "  one", "  two"]
        );
    }

    #[test]
    fn the_default_panel_pops_its_preview_out_beside_a_list_that_leaves_room() {
        let items = completions(&["a", "b"]);
        let preview = Preview::from(rows_of(&["a preview"]));
        let mut panel = DefaultPanel::default();
        let rows = panel.render(&View {
            width: 40,
            preview: Some(&preview),
            ..view(&items, Some(0), 4)
        });
        assert_eq!(rows[0], "> a  about a a preview");
        assert_eq!(rows[1], "  b  about b");
    }

    #[test]
    fn a_folded_preview_shows_its_label_and_an_unfolded_one_its_rows() {
        let items = completions(&["a"]);
        let preview = Preview {
            rows: rows_of(&["one"]),
            more: rows_of(&["two"]),
            summary: "1 more".into(),
            ..Preview::default()
        };
        let mut panel = DefaultPanel::default();
        let at = |unfolded| View {
            width: 60,
            preview: Some(&preview),
            unfolded,
            ..view(&items, Some(0), 4)
        };
        let rows = panel.render(&at(false));
        assert_eq!(rows, vec!["> a  about a one", "             ▸ 1 more"]);
        let rows = panel.render(&at(true));
        assert_eq!(
            rows,
            vec!["> a  about a one", "             two", "             ▾"]
        );
    }

    #[test]
    fn the_selection_stays_on_screen() {
        let items = completions(&["a", "b", "c", "d", "e"]);
        let mut panel = DefaultPanel::default();
        let rows = panel.render(&view(&items, Some(4), 2));
        assert_eq!(rows, vec!["  d  about d", "> e  about e"]);
        assert_eq!(panel.item_at(1, 0), Some(4));
    }

    #[test]
    fn one_row_is_a_strip_with_a_count_of_the_rest() {
        let items = completions(&["alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta"]);
        let mut panel = DefaultPanel::default();
        let rows = panel.render(&View {
            width: 24,
            ..view(&items, None, 1)
        });
        assert_eq!(rows, vec![" alpha  beta  gamma  +4"]);
    }

    #[test]
    fn a_scrolled_window_is_held_back_to_fill_the_room() {
        assert_eq!(scroll_window(10, 0, 4), 0..4);
        assert_eq!(scroll_window(10, 3, 4), 3..7);
        assert_eq!(scroll_window(10, 9, 4), 6..10);
        assert_eq!(
            scroll_window(3, 2, 4),
            0..3,
            "a short preview does not scroll"
        );
    }

    #[test]
    fn a_preview_with_no_list_is_drawn_alone_framed_as_a_preview_is() {
        let none = Completions::default();
        let preview = Preview {
            rows: rows_of(&["one", "two", "three"]),
            more: rows_of(&["four"]),
            summary: "1 more".into(),
            ..Preview::default()
        };
        let mut panel = DefaultPanel::default();
        let at = |unfolded, preview_offset| View {
            width: 20,
            preview: Some(&preview),
            unfolded,
            preview_offset,
            ..view(&none, None, 4)
        };
        assert_eq!(
            panel.render(&at(false, 0)),
            vec!["one", "two", "three", "▸ 1 more"]
        );
        // The label keeps its row, so the rows give way to it.
        assert_eq!(panel.render(&at(true, 0)), vec!["one", "two", "three", "▾"]);
        assert_eq!(
            panel.render(&at(true, 1)),
            vec!["two", "three", "four", "▾"]
        );
        assert_eq!(panel.item_at(0, 0), None, "there is no list to hit");
    }

    #[test]
    fn a_preview_with_no_list_is_cut_to_the_width_and_empty_ones_draw_nothing() {
        let none = Completions::default();
        let wide = Preview::from(rows_of(&["a row much wider than the screen"]));
        let mut panel = DefaultPanel::default();
        let rows = panel.render(&View {
            width: 10,
            preview: Some(&wide),
            ..view(&none, None, 4)
        });
        assert_eq!(rows, vec!["a row much"]);
        assert!(text_width(&rows[0]) <= 10);

        let empty = Preview::default();
        let rows = panel.render(&View {
            preview: Some(&empty),
            ..view(&none, None, 4)
        });
        assert!(rows.is_empty());
        assert!(panel.render(&view(&none, None, 4)).is_empty());
    }

    #[test]
    fn a_narrow_screen_drops_the_preview_and_keeps_the_list() {
        let items = completions(&["a", "b"]);
        let preview = Preview::from(rows_of(&["a preview that is quite wide"]));
        let mut panel = DefaultPanel::default();
        let at = |width, rows| View {
            width,
            preview: Some(&preview),
            ..view(&items, Some(0), rows)
        };

        // Under the list, as wide as the screen allows.
        let rows = panel.render(&at(30, 4));
        assert_eq!(
            rows,
            vec![
                "> a  about a",
                "  b  about b",
                "a preview that is quite wide"
            ]
        );

        let rows = panel.render(&at(20, 4));
        assert_eq!(rows, vec!["> a  about a", "  b  about b"], "too narrow");
        let rows = panel.render(&at(30, 3));
        assert_eq!(rows.len(), 2, "too short to share: {rows:?}");
    }

    #[test]
    fn a_description_with_no_room_to_read_is_dropped_not_cut_to_an_ellipsis() {
        let items = completions(&["alpha"]);
        let mut panel = DefaultPanel::default();
        // 2 of marker, 5 of value and 2 of gap leave 4 of 13: a few letters.
        let rows = panel.render(&View {
            width: 13,
            ..view(&items, None, 3)
        });
        assert_eq!(rows, vec!["  alpha  abo…"]);
        let rows = panel.render(&View {
            width: 10,
            ..view(&items, None, 3)
        });
        assert_eq!(rows, vec!["  alpha"]);
    }

    /// Suggestions with a description each, the later ones with far longer values.
    fn uneven() -> Completions {
        let values = [
            "add",
            "b",
            "bench",
            "build",
            "c",
            "check",
            "a-very-long-subcommand-name",
        ];
        completions(&values)
    }

    #[test]
    fn the_list_is_as_wide_as_the_rows_it_shows_and_does_not_shrink_while_scrolled() {
        let items = uneven();
        let mut panel = DefaultPanel::default();
        let at = |selected| View {
            width: 60,
            ..view(&items, selected, 3)
        };

        let rows = panel.render(&at(None));
        assert_eq!(columns(&rows), text_width("  bench  about bench +4"));

        // The long value comes into the window: the box grows, and its descriptions line up.
        let rows = panel.render(&at(Some(6)));
        let long = "a-very-long-subcommand-name";
        assert!(
            rows[2].starts_with(&format!("> {long}  about a-very-long")),
            "{rows:?}"
        );
        let column = |row: &str| row.find("about").expect("a description");
        assert_eq!(column(&rows[0]), column(&rows[1]));
        let wide = columns(&rows);

        // Back to the top: the same answer keeps the room it took.
        let rows = panel.render(&at(Some(0)));
        assert_eq!(columns(&rows), wide);
        assert_eq!(column(&rows[0]), column(&rows[1]));

        // Another answer is sized to its own rows.
        let other = completions(&["a", "b", "c"]);
        let rows = panel.render(&View {
            width: 60,
            ..view(&other, None, 3)
        });
        assert_eq!(columns(&rows), text_width("  a  about a"));
    }

    /// Renders `items` in `rows` rows with `selected` the way the engine does: from the offset
    /// the last render left, which is then the start of the window it drew.
    fn scrolled(
        panel: &mut DefaultPanel,
        items: &Completions,
        offset: &mut usize,
        selected: usize,
        (rows, scrolloff): (u16, usize),
    ) -> Vec<String> {
        let drawn = panel.render(&View {
            list_offset: *offset,
            list_scrolloff: scrolloff,
            ..view(items, Some(selected), rows)
        });
        *offset = panel.list_window().map_or(0, |window| window.start);
        drawn
    }

    #[test]
    fn the_window_moves_only_when_the_selection_comes_near_its_edge() {
        let items = completions(&["a", "b", "c", "d", "e", "f"]);
        let mut panel = DefaultPanel::default();
        let mut offset = 0;
        let mut marked = |selected, scrolloff| {
            let rows = scrolled(&mut panel, &items, &mut offset, selected, (3, scrolloff));
            let first = rows[0].trim_start_matches([' ', '>']).chars().next();
            let marker = rows.iter().position(|row| row.starts_with('>'));
            (first, marker)
        };

        // With no margin the window stays until the selection leaves it.
        assert_eq!(marked(0, 0), (Some('a'), Some(0)));
        assert_eq!(marked(2, 0), (Some('a'), Some(2)));
        assert_eq!(marked(3, 0), (Some('b'), Some(2)), "scrolled by one");
        assert_eq!(marked(2, 0), (Some('b'), Some(1)), "back up inside: still");
        assert_eq!(marked(1, 0), (Some('b'), Some(0)));
        assert_eq!(marked(0, 0), (Some('a'), Some(0)), "off the top edge");
        assert_eq!(marked(5, 0), (Some('d'), Some(2)), "the end of the list");

        // With a margin it goes ahead of the selection, to the ends of the list.
        let mut offset = 0;
        let mut marked = |selected| {
            let rows = scrolled(&mut panel, &items, &mut offset, selected, (4, 1));
            rows.iter()
                .position(|row| row.starts_with('>'))
                .map(|at| selected - at)
        };
        assert_eq!(marked(0), Some(0));
        assert_eq!(marked(1), Some(0));
        assert_eq!(marked(2), Some(0), "one row of the list is left under it");
        assert_eq!(marked(3), Some(1), "so the window moved ahead");
        assert_eq!(marked(5), Some(2), "and stops at the end");
        assert_eq!(marked(3), Some(2), "and back up, stays until the margin");
        assert_eq!(marked(2), Some(1));
        assert_eq!(panel.list_window(), Some(1..5));
    }

    #[test]
    fn the_list_window_is_kept_clamped_and_hit_testing_follows_what_was_drawn() {
        let items = completions(&["a", "b", "c", "d", "e", "f"]);
        let mut panel = DefaultPanel::default();
        let at = |list_offset, selected| View {
            list_offset,
            list_scrolloff: 2,
            ..view(&items, selected, 3)
        };
        // An offset kept from a taller screen, or an answer that shrank, is held to the end.
        let rows = panel.render(&at(40, None));
        assert_eq!(panel.list_window(), Some(3..6));
        assert!(rows[0].contains('d'), "{rows:?}");
        assert_eq!(panel.item_at(0, 0), Some(3));
        assert_eq!(panel.item_at(2, 0), Some(5));
        assert_eq!(panel.item_at(3, 0), None, "no row past the list");
        assert_eq!(panel.hit_at(1, 7), Some(Hit::Item(4)));

        // A selection in the margin of the window moves it, and a click's does not.
        panel.render(&at(3, Some(4)));
        assert_eq!(panel.list_window(), Some(3..6));
        panel.render(&View {
            list_scrolloff: 0,
            ..at(1, Some(3))
        });
        assert_eq!(panel.list_window(), Some(1..4), "left under the pointer");
        panel.render(&at(1, Some(3)));
        assert_eq!(panel.list_window(), Some(2..5), "kept off the edge");
        assert_eq!(panel.item_at(1, 0), Some(3));

        panel.render(&View {
            rows: 0,
            ..at(0, None)
        });
        assert_eq!(panel.list_window(), None);
    }

    #[test]
    fn a_window_keeps_its_margin_inside_the_list_and_never_loses_the_selection() {
        assert_eq!(scroll_list(10, 5, 0, Some(0), 2), 0..5);
        assert_eq!(scroll_list(10, 5, 0, Some(2), 2), 0..5);
        assert_eq!(scroll_list(10, 5, 0, Some(3), 2), 1..6);
        assert_eq!(scroll_list(10, 5, 1, Some(3), 2), 1..6, "inside: still");
        assert_eq!(scroll_list(10, 5, 5, Some(6), 2), 4..9);
        assert_eq!(scroll_list(10, 5, 5, Some(9), 2), 5..10);
        assert_eq!(
            scroll_list(10, 5, 9, None, 2),
            5..10,
            "held back to fill the room"
        );
        assert_eq!(
            scroll_list(3, 5, 2, Some(1), 2),
            0..3,
            "a short list does not scroll"
        );
        // A window too small for a margin on both sides keeps what it can.
        assert_eq!(scroll_list(10, 2, 0, Some(5), 2), 4..6);
        assert_eq!(scroll_list(0, 4, 3, Some(2), 2), 0..0);
        assert_eq!(scroll_list(5, 0, 3, Some(2), 2), 3..3);
    }

    #[test]
    fn the_wheel_belongs_to_the_part_of_the_panel_it_is_over() {
        let items = completions(&["a", "b"]);
        let preview = Preview::from(rows_of(&["one", "two", "three", "four", "five"]));
        let mut panel = DefaultPanel::default();

        // Beside the list: the preview owns its columns on every row, the blank cells under it
        // included, and the list the rest, the rows under it too.
        panel.render(&View {
            width: 40,
            preview: Some(&preview),
            ..view(&items, Some(0), 6)
        });
        let list_cols = u16::try_from("> a  about a".len()).expect("fits");
        assert_eq!(panel.region_at(0, 0), Some(Region::List));
        assert_eq!(panel.region_at(5, 0), Some(Region::List), "under the list");
        assert_eq!(
            panel.region_at(0, list_cols),
            Some(Region::List),
            "the gap between them"
        );
        assert_eq!(panel.region_at(0, list_cols + 1), Some(Region::Preview));
        assert_eq!(panel.region_at(5, list_cols + 1), Some(Region::Preview));
        assert_eq!(panel.region_at(20, 39), Some(Region::Preview));

        // Under it: from the preview's first row down.
        panel.render(&View {
            width: 30,
            preview: Some(&Preview::from(rows_of(&["a preview that is quite wide"]))),
            ..view(&items, Some(0), 5)
        });
        assert_eq!(panel.region_at(1, 29), Some(Region::List));
        assert_eq!(panel.region_at(2, 0), Some(Region::Preview));

        // Alone, it is all of the panel; with no preview, all list.
        let none = Completions::default();
        panel.render(&View {
            width: 20,
            preview: Some(&preview),
            ..view(&none, None, 4)
        });
        assert_eq!(panel.region_at(0, 0), Some(Region::Preview));
        panel.render(&view(&items, Some(0), 4));
        assert_eq!(panel.region_at(3, 3), Some(Region::List));
    }

    #[test]
    fn the_region_of_a_panel_that_does_not_say_comes_from_what_it_hits() {
        struct Hits;
        impl Panel for Hits {
            fn render(&mut self, _: &View<'_>) -> Vec<String> {
                Vec::new()
            }
            fn hit_at(&self, row: u16, _: u16) -> Option<Hit> {
                match row {
                    0 => Some(Hit::Item(0)),
                    1 => Some(Hit::Preview(0)),
                    2 => Some(Hit::Fold),
                    3 => Some(Hit::Frame),
                    _ => None,
                }
            }
        }
        let regions: Vec<_> = (0..5).map(|row| Hits.region_at(row, 0)).collect();
        assert_eq!(
            regions,
            [
                Some(Region::List),
                Some(Region::Preview),
                Some(Region::Preview),
                None,
                None
            ]
        );
    }

    #[test]
    fn the_pick_is_drawn_in_the_selected_style_and_clicks_on_the_preview_are_told_apart() {
        let items = completions(&["a"]);
        let preview = Preview {
            rows: rows_of(&["usage", "an example"]),
            more: rows_of(&["another", "end"]),
            summary: "2 more".into(),
            picks: vec![Pick {
                rows: 1..2,
                suggestion: Suggestion::default(),
            }],
        };
        let mut panel = DefaultPanel::default();
        let at = |pick| View {
            width: 60,
            preview: Some(&preview),
            pick,
            use_ansi_coloring: true,
            ..view(&items, Some(0), 5)
        };

        let plain = panel.render(&at(None));
        assert!(
            !plain.iter().any(|row| row.contains("\x1b[7man")),
            "{plain:?}"
        );
        let rows = panel.render(&at(preview.picks.first()));
        let styled: Vec<_> = rows
            .iter()
            .filter(|row| row.contains("\x1b[7man example"))
            .collect();
        assert_eq!(styled.len(), 1, "{rows:?}");

        // Beside the list, from its column on; the label under the rows.
        let column = text_width(&rows[0]) - text_width("usage");
        assert_eq!(panel.hit_at(0, column), Some(Hit::Preview(0)));
        assert_eq!(panel.hit_at(1, column), Some(Hit::Preview(1)));
        assert_eq!(panel.hit_at(2, column), Some(Hit::Fold));
        assert_eq!(panel.hit_at(0, 0), Some(Hit::Item(0)));
        assert_eq!(panel.hit_at(1, 0), None, "under the list column");
        assert_eq!(panel.preview_window(), Some(0..2));
    }

    #[test]
    fn a_preview_under_the_list_has_the_room_that_is_left_and_its_label_and_end_are_drawn() {
        let items = completions(&["a", "b"]);
        let rows: Vec<String> = (0..10)
            .map(|row| format!("a long preview row {row}"))
            .collect();
        let preview = Preview {
            more: rows_of(&["folded"]),
            summary: "1 more".into(),
            ..Preview::from(rows)
        };
        let mut panel = DefaultPanel::default();
        let drawn = panel.render(&View {
            width: 30,
            preview: Some(&preview),
            preview_offset: 100,
            ..view(&items, Some(0), 6)
        });

        // Two list rows, then 3 rows of preview and its label, held back to end the rows.
        assert_eq!(drawn.len(), 6, "{drawn:?}");
        assert_eq!(drawn[5], "▸ 1 more");
        assert_eq!(drawn[4], "a long preview row 9");
        assert_eq!(panel.preview_window(), Some(7..10));
        assert_eq!(panel.hit_at(2, 0), Some(Hit::Preview(7)));
        assert_eq!(panel.hit_at(5, 0), Some(Hit::Fold));
    }

    proptest! {
        #[test]
        fn rows_fit_the_view(
            values in prop::collection::vec("[a-z😀 ]{0,30}", 1..12),
            width in 1u16..60,
            rows in 0u16..8,
            selected in prop::option::of(0usize..12),
        ) {
            let values: Vec<&str> = values.iter().map(String::as_str).collect();
            let items = completions(&values);
            let selected = selected.filter(|&s| s < values.len());
            let mut panel = DefaultPanel::default();
            let preview = Preview {
                rows: ["preview"; 3].map(String::from).to_vec(),
                more: ["more"; 3].map(String::from).to_vec(),
                summary: "3 more".into(),
                ..Preview::default()
            };
            let preview = (width % 2 == 0).then_some(&preview);
            let drawn = panel.render(&View { width, preview, unfolded: rows % 2 == 0, ..view(&items, selected, rows) });
            prop_assert!(drawn.len() <= usize::from(rows));
            for row in &drawn {
                prop_assert!(text_width(row) <= width.max(3), "{row:?} wider than {width}");
            }
        }
    }
}

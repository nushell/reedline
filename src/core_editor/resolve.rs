use crate::{
    core_editor::{
        editor::BRACKET_PAIRS,
        graphemes::{next_grapheme_boundary, prev_grapheme_boundary},
        line, recohere,
        word::{self, categorize_char, CharClass},
        CaretGeometry, Cursor,
    },
    enums::{Direction, MotionTarget, WordEdge},
    FindStop, WordKind,
};

/// A resolved motion, as two byte positions:
/// - `head` — where the cursor lands (used by `Move`/`Extend`).
/// - `op_end` — the far edge an operator consumes (used by `Cut`/`Copy`/`Erase`).
///
/// They differ only for forward *inclusive* motions: a forward word-end (`e`)
/// or find (`f`/`t`) lands the cursor *on* a grapheme, but an operator eats it
/// — so `op_end` is one grapheme past `head`. For exclusive motions and
/// backward inclusive motions (`ge`/`gE`, whose inclusivity extends `origin`
/// rather than `op_end`), `op_end == head`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedMotion {
    pub(crate) head: usize,
    pub(crate) op_end: usize,
}

/// Resolve `target` with a count: where the motion ends after `count` steps.
///
/// Counting here lets an operator run once over the whole way. Running the
/// operator `count` times goes wrong, since the text and the cursor change
/// under the later runs.
///
/// Some targets do not count by stepping. The `n`th `f`/`t` hit has to be on
/// the line, or the motion stays put, and only the last one stops short of the
/// character. A count on `gg` and `G` is the number of the line to go to. The end of the line (`$`) goes `count - 1` lines down first, so
/// a linewise `3dd` spans three lines.
fn resolve_motion_times(
    buf: &str,
    origin: usize,
    target: MotionTarget,
    count: usize,
    geometry: CaretGeometry,
) -> ResolvedMotion {
    let resolve = |from: usize| resolve_motion(buf, from, target, geometry);
    let on_line = |at: usize| line::start_of_line(buf, at) == line::start_of_line(buf, origin);
    let lines_down = |from: usize| {
        (1..count)
            .try_fold(from, |from, _| {
                line::start_of_next_line(buf, from).ok_or(from)
            })
            .unwrap_or_else(|last| last)
    };
    match target {
        MotionTarget::Find { ch, direction, .. } => {
            let nth = (1..count)
                .try_fold(origin, |from, _| {
                    find_char(buf, from, ch, direction, FindStop::On)
                })
                .filter(|&from| {
                    find_char(buf, from, ch, direction, FindStop::On)
                        .is_some_and(|hit| count == 1 || on_line(hit))
                });
            nth.map_or(
                ResolvedMotion {
                    head: origin,
                    op_end: origin,
                },
                resolve,
            )
        }
        MotionTarget::BufferEdge(_) if count > 1 => {
            let head = lines_down(0);
            ResolvedMotion { head, op_end: head }
        }
        MotionTarget::LineEdge(Direction::Forward) => resolve(lines_down(origin)),
        _ => {
            let mut reached = resolve(origin);
            for _ in 1..count {
                // Like `l` and `h` in vim, a counted step stays on its line.
                let at_line_edge = match target {
                    MotionTarget::Grapheme(direction) => {
                        let edge = match direction {
                            Direction::Forward => line::end_of_line(buf, reached.head),
                            Direction::Backward => line::start_of_line(buf, reached.head),
                        };
                        reached.head == edge || !on_line(reached.head)
                    }
                    _ => false,
                };
                let next = resolve(reached.head);
                if at_line_edge || next.head == reached.head {
                    break;
                }
                reached = next;
            }
            reached
        }
    }
}

/// Whether `target` is a backward *inclusive* motion (`ge`/`gE`).
///
/// For forward inclusive motions (`e`/`E`/`f`/`t`), inclusivity extends the
/// far edge (`op_end` one grapheme past `head`). For backward inclusive motions,
/// `head` is already the left-inclusive edge of `[start, end)`, so inclusivity
/// extends the *origin* edge instead — covering the grapheme under the starting
/// cursor whenever the motion moved.
fn is_backward_inclusive(target: MotionTarget) -> bool {
    matches!(
        target,
        MotionTarget::Word {
            edge: WordEdge::End,
            direction: Direction::Backward,
            ..
        }
    )
}

/// The span an operator (`Cut`/`Copy`/`Erase`) acts over: a [`Cursor`] from
/// `origin` (or one grapheme past `origin` for backward inclusive motions
/// `ge`/`gE` when moved from a character cell) to the `op_end` the motion has
/// after `count` steps. `start()..end()` is the byte range to consume —
/// inclusivity and direction are already baked into the span, so the operator
/// never has to reconsider them.
///
/// Run through [`recohere`] before returning, so that range is always safe to
/// slice with. An operator consumes it *before* the commit boundary would
/// normalize anything, and a [`Position`](MotionTarget::Position) can name a
/// byte inside a grapheme; expanding outward consumes that grapheme whole
/// rather than truncating it.
pub(crate) fn operator_span(
    buf: &str,
    origin: usize,
    target: MotionTarget,
    count: usize,
    geometry: CaretGeometry,
) -> Cursor {
    let resolved = resolve_motion_times(buf, origin, target, count, geometry);
    // A backward inclusive motion (`ge`/`gE`) includes the grapheme at `origin`
    // whenever it moved, except on a line terminator (empty line) or at buffer
    // end where there is no character cell under the cursor.
    let anchor = if resolved.head < origin
        && is_backward_inclusive(target)
        && buf
            .get(origin..)
            .is_some_and(|rest| !rest.is_empty() && !rest.starts_with(['\n', '\r']))
    {
        next_grapheme_boundary(buf, origin)
    } else {
        origin
    };
    recohere(buf, Cursor::new(anchor, resolved.op_end))
}

/// Resolve a public [`MotionTarget`] against `buf`, relative to `origin`.
///
/// Total over every variant — a target that cannot land anywhere (a `Find` that
/// misses, a `Line` past the first/last line) stays at `origin` (a no-op) rather
/// than panicking, so a target constructed from config or another mode can never
/// crash the editor. Context-aware (takes `buf`), so line/buffer edges resolve
/// correctly where a context-free conversion couldn't.
///
/// `geometry` is the caret geometry of the active mode ([`CaretGeometry::Block`]
/// for vi normal, [`CaretGeometry::Bar`] for emacs / vi insert). It selects the
/// forward word-end landing (see [`word::locate_word`]) and, for inclusive
/// motions, whether the operator eats the grapheme the caret lands on: a block
/// caret sits *on* the last grapheme so the operator reaches one past it, while a
/// bar caret already rests on the trailing boundary, so `op_end` is the head itself.
pub(crate) fn resolve_motion(
    buf: &str,
    origin: usize,
    target: MotionTarget,
    geometry: CaretGeometry,
) -> ResolvedMotion {
    let block = geometry.is_inclusive();
    let span = |head: usize, inclusive: bool| ResolvedMotion {
        head,
        op_end: if inclusive {
            next_grapheme_boundary(buf, head)
        } else {
            head
        },
    };
    match target {
        MotionTarget::Grapheme(Direction::Forward) => {
            span(next_grapheme_boundary(buf, origin), false)
        }
        MotionTarget::Grapheme(Direction::Backward) => {
            span(prev_grapheme_boundary(buf, origin), false)
        }
        MotionTarget::Word {
            kind,
            edge,
            direction,
        } => {
            let forward = direction == Direction::Forward;
            // `locate_word` gives the bar boundary. A block caret's forward
            // word-end (vi `e`) instead rests *on* the last grapheme — the same
            // boundary probed one cell ahead and rendered one cell back, so a
            // caret already on a word-end advances. This is where the caret
            // geometry axis lives; the word resolver stays purely structural.
            let on_grapheme = block && forward && edge == WordEdge::End;
            let head = if on_grapheme {
                let probe = next_grapheme_boundary(buf, origin);
                prev_grapheme_boundary(buf, word::locate_word(buf, probe, kind, edge, direction))
            } else {
                word::locate_word(buf, origin, kind, edge, direction)
            };
            // A forward word-end is operator-inclusive only in block mode: the
            // head sits on the last grapheme, so the operator reaches one past
            // it. In bar mode the head is already the trailing boundary.
            span(head, on_grapheme)
        }
        MotionTarget::Position(n) => span(n.min(buf.len()), false),
        MotionTarget::BufferEdge(Direction::Backward) => span(0, false),
        MotionTarget::BufferEdge(Direction::Forward) => span(buf.len(), false),
        // Exclusive, because covering the landing grapheme depends on which side
        // of the *anchor* it falls, which only `Cursor::put_cursor` can see (the
        // `Extend` dispatch in `Editor` routes this target there). Staying put
        // on a blank line is `resolve_motion` being total, not a special case.
        MotionTarget::LineStartNonBlank => {
            span(line::first_non_blank(buf, origin).unwrap_or(origin), false)
        }
        // Exclusive for the same reason as `LineStartNonBlank`.
        MotionTarget::MatchingBracket => {
            span(matching_bracket(buf, origin).unwrap_or(origin), false)
        }
        MotionTarget::LineEdge(Direction::Backward) => {
            span(line::start_of_line(buf, origin), false)
        }
        // CRLF-aware via `end_of_line`: `$` stops before the `\r` of a `\r\n`
        // terminator, matching `LineBuffer::find_current_line_end`.
        MotionTarget::LineEdge(Direction::Forward) => span(line::end_of_line(buf, origin), false),
        // The adjacent line (`j`/`k`). Lands on the *start* of the line below /
        // above; on the first/last line it stays put (so `dj`/`dk` there only
        // affect the current line). Operators snap the span to whole lines.
        MotionTarget::Line(Direction::Forward) => {
            let head = line::start_of_next_line(buf, origin).unwrap_or(origin);
            span(head, false)
        }
        MotionTarget::Line(Direction::Backward) => {
            let line_start = line::start_of_line(buf, origin);
            let head = if line_start == 0 {
                origin
            } else {
                line::start_of_line(buf, line_start - 1)
            };
            span(head, false)
        }
        // Character search (vi `f`/`t`/`F`/`T`). A miss stays at `origin` (a
        // no-op) rather than panicking. Forward find is inclusive (`df` eats the
        // target char); backward is exclusive.
        MotionTarget::Find {
            ch,
            direction,
            stop,
        } => {
            let hit = find_char(buf, origin, ch, direction, stop);
            let inclusive = hit.is_some() && direction == Direction::Forward;
            span(hit.unwrap_or(origin), inclusive)
        }
    }
}

pub(crate) fn resolve_selection(
    buf: &str,
    origin: usize,
    target: MotionTarget,
    geometry: CaretGeometry,
) -> Cursor {
    let m = resolve_motion(buf, origin, target, geometry);
    if m.head == origin {
        return Cursor::point(origin);
    }

    if m.head < origin {
        let anchor = if word_boundary_at_origin(buf, origin, target, Direction::Backward) {
            origin
        } else {
            next_grapheme_boundary(buf, origin)
        };
        return Cursor::new(anchor, m.head);
    }

    let next = next_grapheme_boundary(buf, origin);
    let on_boundary = word_boundary_at_origin(buf, origin, target, Direction::Forward);
    let (anchor, movement) = match target {
        MotionTarget::Word {
            edge: WordEdge::Start,
            ..
        } if on_boundary => (next, resolve_motion(buf, next, target, geometry)),
        MotionTarget::Word {
            edge: WordEdge::End,
            ..
        } if on_boundary => (next, m),
        _ => (origin, m),
    };

    Cursor::new(anchor, movement.op_end.max(anchor))
}

/// Helix's `reached_target` evaluated at the cursor itself.
/// Checks if `origin` already landed at a word boundary and thus
/// must hop over it to select the next word target.
/// Only meaningful for word targets; not valid for the emacs
/// `WordKind::Unicode`
fn word_boundary_at_origin(
    buf: &str,
    origin: usize,
    target: MotionTarget,
    direction: Direction,
) -> bool {
    let MotionTarget::Word { kind, edge, .. } = target else {
        return false;
    };

    // `a` is the grapheme under the cursor, `b` its neighbor in travel direction.
    let Some(a) = buf[origin..].chars().next() else {
        return false;
    };
    let b = match direction {
        Direction::Forward => buf[next_grapheme_boundary(buf, origin)..].chars().next(),
        Direction::Backward => buf[prev_grapheme_boundary(buf, origin)..].chars().next(),
    };

    let Some(b) = b else {
        return false;
    };

    let is_boundary = match kind {
        WordKind::Word => word::is_word_boundary(a, b),
        WordKind::LongWord => word::is_long_word_boundary(a, b),
        // The hop mirrors helix's `reached_target`, which is defined
        // for the char-class kinds; `Unicode` takes the default
        // anchor rule and is never produced by the helix machine.
        WordKind::Unicode => return false,
    };

    // Mirrors Helix's `reached_target`: a *start* must land on the word grapheme;
    // an *end* must leave one.
    let class_ok = match (edge, direction) {
        (WordEdge::Start, Direction::Forward) => {
            matches!(categorize_char(b), CharClass::Word | CharClass::Punctuation)
        }
        (WordEdge::End, Direction::Forward) | (WordEdge::Start, Direction::Backward) => {
            matches!(categorize_char(a), CharClass::Word | CharClass::Punctuation)
        }
        (WordEdge::End, Direction::Backward) => {
            matches!(categorize_char(b), CharClass::Word | CharClass::Punctuation)
        }
    };
    is_boundary && class_ok
}

/// Byte offset of the bracket that pairs with the one at `origin`, counting
/// nesting, or `None` off a bracket or for one without its partner. Brackets
/// only: a quote does not say which way its partner lies.
fn matching_bracket(buf: &str, origin: usize) -> Option<usize> {
    let ch = buf.get(origin..)?.chars().next()?;
    let (pairs_with, forward) = BRACKET_PAIRS.iter().find_map(|&(open, close)| {
        if ch == open {
            Some((close, true))
        } else if ch == close {
            Some((open, false))
        } else {
            None
        }
    })?;
    let mut depth = 0usize;
    let mut step = |(at, c): (usize, char)| {
        if c == ch {
            depth += 1;
        } else if c == pairs_with {
            depth -= 1;
            if depth == 0 {
                return Some(at);
            }
        }
        None
    };
    if forward {
        buf[origin..]
            .char_indices()
            .find_map(|(i, c)| step((origin + i, c)))
    } else {
        buf[..origin + ch.len_utf8()]
            .char_indices()
            .rev()
            .find_map(step)
    }
}

/// Byte offset for a `f`/`t`/`F`/`T` search, or `None` if `ch` isn't found in
/// the search direction. `FindStop::Before` (`t`/`T`) backs off one grapheme.
fn find_char(
    buf: &str,
    origin: usize,
    ch: char,
    direction: Direction,
    stop: FindStop,
) -> Option<usize> {
    let hit = match direction {
        Direction::Forward => {
            let start = next_grapheme_boundary(buf, origin);
            buf[start..].find(ch).map(|rel| start + rel)
        }
        Direction::Backward => buf[..origin].rfind(ch),
    }?;

    Some(match (direction, stop) {
        (_, FindStop::On) => hit,
        (Direction::Forward, FindStop::Before) => prev_grapheme_boundary(buf, hit),
        (Direction::Backward, FindStop::Before) => next_grapheme_boundary(buf, hit),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WordKind;
    use rstest::rstest;

    fn word(edge: WordEdge, direction: Direction) -> MotionTarget {
        MotionTarget::Word {
            kind: WordKind::Word,
            edge,
            direction,
        }
    }

    #[test]
    fn resolve_motion_marks_forward_word_end_inclusive() {
        // Only a forward word *end* is inclusive; starts and backward motions are not.
        // forward word-end is inclusive: lands on the last 'o' (2), op_end one past (3)
        let m = resolve_motion(
            "foo bar",
            0,
            word(WordEdge::End, Direction::Forward),
            CaretGeometry::Block,
        );
        assert_eq!(m, ResolvedMotion { head: 2, op_end: 3 });
        // Forward starts leave op_end == head; backward word-end (`ge`) also
        // keeps op_end == head because `head` is already the left-inclusive
        // edge of `[start, end)` (its inclusivity is applied on `origin` by
        // `operator_span`).
        let m = resolve_motion(
            "foo bar",
            0,
            word(WordEdge::Start, Direction::Forward),
            CaretGeometry::Block,
        );
        assert_eq!(m.op_end, m.head);
        let m = resolve_motion(
            "foo bar",
            7,
            word(WordEdge::End, Direction::Backward),
            CaretGeometry::Block,
        );
        assert_eq!(m.op_end, m.head);
    }

    #[test]
    fn resolve_motion_line_start_non_blank_lands_on_the_indent_end() {
        // Same landing from either side, under either geometry: a destination
        // carries no inclusivity of its own.
        for origin in [0, 4, 6] {
            for geometry in [CaretGeometry::Block, CaretGeometry::Bar] {
                let m =
                    resolve_motion("    foo", origin, MotionTarget::LineStartNonBlank, geometry);
                assert_eq!(
                    m,
                    ResolvedMotion { head: 4, op_end: 4 },
                    "origin {origin}, {geometry:?}"
                );
            }
        }
    }

    #[rstest]
    #[case::open_to_close("f(a(b)c)", 1, 7)]
    #[case::close_to_open("f(a(b)c)", 7, 1)]
    #[case::inner_pair("f(a(b)c)", 3, 5)]
    #[case::mixed_kinds("{[a]}", 0, 4)]
    #[case::across_lines("(a\nb)", 0, 4)]
    #[case::after_a_wide_char("é(a)", 2, 4)]
    #[case::off_a_bracket("f(a)", 0, 0)]
    #[case::without_its_partner("f(a", 1, 1)]
    #[case::a_quote_stays("\"a\"", 0, 0)]
    fn resolve_motion_matching_bracket(
        #[case] buf: &str,
        #[case] origin: usize,
        #[case] head: usize,
    ) {
        for geometry in [CaretGeometry::Block, CaretGeometry::Bar] {
            let m = resolve_motion(buf, origin, MotionTarget::MatchingBracket, geometry);
            assert_eq!(m, ResolvedMotion { head, op_end: head }, "{geometry:?}");
        }
    }

    #[test]
    fn resolve_motion_stays_put_for_line_start_non_blank_with_nowhere_to_go() {
        // Resting at `origin` keeps `resolve_motion` total, so the blank-line
        // no-op needs no guard upstream.
        for (buf, origin) in [("   \nfoo", 1), ("foo\n\nbar", 4), ("   \r\nfoo", 2)] {
            let m = resolve_motion(
                buf,
                origin,
                MotionTarget::LineStartNonBlank,
                CaretGeometry::Block,
            );
            assert_eq!(
                m,
                ResolvedMotion {
                    head: origin,
                    op_end: origin
                },
                "buf {buf:?} at {origin}"
            );
        }
    }

    #[test]
    fn resolve_motion_handles_line_and_buffer_edges() {
        let buf = "ab\ncd\nef";
        // line edges resolve against the *current* line (context-aware)
        assert_eq!(
            resolve_motion(
                buf,
                4,
                MotionTarget::LineEdge(Direction::Backward),
                CaretGeometry::Block
            )
            .head,
            3
        );
        assert_eq!(
            resolve_motion(
                buf,
                4,
                MotionTarget::LineEdge(Direction::Forward),
                CaretGeometry::Block
            )
            .head,
            5
        );
        assert_eq!(
            resolve_motion(
                buf,
                4,
                MotionTarget::BufferEdge(Direction::Backward),
                CaretGeometry::Block
            )
            .head,
            0
        );
        assert_eq!(
            resolve_motion(
                buf,
                4,
                MotionTarget::BufferEdge(Direction::Forward),
                CaretGeometry::Block
            )
            .head,
            8
        );
    }

    use crate::enums::FindStop;

    /// Build a `Find` target — the `f`/`t`/`F`/`T` family.
    fn find(ch: char, direction: Direction, stop: FindStop) -> MotionTarget {
        MotionTarget::Find {
            ch,
            direction,
            stop,
        }
    }

    #[test]
    fn resolve_motion_find_forward_on_lands_on_char() {
        // `foo bar`:  f0 o1 o2 _3 b4 a5 r6
        // `f b` — land *on* the next `b` after origin.
        // Forward find is an inclusive motion (vim `f`/`t`).
        assert_eq!(
            resolve_motion(
                "foo bar",
                0,
                find('b', Direction::Forward, FindStop::On),
                CaretGeometry::Block
            ),
            ResolvedMotion { head: 4, op_end: 5 } // inclusive: op_end one past 'b'
        );
    }

    #[test]
    fn resolve_motion_find_forward_before_stops_short() {
        // `t b` — stop one grapheme *short* of the next `b` (byte 3).
        assert_eq!(
            resolve_motion(
                "foo bar",
                0,
                find('b', Direction::Forward, FindStop::Before),
                CaretGeometry::Block
            ),
            ResolvedMotion { head: 3, op_end: 4 } // inclusive: op_end one past byte 3
        );
    }

    #[test]
    fn resolve_motion_find_backward_on_lands_on_char() {
        // `F f` from `r` (origin 6) — land *on* the previous `f` (byte 0).
        // Backward find is an exclusive motion (vim `F`/`T`).
        assert_eq!(
            resolve_motion(
                "foo bar",
                6,
                find('f', Direction::Backward, FindStop::On),
                CaretGeometry::Block
            ),
            ResolvedMotion { head: 0, op_end: 0 } // backward is exclusive
        );
    }

    #[test]
    fn resolve_motion_find_backward_before_stops_short() {
        // `T f` from origin 6 — stop one grapheme short, i.e. just *after*
        // the `f` (byte 1).
        assert_eq!(
            resolve_motion(
                "foo bar",
                6,
                find('f', Direction::Backward, FindStop::Before),
                CaretGeometry::Block
            ),
            ResolvedMotion { head: 1, op_end: 1 } // backward is exclusive
        );
    }

    #[test]
    fn resolve_motion_find_searches_strictly_past_origin() {
        // The char *at* origin doesn't count — search starts past it, like
        // `locate_word`. Origin 4 is `b`; forward-find `b` skips it and,
        // finding no other, stays put.
        assert_eq!(
            resolve_motion(
                "foo bar",
                4,
                find('b', Direction::Forward, FindStop::On),
                CaretGeometry::Block
            )
            .head,
            4
        );
    }

    #[test]
    fn resolve_motion_find_before_replay_from_landing_spot_is_stuck() {
        // `t` lands one grapheme short of the target; replaying the same Find
        // (`;`) from that landing spot searches from the next grapheme — the
        // target char itself — re-finds the *same* occurrence, and lands back
        // where it began. Vim (default cpoptions) skips to the next occurrence
        // instead; reedline keeps the historical stuck behavior, pinned here so
        // any future change to it is deliberate.
        let t = find('x', Direction::Forward, FindStop::Before);
        // "axbxc": x@1, x@3. From 0 (adjacent to x@1): stays at 0.
        assert_eq!(resolve_motion("axbxc", 0, t, CaretGeometry::Block).head, 0);
        // From 2 (adjacent to x@3): stays at 2.
        assert_eq!(resolve_motion("axbxc", 2, t, CaretGeometry::Block).head, 2);
    }

    #[test]
    fn resolve_motion_find_absent_char_stays_put() {
        // Totality: an unfindable char is a no-op, never a panic.
        assert_eq!(
            resolve_motion(
                "foo bar",
                3,
                find('z', Direction::Forward, FindStop::On),
                CaretGeometry::Block
            ),
            ResolvedMotion { head: 3, op_end: 3 } // miss: no-op at origin
        );
    }

    #[test]
    fn resolve_motion_find_before_respects_grapheme_boundaries() {
        // `a→b`:  a0  →1..4 (3-byte arrow)  b4.  `t b` must land at the
        // *start* of `→` (byte 1), not byte 3 — proof the impl steps a
        // grapheme, not a single byte.
        assert_eq!(
            resolve_motion(
                "a→b",
                0,
                find('b', Direction::Forward, FindStop::Before),
                CaretGeometry::Block
            )
            .head,
            1
        );
        // backward `T a` from `b` (origin 4): one grapheme *after* `a` is
        // also the start of `→` (byte 1).
        assert_eq!(
            resolve_motion(
                "a→b",
                4,
                find('a', Direction::Backward, FindStop::Before),
                CaretGeometry::Block
            )
            .head,
            1
        );
    }

    #[test]
    fn resolve_motion_find_backward_finds_adjacent_char() {
        // `fab`:  f0 a1 b2.  `F a` from `b` (origin 2) must land on the `a`
        // *immediately* left of the cursor (byte 1) — the backward search
        // looks at the char right before origin, it does not skip a grapheme.
        assert_eq!(
            resolve_motion(
                "fab",
                2,
                find('a', Direction::Backward, FindStop::On),
                CaretGeometry::Block
            )
            .head,
            1
        );
    }

    #[test]
    fn resolve_motion_find_backward_searches_strictly_before_origin() {
        // Mirror of the forward case: the char *at* origin is excluded. Origin
        // 0 is `b`; backward-find `b` has nothing before it and stays put.
        assert_eq!(
            resolve_motion(
                "bab",
                0,
                find('b', Direction::Backward, FindStop::On),
                CaretGeometry::Block
            )
            .head,
            0
        );
    }

    // --- line / buffer edges (`0`/`$`/`gg`/`G`) ---
    //
    // The whole reason `LineEdge` and `BufferEdge` are distinct targets is
    // multiline: `$` must stop at the next `\n`, not run to the buffer end.
    // `"ab\ncd"` has bytes a0 b1 \n2 c3 d4, len 5.

    #[test]
    fn resolve_motion_line_edge_forward_stops_at_newline() {
        // `$` from inside the first line lands *at* the `\n`, not the buffer end.
        assert_eq!(
            resolve_motion(
                "ab\ncd",
                0,
                MotionTarget::LineEdge(Direction::Forward),
                CaretGeometry::Block
            ),
            ResolvedMotion { head: 2, op_end: 2 } // line edge is exclusive
        );
    }

    #[test]
    fn resolve_motion_line_edge_forward_stops_before_crlf() {
        // On a CRLF-terminated line `$` lands before the `\r`, matching
        // `LineBuffer::find_current_line_end` — both delegate to `end_of_line`.
        assert_eq!(
            resolve_motion(
                "ab\r\ncd",
                0,
                MotionTarget::LineEdge(Direction::Forward),
                CaretGeometry::Block
            )
            .head,
            2
        );
    }

    #[test]
    fn resolve_motion_line_edge_backward_stops_at_line_start() {
        // `0` from the second line lands at that line's start (byte 3), not 0.
        assert_eq!(
            resolve_motion(
                "ab\ncd",
                4,
                MotionTarget::LineEdge(Direction::Backward),
                CaretGeometry::Block
            )
            .head,
            3
        );
    }

    #[test]
    fn resolve_motion_buffer_edge_spans_whole_buffer() {
        // `G` / `gg` ignore line breaks — start is 0, end is the buffer length.
        assert_eq!(
            resolve_motion(
                "ab\ncd",
                0,
                MotionTarget::BufferEdge(Direction::Forward),
                CaretGeometry::Block
            )
            .head,
            5
        );
        assert_eq!(
            resolve_motion(
                "ab\ncd",
                4,
                MotionTarget::BufferEdge(Direction::Backward),
                CaretGeometry::Block
            )
            .head,
            0
        );
    }

    #[test]
    fn resolve_motion_line_targets_the_adjacent_line() {
        let buf = "ab\ncd\nef"; // ab@0-1 \n@2 cd@3-4 \n@5 ef@6-7
                                // from "cd" (origin 4): down → start of "ef", up → start of "ab"
        assert_eq!(
            resolve_motion(
                buf,
                4,
                MotionTarget::Line(Direction::Forward),
                CaretGeometry::Block
            )
            .head,
            6
        );
        assert_eq!(
            resolve_motion(
                buf,
                4,
                MotionTarget::Line(Direction::Backward),
                CaretGeometry::Block
            )
            .head,
            0
        );
        // no adjacent line → stay put (last line down, first line up)
        assert_eq!(
            resolve_motion(
                buf,
                7,
                MotionTarget::Line(Direction::Forward),
                CaretGeometry::Block
            )
            .head,
            7
        );
        assert_eq!(
            resolve_motion(
                buf,
                1,
                MotionTarget::Line(Direction::Backward),
                CaretGeometry::Block
            )
            .head,
            1
        );
    }

    // The vi-`e` on-grapheme word-end (block geometry) — formerly tested directly
    // against `locate_word` with `inclusive=true`, now a `resolve_motion` concern.
    #[rstest]
    #[case("abc def ghi", 0, 2)]
    #[case("abc-def ghi", 0, 2)]
    #[case("abc.def ghi", 0, 6)]
    #[case("abc", 1, 2)]
    #[case("abc", 2, 2)]
    #[case("abc def", 2, 6)]
    fn locate_unicode_word_right_end(
        #[case] input: &str,
        #[case] position: usize,
        #[case] expected: usize,
    ) {
        let head = resolve_motion(
            input,
            position,
            MotionTarget::Word {
                kind: WordKind::Unicode,
                edge: WordEdge::End,
                direction: Direction::Forward,
            },
            CaretGeometry::Block,
        )
        .head;
        assert_eq!(head, expected);
    }

    #[rstest]
    #[case("abc def ghi", 0, 2)]
    #[case("abc-def ghi", 0, 6)]
    #[case("abc-def ghi", 5, 6)]
    #[case("abc-def ghi", 6, 10)]
    #[case("abc.def ghi", 0, 6)]
    #[case("abc", 1, 2)]
    #[case("abc", 2, 2)]
    #[case("abc def", 2, 6)]
    #[case("abc-def", 6, 6)]
    fn locate_long_word_right_end(
        #[case] input: &str,
        #[case] position: usize,
        #[case] expected: usize,
    ) {
        let head = resolve_motion(
            input,
            position,
            MotionTarget::Word {
                kind: WordKind::LongWord,
                edge: WordEdge::End,
                direction: Direction::Forward,
            },
            CaretGeometry::Block,
        )
        .head;
        assert_eq!(head, expected);
    }

    #[rstest]
    #[case("", 0, 0)] // Basecase
    #[case("word", 0, 3)] // Cursor on top of the last grapheme of the word
    #[case("word and another one", 0, 3)]
    #[case("word and another one", 3, 7)] // repeat calling will move
    #[case("word and another one", 4, 7)] // Starting from whitespace works
    #[case("word\nline two", 0, 3)] // Multiline...
    #[case("word\nline two", 3, 8)] // ... continues to next word end
    #[case("weirdö characters", 0, 5)] // Multibyte unicode at the word end (latin UTF-8 should be two bytes long)
    #[case("weirdö characters", 5, 17)] // continue with unicode (latin UTF-8 should be two bytes long)
    #[case("weirdö", 0, 5)] // Multibyte unicode at the buffer end is fine as well
    #[case("weirdö", 5, 5)] // Multibyte unicode at the buffer end is fine as well
    #[case("word😇 with emoji", 0, 3)] // (Emojis are a separate word)
    #[case("word😇 with emoji", 3, 4)] // Moves to end of "emoji word" as it is one grapheme, on top of the first byte
    #[case("😇", 0, 0)] // More UTF-8 shenanigans
    fn locate_unicode_word_right_end_multibyte(
        #[case] input: &str,
        #[case] in_location: usize,
        #[case] expected: usize,
    ) {
        // vi-`e` word-end under a block caret, on the word's last grapheme,
        // resolved through `resolve_motion` across multibyte, multiline and
        // emoji boundaries.
        let head = resolve_motion(
            input,
            in_location,
            MotionTarget::Word {
                kind: WordKind::Unicode,
                edge: WordEdge::End,
                direction: Direction::Forward,
            },
            CaretGeometry::Block,
        )
        .head;
        assert_eq!(head, expected);
    }

    // --- selection-first resolution (Helix motions) ---
    //
    // `resolve_selection` returns a gap-indexed Cursor, exactly Helix's Range
    // convention: `start()..end()` is the covered byte span, the caret rests
    // on the grapheme before a forward head. Expectations are checked against
    // Helix's `movement::word_move` semantics.

    fn selection(buf: &str, origin: usize, target: MotionTarget) -> Cursor {
        resolve_selection(buf, origin, target, CaretGeometry::Block)
    }

    #[test]
    fn resolve_selection_word_start_selects_through_the_gap() {
        // `w` from 'f' in "foo bar": Range(0, 4) covers "foo " — the caret on
        // the space *before* the next word, not on 'b'.
        let sel = selection("foo bar", 0, word(WordEdge::Start, Direction::Forward));
        assert_eq!((sel.anchor(), sel.head()), (0, 4));
        assert_eq!(sel.caret("foo bar"), 3);
    }

    #[test]
    fn resolve_selection_word_start_hops_when_cursor_touches_the_boundary() {
        // "foo bar baz", caret on the space at 3 — exactly where the previous
        // `w` parked it. Helix re-anchors past the boundary and selects the
        // *next* span "bar " (4..8); a naive span-from-origin would collapse
        // onto the space and stick there forever.
        let sel = selection("foo bar baz", 3, word(WordEdge::Start, Direction::Forward));
        assert_eq!((sel.anchor(), sel.head()), (4, 8));
    }

    #[test]
    fn resolve_selection_word_start_from_space_before_last_word() {
        // "a b", caret on the space: the hop lands on 'b' and the span is just
        // that final word.
        let sel = selection("a b", 1, word(WordEdge::Start, Direction::Forward));
        assert_eq!((sel.anchor(), sel.head()), (2, 3));
    }

    #[test]
    fn resolve_selection_word_end_includes_cursor_unless_on_word_end() {
        // `e` from 'f': Range(0, 3) covers "foo", caret on the last 'o'.
        let sel = selection("foo bar", 0, word(WordEdge::End, Direction::Forward));
        assert_eq!((sel.anchor(), sel.head()), (0, 3));
        // `e` from the last 'o' (a word end): Helix re-anchors past the cursor
        // grapheme — Range(3, 7) covers " bar", the 'o' is *not* included.
        let sel = selection("foo bar", 2, word(WordEdge::End, Direction::Forward));
        assert_eq!((sel.anchor(), sel.head()), (3, 7));
    }

    #[test]
    fn resolve_selection_word_back_excludes_cursor_on_word_start() {
        // `b` from 'b' (a word start): Range(4, 0) covers "foo " — the 'b'
        // itself is excluded, caret on 'f'.
        let sel = selection("foo bar", 4, word(WordEdge::Start, Direction::Backward));
        assert_eq!((sel.anchor(), sel.head()), (4, 0));
        assert_eq!(sel.caret("foo bar"), 0);
    }

    #[test]
    fn resolve_selection_word_back_includes_cursor_mid_word() {
        // `b` from 'a' (mid-word): Range(6, 4) covers "ba" — the cursor
        // grapheme stays covered (anchor one past it).
        let sel = selection("foo bar", 5, word(WordEdge::Start, Direction::Backward));
        assert_eq!((sel.anchor(), sel.head()), (6, 4));
    }

    #[test]
    fn resolve_selection_find_spans_origin_to_hit() {
        // `f b`: Range(0, 5) covers "foo b", caret on the found char.
        let sel = selection("foo bar", 0, find('b', Direction::Forward, FindStop::On));
        assert_eq!((sel.anchor(), sel.head()), (0, 5));
        assert_eq!(sel.caret("foo bar"), 4);
        // `t b` stops one short.
        let sel = selection(
            "foo bar",
            0,
            find('b', Direction::Forward, FindStop::Before),
        );
        assert_eq!((sel.anchor(), sel.head()), (0, 4));
        // backward `F f` from 'r': the cursor grapheme stays covered
        // (anchor 7), head on the hit.
        let sel = selection("foo bar", 6, find('f', Direction::Backward, FindStop::On));
        assert_eq!((sel.anchor(), sel.head()), (7, 0));
    }

    #[test]
    fn resolve_selection_at_buffer_end_covers_the_tail() {
        // `w` on the last grapheme runs to the buffer end and still covers it
        // (Helix's early-out keeps the block); a missed find is a no-op point.
        let sel = selection("foo", 2, word(WordEdge::Start, Direction::Forward));
        assert_eq!((sel.anchor(), sel.head()), (2, 3));
        let sel = selection("foo bar", 3, find('z', Direction::Forward, FindStop::On));
        assert!(sel.is_empty());
    }

    // --- backward word-end (`ge` / `gE`) operator inclusivity ----------------

    #[rstest]
    #[case::word_end("foo bar", 6, WordKind::Word, 2..7)]
    #[case::mid_word("foo bar", 5, WordKind::Word, 2..6)]
    #[case::word_start("foo bar", 4, WordKind::Word, 2..5)]
    #[case::on_space("foo bar", 3, WordKind::Word, 2..4)]
    #[case::first_word_end("foo bar", 2, WordKind::Word, 0..3)]
    #[case::first_word_second_char("foo bar", 1, WordKind::Word, 0..2)]
    #[case::at_zero_is_empty("foo bar", 0, WordKind::Word, 0..0)]
    #[case::empty_buffer("", 0, WordKind::Word, 0..0)]
    #[case::dots_small_word("a.b.c", 4, WordKind::Word, 3..5)]
    #[case::dots_big_word("a.b.c", 4, WordKind::LongWord, 0..5)]
    #[case::multiline_word_start("foo\nbar", 4, WordKind::Word, 2..5)]
    #[case::empty_lf_line_does_not_eat_own_newline("foo\n\nbar", 4, WordKind::Word, 2..4)]
    #[case::empty_crlf_line_does_not_eat_own_newline("foo\r\n\r\nbar", 5, WordKind::Word, 2..5)]
    #[case::multibyte_landing("café bar", 6, WordKind::Word, 3..7)]
    #[case::multibyte_origin("foo café", 7, WordKind::Word, 2..9)]
    #[case::combining_origin("foo e\u{0301}", 4, WordKind::Word, 2..7)]
    fn operator_span_backward_word_end_is_inclusive_under_both_geometries(
        #[case] buf: &str,
        #[case] origin: usize,
        #[case] kind: WordKind,
        #[case] expected: std::ops::Range<usize>,
    ) {
        let target = MotionTarget::Word {
            kind,
            edge: WordEdge::End,
            direction: Direction::Backward,
        };
        // Both `Block` (`dge`/`yge`) and `Bar` (`cge`, which runs after the
        // mode machine switches to Vi Insert) must cover the origin grapheme.
        for geometry in [CaretGeometry::Block, CaretGeometry::Bar] {
            let span = operator_span(buf, origin, target, 1, geometry);
            assert_eq!(
                span.to_range(),
                expected,
                "buf={buf:?} origin={origin} {geometry:?}"
            );
        }
    }

    #[rstest]
    #[case::count_2_end("foo bar baz", 10, 2, WordKind::Word, 2..11)]
    #[case::count_2_word_start("foo bar baz", 8, 2, WordKind::Word, 2..9)]
    #[case::count_2_mid_word("foo bar baz", 9, 2, WordKind::Word, 2..10)]
    #[case::count_3_to_start("foo bar baz", 10, 3, WordKind::Word, 0..11)]
    #[case::at_zero_is_empty("foo bar baz", 0, 2, WordKind::Word, 0..0)]
    #[case::dots_count_2("a.b.c", 4, 2, WordKind::Word, 2..5)]
    #[case::oversized_count_clamps_to_start("foo bar", 5, u16::MAX as usize, WordKind::Word, 0..6)]
    fn operator_span_resolves_counted_backward_word_end(
        #[case] buf: &str,
        #[case] origin: usize,
        #[case] count: usize,
        #[case] kind: WordKind,
        #[case] expected: std::ops::Range<usize>,
    ) {
        let target = MotionTarget::Word {
            kind,
            edge: WordEdge::End,
            direction: Direction::Backward,
        };
        let span = operator_span(buf, origin, target, count, CaretGeometry::Block);
        assert_eq!(span.to_range(), expected);
    }
}

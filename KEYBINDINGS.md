# Default keybindings

Reedline ships three edit modes: Emacs, Vi and Helix. Each is built from a
shared pool of bindings plus its own additions. Applications embedding reedline
can add, replace or remove any of them through `Keybindings`; what follows are
the defaults.

## How to read this

Modifiers are written `Ctrl`, `Alt` and `Shift`. In Vi mode a terminal that
does not send `Alt` can press `Esc` first and then the key; Emacs and Helix
read the two as separate keys.

Some keys are a fallback chain: reedline tries each step and takes the first
that applies. The tables write those with "otherwise".

Vi and Helix add a modal layer, but the tables come first: a plain character
is looked up as a binding and only reaches the modal grammar when it is
unbound. A half-typed vi or helix sequence is the exception and claims the
next character before any table, so a binding on a letter cannot take the
argument of `f`. A key the sequence has no use for still reaches the table,
and a binding found there fires and abandons the sequence: any non-character
key, and any `Ctrl` or `Alt` chord.

A count waits for no argument, so it goes to a binding typed after it: `3`
and then `Left` moves three to the left. Bindings that edit, move, or step
through the history or a menu are repeated. Any other binding runs once.

### Key sequences

A binding can also be a sequence of keys, such as `Ctrl-x` and then `Ctrl-e`, or
`j` and then `k` in an insert mode. None is bound by default; add one with
`Keybindings::add_sequence`. A count goes to a sequence as it goes to a key.

- A key that starts a sequence waits for the next one. In an insert mode a
  waiting character already shows, underlined unless
  `Reedline::with_pending_key_style` says otherwise.
- When another key follows, the longest binding typed so far runs and the keys
  after it are read again. With only `j` `k` bound, `j` and then `a` types `ja`.
- The same happens after 500 ms without a key, which
  `Reedline::with_key_sequence_timeout` changes. A sequence that starts with a
  key that does nothing on its own, like an unbound `Ctrl-x`, has no limit.
- A key can both be bound itself and start a sequence. It then runs once the
  sequence is ruled out.
- A half-typed vi or helix command keeps its next key, so `f` and then `j` still
  finds a `j`. Between commands the sequence comes first: with `d` `x` bound,
  `dw` still cuts a word, since `d` is read again once `w` follows.

## Common bindings

Four sets are shared between modes:

| Set | Emacs | Vi insert | Vi normal / visual | Helix insert | Helix normal / select |
| --- | --- | --- | --- | --- | --- |
| [Control](#control) | yes | yes | yes | yes | yes |
| [Navigation](#navigation) | yes | yes | yes, rebound in visual | yes | yes, rebound in select |
| [Editing](#editing) | yes | yes | no | yes | no |
| [Selection](#selection) | yes | yes | yes | yes | yes |

A mode without the editing set rebinds `Backspace` and `Delete` itself. Modes
may also override single keys within a set; those are marked in the mode's own
tables.

### Control

| Key | Action |
| --- | --- |
| `Esc` | Dismiss an open menu and clear the selection, in modal modes also switch mode |
| `Ctrl-c` | Abort the current input |
| `Ctrl-d` | Delete the grapheme under the cursor, or signal end-of-file when the buffer is empty |
| `Ctrl-l` | Clear the screen, keeping the current input |
| `Ctrl-r` | Search the history |
| `Ctrl-o` | Open the buffer in the configured external editor |

### Navigation

| Key | Action |
| --- | --- |
| `Up`, `Ctrl-p` | Move up in an open menu, otherwise move one line up, walking history backwards from the first line |
| `Down`, `Ctrl-n` | Move down in an open menu, otherwise move one line down, walking history forwards from the last line |
| `PageUp` | Move one page up in an open menu, otherwise jump to the oldest history entry |
| `PageDown` | Move one page down in an open menu, otherwise leave the history for the line being typed |
| `Left` | Move left in an open menu, otherwise move one grapheme left |
| `Right` | Accept a history hint, otherwise move right in an open menu, otherwise move one grapheme right |
| `Ctrl-Left` | Move one word left |
| `Ctrl-Right` | Accept one word of a history hint, otherwise move one word right |
| `Home`, `Ctrl-a` | Move to the start of the line |
| `End`, `Ctrl-e` | Accept a history hint, otherwise move to the end of the line |
| `Ctrl-Home` | Move to the start of the buffer |
| `Ctrl-End` | Move to the end of the buffer |
| `Alt-<` | Move to the start of the buffer |
| `Alt->` | Move to the end of the buffer |

`Shift-Alt-,` and `Shift-Alt-.` are alternative spellings of `Alt-<` and
`Alt->` for terminals speaking the Kitty keyboard protocol.

`PageUp` honors the prefix the history walk searches for: with `git` typed, it
jumps to the oldest entry starting with `git`. A menu page stops at the first
or last entry.

### Editing

| Key | Action |
| --- | --- |
| `Backspace`, `Ctrl-h` | Delete the grapheme to the left |
| `Delete` | Delete the grapheme under the cursor |
| `Ctrl-Backspace`, `Ctrl-w` | Delete the word to the left |
| `Ctrl-Delete` | Delete the word to the right |
| `Shift-Enter`, `Alt-Enter` | Insert a newline without submitting |
| `Ctrl-j` | Submit the input, or insert a newline if it is incomplete |

None of these fill the cut buffer. Emacs rebinds `Ctrl-w` to a cut, so there it
does.

With the `system_clipboard` feature enabled, this set also carries:

| Key | Action |
| --- | --- |
| `Ctrl-Shift-x` | Cut the selection to the system clipboard |
| `Ctrl-Shift-c` | Copy the selection to the system clipboard |
| `Ctrl-Shift-v` | Paste from the system clipboard at the cursor, with `\r\n` and a lone `\r` turned into `\n`. An empty or unreadable clipboard pastes nothing and leaves a selection as it is |

### Selection

| Key | Action |
| --- | --- |
| `Shift-Left`, `Shift-Right` | Extend the selection by one grapheme |
| `Shift-Up`, `Shift-Down` | Extend the selection by one line |
| `Ctrl-Shift-Left`, `Ctrl-Shift-Right` | Extend the selection by one word |
| `Shift-Home`, `Shift-End` | Extend the selection to the line start or end |
| `Ctrl-Shift-Home`, `Ctrl-Shift-End` | Extend the selection to the buffer start or end |
| `Ctrl-Shift-a` | Select the whole buffer |

## Emacs mode

Reedline's default when no edit mode is configured. All four
[common sets](#common-bindings), plus:

`Alt` and a digit start a count for the next key: `Alt-3` and then `Ctrl-w` cuts
three words, `Alt-1` `0` `x` types ten `x`. Digits go on with the count without
`Alt`. It shows as `(arg: 3)` in place of the prompt indicator until then.
Binding `Alt` and a digit takes that digit out of it.

### Movement

| Key | Action |
| --- | --- |
| `Ctrl-b` | Move left in an open menu, otherwise move one grapheme left |
| `Ctrl-f` | Accept a history hint, otherwise move right in an open menu, otherwise move one grapheme right |
| `Alt-Left`, `Alt-b` | Move one word left |
| `Alt-Right`, `Alt-f` | Accept one word of a history hint, otherwise move one word right |

### Editing

| Key | Action |
| --- | --- |
| `Enter` | Submit the input, or insert a newline if it is incomplete |
| `Alt-Backspace`, `Alt-m`, `Ctrl-Alt-h` | Delete the word to the left |
| `Alt-Delete` | Delete the word to the right |
| `Ctrl-w` | Cut the word to the left, overriding the common binding |
| `Alt-d` | Cut the word to the right |
| `Ctrl-k` | Cut to the end of the line, or join the next line when already at the end |
| `Ctrl-u` | Cut from the start of the line to the cursor |
| `Ctrl-y` | Paste the cut buffer before the cursor. An empty cut buffer pastes nothing and leaves a selection as it is |
| `Ctrl-t` | Swap the two graphemes around the cursor |
| `Ctrl-z` | Undo |
| `Ctrl-g` | Close an open menu, giving back the line it changed; otherwise redo |
| `Alt-u` | Uppercase the whole word under the cursor |
| `Alt-l` | Lowercase the whole word under the cursor |
| `Alt-c` | Capitalize the whole word under the cursor |

`Alt-u`, `Alt-l` and `Alt-c` act on the whole word even with the cursor in the
middle of it or right after it. Emacs and readline change case from the cursor
forward instead, so on `hELLO` with the cursor on `E` they give `hEllo` where
reedline gives `Hello`.

## Vi mode

An operator waits for a motion, and the motion picks the range it acts on:
`d` then `w` cuts a word.

Vi starts in insert mode. `Esc` switches to normal, `i` and its siblings return
to insert, and `v` enters visual from normal. `Esc` leaves visual for normal;
in normal it cancels a half-typed command. `v` only enters visual when nothing
is half-typed, so `rv` and `fv` take it as their character argument.

An unbound `Alt-<char>` is read as `Esc` followed by `<char>` in every vi mode,
the meta convention of readline and zsh: `Alt-k` from insert recalls the
previous line. Binding the `Alt` chord itself is the per-key opt-out, which is
why `Alt-<` and `Alt->` keep their common-set meaning.

A count prefixes a motion or a command. Counts on an operator and its motion
multiply: `2d3w` cuts six words. A counted cut fills the cut buffer as one
piece, so `P` after `3x` puts all three characters back.

### Insert mode

All four [common sets](#common-bindings), plus:

| Key | Action |
| --- | --- |
| `Enter` | Submit the input, or insert a newline if it is incomplete |
| `Esc` | Close an open menu and stay in insert; otherwise switch to normal mode, stepping the cursor back onto the last typed grapheme |

The cut and case commands are not bound here: `Ctrl-k`, `Ctrl-u`, `Ctrl-y`,
`Ctrl-t`, `Alt-d`, `Alt-u`, `Alt-l` and `Alt-c` belong to Emacs mode. Being
unbound, the `Alt` ones fall to the meta convention below, so `Alt-u` undoes
and `Alt-d` leaves insert and starts a `d` operator. `Ctrl-w` deletes a word
left without cutting it.

### Normal and visual mode

Normal and visual each have a keybinding table of their own,
`default_vi_normal_keybindings()` and `default_vi_visual_keybindings()`, so a
binding added to one does not reach the other.

The control, navigation and selection sets, but not editing. In its place:

| Key | Action |
| --- | --- |
| `Backspace` | Move one grapheme left in normal mode, extend one left in visual mode |
| `Delete` | Delete the grapheme under the cursor in normal mode; in visual mode cut the selection and return to normal, like `d` |

Visual mode rebinds the navigation set so each key extends the way its modal
twin does: the arrows follow `h`/`j`/`k`/`l`, `Ctrl-Left`/`Ctrl-Right` follow
`b`/`w`, `Home`/`End` and `Ctrl-a`/`Ctrl-e` follow `0`/`$`, and
`Ctrl-Home`/`Ctrl-End` with `Alt-<`/`Alt->` follow `gg`/`G`. `Up`, `Down`,
`Ctrl-p` and `Ctrl-n` extend by line and never reach history, which would
replace the buffer the selection is anchored in. The history-hint step of
`Right`, `End`, `Ctrl-e` and `Ctrl-Right` is dropped too, since accepting a
hint inserts text.

#### Motions

In visual mode a motion extends the selection instead of moving the cursor.

| Key | Action |
| --- | --- |
| `h`, `l` | Move one grapheme left or right |
| `j`, `k` | Move one line down or up, walking history at the buffer edge |
| `w`, `W` | Move to the start of the next word or WORD |
| `e`, `E` | Move to the end of the next word or WORD |
| `b`, `B` | Move to the start of the previous word or WORD |
| `ge`, `gE` | Move to the end of the previous word or WORD |
| `0` | Move to the start of the line |
| `^` | Move to the first non-blank of the line |
| `$` | Move to the end of the line |
| `gg`, `G` | Move to the start or end of the buffer |
| `f<char>`, `F<char>` | Move onto the next or previous occurrence of `<char>` |
| `t<char>`, `T<char>` | Move just before the next or previous occurrence of `<char>` |
| `;`, `,` | Repeat the last `f`/`t`/`F`/`T` search, forwards or reversed |

A WORD is whitespace-delimited, a word is not.

In normal mode `h`, `j`, `k` and `l` carry the same fallback chain as the
arrow keys: an open menu takes the key first, and `l` accepts a history hint
before it moves. In visual mode all four only extend, by grapheme or by line,
as the arrow keys do there.

#### Normal mode commands

| Key | Action |
| --- | --- |
| `i`, `a` | Insert before or after the cursor |
| `I`, `A` | Insert at the start or at the end of the line |
| `o`, `O` | Open a line below or above and insert |
| `v` | Enter visual mode |
| `x`, `X` | Cut the grapheme under or before the cursor |
| `s` | Cut the grapheme under the cursor and insert |
| `r<char>` | Replace the grapheme under the cursor with `<char>` |
| `C` | Change to the end of the line, without filling the cut buffer |
| `S` | Change the whole line |
| `D` | Cut to the end of the line |
| `p`, `P` | Paste the cut buffer after or before the cursor |
| `u` | Undo |
| `~` | Switch the case of the grapheme under the cursor |
| `.` | Repeat the last change. A count takes the place of the one it had |
| `?` | Search the history and switch to insert mode |
| `Enter` | Submit the input, or insert a newline and switch to insert if it is incomplete |

#### Operators

`d`, `c` and `y` take any motion and cut, change or copy the range it covers.
Doubling applies the operator to the whole line: `dd`, `cc`, `yy`.

An operator can take a text object instead, `i` for inside and `a` for around:

| Object | Selects |
| --- | --- |
| `w`, `W` | A word or WORD |
| `b` | The enclosing brackets |
| `q` | The enclosing quotes |

A delimiter works directly too: `(`, `)`, `[`, `]`, `{`, `}`, `<`, `>`, `"`,
`'`, `` ` `` and `$`. Either half of a pair does the same, so `di(` equals
`di)`. All three operators take the inside form, only `d` and `y` take the
around form.

#### Visual mode commands

The normal-mode commands apply here too, except `u` and `o`/`O`, which mean
something else in visual. This table lists the keys that differ.

| Key | Action |
| --- | --- |
| `d`, `x` | Cut the selection and return to normal mode |
| `D`, `X` | Cut the selected lines and return to normal mode |
| `c`, `s` | Change the selection and switch to insert mode |
| `y` | Copy the selection and return to normal mode |
| `p`, `P` | Replace the selection with the cut buffer, after or before, staying in visual mode. An empty cut buffer leaves the selection as it is |
| `u`, `U` | Lowercase or uppercase the selection, then return to normal mode |
| `~` | Switch the case of the selection, then return to normal mode |
| `o`, `O` | Move the cursor to the other end of the selection |
| `r<char>` | Replace every selected grapheme with `<char>`, then return to normal mode |
| `Esc` | Drop the selection and return to normal mode |

#### System clipboard

With the `system_clipboard` feature, a `"+` or `"*` prefix runs the command
after it against the system clipboard, in normal and visual mode: `"+yy` copies
the line to it, `"+p` pastes from it, `"+dw` cuts a word into it. Without the
feature `"` is rejected.

The rules are vim's. A cut or copy into the clipboard fills the cut buffer too,
so a plain `p` afterwards pastes the same text, while `"+p` leaves the cut
buffer alone. That holds in visual mode too, where vim would store the text
the paste replaces: reedline's visual `p` drops it, with or without a
register. A line yanked with `"+yy` pastes back as a line until something
else changes the clipboard, and so does text from another program that ends in
a line ending. A count goes on either side of the prefix, and
`2"+3x` multiplies the two. A counted cut reaches the clipboard as one piece:
`"+3x` leaves three characters there. `.` repeats into the same register.

A paste from the clipboard turns `\r\n` and a lone `\r` into `\n`, as a
bracketed paste does. An empty or unreadable clipboard pastes nothing, and in
visual mode leaves the selection as it is.

`"+` and `"*` both name the clipboard. Vim separates them on X11 only, where
`"*` is the primary selection, which reedline does not reach. No other register
exists, so any other name after `"` drops the command it prefixes: `"add` and
`"_dd` do nothing, where running the `dd` as a plain cut would overwrite the
cut buffer.

## Helix mode

A motion carries a selection with it, and a verb acts on what is selected.
There is no operator-pending state: `w` selects a word, `d` then deletes it.

Helix starts in insert mode. `Esc` switches to normal, `i` and its siblings
return to insert, and `v` toggles select mode. In select mode a motion extends
the selection instead of replacing it.

A count prefixes any modal key but `g`. Upstream reads `3gg` as "go to line
3", which reedline has no target for yet, so a counted `g` is rejected and
drops both the count and the `g`: `3gh` and `3gl` act as a bare `h` and `l`,
and the second `g` of `3gg` starts an ordinary goto. A bound key takes
the count too, see [above](#how-to-read-this).

Descriptions follow
[upstream's keymap](https://docs.helix-editor.com/keymap.html).

### Insert mode

All four [common sets](#common-bindings), plus:

| Key | Action |
| --- | --- |
| `Enter` | Submit the input, or insert a newline if it is incomplete |
| `Esc` | Close an open menu and stay in insert; otherwise switch to normal mode |

### Normal and select mode

The control, navigation and selection sets, but not editing. In its place:

| Key | Action |
| --- | --- |
| `Backspace` | Move one grapheme left in normal mode, extend one left in select mode |
| `Delete` | Delete the grapheme under the cursor |
| `Alt-d` | Delete selection, without yanking |
| ``Alt-` `` | Set the selected text to upper case |

Select mode rebinds the navigation set so each key extends the way its modal
twin does: the arrows follow `h`/`j`/`k`/`l`, `Ctrl-Left`/`Ctrl-Right` follow
`b`/`w`, `Home`/`End` and `Ctrl-a`/`Ctrl-e` follow `gh`/`gl`, and
`Ctrl-Home`/`Ctrl-End` with `Alt-<`/`Alt->` follow `gg`/`ge`. `Up`, `Down`,
`Ctrl-p` and `Ctrl-n` extend by line and never reach history, which would
replace the buffer the selection is anchored in. The history-hint step of
`Right`, `End`, `Ctrl-e` and `Ctrl-Right` is dropped too, since accepting a
hint inserts text.

#### Motions

| Key | Action |
| --- | --- |
| `h`, `l` | Move left / right |
| `j`, `k` | Move down / up |
| `w`, `b`, `e` | Move next word start / previous word start / next word end |
| `W`, `B`, `E` | Move next WORD start / previous WORD start / next WORD end |
| `f<char>`, `F<char>` | Find next char / find previous char |
| `t<char>`, `T<char>` | Find till next char / find till previous char |
| `gh`, `gl` | Go to the start of the line / go to the end of the line |
| `gs` | Go to first non-whitespace character of the line |
| `gg`, `ge` | Go to the start of the buffer / go to the end of the buffer |

`h`, `l` and the `g` motions collapse the selection onto the new position;
`w`, `b`, `e`, `f` and `t` select what they traverse. `j` and `k` walk history
at the buffer edge, since a prompt has nowhere above its first line to go.
In normal mode `h` and `l` carry the same fallback chain as the arrow keys: an
open menu takes the key first, and `l` accepts a history hint before that. In
select mode both only extend.

#### Selection

| Key | Action |
| --- | --- |
| `x` | Select current line, if already selected, extend to next line |
| `%` | Select entire buffer |
| `v` | Toggle select mode |
| `Esc` | Collapse the selection in normal mode, leave select mode in select mode |

Upstream keeps the selection on `Esc` in normal mode; reedline collapses it,
since `;` is not available and this is otherwise the only way to drop one.

#### Changes

| Key | Action |
| --- | --- |
| `i`, `a` | Insert before selection / insert after selection (append) |
| `I`, `A` | Insert at the first non-blank of the line / insert at the end of the line |
| `o`, `O` | Open new line below selection / open new line above selection |
| `d` | Delete selection |
| `c` | Change selection (delete and enter insert mode) |
| `y` | Yank selection |
| `p`, `P` | Paste after selection / paste before selection |
| `R` | Replace with yanked text |
| `r<char>` | Replace with a character |
| `~` | Switch case of the selected text |
| `` ` `` | Set the selected text to lower case |
| `u`, `U` | Undo change / redo change |
| `Enter` | Submit the input, or insert a newline and switch to insert if it is incomplete |

`d`, `y`, `p` and `R` return to normal mode, `c` switches to insert.

A paste in normal mode selects what it pasted. From select mode the selection
stays on the text it covered. Text ending in a line ending is pasted as whole
lines, above or below the selection, and pasted line endings become `\n`.

#### System clipboard

With the `system_clipboard` feature, `Space` prefixes the commands that use the
system clipboard instead of reedline's own cut buffer. Without the feature
`Space` does nothing.

| Key | Action |
| --- | --- |
| `Space y`, `Space Y` | Yank selection to the system clipboard |
| `Space p`, `Space P` | Paste the system clipboard after selection / before selection |
| `Space R` | Replace selection by the system clipboard contents |

Each returns to normal mode. A count goes before the `Space`: `3 Space p`
pastes three copies. Reedline has a single selection, so upstream's `Space y`
(all selections) and `Space Y` (main selection) are the same command.

#### Match

| Key | Action |
| --- | --- |
| `mi<object>` | Select inside a text object |
| `ma<object>` | Select around a text object |
| `ms<pair>` | Surround the selection with a pair |
| `md<pair>` | Delete the nearest surrounding pair |
| `mr<old><new>` | Replace the nearest surrounding pair with another |
| `mm` | Go to the bracket matching the one under the cursor; extends in select mode |

An object is `w` or `W` for a word, or a pair: either bracket of `()`, `[]`,
`{}` and `<>`, a character that pairs with itself, such as `"`, `'` or `|`, or
`m` for the closest bracket or quote pair around the cursor. `ms`, `md` and
`mr` take a pair only, and `ms` reads `m` as a literal `m`.

### Not yet available

`;`, `,`, `J`, `G`, `X`, `>`, `<`, the `/` `n` `N` search family and the
multi-cursor commands, so no match command works across several selections.
Without a syntax tree `mm` acts only on a bracket under the cursor, not on the
nearest pair around it.

#!/usr/bin/env nu
# Exercise two of the examples in a real, detached tmux pane (see UX_TESTING.md).

const HEIGHT = 8

def --wrapped mux [dir: path, ...args: string] {
    let path = $env.PATH | str join (char esep)
    let socket = $dir | path join socket
    ^env -i $"PATH=($path)" $"HOME=($dir)" SHELL=/bin/sh LC_ALL=C.UTF-8 tmux -f /dev/null -S $socket ...$args
}

# Start `command` in `cwd`, in a pane `width` columns wide. Assignments before
# the program set its environment, as `env` takes them.
def start [dir: path, cwd: path, width: int, ...command: string] {
    # Bound the server lifetime even if Nu is killed before finally runs.
    mux $dir new-session -d -x $"($width)" -y $"($HEIGHT)" -c $cwd env ...$command ';' run-shell -b -d 30 -C kill-server
    mux $dir set-option -gw scroll-on-clear on
}

# Fail with `problem` and all the pane holds, scrollback included.
def fail [dir: path, problem: string] {
    error make {msg: $"($problem):\n(mux $dir capture-pane -p -S -)"}
}

# Wait until `ready`, given the rows on screen, says true.
def wait-until [dir: path, what: string, ready: closure] {
    for _ in 1..100 {
        if (do $ready (mux $dir capture-pane -p | lines)) { return }
        sleep 50ms
    }
    fail $dir $"Timed out waiting for ($what)"
}

def wait-for [dir: path, text: string] {
    # Join wrapped rows so we can match the whole input line.
    wait-until $dir $"'($text)'" {|_| mux $dir capture-pane -pJ | str contains $text }
}

# Wrapping forces a repaint from the top row. Erasing from the home cell would
# push the previous prompt into tmux scrollback (#1062).
def "test wrap" [dir: path, examples: path] {
    # A fixed working directory gives the example a short, predictable prompt.
    start $dir / 40 ($examples | path join basic)
    wait-for $dir '/>'

    let line = '0123456789012345678901234567890123456789'
    mux $dir send-keys -l $line
    wait-for $dir $"/> ($line)"
    if (mux $dir display-message -p '#{history_size}' | into int) != 0 {
        fail $dir 'Repainting the prompt added rows to tmux history'
    }

    mux $dir send-keys Enter
    wait-for $dir $"We processed: ($line)"
}

# tmux wraps the row of the right prompt when the pane gets narrower than it.
# The prompt has to be drawn over both of its rows, and the output above it
# stays (#1411).
def "test resize" [dir: path, examples: path, widths: list<int>, --click] {
    # The demo writes its history into the working directory.
    start $dir $dir 90 ($examples | path join demo)
    let prompt = $"reedline ($dir)"
    wait-for $dir $prompt
    # Only the prompt with its right prompt is left on the screen, with one
    # row of output above it, so that a few resizes take it to the top.
    for command in ['prompt two' 'footer off' 'status off'] {
        mux $dir send-keys -l $command
        mux $dir send-keys Enter
        wait-for $dir $"! ($command)"
    }
    for command in [clear output] {
        mux $dir send-keys -l $command
        mux $dir send-keys Enter
    }
    wait-until $dir 'the cleared screen' {|rows|
        ($rows | first) == '! output' and ($rows | any { str starts-with $prompt })
    }
    mux $dir send-keys -l text
    wait-for $dir 'demo > text'

    if $click {
        # The painter asks for its screen row to map a click, and counts from
        # that row from then on.
        mux $dir send-keys -l $"(ansi escape)[<0;30;3M"
        sleep 200ms
    }

    for width in $widths {
        mux $dir resize-window -x $"($width)" -y $"($HEIGHT)"
        # The right prompt ends a column before the margin once it is painted.
        wait-until $dir $"the prompt at ($width) columns" {|rows|
            $rows | any {|row| ($row | str starts-with $prompt) and ($row | str length) == $width - 1 }
        }
    }

    let rows = mux $dir capture-pane -p -S - | lines
    if ($rows | where { str starts-with $prompt } | length) != 1 {
        fail $dir 'Resizing left rows of the prompt behind'
    }
    if '! output' not-in $rows {
        fail $dir 'Resizing took the output above the prompt away'
    }
    mux $dir send-keys Enter
    wait-for $dir '! text'
}

# Wait until the anchored prompt, holding `line`, starts on `row`, and all the
# text in the pane and its scrollback is `above` and the prompt, each once.
def wait-for-anchored [dir: path, row: int, line: string, above: list<string>] {
    let prompt = $"reedline ($dir) > ($line)"
    let in_place = {|rows|
        let text = mux $dir capture-pane -p -S - | lines | where { is-not-empty }
            | str replace --regex ' +\d\d/\d\d/.*' "" # the right prompt
        ($rows | get --optional $row | default "" | str starts-with $prompt) and $text == [...$above $prompt]
    }
    let what = $"'($line)' on row ($row), below ($above)"
    wait-until $dir $what $in_place
    # A repaint still to come has to leave it there.
    sleep 100ms
    if not (do $in_place (mux $dir capture-pane -p | lines)) {
        fail $dir $"The prompt did not stay: ($what)"
    }
}

# An anchored prompt goes back to its row when the window got another size and
# when an editor had the screen, and the output above it stays. `row` says
# where the prompt belongs in a window of a given height.
def "test anchor" [dir: path, examples: path, anchor: string, row: closure] {
    # The first time it prints like a command, scrolling the screen. After
    # that it takes the alternate screen, as vim does.
    let editor = $dir | path join editor
    [
        "#!/bin/sh"
        "if grep -q text \"$1\"; then"
        "    printf '\\nprinted %s' 1 2 3 4 5 6 7 8 9"
        "    echo"
        "    printf printing > \"$1\""
        "else"
        "    printf '\\033[?1049h\\033[2J\\033[Halternate'"
        "    sleep 0.2"
        "    printf '\\033[?1049l'"
        "    printf alternate > \"$1\""
        "fi"
    ] | str join (char newline) | save $editor
    chmod +x $editor

    let demo = $examples | path join demo
    start $dir $dir 90 $"EDITOR=($editor)" $demo $"--anchor=($anchor)"
    wait-for $dir $"reedline ($dir)"
    for command in ["footer off" "status off" clear one two] {
        mux $dir send-keys -l $command
        mux $dir send-keys Enter
    }
    mux $dir send-keys -l text

    mut above = ["! one" "Our buffer: one" "! two" "Our buffer: two"]
    wait-for-anchored $dir (do $row $HEIGHT) text $above
    let heights = [[90 5] [90 8] [90 3] [90 12] [90 8]]
    # tmux wraps the row of the right prompt in two in a narrower pane, and
    # pushes the first of them into scrollback if it was on the top row. No
    # program can take it back from there.
    let widths = if $anchor == top { [] } else { [[45 8] [90 8] [60 6] [90 8]] }
    for size in ($heights ++ $widths) {
        mux $dir resize-window -x $"($size.0)" -y $"($size.1)"
        # tmux tells the program of a new size up to 250 ms late. What a paint
        # does in between is for the painter's own tests. Some of it no program
        # can help, as half of a wrapped row left behind, with an anchor or not.
        let tty = mux $dir display-message -p "#{pane_tty}"
        wait-until $dir "the program to be told of its size" {|_|
            (^sh -c $"stty size < ($tty)") == $"($size.1) ($size.0)"
        }
        wait-for-anchored $dir (do $row $size.1) text $above
    }

    # What the editor printed is output, and so is the prompt it began under.
    mux $dir send-keys C-o
    $above ++= [$"reedline ($dir) > text" ...(1..9 | each {|n| $"printed ($n)" })]
    wait-for-anchored $dir (do $row $HEIGHT) printing $above
    mux $dir send-keys C-o
    wait-for-anchored $dir (do $row $HEIGHT) alternate $above
}

# Run `test` with a directory of its own, and stop its tmux server after.
def run-test [name: string, test: closure] {
    # Not the default directory: on macOS its path is too long for a socket.
    let dir = mktemp -d -p /tmp | path expand
    try {
        do $test $dir
        print $"ok: ($name)"
    } finally {
        try { mux $dir kill-server err> /dev/null }
        rm -rf $dir
    }
}

def main [examples: path] {
    let examples = $examples | path expand --strict
    run-test 'wrapping the input adds nothing to scrollback' {|dir| test wrap $dir $examples }
    run-test 'a window dragged narrower leaves no rows behind' {|dir|
        test resize $dir $examples (75..89 | reverse)
    }
    run-test 'a window resized after a click leaves no rows behind' {|dir|
        test resize $dir $examples [70 90 70 90] --click
    }
    run-test "a prompt anchored to the top row stays on it" {|dir|
        test anchor $dir $examples top {|_| 0 }
    }
    run-test "a prompt anchored to a row stays on it" {|dir|
        test anchor $dir $examples "3" {|height| [3 ($height - 1)] | math min }
    }
    run-test "a prompt anchored to the bottom stays on the last row" {|dir|
        test anchor $dir $examples bottom {|height| $height - 1 }
    }
    run-test "a prompt anchored above the bottom stays there" {|dir|
        test anchor $dir $examples "-2" {|height| $height - 2 }
    }
}

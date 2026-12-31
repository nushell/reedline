#!/usr/bin/env nu
# Exercise two of the examples in a real, detached tmux pane (see UX_TESTING.md).

const HEIGHT = 8

def --wrapped mux [dir: path, ...args: string] {
    let path = $env.PATH | str join (char esep)
    let socket = $dir | path join socket
    ^env -i $"PATH=($path)" $"HOME=($dir)" SHELL=/bin/sh LC_ALL=C.UTF-8 tmux -f /dev/null -S $socket ...$args
}

# Start `program` in `cwd`, in a pane `width` columns wide.
def start [dir: path, cwd: path, program: path, width: int, --editor: string = vi] {
    # Bound the server lifetime even if Nu is killed before finally runs.
    mux $dir new-session -d -x $"($width)" -y $"($HEIGHT)" -c $cwd env $"VISUAL=($editor)" $program ';' run-shell -b -d 30 -C kill-server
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
    start $dir / ($examples | path join basic) 40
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
    start $dir $dir ($examples | path join demo) 90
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

# An editor that sets a mode of its own and leaves it behind, reads the terminal
# and is stopped with Ctrl+Z. It has to carry on, and the prompt to work after.
def "test editor" [dir: path, examples: path] {
    let editor = $dir | path join editor
    "stty sane -echo
    echo editor is open
    read -r typed
    printf %s \"$typed\" > \"$1\"
    " | save $editor
    start $dir $dir ($examples | path join demo) 90 --editor $"sh ($editor)"
    let prompt = $"reedline ($dir) >"
    wait-for $dir $prompt

    mux $dir send-keys -l before
    wait-for $dir $"($prompt) before"
    mux $dir send-keys C-o
    wait-for $dir "editor is open"
    mux $dir send-keys C-z
    mux $dir send-keys -l after
    mux $dir send-keys Enter
    wait-for $dir $"($prompt) after"

    mux $dir send-keys -l " it"
    mux $dir send-keys Enter
    wait-for $dir "! after it"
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
    run-test 'the prompt is back after a buffer editor that was stopped' {|dir| test editor $dir $examples }
}

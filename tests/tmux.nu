#!/usr/bin/env nu
# Exercise the basic example in a real, detached tmux pane (see UX_TESTING.md).

def --wrapped mux [dir: path, ...args: string] {
    let path = $env.PATH | str join (char esep)
    let socket = $dir | path join socket
    ^env -i $"PATH=($path)" $"HOME=($dir)" SHELL=/bin/sh LC_ALL=C.UTF-8 tmux -f /dev/null -S $socket ...$args
}

def wait-for [dir: path, text: string] {
    for _ in 1..100 {
        # Join wrapped rows so we can match the whole input line.
        if (mux $dir capture-pane -pJ | str contains $text) { return }
        sleep 50ms
    }
    let pane = mux $dir capture-pane -p -S -
    error make {msg: $"Timed out waiting for '($text)' in the pane:\n($pane)"}
}

def main [basic: path] {
    let program = $basic | path expand --strict
    let dir = mktemp -d
    try {
        # A fixed working directory gives the example a short, predictable prompt.
        # Bound the server lifetime even if Nu is killed before finally runs.
        mux $dir new-session -d -x 40 -y 8 -c / env $program ';' run-shell -b -d 30 -C kill-server
        mux $dir set-option -gw scroll-on-clear on
        wait-for $dir '/>'

        # Wrapping forces a repaint from the top row. Erasing from the home
        # cell would push the previous prompt into tmux scrollback (#1062).
        let line = '0123456789012345678901234567890123456789'
        mux $dir send-keys -l $line
        wait-for $dir $"/> ($line)"
        if (mux $dir display-message -p '#{history_size}' | into int) != 0 {
            let pane = mux $dir capture-pane -p -S -
            error make {msg: $"Repainting the prompt added rows to tmux history:\n($pane)"}
        }

        mux $dir send-keys Enter
        wait-for $dir $"We processed: ($line)"
    } finally {
        try { mux $dir kill-server err> /dev/null }
        rm -f ($dir | path join socket)
        rm $dir
    }
}

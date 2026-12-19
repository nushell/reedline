#!/bin/sh
# Exercise the basic example in a real, detached tmux pane (see UX_TESTING.md).
set -eu

basic=${1:?pass the path to the built basic example}
case $basic in
    /*) ;;
    *) basic=$PWD/$basic ;;
esac

dir=$(mktemp -d /tmp/reedline.XXXXXXXX)
mux() {
    env -i PATH="$PATH" HOME="$dir" SHELL=/bin/sh LC_ALL=C.UTF-8 \
        tmux -f /dev/null -S "$dir/socket" "$@"
}
cleanup() {
    mux kill-server 2>/dev/null || :
    rm -f "$dir/socket"
    rmdir "$dir"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# Join wrapped rows so the assertion can use the whole input line.
wait_for() {
    tries=100
    while [ "$tries" -gt 0 ]; do
        pane=$(mux capture-pane -pJ)
        case $pane in *"$1"*) return 0 ;; esac
        tries=$((tries - 1))
        sleep 0.05
    done
    echo "Timed out waiting for '$1' in the pane:" >&2
    mux capture-pane -p -S - >&2
    exit 1
}

# A fixed working directory gives the basic example a short, predictable prompt.
mux new-session -d -x 40 -y 8 -c / env "$basic"
mux set-option -gw scroll-on-clear on
wait_for '/>'

# Wrapping forces a repaint from the top row. An erase from the home cell
# would push the previous prompt into tmux scrollback (#1062).
line=0123456789012345678901234567890123456789
mux send-keys -l "$line"
wait_for "/> $line"
if [ "$(mux display-message -p '#{history_size}')" != 0 ]; then
    echo "Repainting the prompt added rows to tmux history:" >&2
    mux capture-pane -p -S - >&2
    exit 1
fi

mux send-keys Enter
wait_for "We processed: $line"

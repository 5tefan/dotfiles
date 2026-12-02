# smart-pager

A minimal pager wrapper for `git` and `jj` that replaces `less -FRX`.

## Motivation

`less -F` quits when output fits on one screen, but it still opens `/dev/tty` and calls `tcsetattr(..., TCSAFLUSH, ...)`. That discards any keystrokes typed while the command finishes (for example, typing `git add ...` right after `git st` drops the `g` and leaves `it add ...`).

`smart-pager` reads at most one screen of output without touching `/dev/tty`. If the output fits, it prints directly to stdout and exits so typeahead stays intact. If the output exceeds one screen, it spawns `less -RX` right away and streams the rest.

It also skips paging when stdout is not a tty or when running inside a Zed agent terminal (`zed-agent-terminal-` in `TEMP`, `TMP`, or `TMPDIR`).

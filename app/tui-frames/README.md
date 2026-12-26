# Ink TUI frames (R8a)

Golden screens for the Rust TUI (R8). They were recorded from the **real Ink
TUI** (full frame per render, replayed through a terminal emulator) before the
TypeScript engine was removed. The tests in `app/engine/src/tui/` compare the
Rust screens with them.

The recorder went with the TypeScript, so a frame changes only by hand, in the
PR that changes the screen on purpose.

## What is recorded

`manifest.json` lists every frame with what it shows and the source ref it
was recorded from (derived from git at record time: the branch tip commit the
recording checkout forked from, plus `+dirty` if `src/` had local changes).
One screen per file, `app/tui-frames/<name>.txt`.

Frames are 100×40, plain text (ANSI stripped): each file has **exactly 40
lines, one per terminal row, in order**. Trailing spaces are trimmed, blank
rows are kept — the last line of a frame is normally empty. That is the
comparator contract for R8.

## Fixture

* Short fixed-length temp root (`/tmp/pb-tui-XXXXXX` on POSIX; paths
  normalised to `<ROOT>`, so the `personas dir` row never clips the root):
  two personas - `alice` (default,
  brain record `claude`) and `bob` (bare) - plus two fixed turns in alice's
  `cli:tui:alice` conversation.
* `TZ=UTC`; `PATH` pinned to a stub dir + `/usr/bin:/bin` (no harness
  binaries, so the Brain row reads `not found`).
* `systemctl` is a stub that answers `inactive` (service badge `stopped`).
* The environment is scrubbed to an allowlist before any phantobot module
  loads, so a live host's keys/channels cannot leak into a frame.

## Placeholders

* `<ROOT>` - the fixture root path
* `<VERSION>` - the version string (`0.1.0-dev` in a dev build; baked at release)
* `<TIME>` - a clock reading (the System screen samples "now")

## Rules for R8

The Rust TUI must render the same text at the same size for each frame, with
the same keys/flows reaching them. Colours and styling are not captured by
these frames (ANSI is stripped); the text layout, labels, badges and wrapping
are. A deliberate screen change edits the frame and its manifest note in the
same PR.

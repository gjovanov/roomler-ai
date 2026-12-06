#!/usr/bin/env bash
#
# handle-cells-measured.sh — the desktop-handle cells measured in this lane, read from their
# own output (#4858).
#
# WHY THIS EXISTS
#
#   The handle cells (`handle_cell` in agents/roomlerd/src/system_context/desktop_rebind.rs)
#   count the handles that the desktop threads of a SYSTEM-context worker leave behind. A cell
#   counts only where this test's user opens the input desktop. Where it does not, the cell
#   prints a `skipped:` line and passes. Each cell counts in a process of its own
#   (`handle_cell::alone`) and echoes that process's output, which libtest keeps unless the run
#   has `--nocapture`. So a cell's `ok` says that it built and did not fail, not that it counted.
#
# WHAT IT CHECKS
#
#   A step runs the cells with `--exact --nocapture --test-threads=1`, tees their output to
#   <log>, and calls this with the label of each cell it ran. It fails:
#
#     1. on any `skipped:` line: `<label>: skipped: …` (the measure's own) and `skipped: …` (a
#        cell that first asks whether the input desktop opens). `skipped::`, a path, is not one;
#     2. on a label with no line `<label>: 32 runs: the handle count grew by <n>`
#        (`handle_cell::does_not_grow`; 32 is its THREADS), the label first on its line or
#        right after libtest's `test <name> ... `.
#
#   A leak is not this script's to find: a cell's own assert fails the run, and the step ends
#   there. This says only that each cell measured.
#
# Usage:  bash scripts/handle-cells-measured.sh <log> <label>...
#   e.g.  bash scripts/handle-cells-measured.sh "$RUNNER_TEMP/handle-cells.log" 'desktop threads'
# Exit:   0 each label measured and nothing skipped; 1 a skip, or a label that did not measure;
#         2 usage, or a log that is missing or empty.
set -uo pipefail

# handle_cell::THREADS: the runs in each try of a cell.
RUNS=32

[ $# -ge 2 ] || { echo "usage: $0 <log> <label>..." >&2; exit 2; }
log=$1
shift
for label in "$@"; do
  [ -n "$label" ] || { echo "usage: $0 <log> <label>... (a label is empty)" >&2; exit 2; }
done
if [ ! -s "$log" ]; then
  echo "::error::handle cells: the log '$log' is missing or empty, so nothing says that a cell ran"
  exit 2
fi

# The log as text: a CR goes, and a byte that is not UTF-8 (a Windows error message in a skip
# line) never turns grep's output into "binary file matches".
text() { LC_ALL=C tr -d '\r' < "$log"; }

bad=0

skips=$(text | LC_ALL=C grep -a -n -E 'skipped:([^:]|$)' || true)
if [ -n "$skips" ]; then
  while IFS= read -r line; do
    echo "::error::handle cells: a cell skipped, so it measured nothing (log line $line)"
  done <<< "$skips"
  bad=1
fi

for label in "$@"; do
  # The line starts with the label, or with libtest's `test <name> ... ` and then the label, so
  # another cell's longer label never stands in for this one. A count follows.
  lines=$(text | WANT="$label: $RUNS runs: the handle count grew by " LC_ALL=C awk '
    BEGIN { want = ENVIRON["WANT"] }
    {
      i = index($0, want)
      if (i == 0) next
      before = substr($0, 1, i - 1)
      if (before != "" && before !~ /^test [^ ]+ \.\.\. $/) next
      if (substr($0, i + length(want)) ~ /^[0-9]/) print
    }')
  if [ -z "$lines" ]; then
    echo "::error::handle cells: '$label' did not measure: no line '$label: $RUNS runs: the handle count grew by <n>' in $log"
    bad=1
    continue
  fi
  while IFS= read -r line; do
    echo "measured: $line"
  done <<< "$lines"
done

if [ "$bad" -ne 0 ]; then
  echo "handle cells: not every cell measured (above). A cell's 'ok' without its count says only that it built and did not fail"
  exit 1
fi
echo "handle cells: measured, and none skipped: $(printf "'%s' " "$@")"

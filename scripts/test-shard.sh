#!/usr/bin/env bash
# FR-166 (#4928) — run one shard of a libtest suite, so that a long suite runs as
# several jobs, each test in exactly one of them.
#
#   bash scripts/test-shard.sh <i>/<k> [--slow <filter>]... [--wrap <n>] -- <cargo test command>
#
#   bash scripts/test-shard.sh 2/3 --slow media_delivery::shaped_link::tcp_shape:: \
#     -- cargo test -p roomlerd --features vp9-444 --lib
#   bash scripts/test-shard.sh 2/3 --slow media_delivery::shaped_link::tcp_shape:: --wrap 3 \
#     -- bash scripts/test-binds-run.sh 'roomlerd-*.exe' cargo test -p roomlerd --lib
#
# Every shard of a suite runs this with the same command and its own <i>. It:
#   1. lists the suite through cargo (`-- --list --format terse`), which builds the
#      test binary first, with cargo's diagnostics in the log;
#   2. plans the <k> shards from that listing (scripts/test-shard-plan.cjs says
#      how), the same plan on every shard, since every shard lists the same suite;
#   3. lists every shard's arguments through the test binary, and stops unless
#      those listings partition the suite as planned;
#   4. runs its own shard: the whole command with `-- <its arguments>`. `--wrap n`
#      names the command's first n words as a wrapper the listings leave out
#      (the Windows bind audit, scripts/test-binds-run.sh);
#   5. stops unless the run's `test result:` line counts exactly the tests it was
#      handed, and the others as filtered out.
# The command holds no `--`: this appends one, and libtest would read a second as
# a filter. Exit: the run's own code when it failed, 1 for a fault this script
# found, 2 for a usage error.
#
# Bash 3.2 safe (no mapfile, no empty-array expansion under set -u), so a macOS
# job can call it too.
set -uo pipefail

usage() { echo "usage: $0 <i>/<k> [--slow <filter>]... [--wrap <n>] -- <cargo test command>" >&2; exit 2; }

[ $# -ge 3 ] || usage
spec=$1
shift
case "$spec" in
  */*) i=${spec%%/*}; k=${spec#*/} ;;
  *) usage ;;
esac
case "$i$k" in *[!0-9]*|'') usage ;; esac
[ "$i" -ge 1 ] && [ "$i" -le "$k" ] || usage

slow=()
wrap=0
while [ $# -gt 0 ]; do
  case "$1" in
    --slow) [ $# -ge 2 ] || usage; slow+=(--slow "$2"); shift 2 ;;
    --wrap) [ $# -ge 2 ] || usage; wrap=$2; shift 2 ;;
    --) shift; break ;;
    *) echo "test-shard: unknown option $1" >&2; usage ;;
  esac
done
case "$wrap" in *[!0-9]*|'') usage ;; esac
[ $# -gt "$wrap" ] || usage
for w in "$@"; do
  [ "$w" != "--" ] || { echo "test-shard: the command holds a --, and this appends its own" >&2; exit 2; }
done
cmd=("$@")
list=("${cmd[@]:$wrap}")

here=$(dirname "$0")
plan="$here/test-shard-plan.cjs"
work=$(mktemp -d)
# Node on a Windows runner reads C:/… paths, not Git Bash's /tmp/….
if command -v cygpath >/dev/null 2>&1; then work=$(cygpath -m "$work"); fi

read_args() { # $1 = file; fills the array `args`
  args=()
  while IFS= read -r line || [ -n "$line" ]; do args+=("$line"); done < "$1"
}

# 1. The whole listing. Cargo builds the test binary first; its output stays on the log.
echo "shard $i/$k: listing the suite: ${list[*]} -- --list --format terse"
"${list[@]}" -- --list --format terse > "$work/all.txt"
rc=$?
[ "$rc" -eq 0 ] || { echo "::error::test-shard: listing the suite failed (exit $rc)"; exit "$rc"; }

# 2. The plan.
node "$plan" plan --shards "$k" ${slow[@]+"${slow[@]}"} --dir "$work" || exit 1

# 3. Every shard's listing, through the test binary's own filters.
for j in $(seq 1 "$k"); do
  read_args "$work/args.$j"
  "${list[@]}" -- --list --format terse ${args[@]+"${args[@]}"} > "$work/listed.$j" 2> "$work/listed.$j.err"
  rc=$?
  if [ "$rc" -ne 0 ]; then
    cat "$work/listed.$j.err"
    echo "::error::test-shard: listing shard $j failed (exit $rc)"
    exit 1
  fi
done
node "$plan" verify --shards "$k" --dir "$work" || exit 1

# 4. This shard's run.
read_args "$work/args.$i"
echo "::group::shard $i/$k's arguments (${#args[@]})"
printf '%s\n' ${args[@]+"${args[@]}"}
echo "::endgroup::"
"${cmd[@]}" -- ${args[@]+"${args[@]}"} 2>&1 | tee "$work/run.log"
rc=${PIPESTATUS[0]}
if [ "$rc" -ne 0 ]; then
  echo "::error::test-shard: shard $i/$k failed (exit $rc)"
  exit "$rc"
fi

# 5. It ran what it was handed.
node "$plan" count --shard "$i" --dir "$work" --log "$work/run.log" || exit 1
rm -rf "$work"

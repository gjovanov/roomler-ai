#!/usr/bin/env bash
# Prove gh-account-guard.sh still blocks what it claims to.
#
# The reason this file exists at all is the rule its sibling guards paid for
# four times over: a guard nobody has watched FAIL is not evidence of anything.
# Every one of those regressions read as a confident pass, and this hook is the
# most likely of the set to rot silently -- it matches on `gh` subcommand
# spellings, which upstream is free to change, and its failure mode is not an
# error but a write that quietly goes out under the wrong name.
#
# ⚠️⚠️ The load-bearing half is the POSITIVE CONTROL in section 2. A run that
# only ever exercises the correct account proves the hook is quiet, not that it
# can speak: the hook returns 0 for "allowed" and 0 for "I could not tell who
# is active", and without a canary that must BLOCK, those are the same result.
# That is the same defect this repo found in an FR-68 stress cell, where a
# green multi-adapter assertion turned out to have run on a single-adapter host
# and could never have gone red.
set -u
cd "$(dirname "$0")/../.." || exit 1
HOOK=".claude/hooks/gh-account-guard.sh"
fail=0
bad() { echo "FAIL: $*"; fail=1; }

[ -f "$HOOK" ] || { echo "FAIL: $HOOK missing"; exit 1; }
if git ls-files --error-unmatch "$HOOK" >/dev/null 2>&1; then
  [ -x "$HOOK" ] || bad "$HOOK is tracked but not executable"
fi

tmp=$(mktemp -d) || exit 1
trap 'rm -rf "$tmp"' EXIT

# The hook reads who owns the repository from `origin`, so the repository the
# assertions run against is MADE here, with an origin this file chooses.
#
# ⚠️ Until 2026-12-08 this was `CLAUDE_PROJECT_DIR="$PWD"`: the checkout's own
# origin, whatever it was. The day the repository moved to an organisation,
# every "correct account" assertion below failed, in CI too, and none of them
# said why -- the variable that had changed was one no assertion named. Section
# 8 names it.
repo_with_origin() {  # $1 = a name, $2 = the origin's url -> prints the directory
  mkdir -p "$tmp/repo-$1" \
    && git -C "$tmp/repo-$1" init -q >/dev/null 2>&1 \
    && git -C "$tmp/repo-$1" remote add origin "$2" >/dev/null 2>&1 \
    && printf '%s' "$tmp/repo-$1"
}
# Sections 1 to 7: a repository a PERSON owns, where the owner is the account.
CLAUDE_PROJECT_DIR=$(repo_with_origin person https://github.com/gjovanov/roomler-ai.git)
[ -n "$CLAUDE_PROJECT_DIR" ] || { echo "FAIL: could not make a repository to test against"; exit 1; }
export CLAUDE_PROJECT_DIR

# Two configs differing ONLY in the active account, so every assertion below
# isolates that one variable.
mkdir -p "$tmp/right" "$tmp/wrong" "$tmp/empty"
printf 'github.com:\n    git_protocol: https\n    user: gjovanov\n'     > "$tmp/right/hosts.yml"
printf 'github.com:\n    git_protocol: https\n    user: someone-else\n' > "$tmp/wrong/hosts.yml"

run() {  # $1 = config dir, $2 = command text -> exit status
  printf '{"tool_name":"Bash","tool_input":{"command":"%s"}}' "$2" \
    | GH_CONFIG_DIR="$1" bash "$HOOK" >/dev/null 2>&1
}

WRITES=(
  'gh issue create --title x'
  'gh issue comment 5 --body hi'
  'gh issue edit 5 --body hi'
  'gh pr create --fill'
  'gh pr comment 5 --body hi'
  'gh pr merge 5'
  'gh release create v1'
  'gh api -X POST repos/a/b/issues'
  'gh api --method PATCH repos/a/b/issues/1'
  'gh api -X DELETE repos/a/b/issues/comments/1'
  'gh api graphql -f query=mutation{deleteIssue}'
  'git push origin HEAD'
)
READS=(
  'gh issue view 123'
  'gh pr list'
  'gh api repos/a/b/issues'
  'gh api user --jq .login'
  'gh run watch 1'
  'cargo test'
)

# Commands that WRITE NOTHING but contain the text of a write verb. The guard
# treats them as writes, and that is the accepted trade rather than an
# oversight -- narrowing the match to let them through is how a substring guard
# acquires the false negatives it exists to avoid, since quoting can hide a
# command's structure from a parser but not its bytes from a match.
#
# ⚠️ Asserted explicitly, in BOTH directions, because an unasserted known
# false positive is indistinguishable from an unnoticed one: the next person to
# meet a blocked grep would "fix" it by loosening the match, and nothing here
# would object. This entry is what objects.
MENTIONS_ONLY=(
  'grep -rn gh issue create .'
  'echo see docs for gh pr create usage'
)

# ── prose that CITES these commands in backticks must always pass ──────────
#
# ⚠️ This is the regression test for a defect that shipped for about ninety
# seconds: the guard blocked its own introducing commit. That commit message
# explains why `gh auth switch` is refused, the matcher saw the bytes, and the
# `gh auth switch` block is unconditional -- so it fired regardless of account,
# on a commit that ran no gh command at all.
#
# In a repo whose convention is dense prose about its own guards, a guard that
# cannot be written about is one that gets switched off within a day. Backtick
# spans are therefore stripped before matching: a citation is not an invocation.
# Asserted against BOTH configs, because the auth-switch block ignores the
# active account and would otherwise regress unnoticed in the "right" case.
CITATIONS=(
  'git commit -m explains why `gh auth switch` is refused outright'
  'git commit -m the `gh issue comment` path posts as the active account'
  'echo docs mention `gh auth login` and `gh pr create` together'
)

# ── 1. the correct account: writes pass, reads pass ────────────────────────
for c in "${WRITES[@]}"; do
  run "$tmp/right" "$c" || bad "correct account: write was blocked -> $c"
done
for c in "${READS[@]}" "${MENTIONS_ONLY[@]}"; do
  run "$tmp/right" "$c" || bad "correct account: read was blocked -> $c"
done

# ── 2. POSITIVE CONTROL -- the wrong account: every write must BLOCK ───────
for c in "${WRITES[@]}"; do
  run "$tmp/wrong" "$c" && bad "WRONG account: write was ALLOWED -> $c"
done

# ...and reads must still pass. Auditing the other account's footprint is the
# legitimate case, and it is literally what found the leak this guard exists
# for -- a hook that blocked it would have prevented its own justification.
for c in "${READS[@]}"; do
  run "$tmp/wrong" "$c" || bad "WRONG account: read was blocked -> $c"
done

# The accepted false positives, asserted as such: with the wrong account these
# ARE blocked. If one of these ever starts passing, the write match has been
# narrowed and a real write spelling has probably gone with it.
for c in "${MENTIONS_ONLY[@]}"; do
  run "$tmp/wrong" "$c" \
    && bad "WRONG account: a command containing a write verb passed -> $c (the match has been narrowed)"
done

# ── 3. `gh auth switch` is refused whoever is active ───────────────────────
# It is global state: it re-identifies other live sessions. Blocked even from
# the correct account, because the harm is to the sessions it reaches, not to
# the one running it.
for cfg in right wrong; do
  run "$tmp/$cfg" 'gh auth switch --user other'  && bad "$cfg: gh auth switch was allowed"
  run "$tmp/$cfg" 'gh auth login'                && bad "$cfg: gh auth login was allowed"
  # ...and the citation form must pass, under BOTH configs.
  for c in "${CITATIONS[@]}"; do
    run "$tmp/$cfg" "$c" || bad "$cfg: a backticked CITATION was blocked -> $c"
  done
done

# ── 4. an explicit token override ──────────────────────────────────────────
# A write carrying its own credential cannot be attributed from the config, so
# it is the one case where "cannot tell" must mean refuse. A read carrying one
# is fine -- see section 2.
run "$tmp/right" 'GH_TOKEN=$T gh issue comment 5 --body hi' && bad "token-override WRITE was allowed"
run "$tmp/right" 'GH_TOKEN=$T gh api user'                  || bad "token-override READ was blocked"

# ── 5. cannot determine the account -> allow, but SAY SO ───────────────────
# The rule this repo has written down three times: a check that cannot
# distinguish "passed" from "never answered" is not a check. Allowing silently
# here would make an unreadable config indistinguishable from a correct one.
out=$(printf '{"tool_name":"Bash","tool_input":{"command":"gh issue create --title x"}}' \
        | GH_CONFIG_DIR="$tmp/empty" bash "$HOOK" 2>&1 >/dev/null); rc=$?
[ "$rc" -eq 0 ] || bad "no config: expected allow (0), got $rc"
case "$out" in (*"did not run"*) :;; (*) bad "no config: allowed SILENTLY -- must announce it did not run";; esac

# ── 6. a non-Bash tool is none of this hook's business ─────────────────────
printf '{"tool_name":"Read","tool_input":{"file_path":"gh issue create"}}' \
  | GH_CONFIG_DIR="$tmp/wrong" bash "$HOOK" >/dev/null 2>&1 \
  || bad "a Read tool call was blocked"

# ── 7. the script that writes the file this hook reads ─────────────────────
# scripts/gh-scoped-config.sh is the only writer of the scoped hosts.yml, and
# the label in it is what this hook compares. So a bad run of that script IS
# this hook blocking every session's writes: `--print-dir` on 2026-10-30 and
# `--help` on 2026-10-31 each became the account name, and each was written
# before it was checked.
#
# A stub `gh` answers for the API, so nothing here needs a network, a keyring
# or the real config. HOME moves too, because the default DEST lives under it.
SCRIPT="scripts/gh-scoped-config.sh"
mkdir -p "$tmp/bin" "$tmp/scoped"
cat > "$tmp/bin/gh" <<'STUB'
#!/usr/bin/env bash
# `gh api user` answers as $STUB_LOGIN. Nothing else succeeds, which is also
# what a one-account config answers to a switch.
[ "$1 ${2-}" = "api user" ] && { echo "$STUB_LOGIN"; exit 0; }
exit 1
STUB
chmod +x "$tmp/bin/gh"

scoped() {  # $1 = the hosts.yml DEST starts from, the rest = args -> exit status
  cp "$1" "$tmp/scoped/hosts.yml"; shift
  PATH="$tmp/bin:$PATH" HOME="$tmp" STUB_LOGIN="${LOGIN-gjovanov}" GH_CONFIG_DIR="$tmp/right" \
    bash "$SCRIPT" "$@" >"$tmp/scoped.out" 2>&1
}
untouched() { cmp -s "$tmp/right/hosts.yml" "$tmp/scoped/hosts.yml"; }

# Both incidents. Asking for help must still get help.
scoped "$tmp/right/hosts.yml" --help "$tmp/scoped"; rc=$?
[ "$rc" -eq 0 ] || bad "script --help: expected 0, got $rc"
grep -q '^Usage:' "$tmp/scoped.out" || bad "script --help printed no usage"
untouched || bad "script --help rewrote hosts.yml"

scoped "$tmp/right/hosts.yml" --print-dir "$tmp/scoped"; rc=$?
[ "$rc" -eq 2 ] || bad "script --print-dir: expected 2, got $rc"
untouched || bad "script --print-dir rewrote hosts.yml"

# In second place a flag would be the destination, which is no better.
scoped "$tmp/right/hosts.yml" gjovanov --print-dir; rc=$?
[ "$rc" -eq 2 ] || bad "a flag as DEST: expected 2, got $rc"

# Not a flag, but not who the API says it is: refused, with the file left alone.
scoped "$tmp/right/hosts.yml" someone-else "$tmp/scoped"; rc=$?
[ "$rc" -eq 1 ] || bad "an owner the API denies: expected 1, got $rc"
untouched || bad "an owner the API denies was written before it was verified"

# ⚠️ Nobody answering is not an answer. An empty OWNER (an unset variable in the
# caller) equals the empty answer of a `gh` that cannot reach the API, and the
# blank `user:` that wrote is the one label this hook lets through: it reads as
# "no account found", so a failed run would switch the guard off.
LOGIN= scoped "$tmp/right/hosts.yml" "" "$tmp/scoped"; rc=$?
[ "$rc" -eq 1 ] || bad "an empty owner with no answer: expected 1, got $rc"
untouched || bad "an empty owner with no answer was written"

# ⚠️ The positive control: everything above also passes for a script that never
# writes at all. This is the repair, from the state both incidents left behind,
# and the hook must then allow a write again.
printf 'github.com:\n    git_protocol: https\n    user: --help\n' > "$tmp/junk.yml"
scoped "$tmp/junk.yml" gjovanov "$tmp/scoped"; rc=$?
[ "$rc" -eq 0 ] || bad "repairing a junk label: expected 0, got $rc"
run "$tmp/scoped" 'gh issue create --title x' || bad "the repaired config is still blocked"
[ "$(ls -A "$tmp/scoped")" = "hosts.yml" ] || bad "the script left something behind in DEST"

# ── 8. a repository an ORGANISATION owns ───────────────────────────────────
# Nobody can be signed in as an organisation, so "write as the owner" names an
# account that does not exist. Before section 3b of the hook, that made it
# refuse every write there as every account -- which is where this repository
# was on 2026-12-08, the day it moved to `roomler`: no session could push,
# merge or comment, and this selftest was red in CI.
in_repo() {  # $1 = repository, $2 = config dir, $3 = command text -> exit status
  ( export CLAUDE_PROJECT_DIR="$1"; run "$2" "$3" )
}
org=$(repo_with_origin org https://github.com/roomler/roomler-ai.git)
org_ssh=$(repo_with_origin org-ssh git@github.com:roomler/roomler-ai.git)
unlisted=$(repo_with_origin unlisted https://github.com/an-owner-nobody-listed/x.git)
[ -n "$org" ] && [ -n "$org_ssh" ] && [ -n "$unlisted" ] || bad "could not make the repositories of section 8"

for c in "${WRITES[@]}"; do
  in_repo "$org"     "$tmp/right" "$c" || bad "org repo, the account that writes there: write was blocked -> $c"
  in_repo "$org_ssh" "$tmp/right" "$c" || bad "org repo over ssh, the account that writes there: write was blocked -> $c"
  # ⚠️ POSITIVE CONTROL. Section 3b names ONE account. It does not open the
  # organisation's repositories to whoever happens to be signed in, and this
  # is the line that goes red if it ever does.
  in_repo "$org" "$tmp/wrong" "$c" && bad "org repo, WRONG account: write was ALLOWED -> $c"
  # ...and it names ONE organisation. An owner nobody listed keeps its own
  # name, so the account that may write to `roomler` may not write there.
  in_repo "$unlisted" "$tmp/right" "$c" && bad "an owner that is not listed: write was ALLOWED -> $c"
done
for c in "${READS[@]}"; do
  in_repo "$org" "$tmp/wrong" "$c" || bad "org repo, WRONG account: read was blocked -> $c"
done

# The refusal must name an account somebody can switch to. `gh auth switch
# --user roomler` is advice nobody can follow.
out=$(printf '{"tool_name":"Bash","tool_input":{"command":"gh pr merge 5"}}' \
        | CLAUDE_PROJECT_DIR="$org" GH_CONFIG_DIR="$tmp/wrong" bash "$HOOK" 2>&1 >/dev/null)
case "$out" in (*"--user gjovanov"*) :;; (*) bad "org repo: the refusal does not name the account to switch to";; esac
case "$out" in (*"'roomler'"*) :;; (*) bad "org repo: the refusal does not say which owner the account writes for";; esac

if [ "$fail" -eq 0 ]; then echo "gh-account-guard selftest: ok"; else
  echo "gh-account-guard selftest: FAILED"; fi
exit "$fail"

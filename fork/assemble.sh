#!/usr/bin/env bash
#
# fork/assemble.sh — upstream tag -> generated `main` candidate, in one pass.
#
#   assemble.sh --tag rust-vX.Y.Z [--base rust-vA.B.C] [--delta <ref>]
#               [--worktree <dir>] [--agent "<cmd>"] [--skip-heavy] [--reassemble]
#
# The series is rebased FIRST, onto the pristine tag, and the generated passes
# run second. Substituting before rebasing would rewrite the context lines every
# series hunk anchors on — mass conflicts, and every manifest change would shift
# the conflict text so no rerere record ever converges.
#
#   0. fetch upstream tags into refs/upstream/tags/*   (never local tags)
#   1. restore the rerere cache from the orphan branch rerere-cache
#   2. worktree: branch sync-delta/<tag> = delta; rebase --onto TAG BASE
#   3. generated passes: relocate workflows, substitutions, cargo fmt,
#      version/lock, schema regen [heavy], snapshot regen [heavy], fork/UPSTREAM
#   4. write-tree (the series branch never takes the generated passes); then
#      M = commit-tree TREE -p prev-main -p TAG^{commit}
#      written to refs/heads/sync/<tag>   (--reassemble: single parent)
#   5. snapshot the rerere cache back out
#
# Exit codes:
#   0  clean — refs/heads/sync/<tag> points at the merge candidate
#   2  unresolved rebase conflicts (state left in the worktree for a human;
#      an agent violation aborts the rebase instead — its edits are untrusted)
#   3  generated-pass failure (substitution check/audit, fmt, lock, schema,
#      snapshots) — worktree kept for inspection
#   4  precondition failure — nothing was touched
#
# This script NEVER pushes and never moves refs/heads/{main,delta}; the only
# refs it writes are sync-delta/<tag>, sync/<tag> and rerere-cache. Pushing is
# the sync workflow's job, through safe_push() only.
#
# On success the assembly worktree is removed (set WORKTREE_KEEP=1 to inspect
# it in place instead); on failure it is always kept.
#
# Assembly is reproducible: two runs over the same tag and series produce the
# same tree, with `assembled_at` the single deliberate exception. Set
# ORE_ASSEMBLED_AT to the first run's stamp and the second run's tree hash is
# identical -- which is how I-TREE proves the generated passes carry no other
# hidden nondeterminism (timestamps, ordering, temp paths).

set -euo pipefail

FORK_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$FORK_DIR/.." && pwd)"
# shellcheck source=lib.sh
. "$FORK_DIR/lib.sh"

BOT_NAME="ore-sync[bot]"
BOT_EMAIL="ore-sync[bot]@users.noreply.github.com"
# rerere is enabled per-invocation, never via global config, so read-only
# clones are unaffected and CI needs no setup step. gc.auto=0 prevents a
# mid-run gc from pruning fresh rr-cache entries before the snapshot.
# Config for the rebase and every `--continue` under it. commit.gpgsign is
# forced OFF: the series is re-created wholesale by every sync, on a runner with
# no signing key, so a signature here is discarded at the next sync anyway. What
# it DID do was break local assembly outright -- with 1Password locked, git
# could not sign, `rebase` reported "failed to write commit object", rescheduled
# the todo and wedged at commit 1 with staged changes, which reads like a
# conflict and is not one. Provenance is carried by the signed release TAG, not
# by a commit that will be rewritten tomorrow.
RERERE_CFG=(-c rerere.enabled=true -c rerere.autoupdate=true -c gc.auto=0 -c commit.gpgsign=false)
AGENT_MAX_STOPS=25
AGENT_MAX_SECONDS=3600

usage() {
  sed -n '2,12p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

fail_pre() { printf '\033[31mprecondition:\033[0m %s\n' "$*" >&2; exit 4; }
fail_pass() { printf '\033[31mpass failed:\033[0m %s\n' "$*" >&2; keep_state_hint; exit 3; }
fail_conflict() { printf '\033[31mconflict:\033[0m %s\n' "$*" >&2; keep_state_hint; exit 2; }
keep_state_hint() {
  [[ -n "${WORKTREE:-}" && -d "${WORKTREE:-/nonexistent}" ]] \
    && printf 'state kept in %s (remove with: git worktree remove --force %q; git branch -D %q)\n' \
         "$WORKTREE" "$WORKTREE" "sync-delta/$TAG" >&2 || true
}

# ---------------------------------------------------------------- arguments

TAG="" BASE="" DELTA="refs/heads/delta" WORKTREE="" AGENT_CMD="" SKIP_HEAVY=0 REASSEMBLE=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --tag)        TAG="${2:?--tag needs a value}"; shift 2 ;;
    --base)       BASE="${2:?--base needs a value}"; shift 2 ;;
    --delta)      DELTA="${2:?--delta needs a value}"; shift 2 ;;
    --worktree)   WORKTREE="${2:?--worktree needs a value}"; shift 2 ;;
    --agent)      AGENT_CMD="${2:?--agent needs a value}"; shift 2 ;;
    --skip-heavy) SKIP_HEAVY=1; shift ;;
    --reassemble) REASSEMBLE=1; shift ;;
    -h|--help)    usage; exit 0 ;;
    *)            usage >&2; fail_pre "unknown argument '$1'" ;;
  esac
done

# --------------------------------------------------------------- preconditions

cd "$REPO_ROOT"
[[ -n "$TAG" ]] || { usage >&2; fail_pre "--tag is required"; }
[[ "$TAG" =~ $ORE_STABLE_TAG_RE ]] \
  || fail_pre "'$TAG' is not a stable tag (grammar: rust-vX.Y.Z; alphas/betas are never a base)"
# Subshell: the helper die()s with exit 1; preconditions must exit 4.
( require_clean_tree "$REPO_ROOT" ) || fail_pre "dirty working tree"

# Upstream tags are fetched into a NON-TAG namespace so no upstream-named tag
# ref ever exists locally: even a reflexive `git push --tags` then has nothing
# upstream-shaped to push (layer 1 of the tag defence, see fork/lib.sh).
# Offline is tolerated when the refs already resolve from a previous fetch.
if git remote get-url upstream >/dev/null 2>&1; then
  git fetch --no-tags upstream '+refs/tags/rust-v*:refs/upstream/tags/rust-v*' 2>/dev/null \
    || warn "fetch from upstream failed; falling back to already-local refs"
else
  warn "no 'upstream' remote configured; using already-local refs"
fi

TAG_REF=$(resolve_upstream_tag "$TAG") || fail_pre "tag '$TAG' not found (refs/upstream/tags/ or refs/tags/)"
TAG_COMMIT=$(peel_tag "$TAG_REF") || fail_pre "cannot peel $TAG_REF"

git rev-parse --verify --quiet "$DELTA" >/dev/null || fail_pre "delta ref '$DELTA' does not exist"

if [[ -z "$BASE" ]]; then
  # The authoritative base is what main was last assembled from; fall back to
  # the delta copy (a tracked placeholder, stale-ok) before origin/main exists.
  for src in refs/remotes/origin/main "$DELTA"; do
    BASE=$(git show "$src:fork/UPSTREAM" 2>/dev/null | sed -n 's/^tag = "\(.*\)"$/\1/p') && [[ -n "$BASE" ]] && break
  done
  [[ -n "$BASE" ]] || fail_pre "cannot derive --base from fork/UPSTREAM on origin/main or '$DELTA'"
fi
[[ "$BASE" =~ $ORE_STABLE_TAG_RE ]] || fail_pre "base '$BASE' is not a stable tag"
BASE_REF=$(resolve_upstream_tag "$BASE") || fail_pre "base tag '$BASE' not found"
BASE_COMMIT=$(peel_tag "$BASE_REF") || fail_pre "cannot peel $BASE_REF"

git merge-base --is-ancestor "$BASE_COMMIT" "$DELTA" \
  || fail_pre "base $BASE ($BASE_COMMIT) is not an ancestor of '$DELTA' — fork/UPSTREAM and the series disagree"

PREV=$(git rev-parse --verify --quiet refs/remotes/origin/main \
       || git rev-parse --verify --quiet refs/heads/main \
       || true)

if [[ "$TAG" == "$BASE" && "$REASSEMBLE" -eq 0 && -n "$PREV" ]]; then
  fail_pre "--tag equals the current base; a fork-side regeneration needs --reassemble"
fi
if [[ "$REASSEMBLE" -eq 1 && "$TAG" != "$BASE" ]]; then
  fail_pre "--reassemble regenerates the SAME base (--tag $TAG != base $BASE); drop the flag to sync forward"
fi

# The previous generated main: origin/main once the fork is pushed, the local
# branch during bootstrap. Resolved up front so --reassemble can fail fast.
# Bootstrap: with no generated main yet, assembling the current base IS the first
# main (human checklist item 7 pushes delta and this candidate together). Nothing
# to re-generate from, so --reassemble is neither needed nor accepted.
[[ "$REASSEMBLE" -eq 1 && -z "$PREV" ]] \
  && fail_pre "--reassemble needs an existing main to re-generate from; drop it to bootstrap the first main"

# A stale `main` left tracking upstream is the failure this catches: parenting a
# candidate onto upstream/main makes upstream commits reachable as if the fork
# had generated them, and the merge-shape check only notices afterwards.
if [[ -n "$PREV" ]] && ! git cat-file -e "$PREV:fork/UPSTREAM" 2>/dev/null; then
  fail_pre "main ($PREV) carries no fork/UPSTREAM — it is not a generated ore main. Delete or repoint it before assembling."
fi

# The series must be lintable before we invest in a rebase.
"$FORK_DIR/lint-series.sh" --base "$BASE_REF" --head "$DELTA" || fail_pre "series lint failed on '$DELTA'"

[[ -n "$WORKTREE" ]] || WORKTREE="$(mktemp -d)/assembly"
[[ -e "$WORKTREE" && -n "$(ls -A "$WORKTREE" 2>/dev/null)" ]] \
  && fail_pre "worktree '$WORKTREE' exists and is not empty"
git rev-parse --verify --quiet "refs/heads/sync-delta/$TAG" >/dev/null \
  && fail_pre "branch sync-delta/$TAG already exists (delete it to re-run: git branch -D sync-delta/$TAG)"

OUT_DIR="$(dirname "$WORKTREE")/assembly-out"
mkdir -p "$OUT_DIR"
APPLY_LOG="$OUT_DIR/apply-log.md"
PASSES_LOG="$OUT_DIR/passes.md"
: >"$APPLY_LOG"; : >"$PASSES_LOG"

TOOLCHAIN=$(sed -n 's/^channel = "\(.*\)"$/\1/p' codex-rs/rust-toolchain.toml)
[[ -n "$TOOLCHAIN" ]] || fail_pre "cannot read the pinned toolchain from codex-rs/rust-toolchain.toml"

info "assemble: $BASE ($BASE_COMMIT) -> $TAG ($TAG_COMMIT)"
info "worktree: $WORKTREE  reports: $OUT_DIR"

# ------------------------------------------------------- 1. rerere restore

# The rr-cache lives in the COMMON git dir (shared across worktrees), and its
# authoritative copy is the orphan branch `rerere-cache` — durable, auditable
# (`git log rerere-cache` shows which sync learned which resolution), and never
# part of any assembled tree.
COMMON_DIR=$(git rev-parse --path-format=absolute --git-common-dir)
RR_CACHE="$COMMON_DIR/rr-cache"
restore_rerere() {
  local ref=""
  if git rev-parse --verify --quiet refs/heads/rerere-cache >/dev/null; then
    ref=refs/heads/rerere-cache
  elif git rev-parse --verify --quiet refs/remotes/origin/rerere-cache >/dev/null; then
    ref=refs/remotes/origin/rerere-cache
  fi
  [[ -n "$ref" ]] || { info "rerere: no cache branch yet (first sync learns from scratch)"; return 0; }
  mkdir -p "$RR_CACHE"
  git archive "$ref" | tar -x -C "$RR_CACHE"
  info "rerere: restored cache from $ref"
}
restore_rerere

# A learned resolution is worth keeping even if a later pass fails, so this is
# invoked from every exit path after the rebase.
snapshot_rerere() {
  [[ -d "$RR_CACHE" && -n "$(ls -A "$RR_CACHE" 2>/dev/null)" ]] || return 0
  local tmpidx tree parent prev_tree new
  # The scratch index path must NOT exist yet: git rejects an existing empty
  # file as a corrupt index.
  tmpidx="$(mktemp -d)/index"
  ( cd "$RR_CACHE" \
    && GIT_INDEX_FILE="$tmpidx" git --git-dir="$COMMON_DIR" --work-tree="$RR_CACHE" add -A ) || return 0
  tree=$(GIT_INDEX_FILE="$tmpidx" git --git-dir="$COMMON_DIR" write-tree)
  rm -rf "$(dirname "$tmpidx")"
  parent=$(git rev-parse --verify --quiet refs/heads/rerere-cache || true)
  if [[ -n "$parent" ]]; then
    prev_tree=$(git rev-parse "$parent^{tree}")
    [[ "$tree" == "$prev_tree" ]] && return 0
  fi
  new=$(GIT_AUTHOR_NAME="$BOT_NAME" GIT_AUTHOR_EMAIL="$BOT_EMAIL" \
        GIT_COMMITTER_NAME="$BOT_NAME" GIT_COMMITTER_EMAIL="$BOT_EMAIL" \
        git commit-tree "$tree" ${parent:+-p "$parent"} -m "rerere: after $BASE -> $TAG")
  git update-ref refs/heads/rerere-cache "$new"
  info "rerere: snapshot -> refs/heads/rerere-cache ($new)"
}

# ------------------------------------------------------- 2. rebase the series

git worktree add -b "sync-delta/$TAG" "$WORKTREE" "$DELTA" >/dev/null
wt() { git -C "$WORKTREE" "$@"; }

# Slugs before the rebase — compared after to surface commits --empty=drop
# removed (upstream absorbed them, or shipped a colliding different fix; the
# reviewer decides which via the Invariant trailer).
slugs_of() { git log --format='%(trailers:key=Fork-Patch,valueonly)' "$1..$2" | sed '/^$/d' | sort; }
SLUGS_BEFORE=$(slugs_of "$BASE_COMMIT" "$DELTA")

{
  echo "# apply-log: $BASE -> $TAG"
  echo
  echo '```'
} >>"$APPLY_LOG"

set +e
wt "${RERERE_CFG[@]}" rebase --onto "$TAG_COMMIT" "$BASE_COMMIT" \
  --empty=drop --no-fork-point >>"$APPLY_LOG" 2>&1
REBASE_RC=$?
set -e

# ----------------------------------------------------------- 2b. agent loop
# The agent is untrusted: it sees only the conflicted files, the wrapper does
# all staging and continuing, and any out-of-scope edit aborts the whole rebase
# (throwing away everything the agent wrote). Contract: $AGENT_CMD is run with
# cwd = worktree, the conflicted paths on stdin (one per line), and the stopped
# commit's full message (intent trailers included) in ORE_STOPPED_COMMIT_MSG.
# The agent command runs with cwd set to the rebase WORKTREE, where fork tooling
# exists only once the commit that adds it has been replayed. agent-resolve.sh
# arrives at series commit 35; the rust-v0.154.0 conflict stopped at 15, so
# `--agent fork/agent-resolve.sh` resolved to nothing:
#
#     fork/assemble.sh: line 301: fork/agent-resolve.sh: No such file or directory
#
# Every conflict before commit 35 was therefore unreachable by the agent -- which
# is most of them, and it had never been noticed because nothing had ever passed
# --agent in CI. The wrapper is tooling belonging to the checkout doing the
# assembling, not content of the tree being assembled, so resolve it here.
if [[ -n "$AGENT_CMD" ]]; then
  read -r _agent_bin _agent_rest <<<"$AGENT_CMD"
  if [[ "$_agent_bin" != /* && -e "$REPO_ROOT/$_agent_bin" ]]; then
    AGENT_CMD="$REPO_ROOT/$_agent_bin${_agent_rest:+ $_agent_rest}"
    info "agent: $AGENT_CMD"
  fi
fi

AGENT_USED=0
agent_loop() {
  local stops=0 deadline=$(( $(date +%s) + AGENT_MAX_SECONDS ))
  local conflicted stopped pre post bad head_before
  while [[ -d "$(wt rev-parse --git-path rebase-merge)" ]]; do
    conflicted=$(wt diff --name-only --diff-filter=U)
    if [[ -z "$conflicted" ]]; then
      # rerere.autoupdate already staged a fully-remembered resolution.
      #
      # A non-zero exit here is NOT failure. `rebase --continue` commits the
      # resolved commit, carries on, and exits non-zero the moment it stops at
      # the NEXT conflict -- which the next iteration of this loop is what
      # handles. Treating it as fatal meant the cache could only ever clear the
      # FIRST conflict of a run: rust-v0.153.0 had four, every one of them
      # remembered, and the sync still failed at exit 2 on the second.
      #
      # Progress is the real signal, so measure it: HEAD advancing means a
      # commit landed, and fresh unmerged paths mean there is work to hand the
      # agent. Neither means the rebase is wedged, and only then is it fatal --
      # which also keeps this loop from spinning.
      head_before=$(wt rev-parse HEAD)
      GIT_EDITOR=true wt "${RERERE_CFG[@]}" rebase --continue >>"$APPLY_LOG" 2>&1 || true
      if [[ "$(wt rev-parse HEAD)" == "$head_before" \
            && -z "$(wt diff --name-only --diff-filter=U)" \
            && -d "$(wt rev-parse --git-path rebase-merge)" ]]; then
        return 1
      fi
      continue
    fi
    [[ -n "$AGENT_CMD" ]] || return 1
    AGENT_USED=1
    stops=$((stops + 1))
    if [[ "$stops" -gt "$AGENT_MAX_STOPS" || "$(date +%s)" -gt "$deadline" ]]; then
      echo "agent: bounds exceeded ($stops stops)" >>"$APPLY_LOG"
      wt rebase --abort
      return 2
    fi
    stopped=$(wt rev-parse REBASE_HEAD)
    echo "agent: stop $stops at $(wt log -1 --format='%h %s' "$stopped")" >>"$APPLY_LOG"
    pre=$(wt status --porcelain=v1 | sort)
    if ! ( cd "$WORKTREE" \
        && ORE_STOPPED_COMMIT_MSG="$(git log -1 --format=%B "$stopped")" \
           $AGENT_CMD <<<"$conflicted" ) >>"$APPLY_LOG" 2>&1; then
      echo "agent: command failed" >>"$APPLY_LOG"
      wt rebase --abort
      return 2
    fi
    post=$(wt status --porcelain=v1 | sort)
    # Enforcement: every path the agent changed must have been conflicted.
    bad=$(comm -13 <(printf '%s\n' "$pre") <(printf '%s\n' "$post") | cut -c4- \
          | grep -vxF -f <(printf '%s\n' "$conflicted") || true)
    if [[ -n "$bad" ]]; then
      printf 'agent: touched out-of-scope paths:\n%s\n' "$bad" >>"$APPLY_LOG"
      wt rebase --abort
      return 2
    fi
    # No `| grep -q`: it exits on the first match and SIGPIPEs the producer, and
    # under pipefail that 141 makes this condition read FALSE -- "no markers
    # remain" -- which is the wrong way for a contract check on untrusted output
    # to fail. Test the captured text instead.
    if [[ -n "$( cd "$WORKTREE" && grep -l '^<<<<<<<' $conflicted 2>/dev/null )" ]]; then
      echo "agent: conflict markers remain" >>"$APPLY_LOG"
      wt rebase --abort
      return 2
    fi
    ( cd "$WORKTREE" && git add -- $conflicted )
    if [[ -n "$(wt "${RERERE_CFG[@]}" rerere remaining)" ]]; then
      echo "agent: rerere still reports unresolved paths" >>"$APPLY_LOG"
      wt rebase --abort
      return 2
    fi
    echo "agent: resolved $(wc -l <<<"$conflicted" | tr -d ' ') file(s), continuing" >>"$APPLY_LOG"
    # Same trap as the rerere branch above, and it was fixed there and not here:
    # `rebase --continue` commits the resolved stop, carries on, and exits
    # NON-ZERO the moment it stops at the next conflict. Treating that as failure
    # capped the agent at exactly one conflict per run -- rust-v0.154.0 resolved
    # its first stop cleanly, hit a second in the same file at commit 17, and the
    # loop returned "rebase stopped on conflicts" as though the agent had never
    # worked. Measure progress instead: HEAD advancing means a commit landed and
    # fresh unmerged paths mean there is another stop to hand over. Only the
    # absence of both, with the rebase still open, is genuinely wedged.
    head_before=$(wt rev-parse HEAD)
    GIT_EDITOR=true wt "${RERERE_CFG[@]}" rebase --continue >>"$APPLY_LOG" 2>&1 || true
    if [[ "$(wt rev-parse HEAD)" == "$head_before" \
          && -z "$(wt diff --name-only --diff-filter=U)" \
          && -d "$(wt rev-parse --git-path rebase-merge)" ]]; then
      return 1
    fi
  done
  return 0
}

AGENT_RESOLVED=0
if [[ "$REBASE_RC" -ne 0 ]]; then
  set +e
  agent_loop
  loop_rc=$?
  set -e
  echo '```' >>"$APPLY_LOG"
  snapshot_rerere
  case "$loop_rc" in
    0) AGENT_RESOLVED=$AGENT_USED ;;  # rerere-only continuations are not agent work
    2) fail_conflict "agent violated its contract or exceeded bounds; rebase aborted (see $APPLY_LOG)" ;;
    *) fail_conflict "rebase stopped on conflicts; resolve in $WORKTREE then re-run, or pass --agent (see $APPLY_LOG)" ;;
  esac
else
  echo '```' >>"$APPLY_LOG"
fi

# ------------------------------------------- 2b. record the base on the series
# delta has to name the tag it is actually rebased onto: lint-series.sh and this
# script both read fork/UPSTREAM at HEAD to find the base, and a stale one makes
# lint-series compute a base that is not an ancestor of HEAD and refuse to run
# at all.
#
# Pass 3g writes this same file again with assembled_at and series_head filled
# in. That copy is main's, and the static suite keys on it: tree_is_assembled()
# is `bool(assembled_at)`, so a non-empty value flips every check into
# on-main-proof mode. This copy is delta's, so both fields stay empty -- the
# shape delta has always carried.
#
# Amended when the series tip already is this commit, never stacked, or every
# sync would leave another one behind.
BASE_RECORD_SLUG="series-records-its-own-base-tag"

# The amend below only sees the TIP, and after a rebase onto a new tag the old
# record is not there: it sits wherever the previous run put it, with the
# series' own commits stacked on top. So the amend misses, the fresh commit is
# added anyway, and the series carries two commits with this slug -- which
# lint-series rejects as non-unique, stopping the very sync that produced it.
# Found by rust-v0.150.0, the first sync to advance the base since this section
# was written.
#
# The record is regenerated from $TAG every run, so an older one carries nothing
# worth keeping and is dropped rather than reconciled. The replay is
# conflict-free because no series commit after it touches fork/UPSTREAM.
_stale=""
while read -r _c; do
  [[ -n "$_c" ]] || continue
  if [[ "$(wt log -1 --format='%(trailers:key=Fork-Patch,valueonly)' "$_c" | tr -d '[:space:]')" == "$BASE_RECORD_SLUG" ]]; then
    _stale="$_c"
  fi
done < <(wt log --format='%H' "$TAG_COMMIT..HEAD")
if [[ -n "$_stale" && "$_stale" != "$(wt rev-parse HEAD)" ]]; then
  # gpgsign off for the same reason as the main rebase: this replays series
  # commits, and with a locked signing agent git cannot write them --
  # "could not drop the stale base record" is what a signing failure looks like
  # from here. CI never sees it, having no key; every local assembly does.
  wt -c commit.gpgsign=false rebase --onto "${_stale}^" "$_stale" >>"$APPLY_LOG" 2>&1 \
    || fail_pass "could not drop the stale base record $(wt rev-parse --short "$_stale")"
  info "dropped the stale base record $(wt rev-parse --short "$_stale")"
fi

_tag_object=$(git rev-parse "$TAG_REF")
_tag_date=$(git for-each-ref --format='%(taggerdate:iso-strict)' "$TAG_REF")
cat >"$WORKTREE/fork/UPSTREAM" <<EOF
# GENERATED by fork/assemble.sh — authoritative on 'main'; a tracked placeholder on 'delta'.
# On delta this may lag the true base between syncs; assemble rewrites it.
tag = "$TAG"
commit = "$TAG_COMMIT"
tag_object = "$_tag_object"
tag_date = "$_tag_date"
assembled_at = ""
series_head = ""
EOF
wt add fork/UPSTREAM
_tip_slug=$(wt log -1 --format='%(trailers:key=Fork-Patch,valueonly)' | tr -d '[:space:]')
if wt diff --cached --quiet HEAD; then
  info "series already records $TAG as its base"
elif [[ "$_tip_slug" == "$BASE_RECORD_SLUG" ]]; then
  wt -c "user.name=$BOT_NAME" -c "user.email=$BOT_EMAIL" -c commit.gpgsign=false \
    commit --quiet --amend --no-edit
  info "series base record amended to $TAG"
else
  wt -c "user.name=$BOT_NAME" -c "user.email=$BOT_EMAIL" -c commit.gpgsign=false \
    commit --quiet -F - <<EOF
fork: record $TAG as the series base

Written by fork/assemble.sh after the rebase. delta must name the tag its
commits are actually sitting on, because lint-series.sh and assemble.sh both
resolve the base by reading this file at HEAD.

assembled_at and series_head are deliberately empty here: they are what
tree_is_assembled() reads to tell main from delta, and only the generated pass
on main fills them in.

Fork-Patch: $BASE_RECORD_SLUG
Purpose: Keep delta's recorded base honest across a rebase.
Invariant: fork/UPSTREAM at delta names the tag the series is rebased onto, with assembled_at empty.
Verify: fork/lint-series.sh runs without a base error; fork/verify/version_check.py reports scheme C against this tag.
EOF
  info "series now records $TAG as its base"
fi

# fork/VERSION must track the base minor -- scheme C is 1.{upstream_minor}.{ore
# patch} -- and on a base advance that is DERIVED, not decided: the minor has no
# freedom, only the patch does. Pass 3d writes it into the assembled tree, which
# left the series behind: after the rust-v0.150.1 sync, delta said 1.149.1 while
# its own fork/UPSTREAM said rust-v0.150.1, and both the scheme-C guard and
# fork_version_is_scheme_c_and_tracks_the_upstream_minor went red on the push
# that landed it. main was never wrong; the series just had no commit saying so.
#
# Writing it here, as a series commit next to the base record it belongs with,
# means the two move together or not at all.
#
# BOTH halves of the version are derived, and the second half was learned the
# expensive way. A base advance that moves only upstream's PATCH leaves the minor
# alone, so the guard below saw 153 == 153 and correctly did nothing -- three
# times running, at rust-v0.153.{0,1,2}. Each time that shipped a tree under a
# version already published from a DIFFERENT tree, and nothing caught it:
# version_check asserts minor(fork/VERSION) == minor(UPSTREAM.tag), which holds
# either way. It was found by a human following a runbook step, three times.
#
# The signal was always here. `$TAG != $BASE` means the tree changed, and a tree
# that changed needs a version that changed; which half moves is arithmetic, not
# judgement. --reassemble is the one case that must NOT bump: it regenerates the
# same base (it refuses to run otherwise), so the operator has already decided
# what the version is and assemble must not decide again.
#
# A non-numeric patch (the 1.149.0-alpha.N line) is left alone deliberately --
# incrementing a prerelease is a decision about the prerelease, not about the
# base -- which keeps this strictly additive to the behaviour it replaces.
_upstream_minor=$(sed -E 's/^rust-v[0-9]+\.([0-9]+)\.[0-9]+$/\1/' <<<"$TAG")
_series_version=$(tr -d '[:space:]' <"$WORKTREE/fork/VERSION")
_series_minor=$(cut -d. -f2 <<<"$_series_version")
_series_patch=$(cut -d. -f3 <<<"$_series_version")
_new_version="" _version_reason=""
if [[ "$_series_minor" != "$_upstream_minor" ]]; then
  _new_version="1.$_upstream_minor.0"
  _version_reason="the minor follows the base, so advancing to $TAG forces it"
elif [[ "$TAG" != "$BASE" && "$_series_patch" =~ ^[0-9]+$ ]]; then
  _new_version="1.$_upstream_minor.$((_series_patch + 1))"
  _version_reason="the base moved $BASE -> $TAG without moving the minor, so the ore patch is what separates the two trees"
fi
if [[ -n "$_new_version" ]]; then
  printf '%s\n' "$_new_version" >"$WORKTREE/fork/VERSION"
  wt add fork/VERSION
  wt -c "user.name=$BOT_NAME" -c "user.email=$BOT_EMAIL" -c commit.gpgsign=false \
    commit --quiet -F - <<EOF
release: $_new_version

Written by fork/assemble.sh alongside the base record: $_version_reason.

The assembled tree gets this from the version pass either way. This commit is
what stops the SERIES disagreeing with what ships -- the case that turned delta
red immediately after the rust-v0.150.1 sync landed.

Fork-Patch: release-${_new_version//./-}
Purpose: Keep fork/VERSION on the series tracking the base it is rebased onto.
Invariant: two trees never ship under one ore version, and minor(fork/VERSION) equals the minor of the base tag in fork/UPSTREAM.
Verify: fork/verify/version_check.py --root <series checkout> reports scheme C clean.
EOF
  info "version: series now records $_new_version"
fi

SERIES_HEAD=$(wt rev-parse HEAD)
SLUGS_AFTER=$(slugs_of "$TAG_COMMIT" "$SERIES_HEAD")
DROPPED=$(comm -23 <(printf '%s\n' "$SLUGS_BEFORE") <(printf '%s\n' "$SLUGS_AFTER") | sed '/^$/d' || true)
{
  echo
  echo "## series: $(git rev-list --count "$TAG_COMMIT..$SERIES_HEAD") commit(s) on $TAG"
  git log --reverse --format='- %h %s' "$TAG_COMMIT..$SERIES_HEAD"
  if [[ -n "$DROPPED" ]]; then
    echo
    echo "## DROPPED (empty after rebase) — label PR series-retired, reviewer confirms the Invariant still holds:"
    printf '%s\n' "$DROPPED" | sed 's/^/- /'
  fi
  [[ "$AGENT_RESOLVED" -eq 1 ]] && { echo; echo "## conflicts were agent-resolved — label PR agent-resolved"; }
  echo
  echo "## range-diff vs previous series"
  echo '```'
  # `|| true` because `head` closing the pipe sends SIGPIPE to range-diff, and
  # under `set -o pipefail` that is exit 141 -- fatal, from a REPORT line that
  # produces no artifact. Dormant until the diff exceeded 200 lines, which
  # rust-v0.153.0 did at 205 commits, killing the run after the version step and
  # before a single generated pass. The report is convenience; it must never be
  # able to fail an assembly.
  git range-diff "$BASE_COMMIT..$DELTA" "$TAG_COMMIT..$SERIES_HEAD" 2>&1 | head -200 || true
  echo '```'
} >>"$APPLY_LOG"
# Review convenience only — the branch is the source of truth, never patch files.
git format-patch --stdout "$TAG_COMMIT..$SERIES_HEAD" >"$OUT_DIR/series.patch"

# ------------------------------------------------------- 3. generated passes

# Every pass builds the ASSEMBLED tree, so it must use the toolchain that tree
# pins. The one read above is the caller's checkout -- delta, still on the old
# base -- and an upstream toolchain bump between the two tags then fails the
# build on APIs the older compiler lacks (rust-v0.177.0 needs 1.99.1's
# VecDeque::retain_back; delta at rust-v0.161.0 pins 1.95.0).
_wt_toolchain=$(sed -n 's/^channel = "\(.*\)"$/\1/p' "$WORKTREE/codex-rs/rust-toolchain.toml")
if [[ -n "$_wt_toolchain" && "$_wt_toolchain" != "$TOOLCHAIN" ]]; then
  info "toolchain: the assembled tree pins $_wt_toolchain (caller pins $TOOLCHAIN)"
  TOOLCHAIN=$_wt_toolchain
fi
if ! rustup run "$TOOLCHAIN" rustc --version >/dev/null 2>&1; then
  rustup toolchain install "$TOOLCHAIN" --profile minimal --component rustfmt,clippy \
    || fail_pass "toolchain: cannot install the assembled tree's toolchain $TOOLCHAIN"
fi

# Each pass opens a header, appends its own stdout under it, and closes with
# the tree delta it produced (staged snapshots compared, so untracked and
# renamed files are included and passes don't blur together).
PREV_TREE=$(wt rev-parse 'HEAD^{tree}')
begin_pass() { echo "### $1" >>"$PASSES_LOG"; }
end_pass() {
  local tree
  wt add -A
  tree=$(wt write-tree)
  {
    if [[ "$tree" == "$PREV_TREE" ]]; then
      echo "(no tree changes)"
    else
      git diff --stat "$PREV_TREE" "$tree" | tail -100
    fi
    echo
  } >>"$PASSES_LOG"
  PREV_TREE="$tree"
}

# --- 3a. workflow relocation (deterministic rebuild; deny-by-default) --------
# Run the WORKTREE's own copy: the tool version that ships in the tree it
# produces, so a --check re-run inside that tree is self-contained.
begin_pass "relocate workflows"
python3 "$WORKTREE/fork/relocate_workflows.py" --root "$WORKTREE" \
  --allow "$WORKTREE/fork/workflows.allow" >>"$PASSES_LOG" 2>&1 \
  || fail_pass "workflow relocation (see $PASSES_LOG)"
end_pass

# --- 3b. substitutions: apply, then prove idempotence, then leak-scan --------
begin_pass "substitutions"
python3 "$WORKTREE/fork/substitute.py" --root "$WORKTREE" \
  --manifest "$WORKTREE/fork/substitutions.yaml" --apply >>"$PASSES_LOG" 2>&1 \
  || fail_pass "substitute --apply (stale rules? see $PASSES_LOG)"
python3 "$WORKTREE/fork/substitute.py" --root "$WORKTREE" \
  --manifest "$WORKTREE/fork/substitutions.yaml" --check >>"$PASSES_LOG" 2>&1 \
  || fail_pass "substitute --check: applying twice would still change the tree"
python3 "$WORKTREE/fork/substitute.py" --root "$WORKTREE" \
  --manifest "$WORKTREE/fork/substitutions.yaml" --audit >>"$PASSES_LOG" 2>&1 \
  || fail_pass "substitute --audit: brand leaks outside the allowlist"
end_pass

# --- 3c. cargo fmt -----------------------------------------------------------
# Literal-length changes can reflow lines; running fmt here keeps the assembled
# main clean under upstream's own `just fmt-check` so ore-ci keeps that check.
# rustfmt is pinned by rust-toolchain.toml, so the output is deterministic.
begin_pass "cargo fmt"
fmt_out=$(mktemp)
( cd "$WORKTREE/codex-rs" && cargo "+$TOOLCHAIN" fmt -- --config imports_granularity=Item ) \
  >"$fmt_out" 2>&1 || { cat "$fmt_out" >>"$PASSES_LOG"; fail_pass "cargo fmt"; }
# rustfmt.toml itself documents this stable-channel warning as ignorable.
grep -v "can't set \`imports_granularity = Item\`" "$fmt_out" >>"$PASSES_LOG" || true
rm -f "$fmt_out"
end_pass

# --- 3c2. ruff format --------------------------------------------------------
# The same reasoning as cargo fmt, for the other language the substitutions
# reach. This was missing, and the first ore-ci run on a generated main caught
# it: rewriting URLs and names in scripts/**.py reflows lines, and three files
# landed on main that `just fmt-check` then rejected.
#
# Scoped to scripts/ because that is the only Python the manifest touches --
# sdk/** is in the manifest's skip_paths -- and it uses the exact invocation
# scripts/format.py uses for that group, so the two cannot drift apart.
begin_pass "ruff format"
command -v uv >/dev/null \
  || fail_pass "ruff format: uv is not installed, so the assembled tree cannot be proven fmt-clean"
ruff_out=$(mktemp)
( cd "$WORKTREE" && uv run --frozen --project scripts ruff format scripts ) \
  >"$ruff_out" 2>&1 || { cat "$ruff_out" >>"$PASSES_LOG"; rm -f "$ruff_out"; fail_pass "ruff format"; }
cat "$ruff_out" >>"$PASSES_LOG"
rm -f "$ruff_out"
end_pass

# --- 3d. scheme-C version + lock regeneration --------------------------------
# fork/VERSION is the single source: 1.{upstream_minor}.{ore_patch}. On a new
# base the minor auto-derives and the patch resets; respins bump the patch by
# hand (a delta edit + --reassemble). The workspace version is written from it
# because CARGO_PKG_VERSION is wire-visible and `ore --version` line 1 must be
# exactly `ore <CARGO_PKG_VERSION>`.
begin_pass "version + lock"
UPSTREAM_MINOR=$(sed -E 's/^rust-v[0-9]+\.([0-9]+)\.[0-9]+$/\1/' <<<"$TAG")
FORK_VERSION=$(tr -d '[:space:]' <"$WORKTREE/fork/VERSION")
FORK_MINOR=$(cut -d. -f2 <<<"$FORK_VERSION")
if [[ "$FORK_MINOR" != "$UPSTREAM_MINOR" ]]; then
  FORK_VERSION="1.$UPSTREAM_MINOR.0"
  printf '%s\n' "$FORK_VERSION" >"$WORKTREE/fork/VERSION"
  info "version: new base minor -> fork/VERSION = $FORK_VERSION"
fi
awk -v ver="$FORK_VERSION" '
  /^\[workspace\.package\]$/ { in_wp = 1; print; next }
  in_wp && /^version = /     { print "version = \"" ver "\""; in_wp = 0; next }
  /^\[/                      { in_wp = 0 }
  { print }
' "$WORKTREE/codex-rs/Cargo.toml" >"$WORKTREE/codex-rs/Cargo.toml.new"
mv "$WORKTREE/codex-rs/Cargo.toml.new" "$WORKTREE/codex-rs/Cargo.toml"
grep -q "^version = \"$FORK_VERSION\"$" "$WORKTREE/codex-rs/Cargo.toml" \
  || fail_pass "workspace version write: [workspace.package] version != $FORK_VERSION"

# Series commits never touch Cargo.lock (lint-enforced), so the tree still
# holds the tag's lock byte-identical and no lock conflict can exist. `update
# --workspace` refreshes member entries and adds fork deps without moving
# upstream's third-party pins; a full re-resolve (generate-lockfile) is
# explicitly rejected. MODULE.bazel.lock / pnpm-lock.yaml stay upstream's.
( cd "$WORKTREE/codex-rs" && cargo "+$TOOLCHAIN" update --workspace ) \
  >>"$PASSES_LOG" 2>&1 || fail_pass "cargo update --workspace"

# The one sanctioned exception to "upstream's third-party pins stand": crates
# named in fork/security-bumps.txt are moved to the newest release the existing
# semver range already admits. Scoped with -p, so a bump cannot cascade into a
# general re-resolve the way generate-lockfile would.
_bumps="$WORKTREE/fork/security-bumps.txt"
if [[ -f "$_bumps" ]]; then
  while read -r _crate _; do
    _crate="${_crate%%#*}"
    [[ -z "$_crate" ]] && continue
    # The list is fork-owned, but it reaches a command line: refuse anything
    # that is not a crate name rather than pass it through.
    [[ "$_crate" =~ ^[A-Za-z0-9_-]+$ ]] \
      || fail_pass "security-bumps.txt: '$_crate' is not a crate name"
    echo "security bump: cargo update -p $_crate" >>"$PASSES_LOG"
    ( cd "$WORKTREE/codex-rs" && cargo "+$TOOLCHAIN" update -p "$_crate" ) \
      >>"$PASSES_LOG" 2>&1 || fail_pass "cargo update -p $_crate"
  done < <(grep -v '^[[:space:]]*#' "$_bumps")
fi
if [[ "$SKIP_HEAVY" -eq 0 ]]; then
  ( cd "$WORKTREE/codex-rs" && cargo "+$TOOLCHAIN" metadata --locked --format-version 1 >/dev/null ) \
    || fail_pass "cargo metadata --locked: regenerated lock is incomplete"
fi
echo "fork/VERSION = $FORK_VERSION" >>"$PASSES_LOG"
end_pass

# --- 3e. schema regen [heavy] ------------------------------------------------
# Exact-bytes fixture tests exist for all three; regenerate unconditionally
# (byte-identical output when nothing changed). NOTE: `just
# write-app-server-schema` is stale — the python driver is the real entry.
if [[ "$SKIP_HEAVY" -eq 0 ]]; then
  begin_pass "schema regen"
  # No `-p`: rust-v0.153.0 moved this binary out of codex-core into its own
  # codex-config-schema crate, and the pass died with "no bin target named
  # codex-write-config-schema in codex-core". The bin target name is unique in
  # the workspace, so cargo resolves it wherever the crate lives -- a relocation
  # is mechanical, while a RENAME still fails loudly, which is the behaviour the
  # tooltips substitution rules settled on for the same reason.
  ( cd "$WORKTREE/codex-rs" && cargo "+$TOOLCHAIN" run --bin codex-write-config-schema ) \
    >>"$PASSES_LOG" 2>&1 || fail_pass "config schema regen"
  python3 "$WORKTREE/codex-rs/app-server-protocol/scripts/write_schema_fixtures.py" \
    >>"$PASSES_LOG" 2>&1 || fail_pass "app-server schema fixtures"
  python3 "$WORKTREE/codex-rs/app-server-protocol/scripts/write_schema_fixtures.py" --experimental \
    >>"$PASSES_LOG" 2>&1 || fail_pass "app-server schema fixtures (experimental)"
  ( cd "$WORKTREE/codex-rs" && cargo "+$TOOLCHAIN" run -p codex-hooks --bin write_hooks_schema_fixtures ) \
    >>"$PASSES_LOG" 2>&1 || fail_pass "hooks schema regen"
  end_pass
else
  echo "### schema regen: SKIPPED (--skip-heavy)" >>"$PASSES_LOG"
fi

# --- 3f. snapshot regen [heavy] ----------------------------------------------
# .snap files are excluded from substitution (padding in rendered TUI boxes is
# width-dependent — a substituted snap no longer matches a re-render); they are
# regenerated instead, and verify re-runs the same suites with INSTA_UPDATE=no.
if [[ "$SKIP_HEAVY" -eq 0 ]]; then
  begin_pass "snapshot regen"
  cargo nextest --version >/dev/null 2>&1 || fail_pass "cargo-nextest is not installed"
  # Regenerate, then report -- do not gate. This pass exists to rewrite .snap
  # files under INSTA_UPDATE=always, where snapshot assertions always succeed;
  # everything else it observes is the test suite, which is ore-ci's job to judge
  # and which it judges through the two filtersets.
  #
  # It used to fail the assembly on any red test. That premise cannot hold: the
  # upstream suite does not pass at upstream's own release tags, and it fails
  # differently on every machine -- so gating here made a complete assembly
  # impossible rather than merely noisy. A build failure is still fatal, because
  # then nothing was regenerated at all; nextest signals that with an exit code
  # other than 100.
  regen_filter=$(cat "$WORKTREE/fork/verify/known-failing-upstream" "$WORKTREE/fork/verify/known-failing" 2>/dev/null \
    | grep -v '^[[:space:]]*#' | grep -v '^[[:space:]]*$' | paste -sd'|' - | sed 's/|/ or /g')
  regen_args=(--no-fail-fast)
  [[ -n "$regen_filter" ]] && regen_args+=(-E "not ($regen_filter)")
  regen_rc=0
  # Raw nextest output goes to its own file. It is megabytes for a full run, and
  # the passes log becomes the assembly commit message.
  regen_log="$OUT_DIR/snapshot-regen.log"
  : >"$regen_log"
  # One crate at a time, tui first. Many tui snapshots render elapsed time
  # ("Working (0s ...)") and the spinner frame, and the regen RECORDS whatever it
  # sees. Run beside codex-core's suite, those renders landed seconds late, and
  # rust-v0.161.0's candidate shipped "Working (8s", then "Working (4s" at a
  # quarter of the threads, both failing on CI. On its own the tui suite renders
  # what upstream recorded.
  # ORE_REGEN_CONTAINER=1 runs the same suites on Linux, as CI does; see
  # fork/regen-in-container.sh for why macOS is not a faithful renderer.
  if [[ "${ORE_REGEN_CONTAINER:-0}" == 1 ]]; then
    "$WORKTREE/fork/regen-in-container.sh" "$WORKTREE" "$regen_log" "$regen_filter" \
      || regen_rc=$?
  else
  regen_pkgs=(codex-tui codex-core codex-cli)
  # rust-v0.162.0+: codex-exec-server-cli's help snapshot renders the same
  # rebranded clap docs as codex-cli's ("this version of Ore"). Absent at
  # older bases, where naming it would fail the build.
  [[ -d "$WORKTREE/codex-rs/exec-server-cli" ]] && regen_pkgs+=(codex-exec-server-cli)
  for regen_pkg in "${regen_pkgs[@]}"; do
    pkg_rc=0
    ( cd "$WORKTREE/codex-rs" && INSTA_UPDATE=always RUST_MIN_STACK=8388608 \
        cargo "+$TOOLCHAIN" nextest run -p "$regen_pkg" "${regen_args[@]}" ) \
      >>"$regen_log" 2>&1 || pkg_rc=$?
    if [[ "$pkg_rc" -ne 0 && "$pkg_rc" -ne 100 ]]; then
      regen_rc=$pkg_rc
      break
    fi
    if [[ "$pkg_rc" -eq 100 ]]; then regen_rc=100; fi
  done
  # A tui test the load made fail or time out never reached its snapshot
  # assertion, so its snapshot keeps upstream's text. Give those one more run
  # on their own, at low parallelism, before settling.
  if [[ "$regen_rc" -eq 100 ]]; then
    retry_names=$(grep -E '^ +(TRY [0-9]+ )?(FAIL|TMT|TIMEOUT|SIGSEGV|SIGABRT|ABRT) \[' "$regen_log" \
      | grep -E ' codex-tui ' | awk '{print $NF}' | sort -u || true)
    retry_count=$(grep -c . <<<"$retry_names" || true)
    if [[ -n "$retry_names" && "$retry_count" -le 400 ]]; then
      retry_filter=$(sed 's/.*/test(=&)/' <<<"$retry_names" | paste -sd'|' - | sed 's/|/ | /g')
      info "snapshot regen: retrying $retry_count tui test(s) that did not finish"
      ( cd "$WORKTREE/codex-rs" && INSTA_UPDATE=always RUST_MIN_STACK=8388608 \
          cargo "+$TOOLCHAIN" nextest run -p codex-tui --no-fail-fast --test-threads 2 \
          -E "$retry_filter" ) >>"$regen_log" 2>&1 || true
    fi
  fi
  fi
  # What remains of load in the snapshots is elapsed time and the spinner
  # frame; put those lines back as upstream recorded them.
  python3 "$WORKTREE/fork/settle-snapshots.py" --root "$WORKTREE" >>"$PASSES_LOG" \
    || fail_pass "snapshot regen: settle-snapshots.py failed"
  grep -E '^ +Summary ' "$regen_log" >>"$PASSES_LOG" || true
  echo "(full output: $(basename "$regen_log"))" >>"$PASSES_LOG"
  if [[ "$regen_rc" -ne 0 && "$regen_rc" -ne 100 ]]; then
    fail_pass "snapshot regen: the suite did not build (exit $regen_rc), so nothing was regenerated"
  fi
  if [[ "$regen_rc" -eq 100 ]]; then
    echo "### snapshot regen: snapshots rewritten; tests were red — ore-ci judges those" >>"$PASSES_LOG"
    warn "snapshot regen: tests failed during regeneration; ore-ci is the gate for that"
  fi
  # insta records an inline-snapshot mismatch in a .pending-snap beside the
  # source instead of rewriting the source, so INSTA_UPDATE=always leaves that
  # test red and the file untracked, where `add -A` would commit it.
  pending=$(cd "$WORKTREE" && find codex-rs -name '*.pending-snap' | sort)
  if [[ -n "$pending" ]]; then
    echo "### snapshot regen: inline snapshot(s) left pending -- the test fails ore-ci until the test's copy is substituted:" >>"$PASSES_LOG"
    sed 's/^/  /' <<<"$pending" >>"$PASSES_LOG"
    warn "snapshot regen: $(wc -l <<<"$pending" | tr -d ' ') inline snapshot(s) pending; see passes.md"
    (cd "$WORKTREE" && xargs rm -f <<<"$pending")
  fi
  end_pass
else
  echo "### snapshot regen: SKIPPED (--skip-heavy)" >>"$PASSES_LOG"
fi

# --- 3g. fork/UPSTREAM -------------------------------------------------------
begin_pass "fork/UPSTREAM"
TAG_OBJECT=$(git rev-parse "$TAG_REF")
TAG_DATE=$(git for-each-ref --format='%(taggerdate:iso-strict)' "$TAG_REF")
cat >"$WORKTREE/fork/UPSTREAM" <<EOF
# GENERATED by fork/assemble.sh — authoritative on 'main'; a tracked placeholder on 'delta'.
# On delta this may lag the true base between syncs; assemble rewrites it.
tag = "$TAG"
commit = "$TAG_COMMIT"
tag_object = "$TAG_OBJECT"
tag_date = "$TAG_DATE"
assembled_at = "${ORE_ASSEMBLED_AT:-$(date -u +%Y-%m-%dT%H:%M:%SZ)}"
series_head = "$SERIES_HEAD"
EOF
end_pass

# --------------------------------------------------- 3h. the assembled tree
#
# write-tree, NOT a commit on sync-delta/$TAG. The generated passes are main's
# content -- the substitution pass above all -- and sync-delta is the ref
# finalize advances delta to, so committing them here is how they reached delta
# the first time a sync landed. A substituted delta then makes the NEXT assemble
# apply the rebrand rules to text that is already rebranded: twelve of them
# match nothing and the stale-rule check fails the run. The series branch stays
# the series, which is also what the "series sync-delta/$TAG = $SERIES_HEAD"
# line below has always claimed it was.
#
# The passes are not lost: they are in $PASSES_LOG, and with WORKTREE_KEEP=1 the
# worktree keeps HEAD at the series with the assembled files in place, so
# `git diff HEAD` there is exactly what the passes did.
wt add -A
TREE=$(wt write-tree)
if [[ "$TREE" == "$(wt rev-parse 'HEAD^{tree}')" ]]; then
  info "generated passes produced no changes"
fi

# ------------------------------------------- 4. merge candidate (commit-tree)

PARENTS=()
if [[ "$REASSEMBLE" -eq 1 ]]; then
  # The tag is already an ancestor of the previous merge; repeating it as a
  # parent would be noise.
  PARENTS=(-p "$PREV")
  SUBJECT="reassemble: $TAG (delta @ $(git rev-parse --short "$DELTA"))"
elif [[ -n "$PREV" ]]; then
  PARENTS=(-p "$PREV" -p "$TAG_COMMIT")
  SUBJECT="sync: $BASE -> $TAG"
else
  # Bootstrap: the very first generated main has only the tag as parent.
  PARENTS=(-p "$TAG_COMMIT")
  SUBJECT="sync: bootstrap $TAG"
fi

M=$(GIT_AUTHOR_NAME="$BOT_NAME" GIT_AUTHOR_EMAIL="$BOT_EMAIL" \
    GIT_COMMITTER_NAME="$BOT_NAME" GIT_COMMITTER_EMAIL="$BOT_EMAIL" \
    git commit-tree "$TREE" "${PARENTS[@]}" -F - <<EOF
$SUBJECT

Upstream: $TAG ($TAG_COMMIT)
Series: $SERIES_HEAD ($(git rev-list --count "$TAG_COMMIT..$SERIES_HEAD") commits)
$(git log --reverse --format='  %h %(trailers:key=Fork-Patch,valueonly,separator=) %s' "$TAG_COMMIT..$SERIES_HEAD")

Apply-log, passes report and semantic review: see the sync PR / run artifacts.
EOF
)

old=$(git rev-parse --verify --quiet "refs/heads/sync/$TAG" || true)
[[ -n "$old" ]] && warn "refs/heads/sync/$TAG existed ($old); overwriting"
git update-ref "refs/heads/sync/$TAG" "$M"

# ------------------------------------------------------- 5. rerere snapshot

snapshot_rerere

# Release the assembly worktree on success. The assembled tree is reachable as
# refs/heads/sync/$TAG and the reports live outside it, so nothing is lost --
# but a worktree left registered holds sync-delta/$TAG checked out, and then the
# "delete it to re-run" remedy this script prints for the next invocation cannot
# actually be carried out. CI runners are ephemeral and never noticed; a local
# reassemble hit it on the second run. Failures still keep their worktree: that
# is where a human resolves the conflict.
if [[ -z "${WORKTREE_KEEP:-}" ]]; then
  git worktree remove --force "$WORKTREE" 2>/dev/null \
    || warn "could not remove the assembly worktree at $WORKTREE; remove it before the next run"
fi

info "done: refs/heads/sync/$TAG = $M"
info "  tree     $TREE"
info "  series   sync-delta/$TAG = $SERIES_HEAD"
info "  reports  $OUT_DIR"
info "push (CI only): safe_push refs/heads/sync/$TAG refs/heads/sync-delta/$TAG refs/heads/rerere-cache"
exit 0

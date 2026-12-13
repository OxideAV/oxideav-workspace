#!/bin/bash
# Clone and/or fast-forward every OxideAV/oxideav{,-*} crate (plus the
# shared `docs` and `opendocs` repos) using a single GraphQL query to
# discover SHAs.
#
# Usage:
#   ./scripts/update-crates.sh           # clone + update all
#   ./scripts/update-crates.sh --locked  # fetch the public snapshot, verify existing checkouts
#   ./scripts/update-crates.sh --record  # record clean sibling commits in crates.lock
#   ./scripts/update-crates.sh -n        # dry-run — report only
#   ./scripts/update-crates.sh -f        # force: hard-reset diverged clones
#
# Behaviour:
#   * One GraphQL call returns every OxideAV repo's default branch + SHA.
#   * For each non-archived repo routed by `target_dir_for()`:
#       - if the target dir doesn't exist, clone it.
#       - else if the upstream SHA is already an ancestor of HEAD, skip.
#       - else fetch the default branch and fast-forward HEAD.
#       - if the fast-forward would clobber a divergent local branch,
#         print a warning and skip (user's work is preserved) — unless
#         `--force` was passed, in which case we hard-reset to the
#         remote SHA (used when origin's history was rewritten, e.g.
#         when master was restarted from an orphan branch).
#   * Routing: `docs` → `./docs/`, `opendocs` → `./opendocs/`,
#     `oxideav{,-*}` → `./crates/<name>/`, everything else ignored.
#   * `.github`, `demo-repository`, `oxideav.github.io`,
#     `oxideav-workspace`, and the archived `oxideav-job` are skipped
#     explicitly in addition to the GraphQL `isArchived` filter.
#
# Exit codes: 0 = all fine, 1 = at least one repo couldn't be updated.

set -euo pipefail

# Snapshot mode needs only Git and Python 3. It never queries GitHub
# for branch tips or checks out optional reference repositories.
for arg in "$@"; do
    case "$arg" in
        --record|--locked) exec python3 "$(dirname "$0")/snapshot.py" "$@" ;;
    esac
done

dry_run=0
force=0
while [ $# -gt 0 ]; do
    case "$1" in
        -n|--dry-run) dry_run=1 ;;
        -f|--force)   force=1 ;;
        -h|--help)    echo "usage: $0 [-n|--dry-run] [-f|--force | --locked | --record]"; exit 0 ;;
        *)            echo "usage: $0 [-n|--dry-run] [-f|--force | --locked | --record]" >&2; exit 2 ;;
    esac
    shift
done

cd "$(dirname "$0")/.."
repo_root="$(pwd)"
crates_dir="$repo_root/crates"

SKIP_NAMES=(".github" "demo-repository" "oxideav-workspace" "oxideav.github.io" "oxideav-job" "oxideav-tracevfw")

# Per-repo target directory. Unlisted names route to $crates_dir/$name.
# Intended for repos that logically belong outside crates/:
#   * `docs`     — internal/private reference material (specs, traces,
#                  fixtures) consumed by every crate.
#   * `opendocs` — public-facing reference material authored for OxideAV.
target_dir_for() {
    case "$1" in
        docs)     echo "$repo_root/docs" ;;
        opendocs) echo "$repo_root/opendocs" ;;
        *)        echo "$crates_dir/$1" ;;
    esac
}

is_skipped() {
    local name="$1"
    for s in "${SKIP_NAMES[@]}"; do
        [ "$name" = "$s" ] && return 0
    done
    return 1
}

echo "Querying OxideAV repos via GraphQL…"
entries=""
cursor=""
while :; do
    if [ -z "$cursor" ]; then
        after_arg='after:null'
    else
        after_arg="after:\"$cursor\""
    fi
    page_json="$(gh api graphql -f query="
{ organization(login:\"OxideAV\"){
    repositories(first:100, $after_arg){
      nodes{ name isArchived defaultBranchRef{ name target{ oid } } }
      pageInfo{ hasNextPage endCursor }
}}}")"
    entries="$entries$(printf '%s' "$page_json" | jq -r '.data.organization.repositories.nodes[]
        | select(.defaultBranchRef != null)
        | select(.isArchived == false)
        | "\(.name) \(.defaultBranchRef.name) \(.defaultBranchRef.target.oid)"')
"
    has_next="$(printf '%s' "$page_json" | jq -r '.data.organization.repositories.pageInfo.hasNextPage')"
    [ "$has_next" = "true" ] || break
    cursor="$(printf '%s' "$page_json" | jq -r '.data.organization.repositories.pageInfo.endCursor')"
done

cloned=0
updated=0
ahead=0
current=0
divergent=0
failed=0

mkdir -p "$crates_dir"

while IFS=' ' read -r name branch remote_sha; do
    [ -z "$name" ] && continue
    is_skipped "$name" && continue

    # Only touch oxideav aggregator + sub-crates + known-routed repos.
    case "$name" in
        oxideav|oxideav-*|docs|opendocs) ;;
        *) continue ;;
    esac

    path="$(target_dir_for "$name")"
    rel_path="${path#$repo_root/}"
    if [ ! -d "$path/.git" ]; then
        if [ "$dry_run" = 1 ]; then
            echo "would clone: $name -> $rel_path"
            cloned=$((cloned + 1))
            continue
        fi
        echo "cloning: OxideAV/$name -> $rel_path"
        if gh repo clone "OxideAV/$name" "$path" -- --quiet; then
            cloned=$((cloned + 1))
        else
            echo "  clone failed" >&2
            failed=$((failed + 1))
        fi
        continue
    fi

    # Is the remote SHA already in our local history?
    if git -C "$path" cat-file -e "$remote_sha^{commit}" 2>/dev/null \
       && git -C "$path" merge-base --is-ancestor "$remote_sha" HEAD 2>/dev/null; then
        # Possibly HEAD is even ahead of remote.
        head_sha="$(git -C "$path" rev-parse HEAD)"
        if [ "$head_sha" = "$remote_sha" ]; then
            current=$((current + 1))
        else
            ahead=$((ahead + 1))
        fi
        continue
    fi

    # Upstream has something we don't. Fetch + fast-forward.
    if [ "$dry_run" = 1 ]; then
        echo "would update: $name ($branch → ${remote_sha:0:10})"
        updated=$((updated + 1))
        continue
    fi

    echo "updating: $name ($branch → ${remote_sha:0:10})"
    if ! git -C "$path" fetch --quiet origin "$branch"; then
        echo "  fetch failed" >&2
        failed=$((failed + 1))
        continue
    fi

    local_branch="$(git -C "$path" symbolic-ref --short -q HEAD || true)"
    if [ -z "$local_branch" ]; then
        echo "  detached HEAD — skipping merge" >&2
        divergent=$((divergent + 1))
        continue
    fi

    if [ "$local_branch" != "$branch" ]; then
        echo "  on branch '$local_branch', upstream default is '$branch' — skipping" >&2
        divergent=$((divergent + 1))
        continue
    fi

    # Fast-forward only. If local has diverged, `merge --ff-only` fails
    # and we leave the clone untouched so user work survives — unless
    # --force was passed, in which case we hard-reset to the remote SHA
    # (used when origin's history was rewritten, e.g. master restarted
    # from an orphan branch to drop tainted code).
    if git -C "$path" merge --ff-only --quiet "$remote_sha" 2>/dev/null; then
        updated=$((updated + 1))
    elif [ "$force" = 1 ]; then
        echo "  local branch diverged from origin/$branch — force-resetting to ${remote_sha:0:10}"
        if git -C "$path" reset --hard --quiet "$remote_sha"; then
            updated=$((updated + 1))
        else
            echo "  reset failed" >&2
            failed=$((failed + 1))
        fi
    else
        echo "  local branch has diverged from origin/$branch — not touching (use --force to hard-reset)" >&2
        divergent=$((divergent + 1))
    fi
done <<< "$entries"

echo ""
echo "Summary: $cloned cloned, $updated updated, $ahead ahead of remote, $current up-to-date, $divergent diverged/skipped, $failed failed."

[ "$failed" -eq 0 ] || exit 1

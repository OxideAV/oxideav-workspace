#!/bin/bash
# Check the default branch of each OxideAV repository with the GitHub CLI.
# The summary excludes Release-plz publication jobs. Pending checks stay
# visible until every build finishes.
#
# Usage
#   ./scripts/check-ci.sh
#   ./scripts/check-ci.sh --failing-only  # includes pending or missing checks
#   ./scripts/check-ci.sh --json          # raw GitHub response pages
#
# Summary exit codes are 1 for failed CI and 2 for query or parsing errors.
# Raw JSON mode only reports query errors.

set -uo pipefail

FAILING_ONLY=0
JSON_OUT=0
while [ $# -gt 0 ]; do
    case "$1" in
        --failing-only) FAILING_ONLY=1; shift ;;
        --json) JSON_OUT=1; shift ;;
        -h|--help) sed -n '2,12p' "$0" | sed 's|^# ||; s|^#||'; exit 0 ;;
        *) echo "error: unknown arg: $1" >&2; exit 2 ;;
    esac
done

if [ -t 1 ]; then
    R=$'\033[31m'; G=$'\033[32m'; Y=$'\033[33m'; D=$'\033[2m'; B=$'\033[1m'; N=$'\033[0m'
else
    R=""; G=""; Y=""; D=""; B=""; N=""
fi

read -r -d '' QUERY <<'EOF' || true
query($endCursor: String) {
  organization(login: "OxideAV") {
    repositories(first: 100, after: $endCursor, isArchived: false) {
      pageInfo { hasNextPage endCursor }
      nodes {
        name
        defaultBranchRef {
          name
          target {
            ... on Commit {
              oid
              committedDate
              # Per-workflow conclusions instead of the rollup so the
              # script can ignore Release-plz-only failures (publishing
              # plumbing) and only flag CI workflow regressions.
              checkSuites(first: 20) {
                pageInfo { hasNextPage }
                nodes {
                  status
                  workflowRun { workflow { name } }
                  conclusion
                }
              }
            }
          }
        }
      }
    }
  }
}
EOF

raw="$(gh api graphql --paginate -f query="$QUERY")" || {
    echo "error: gh api graphql failed:" >&2
    echo "$raw" >&2
    exit 2
}

if [ $JSON_OUT -eq 1 ]; then
    echo "$raw"
    exit 0
fi

rows="$(python3 -B "$(dirname "$0")/ci_status.py" <<<"$raw")" || exit 2

if [ -z "$rows" ]; then
    echo "no oxideav-* repos returned" >&2
    exit 2
fi

bad=0
ok=0
pending=0
none=0
total=0

while IFS=$'\t' read -r name state sha date; do
    total=$((total+1))
    case "$state" in
        SUCCESS) colour="$G"; symbol="ok       "; ok=$((ok+1)) ;;
        FAILURE|ERROR) colour="$R"; symbol="$state "; bad=$((bad+1)) ;;
        PENDING|EXPECTED) colour="$Y"; symbol="$state "; pending=$((pending+1)) ;;
        *) colour="$D"; symbol="no-checks"; none=$((none+1)) ;;
    esac
    if [ $FAILING_ONLY -eq 1 ] && [ "$state" = "SUCCESS" ]; then
        continue
    fi
    printf "  %s%-12s%s  %-30s  %s%s%s\n" "$colour" "$symbol" "$N" "$name" "$D" "$sha $date" "$N"
done <<< "$rows"

echo
printf "${B}Summary:${N} %d repos — ${G}%d ok${N}, ${R}%d failing${N}, ${Y}%d pending${N}, ${D}%d no-checks${N}\n" \
    "$total" "$ok" "$bad" "$pending" "$none"

[ $bad -gt 0 ] && exit 1
exit 0

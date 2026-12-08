#!/usr/bin/env bash
# Agent-facing GitHub Actions feedback via the GitHub CLI. Read-only, bounded output, no polling loops.
# Never prints credentials: `gh auth status` output is filtered; tokens are never read or echoed.
#   ci-feedback.sh check                      gh installed + authenticated? (no secrets shown)
#   ci-feedback.sh runs [branch] [N]          latest N runs (default branch ci/0.4.0-unified, N=5), one line each
#   ci-feedback.sh summary [run-id]           jobs/steps of a run with conclusions (defaults to latest on the branch)
#   ci-feedback.sh failed [run-id] [LINES]    `gh run view --log-failed`, tail LINES (default 120), error lines first
#   ci-feedback.sh download <run-id> [name]   gh run download into artifacts/ci/<run-id>/ (gitignored); size-checked
#   ci-feedback.sh poll [run-id]              ONE-SHOT status, never blocks (exit 0 ok / 1 failed / 2 running): what agents should use between other work
#   ci-feedback.sh wait [run-id] [MAX_MIN]    blocks (default max 10 min): background/script use only, never in the foreground of an agent turn
set -euo pipefail
BRANCH_DEFAULT="ci/0.4.0-unified"
repo_args=(); [[ -n "${CI_FEEDBACK_REPO:-}" ]] && repo_args=(--repo "$CI_FEEDBACK_REPO")
need() { command -v gh >/dev/null || { echo "gh not installed"; exit 2; }; }
latest() { gh run list "${repo_args[@]}" --branch "${1:-$BRANCH_DEFAULT}" --limit 1 --json databaseId --jq '.[0].databaseId // empty'; }
cmd="${1:-check}"; shift || true
case "$cmd" in
  check) need; gh --version | head -1
         if gh auth status >/dev/null 2>&1; then echo "gh: authenticated ($(gh auth status 2>&1 | grep -oE 'account [^ ]+' | head -1)), scopes hidden"; else echo "gh: NOT authenticated (run 'gh auth login' yourself)"; exit 1; fi
         gh run list "${repo_args[@]}" --limit 1 --json databaseId >/dev/null && echo "actions API reachable";;
  runs)  need; gh run list "${repo_args[@]}" --branch "${1:-$BRANCH_DEFAULT}" --limit "${2:-5}" \
           --json databaseId,workflowName,status,conclusion,headSha,createdAt \
           --jq '.[] | "\(.databaseId)\t\(.workflowName)\t\(.status)/\(.conclusion // "-")\t\(.headSha[0:9])\t\(.createdAt)"';;
  summary) need; id="${1:-$(latest)}"; [[ -n "$id" ]] || { echo "no runs for $BRANCH_DEFAULT yet"; exit 0; }
         gh run view "${repo_args[@]}" "$id" --json name,status,conclusion,headSha,url,jobs \
           --jq '"\(.name) \(.status)/\(.conclusion // "-") \(.headSha[0:9]) \(.url)", (.jobs[] | "  job: \(.name) -> \(.conclusion // .status)", (.steps[]? | select(.conclusion=="failure") | "    FAILED STEP: \(.name)"))';;
  failed) need; id="${1:-$(latest)}"; n="${2:-120}"; [[ -n "$id" ]] || { echo "no runs"; exit 0; }
         out="$(gh run view "${repo_args[@]}" "$id" --log-failed 2>&1 || true)"
         echo "--- error-like lines (first 40) ---"; echo "$out" | sed -E 's/[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+Z //' | grep -vE "PASS +:|QWARN|^\S+\s+\S+\s+(PASS|ok) " | grep -E "##\[error\]|error(\[E[0-9]+\])?:|^FAIL|FAIL +:|FAILED|panicked|fatal:|Exception|cannot find|unresolved|CS[0-9]{4}:|LNK[0-9]{4}" | head -40
         echo "--- last $n lines of the failed log ---"; echo "$out" | tail -n "$n";;
  download) need; id="${1:?run id}"; d="artifacts/ci/$id"; mkdir -p "$d"
         gh run download "${repo_args[@]}" "$id" ${2:+--name "$2"} --dir "$d"; du -sh "$d"; find "$d" -maxdepth 2 | head -20;;
  poll)  need; id="${1:-$(latest)}"; [[ -n "$id" ]] || { echo "no runs"; exit 0; }   # one-shot, never blocks: exit 0 success, 1 failed, 2 still running
         read -r st concl < <(gh run view "${repo_args[@]}" "$id" --json status,conclusion -q '.status+" "+.conclusion'); echo "run $id: $st ${concl:-}"
         [[ "$st" != completed ]] && exit 2; [[ "$concl" == success ]] && exit 0 || { echo "details: $0 failed $id"; exit 1; };;
  wait)  need; id="${1:-$(latest)}"; max="${2:-10}"   # blocking: ONLY for scripts/background use; agents should use `poll` and keep working
         [[ -n "$id" ]] || { echo "no runs"; exit 0; }
         timeout "$((max*60))" gh run watch "${repo_args[@]}" "$id" --interval 30 --exit-status >/dev/null && echo "run $id succeeded" || { echo "run $id did not succeed (or timed out); use: $0 failed $id"; exit 1; };;
  *) sed -n 2,12p "$0"; exit 2;;
esac

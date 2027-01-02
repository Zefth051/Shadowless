#!/usr/bin/env bash
# Rebuild the validation mirror branch `ci/0.4.0-unified` from an ALLOW-LIST of paths of the development branch.
# The mirror starts from the PUBLIC Windows runtime base and receives only new, freshly-written commits:
# no development commit, message, or object that is not in the allow-list is ever reachable from it.
# usage: make-ci-branch.sh [dev-ref=dev/0.4.0-unified] [public-remote=shadowless] [base] [private-scratch-repo]
set -euo pipefail
dev="${1:-dev/0.4.0-unified}"; remote="${2:-shadowless}"; # base = public Windows line the unification started from (0.3.4 + app-local VC++ runtime)
base="${3:-feature/windows-vcruntime-applocal}"; mirror_branch="ci/0.4.0-unified"
root="$(git rev-parse --show-toplevel)"; private_wt="${4:-}"; wt="${private_wt:-$(dirname "$root")/ci-mirror}"
git fetch "$remote" --quiet --no-tags
ALLOW=(
  .github/workflows/unified-ci.yml
  Cargo.toml Cargo.lock version.env crates assets apps/overlay-common apps/overlay-layer/ui apps/overlay-win apps/shadowless-app linux/packaging/AppRun
  tools/build tools/deps tools/windows-kit tools/release/windows installer tools/AcquireFfmpegRuntime.ps1 tools/AcquireMpvRuntime.ps1
  tools/ci/Get-MpvImportLib.ps1 tools/ci/Get-TestFfmpeg.ps1 tools/ci/Probe-RunnerGraphics.ps1 tools/ci/Test-RunKit.ps1 tools/ci/ci-feedback.sh
  tools/ci/check_workflow_publication.py tools/ci/test_check_workflow_publication.py
  tools/portal-lab/tokenstore.py tools/portal-lab/test_tokenstore.py
  LICENSE THIRD_PARTY_NOTICES.md licenses/README.md licenses/GPL-3.0.txt licenses/LGPL-2.1.txt licenses/LGPL-3.0.txt licenses/third-party/ffmpeg licenses/third-party/mpv
)
# NOT mirrored: dev-side publication tooling, docs/migration/**, docs/agent/**, HANDOFF.md, tools/perms-fixtures, tools/portal-lab/{lab.sh,matrix.py,...},
# linux/** (except AppRun), the other licenses/**, any ledger.
if [ -n "$private_wt" ]; then
  ALLOW+=(docs/ci/PRIVATE_WINDOWS_CI.md)
  git -C "$wt" fetch -q --no-tags "$root" \
    "+refs/remotes/$remote/*:refs/remotes/$remote/*" "$dev:refs/ci-source"
  git -C "$wt" fetch -q --no-tags ci-target 'refs/heads/ci/*:refs/ci-target/ci/*'
  upstream="refs/ci-target/$mirror_branch"
  git -C "$wt" rev-parse -q --verify "$upstream" >/dev/null || upstream="$remote/$base"
  git -C "$wt" checkout -q -b "$mirror_branch" "$upstream"
else
  if [ ! -d "$wt" ]; then git worktree add -q -B "$mirror_branch" "$wt" "$remote/$base"; fi
  git -C "$wt" checkout -q "$mirror_branch"
  # Discard unpublished mirror commits so no stale object stays reachable.
  if git rev-parse -q --verify "$remote/$mirror_branch" >/dev/null; then git -C "$wt" reset -q --hard "$remote/$mirror_branch"; else git -C "$wt" reset -q --hard "$remote/$base"; fi
fi
# the mirror must descend from the public base: if a previously published mirror lacks it, MERGE the (already public) base; never rewrite published history
if ! git -C "$wt" merge-base --is-ancestor "$remote/$base" HEAD; then git -C "$wt" -c user.name="$(git -C "$root" config user.name)" -c user.email="$(git -C "$root" config user.email)" merge --no-ff -q -X ours -m "ci: merge public Windows runtime line into the validation mirror" "$remote/$base"; fi
if [ -n "$private_wt" ]; then
  # Only the validation workflows belong on the private default branch.
  git -C "$wt" rm -rq -- .github/workflows
  # no Dependabot in the private CI repo: its PRs and update jobs are noise there and would spend the Actions allowance
  git -C "$wt" rm -q --ignore-unmatch -- .github/dependabot.yml
fi
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
git -C "$root" archive "$dev" -- "${ALLOW[@]}" | tar -x -C "$tmp"
# remove previously mirrored allow-listed paths, then copy fresh (so deletions propagate)
for p in .github/workflows/unified-ci.yml Cargo.toml Cargo.lock crates apps/overlay-win tools/ci tools/windows-kit tools/portal-lab docs/ci; do git -C "$wt" rm -rq --ignore-unmatch "$p"; rm -rf "${wt:?}/$p"; done
for p in "${ALLOW[@]}"; do [ -e "$tmp/$p" ] && { mkdir -p "$wt/$(dirname "$p")"; cp -a "$tmp/$p" "$wt/$(dirname "$p")/"; }; done
if [ -n "$private_wt" ]; then
  python3 -I "$wt/tools/ci/check_workflow_publication.py" "$wt/.github/workflows"
fi
git -C "$wt" add -A
if git -C "$wt" diff --cached --quiet; then echo "mirror already up to date"; else
  git -C "$wt" -c user.name="$(git -C "$root" config user.name)" -c user.email="$(git -C "$root" config user.email)" commit -q -m "ci: sync validation sources

Mirror of reviewed build/test sources for GitHub Actions validation. Regenerated from an allow-list; not a development branch.

Co-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>"
  echo "mirror committed: $(git -C "$wt" rev-parse --short HEAD)"; fi
echo "mirror worktree: $wt (branch $mirror_branch)"

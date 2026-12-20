#!/bin/bash
# After pushing a change to macos/bridge: wait for CI's "macOS bridge app" job on HEAD, then put its
# build into packaging/macos (commit those two files next). Needs gh, logged in.
# Usage: macos/bridge/fetch-ci-build.sh [commit]
set -euo pipefail
cd "$(dirname "$0")/../.."
sha=${1:-$(git rev-parse HEAD)}
repo=$(gh repo view --json nameWithOwner -q .nameWithOwner 2>/dev/null || git remote get-url origin | sed -E 's#.*github.com[:/]##; s#\.git$##')
echo "waiting for CI on $sha ($repo)"
while :; do
  run=$(gh api "repos/$repo/actions/runs?head_sha=$sha" --jq '.workflow_runs[0].id // empty')
  [ -n "$run" ] && job=$(gh api "repos/$repo/actions/runs/$run/jobs" --jq '.jobs[] | select(.name | startswith("macOS bridge")) | "\(.status) \(.conclusion)"') || job=""
  case "$job" in completed*) break ;; esac
  sleep 20
done
echo "bridge job: $job"
art=$(gh api "repos/$repo/actions/runs/$run/artifacts" --jq '.artifacts[] | select(.name=="wsm-bridge") | .id')
[ -n "$art" ] || { echo "no wsm-bridge artifact (the build failed: gh run view $run --log-failed)"; exit 1; }
tmp=$(mktemp -d)
gh api "repos/$repo/actions/artifacts/$art/zip" > "$tmp/a.zip"
unzip -q -o "$tmp/a.zip" -d "$tmp/x"
want=$(macos/bridge/source-hash.sh)
have=$(cat "$tmp/x/bridge/WSM-Bridge.source-hash" 2>/dev/null || cat "$tmp/x/WSM-Bridge.source-hash")
[ "$have" = "$want" ] || { echo "CI built sources $have, the working tree is $want"; exit 1; }
cp "$tmp"/x/*/WSM-Bridge.zip "$tmp"/x/*/WSM-Bridge.source-hash packaging/macos/ 2>/dev/null || cp "$tmp"/x/WSM-Bridge.zip "$tmp"/x/WSM-Bridge.source-hash packaging/macos/
rm -rf "$tmp"
case "$job" in *success) echo "packaging/macos updated ($want)";; *) echo "packaging/macos updated ($want), but the job's tests failed: check before committing";; esac

#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Keep one GitHub issue in step with a daily check's report (the Bundled libraries
# workflow). Used by the workflow only; needs gh, GH_TOKEN, REPOSITORY, GITHUB_RUN_ID.
#
#   scripts/sync-report-issue.sh TITLE STATUS REPORT INTRO
#
# STATUS is the check's exit status: 0 (nothing to report) closes the open issue with
# this exact TITLE, if any; 3 (changes) opens it, or updates its body, with INTRO's
# text, REPORT's and a footer; anything else (2: a source couldn't be queried, 1: the
# check failed) leaves the issue alone and exits 1, failing the job. Editing an issue
# notifies no one, so when the report's entries differ from the issue's, a comment says
# so first (should the edit fail, the next run comments again rather than never). The
# entries are the table rows and list items that start with code ("| `", "- `"): the
# container check lists where each moved tag points now, which changes if it moves again.
set -uo pipefail
title=${1:?TITLE} status=${2:?STATUS} report=${3:?REPORT} intro=${4:?INTRO}
: "${REPOSITORY:?}" "${GITHUB_RUN_ID:?}"

number=$(gh issue list --repo "$REPOSITORY" --state open --search "in:title \"$title\"" \
           --json number,title --jq "map(select(.title == \"$title\")) | .[0].number // empty") \
    || { echo "couldn't list the open issues" >&2; exit 1; }
case $status in
    0)
        if [ -n "$number" ]; then
            gh issue close "$number" --repo "$REPOSITORY" \
                --comment "Nothing is left to report (run ${GITHUB_RUN_ID})." || exit 1
        fi
        exit 0 ;;
    3) ;;
    *) echo "the check exited $status; no issue updated" >&2; exit 1 ;;
esac
tmp=${RUNNER_TEMP:-${TMPDIR:-/var/tmp}}
body=$(mktemp -p "$tmp") old=$(mktemp -p "$tmp") comment=$(mktemp -p "$tmp")
trap 'rm -f "$body" "$old" "$comment"' EXIT
{
    cat "$intro"
    echo
    cat "$report"
    echo
    echo "_Updated by the Bundled libraries workflow, run ${GITHUB_RUN_ID}._"
} > "$body"
if [ -n "$number" ]; then
    rows() { tr -d '\r' | grep -E '^(\| |- )`' || true; }
    # pipefail: a failed read stops here, rather than look like a changed list.
    gh issue view "$number" --repo "$REPOSITORY" --json body --jq .body | rows > "$old" \
        || { echo "couldn't read issue #$number" >&2; exit 1; }
    if ! rows < "$report" | cmp -s "$old" -; then
        { echo "The list changed (run ${GITHUB_RUN_ID}):"; echo; cat "$report"; } > "$comment"
        gh issue comment "$number" --repo "$REPOSITORY" --body-file "$comment" || exit 1
    fi
    gh issue edit "$number" --repo "$REPOSITORY" --body-file "$body" || exit 1
else
    gh issue create --repo "$REPOSITORY" --title "$title" --label dependencies --body-file "$body" || exit 1
fi

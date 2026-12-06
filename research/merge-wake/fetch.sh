#!/bin/bash
# Fetch bo0tzz/sloppod PRs (newest first) with files, timeline and check runs, down to $1 (created date).
set -e
since=${1:-2026-11-01}
cursor=""
out=prs.jsonl; : > $out
while :; do
  after=""; [ -n "$cursor" ] && after=",after:\"$cursor\""
  q='{repository(owner:"bo0tzz",name:"sloppod"){pullRequests(first:10,orderBy:{field:CREATED_AT,direction:DESC}'"$after"'){pageInfo{hasNextPage endCursor} nodes{number title headRefName baseRefName state createdAt mergedAt mergedBy{login} closedAt author{login} mergeCommit{oid}
    files(first:100){totalCount nodes{path}}
    timelineItems(first:100,itemTypes:[AUTO_MERGE_ENABLED_EVENT,AUTO_SQUASH_ENABLED_EVENT,AUTO_REBASE_ENABLED_EVENT,AUTO_MERGE_DISABLED_EVENT,HEAD_REF_FORCE_PUSHED_EVENT,PULL_REQUEST_COMMIT,READY_FOR_REVIEW_EVENT,CONVERT_TO_DRAFT_EVENT]){nodes{__typename
      ... on AutoMergeEnabledEvent{createdAt actor{login}}
      ... on AutoSquashEnabledEvent{createdAt actor{login}}
      ... on AutoRebaseEnabledEvent{createdAt actor{login}}
      ... on AutoMergeDisabledEvent{createdAt reason}
      ... on HeadRefForcePushedEvent{createdAt afterCommit{oid}}
      ... on ReadyForReviewEvent{createdAt}
      ... on ConvertToDraftEvent{createdAt}
      ... on PullRequestCommit{commit{oid committedDate checkSuites(first:5){nodes{app{slug} workflowRun{workflow{name} event} checkRuns(first:30){nodes{name conclusion startedAt completedAt}}}}}}}}}}}}'
  page=$(gh api graphql -f query="$q")
  echo "$page" | jq -c '.data.repository.pullRequests.nodes[]' >> $out
  last=$(echo "$page" | jq -r '.data.repository.pullRequests.nodes[-1].createdAt')
  cursor=$(echo "$page" | jq -r '.data.repository.pullRequests.pageInfo.endCursor')
  more=$(echo "$page" | jq -r '.data.repository.pullRequests.pageInfo.hasNextPage')
  echo "$last" >&2
  [[ "$more" == true && "$last" > "$since" ]] || break
done
wc -l $out

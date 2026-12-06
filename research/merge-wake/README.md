# Should a merge notice wake a parked session? (work item 01a24b4f)

Scripts behind the numbers in work item 01a24b06-9700's "Data on waking" section. Not part of the build.

    ./fetch.sh 2026-11-01                     # PRs created since then, newest first -> prs.jsonl (GraphQL: files, timeline, check runs)
    gh run list -R bo0tzz/sloppod --branch main --limit 500 \
      --json databaseId,workflowName,event,headSha,conclusion,status,createdAt,updatedAt > main-runs.json
    node pairs.js prs.jsonl main-runs.json 2026-11-08T00:00:00Z 2026-12-06T12:00:00Z   # -> pairs.json
    node stats.js pairs.json

A pair is (A, B): A merged into main; B's branch had commits before A merged and its PR was still open (or not yet opened)
then; their final changed-file lists share a path. Stacked pairs and branches of the same session (`sloppod/<id>`,
`sloppod/<id>-<name>`) are left out, as the notice would. B's state at A's merge comes from its commits' check runs
(required: ui, check, images) and its auto-merge timeline events; "CI never saw A" means B merged with no push after A
merged (CI runs on `pull_request`, i.e. the merge with the base at the time of the push).

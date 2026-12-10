# Tool result sizes, and whether to lower Bash's inline limit (2026-12-08)

What the sessions' `claude_code.tool_result` events (#487) show about the size of what tools return, and whether a
lower `bashOutputMaxChars` in session pods would save tokens.
Work item: "Measure tool result sizes before tightening
Bash's inline limit", a follow-up to #404.

**Answer: leave it at Claude Code's default (30 000 characters).**
The long tail is small.
The best case saves about 2–3%
of what sessions read from the cache, and only if the agent never reads the cut output back.
The outputs in the tail are
mostly code the agent asked to see, so it would read them back.

## What there was to go by

The events in VictoriaLogs start on 2026-12-05 10:37 UTC, so this covers three days: 202 sessions, 15 211 tool results
and 17 082 API requests.
Claude Code is 2.1.310.
Its `bashOutputMaxChars` accepts 4 000–128 000.
Output over the limit is
saved to a file, and the model gets a 2 000-byte preview and the file's path.
`tool_result_size_bytes` is what the model
got, so an output that was already cut counts as its preview.

## Sizes per tool (bytes)

| tool | results | p50 | p90 | p99 | max | total |
|---|---|---|---|---|---|---|
| Bash | 9 861 | 653 | 5 630 | 18 197 | 29 955 | 20.4 MB |
| mcp_tool | 2 561 | 215 | 5 414 | 20 252 | 53 785 | 4.8 MB |
| Edit | 1 177 | 85 | 158 | 297 | 317 | 0.12 MB |
| ToolSearch | 766 | 84 | 285 | 479 | 545 | 0.10 MB |
| Read | 534 | 1 675 | 121 968 | 233 820 | 367 608 | 13.9 MB |
| Write | 135 | 146 | 167 | 194 | 200 | 0.02 MB |
| Monitor, TaskStop, WebSearch, Agent, others | 176 | | | | | 0.12 MB |

Read's large results come from 10 sessions (69 results over 100 KB).
Read caps text at 25 000 tokens, so results this
size are images, and the model is charged for an image by its pixels, not its bytes.
Bash is the tool that matters here.
Sessions use Bash about 18 times as often as Read: the session prompt tells them to read files with `cat` and `sed -n`.

## Bash's tail

| limit | results over it | their bytes | saved if cut to a ~2.2 KB preview | share of Bash's bytes |
|---|---|---|---|---|
| 10 000 | 415 (4.2%), in 145 sessions | 6.38 MB | ~5.5 MB | 27% |
| 15 000 | 177 (1.8%) | 3.52 MB | ~3.1 MB | 15% |
| 20 000 | 70 (0.7%) | 1.68 MB | ~1.5 MB | 7.5% |

Most of Bash's bytes are in ordinary results: under 2 KB 4.1 MB, 2–5 KB 4.8 MB, 5–10 KB 5.2 MB.

## What it would save, and what it would cost

The cost of a result is the tokens it adds to the context, which every later request reads from the cache.
The average
request read 125 000 cached tokens (2.13 B over 17 082 requests).
A session made about 85 requests, so a result in the
middle of one is read about 40 more times.

- **Saved, with a 10 000 limit:** about 1.4 M tokens fewer written to context.
  That is about 56 M fewer cached tokens
  read, or 2.6% of the 2.13 B.
  With a 15 000 limit, it's about 1.5%.
- **Cost:** each output that the agent reads back adds a request, about 125 000 cached tokens read.
  The read-back also
  puts the bytes back into the context, so that output saves nothing.
  With a 10 000 limit, this breaks even when about
  half of the cut outputs are read back.
  With 15 000, it breaks even at a similar share.

These outputs are not noise.
The large Bash results of the last 20 hours, each with the tool results after it
(`stream_context`), come in bursts: one session had 14 results between 10 and 23 KB in three
minutes, all while it was exploring code.
The session histories show what these commands are: `cat` of a file, `sed -n`
over a range of lines, and several `grep`s joined together.
The agent ran them to read the output.
One case was already
over the current limit: a `sed -n 530,1300p` of `mcp.rs` in session `2a58bc60`, at #1187833.
The agent read the saved
file back with `Read` at once (#1187840).
A preview that is too short to act on brings that same round trip in, on
results the agent wanted in full.

So the likely result is a loss, and the best case is a 2–3% gain.
Don't change `bashOutputMaxChars`.

## Where the tokens are

- sloppod's own tools (`mcp_tool`) return 4.8 MB, and their p99 is about the same as Bash's.
  Its tail is answers that
  sloppod controls.
  Trimming them doesn't cost a round trip, and this is the item on sloppod's own tool output.
- Bash's bytes are spread across ordinary results.
  If anything would make them smaller, it would be about how agents
  read files (ranges rather than whole files), not a limit on the output.

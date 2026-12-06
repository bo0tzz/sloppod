// Usage: node pairs.js prs.jsonl main-runs.json [from] [to]
// Pairs (A merged to main, B open or in progress at that moment sharing a file) and B's state then.
const fs = require('fs');
const [prsPath, runsPath, from = '2026-11-08T00:00:00Z', to = '2026-12-06T12:00:00Z'] = process.argv.slice(2);
const prs = fs.readFileSync(prsPath, 'utf8').trim().split('\n').map(JSON.parse);
const runs = JSON.parse(fs.readFileSync(runsPath, 'utf8'));
const REQUIRED = ['ui', 'check', 'images'];
const NOW = to;
const t = s => Date.parse(s);
const H = ms => +(ms / 3600e3).toFixed(2);

for (const p of prs) {
  p.fileSet = new Set(p.files.nodes.map(f => f.path));
  const items = p.timelineItems.nodes;
  p.commits = items.filter(i => i.__typename === 'PullRequestCommit').map(i => {
    const runs = i.commit.checkSuites.nodes.flatMap(s => s.checkRuns.nodes);
    const starts = runs.map(r => r.startedAt).filter(Boolean).sort();
    const req = REQUIRED.map(n => runs.filter(r => r.name === n).sort((a, b) => (a.startedAt > b.startedAt ? 1 : -1)).pop());
    const passedAt = req.every(r => r && r.completedAt && ['SUCCESS', 'SKIPPED', 'NEUTRAL'].includes(r.conclusion))
      ? req.map(r => r.completedAt).sort().pop() : null;
    const failedAt = req.filter(r => r && r.conclusion === 'FAILURE').map(r => r.completedAt).sort()[0] || null;
    return { oid: i.commit.oid, committed: i.commit.committedDate, pushed: starts[0] || i.commit.committedDate, passedAt, failedAt };
  });
  p.autoMerge = items.filter(i => /Auto(Merge|Squash|Rebase)/.test(i.__typename)).map(i => ({ on: /Enabled/.test(i.__typename), at: i.createdAt, by: i.actor?.login }));
  p.end = p.mergedAt || p.closedAt || NOW;
  p.firstCommit = p.commits.map(c => c.committed).sort()[0] || p.createdAt;
}

const failedMain = new Set(runs.filter(r => r.workflowName === 'CI' && r.conclusion === 'failure').map(r => r.headSha));
const pairs = [];
for (const a of prs) {
  if (!a.mergedAt || a.baseRefName !== 'main' || a.mergedAt < from || a.mergedAt > to) continue;
  const T = a.mergedAt;
  for (const b of prs) {
    if (b === a || !(b.end > T) || !(b.firstCommit < T)) continue;
    // One session's branches (sloppod/<id>, sloppod/<id>-<name>) are one tree, which the notice skips.
    const tree = br => br.split('/')[1]?.split('-')[0];
    if (a.headRefName.startsWith('sloppod/') && tree(a.headRefName) === tree(b.headRefName)) continue;
    if (b.baseRefName === a.headRefName || a.baseRefName === b.headRefName) continue; // stacked
    const shared = [...a.fileSet].filter(f => b.fileSet.has(f));
    if (!shared.length) continue;
    const prOpen = b.createdAt < T;
    const head = b.commits.filter(c => c.pushed <= T).pop();
    const am = b.autoMerge.filter(e => e.at <= T).pop();
    const autoOn = !!(am && am.on);
    let state;
    if (!prOpen) state = 'no-pr-yet';
    else if (head && head.passedAt && head.passedAt <= T && autoOn) state = 'passed+auto';
    else if (autoOn) state = 'ci-running+auto';
    else if (head && head.passedAt && head.passedAt <= T) state = 'passed,no-auto';
    else state = 'ci-running,no-auto';
    const pushedAfter = b.commits.some(c => c.pushed > T && (!b.mergedAt || c.pushed <= b.mergedAt));
    const mergedHead = b.mergedAt ? b.commits.filter(c => c.pushed <= b.mergedAt).pop() : null;
    pairs.push({
      a: a.number, b: b.number, bBranch: b.headRefName, T, bEnd: b.end, bState: b.state,
      hours: H(t(b.end) - t(T)), state, autoOnAt: b.autoMerge.find(e => e.on)?.at || null,
      pushedAfter, shared: shared.length, sharedFiles: shared,
      bMergedBy: b.mergedBy?.login || null,
      bBrokeMain: b.mergeCommit ? failedMain.has(b.mergeCommit.oid) : false,
    });
  }
}
fs.writeFileSync('pairs.json', JSON.stringify(pairs, null, 1));
console.log('pairs', pairs.length);

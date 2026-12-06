// Usage: node stats.js pairs.json — summary numbers over pairs.json
const pairs = require(require('path').resolve(process.argv[2]));
const days = (Date.parse('2026-12-06T12:00:00Z') - Date.parse('2026-11-08T00:00:00Z')) / 864e5;
const q = (xs, p) => { const s = [...xs].sort((a, b) => a - b); return s.length ? s[Math.min(s.length - 1, Math.floor(p * s.length))] : null; };
const by = (xs, f) => xs.reduce((m, x) => ((m[f(x)] ??= []).push(x), m), {});
console.log(`pairs ${pairs.length} over ${days.toFixed(1)} days = ${(pairs.length / days).toFixed(2)}/day`);
console.log('distinct A', new Set(pairs.map(p => p.a)).size, 'distinct B', new Set(pairs.map(p => p.b)).size);
for (const [s, ps] of Object.entries(by(pairs, p => p.state))) {
  const h = ps.map(p => p.hours);
  const un = ps.filter(p => !p.pushedAfter && p.bState === 'MERGED');
  console.log(`${s.padEnd(20)} n=${String(ps.length).padStart(3)} hours p25=${q(h, .25)} p50=${q(h, .5)} p75=${q(h, .75)} max=${Math.max(...h)}  merged-without-push-after-A=${un.length}`);
}
const un = pairs.filter(p => p.state !== 'no-pr-yet' && !p.pushedAfter && p.bState === 'MERGED');
const h = un.map(p => p.hours * 60);
console.log(`\nPR open at A's merge and B merged with no push after it (CI never saw A): ${un.length}`);
console.log(`  window minutes p25=${q(h, .25)?.toFixed(0)} p50=${q(h, .5)?.toFixed(0)} p75=${q(h, .75)?.toFixed(0)} max=${Math.max(...h).toFixed(0)}`);
console.log('  buckets', Object.entries(by(h, m => m < 5 ? '<5m' : m < 15 ? '5-15m' : m < 30 ? '15-30m' : m < 60 ? '30-60m' : m < 180 ? '1-3h' : '>3h')).map(([k, v]) => `${k}:${v.length}`).join(' '));
console.log('  B broke main after merging:', un.filter(p => p.bBrokeMain).map(p => `${p.a}->${p.b}`));
console.log('all pairs where B broke main:', pairs.filter(p => p.bBrokeMain).map(p => `${p.a}->${p.b} ${p.state} pushedAfter=${p.pushedAfter}`));
console.log('\nper day (pairs / PR-open pairs / merged-unseen):');
for (const [d, ps] of Object.entries(by(pairs, p => p.T.slice(0, 10))).sort())
  console.log(' ', d, ps.length, ps.filter(p => p.state !== 'no-pr-yet').length, ps.filter(p => p.state !== 'no-pr-yet' && !p.pushedAfter && p.bState === 'MERGED').length);
for (const who of ['sl0pz', 'bo0tzz']) {
  const s = un.filter(p => p.bMergedBy === who), m = s.map(p => p.hours * 60);
  console.log(`unseen merged by ${who}: ${s.length}, minutes p50=${q(m, .5)?.toFixed(1)} max=${Math.max(...m).toFixed(0)}, under 1 min: ${m.filter(x => x < 1).length}, >=5 min: ${m.filter(x => x >= 5).length}`);
}
const open = pairs.filter(p => p.state !== 'no-pr-yet');
console.log(`PR open at T: ${open.length}; pushed after T: ${open.filter(p => p.pushedAfter).length}; closed unmerged: ${open.filter(p => p.bState !== 'MERGED').length}`);
console.log('no-pr-yet pushed after T:', pairs.filter(p => p.state === 'no-pr-yet' && p.pushedAfter).length, '/', pairs.filter(p => p.state === 'no-pr-yet').length);

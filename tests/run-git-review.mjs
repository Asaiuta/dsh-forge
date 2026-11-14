import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import path from 'node:path'
import { performance } from 'node:perf_hooks'
import { seedGit, runGit } from './lib/git-fixture.mjs'
import { readGitStatus, parseNumstat } from '../src/git-reader.ts'
import { readGitReview } from '../src/git-review.ts'
import { parsePatch, splitRows, rowWindow } from '../src/client/git-view-model.ts'
await fs.mkdir('.tmp-analysis/git-review', { recursive: true })
const workspace = await fs.mkdtemp(path.resolve('.tmp-analysis/git-review/repo-'))
await seedGit(workspace, { large: 10000 })
const calls = [], run = async (args, options) => { calls.push(args); return runGit(args, options) }
const start = performance.now(), status = await readGitStatus(workspace, run), statusMs = performance.now() - start
assert.equal(calls.length, 5, 'status command count is constant for 10,000 files')
assert.ok(status.changes.length >= 10000)
const staged = status.staged.find(e => e.path === 'src/audio/engine.ts'), changed = status.changes.find(e => e.path === staged.path)
assert.notEqual(staged, changed)
assert.equal(staged.status, 'M'); assert.equal(changed.status, 'M')
assert.deepEqual([staged.added, staged.removed, changed.added, changed.removed], [1, 1, 1, 1])
assert.deepEqual(parseNumstat('2\t1\t\0old.ts\0new.ts\0').get('new.ts'), { added: 2, removed: 1 })
for (const [scope, expected, absent] of [['staged', '+export const bufferSize = 1024;', 'crossfade = true'], ['worktree', '+export const crossfade = true;', 'bufferSize = 512']]) {
  const review = await readGitReview(workspace, staged.path, run, { scope })
  assert.ok(review.patch.includes(expected)); assert.ok(!review.patch.includes(absent))
  const checked = await runGit(['apply', '--reverse', '--check', ...(scope === 'staged' ? ['--cached'] : []), '-'], { cwd: workspace, input: review.patch })
  assert.equal(checked.exitCode, 0, checked.stderr)
}
const addition = await readGitReview(workspace, 'src/audio/device.ts', run, { untracked: true })
assert.equal(parsePatch(addition.patch).added, 3, 'untracked text is visible without staging')
const deletion = await readGitReview(workspace, 'src/audio/obsolete.ts', run)
assert.equal(parsePatch(deletion.patch).removed, 1)
const rename = await readGitReview(workspace, 'src/audio/output.ts', run, { scope: 'staged', original: 'src/audio/old-name.ts' })
assert.ok(parsePatch(rename.patch).metadata.some(x => x.startsWith('rename from')))
const binary = await readGitReview(workspace, 'binary.dat', run)
assert.ok(parsePatch(binary.patch).metadata.some(x => x.startsWith('Binary')))
const literal = await readGitReview(workspace, 'literal[1].ts', run)
assert.equal(parsePatch(literal.patch).added, 1, 'literal pathspecs preserve bracket filenames')
await assert.rejects(() => readGitReview(workspace, '../outside', run), /超出/)
await assert.rejects(() => readGitReview(workspace, 'README.md', run, { scope: 'HEAD~4' }), /scope/)
await assert.rejects(() => readGitReview(workspace, 'README.md', run, { context: 'huge' }), /context/)
const small = await readGitReview(workspace, 'src/audio/large.ts', run)
assert.ok(small.patch.length < 2000, 'distant changes omit the unchanged middle')
const expanded = await readGitReview(workspace, 'src/audio/large.ts', run, { context: 'all' })
const parseStart = performance.now(), parsed = parsePatch(expanded.patch), parseMs = performance.now() - parseStart
assert.equal(parsed.rows.filter(r => r.oldNo !== undefined).length, 30000)
assert.equal(parsed.rows.filter(r => r.newNo !== undefined).length, 30000)
assert.equal(splitRows(parsed.rows).filter(r => r.left?.oldNo).length, 30000)
assert.equal(splitRows(parsed.rows).filter(r => r.right?.newNo).length, 30000)
for (const size of [100, 1000, 10000, 100000]) {
  for (const top of [0, 1100, Math.max(0, size * 22 - 380)]) {
    const window = rowWindow(size, 22, top, 380)
    assert.ok(window.end - window.start <= 35)
    assert.equal(window.before + (window.end - window.start) * 22 + window.after, size * 22)
  }
}
const report = { workspace, statusEntries: status.total, statusCommands: 5, statusMs, expandedRows: parsed.rows.length, parseMs, collapsedBytes: Buffer.byteLength(small.patch), expandedBytes: Buffer.byteLength(expanded.patch), maximumVisibleDiffRows: 35 }
await fs.writeFile('.tmp-analysis/git-review/performance.json', JSON.stringify(report, null, 2))
console.log(JSON.stringify(report, null, 2))
console.log('PASS Git review: staged/worktree, rename, delete, untracked, binary, literal paths, patch applicability, 10,000 files and 30,000-line context')

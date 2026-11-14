/**
 * The post-edit audit must stop being dormant after the first edit.
 *
 * `peekTraceGraph` reads a process-local cache that nothing in a normal session
 * filled, so every edit reported `no_baseline` forever. The fix is a background
 * build on the first miss. This test pins the two halves that matter:
 *
 *   1. A cold workspace still reports `not_run`/`no_baseline` — the audit never
 *      blocks the edit that triggered it.
 *   2. The very next edit is audited against that graph, without anyone calling
 *      ff_trace first.
 *
 * If the warm-up is removed, (2) fails; if it is made synchronous, (1) turns
 * into `partial` and the "never block an edit" rule is gone.
 */
import { test, after } from 'node:test'
import assert from 'node:assert/strict'
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { createEditTool } from '../src/tools-edit.ts'
import { peekTraceGraph } from '../src/tools-trace.ts'

const temp = mkdtempSync(path.join(tmpdir(), 'forge-audit-prewarm-'))
const oldData = process.env.DSH_FORGE_DATA_DIR
process.env.DSH_FORGE_DATA_DIR = path.join(temp, 'data')
process.env.DSH_FORGE_INDEXER = 'off'
process.env.DSH_FORGE_AST_WORKERS = '0'
after(() => {
  if (oldData === undefined) delete process.env.DSH_FORGE_DATA_DIR
  else process.env.DSH_FORGE_DATA_DIR = oldData
  rmSync(temp, { recursive: true, force: true })
})

const pool = { peekMain: () => null, live: () => [] }
const edit = createEditTool(pool)

function workspace() {
  const root = path.join(temp, `ws-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`)
  mkdirSync(root, { recursive: true })
  // A callee exposing a global and a caller using it: exactly the shape the
  // audit resolves through the AST diff.
  writeFileSync(path.join(root, 'preload.js'), [
    'const api = { open() { return 1 } }',
    'window.bridgeApi = api',
    '',
  ].join('\n'))
  writeFileSync(path.join(root, 'renderer.js'), 'window.bridgeApi.open()\n')
  return {
    root,
    exec: { agent: { session: { header: { cwd: root, id: 'audit-prewarm' } } } },
  }
}

const auditOf = (result) => result.audit ?? result.check?.audit

test('a cold audit skips, warms in the background, and the next edit is audited', async () => {
  const { root, exec } = workspace()
  assert.equal(peekTraceGraph(root), undefined, 'a fresh workspace has no cached graph')

  const first = await edit.execute({
    path: 'preload.js',
    find: 'const api = { open() { return 1 } }',
    replaceWith: 'const api = { opened() { return 1 } }',
    reason: 'rename the exposed member',
  }, exec)

  const firstAudit = auditOf(first)
  assert.ok(firstAudit, `the edit reply must carry an audit entry: ${JSON.stringify(first).slice(0, 200)}`)
  assert.equal(firstAudit.status, 'not_run')
  assert.equal(firstAudit.reason, 'no_baseline',
    'a cold audit is skipped, never paid for on the caller path')

  // The warm build was started, not awaited. Wait for it the way a real session
  // waits: another edit arriving later.
  const deadline = Date.now() + 30_000
  while (peekTraceGraph(root) === undefined && Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 50))
  }
  assert.notEqual(peekTraceGraph(root), undefined,
    'the first miss must start a background build — without it the audit stays dormant for the whole process')

  const second = await edit.execute({
    path: 'preload.js',
    find: 'window.bridgeApi = api',
    replaceWith: 'window.bridgeApi = api\n',
    reason: 'touch the file again so the now-warm graph is used',
  }, exec)

  const secondAudit = auditOf(second)
  assert.ok(secondAudit, `second reply must carry an audit: ${JSON.stringify(second).slice(0, 200)}`)
  // The point is that the audit *examined the graph*, not the verdict it reached:
  // with a warm graph this fixture is `not_applicable` (no bridge surface in a
  // two-file workspace), which is a real answer. `no_baseline` is not.
  assert.notEqual(secondAudit.reason, 'no_baseline',
    'with the graph warm, the audit must consult it instead of reporting no_baseline forever')
  assert.equal(secondAudit.baseline?.source, 'cached-graph',
    'the second audit must be backed by the graph the first edit warmed')
  assert.ok(secondAudit.baseline?.snapshotId, 'a real baseline snapshot answers the second audit')
})

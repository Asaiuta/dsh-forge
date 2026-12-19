/**
 * The ledger tab's read model, end to end through the HTTP route.
 *
 * The route is the only thing the browser half talks to, so the probe goes
 * through it rather than through `ledger.ts`: a store that lists batches but
 * renders no diff, or a diff that loses its hunk, would pass a unit test of the
 * store and still show an empty tab.
 *
 * The workspace and the data directory are both minted inside the repository so
 * the probe never touches the user's real `~/.dsh/forge` or their %TEMP%.
 */

import assert from 'node:assert/strict'
import { mkdirSync, mkdtempSync, rmSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { Context } from '@deepseek-ai/cordis'

const repoRoot = fileURLToPath(new URL('..', import.meta.url))
const sandbox = mkdtempSync(path.join(repoRoot, '.tmp-ledger-test-'))
process.env.DSH_FORGE_DATA_DIR = path.join(sandbox, 'data')

const { putBlob, recordBatch, storeFor } = await import(new URL('../src/ledger.ts', import.meta.url).href)
const { createLedgerHandler } = await import(new URL('../src/http-plugin.ts', import.meta.url).href)
let resolveSessionScope

let passed = 0
function ok(label) {
  passed++
  console.log(`  ok ${passed} - ${label}`)
}

/** Call the route the way the web server does and return what it wrote. */
async function call(url) {
  const out = {}
  await createLedgerHandler({ resolveSessionScope })({ method: 'GET', url }, {
    writeHead: (status) => { out.status = status },
    end: (body) => { out.body = JSON.parse(body) },
  })
  return out
}

try {
  const workspace = path.join(sandbox, 'workspace')
  mkdirSync(workspace, { recursive: true })
  const agentContext = await new Promise(resolve => {
    new Context().plugin({ apply(ctx) { resolve(ctx) } })
  })
  const agent = { id: 'probe-agent', ctx: agentContext, session: { header: { id: 'probe-session', cwd: workspace } } }
  const otherAgent = { ...agent, id: 'other-agent', session: { header: { id: 'other-session', cwd: workspace } } }
  resolveSessionScope = sessionId => {
    const current = [agent, otherAgent].find(item => item.session.header.id === sessionId)
    if (!current) throw new Error('session is not active')
    return { sessionId, agentId: current.id, agent: current, rootSessionId: sessionId, rootAgentId: current.id, agentName: 'probe', workspace }
  }
  const store = storeFor(workspace)
  const before = putBlob(store, Buffer.from('alpha\nbeta\ngamma\n', 'utf8')).id
  const after = putBlob(store, Buffer.from('alpha\nBETA\ngamma\n', 'utf8')).id
  recordBatch(store, {
    kind: 'edit',
    reason: 'probe batch',
    actor: 'probe-session',
    dsh: { sessionId: 'probe-session', agentId: 'probe-agent', rootSessionId: 'probe-session', agentName: 'probe', teamId: 'probe-agent' },
    nodes: [{ file: 'x.txt', op: 'update', before, after, bytes: 17, eol: 'LF', bom: false }],
  })

  const query = `/forge-ledger?sessionId=probe-session&workspace=${encodeURIComponent(workspace)}`
  const list = await call(query)
  assert.equal(list.status, 200, list.body.error)
  assert.equal(list.body.total, 1, 'the recorded batch must be listed')
  const row = list.body.batches[0]
  assert.equal(row.id, 1)
  assert.equal(row.kind, 'edit')
  assert.equal(row.reason, 'probe batch')
  assert.deepEqual(row.files.map((file) => file.file), ['x.txt'])
  assert.equal(row.check, undefined, 'a batch with no archived record carries no badge')
  assert.equal(typeof row.ts, 'number')
  assert.equal(row.dsh.sessionId, 'probe-session')
  ok('the list carries id, kind, reason and files, newest first')

  const detail = await call(`${query}&batch=${String(row.id)}`)
  assert.equal(detail.status, 200, detail.body.error)
  assert.equal(detail.body.nodes.length, 1)
  const node = detail.body.nodes[0]
  assert.equal(node.file, 'x.txt')
  assert.equal(node.binary, false)
  assert.equal(node.truncated, false)
  assert.match(node.diff, /^--- a\/x\.txt$/m)
  assert.match(node.diff, /^\+BETA$/m)
  assert.match(node.diff, /^-beta$/m)
  ok('an opened batch renders the snapshot diff with its hunk markers')

  const newest = await call(`${query}&limit=1`)
  assert.equal(newest.body.total, 1)
  assert.equal(newest.body.batches.length, 1)
  assert.equal(newest.body.workspace, store.root, 'the route answers with the canonical root it read')
  ok('limit bounds the list and the answer names the canonical workspace')

  recordBatch(store, {
    kind: 'edit',
    reason: 'team task batch',
    actor: 'child-session',
    dsh: {
      sessionId: 'child-session', agentId: 'child-session', rootSessionId: 'probe-session', agentName: 'lead/parser',
      parentAgentName: 'lead', teamId: 'probe-agent',
      task: { id: 'task-7', revision: 4, subject: 'Implement parser', ownerId: 'child-session' },
    },
    nodes: [{ file: 'y.txt', op: 'create', before: null, after, bytes: 17, eol: 'LF', bom: false }],
  })
  const teamQuery = `${query}&teamId=probe-agent&teamTaskId=task-7&agentName=lead%2Fparser&parentAgentName=lead`
  const team = await call(teamQuery)
  assert.equal(team.status, 200, team.body.error)
  assert.equal(team.body.total, 1)
  assert.equal(team.body.batches[0].dsh.task.subject, 'Implement parser')
  assert.equal(team.body.batches[0].dsh.task.revision, 4)
  const signerFiltered = await call(`${query}&actor=probe-session`)
  assert.equal(signerFiltered.body.total, 1)
  assert.deepEqual(signerFiltered.body.signers.map(signer => signer.sessionId).sort(), ['child-session', 'probe-session'])
  const wrongTeam = await call(`${query}&teamId=another-root`)
  assert.equal(wrongTeam.body.total, 0)
  ok('DSH Team, Team task, Agent and parent filters return the recorded origin')

  const firstPage = await call(`${query}&limit=1`)
  assert.equal(firstPage.status, 200, firstPage.body.error)
  assert.deepEqual(firstPage.body.batches.map(batch => batch.id), [2])
  assert.ok(firstPage.body.nextCursor)
  const nextPage = `&limit=1&cursor=${encodeURIComponent(firstPage.body.nextCursor)}`
  const continued = await call(query + nextPage)
  assert.equal(continued.status, 200, continued.body.error)
  assert.deepEqual(continued.body.batches.map(batch => batch.id), [1])
  const differentSession = await call(query.replace('sessionId=probe-session', 'sessionId=other-session') + nextPage)
  assert.equal(differentSession.status, 409)
  ok('a live Cordis context supports pagination with a cursor bound to the session tree')
} finally {
  rmSync(sandbox, { recursive: true, force: true })
  delete process.env.DSH_FORGE_DATA_DIR
}

console.log(`\n${passed} checks passed`)

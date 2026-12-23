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
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync, unlinkSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { Context } from '@deepseek-ai/cordis'

const repoRoot = fileURLToPath(new URL('..', import.meta.url))
const sandbox = mkdtempSync(path.join(repoRoot, '.tmp-ledger-test-'))
process.env.DSH_FORGE_DATA_DIR = path.join(sandbox, 'data')

const { putBlob, recordBatch, storeFor, workspaceKey } = await import(new URL('../src/ledger.ts', import.meta.url).href)
const { apply, createLedgerHandler } = await import(new URL('../src/http-plugin.ts', import.meta.url).href)
const { SidecarCallError } = await import(new URL('../src/sidecar.ts', import.meta.url).href)
const { appendRecord, applicabilityOf, matchesInput, sha256Bytes, VERIFICATION_SCHEMA } = await import(new URL('../src/verification.ts', import.meta.url).href)
const { ledgerList } = await import(new URL('../src/ledger-api.ts', import.meta.url).href)
let resolveSessionScope

let passed = 0
function ok(label) {
  passed++
  console.log(`  ok ${passed} - ${label}`)
}

/** Call the route the way the web server does and return what it wrote. */
async function call(url, sidecarPath) {
  const out = {}
  await createLedgerHandler({ resolveSessionScope, sidecarPath })({ method: 'GET', url }, {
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
  const plans=createLedgerHandler({resolveSessionScope,guard:async exec=>exec})
  async function plan(method, args, headers={}) {
    const write=method==='POST'
    const url=write ? '/forge-ledger' : query+'&'+new URLSearchParams(args)
    const body=JSON.stringify({sessionId:'probe-session',workspace,...args})
    const request={method,url,headers:{host:'localhost',origin:'http://localhost','content-type':'application/json',...headers},async *[Symbol.asyncIterator](){yield Buffer.from(body)}}
    const res={}
    await plans(request,{writeHead:status=>{res.status=status},end:bytes=>{res.body=JSON.parse(bytes)}})
    return res
  }
  assert.equal((await plan('GET',{project:'register',name:'Oops'})).status,400)
  assert.equal((await plan('POST',{project:'register',name:'Oops'},{origin:'http://example.invalid'})).status,400)
  assert.equal((await plan('POST',{project:'register',name:'Oops',root:repoRoot})).status,400)
  const created = await plan('POST',{project:'register',name:'Release'})
  assert.equal(created.status,200,created.body.error)
  const {projectId} = created.body
  const task = {project:'todo',text:'Ship',status:'in_progress',projectId,revision:1}
  assert.equal((await plan('POST',task)).body.todoId,1)
  assert.equal((await plan('POST',task)).status,409)
  assert.equal((await plan('GET',{project:'info',projectId})).body.todos[0].status,'in_progress')
  assert.equal((await plan('GET',{project:'list',text:'release'})).body.total,1)
  assert.equal((await plan('GET',{project:'canvas',projectId})).body.canvas.semanticComplete,false)
  assert.equal((await plan('POST',{project:'archive',projectId,revision:2})).body.archived,true)
  assert.equal((await plan('POST',{project:'restore',projectId,revision:3})).body.archived,false)
  ok('project HTTP enforces scope, methods, revision conflicts and same-origin metadata changes')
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

  const src = path.join(workspace, 'removed.ts')
  const original = Buffer.from('function replaced() { return 1 }\nfunction retired() {}\n')
  const changed = Buffer.from('function replaced() { return 2 }\nfunction added() {}\n')
  const left = putBlob(store, original).id
  const right = putBlob(store, changed).id
  writeFileSync(src, changed)
  const origin = { sessionId: 'probe-session', agentId: 'probe-agent', rootSessionId: 'probe-session', agentName: 'probe' }
  recordBatch(store, {
    kind: 'edit', reason: 'change three symbols', actor: 'probe-session', dsh: origin,
    nodes: [{ file: 'removed.ts', op: 'update', before: left, after: right, bytes: changed.length, eol: 'LF', bom: false }],
  })
  unlinkSync(src)
  const withSymbols = query + '&batch=3&symbols=1'
  assert.equal((await call(query + '&symbols=1')).status, 400)
  const result = await call(withSymbols)
  assert.equal(result.status, 200)
  assert.equal(result.body.symbolStatus, 'complete', JSON.stringify(result.body))
  assert.deepEqual(result.body.nodes[0].symbols.map(s => [s.qualifiedName, s.change]), [
    ['added', 'added'], ['replaced', 'modified'], ['retired', 'removed'],
  ])
  assert.match(result.body.nodes[0].diff, /\+function added/)
  assert.equal((await call(withSymbols.replace('probe-session','other-session'))).status, 404)
  assert.equal((await call(query + '&batch=3')).body.symbolStatus, undefined)
  const offline = await call(withSymbols, () => path.join(sandbox, 'no-engine'))
  assert.equal(offline.body.symbolStatus, 'unavailable')
  assert.match(offline.body.nodes[0].diff, /replaced/)
  ok('snapshot symbol summaries survive source deletion, require the active session and degrade to line diffs offline')
  const extra = putBlob(store, Buffer.from('function replaced() { return 3 }\nfunction added() {}\n')).id
  const update = (after, before = right) => ({file:'removed.ts',op:'update',before,after,bytes:57,eol:'LF',bom:false})
  recordBatch(store,{kind:'edit',reason:'<script>pipeline</script>',actor:'child-session', dsh:{
    ...origin,sessionId:'child-session',agentId:'child-session',agentName:'lead/parser',parentAgentName:'lead',teamId:'team-root',
    task:{id:'task-3',revision:2,subject:'Report',ownerId:'child-session'},
  },nodes:[update(extra)]})
  const exported = await call(query + '&action=export&fromBatch=3&toBatch=4&includePatch=1')
  assert.equal(exported.status,200,exported.body.error)
  assert.equal(exported.body.complete,true)
  assert.equal(exported.body.files,1)
  assert.equal(exported.body.batches,2)
  assert.match(exported.body.markdown,/lead\/parser.*lead.*team-root.*task-3/)
  assert.match(exported.body.markdown,/modified function replaced/)
  assert.match(exported.body.markdown,/return 1/)
  assert.match(exported.body.markdown,/return 3/)
  assert.doesNotMatch(exported.body.markdown,/return 2|<script>|probe batch/)
  const other = await call(query.replace('probe-session','other-session') + '&action=export')
  assert.equal(other.body.matched,0)
  assert.doesNotMatch(other.body.markdown,/removed\.ts|child-session/)
  assert.equal((await call(query + '&action=export&fromBatch=4&toBatch=3')).status,400)
  assert.equal((await call(query + '&action=export&batch=3')).status,400)
  recordBatch(store,{kind:'edit',reason:'gap',actor:'probe-session',dsh:origin,nodes:[update(right,left)]})
  const gap = await call(query + '&action=export&fromBatch=3&includePatch=1')
  assert.equal(gap.body.complete,false)
  assert.match(gap.body.markdown,/snapshotChainGap/)
  assert.doesNotMatch(gap.body.markdown,/return 1/)
  ok('session reports carry attribution and net diffs, preserve gaps and refuse conflicting scopes')
  writeFileSync(path.join(store.blobsDir, right + '.gz'), 'broken')
  const corrupt = await call(withSymbols)
  assert.equal(corrupt.body.symbolStatus, 'partial')
  assert.equal(corrupt.body.nodes[0].symbolSkipped, 'corruptBlob')
  assert.equal(corrupt.body.nodes[0].symbols, undefined)
  assert.equal(corrupt.body.nodes[0].unreadable, true)
  ok('a broken blob does not present changes as a removed file')

  // --- Bug 1 regression: matchesInput / applicabilityOf on symlink/junction and non-canonical roots ---
  {
    const realWs = path.join(sandbox, 'RealWorkspace')
    const linkWs = path.join(sandbox, 'LinkWorkspace')
    const outsideDir = path.join(sandbox, 'OutsideTarget')
    mkdirSync(path.join(realWs, 'sub'), { recursive: true })
    mkdirSync(outsideDir, { recursive: true })
    symlinkSync(realWs, linkWs, process.platform === 'win32' ? 'junction' : 'dir')
    const trackedBytes = Buffer.from('export const ok = true\n', 'utf8')
    const trackedFile = path.join(realWs, 'sub', 'app.ts')
    writeFileSync(trackedFile, trackedBytes)
    writeFileSync(path.join(outsideDir, 'secret.ts'), 'export const secret = 1\n')
    const innerLink = path.join(realWs, 'sub', 'escape')
    symlinkSync(outsideDir, innerLink, process.platform === 'win32' ? 'junction' : 'dir')

    // Persist an alias store whose workspace.json keeps the symlink/junction path (ledger.ts:108).
    const aliasKeyDir = path.join(process.env.DSH_FORGE_DATA_DIR, 'snapshots', workspaceKey(linkWs))
    mkdirSync(aliasKeyDir, { recursive: true })
    writeFileSync(path.join(aliasKeyDir, 'workspace.json'), JSON.stringify({ root: linkWs }))
    const aliasStore = storeFor(realWs)
    assert.equal(aliasStore.root, linkWs, 'storeFor preserves historical alias/junction root')

    const trackedHash = sha256Bytes(trackedBytes)
    const trackedBlob = putBlob(aliasStore, trackedBytes).id
    const aliasBatch = recordBatch(aliasStore, {
      kind: 'edit', reason: 'alias root edit', actor: 'probe-session', dsh: origin,
      nodes: [{ file: 'sub/app.ts', op: 'create', before: null, after: trackedBlob, bytes: trackedBytes.length, eol: 'LF', bom: false }],
    })
    const record = {
      schema: VERIFICATION_SCHEMA,
      id: 'alias-root-check-1',
      workspaceId: workspaceKey(realWs),
      batchIds: [aliasBatch.id],
      afterHashes: [
        { file: 'sub/app.ts', hash: trackedHash, bytes: trackedBytes.length },
        { file: 'sub/deleted.ts', hash: null },
      ],
      dependencyScope: { selected: 1, added: 0, unresolved: 0, limited: false },
      missingCandidates: ['sub/absent.ts', 'missing-dir/other.ts'],
      checks: [{ id: 'tests', kind: 'tests', status: 'passed', coverage: { files: 1 }, findings: [] }],
      requiredChecks: ['tests'],
      startedAt: new Date().toISOString(),
      finishedAt: new Date().toISOString(),
      provenance: 'host-execution',
    }
    const appended = await appendRecord(aliasStore, realWs, record)
    assert.equal(appended.ok, true)

    assert.equal(matchesInput(linkWs, { file: 'sub/app.ts', hash: trackedHash, bytes: trackedBytes.length }), true)
    assert.equal(matchesInput(linkWs, { file: 'sub/deleted.ts', hash: null }), true)
    assert.equal(applicabilityOf(record, linkWs).effective, 'passed')
    assert.deepEqual(applicabilityOf(record, linkWs).drifted, [])
    if (process.platform === 'win32') {
      assert.equal(applicabilityOf(record, linkWs.toLowerCase()).effective, 'passed')
      assert.equal(applicabilityOf(record, realWs.toLowerCase()).effective, 'passed')
    }
    const listed = ledgerList(realWs)
    assert.equal(listed.batches[0].check?.effective, 'passed', 'ledgerList over alias/junction store keeps valid verification passed')
    assert.equal(listed.batches[0].check?.applicable, true)

    // Redirected inputs and traversal still fail closed.
    assert.equal(matchesInput(linkWs, { file: '../OutsideTarget/secret.ts', hash: null }), false)
    assert.equal(matchesInput(linkWs, { file: 'sub/escape/secret.ts', hash: sha256Bytes(Buffer.from('export const secret = 1\n')) }), false)
    assert.equal(matchesInput(linkWs, { file: 'sub/escape/nonexistent.ts', hash: null }), false)

    // Missing candidate creation and tracked file deletion still mark stale.
    const absentFile = path.join(realWs, 'sub', 'absent.ts')
    writeFileSync(absentFile, 'export const created = true\n')
    const afterCreate = applicabilityOf(record, linkWs)
    assert.equal(afterCreate.effective, 'stale')
    assert.deepEqual(afterCreate.drifted, ['sub/absent.ts'])
    unlinkSync(absentFile)
    assert.equal(applicabilityOf(record, linkWs).effective, 'passed')

    unlinkSync(trackedFile)
    const afterDelete = applicabilityOf(record, linkWs)
    assert.equal(afterDelete.effective, 'stale')
    assert.deepEqual(afterDelete.drifted, ['sub/app.ts'])
    ok('matchesInput and applicabilityOf canonicalize workspace roots without breaking fail-closed checks')
  }

  // --- Bug 2 regression: ledgerEngine keeps sidecar warm, expires on idle, recovers on crash, disposes cleanly ---
  {
    const instances = []
    let mode = 'ok'
    let binaryName = 'engine-v1'
    const warm = createLedgerHandler({
      resolveSessionScope,
      guard: async exec => exec,
      sidecarPath: () => binaryName,
      idleTimeoutMs: 150,
      createSidecar: (binaryPath) => {
        const state = { binaryPath, runs: 0, disposed: 0, idleStates: [] }
        instances.push(state)
        return {
          async run(req) {
            state.runs++
            if (mode === 'app-error') {
              throw new SidecarCallError({ code: 'EREV', message: 'revision conflict', recover: 'retry' })
            }
            if (mode === 'crash') {
              throw new Error('forge-core exited (SIGKILL)')
            }
            return { rendered: '', value: { echo: req.action, instance: instances.length } }
          },
          dispose() { state.disposed++ },
          setIdle(idle) { state.idleStates.push(idle) },
        }
      },
    })

    const hit = async (action = 'list') => {
      const out = {}
      await warm({ method: 'GET', url: `${query}&project=${action}` }, {
        writeHead: status => { out.status = status },
        end: body => { out.body = JSON.parse(body) },
      })
      return out
    }

    // 4 sequential requests reuse a single warm sidecar.
    for (let i = 0; i < 4; i++) {
      const res = await hit('list')
      assert.equal(res.status, 200, res.body.error)
      assert.equal(res.body.instance, 1)
    }
    assert.equal(instances.length, 1)
    assert.equal(instances[0].runs, 4)
    assert.equal(instances[0].disposed, 0)
    assert.equal(instances[0].idleStates.at(-1), true)

    // Application-level SidecarCallError keeps the warm sidecar alive.
    mode = 'app-error'
    assert.equal((await hit('list')).status, 409)
    mode = 'ok'
    assert.equal((await hit('list')).body.instance, 1)
    assert.equal(instances.length, 1)
    assert.equal(instances[0].disposed, 0)

    // Requests arriving before idle TTL reset the timer and keep reusing the same instance.
    await new Promise(resolve => setTimeout(resolve, 50))
    assert.equal((await hit('list')).body.instance, 1)
    await new Promise(resolve => setTimeout(resolve, 50))
    assert.equal((await hit('list')).body.instance, 1)
    assert.equal(instances.length, 1)
    assert.equal(instances[0].disposed, 0)

    // After idle TTL elapses, sidecar is disposed and the next request spawns a fresh one.
    await new Promise(resolve => setTimeout(resolve, 230))
    assert.equal(instances[0].disposed, 1)
    assert.equal((await hit('list')).body.instance, 2)
    assert.equal(instances.length, 2)
    assert.equal(instances[1].disposed, 0)

    // Transport / crash error immediately clears cached sidecar so the next request respawns cleanly.
    mode = 'crash'
    assert.equal((await hit('list')).status, 503)
    assert.equal(instances[1].disposed, 1)
    mode = 'ok'
    const recovered = await hit('list')
    assert.equal(recovered.status, 200, recovered.body.error)
    assert.equal(recovered.body.instance, 3)
    assert.equal(instances.length, 3)

    // Changing sidecarPath disposes old idle instance and spawns one for the new binary.
    binaryName = 'engine-v2'
    const switched = await hit('list')
    assert.equal(switched.status, 200)
    assert.equal(instances[2].disposed, 1)
    assert.equal(instances.length, 4)
    assert.equal(instances[3].binaryPath, 'engine-v2')

    // Explicit dispose cancels timer and disposes immediately (and is idempotent).
    warm.dispose()
    warm.dispose()
    assert.equal(instances[3].disposed, 1)

    // Mounted Cordis plugin disposes ledger engine on fiber disposal and registers ctx.on('dispose').
    const disposeListeners = []
    const effectDisposers = []
    apply({
      configEditor: { entries: () => [] },
      get: name => name === 'agents' ? { list: () => [agent] } : undefined,
      on: (event, listener) => { if (event === 'dispose') disposeListeners.push(listener); return () => {} },
      webServer: { register: () => () => {} },
      effect: setup => { for (const disposer of setup()) if (typeof disposer === 'function') effectDisposers.push(disposer) },
    })
    assert.equal(disposeListeners.length, 1)
    for (const fn of disposeListeners) fn()
    for (const fn of effectDisposers) fn()

    const mountedRoutes = new Map()
    const mountedCtx = new Context()
    mountedCtx.provide('webServer', {
      register(route) {
        mountedRoutes.set(route.path, route.handler)
        return () => { mountedRoutes.delete(route.path) }
      },
    })
    mountedCtx.provide('configEditor', { entries: () => [] })
    mountedCtx.provide('agents', { list: () => [agent] })
    const fork = mountedCtx.plugin({ name: 'dsh-forge-ng-http-test', inject: ['webServer', 'configEditor'], apply })
    await new Promise(resolve => setImmediate(resolve))
    assert.ok(mountedRoutes.has('/forge-ledger'))
    const mountedRes = {}
    await mountedRoutes.get('/forge-ledger')({ method: 'GET', url: `${query}&action=export` }, {
      writeHead: status => { mountedRes.status = status },
      end: body => { mountedRes.body = JSON.parse(body) },
    })
    assert.equal(mountedRes.status, 200, mountedRes.body.error)
    await fork.dispose()
    assert.equal(mountedRoutes.has('/forge-ledger'), false)
    ok('ledgerEngine reuses warm sidecar, enforces idle TTL, recovers after crashes and disposes with Cordis')
  }
} finally {
  rmSync(sandbox, { recursive: true, force: true })
  delete process.env.DSH_FORGE_DATA_DIR
}

console.log(`\n${passed} checks passed`)

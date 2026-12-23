import assert from 'node:assert/strict'
import { test } from 'node:test'
import { createGovernanceTools } from '../src-ng/govern-pack.ts'
import { createFileOpsTool } from '../src-ng/tools-file-ops.ts'
import { createBashOutputTool, createBashTool } from '../src-ng/tools-bash.ts'
import { createVerifyTool } from '../src-ng/verify.ts'
import { createDiscovery } from '../src-ng/discovery.ts'
import { parseQueryDsl } from '../src-ng/query-dsl.ts'
import * as tools from '../src-ng/tools.ts'
import { defineForgeTool } from '../src-ng/host.ts'

const root = 'C:\\forge-boundary-fixture'
const workdirOf = () => root

function createSidecar() {
  const requests = []
  return {
    requests,
    async run(request) {
      requests.push(request)
      if (request.method === 'recoveryTargets') return { rendered: 'ok', value: { files: [] } }
      if (request.method === 'rollback' && request.dryRun === true) {
        return { rendered: 'plan', value: { status: 'plan', planRevision: 'plan-rev-1', items: [{ file: 'a.ts', action: 'restore' }] } }
      }
      if (request.method === 'replaceTargets') {
        return { rendered: 'ok', value: { files: ['a.ts'], planRevision: 'replace-rev-1' } }
      }
      if (request.method === 'editCapsuleTargets') {
        return { rendered: 'ok', value: { files: ['a.ts'] } }
      }
      if (request.method === 'writeTargets') {
        return { rendered: 'ok', value: { files: ['a.ts'] } }
      }
      const value = request.method === 'query' ? { items: [], count: 0, complete: true, sources: [], notes: [] }
        : { status: 'ok', files: [] }
      return { rendered: 'ok', value }
    },
  }
}

const keys = parameters => Object.keys(parameters).sort()

// ---------------------------------------------------------------------------
// 5-mode upstream payload synthesizers
// ---------------------------------------------------------------------------

function makeStrictNull(schema, given) {
  if (given === undefined) return null
  if (schema.type === 'array') return given.map(item => makeStrictNull(schema.items, item))
  if (schema.type !== 'object' || !schema.properties) return given
  const required = new Set(schema.required ?? [])
  return Object.fromEntries(Object.entries(schema.properties).map(([key, child]) => {
    if (given[key] === undefined) {
      assert.ok(!required.has(key), `missing required key ${key}`)
      return [key, null]
    }
    return [key, makeStrictNull(child, given[key])]
  }))
}

function placeholderZero(schema) {
  if (schema.enum) return schema.enum[0]
  switch (schema.type) {
    case 'string': return ''
    case 'integer': case 'number': return 0
    case 'boolean': return false
    case 'array': return []
    case 'object': return padZero(schema, {})
    default: return null
  }
}

function padZero(schema, given) {
  if (given === undefined) return placeholderZero(schema)
  if (schema.type === 'array') return given.map(item => padZero(schema.items, item))
  if (schema.type === 'object' && schema.properties) {
    return Object.fromEntries(Object.entries(schema.properties).map(([key, child]) => [key, padZero(child, given[key])]))
  }
  return given
}

function placeholderAdversarial(schema, key, inUnusedBranch = false) {
  if (schema.enum) {
    // Pick non-first enum for cross-action / cross-mode fillers to prove
    // discriminator-irrelevant fields are stripped regardless of enum choice.
    if (['indent', 'view'].includes(key)) return schema.enum.at(-1)
    if (['match', 'status', 'scope'].includes(key) && inUnusedBranch) return schema.enum.at(-1)
    return schema.enum[0]
  }
  switch (schema.type) {
    case 'string':
      if (key === 'planRevision') return 'none'
      if (key === 'argsJson' && inUnusedBranch) return '[]'
      if (key === 'expectJson' && inUnusedBranch) return 'null'
      if (key === 'suite' && inUnusedBranch) return 'lib'
      return ''
    case 'integer': case 'number':
      if (key === 'maxReplacements' && inUnusedBranch) return 100
      if (key === 'drift' && inUnusedBranch) return 5
      return 0
    case 'boolean': return false
    case 'array': return []
    case 'object': return padAdversarial(schema, {}, key, true)
    default: return null
  }
}

function padAdversarial(schema, given, parentKey = '', inUnusedBranch = false) {
  if (given === undefined) return placeholderAdversarial(schema, parentKey, inUnusedBranch)
  if (schema.type === 'array') return given.map(item => padAdversarial(schema.items, item, parentKey, inUnusedBranch))
  if (schema.type === 'object' && schema.properties) {
    const unusedMatch = given.files === undefined || (Array.isArray(given.files) && given.files.every(f => f.steps?.every(s => s.find === undefined)))
    const unusedStatus = given.action !== undefined && given.action !== 'todo'
    const unusedScope = given.operation !== 'replace'
    const unusedDrift = given.target === undefined || given.expect === undefined
    const unusedVerifyFn = given.kind === 'rust'
    const unusedVerifySuite = given.kind === 'javascript' || given.kind === 'python'
    return Object.fromEntries(Object.entries(schema.properties).map(([key, child]) =>
      [key, padAdversarial(
        child,
        given[key],
        key,
        inUnusedBranch
          || (key === 'match' && unusedMatch)
          || (key === 'status' && unusedStatus)
          || (key === 'scope' && unusedScope)
          || (key === 'drift' && unusedDrift)
          || ((key === 'argsJson' || key === 'expectJson') && unusedVerifyFn)
          || (key === 'suite' && unusedVerifySuite),
      )]))
  }
  return given
}

function padHybrid(schema, given, depth = 0) {
  if (given === undefined) return undefined
  if (schema.type === 'array') return given.map((item, idx) => padHybrid(schema.items, item, depth + idx))
  if (schema.type !== 'object' || !schema.properties) return given
  const required = new Set(schema.required ?? [])
  const out = {}
  const entries = Object.entries(schema.properties)
  entries.forEach(([key, child], idx) => {
    if (given[key] !== undefined) {
      out[key] = padHybrid(child, given[key], depth + 1)
      return
    }
    if (required.has(key)) return
    // Mix null, zero-placeholder, and omitted keys across siblings.
    const bucket = (idx + depth) % 3
    if (bucket === 0) out[key] = null
    else if (bucket === 1) out[key] = placeholderZero(child)
    // bucket === 2: intentionally omitted (proves no fullyFilled cliff)
  })
  return out
}

const MODES = {
  sparse: (_schema, intent) => structuredClone(intent),
  'strict-null': (schema, intent) => makeStrictNull(schema, intent),
  'forced-zero': (schema, intent) => padZero(schema, intent),
  'forced-adversarial': (schema, intent) => padAdversarial(schema, intent),
  hybrid: (schema, intent) => padHybrid(schema, intent),
}

// ---------------------------------------------------------------------------
// Schema invariants & DSL parser tests
// ---------------------------------------------------------------------------

test('every forge tool exposes a strict-safe closed schema with lean forge_query wire surface', () => {
  function check(schema) {
    assert.ok(schema.type, 'no untyped JSON nodes')
    assert.equal(schema.oneOf, undefined)
    if (schema.type === 'object') {
      assert.equal(schema.additionalProperties, false)
      for (const child of Object.values(schema.properties)) check(child)
    } else if (schema.type === 'array') check(schema.items)
  }
  const sidecar = createSidecar()
  const factories = [
    tools.createQueryTool(sidecar, { workdirOf }),
    tools.createEditTool(sidecar, { workdirOf }),
    tools.createResolveTool(sidecar),
    tools.createProjectTool(sidecar),
    createFileOpsTool(sidecar),
    ...createGovernanceTools(sidecar),
    createDiscovery(() => true).tool,
    createBashTool('bash', {}),
    createBashOutputTool(),
    createVerifyTool(createBashTool('bash', {})),
  ]
  for (const factory of factories) check(defineForgeTool(factory).parameters)

  const queryParams = defineForgeTool(tools.createQueryTool(sidecar, { workdirOf })).parameters
  assert.deepEqual(keys(queryParams.properties), ['query', 'reason', 'teamTaskId'])
  assert.deepEqual(queryParams.required, ['query'])

  const editStep = defineForgeTool(tools.createEditTool(sidecar, { workdirOf })).parameters.properties.files.items.properties.steps.items.properties
  assert.equal(editStep.operation.enum[0], 'none')
  assert.equal(editStep.scope.enum[0], 'full')

  const projectParams = defineForgeTool(tools.createProjectTool(sidecar)).parameters.properties
  assert.equal(projectParams.done, undefined)
  assert.deepEqual(projectParams.status.enum, ['unchanged', 'open', 'in_progress', 'blocked', 'done'])

  const resolveParams = defineForgeTool(tools.createResolveTool(sidecar)).parameters
  assert.deepEqual(keys(resolveParams.properties), ['choice', 'receipt', 'teamTaskId', 'ticket'])
  assert.deepEqual([...resolveParams.required].sort(), ['choice', 'ticket'])
})

test('forge_query teaches batching in descriptions, argument recovery and the first executable example', async () => {
  const sidecar = createSidecar()
  const factory = tools.createQueryTool(sidecar, { workdirOf })
  const query = defineForgeTool(factory)
  const example = 'read(["a.ts:1-30","b.ts#render"])'
  for (const text of [query.description, factory.argumentHelp]) {
    assert.ok(text.includes(example) && text.indexOf(example) < text.indexOf('search('))
    assert.ok(text.includes('diff("worktree", paths=["a.ts","b.ts"], includePatch=true)'))
  }
  const help = query.parameters.properties.query.description
  assert.match(help, /20 text ranges or symbols/)
  assert.match(help, /diff\(target, paths\|glob,/)
  assert.match(help, /path="src"/)
  assert.doesNotMatch(help, /diff\([^)]*\bpath\b/)
  assert.match(help, /mode="plain".*"regex".*"fuzzy"/)
  assert.match(help, /outputMode="content".*"count".*"summary".*"files_with_matches"/)
  assert.doesNotMatch(query.description, /project\(path, line\)/)
  assert.equal(query.isConcurrencySafe({ query: 'stageEdit("a.ts", target="old", replace="new")' }), false)
  assert.equal(query.isConcurrencySafe({ query: 'search("stageEdit")' }), true)
  assert.throws(() => parseQueryDsl('read('), error => error.message.includes(example))
  await assert.rejects(query.execute({}, { cwd: root }), error => error.message.includes(example))
  assert.equal(sidecar.requests.length, 0)
})

test('ProjectForge DSL compiles all primitives, transforms, shorthands, and reports syntax errors', () => {
  assert.deepEqual(parseQueryDsl('files("src/**/*.ts", limit=50)'), [
    { op: 'files', args: { glob: 'src/**/*.ts', limit: 50 } },
  ])
  assert.deepEqual(parseQueryDsl('q.search(["TODO", "FIXME"], glob="*.ts", limit=20) | project(path, line) | limit(5)'), [
    { op: 'search', args: { patterns: ['TODO', 'FIXME'], glob: '*.ts', limit: 20 } },
    { op: 'project', fields: ['path', 'line'] },
    { op: 'limit', count: 5 },
  ])
  assert.deepEqual(parseQueryDsl('read("a.ts:1-30")'), [
    { op: 'read', args: { target: 'a.ts:1-30' } },
  ])
  assert.deepEqual(parseQueryDsl('read("a.ts", offset=1, limit=20)'), [
    { op: 'read', args: { path: 'a.ts', offset: 1, limit: 20 } },
  ])
  assert.deepEqual(parseQueryDsl('read(["a.ts:1-20", "b.ts#render", "c.ts"])'), [
    { op: 'read', args: { files: [{ path: 'a.ts', startLine: 1, endLine: 20 }, { path: 'b.ts', symbol: 'render' }, { path: 'c.ts' }] } },
  ])
  assert.deepEqual(parseQueryDsl('read(["a.ts:head:10", "notes#1.md:1-10", "notes#1.md:5", "notes#1.md:head:3", "dir#1/file.ts", "dir#1/file.ts#render"])'), [
    { op: 'read', args: { files: [
      { path: 'a.ts', startLine: 1, endLine: 10 },
      { path: 'notes#1.md', startLine: 1, endLine: 10 },
      { path: 'notes#1.md', startLine: 5, endLine: 5 },
      { path: 'notes#1.md', startLine: 1, endLine: 3 },
      { path: 'dir#1/file.ts' },
      { path: 'dir#1/file.ts', symbol: 'render' },
    ] } },
  ])
  assert.throws(() => parseQueryDsl('read(["a.ts:head:0"])'), /EPARAM:.*head count/)
  assert.throws(() => parseQueryDsl('read(["a.ts:tail:5"])'), /EPARAM:.*:tail:N.*read\("a\.ts:tail:5"\)/)
  assert.throws(() => parseQueryDsl('read(["a.ts:tail:0"])'), /EPARAM:.*tail count/)
  assert.deepEqual(parseQueryDsl('files("*.ts") | outline | filter(kind == "function") | filter(exists(signature)) | filter(startLine != 10)'), [
    { op: 'files', args: { glob: '*.ts' } },
    { op: 'outline', args: {} },
    { op: 'filter', where: { field: 'kind', op: 'eq', value: 'function' } },
    { op: 'filter', where: { field: 'signature', op: 'exists' } },
    { op: 'filter', where: { field: 'startLine', op: 'ne', valueJson: '10' } },
  ])
  assert.deepEqual(parseQueryDsl('unit("a.ts#calc") | stageEdit(node="return:0", replace="x + 1") | stagedEdits'), [
    { op: 'unit', args: { target: 'a.ts#calc' } },
    { op: 'stageEdit', args: { node: 'return:0', step: { replace: 'x + 1' } } },
    { op: 'stagedEdits' },
  ])
  assert.deepEqual(parseQueryDsl('stageEdit("a.ts", target="old", replace="", nearLine=3)'), [
    { op: 'stageEdit', args: { path: 'a.ts', step: { target: 'old', replace: '', nearLine: 3 } } },
  ])
  assert.deepEqual(parseQueryDsl('refs("a.ts#render")'), [
    { op: 'refs', args: { target: 'a.ts#render' } },
  ])
  assert.deepEqual(parseQueryDsl('refs("render", path="src")'), [
    { op: 'refs', args: { name: 'render', path: 'src' } },
  ])
  assert.deepEqual(parseQueryDsl('search("foo\\d+\\nbar", mode="regex", multiline=true)'), [
    { op: 'search', args: { query: 'foo\\d+\nbar', mode: 'regex', multiline: true } },
  ])

  for (const bad of ['', '   ', 'unknown("x")', 'read("a.ts"', 'search("x", query="y")', 'search("x") search("y")', 'limit("bad")']) {
    assert.throws(() => parseQueryDsl(bad), /EPARAM:/)
  }
})

// ---------------------------------------------------------------------------
// 5-mode upstream compatibility matrix across all forge tools
// ---------------------------------------------------------------------------

test('all forge tools produce identical Rust RPCs across sparse, strict-null, forced-zero, adversarial, and hybrid upstreams', async () => {
  const agent = { id: 'agent-1', session: { header: { id: 'session-1', cwd: root } } }
  const exec = { cwd: root, agent, signal: new AbortController().signal }

  async function runMatrix(factory, intent, check) {
    const snapshots = {}
    for (const [modeName, transform] of Object.entries(MODES)) {
      const sidecar = createSidecar()
      const def = defineForgeTool(factory(sidecar))
      const payload = transform(def.parameters, intent)
      const original = structuredClone(payload)
      const result = await def.execute(payload, exec)
      assert.deepEqual(payload, original, `${def.name}/${modeName} must not mutate caller input`)
      assert.equal(result.error, undefined, `${def.name}/${modeName} unexpectedly failed: ${result.error}`)
      const rpc = sidecar.requests.filter(r => r.method !== 'recoveryTargets').at(-1)
      snapshots[modeName] = rpc
      check?.(rpc, modeName, def, payload)
    }
    for (const modeName of Object.keys(MODES)) {
      assert.deepEqual(snapshots[modeName], snapshots.sparse, `${modeName} RPC diverged from sparse`)
    }
  }

  // 1. forge_query — read, search, graph (default bridges=true preserved!), unitCallers (default tests=true, no snippet:0!), stageEdit
  await runMatrix(
    s => tools.createQueryTool(s, { workdirOf }),
    { query: 'read(["a.ts:1-30","b.ts#render"])' },
    (rpc, _m, def, payload) => {
      assert.equal(def.isConcurrencySafe(payload), true)
      assert.deepEqual(rpc.steps, [{ op: 'read', args: { files: [
        { path: 'a.ts', startLine: 1, endLine: 30 }, { path: 'b.ts', symbol: 'render' },
      ] } }])
    },
  )
  await runMatrix(
    s => tools.createQueryTool(s, { workdirOf }),
    { query: 'read("a.ts:1-20")' },
    (rpc, _m, def, payload) => {
      assert.equal(def.isConcurrencySafe(payload), true)
      assert.deepEqual(rpc.steps, [{ op: 'read', args: { target: 'a.ts:1-20' } }])
      assert.equal(rpc.reason, undefined)
    },
  )
  await runMatrix(
    s => tools.createQueryTool(s, { workdirOf }),
    { query: 'graph("src/**/*.ts") | limit(10)' },
    rpc => assert.deepEqual(rpc.steps, [{ op: 'graph', args: { glob: 'src/**/*.ts' } }, { op: 'limit', count: 10 }]),
  )
  await runMatrix(
    s => tools.createQueryTool(s, { workdirOf }),
    { query: 'unitCallers("a.ts#render")' },
    rpc => assert.deepEqual(rpc.steps, [{ op: 'unitCallers', args: { target: 'a.ts#render' } }]),
  )
  await runMatrix(
    s => tools.createQueryTool(s, { workdirOf }),
    { query: 'unit("a.ts#render") | stageEdit(node="return:0", replace="")' },
    rpc => assert.deepEqual(rpc.steps[1], { op: 'stageEdit', args: { node: 'return:0', step: { replace: '' } } }),
  )

  // 2. forge_edit — find+literal MUST NOT be overwritten to block! (Regression for tools-edit.ts:63)
  await runMatrix(
    s => tools.createEditTool(s, { workdirOf }),
    { files: [{ path: 'source.rs', steps: [{ find: 'old', text: '' }] }], match: 'literal', reason: 'delete literal' },
    rpc => {
      assert.equal(rpc.match, 'literal')
      assert.deepEqual(rpc.files[0].steps, [{ find: 'old', replaceWith: '' }])
    },
  )
  // find+inline preserved
  await runMatrix(
    s => tools.createEditTool(s, { workdirOf }),
    { files: [{ path: 'source.rs', steps: [{ find: 'a = 1', text: 'a = 2' }] }], match: 'inline', reason: 'inline edit' },
    rpc => {
      assert.equal(rpc.match, 'block')
      assert.deepEqual(rpc.files[0].steps, [{ find: 'a = 1', replaceWith: 'a = 2', inline: true }])
    },
  )
  // find+staged capsule (empty reason omitted)
  await runMatrix(
    s => tools.createEditTool(s, { workdirOf }),
    { files: [{ path: 'source.rs', steps: [{ find: 'old', text: '' }] }] },
    rpc => {
      assert.equal(rpc.reason, undefined)
      assert.deepEqual(rpc.files[0].steps, [{ find: 'old', replaceWith: '' }])
    },
  )
  // target line edit (even when match filler is non-block in adversarial mode, pure target edit uses block)
  await runMatrix(
    s => tools.createEditTool(s, { workdirOf }),
    { files: [{ path: 'source.rs', steps: [{ target: 'before:1', text: 'header' }] }], reason: 'insert' },
    rpc => {
      assert.equal(rpc.match, 'block')
      assert.deepEqual(rpc.files[0].steps, [{ after: 0, text: 'header' }])
    },
  )
  // symbol edit
  await runMatrix(
    s => tools.createEditTool(s, { workdirOf }),
    { files: [{ path: 'source.ts', steps: [{ symbol: 'render', operation: 'replace', scope: 'body', text: '{ return 2; }' }] }], reason: 'body' },
    rpc => assert.deepEqual(rpc.files[0].steps, [{ symbol: 'render', operation: 'replace', scope: 'body', text: '{ return 2; }' }]),
  )
  // directory replace
  await runMatrix(
    s => tools.createEditTool(s, { workdirOf }),
    { replace: { path: '.', pattern: 'old', replacement: '' }, dryRun: true },
    rpc => {
      assert.equal(rpc.pattern, 'old')
      assert.equal(rpc.replacement, '')
      assert.equal(rpc.match, undefined)
    },
  )
  // capsuleId commit
  await runMatrix(
    s => tools.createEditTool(s, { workdirOf }),
    { capsuleId: 'cap-123', reason: 'commit capsule' },
    rpc => {
      assert.equal(rpc.capsuleId, 'cap-123')
      assert.equal(rpc.reason, 'commit capsule')
      assert.equal(rpc.dryRun, undefined)
    },
  )

  // 3. forge_resolve
  await runMatrix(
    s => tools.createResolveTool(s),
    { ticket: 'forge_t1', choice: '0' },
    rpc => {
      assert.equal(rpc.ticket, 'forge_t1')
      assert.equal(rpc.choice, '0')
    },
  )

  // 4. forge_file — stat, create empty, copy_code
  await runMatrix(
    s => createFileOpsTool(s),
    { action: 'stat', path: 'source.rs' },
    rpc => {
      assert.equal(rpc.action, 'stat')
      assert.equal(rpc.indent, undefined)
      assert.equal(rpc.content, undefined)
      assert.equal(rpc.reason, undefined)
    },
  )
  await runMatrix(
    s => createFileOpsTool(s),
    { action: 'create', path: 'empty.txt', content: '', reason: 'new empty' },
    rpc => {
      assert.equal(rpc.action, 'create')
      assert.equal(rpc.content, '')
    },
  )
  await runMatrix(
    s => createFileOpsTool(s),
    { action: 'recover' },
    rpc => {
      assert.equal(rpc.action, 'recover')
      assert.equal(rpc.path, undefined)
      assert.equal(rpc.reason, undefined)
    },
  )

  // 5. forge_history — list mode & batch diff mode
  await runMatrix(
    s => createGovernanceTools(s)[0],
    { limit: 5 },
    rpc => {
      assert.equal(rpc.batch, undefined)
      assert.equal(rpc.view, undefined)
      assert.equal(rpc.limit, 5)
    },
  )
  await runMatrix(
    s => createGovernanceTools(s)[0],
    { batch: 2, view: 'symbols' },
    rpc => {
      assert.equal(rpc.batch, 2)
      assert.equal(rpc.view, 'symbols')
      assert.equal(rpc.limit, undefined)
    },
  )

  // 6. forge_rollback — preview (even with adversarial planRevision: "none") & apply
  await runMatrix(
    s => createGovernanceTools(s)[1],
    { rollbackMode: 'preview', target: 'batch:1', reason: 'check' },
    rpc => {
      assert.equal(rpc.dryRun, true)
      assert.equal(rpc.batch, 1)
    },
  )
  await runMatrix(
    s => createGovernanceTools(s)[1],
    { rollbackMode: 'apply', target: 'batch:1', planRevision: 'plan-rev-1', reason: 'restore' },
    rpc => {
      assert.equal(rpc.dryRun, false)
      assert.equal(rpc.expectedPlan, 'plan-rev-1')
    },
  )

  // 7. forge_project — info, todo add, todo update text + reopen (status="open"), todo text only (status="unchanged")
  await runMatrix(
    s => tools.createProjectTool(s),
    { action: 'info' },
    rpc => {
      assert.equal(rpc.action, 'info')
      assert.equal(rpc.done, undefined)
      assert.equal(rpc.fromBatch, undefined)
    },
  )
  await runMatrix(
    s => tools.createProjectTool(s),
    { action: 'todo', revision: 1, todoId: 2, text: 'retry', status: 'open' },
    rpc => {
      assert.equal(rpc.done, false)
      assert.equal(rpc.text, 'retry')
      assert.equal(rpc.todoId, 2)
    },
  )
  await runMatrix(
    s => tools.createProjectTool(s),
    { action: 'todo', revision: 1, todoId: 2, text: 'rename only' },
    rpc => {
      assert.equal(rpc.done, undefined)
      assert.equal(rpc.text, 'rename only')
    },
  )

  // 8. forge_bash & forge_bash_output & forge_discover across all 5 modes
  const bash = defineForgeTool(createBashTool('bash', {}))
  for (const [modeName, transform] of Object.entries(MODES)) {
    await assert.rejects(bash.execute(transform(bash.parameters, { command: 'pwd' }), exec), /requires DSH subprocess/, `forge_bash/${modeName}`)
  }
  await assert.rejects(bash.execute({ command: 'pwd', timeoutMs: -1 }, exec), /timeoutMs/)

  const bashOut = defineForgeTool(createBashOutputTool())
  for (const [modeName, transform] of Object.entries(MODES)) {
    await assert.rejects(bashOut.execute(transform(bashOut.parameters, { outputRef: 'missing' }), exec), /missing or expired/, `forge_bash_output/${modeName}`)
  }

  const discover = defineForgeTool(createDiscovery(() => true).tool)
  for (const [modeName, transform] of Object.entries(MODES)) {
    const res = await discover.execute(transform(discover.parameters, { packs: ['governance'] }), exec)
    assert.deepEqual(res, { tools: [] }, `forge_discover/${modeName}`)
  }

  // 9. forge_verify — discriminator-irrelevant fillers (argsJson/expectJson on rust, suite on js/python) stripped across all 5 modes
  const verify = defineForgeTool(createVerifyTool(createBashTool('bash', {})))
  const noSessionExec = { cwd: process.cwd(), signal: new AbortController().signal }
  for (const intent of [
    { kind: 'rust', target: 'Cargo.toml#m::t', files: ['src/lib.rs'] },
    { kind: 'javascript', target: 'a.js#f' },
    { kind: 'python', target: 'a.py#f' },
  ]) {
    for (const [modeName, transform] of Object.entries(MODES)) {
      await assert.rejects(
        verify.execute(transform(verify.parameters, intent), noSessionExec),
        /active DSH session/,
        `forge_verify(${intent.kind})/${modeName} should pass programFor without mode conflict`,
      )
    }
  }
})

// ---------------------------------------------------------------------------
// Explicit conflict rejection across sparse and padded payloads
// ---------------------------------------------------------------------------

test('different edit selectors share the batch protocol and reject mixed operands before RPC', async () => {
  const sidecar = createSidecar()
  const edit = defineForgeTool(tools.createEditTool(sidecar, { workdirOf }))
  for (const extra of [{ start: 12 }, { replaceWith: 'new' }, { inline: true }, { target: 'lines:12' }, { operation: 'delete' }, { expect: 'old line' }]) {
    await assert.rejects(edit.execute({ files: [{ path: 'source.rs', steps: [{ find: 'old', text: 'new', ...extra }] }] }, { cwd: root }), /forge_edit uses|requires exactly one|without/)
  }
  await assert.rejects(edit.execute({ files: [{ path: 'source.rs', steps: [{ target: 'lines:12', symbol: 'foo', text: 'new' }] }] }, { cwd: root }), /cannot mix symbol with target/)
  for (const extra of [{ edit: 'delete' }, { sourceSymbol: 'helper' }, { content: 'new' }, { path: 'other.rs' }, { replace: { path: '.', pattern: 'x', replacement: '' } }]) {
    await assert.rejects(edit.execute({ files: [{ path: 'source.rs', steps: [{ find: 'old', text: 'new' }] }], ...extra }, { cwd: root }), /forge_edit uses|exactly one/)
  }
  // Conflict must still be rejected even when the rest of the payload is forced-zero padded.
  const paddedConflict = padZero(edit.parameters, { files: [{ path: 'source.rs', steps: [{ find: 'old', target: 'lines:1', text: 'new' }] }] })
  await assert.rejects(edit.execute(paddedConflict, { cwd: root }), /requires exactly one/)
  assert.equal(sidecar.requests.length, 0)

  // Mode-irrelevant placeholder fillers (scope/drift on find steps) are stripped cleanly without error.
  const tolerated = await edit.execute({ files: [{ path: 'source.rs', steps: [{ find: 'old', text: 'new', scope: 'body', drift: 5 }] }] }, { cwd: root })
  assert.equal(tolerated.status, 'ok')
  assert.deepEqual(sidecar.requests.at(-1).files[0].steps, [{ find: 'old', replaceWith: 'new' }])
})

test('model-facing edit examples execute through the SDK as written', async () => {
  const sidecar = createSidecar()
  const factory = tools.createEditTool(sidecar, { workdirOf })
  const args = JSON.parse(/Example: (\{.+\})\./.exec(factory.description)[1])
  assert.match(factory.description, /revision="absent".*target="before:1".*nonempty text/)
  const definition = defineForgeTool(factory)
  const result = await definition.execute(args, { cwd: root })
  assert.equal(result.status, 'ok')
  assert.equal(sidecar.requests.at(-1).method, 'edit')
  const before = sidecar.requests.length
  const { reason, ...missingReason } = args
  await definition.execute(missingReason, { cwd: root })
  assert.ok(sidecar.requests.length > before)
  assert.equal(sidecar.requests.at(-1).method, 'edit')
  assert.equal(sidecar.requests.at(-1).reason, undefined)
  const create = JSON.parse(/Create with (\{.+\})\./.exec(factory.argumentHelp)[1])
  await definition.execute(padZero(definition.parameters, create), { cwd: root })
  const [file] = sidecar.requests.at(-1).files
  assert.equal(file.revision, 'absent')
  assert.deepEqual(file.steps, [{ after: 0, text: 'export {}' }])
})

test('scope replacement and ticket choice stay isolated from anchored edits', async () => {
  const sidecar = createSidecar()
  const replace = tools.createEditTool(sidecar, { workdirOf })
  await replace.execute({ replace: { path: '.', pattern: 'old', replacement: '' }, dryRun: true }, { cwd: root })
  const replacement = sidecar.requests.find(request => request.method === 'edit')
  assert.equal(replacement.pattern, 'old')
  assert.equal(replacement.replacement, '')
  assert.equal(replacement.dryRun, true)

  const choice = tools.createResolveTool(sidecar)
  await choice.execute({ ticket: 'forge_t123', choice: 'all', receipt: 'diff' }, { cwd: root })
  const reply = sidecar.requests.filter(request => request.method === 'edit').at(-1)
  assert.equal(reply.ticket, 'forge_t123')
  assert.equal(reply.choice, 'all')
  assert.equal(reply.receipt, 'diff')
  assert.equal(Object.hasOwn(reply, 'reason'), false)
  assert.equal(Object.hasOwn(reply, 'path'), false)
  assert.equal(Object.hasOwn(reply, 'pattern'), false)
})

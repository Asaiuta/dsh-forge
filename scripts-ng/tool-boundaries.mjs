import assert from 'node:assert/strict'
import { test } from 'node:test'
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
      return { rendered: 'ok', value: request.method === 'edit' ? { status: 'ok', files: [] }
        : { status: 'ok', items: [], complete: true, total: 0, files: [] } }
    },
  }
}

const keys = parameters => Object.keys(parameters).sort()

test('source and document reads expose separate parameter surfaces', () => {
  const sidecar = createSidecar()
  const source = tools.createReadTool(sidecar, { workdirOf })

  assert.deepEqual(keys(source.parameters), ['cursor', 'files', 'format', 'limit', 'offset', 'path', 'symbol'])
  assert.equal(typeof tools.createDocumentReadTool, 'function')

  const document = tools.createDocumentReadTool(sidecar, { workdirOf })
  assert.deepEqual(keys(document.parameters), [
    'charOffset', 'encoding', 'format', 'headerMode', 'limit', 'offset', 'path', 'revision',
  ])
})

test('step edits, scope replacement and ticket choices expose separate parameter surfaces', () => {
  const sidecar = createSidecar()
  const edit = tools.createEditTool(sidecar, { workdirOf })
  assert.ok(!['pattern', 'replacement', 'glob', 'maxReplacements', 'ticket', 'choice']
    .some(key => Object.hasOwn(edit.parameters, key)))
  assert.equal(Object.hasOwn(edit.parameters, 'edit'), false)
  assert.equal(Object.hasOwn(edit.parameters, 'syntaxPolicy'), false)
  assert.equal(Object.hasOwn(edit.parameters, 'allowSyntaxErrors'), true)

  assert.equal(typeof tools.createReplaceTool, 'function')
  const replace = tools.createReplaceTool(sidecar)
  assert.deepEqual(keys(replace.parameters), [
    'dryRun', 'glob', 'maxReplacements', 'path', 'pattern', 'reason', 'replacement', 'teamTaskId',
  ])

  assert.equal(typeof tools.createEditChoiceTool, 'function')
  const choice = tools.createEditChoiceTool(sidecar)
  assert.deepEqual(keys(choice.parameters), ['choice', 'receipt', 'ticket'])
})

test('read rejects a symbol and line range before calling the sidecar', async () => {
  const sidecar = createSidecar()
  const read = tools.createReadTool(sidecar, { workdirOf })
  const result = await read.execute({ files: [{
    path: 'source.rs', symbol: 'Player::render', startLine: 12, endLine: 30,
  }] }, { cwd: root })

  assert.match(result.error, /symbol and line range are mutually exclusive/)
  assert.equal(sidecar.requests.length, 0)
})

test('edit schemas expose one targeting language and reject mixtures before dispatch', async () => {
  const sidecar = createSidecar()
  const edit = defineForgeTool(tools.createEditTool(sidecar, { workdirOf }))
  const lines = defineForgeTool(tools.createEditLinesTool(sidecar))
  const symbol = defineForgeTool(tools.createEditSymbolTool(sidecar))
  assert.deepEqual(Object.keys(edit.parameters.properties.files.items.properties.steps.items.properties), ['find', 'text'])
  assert.deepEqual(Object.keys(lines.parameters.properties.files.items.properties.steps.items.properties), ['target', 'text', 'expect'])
  for (const forbidden of ['path', 'steps', 'sourceSymbol', 'edit', 'content', 'revision']) assert.equal(forbidden in edit.parameters.properties, false)
  assert.equal('match' in lines.parameters.properties, false)
  assert.equal('steps' in symbol.parameters.properties, false)
  assert.deepEqual(edit.parameters.properties.match.enum, ['block', 'literal', 'inline'])
  for (const extra of [{ start: 12 }, { replaceWith: 'new' }, { inline: true }, { target: 'lines:12' }]) {
    await assert.rejects(edit.execute({ files: [{ path: 'source.rs', steps: [{ find: 'old', text: 'new', ...extra }] }] }, { cwd: root }), /forge_edit uses.*forge_edit_lines/)
  }
  for (const extra of [{ edit: 'delete' }, { sourceSymbol: 'helper' }, { content: 'new' }, { path: 'other.rs' }]) {
    await assert.rejects(edit.execute({ files: [{ path: 'source.rs', steps: [{ find: 'old', text: 'new' }] }], ...extra }, { cwd: root }), /forge_edit uses/)
  }
  await assert.rejects(lines.execute({ files: [{ path: 'source.rs', steps: [{ target: 'lines:12', text: '', find: 'old' }] }] }, { cwd: root }), /forge_edit_lines uses/)
  await assert.rejects(symbol.execute({ path: 'source.rs', symbol: 'helper', operation: 'delete', steps: [{ find: 'old', text: '' }] }, { cwd: root }), /forge_edit_symbol uses/)
  assert.equal(sidecar.requests.length, 0)
})

test('line edit maps insertion and deletion without cross-mode fillers', async () => {
  const sidecar = createSidecar()
  const edit = defineForgeTool(tools.createEditLinesTool(sidecar))

  await edit.execute({ files: [{ path: 'source.rs', steps: [{ target: 'before:1', text: 'header' }] }], reason: 'insert at start' }, { cwd: root })
  assert.deepEqual(sidecar.requests.at(-1).files[0].steps, [{ after: 0, text: 'header' }])

  await edit.execute({ files: [{ path: 'source.rs', steps: [{ target: 'lines:2-3', text: '' }] }], reason: 'delete a line' }, { cwd: root })
  assert.deepEqual(sidecar.requests.at(-1).files[0].steps, [{ start: 2, end: 3, text: '' }])
})

test('model-facing edit examples execute through the SDK as written', async () => {
  const sidecar = createSidecar()
  for (const factory of [tools.createEditTool(sidecar, { workdirOf }), tools.createEditLinesTool(sidecar), tools.createEditSymbolTool(sidecar)]) {
    const args = JSON.parse(/Example: (\{.+\})\./.exec(factory.description)[1])
    const definition = defineForgeTool(factory)
    const result = await definition.execute(args, { cwd: root })
    assert.equal(result.status, 'ok')
    assert.equal(sidecar.requests.at(-1).method, 'edit')
    const before = sidecar.requests.length
    const { reason, ...missingReason } = args
    await assert.rejects(definition.execute(missingReason, { cwd: root }), /add a short explanation, or set dryRun:true/)
    assert.equal(sidecar.requests.length, before)
  }
})

test('document reads forward their narrower options to the shared read method', async () => {
  const sidecar = createSidecar()
  const read = tools.createDocumentReadTool(sidecar, { workdirOf })
  await read.execute({ path: 'table.csv', format: 'csv', encoding: 'utf-16le', headerMode: 'no-header' }, { cwd: root })

  const request = sidecar.requests.at(-1)
  assert.equal(request.method, 'read')
  assert.equal(request.format, 'csv')
  assert.equal(request.encoding, 'utf-16le')
  assert.equal(request.header, false)
  assert.equal(Object.hasOwn(request, 'symbol'), false)
})

test('scope replacement and ticket choice stay isolated from anchored edits', async () => {
  const sidecar = createSidecar()
  const replace = tools.createReplaceTool(sidecar)
  await replace.execute({ path: '.', pattern: 'old', replacement: '', dryRun: true }, { cwd: root })
  const replacement = sidecar.requests.find(request => request.method === 'edit')
  assert.equal(replacement.pattern, 'old')
  assert.equal(replacement.replacement, '')
  assert.equal(replacement.dryRun, true)

  const choice = tools.createEditChoiceTool(sidecar)
  await choice.execute({ ticket: 'forge_t123', choice: 'all', receipt: 'diff' }, { cwd: root })
  const reply = sidecar.requests.filter(request => request.method === 'edit').at(-1)
  assert.equal(reply.ticket, 'forge_t123')
  assert.equal(reply.choice, 'all')
  assert.equal(reply.receipt, 'diff')
  assert.equal(Object.hasOwn(reply, 'reason'), false)
  assert.equal(Object.hasOwn(reply, 'path'), false)
  assert.equal(Object.hasOwn(reply, 'pattern'), false)
})

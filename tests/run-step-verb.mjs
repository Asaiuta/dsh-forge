/**
 * A step's shape is its verb.
 *
 * `inferOp` derives target/replace/insert/delete from which fields are present,
 * so the `op` discriminator was 51 tokens telling the model something the fields
 * already said — and its hint text had already drifted from `inferOp` (it
 * claimed delete needs `op:"delete"`, while `{start:1}` alone deletes).
 *
 * Two things must hold after the removal:
 *   1. Every verb works with no `op`.
 *   2. `op` is not advertised, and passing it is refused with a message that
 *      names the field rather than failing silently.
 */
import { test, after } from 'node:test'
import assert from 'node:assert/strict'
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { createRequire } from 'node:module'
import { createEditTool } from '../src/tools-edit.ts'
import { promptSurface } from '../scripts/prompt-surface.mjs'

const temp = mkdtempSync(path.join(tmpdir(), 'forge-step-verb-'))
const oldData = process.env.DSH_FORGE_DATA_DIR
process.env.DSH_FORGE_DATA_DIR = path.join(temp, 'data')
process.env.DSH_FORGE_INDEXER = 'off'
after(() => {
  if (oldData === undefined) delete process.env.DSH_FORGE_DATA_DIR
  else process.env.DSH_FORGE_DATA_DIR = oldData
  rmSync(temp, { recursive: true, force: true })
})

const pool = { peekMain: () => null, live: () => [] }
const edit = createEditTool(pool)

function fixture(content) {
  const root = path.join(temp, `ws-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`)
  mkdirSync(root, { recursive: true })
  const file = path.join(root, 'a.js')
  writeFileSync(file, content)
  return { root, exec: { agent: { session: { header: { cwd: root, id: 'step-verb' } } } } }
}

const run = (f, args) => edit.execute(args, f.exec)
const read = (f) => readFileSync(path.join(f.root, 'a.js'), 'utf8')

test('every step verb is expressible without an op field', async () => {
  // target: find + replaceWith
  const t = fixture('alpha\nbeta\ngamma\n')
  assert.ok((await run(t, { path: 'a.js', steps: [{ find: 'beta', replaceWith: 'BETA' }], reason: 'target' })).batch)
  assert.equal(read(t), 'alpha\nBETA\ngamma\n')

  // replace: start + text
  assert.ok((await run(t, { path: 'a.js', steps: [{ start: 2, text: 'REPLACED' }], reason: 'replace' })).batch)
  assert.equal(read(t), 'alpha\nREPLACED\ngamma\n')

  // insert: after + text
  assert.ok((await run(t, { path: 'a.js', steps: [{ after: 2, text: 'INSERTED' }], reason: 'insert' })).batch)
  assert.equal(read(t), 'alpha\nREPLACED\nINSERTED\ngamma\n')

  // delete: start alone
  assert.ok((await run(t, { path: 'a.js', steps: [{ start: 3 }], reason: 'delete' })).batch)
  assert.equal(read(t), 'alpha\nREPLACED\ngamma\n')
})

test('a range still works without op, and the whole batch lands atomically', async () => {
  const f = fixture('one\ntwo\nthree\nfour\n')
  const result = await run(f, {
    path: 'a.js',
    steps: [
      { start: 2, end: 3, text: 'two-three' },
      { find: 'four', replaceWith: ['4a', '4b'].join('\n') },
    ],
    reason: 'multi-step without op',
  })
  assert.ok(result.batch, JSON.stringify(result).slice(0, 240))
  assert.equal(read(f), 'one\ntwo-three\n4a\n4b\n')
})

test('the schema no longer advertises op, and passing it is refused by name', async () => {
  const { schemas } = await promptSurface({ config: { surface: 'full' } })
  const def = schemas.find((s) => s.name === 'ff_edit')
  const props = def.parameters.properties.steps.items.properties
  assert.ok(!('op' in props), `op must not be advertised: ${Object.keys(props).join(',')}`)

  const { validateJsonSchemaValue } = createRequire(import.meta.url)('@deepseek-ai/dsh-tools')
  const rejected = validateJsonSchemaValue(def.parameters, {
    path: 'a.js',
    steps: [{ op: 'target', find: 'a', replaceWith: 'b' }],
    reason: 'old habit',
  })
  assert.ok(
    rejected.some((issue) => /steps\[0\]\.op.*not a declared property/.test(issue)),
    `passing op must be reported by name, got: ${JSON.stringify(rejected)}`,
  )

  // And the same call without op passes the very same validator.
  const accepted = validateJsonSchemaValue(def.parameters, {
    path: 'a.js',
    steps: [{ find: 'a', replaceWith: 'b' }],
    reason: 'current shape',
  })
  assert.deepEqual(accepted, [], `a step without op must validate clean, got: ${JSON.stringify(accepted)}`)
})

test('the shape hints a rejected step carries name the fields, not the removed op', async () => {
  const f = fixture('alpha\nbeta\n')
  // find without replaceWith cannot be inferred as target, and the hint is the
  // only explanation the caller gets.
  const result = await run(f, { path: 'a.js', steps: [{ find: 'alpha' }], reason: 'incomplete' })
  const text = String(result.error ?? '')
  assert.ok(text.length > 0, 'an incomplete step must be refused')
  assert.ok(!/\bop\b/.test(text), `the hint must not tell the caller to use op: ${text}`)
  assert.match(text, /\{find:"old",replaceWith:"new"\}/, `the hint should show the accepted shape: ${text}`)
  assert.equal(read(f), 'alpha\nbeta\n', 'refused before writing')
})

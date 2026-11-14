/**
 * ff_grep page contracts: the byte ceilings, the three tally modes, asymmetric
 * context, and glob narrowing.
 *
 * The failure this suite exists for is measured, not hypothetical: before the
 * byte cut, `{limit: 200, context: 20}` over this repo's `src` returned 555,272
 * bytes of rendered text in one result — 68 times the content budget.
 */
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createGrepTool } from '../src/tools.ts'
import { FinderPool } from '../src/core.ts'
import { OUTPUT_CONTENT_BYTES, OUTPUT_PAGE_BYTES, jsonBytes } from '../src/output-budget.ts'

const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-grep-budget-'))
const exec = { agent: { session: { header: { cwd: root, id: 'grep' } } } }
const lines = (prefix, count) => Array.from({ length: count }, (_, i) => `${prefix} const value${i} = ${i}`).join('\n')
fs.writeFileSync(path.join(root, 'many.ts'), `${lines('//', 400)}\n`)
fs.writeFileSync(path.join(root, 'few.js'), `${lines('//', 3)}\n`)
fs.mkdirSync(path.join(root, 'nested'))
fs.writeFileSync(path.join(root, 'nested', 'deep.ts'), `${lines('//', 5)}\n`)
fs.writeFileSync(path.join(root, 'wide.txt'), `${Array.from({ length: 300 }, (_, i) => `${'x'.repeat(300)} const wide${i} ${'y'.repeat(300)}`).join('\n')}\n`)

const tool = createGrepTool(new FinderPool())
let passed = 0
async function test(name, fn) {
  try { await fn(); console.log('PASS', name); passed++ }
  catch (error) { console.log('FAIL', name); throw error }
}
async function run(args) {
  const value = await tool.execute(args, exec)
  if (value && typeof value.error === 'string') return { value, text: '', textBytes: 0, jsonBytes: 0 }
  const text = tool.output.render(args, value).map((b) => b.text).join('\n')
  return { value, text, textBytes: Buffer.byteLength(text, 'utf8'), jsonBytes: jsonBytes(value) }
}

try {
  await test('a legal maximal content call stays inside both budgets', async () => {
    const page = await run({ pattern: 'const', path: 'many.ts', limit: 200, beforeContext: 20, afterContext: 20 })
    assert.ok(page.textBytes <= OUTPUT_CONTENT_BYTES, `text was ${page.textBytes} bytes`)
    assert.ok(page.jsonBytes <= OUTPUT_PAGE_BYTES, `json was ${page.jsonBytes} bytes`)
    assert.ok(page.value.items.length > 0)
  })

  await test('the byte cut pages the rest instead of dropping it: every hit is reached exactly once', async () => {
    const seen = []
    let cursor, pages = 0
    do {
      const page = await run({ pattern: 'const', path: 'many.ts', limit: 200, ...(cursor ? { cursor } : {}) })
      pages++
      for (const item of page.value.items) seen.push(item.line)
      assert.ok(page.textBytes <= OUTPUT_CONTENT_BYTES)
      assert.ok(page.jsonBytes <= OUTPUT_PAGE_BYTES)
      cursor = page.value.nextCursor
    } while (cursor && pages < 60)
    assert.ok(pages > 1, 'the count limit alone would have answered this in one page, so the byte cut did nothing')
    assert.equal(new Set(seen).size, seen.length, 'no hit may repeat across pages')
    assert.equal(seen.length, 400, `expected all 400 hits, saw ${seen.length}`)
    assert.deepEqual(seen, [...seen].sort((a, b) => a - b), 'pages stay in line order')
  })

  await test('beforeContext and afterContext are asymmetric', async () => {
    const page = await run({ pattern: 'const value200 = 200', path: 'many.ts', beforeContext: 2, afterContext: 0 })
    const item = page.value.items[0]
    assert.equal(item.context.filter((c) => c.before).length, 2)
    assert.equal(item.context.filter((c) => !c.before).length, 0)

    const other = await run({ pattern: 'const value200 = 200', path: 'many.ts', beforeContext: 0, afterContext: 3 })
    assert.equal(other.value.items[0].context.filter((c) => c.before).length, 0)
    assert.equal(other.value.items[0].context.filter((c) => !c.before).length, 3)
  })

  await test('the retired symmetric context key is refused, not ignored', async () => {
    const page = await run({ pattern: 'const', path: 'many.ts', context: 5 })
    assert.match(page.value.error ?? '', /beforeContext and afterContext/u)
  })

  await test('summary reports totals without shipping any content', async () => {
    const page = await run({ pattern: 'const', path: 'many.ts', outputMode: 'summary' })
    assert.equal(page.value.items.length, 0)
    assert.equal(page.value.filesMatched, 1)
    assert.equal(page.value.totalMatched, 400)
    assert.ok(page.textBytes < 512, `summary was ${page.textBytes} bytes`)
    assert.match(page.text, /400 match\(es\) in 1 file/u)
  })

  await test('count ranks files by hits and names the total', async () => {
    const page = await run({ pattern: 'const', outputMode: 'count' })
    assert.equal(page.value.items.length, 0)
    const rows = page.value.counts
    assert.ok(rows.length >= 3)
    assert.equal(rows[0].count, Math.max(...rows.map((r) => r.count)))
    assert.match(page.text, /\[\d+ match\(es\) in \d+ file\(s\)\]/u)
  })

  await test('files_with_matches lists paths only', async () => {
    const page = await run({ pattern: 'const', outputMode: 'files_with_matches' })
    assert.equal(page.value.items.length, 0)
    assert.ok(page.value.files.length >= 3)
    assert.ok(page.value.files.every((file) => !file.includes(': ')), 'no content lines leak into a path list')
    assert.ok(page.textBytes < 1024)
  })

  await test('a tally refuses context and cursor instead of answering a different question', async () => {
    assert.match((await run({ pattern: 'const', outputMode: 'count', beforeContext: 2 })).value.error ?? '', /drop beforeContext/u)
    assert.match((await run({ pattern: 'const', outputMode: 'summary', cursor: 'x' })).value.error ?? '', /drop cursor|expired/u)
  })

  await test('glob narrows by relative path and ! excludes', async () => {
    const only = await run({ pattern: 'const', outputMode: 'files_with_matches', glob: ['**/*.ts'] })
    assert.ok(only.value.files.every((file) => file.endsWith('.ts')), only.value.files.join(','))
    assert.ok(only.value.files.some((file) => file.includes('nested')), '** crosses directories')

    const excluded = await run({ pattern: 'const', outputMode: 'files_with_matches', glob: ['**/*.ts', '!**/nested/**'] })
    assert.ok(excluded.value.files.every((file) => !file.includes('nested')))

    const top = await run({ pattern: 'const', outputMode: 'files_with_matches', glob: ['*.ts'] })
    assert.deepEqual(top.value.files.map((f) => path.basename(f)), ['many.ts'], '*.ts does not cross a directory')
  })

  await test('glob composes with path rather than replacing it', async () => {
    const page = await run({ pattern: 'const', outputMode: 'files_with_matches', path: 'nested', glob: ['**/*.ts'] })
    assert.deepEqual(page.value.files.map((f) => path.basename(f)), ['deep.ts'])
  })

  await test('a single hit larger than the text budget is still returned, and named', async () => {
    const page = await run({ pattern: 'const wide0', path: 'wide.txt', limit: 200, beforeContext: 20, afterContext: 20 })
    assert.equal(page.value.items.length, 1, 'one oversized hit is answered, not silently dropped')
    assert.match(page.value.note ?? '', /reduce beforeContext|page budget/u)
  })

  console.log(`\n${passed} grep budget groups passed`)
} finally {
  fs.rmSync(root, { recursive: true, force: true })
}

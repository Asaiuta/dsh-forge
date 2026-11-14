/**
 * ff_glob contracts: pattern lists, exclusions, byte-bounded paging and the
 * details shape. Uses a real finder over a temp tree so the walk, the filter and
 * the cursor are all exercised together rather than mocked separately.
 */
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createGlobTool, compileGlobList, GLOB_LIMIT_MAX } from '../src/tools-glob.ts'
import { FinderPool } from '../src/core.ts'
import { OUTPUT_CONTENT_BYTES, jsonBytes } from '../src/output-budget.ts'

const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-glob-'))
const exec = { agent: { session: { header: { cwd: root, id: 'glob' } } } }
function put(rel, size = 8) {
  const file = path.join(root, rel)
  fs.mkdirSync(path.dirname(file), { recursive: true })
  fs.writeFileSync(file, 'x'.repeat(size))
}
put('a.ts'); put('b.ts'); put('notes.md'); put('src/c.ts'); put('src/deep/d.ts')
put('src/c.test.ts'); put('src/deep/e.test.ts')
// Long enough that 400 rows genuinely exceed the 8 KiB rendered budget.
for (let i = 0; i < 400; i++) put(`bulk/a-rather-longer-directory-field/f${String(i).padStart(3, '0')}.ts`, 32)

const pool = new FinderPool()
const tool = createGlobTool(pool)
let passed = 0
async function test(name, fn) {
  try { await fn(); console.log('PASS', name); passed++ }
  catch (error) { console.log('FAIL', name); throw error }
}
async function run(args) {
  const value = await tool.execute(args, exec)
  if (value && typeof value.error === 'string') return { value, text: '', textBytes: 0, json: 0 }
  const text = tool.output.render(args, value).map((b) => b.text).join('\n')
  return { value, text, textBytes: Buffer.byteLength(text, 'utf8'), json: jsonBytes(value) }
}

try {
  await test('the filter compiler matches the surface the tool advertises', () => {
    const filter = compileGlobList(['**/*.ts', '!**/*.test.ts'])
    assert.equal(filter('a.ts'), true)
    assert.equal(filter('src/deep/d.ts'), true)
    assert.equal(filter('src/c.test.ts'), false)
    assert.equal(filter('notes.md'), false)
    // Only exclusions: everything else stays in.
    const onlyExclusions = compileGlobList(['!**/*.md'])
    assert.equal(onlyExclusions('a.ts'), true)
    assert.equal(onlyExclusions('notes.md'), false)
    // Alternation and single-char wildcards, as the description promises.
    assert.equal(compileGlobList(['{a,b}.ts'])('a.ts'), true)
    assert.equal(compileGlobList(['{a,b}.ts'])('notes.md'), false)
    assert.equal(compileGlobList(['?.ts'])('a.ts'), true)
    assert.equal(compileGlobList(['?.ts'])('src/c.ts'), false)
  })

  await test('a pattern list answers in path order across directories', async () => {
    const page = await run({ pattern: ['**/*.ts', '!**/*.test.ts', '!bulk/**'] })
    assert.equal(page.value.error, undefined)
    assert.deepEqual(page.value.items.map((i) => i.path), ['a.ts', 'b.ts', 'src/c.ts', 'src/deep/d.ts'])
    assert.equal(page.value.complete, true)
    assert.match(page.text, /end of results/u)
  })

  await test('a never-matching pattern is an explicit empty answer', async () => {
    const page = await run({ pattern: ['**/*.nothing'] })
    assert.deepEqual(page.value.items, [])
    assert.equal(page.value.totalMatched, 0)
    assert.match(page.text, /no files matched/u)
  })

  await test('a page stops on bytes, and the cursor reaches every row exactly once', async () => {
    const seen = []
    let cursor, pages = 0
    do {
      const page = await run({ pattern: ['bulk/**/*.ts'], limit: GLOB_LIMIT_MAX, ...(cursor ? { cursor } : {}) })
      pages++
      assert.equal(page.value.error, undefined, `page ${pages} failed: ${page.value.error}`)
      assert.ok(page.textBytes <= OUTPUT_CONTENT_BYTES, `page ${pages} was ${page.textBytes} bytes`)
      for (const row of page.value.items) seen.push(row.path)
      cursor = page.value.nextCursor
    } while (cursor && pages < 20)
    assert.ok(pages > 1, '400 long paths should not fit one page even at limit=2000')
    assert.equal(seen.length, 400)
    assert.equal(new Set(seen).size, 400, 'no row may repeat across pages')
    assert.deepEqual(seen, [...seen].sort(), 'paging preserves the declared order')
  })

  await test('details carries size and day from the index', async () => {
    const page = await run({ pattern: ['a.ts'], outputMode: 'details' })
    const row = page.value.items[0]
    assert.equal(row.path, 'a.ts')
    assert.equal(row.size, 8)
    assert.match(row.modified, /^\d{4}-\d{2}-\d{2}$/u)
    assert.match(page.text, /a\.ts {2}\(8B, \d{4}-\d{2}-\d{2}\)/u)
  })

  await test('paths mode omits the metadata entirely', async () => {
    const page = await run({ pattern: ['a.ts'] })
    assert.deepEqual(page.value.items, [{ path: 'a.ts' }])
    assert.equal(page.text, 'a.ts\n[1 of 1 file(s); end of results]')
  })

  await test('sort=modified orders newest first without changing the set', async () => {
    const byPath = await run({ pattern: ['bulk/**/*.ts'], limit: 5 })
    const byTime = await run({ pattern: ['bulk/**/*.ts'], limit: 5, sort: 'modified' })
    assert.equal(byTime.value.totalMatched, byPath.value.totalMatched)
    const days = byTime.value.items.map((row) => row.modified)
    assert.deepEqual(days, [...days].sort().reverse())
  })

  await test('path scopes the listing and refuses a directory outside the index', async () => {
    const scoped = await run({ pattern: ['**/*.ts'], path: 'src' })
    assert.ok(scoped.value.items.every((row) => row.path.startsWith('src/')))
    assert.ok(scoped.value.items.some((row) => row.path === 'src/deep/d.ts'), 'nested files stay in scope')
    const outside = await run({ pattern: ['**/*.ts'], path: 'D:/' })
    assert.match(outside.value.error ?? '', /outside it/u)
  })

  await test('a continuation cannot smuggle in a new query', async () => {
    const first = await run({ pattern: ['bulk/**/*.ts'], limit: 2 })
    assert.ok(first.value.nextCursor)
    // Re-sending the identical query is a normal continuation.
    const same = await tool.execute({ cursor: first.value.nextCursor, pattern: ['bulk/**/*.ts'] }, exec)
    assert.equal(same.error, undefined)
    assert.equal(same.offset, 2)
    // A different one is not.
    assert.match((await run({ cursor: first.value.nextCursor, pattern: ['*.md'] })).value.error ?? '', /changed|earlier query/u)
    assert.match((await run({ cursor: 'nope' })).value.error ?? '', /unknown\/expired/u)
  })

  await test('a bad argument is refused before any scan', async () => {
    assert.match((await run({ pattern: [] })).value.error ?? '', /at least one glob/u)
    assert.match((await run({ pattern: Array(17).fill('*.ts') })).value.error ?? '', /at most 16/u)
    assert.match((await run({ pattern: ['*.ts'], outputMode: 'bogus' })).value.error ?? '', /outputMode/u)
    assert.match((await run({ pattern: ['*.ts'], sort: 'bogus' })).value.error ?? '', /sort/u)
  })

  console.log(`\n${passed} glob groups passed`)
} finally {
  fs.rmSync(root, { recursive: true, force: true })
}

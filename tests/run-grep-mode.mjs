/**
 * ff_grep's takeover obligations now that it answers for the built-in `grep`:
 * regex mode, and the case rule that must not soften.
 *
 * The failure this guards against is silent: a regex that was case-sensitive
 * becoming case-insensitive still returns hits, so nothing looks wrong.
 */
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createGrepTool } from '../src/tools.ts'
import { FinderPool } from '../src/core.ts'

const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-grep-mode-'))
const exec = { agent: { session: { header: { cwd: root, id: 'mode' } } } }
fs.writeFileSync(path.join(root, 'sample.ts'), [
  'const FooBar = 1',
  'const foobar = 2',
  'const FOO = 3',
  'function callMe() {}',
  'a1b2c3',
  'café',
  '',
].join('\n'))

const tool = createGrepTool(new FinderPool())
let passed = 0
async function test(name, fn) {
  try { await fn(); console.log('PASS', name); passed++ }
  catch (error) { console.log('FAIL', name); throw error }
}
async function run(args) {
  const value = await tool.execute(args, exec)
  if (value && typeof value.error === 'string') return { value, lines: [] }
  return { value, lines: value.items.map((item) => item.line), text: value.items.map((item) => item.text) }
}

try {
  await test('regex matches Rust syntax and anchors', async () => {
    const page = await run({ pattern: 'const (FooBar|FOO)', mode: 'regex' })
    assert.deepEqual(page.lines, [1, 3])
    const anchored = await run({ pattern: '^function \\w+\\(\\)', mode: 'regex' })
    assert.deepEqual(anchored.lines, [4])
  })

  await test('regex stays case-sensitive, like the built-in grep it replaces', async () => {
    // `foobar` here is a regex, not a word: a takeover must not quietly widen it.
    const page = await run({ pattern: 'foobar', mode: 'regex' })
    assert.deepEqual(page.lines, [2], 'lowercase regex must not match FooBar')
    const explicit = await run({ pattern: '(?i)foobar', mode: 'regex' })
    assert.deepEqual(explicit.lines, [1, 2], '(?i) is the documented way to widen it')
  })

  await test('plain and fuzzy keep the lowercase-ignores-case promise', async () => {
    const plain = await run({ pattern: 'foobar', mode: 'plain' })
    assert.deepEqual(plain.lines, [1, 2], 'plain is insensitive for an all-lowercase pattern')
    const fuzzy = await run({ pattern: 'foobar' })
    assert.deepEqual(fuzzy.lines, [1, 2])
  })

  await test('an invalid regex is reported, not silently downgraded', async () => {
    const page = await run({ pattern: 'const (', mode: 'regex' })
    // Either the engine refuses or it falls back and says so; silence is the bug.
    const said = String(page.value.error ?? page.value.note ?? '')
    assert.match(said, /regex|compile|fallback/iu, `a broken regex must be named, got: ${JSON.stringify(page.value).slice(0, 200)}`)
  })

  await test('non-ASCII still promotes to plain when no mode is given', async () => {
    const page = await run({ pattern: 'café' })
    assert.deepEqual(page.lines, [6])
  })

  await test('a mode this tool does not have is refused by name', async () => {
    assert.match((await run({ pattern: 'x', mode: 'glob' })).value.error ?? '', /mode must be one of fuzzy, plain, regex/u)
  })

  await test('patterns already means literal, so mode is refused beside it', async () => {
    assert.match((await run({ patterns: ['const', 'function'], mode: 'regex' })).value.error ?? '', /drop mode/u)
  })

  await test('mode=regex still obeys the byte page and the tally modes', async () => {
    fs.writeFileSync(path.join(root, 'wide.ts'), `${Array.from({ length: 200 }, (_, i) => `const w${i} = "value ${i}"`).join('\n')}\n`)
    const page = await run({ pattern: 'const w\\d+', mode: 'regex', beforeContext: 2, afterContext: 2 })
    assert.ok(page.value.items.length > 0)
    assert.ok(page.value.items.length < 200, 'the byte ceiling applies to regex pages too')
    const summary = await run({ pattern: 'const w\\d+', mode: 'regex', outputMode: 'summary' })
    assert.equal(summary.value.totalMatched, 200)
    assert.equal(summary.value.items.length, 0)
  })

  console.log(`\n${passed} grep mode groups passed`)
} finally {
  fs.rmSync(root, { recursive: true, force: true })
}

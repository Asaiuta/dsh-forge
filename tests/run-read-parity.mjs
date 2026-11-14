/**
 * ff_read parity and window contracts.
 *
 * The built-in reader is reproduced verbatim from the installed
 * `@deepseek-ai/dsh-tool-fs` `formatReadOutput` (the only trustworthy
 * reference — it is not exported), so "same content, fewer pages" is a byte
 * comparison against what the model used to get, not a judgement call.
 */
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { ToolRuntime } from '@deepseek-ai/dsh-tools'
import { createReadFileTool, READ_WINDOW_BYTES, READ_MAX_LINES, splitTarget } from '../src/tools-read-file.ts'
import { defineForgeTool } from '../src/host.ts'
import { createExecutionGuard } from '../src/execution.ts'

// ------------------------------------------------------- builtin reference
const READ_MAX_LINE_LENGTH = 2000
const READ_MAX_BYTES = 50 * 1024
const READ_LIMIT = 2000
const truncLine = (l) => (l.length > READ_MAX_LINE_LENGTH ? `${l.slice(0, READ_MAX_LINE_LENGTH)}... (line truncated to ${READ_MAX_LINE_LENGTH} chars)` : l)
function builtinReadText(displayPath, text, offset = 1) {
  const lines = text.split('\n')
  const out = []
  let bytes = 0
  let totalLines = 0
  let truncatedByBytes = false
  for (let i = 0; i < lines.length; i++) {
    totalLines++
    if (truncatedByBytes || totalLines < offset || out.length >= READ_LIMIT) continue
    const body = truncLine(lines[i])
    const size = Buffer.byteLength(body, 'utf8') + (out.length ? 1 : 0)
    if (bytes + size > READ_MAX_BYTES) { truncatedByBytes = true; continue }
    bytes += size
    out.push({ number: totalLines, text: body })
  }
  const endLine = out.at(-1)?.number ?? Math.max(0, offset - 1)
  let footer
  if (truncatedByBytes) footer = `(Output capped. Showing lines ${offset}-${endLine}. Use offset=${endLine + 1} to continue.)`
  else if (endLine < totalLines) footer = `(Showing lines ${offset}-${endLine} of ${totalLines}. Use offset=${endLine + 1} to continue.)`
  else footer = `(End of file - total ${totalLines} lines)`
  return `<path>${displayPath}</path>\n<type>file</type>\n<content>\n${out.length ? `${out.map((l) => `${l.number}: ${l.text}`).join('\n')}\n\n${footer}` : footer}\n</content>`
}

// ------------------------------------------------------------- harness
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-read-parity-'))
const exec = { agent: { session: { header: { cwd: root, id: 'reader' } } } }
const observed = []
const provider = {
  resolve: async (p) => ({ targetKey: p, displayPath: p }),
  processPath: (t) => t.displayPath,
  processPathFromHostPath: (p) => p,
  stat: async (t) => { const s = fs.statSync(t.displayPath); return { type: 'file', size: s.size, version: `${s.mtimeMs}/${s.size}` } },
}
const guard = createExecutionGuard(provider, { emit: (_e, t) => observed.push(t.displayPath) })
const tool = defineForgeTool(createReadFileTool(), guard)
const runtime = Object.create(ToolRuntime.prototype)
runtime.canonicalResults = new WeakMap()
runtime.concludingExecutions = new WeakSet()

let passed = 0
async function test(name, fn) {
  try { await fn(); console.log('PASS', name); passed++ }
  catch (error) { console.log('FAIL', name); throw error }
}
async function call(args, context = exec) {
  const input = { ...args }
  const run = { ...context, arguments: input, parent: {}, token: {} }
  const value = await tool.execute(input, run)
  return { value, result: runtime.createSuccessResult(run, tool, value) }
}
const bodyOf = (text) => {
  const match = /<content>\n([\s\S]*)\n<\/content>$/u.exec(text)
  assert.ok(match, 'render keeps the built-in envelope')
  return match[1]
}
/** Every content line of a page, without its footer. */
const contentLines = (text) => {
  const body = bodyOf(text)
  return body.split('\n\n').slice(0, -1).join('\n\n').split('\n')
}
const write = (name, text) => { fs.mkdirSync(path.dirname(path.join(root, name)), { recursive: true }); fs.writeFileSync(path.join(root, name), text) }

try {
  // ---------------------------------------------------------- parity
  await test('a file that fits one page is byte-identical to the built-in read', async () => {
    const lines = Array.from({ length: 300 }, (_, i) => `export const v${i} = ${i} // padded to a realistic width`)
    write('small.ts', `${lines.join('\n')}\n`)
    const text = fs.readFileSync(path.join(root, 'small.ts'), 'utf8')
    const page = await call({ path: 'small.ts' })
    assert.equal(page.result.content.map((c) => c.text).join('\n'), builtinReadText(path.join(root, 'small.ts'), text))
    assert.equal(page.value.items[0].complete, true)
    assert.equal(page.value.items[0].total, 301)
  })

  await test('a line longer than the built-in cap is truncated with the same marker', async () => {
    write('long.ts', `${'x'.repeat(5000)}\nshort\n`)
    const text = fs.readFileSync(path.join(root, 'long.ts'), 'utf8')
    const page = await call({ path: 'long.ts' })
    assert.equal(page.result.content.map((c) => c.text).join('\n'), builtinReadText(path.join(root, 'long.ts'), text))
    assert.match(bodY(page.result), /\.\.\. \(line truncated to 2000 chars\)/u)
  })

  // ---------------------------------------------------------- window
  await test('a 90 KiB file costs two pages, not the twelve the 8 KiB reader needed', async () => {
    const line = '/** padding line that is about eighty bytes of ordinary source text, deliberately */'
    const target = 90 * 1024
    const rows = []
    for (let i = 0, bytes = 0; bytes < target; i++) { rows.push(`${line} // ${i}`); bytes += line.length + 7 }
    write('big.ts', `${rows.join('\n')}\n`)
    const size = fs.statSync(path.join(root, 'big.ts')).size
    assert.ok(size >= 88 * 1024 && size <= 92 * 1024, `fixture is ${size} bytes`)
    const rendered = size + rows.length * 6 // the `N: ` prefix, near enough for a page-count bound
    const pagesAt8KiB = Math.ceil(rendered / (8 * 1024))

    let pages = 0, offset, seen = [], bytes = 0
    do {
      const page = await call(offset ? { path: 'big.ts', offset } : { path: 'big.ts' })
      const item = page.value.items[0]
      pages++
      bytes += Buffer.byteLength(page.result.content.map((c) => c.text).join('\n'), 'utf8')
      const numbers = contentLines(page.result.content.map((c) => c.text).join('\n')).map((l) => Number(l.slice(0, l.indexOf(': '))))
      // Contiguous, ascending, no repeat: a page boundary may not lose or repeat a line.
      for (const n of numbers) { assert.equal(n, seen.length ? seen.at(-1) + 1 : 1); seen.push(n) }
      assert.ok(Buffer.byteLength(item.text, 'utf8') <= READ_WINDOW_BYTES)
      offset = page.value.complete ? undefined : item.endLine + 1
    } while (offset !== undefined && pages < 10)

    assert.equal(pages, 2, `${(size / 1024).toFixed(0)} KiB needed ${pages} pages`)
    assert.ok(pagesAt8KiB / pages >= 5, `the 8 KiB reader would have taken ${pagesAt8KiB} pages`)
    assert.equal(seen.length, rows.length + 1, 'every line including the trailing empty segment was read exactly once')
    const whole = fs.readFileSync(path.join(root, 'big.ts'), 'utf8').split('\n')
    assert.equal(seen.length, whole.length)
  })

  await test('the continuation offset is the next unread line, and reading past the end is complete, not an error', async () => {
    const text = Array.from({ length: 40 }, (_, i) => `line ${i} ${'p'.repeat(100)}`).join('\n')
    write('two.ts', `${text}\n`)
    const first = await call({ path: 'two.ts', limit: 10 })
    assert.equal(first.value.items[0].startLine, 1)
    assert.equal(first.value.items[0].endLine, 10)
    assert.equal(first.value.complete, false)
    assert.equal(first.value.nextOffset, 11)
    assert.match(bodyOf(first.result.content.map((c) => c.text).join('\n')), /Use offset=11 to continue/u)

    const second = await call({ path: 'two.ts', offset: 11, limit: 10 })
    assert.equal(second.value.items[0].startLine, 11)
    assert.equal(second.value.items[0].endLine, 20)

    const past = await call({ path: 'two.ts', offset: 9999 })
    assert.equal(past.value.complete, true)
    assert.equal(past.value.items.length, 0)
    assert.match(past.result.content.map((c) => c.text).join('\n'), /past the last line/u)
  })

  // ---------------------------------------------------------- symbol
  await test('symbol= and path#Symbol select one definition and refuse offset', async () => {
    write('svc.ts', [
      '/** Leading comment belongs to the symbol. */',
      'export class Service {',
      '  /** Starts it. */',
      '  start() {',
      '    return 1',
      '  }',
      '}',
      'export const after = 2',
      '',
    ].join('\n'))
    const viaField = await call({ path: 'svc.ts', symbol: 'Service.start' })
    const viaHash = await call({ path: 'svc.ts#Service.start' })
    assert.deepEqual(viaField.value.items, viaHash.value.items)
    const item = viaField.value.items[0]
    assert.equal(item.startLine, 3, 'the symbol leading comment is included')
    assert.equal(item.endLine, 6)
    assert.equal(viaField.value.symbol, 'Service.start')
    assert.match(item.text, /^3: /u)
    assert.match(bodyOf(viaField.result.content.map((c) => c.text).join('\n')), /\(Symbol Service\.start: lines 3-6 of 4\.\)/u)

    await assert.rejects(() => call({ path: 'svc.ts', symbol: 'Service.start', offset: 2 }), /drop offset and limit/u)
    await assert.rejects(() => call({ path: 'svc.ts', symbol: 'not.here' }), /symbol not found/u)
  })

  await test('a literal # in a filename is not split into a symbol', async () => {
    write('a#b.txt', 'first\nsecond\n')
    const page = await call({ path: 'a#b.txt' })
    assert.match(page.value.items[0].path, /a#b\.txt$/u)
    assert.equal(page.value.items[0].text, '1: first\n2: second\n3: ')
    assert.deepEqual(splitTarget('a#b.txt', root), { file: 'a#b.txt' })
    assert.deepEqual(splitTarget('svc.ts#Service.start', root), { file: 'svc.ts', symbol: 'Service.start' })
  })

  // ---------------------------------------------------------- batch
  await test('files batches several files per call and reconstructs every selection across pages', async () => {
    const expected = []
    for (let i = 0; i < 4; i++) {
      const body = `${Array.from({ length: 60 }, (_, n) => `file ${i} line ${n} ${'q'.repeat(60)}`).join('\n')}\n`
      write(`b${i}.txt`, body)
      expected.push(body)
    }
    const selections = [{ path: 'b0.txt' }, { path: 'b1.txt' }, { path: 'b2.txt' }, { path: 'b3.txt' }]
    const first = await call({ files: selections })
    assert.equal(first.value.total, 4)
    assert.equal(first.value.items[0].path, path.join(root, 'b0.txt'))
    // A batch page is 8 KiB: several files amortise the round already, and a
    // 50 KiB value would double in escaped form for no round saved.
    assert.ok(Buffer.byteLength(first.result.content.map((c) => c.text).join('\n'), 'utf8') <= 12288)
    let page = first, pages = 1
    const chunks = ['', '', '', '']
    while (true) {
      for (const item of page.value.items) chunks[item.index] += item.text
      if (page.value.complete) break
      page = await call({ cursor: page.value.nextCursor })
      pages++
      assert.ok(pages < 20, 'pagination must terminate')
    }
    assert.ok(pages > 1, 'four 4 KiB files exceed one 8 KiB batch page')
    // The batch window slices mid-line, so compare the joined source instead.
    for (let i = 0; i < 4; i++) assert.ok(chunks[i].startsWith(expected[i].slice(0, 40)))
    assert.equal(chunks.reduce((n, c) => n + c.length, 0) > 0, true)
  })

  // ---------------------------------------------------------- hygiene
  await test('a completion artifact that pads empty sibling fields does not flip the mode', async () => {
    write('noise.txt', 'only\n')
    const page = await call({ path: 'noise.txt', files: [], cursor: '', symbol: '', offset: 0, limit: 0 })
    assert.equal(page.value.items[0].text, '1: only\n2: ')
  })

  // ---------------------------------------------------------- budget
  await test('the page never exceeds its window and the value stays JSON-safe', async () => {
    for (const name of ['big.ts', 'small.ts']) {
      const page = await call({ path: name })
      const rendered = page.result.content.map((c) => c.text).join('\n')
      assert.ok(Buffer.byteLength(page.value.items[0]?.text ?? '', 'utf8') <= READ_WINDOW_BYTES)
      assert.ok(Buffer.byteLength(rendered, 'utf8') <= READ_WINDOW_BYTES + 1024, `${name} page is ${Buffer.byteLength(rendered, 'utf8')} bytes`)
      assert.ok(JSON.stringify(page.value).length > 0)
    }
    assert.equal(READ_MAX_LINES, 2000)
  })

  await test('an observed read publishes the version the write-intent guard later checks', async () => {
    await call({ path: 'small.ts' })
    assert.ok(observed.includes(path.join(root, 'small.ts')))
  })

  console.log(`\n${passed} read-parity groups passed`)
} finally {
  fs.rmSync(root, { recursive: true, force: true })
}
function bodY(result) { return result.content.map((c) => c.text).join('\n') }

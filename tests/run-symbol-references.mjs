import assert from 'node:assert/strict'
import { test, after } from 'node:test'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import { createReadTool } from '../src/tools-read.ts'
import { defineForgeTool } from '../src/host.ts'
const modules = process.env.DSH_FORGE_DSH_MODULES
const { ToolRuntime, ToolExecutionPipeline } = modules
  ? await import(pathToFileURL(path.join(modules, 'dsh-tools/lib/pipeline.js')))
  : await import('@deepseek-ai/dsh-tools')
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-references-'))
const exec = { agent: { session: { header: { cwd: root, id: 'references' } } } }
const factory = createReadTool(), tool = defineForgeTool(factory)
const runtime = Object.create((ToolExecutionPipeline ?? ToolRuntime).prototype); runtime.canonicalResults = new WeakMap(); runtime.concludingExecutions = new WeakSet()
const put = (file, text) => { const absolute = path.join(root, file); fs.mkdirSync(path.dirname(absolute), { recursive: true }); fs.writeFileSync(absolute, text) }
const args = { view: 'references', path: 'math.ts', symbol: 'calc' }
async function call(extra = {}) {
  const input = { ...args, ...extra }, context = { ...exec, arguments: input, parent: {}, token: {} }
  const value = await tool.execute(input, context), ptc = runtime.createSuccessResult(context, tool, value), native = runtime.createSuccessResult({ ...context, parent: undefined }, tool, value)
  assert.deepEqual(ptc.value, native.value)
  assert.ok(Buffer.byteLength(JSON.stringify(value)) <= 12288)
  assert.ok(Buffer.byteLength(ptc.content.map(c => c.text).join('\n')) <= 12288)
  return value
}
after(() => fs.rmSync(root, { recursive: true, force: true }))
put('math.ts', 'export function calc(x: number) { return x + 1 }\n')
put('use.ts', 'import { calc as compute } from "./math.js";\ncompute(2);\nfunction shadow(compute: Function) { return compute(3); }\nconst arrow = (compute: Function) => compute(4);\nconst fake = { compute: () => 0 };\nfake.compute();\n// calc is discussed here\nemitter.emit("calc", 1);\nconst label = "calc";\n')
test('direct import aliases are distinguished from shadows, properties, events and comments', async () => {
  const result = await call()
  assert.equal(result.references.scanComplete, true)
  const at = line => result.items.filter(row => row.file === 'use.ts' && row.startLine === line)
  assert.ok(at(2).some(row => row.evidence === 'import-binding'))
  assert.ok(at(3).length); assert.ok(at(3).every(row => row.evidence !== 'import-binding'))
  assert.ok(at(4).every(row => row.evidence !== 'import-binding'))
  assert.ok(at(6).every(row => row.evidence !== 'import-binding'))
  assert.ok(at(7).some(row => row.evidence === 'non-code'))
  assert.ok(at(8).some(row => row.evidence === 'dispatch-key'))
  assert.ok(at(9).some(row => row.evidence === 'non-code'))
})
test('snapshot pagination preserves every candidate and rejects changed content or inventory', async () => {
  put('many.ts', 'import { calc } from "./math.js";\n' + 'calc(1);\n'.repeat(120))
  const full = await call({ limit: 200 }), collected = []
  let page = await call({ limit: 7 })
  while (true) {
    collected.push(...page.items)
    if (!page.references.nextCursor) break
    page = await call({ cursor: page.references.nextCursor })
  }
  // Full requests can also hit the byte cap; gather their remaining pages.
  const expected = [...full.items]; let remaining = full
  while (remaining.references.nextCursor) { remaining = await call({ cursor: remaining.references.nextCursor }); expected.push(...remaining.items) }
  assert.deepEqual(collected, expected)
  const first = await call({ limit: 3 })
  put('many.ts', 'import { calc } from "./math.js";\ncalc(2);\n')
  await assert.rejects(call({ cursor: first.references.nextCursor }), /snapshot\/query changed/)
  const second = await call({ limit: 1 }); put('added.ts', 'calc(5)\n')
  await assert.rejects(call({ cursor: second.references.nextCursor }), /snapshot\/query changed/)
})
test('ignored files are excluded, unsupported evidence stays weak, and incomplete scans say so', async () => {
  put('.gitignore', 'ignored/\n'); put('ignored/a.ts', 'calc(99)\n'); put('notes.md', 'calc example\n')
  let result = await call({ glob: '**/*.md' })
  assert.ok(result.items.every(row => row.evidence === 'non-code'))
  result = await call({ limit: 200 })
  assert.ok(!result.items.some(row => row.file.startsWith('ignored/')))
  put('large.ts', 'calc\n'.repeat(500000))
  result = await call({ glob: 'large.ts' })
  assert.equal(result.references.scanComplete, false); assert.equal(result.references.complete, false)
  assert.ok(result.references.continuation)
})

import assert from 'node:assert/strict'
import { test } from 'node:test'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { resolveBashPath } from '../src-ng/bash-path.ts'
import { createBashOutputTool, createBashTool, disposeBashOutputsForAgent, hasBashOutputsForAgent } from '../src-ng/tools-bash.ts'
import { testSubprocess } from '../tests/lib/eval-subprocess.mjs'

function execution({ mode = 'danger-full-access', done = { exitCode: 0 }, stdout = '', stderr = '', lossy = false } = {}) {
  const calls = { spawn: [], confine: [], outputReader: [] }
  const host = {
    admitOutputReader(agent) { calls.outputReader.push(agent) },
    get(name) {
      if (name === 'subprocess') return {
        spawn(spec) {
          calls.spawn.push(spec)
          return {
            done: typeof done === 'function' ? done(spec) : Promise.resolve(done),
            collected: {
              stdout: { readFrom: () => ({ text: stdout, lossy }) },
              stderr: { readFrom: () => ({ text: stderr, lossy }) },
            },
          }
        },
      }
      if (name === 'sandboxPolicy') return { resolve: () => ({ mode, workspaceRoot: 'D:/workspace' }) }
      if (name === 'sandbox') return {
        async confine(argv, policy, signal) {
          calls.confine.push({ argv, policy, signal })
          return { argv: ['dsh-sandbox', ...argv], enforcement: 'test-fixture' }
        },
      }
      if (name === 'workingDirectory') return { ensure: async () => 'D:/live-workspace' }
      return undefined
    },
  }
  const tool = createBashTool('D:/Git/bin/bash.exe', host)
  const outputTool = createBashOutputTool()
  const exec = {
    signal: new AbortController().signal,
    agent: { session: { header: { cwd: 'D:/stale-workspace' } } },
  }
  return { calls, host, tool, outputTool, exec }
}

test('configured Bash path resolves and a missing explicit path disables discovery', () => {
  assert.equal(resolveBashPath(process.execPath), path.resolve(process.execPath))
  assert.equal(resolveBashPath(path.join(path.dirname(process.execPath), 'missing-bash-executable')), undefined)
})

test('forge_bash runs through DSH subprocess with live cwd and reports exit/output', async () => {
  const fixture = execution({ done: { exitCode: 7 }, stdout: 'out', stderr: 'err', lossy: true })
  const result = await fixture.tool.execute({ command: 'git status --short' }, fixture.exec)

  assert.equal(fixture.tool.name, 'forge_bash')
  assert.equal(result.status, 'completed')
  assert.equal(result.exitCode, 7)
  assert.equal(result.stdout, 'out')
  assert.equal(result.stderr, 'err')
  assert.equal(result.stdoutTruncated, true)
  assert.equal(fixture.calls.spawn.length, 1)
  assert.deepEqual(fixture.calls.spawn[0].argv, ['D:/Git/bin/bash.exe', '--noprofile', '--norc', '-c', 'git status --short'])
  assert.equal(fixture.calls.spawn[0].cwd, path.resolve('D:/live-workspace'))
  assert.equal(fixture.calls.spawn[0].graceMs, 1000)
  assert.deepEqual(fixture.calls.spawn[0].stdio.stdin, { data: '' })
})

test('forge_bash executes a harmless command in the detected local Bash', { skip: !resolveBashPath() }, async () => {
  const host = {
    get(name) {
      if (name === 'subprocess') return testSubprocess()
      if (name === 'sandboxPolicy') return { resolve: () => ({ mode: 'danger-full-access', workspaceRoot: process.cwd() }) }
      return undefined
    },
  }
  const tool = createBashTool(resolveBashPath(), host)
  const result = await tool.execute({ command: 'printf forge-bash-ok' }, {
    cwd: process.cwd(), signal: new AbortController().signal,
  })

  assert.equal(result.status, 'completed')
  assert.equal(result.exitCode, 0)
  assert.equal(result.stdout, 'forge-bash-ok')
})

test('forge_bash confines workspace commands through DSH sandbox', async () => {
  const fixture = execution({ mode: 'workspace-write' })
  const result = await fixture.tool.execute({ command: 'pwd', timeoutMs: 5000 }, fixture.exec)

  assert.equal(result.status, 'completed')
  assert.equal(fixture.calls.confine.length, 1)
  assert.equal(fixture.calls.confine[0].policy.mode, 'workspace-write')
  assert.equal(fixture.calls.spawn[0].argv[0], 'dsh-sandbox')
})

test('forge_bash enforces command and timeout limits before spawning', async () => {
  const fixture = execution()
  assert.match((await fixture.tool.execute({ command: '  ' }, fixture.exec)).error, /non-empty/)
  assert.match((await fixture.tool.execute({ command: 'pwd', timeoutMs: 0 }, fixture.exec)).error, /timeoutMs/)
  assert.equal(fixture.calls.spawn.length, 0)
})

test('forge_bash reports a bounded deadline as timed out', async () => {
  const fixture = execution({ done: spec => new Promise(resolve => {
    spec.signal.addEventListener('abort', () => resolve({ exitCode: null }), { once: true })
  }) })
  const result = await fixture.tool.execute({ command: 'sleep 10', timeoutMs: 10 }, fixture.exec)

  assert.equal(result.status, 'timed_out')
  assert.equal(result.exitCode, -1)
})

test('compact output retains both streams when only the combined render exceeds the cap', async () => {
  for (const [stdout, stderr] of [['O'.repeat(6000), 'E'.repeat(4000) + 'actual error'], ['雪'.repeat(1360), 'E'.repeat(4080)]]) {
    const fixture = execution({ stdout, stderr })
    const result = await fixture.tool.execute({ command: 'fixture' }, fixture.exec)
    const rendered = fixture.tool.output.render({}, result)[0].text
    assert.ok(Buffer.byteLength(rendered) <= 8 * 1024)
    assert.ok(result.outputRef && rendered.includes(result.outputRef))
    const part = await fixture.outputTool.execute({ outputRef: result.outputRef, stream: 'stderr' }, fixture.exec)
    assert.equal(part.stderr, stderr)
    assert.equal(fixture.calls.spawn.length, 1)
    disposeBashOutputsForAgent(fixture.exec.agent)
  }
})

test('only live output references keep the owning agent’s Bash reader available', async () => {
  const { tool, exec, outputTool } = execution({ stdout: 'log'.repeat(4000) })
  const { outputRef } = await tool.execute({ command: 'fixture' }, exec)
  assert.ok(outputRef)
  assert.equal(hasBashOutputsForAgent(exec.agent), true)
  assert.equal(hasBashOutputsForAgent({}), false)
  assert.equal(hasBashOutputsForAgent(exec.agent, Date.now() + 15 * 60_000), false)
  assert.match((await outputTool.execute({ outputRef }, exec)).error, /expired/)
})

test('long successful TAP is summarized while raw bytes remain expandable', async () => {
  const rows = Array.from({length:400}, (_,i)=>'ok '+(i+1)+' - a passing test')
  const stdout = ['TAP version 13',...rows,'1..400','# tests 400','# pass 400','# fail 0','# skipped 0'].join('\n')
  const fixture = execution({stdout})
  const result = await fixture.tool.execute({command:'suite'},fixture.exec)
  const display = fixture.tool.output.render({},result)[0].text
  assert.match(display,/400 passed, 0 failed, 0 skipped/)
  assert.ok(display.length < 512 && display.includes(result.outputRef))
  assert.equal(result.stdout,stdout)
  assert.equal(result.verification,undefined)
  assert.ok(fixture.tool.output.render({outputMode:'full'},result)[0].text.includes(stdout))
  disposeBashOutputsForAgent(fixture.exec.agent)
})

test('large output is summarized and can be expanded from the same command result', async () => {
  const stdout = Array.from({ length: 900 }, (_, index) => `row-${index} ${index === 450 ? 'ERROR important diagnostic' : 'ordinary output'} 雪`).join('\n')
  const fixture = execution({ stdout })
  const result = await fixture.tool.execute({ command: 'read-only command' }, fixture.exec)
  assert.equal(fixture.calls.spawn.length, 1)
  assert.ok(result.outputRef)
  assert.equal(fixture.calls.outputReader.length, 1)
  assert.equal(result.stdout, stdout)
  const rendered = fixture.tool.output.render({ command: 'read-only command' }, result)[0].text
  assert.match(rendered, /451: row-450 ERROR important diagnostic/)
  assert.match(rendered, /head\n1: row-0/)
  assert.match(rendered, /tail\n/)
  assert.match(rendered, /outputRef=/)
  assert.ok(Buffer.byteLength(rendered) < Buffer.byteLength(stdout) / 2)
  assert.ok(Buffer.byteLength(rendered) <= 8 * 1024, 'compact render respects its byte budget')

  const pieces = []
  let offset = 0
  while (true) {
    const part = await fixture.outputTool.execute({ outputRef: result.outputRef, stream: 'stdout', offset, limit: 777 }, fixture.exec)
    assert.equal(part.outputOffset, offset)
    pieces.push(part.stdout)
    if (part.outputComplete) break
    assert.ok(part.outputNextOffset > offset)
    offset = part.outputNextOffset
  }
  assert.equal(pieces.join(''), stdout)
  assert.equal(fixture.calls.spawn.length, 1, 'expansion never re-runs the command')

  const snow = stdout.indexOf('雪')
  const insideSnow = Buffer.byteLength(stdout.slice(0, snow)) + 1
  const unicode = await fixture.outputTool.execute({ outputRef: result.outputRef, stream: 'stdout', offset: insideSnow, limit: 1 }, fixture.exec)
  assert.equal(unicode.stdout, '雪')
  assert.equal(unicode.outputOffset, insideSnow - 1)
  assert.equal(unicode.outputNextOffset, insideSnow + 2)
})

test('output references are agent scoped, byte bounded, and support explicit full output', async () => {
  const stdout = 'x'.repeat(10 * 1024)
  const fixture = execution({ stdout })
  const result = await fixture.tool.execute({ command: 'read-only command', outputMode: 'full' }, fixture.exec)
  assert.equal(result.outputRef, undefined)
  assert.equal(fixture.calls.outputReader.length, 0)
  assert.equal(fixture.tool.output.render({ outputMode: 'full' }, result)[0].text.includes(stdout), true)

  const compact = await fixture.tool.execute({ command: 'read-only command' }, fixture.exec)
  const other = { session: { header: { id: 'other-agent' } } }
  assert.match((await fixture.outputTool.execute({ outputRef: compact.outputRef }, { agent: other })).error, /different agent/)
  assert.equal((await fixture.outputTool.execute({ outputRef: compact.outputRef, offset: -1 }, fixture.exec)).error.includes('offset'), true)
  assert.equal(fixture.calls.spawn.length, 2, 'invalid expansion attempts do not execute a command')
  disposeBashOutputsForAgent(fixture.exec.agent)
  assert.match((await fixture.outputTool.execute({ outputRef: compact.outputRef }, fixture.exec)).error, /missing or expired/)
})

test('excerpt includes a non-overlapping tail for streams between 4097 and 4800 bytes', async () => {
  const rows = Array.from({ length: 100 }, (_, i) => `line-${String(i + 1).padStart(3, '0')} ${'x'.repeat(35)}`)
  rows[99] = 'line-100 FINAL-TAIL-SENTINEL'
  const stdout = rows.join('\n')
  assert.ok(Buffer.byteLength(stdout) > 4096 && Buffer.byteLength(stdout) <= 4800)
  const stderr = 'e'.repeat(4500)
  const fixture = execution({ stdout, stderr })
  const result = await fixture.tool.execute({ command: 'mid-size-output' }, fixture.exec)
  const rendered = fixture.tool.output.render({}, result)[0].text
  assert.match(rendered, /head\n1: line-001/)
  assert.match(rendered, /tail\n[\s\S]*100: line-100 FINAL-TAIL-SENTINEL/)
  assert.ok(Buffer.byteLength(rendered) <= 8 * 1024)
  disposeBashOutputsForAgent(fixture.exec.agent)
})

test('verification metadata pushing captured output over 8 KiB still retains outputRef', async () => {
  const dir = mkdtempSync(path.join(os.tmpdir(), 'forge-bash-verify-ref-'))
  const previousData = process.env.DSH_FORGE_DATA_DIR
  process.env.DSH_FORGE_DATA_DIR = path.join(dir, '.forge-data')
  try {
    writeFileSync(path.join(dir, 'input.txt'), 'tracked input\n')
    const stdout = 'x'.repeat(8050) + '\nTAIL-END'
    const calls = { outputReader: [] }
    const host = {
      admitOutputReader(agent) { calls.outputReader.push(agent) },
      get(name) {
        if (name === 'subprocess') return {
          spawn() {
            return {
              done: Promise.resolve({ exitCode: 0 }),
              collected: {
                stdout: { readFrom: () => ({ text: stdout, lossy: false }) },
                stderr: { readFrom: () => ({ text: '', lossy: false }) },
              },
            }
          },
        }
        if (name === 'sandboxPolicy') return { resolve: () => ({ mode: 'danger-full-access', workspaceRoot: dir }) }
        if (name === 'workingDirectory') return { ensure: async () => dir }
        return undefined
      },
    }
    const tool = createBashTool('D:/Git/bin/bash.exe', host)
    const outputTool = createBashOutputTool()
    const exec = {
      cwd: dir,
      signal: new AbortController().signal,
      agent: { id: 'bash-verify-ref-agent', session: { header: { id: 'bash-verify-ref-session', cwd: dir } } },
    }
    const result = await tool.execute({ command: 'check-boundary', check: ['process', 'input.txt'] }, exec)
    assert.ok(result.verification)
    assert.ok(result.outputRef, 'outputRef must be retained when verification metadata pushes render past 8 KiB')
    assert.equal(result.verification.outputRef, result.outputRef)
    assert.equal(calls.outputReader.length, 1)
    const rendered = tool.output.render({ command: 'check-boundary', check: ['process', 'input.txt'] }, result)[0].text
    assert.ok(rendered.includes(`outputRef=${result.outputRef}`))
    assert.doesNotMatch(rendered, /could not be retained/)
    const expanded = await outputTool.execute({ outputRef: result.outputRef, stream: 'stdout' }, exec)
    assert.equal(expanded.stdout, stdout)
    disposeBashOutputsForAgent(exec.agent)
  } finally {
    if (previousData === undefined) delete process.env.DSH_FORGE_DATA_DIR
    else process.env.DSH_FORGE_DATA_DIR = previousData
    rmSync(dir, { recursive: true, force: true })
  }
})

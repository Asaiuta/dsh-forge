import assert from 'node:assert/strict'
import { test } from 'node:test'
import path from 'node:path'
import { resolveBashPath } from '../src-ng/bash-path.ts'
import { createBashTool } from '../src-ng/tools-bash.ts'
import { testSubprocess } from '../tests/lib/eval-subprocess.mjs'

function execution({ mode = 'danger-full-access', done = { exitCode: 0 }, stdout = '', stderr = '', lossy = false } = {}) {
  const calls = { spawn: [], confine: [] }
  const host = {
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
  const exec = {
    signal: new AbortController().signal,
    agent: { session: { header: { cwd: 'D:/stale-workspace' } } },
  }
  return { calls, host, tool, exec }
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

/** Differential local benchmark. Only aggregate timings and counts leave the child. */
import assert from 'node:assert/strict'
import path from 'node:path'
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { spawn } from 'node:child_process'
import { createInterface } from 'node:readline'
import { parseArgs } from 'node:util'

const { values: args } = parseArgs({ options: {
  exe: { type: 'string' }, root: { type: 'string' }, glob: { type: 'string' },
  rounds: { type: 'string', default: '5' }, modes: { type: 'string', default: 'off,on' },
} })
const rounds = Number(args.rounds)
assert.ok(Number.isInteger(rounds) && rounds > 0 && rounds <= 100)
const modes = args.modes.split(',')
const root = path.resolve(args.root ?? '.')
const exe = path.resolve(args.exe ?? 'rust_indexer/bin/dsh_forge_indexer' + (process.platform === 'win32' ? '.exe' : ''))
const digest = bytes => createHash('sha256').update(bytes).digest('hex')
const samples = [
  { pattern: 'DshForgeMissingLiteral834259', mode: 'plain' },
  { pattern: 'fn main', mode: 'plain' },
  { pattern: 'Iterator', mode: 'plain' },
  { patterns: ['Value::Object', 'Result<(),', 'Arc::new('] },
  { pattern: 'test', mode: 'plain' },
  { pattern: 'std::path', mode: 'plain' },
].map(spec => ({ method: 'search', root, what: 'content', globs: (args.glob ?? '*.rs').split(','), outputMode: 'summary', ...spec }))
const percentile = (values, q) => +values.toSorted((a,b) => a-b)[Math.ceil(q * values.length) - 1].toFixed(2)
const summarize = values => ({ n: values.length, medianMs: percentile(values, 0.5), p95Ms: percentile(values, 0.95) })

function session(mode) {
  const child = spawn(exe, [], { windowsHide: true, env: { ...process.env, DSH_FORGE_SEARCH_INDEX: mode }, stdio: ['pipe','pipe','inherit'] })
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
  let id = 0
  return {
    async call(req) {
      const start = performance.now()
      child.stdin.write(JSON.stringify({ ...req, id: ++id }) + '\n')
      const { value: line } = await lines.next()
      const ms = performance.now() - start
      assert.ok(line, 'sidecar exited before replying')
      const answer = JSON.parse(line)
      assert.equal(answer.id, id)
      assert.equal(answer.error, undefined)
      return { ms, value: answer.value, rendered: answer.rendered }
    },
    close() { child.stdin.end() },
  }
}

const timings = modes.map(mode => ({ mode, cold: [], warm: [], perTerm: samples.map(() => []) }))
let checks = 0
const reference = []
// Alternate order on each round. Cold means a fresh process after ping,
// not a flushed filesystem cache. Each session serves both cold and warm runs.
for (let round = 0; round < rounds; round++) {
  for (const run of round % 2 ? timings.toReversed() : timings) {
    const agent = session(run.mode)
    try {
      await agent.call({ method: 'ping' })
      const indexes = [0, ...samples.map((_, i) => i), ...samples.map((_, i) => i).reverse()]
      for (const [n,i] of indexes.entries()) {
        const { ms, value, rendered } = await agent.call(samples[i])
        assert.equal(value.scanComplete, true, 'select a readable text-only glob for timings')
        const fingerprint = digest(JSON.stringify([value, rendered]))
        reference[i] ??= { matches: value.matchedTotal, fingerprint }
        assert.equal(fingerprint, reference[i].fingerprint, 'scan metadata or displayed answer changed')
        checks++
        if (n === 0) run.cold.push(ms)
        else { run.warm.push(ms); run.perTerm[i].push(ms) }
      }
    } finally { agent.close() }
  }
}
console.log(JSON.stringify({
  binary: digest(readFileSync(exe)), root, glob: samples[0].globs, checks, rounds,
  queries: samples.map((q,i) => ({ terms: q.pattern ?? q.patterns, ...reference[i] })),
  results: timings.map(({ mode, cold, warm, perTerm }) => ({ mode, cold: summarize(cold), warm: summarize(warm), perTerm: perTerm.map(summarize) })),
}, null, 2))

/** Execute a command in a fresh Git Bash process through DSH's subprocess service. */
import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import { bashOutputShort } from './dsl.generated.ts'
import { checkConfinement, resolveRuntime } from './fbr-runtime.ts'
import { interpretRun, invalidCheck, runChecked } from './verify.ts'
import { resolveWorkdir, type ForgeExec, type ToolFailure, type WorkingDirectories } from './exec.ts'
import type { ForgePolicyService, ForgeSandboxPolicy } from './execution.ts'

const DEFAULT_TIMEOUT_MS = 120_000
const MAX_TIMEOUT_MS = 600_000
const MAX_OUTPUT_BYTES = 64 * 1024
const MAX_OUTPUT_ARTIFACTS = 128
const MAX_OUTPUT_ARTIFACTS_PER_AGENT = 32
const MAX_OUTPUT_ARTIFACT_BYTES = 8 * 1024 * 1024
const MAX_OUTPUT_ARTIFACT_BYTES_PER_AGENT = 2 * 1024 * 1024
const OUTPUT_ARTIFACT_TTL_MS = 15 * 60_000
const MAX_COMPACT_RENDER_BYTES = 4 * 1024
const AUTO_SUMMARIZE_TEST_BYTES = 1536
const MAX_COMMAND_CHARACTERS = 64 * 1024

interface ProcessHandle {
  done: Promise<{ exitCode: number | null }>
  collected: {
    stdout?: { readFrom(offset: number): { text: string; lossy: boolean } }
    stderr?: { readFrom(offset: number): { text: string; lossy: boolean } }
  }
  waitForExit?(): Promise<unknown>
}

interface BashSubprocess {
  spawn(spec: {
    argv: string[]
    env?: Record<string, string>
    cwd: string
    signal: AbortSignal
    graceMs: number
    stdio: { stdin: { data: string }; stdout: { maxBytes: number }; stderr: { maxBytes: number } }
  }): ProcessHandle
}

interface BashSandbox {
  describe?(signal: AbortSignal): Promise<{ runner: string } | undefined>
  confine(argv: string[], policy: ForgeSandboxPolicy, signal: AbortSignal): Promise<{ argv: string[]; enforcement?: string }>
}

interface BashServices {
  get?(name: string): unknown
  outputStore?: BashOutputStore
  fbrRoot?: string
}

interface BashOutput {
  status: 'completed' | 'timed_out' | 'terminated'
  exitCode: number
  stdout: string
  stderr: string
  stdoutTruncated: boolean
  stderrTruncated: boolean
  sandboxMode: string
  stdoutBytes: number
  stderrBytes: number
  stdoutLines: number
  stderrLines: number
  outputRef?: string
  outputStream?: 'stdout' | 'stderr'
  outputOffset?: number
  outputNextOffset?: number
  outputComplete?: boolean
  verification?: Awaited<ReturnType<typeof runChecked>>['verification']
}

interface OutputArtifact {
  agent: object
  stdout: string
  stderr: string
  status: BashOutput['status']
  exitCode: number
  sandboxMode: string
  stdoutTruncated: boolean
  stderrTruncated: boolean
  expiresAt: number
  bytes: number
}

/** Validated and defaulted by forge-core before the host looks up the artifact. */
export interface BashOutputRequest {
  outputRef: string
  stream: 'stdout' | 'stderr'
  offset: number
  limit: number
}

export interface BashOutputStore {
  hasForAgent(agent: object, now?: number): boolean
  put(agent: object | undefined, stdout: string, stderr: string, metadata: Omit<OutputArtifact, 'agent' | 'stdout' | 'stderr' | 'expiresAt' | 'bytes'>): string | undefined
  read(args: BashOutputRequest, agent: object | undefined): BashOutput
  disposeForAgent(agent: object): void
  dispose(): void
}

export function createBashOutputStore(): BashOutputStore {
  const artifacts = new Map<string, OutputArtifact>()
  let totalBytes = 0
  let serial = 0

  const remove = (id: string, entry: OutputArtifact) => {
    artifacts.delete(id)
    totalBytes -= entry.bytes
  }

  const expire = (now: number) => {
    for (const [id, entry] of artifacts) {
      if (entry.expiresAt <= now) remove(id, entry)
    }
  }

  const evictForAgent = (agent: object, incomingBytes: number) => {
    let count = 0
    let agentBytes = 0
    const owned: Array<[string, OutputArtifact]> = []
    for (const pair of artifacts) {
      if (pair[1].agent !== agent) continue
      count++
      agentBytes += pair[1].bytes
      owned.push(pair)
    }
    for (const [id, entry] of owned) {
      if (count < MAX_OUTPUT_ARTIFACTS_PER_AGENT && agentBytes + incomingBytes <= MAX_OUTPUT_ARTIFACT_BYTES_PER_AGENT) break
      remove(id, entry)
      count--
      agentBytes -= entry.bytes
    }
  }

  return {
    hasForAgent(agent: object, now = Date.now()): boolean {
      expire(now)
      for (const entry of artifacts.values()) if (entry.agent === agent) return true
      return false
    },
    put(agent, stdout, stderr, metadata) {
      if (!agent) return undefined
      const bytes = Buffer.byteLength(stdout) + Buffer.byteLength(stderr)
      const now = Date.now()
      expire(now)
      evictForAgent(agent, bytes)
      while (artifacts.size >= MAX_OUTPUT_ARTIFACTS || totalBytes + bytes > MAX_OUTPUT_ARTIFACT_BYTES) {
        // Prefer evicting from the agent holding the most bytes so one noisy subagent cannot wipe another's refs.
        const byAgent = new Map<object, { bytes: number; oldest: [string, OutputArtifact] }>()
        for (const pair of artifacts) {
          const prev = byAgent.get(pair[1].agent)
          if (!prev) byAgent.set(pair[1].agent, { bytes: pair[1].bytes, oldest: pair })
          else prev.bytes += pair[1].bytes
        }
        let victim: [string, OutputArtifact] | undefined
        let heaviest = -1
        for (const info of byAgent.values()) {
          if (info.bytes > heaviest) {
            heaviest = info.bytes
            victim = info.oldest
          }
        }
        if (!victim) return undefined
        remove(victim[0], victim[1])
      }
      const id = 'b' + (++serial).toString(36)
      artifacts.set(id, { ...metadata, agent, stdout, stderr, expiresAt: now + OUTPUT_ARTIFACT_TTL_MS, bytes })
      totalBytes += bytes
      return id
    },
    read({ outputRef: ref, stream, offset, limit }, agent) {
      const artifact = artifacts.get(ref)
      if (!artifact || artifact.expiresAt <= Date.now()) {
        if (artifact) remove(ref, artifact)
        throw new Error('outputRef is missing or expired; command was not re-run')
      }
      if (!agent || artifact.agent !== agent) throw new Error('outputRef belongs to a different agent')
      const bytes = Buffer.from(artifact[stream], 'utf8')
      let start = Math.min(offset, bytes.length)
      while (start > 0 && start < bytes.length && (bytes[start]! & 0xc0) === 0x80) start--
      let end = Math.min(bytes.length, start + limit)
      while (end < bytes.length && (bytes[end]! & 0xc0) === 0x80) end++
      let slice = bytes.subarray(start, end).toString('utf8')
      if (slice.includes('\uFFFD')) slice = slice.replace(/^\uFFFD+|\uFFFD+$/g, '')
      return {
        status: artifact.status, exitCode: artifact.exitCode,
        stdout: stream === 'stdout' ? slice : '', stderr: stream === 'stderr' ? slice : '',
        stdoutTruncated: artifact.stdoutTruncated, stderrTruncated: artifact.stderrTruncated,
        sandboxMode: artifact.sandboxMode,
        stdoutBytes: Buffer.byteLength(artifact.stdout), stderrBytes: Buffer.byteLength(artifact.stderr),
        stdoutLines: lineCount(artifact.stdout), stderrLines: lineCount(artifact.stderr),
        outputRef: ref, outputStream: stream, outputOffset: start, outputNextOffset: end,
        outputComplete: end >= bytes.length,
      }
    },
    disposeForAgent(agent: object) {
      for (const [id, artifact] of artifacts) {
        if (artifact.agent === agent) remove(id, artifact)
      }
    },
    dispose() {
      artifacts.clear()
      totalBytes = 0
    },
  }
}


const BASH_PARAMETERS: ParameterSchemaSpec = {
  command: { type: 'string', required: true },
  timeoutMs: { type: 'integer', description: `1-${MAX_TIMEOUT_MS}, default ${DEFAULT_TIMEOUT_MS}.` },
  outputMode: { type: 'string', enum: ['compact', 'full'] },
  check: {
    type: 'array', items: { type: 'string' },
    description: 'Verification archive only, not command scope. Omit or use [] for normal commands. '
      + '["process"|"tap"|"cargo", "batch:N" and/or workspace-relative regular files]. No directories or glob expansion.',
  },
}

const BASH_OUTPUT = {
  type: 'object',
  additionalProperties: false,
  properties: {
    status: { type: 'string', enum: ['completed', 'timed_out', 'terminated'], required: true },
    exitCode: { type: 'integer', required: true },
    stdout: { type: 'string', required: true },
    stderr: { type: 'string', required: true },
    stdoutTruncated: { type: 'boolean', required: true },
    stderrTruncated: { type: 'boolean', required: true },
    sandboxMode: { type: 'string', required: true },
    stdoutBytes: { type: 'integer', required: true },
    stderrBytes: { type: 'integer', required: true },
    stdoutLines: { type: 'integer', required: true },
    stderrLines: { type: 'integer', required: true },
    outputRef: { type: 'string' },
    outputStream: { type: 'string', enum: ['stdout', 'stderr'] },
    outputOffset: { type: 'integer' },
    outputNextOffset: { type: 'integer' },
    outputComplete: { type: 'boolean' },
    verification: { type: 'object', additionalProperties: true },
  },
} as const

function failure(error: unknown): ToolFailure {
  return { error: error instanceof Error ? error.message : String(error) }
}

function service<T>(exec: ForgeExec | undefined, host: BashServices, name: string): T | undefined {
  try {
    const scoped = exec?.agent?.ctx?.get(name)
    if (scoped !== undefined) return scoped as T
  } catch {
    // A scoped context may not expose an optional service. Fall back to the host.
  }
  try {
    return host.get?.(name) as T | undefined
  } catch {
    return undefined
  }
}

function lineCount(text: string): number {
  return text ? text.split('\n').length : 0
}

function trimUtf8(text: string, maxBytes: number, fromEnd = false): string {
  const bytes = Buffer.from(text, 'utf8')
  const selected = fromEnd ? bytes.subarray(Math.max(0, bytes.length - maxBytes)) : bytes.subarray(0, maxBytes)
  let decoded = selected.toString('utf8')
  if (decoded.includes('\uFFFD')) decoded = decoded.replace(/^\uFFFD+|\uFFFD+$/g, '')
  return decoded
}

function compactRender(text: string, outputRef?: string): string {
  if (Buffer.byteLength(text) <= MAX_COMPACT_RENDER_BYTES) return text
  const marker = outputRef
    ? `\n[clipped; outputRef=${outputRef}]`
    : '\n[clipped; output unavailable]'
  return `${trimUtf8(text, MAX_COMPACT_RENDER_BYTES - Buffer.byteLength(marker))}${marker}`
}

function excerpt(label: string, text: string): string {
  const byteLength = Buffer.byteLength(text)
  const rows = text.split(/\r?\n/u)
  const headRaw = trimUtf8(text, 800)
  const remainingBytes = byteLength - Buffer.byteLength(headRaw)
  const tailRaw = remainingBytes > 0 ? trimUtf8(text, Math.min(1400, remainingBytes), true) : ''
  const numbered = (body: string, firstLine: number) => body.split(/\r?\n/u)
    .map((line, index) => `${firstLine + index}: ${line}`).join('\n')
  const head = numbered(headRaw, 1)
  const diagnostic = rows
    .map((line, index) => ({ line, number: index + 1 }))
    .filter(({ line }) => /\b(error|fatal|panic|exception|failed|warning)\b/i.test(line))
    .slice(0, 6)
    .map(({ line, number }) => `${number}: ${trimUtf8(line, 160)}${Buffer.byteLength(line) > 160 ? ' …[line clipped]' : ''}`)
  const sections = [`${label} (${byteLength} bytes, ${rows.length} lines)`]
  sections.push(`head\n${head}`)
  if (diagnostic.length) sections.push(`diagnostics\n${[...new Set(diagnostic)].join('\n')}`)
  if (tailRaw) {
    const tailRows = tailRaw.split(/\r?\n/u)
    const tailFirstLine = Math.max(1, rows.length - tailRows.length + 1)
    sections.push(`tail\n${numbered(tailRaw, tailFirstLine)}`)
  }
  return sections.join('\n')
}

function passingTestReport(value: BashOutput): { format?: 'tap' | 'cargo'; tests: ReturnType<typeof interpretRun> } | undefined {
  if (value.stdoutTruncated || value.stderrTruncated) return undefined
  const format = /^TAP version \d+/m.test(value.stdout) ? 'tap' : /^test result: /m.test(value.stdout) ? 'cargo' : undefined
  const tests = value.verification ?? (format ? interpretRun(value, format) : undefined)
  if (tests?.status === 'passed' && tests.passed) return { format, tests }
  return undefined
}

function outputStatus(value: BashOutput): string {
  const status = `${value.status} (exit ${value.exitCode}, ${value.sandboxMode})`
  const v = value.verification
  if (!v) return status
  const totals = v.passed === undefined ? '' : ` · ${v.passed} passed, ${v.failed} failed, ${v.skipped} skipped`
  return [status, `${v.kind} ${v.status}${totals}`, v.reason, v.batch ? '#' + v.batch : '',
    'recordId' in v ? 'archived ' + v.recordId : 'archive failed ' + v.archiveError,
    `${v.dependencyScope.selected} selected + ${v.dependencyScope.added} static dependencies`, v.limitation,
    v.changed?.length ? 'changed=' + JSON.stringify(v.changed) : ''].filter(Boolean).join(' · ')
}

function capturedOutput(value: BashOutput): string {
  const lines = [outputStatus(value)]
  for (const stream of ['stdout', 'stderr'] as const) {
    const truncated = stream === 'stdout' ? value.stdoutTruncated : value.stderrTruncated
    if (value[stream]) lines.push(stream + '\n' + value[stream] + (truncated ? '\n[collection cap reached]' : ''))
  }
  return lines.join('\n\n')
}

export function renderBashOutput(args: unknown, value: BashOutput): Array<{ type: 'text'; text: string }> {
  const input = typeof args === 'object' && args !== null ? args as Record<string, unknown> : {}
  const lines = [outputStatus(value)]
  if (value.outputRef && value.outputStream) {
    const text = value.outputStream === 'stdout' ? value.stdout : value.stderr
    lines.push(`${value.outputStream} bytes ${value.outputOffset}-${value.outputNextOffset}${value.outputComplete ? ' (complete)' : ' (more available)'}\n${text}`)
    return [{ type: 'text', text: lines.join('\n\n') }]
  }
  const captured = capturedOutput(value)
  const capturedBytes = Buffer.byteLength(captured)
  const passingTests = passingTestReport(value)
  const autoSummarizeTests = Boolean(value.outputRef && passingTests && capturedBytes > AUTO_SUMMARIZE_TEST_BYTES)
  if (input.outputMode === 'full' || (capturedBytes <= MAX_COMPACT_RENDER_BYTES && !autoSummarizeTests)) {
    return [{ type: 'text', text: captured }]
  }
  if (value.outputRef) lines.push(`[outputRef=${value.outputRef}; inspect slices via forge_query bashOutput("${value.outputRef}", stream="stdout", offset=0, limit=8192)]`)
  else lines.push('[full output could not be retained for expansion]')
  const summarized = Boolean(value.outputRef && passingTests)
  if (summarized && !value.verification && passingTests) {
    lines.push(`${passingTests.format} · ${passingTests.tests.passed} passed, ${passingTests.tests.failed} failed, ${passingTests.tests.skipped} skipped`)
  }
  for (const stream of ['stdout', 'stderr'] as const) {
    if (summarized && stream === 'stdout') continue
    const text = value[stream]
    if (!text) continue
    const truncated = stream === 'stdout' ? value.stdoutTruncated : value.stderrTruncated
    const body = Buffer.byteLength(text) > MAX_COMPACT_RENDER_BYTES / 2 ? excerpt(stream, text) : stream + '\n' + text
    lines.push(body + (truncated ? '\n[collection cap reached. Unavailable bytes cannot be expanded.]' : ''))
  }
  return [{ type: 'text', text: compactRender(lines.join('\n\n'), value.outputRef) }]
}

export function createBashTool(bashPath: string, host: BashServices) {
  const store = host.outputStore ?? createBashOutputStore()
  const shellName = process.platform === 'win32' ? 'Git Bash' : 'Bash'
  return {
    name: 'forge_bash',
    description: `${shellName} shell. Omit check for normal commands. Long output is summarized; read slices via outputRef.`,
    parameters: BASH_PARAMETERS,
    hygiene: { zeroMeansAbsent: ['timeoutMs'] },
    output: { schema: BASH_OUTPUT, render: (args: unknown, value: BashOutput) => renderBashOutput(args, value) },
    isConcurrencySafe: () => false,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      const check = args.check as string[] | undefined
      if (!check || check.length === 0) return run(args, exec)
      const [kind, ...selection] = check
      if (!['process','tap','cargo'].includes(kind) || !selection.length) throw invalidCheck('expected process, tap or cargo followed by batch:N or files')
      const batches = selection.filter(s => s.startsWith('batch:'))
      if (batches.length > 1 || batches.some(s => !/^batch:[1-9]\d*$/.test(s))) throw invalidCheck('expected one positive batch:N')
      const batch = batches.length ? Number(batches[0].slice(6)) : undefined
      const files = selection.filter(s => !s.startsWith('batch:'))
      const cwd = await resolveWorkdir(exec, service<WorkingDirectories>(exec, host, 'workingDirectory'))
      const scoped = { ...exec, cwd }
      const { out, verification } = await runChecked<BashOutput>({ kind, batch, files, command:args.command }, scoped, () => run(args, scoped))
      const result: BashOutput = { ...out, verification }
      retainOutputIfNeeded(args, result, scoped)
      if (result.outputRef && !verification.outputRef) {
        result.verification = { ...verification, outputRef: result.outputRef }
      }
      return result
    },
    // Only internal recipes supply argv. Tool arguments cannot select this
    // internal path, and user data is passed over stdin without shell parsing.
    runProgram(argv: string[], stdin: string, timeoutMs: unknown, exec?: ForgeExec, options?: { retainOutput?: boolean }) {
      return run({ timeoutMs }, exec, { argv, stdin, retainOutput: options?.retainOutput })
    },
  }

  function retainOutputIfNeeded(args: Record<string, unknown>, value: BashOutput, exec?: ForgeExec): void {
    if (value.outputRef || args.outputMode === 'full') return
    const capturedBytes = Buffer.byteLength(capturedOutput(value))
    const autoSummarizeTests = capturedBytes > AUTO_SUMMARIZE_TEST_BYTES && Boolean(passingTestReport(value))
    if (capturedBytes <= MAX_COMPACT_RENDER_BYTES && !autoSummarizeTests) return
    value.outputRef = store.put(exec?.agent, value.stdout, value.stderr, {
      status: value.status, exitCode: value.exitCode, sandboxMode: value.sandboxMode,
      stdoutTruncated: value.stdoutTruncated, stderrTruncated: value.stderrTruncated,
    })
  }

  async function run(args: Record<string, unknown>, exec?: ForgeExec, program?: { argv: string[]; stdin: string; retainOutput?: boolean }): Promise<BashOutput | ToolFailure> {
      const retainOutput = program?.retainOutput !== false
      try {
        if (args.outputRef !== undefined || args.stream !== undefined || args.offset !== undefined || args.limit !== undefined) {
          throw new Error(`use forge_query ${bashOutputShort} to read a captured result`)
        }
        if (args.outputMode !== undefined && args.outputMode !== 'compact' && args.outputMode !== 'full') {
          throw new Error('outputMode must be compact or full')
        }
        const command = program ? program.argv[0] : args.command
        if (typeof command !== 'string' || !command.trim()) throw new Error('command must be a non-empty string')
        if (command.length > MAX_COMMAND_CHARACTERS) throw new Error(`command exceeds ${MAX_COMMAND_CHARACTERS} characters`)

        const timeoutMs = args.timeoutMs ?? DEFAULT_TIMEOUT_MS
        if (!Number.isInteger(timeoutMs) || (timeoutMs as number) < 1 || (timeoutMs as number) > MAX_TIMEOUT_MS) {
          throw new Error(`timeoutMs must be an integer from 1 to ${MAX_TIMEOUT_MS}`)
        }

        const subprocess = service<BashSubprocess>(exec, host, 'subprocess')
        const policies = service<ForgePolicyService>(exec, host, 'sandboxPolicy')
        if (!subprocess?.spawn || !policies?.resolve) throw new Error('forge_bash requires DSH subprocess and sandboxPolicy services')

        const policy = policies.resolve({ session: exec?.agent?.session })
        if (!['read-only', 'workspace-write', 'danger-full-access'].includes(policy.mode) || !policy.workspaceRoot) {
          throw new Error('invalid DSH execution policy')
        }

        const timeout = AbortSignal.timeout(timeoutMs as number)
        const signal = exec?.signal ? AbortSignal.any([exec.signal, timeout]) : timeout
        signal.throwIfAborted()
        const cwd = await resolveWorkdir(exec, service<WorkingDirectories>(exec, host, 'workingDirectory'))
        signal.throwIfAborted()
        const runtime = !program && host.fbrRoot && policy.mode !== 'danger-full-access'
          ? resolveRuntime(host.fbrRoot, policy, cwd) : undefined
        const argv = program?.argv ?? [...(runtime?.prefix ?? [bashPath]), '--noprofile', '--norc', '-c', command]
        if (!argv[0]) throw new Error('forge_bash requires a local Bash executable for this execution mode')
        let effectiveArgv = argv
        if (policy.mode !== 'danger-full-access') {
          const sandbox = service<BashSandbox>(exec, host, 'sandbox')
          if (!sandbox?.confine) throw new Error('forge_bash requires DSH process confinement in this sandbox mode')
          if (runtime && (await sandbox.describe?.(signal))?.runner !== 'windows-acl') {
            throw new Error('FBR requires the DSH windows-acl sandbox provider')
          }
          effectiveArgv = (await sandbox.confine([...argv], policy, signal)).argv
          signal.throwIfAborted()
          if (runtime) {
            checkConfinement(effectiveArgv, argv, policy)
            runtime.verifyBeforeSpawn()
          }
        }

        const handle = subprocess.spawn({
          argv: effectiveArgv,
          ...(runtime ? { env: runtime.env } : {}),
          cwd,
          signal,
          graceMs: 1_000,
          stdio: { stdin: { data: program?.stdin ?? '' }, stdout: { maxBytes: MAX_OUTPUT_BYTES }, stderr: { maxBytes: MAX_OUTPUT_BYTES } },
        })

        // A rejected done also needs managed-range quiescence. A failed wait is
        // a provider failure, not evidence that a deadline cleaned up the tree.
        let timeoutError = ''
        let done: Awaited<ProcessHandle['done']>
        try {
          done = await handle.done
        } catch (error) {
          if (!timeout.aborted || exec?.signal?.aborted) throw exec?.signal?.reason ?? error
          done = { exitCode: null }
          timeoutError = error instanceof Error ? error.message : String(error)
        } finally {
          const exited = await handle.waitForExit?.()
          if (runtime && exited !== true) {
            throw new Error('FBR requires managed subprocess exit observation')
          }
        }
        if (exec?.signal?.aborted) throw exec.signal.reason ?? new Error('aborted')
        const stdout = handle.collected.stdout?.readFrom(0) ?? { text: '', lossy: false }
        const stderr = handle.collected.stderr?.readFrom(0) ?? { text: '', lossy: false }
        const stderrText = stderr.text || timeoutError
        const value: BashOutput = {
          status: timeout.aborted ? 'timed_out' : done.exitCode === null ? 'terminated' : 'completed',
          exitCode: done.exitCode ?? -1,
          stdout: stdout.text,
          stderr: stderrText,
          stdoutTruncated: stdout.lossy,
          stderrTruncated: stderr.lossy,
          sandboxMode: policy.mode,
          stdoutBytes: Buffer.byteLength(stdout.text), stderrBytes: Buffer.byteLength(stderrText),
          stdoutLines: lineCount(stdout.text), stderrLines: lineCount(stderrText),
        }
        if (retainOutput) retainOutputIfNeeded(args, value, exec)
        return value
      } catch (error) {
        return failure(error)
      }
  }
}

/** Execute a command in a fresh Git Bash process through DSH's subprocess service. */
import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import { randomUUID } from 'node:crypto'
import { interpretRun, runChecked } from './verify.ts'
import { resolveWorkdir, type ForgeExec, type ToolFailure, type WorkingDirectories } from './exec.ts'
import type { ForgePolicyService, ForgeSandboxPolicy } from './execution.ts'

const DEFAULT_TIMEOUT_MS = 120_000
const MAX_TIMEOUT_MS = 600_000
const MAX_OUTPUT_BYTES = 64 * 1024
const MAX_OUTPUT_ARTIFACTS = 128
const MAX_OUTPUT_ARTIFACT_BYTES = 8 * 1024 * 1024
const OUTPUT_ARTIFACT_TTL_MS = 15 * 60_000
const DEFAULT_OUTPUT_SLICE_BYTES = 8 * 1024
const MAX_OUTPUT_SLICE_BYTES = 32 * 1024
const MAX_COMPACT_RENDER_BYTES = 8 * 1024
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
    cwd: string
    signal: AbortSignal
    graceMs: number
    stdio: { stdin: { data: string }; stdout: { maxBytes: number }; stderr: { maxBytes: number } }
  }): ProcessHandle
}

interface BashSandbox {
  confine(argv: string[], policy: ForgeSandboxPolicy, signal: AbortSignal): Promise<{ argv: string[]; enforcement?: string }>
}

interface BashServices {
  get?(name: string): unknown
  admitOutputReader?(agent: object): void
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

const outputArtifacts = new Map<string, OutputArtifact>()
let outputArtifactBytes = 0

const BASH_PARAMETERS: ParameterSchemaSpec = {
  command: { type: 'string', required: true },
  timeoutMs: { type: 'integer', description: `1-${MAX_TIMEOUT_MS}, default ${DEFAULT_TIMEOUT_MS}.` },
  outputMode: { type: 'string', enum: ['compact', 'full'] },
  check: { type: 'array', items: { type: 'string' }, description: 'Archive ["tap"|"cargo"|"process", "batch:1" and/or file paths].' },
}

const BASH_OUTPUT_READ_PARAMETERS: ParameterSchemaSpec = {
  outputRef: { type: 'string', required: true, description: 'Read a previously captured command result without re-running it.' },
  stream: { type: 'string', enum: ['stdout', 'stderr'], description: 'Stream to read from outputRef.' },
  offset: { type: 'integer', description: 'Zero-based UTF-8 byte offset for outputRef reads; default 0.' },
  limit: { type: 'integer', description: `Maximum UTF-8 bytes returned from outputRef; default ${DEFAULT_OUTPUT_SLICE_BYTES}, maximum ${MAX_OUTPUT_SLICE_BYTES}.` },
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

function compactRender(text: string, expandable: boolean): string {
  if (Buffer.byteLength(text) <= MAX_COMPACT_RENDER_BYTES) return text
  const marker = expandable
    ? '\n[…compact output clipped. Use forge_bash_output with outputRef to inspect captured bytes.]'
    : '\n[…compact output clipped. Full output could not be retained for expansion.]'
  return `${trimUtf8(text, MAX_COMPACT_RENDER_BYTES - Buffer.byteLength(marker))}${marker}`
}

function excerpt(label: string, text: string): string {
  const byteLength = Buffer.byteLength(text)
  const rows = text.split(/\r?\n/u)
  const headRaw = trimUtf8(text, 1200)
  const remainingBytes = byteLength - Buffer.byteLength(headRaw)
  const tailRaw = remainingBytes > 0 ? trimUtf8(text, Math.min(2400, remainingBytes), true) : ''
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

function expireOutputs(now: number): void {
  for (const [id, entry] of outputArtifacts) {
    if (entry.expiresAt <= now) {
      outputArtifacts.delete(id)
      outputArtifactBytes -= entry.bytes
    }
  }
}

export function hasBashOutputsForAgent(agent: object, now = Date.now()): boolean {
  expireOutputs(now)
  for (const entry of outputArtifacts.values()) if (entry.agent === agent) return true
  return false
}

function outputRefFor(agent: object | undefined, stdout: string, stderr: string, metadata: Omit<OutputArtifact, 'agent' | 'stdout' | 'stderr' | 'expiresAt' | 'bytes'>): string | undefined {
  if (!agent) return undefined
  const bytes = Buffer.byteLength(stdout) + Buffer.byteLength(stderr)
  const now = Date.now()
  expireOutputs(now)
  while (outputArtifacts.size >= MAX_OUTPUT_ARTIFACTS || outputArtifactBytes + bytes > MAX_OUTPUT_ARTIFACT_BYTES) {
    const oldest = outputArtifacts.entries().next().value as [string, OutputArtifact] | undefined
    if (!oldest) return undefined
    outputArtifacts.delete(oldest[0])
    outputArtifactBytes -= oldest[1].bytes
  }
  const id = randomUUID()
  outputArtifacts.set(id, { ...metadata, agent, stdout, stderr, expiresAt: now + OUTPUT_ARTIFACT_TTL_MS, bytes })
  outputArtifactBytes += bytes
  return id
}

function readOutputRef(args: Record<string, unknown>, agent: object | undefined): BashOutput {
  const ref = typeof args.outputRef === 'string' ? args.outputRef : ''
  const artifact = outputArtifacts.get(ref)
  if (!artifact || artifact.expiresAt <= Date.now()) {
    if (artifact) { outputArtifacts.delete(ref); outputArtifactBytes -= artifact.bytes }
    throw new Error('outputRef is missing or expired; command was not re-run')
  }
  if (!agent || artifact.agent !== agent) throw new Error('outputRef belongs to a different agent')
  const stream = args.stream ?? 'stdout'
  if (stream !== 'stdout' && stream !== 'stderr') throw new Error('stream must be stdout or stderr')
  const offset = args.offset ?? 0
  const limit = args.limit ?? DEFAULT_OUTPUT_SLICE_BYTES
  if (!Number.isSafeInteger(offset) || (offset as number) < 0) throw new Error('offset must be a non-negative integer')
  if (!Number.isSafeInteger(limit) || (limit as number) < 1 || (limit as number) > MAX_OUTPUT_SLICE_BYTES) {
    throw new Error(`limit must be an integer from 1 to ${MAX_OUTPUT_SLICE_BYTES}`)
  }
  const text = stream === 'stdout' ? artifact.stdout : artifact.stderr
  const bytes = Buffer.from(text, 'utf8')
  let start = Math.min(offset as number, bytes.length)
  while (start > 0 && start < bytes.length && (bytes[start]! & 0xc0) === 0x80) start--
  let end = Math.min(bytes.length, start + (limit as number))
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

function renderOutput(args: unknown, value: BashOutput): Array<{ type: 'text'; text: string }> {
  const input = typeof args === 'object' && args !== null ? args as Record<string, unknown> : {}
  const lines = [outputStatus(value)]
  if (value.outputRef && value.outputStream) {
    const text = value.outputStream === 'stdout' ? value.stdout : value.stderr
    lines.push(`${value.outputStream} bytes ${value.outputOffset}-${value.outputNextOffset}${value.outputComplete ? ' (complete)' : ' (more available)'}\n${text}`)
    return [{ type: 'text', text: lines.join('\n\n') }]
  }
  const captured = capturedOutput(value)
  if (input.outputMode === 'full' || Buffer.byteLength(captured) <= MAX_COMPACT_RENDER_BYTES) {
    return [{ type: 'text', text: captured }]
  }
  if (value.outputRef) lines.push('Full captured output is available with outputRef=' + value.outputRef + '. Call forge_bash_output with stream and byte offset to read it.')
  else lines.push('Full captured output could not be retained for expansion.')
  const format = /^TAP version \d+/m.test(value.stdout) ? 'tap' : /^test result: /m.test(value.stdout) ? 'cargo' : undefined
  const tests = value.verification ?? (format ? interpretRun(value, format) : undefined)
  const summarized = value.outputRef && tests?.status === 'passed' && tests.passed && !value.stdoutTruncated && !value.stderrTruncated
  if (summarized && !value.verification) lines.push(`${format} · ${tests.passed} passed, ${tests.failed} failed, ${tests.skipped} skipped`)
  for (const stream of ['stdout', 'stderr'] as const) {
    if (summarized && stream === 'stdout') continue
    const text = value[stream]
    if (!text) continue
    const truncated = stream === 'stdout' ? value.stdoutTruncated : value.stderrTruncated
    const body = Buffer.byteLength(text) > MAX_COMPACT_RENDER_BYTES / 2 ? excerpt(stream, text) : stream + '\n' + text
    lines.push(body + (truncated ? '\n[collection cap reached. Unavailable bytes cannot be expanded.]' : ''))
  }
  return [{ type: 'text', text: compactRender(lines.join('\n\n'), Boolean(value.outputRef)) }]
}

export function createBashTool(bashPath: string, host: BashServices) {
  const shellName = process.platform === 'win32' ? 'Git Bash' : 'Bash'
  return {
    name: 'forge_bash',
    description: `${shellName}. Use pwsh for PowerShell. Long logs summarized.`,
    parameters: BASH_PARAMETERS,
    hygiene: { zeroMeansAbsent: ['timeoutMs'] },
    output: { schema: BASH_OUTPUT, render: (args: unknown, value: BashOutput) => renderOutput(args, value) },
    isConcurrencySafe: () => false,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      if (!args.check) return run(args, exec)
      const [kind, ...selection] = args.check as string[]
      if (!['process','tap','cargo'].includes(kind) || !selection.length) throw Error('check needs process, tap or cargo followed by batch:N or files')
      const batches = selection.filter(s => s.startsWith('batch:'))
      if (batches.length > 1 || batches.some(s => !/^batch:[1-9]\d*$/.test(s))) throw Error('expected one positive batch:N')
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
    runProgram(argv: string[], stdin: string, timeoutMs: unknown, exec?: ForgeExec) {
      return run({ timeoutMs }, exec, { argv, stdin })
    },
  }

  function retainOutputIfNeeded(args: Record<string, unknown>, value: BashOutput, exec?: ForgeExec): void {
    if (value.outputRef || args.outputMode === 'full') return
    if (Buffer.byteLength(capturedOutput(value)) <= MAX_COMPACT_RENDER_BYTES) return
    value.outputRef = outputRefFor(exec?.agent, value.stdout, value.stderr, {
      status: value.status, exitCode: value.exitCode, sandboxMode: value.sandboxMode,
      stdoutTruncated: value.stdoutTruncated, stderrTruncated: value.stderrTruncated,
    })
    if (value.outputRef && exec?.agent) host.admitOutputReader?.(exec.agent)
  }

  async function run(args: Record<string, unknown>, exec?: ForgeExec, program?: {argv: string[], stdin: string}): Promise<BashOutput | ToolFailure> {
      try {
        if (args.outputRef !== undefined || args.stream !== undefined || args.offset !== undefined || args.limit !== undefined) {
          throw new Error('use forge_bash_output to read a captured result')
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
        const argv = program?.argv ?? [bashPath, '--noprofile', '--norc', '-c', command]
        let effectiveArgv = argv
        if (policy.mode !== 'danger-full-access') {
          const sandbox = service<BashSandbox>(exec, host, 'sandbox')
          if (!sandbox?.confine) throw new Error('forge_bash requires DSH process confinement in this sandbox mode')
          effectiveArgv = (await sandbox.confine(argv, policy, signal)).argv
          signal.throwIfAborted()
        }

        const handle = subprocess.spawn({
          argv: effectiveArgv,
          cwd,
          signal,
          graceMs: 1_000,
          stdio: { stdin: { data: program?.stdin ?? '' }, stdout: { maxBytes: MAX_OUTPUT_BYTES }, stderr: { maxBytes: MAX_OUTPUT_BYTES } },
        })

        try {
          const done = await handle.done
          await handle.waitForExit?.()
          const stdout = handle.collected.stdout?.readFrom(0) ?? { text: '', lossy: false }
          const stderr = handle.collected.stderr?.readFrom(0) ?? { text: '', lossy: false }
          const value: BashOutput = {
            status: timeout.aborted ? 'timed_out' : done.exitCode === null ? 'terminated' : 'completed',
            exitCode: done.exitCode ?? -1,
            stdout: stdout.text,
            stderr: stderr.text,
            stdoutTruncated: stdout.lossy,
            stderrTruncated: stderr.lossy,
            sandboxMode: policy.mode,
            stdoutBytes: Buffer.byteLength(stdout.text), stderrBytes: Buffer.byteLength(stderr.text),
            stdoutLines: lineCount(stdout.text), stderrLines: lineCount(stderr.text),
          }
          retainOutputIfNeeded(args, value, exec)
          return value
        } catch (error) {
          if (exec?.signal?.aborted) throw exec.signal.reason ?? error
          if (timeout.aborted) {
            return {
              status: 'timed_out', exitCode: -1, stdout: '',
              stderr: error instanceof Error ? error.message : String(error),
              stdoutTruncated: false, stderrTruncated: false, sandboxMode: policy.mode,
              stdoutBytes: 0, stderrBytes: Buffer.byteLength(error instanceof Error ? error.message : String(error)),
              stdoutLines: 0, stderrLines: lineCount(error instanceof Error ? error.message : String(error)),
            } satisfies BashOutput
          }
          throw error
        } finally {
          await handle.waitForExit?.().catch(() => undefined)
        }
      } catch (error) {
        return failure(error)
      }
  }
}

export function createBashOutputTool() {
  return {
    name: 'forge_bash_output',
    description: 'Read a bounded slice of previously captured forge_bash stdout or stderr. This does not re-run the command.',
    parameters: BASH_OUTPUT_READ_PARAMETERS,
    hygiene: { zeroMeansAbsent: ['limit'] },
    output: { schema: BASH_OUTPUT, render: (args: unknown, value: BashOutput) => renderOutput(args, value) },
    isConcurrencySafe: () => true,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try { return readOutputRef(args, exec?.agent) }
      catch (error) { return failure(error) }
    },
  }
}

export function disposeBashOutputsForAgent(agent: object): void {
  for (const [id, artifact] of outputArtifacts) {
    if (artifact.agent !== agent) continue
    outputArtifacts.delete(id)
    outputArtifactBytes -= artifact.bytes
  }
}

export function disposeBashOutputs(): void {
  outputArtifacts.clear()
  outputArtifactBytes = 0
}

/** Execute a command in a fresh Git Bash process through DSH's subprocess service. */
import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import { resolveWorkdir, type ForgeExec, type ToolFailure, type WorkingDirectories } from './exec.ts'
import type { ForgePolicyService, ForgeSandboxPolicy } from './execution.ts'

const DEFAULT_TIMEOUT_MS = 120_000
const MAX_TIMEOUT_MS = 600_000
const MAX_OUTPUT_BYTES = 64 * 1024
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
}

interface BashOutput {
  status: 'completed' | 'timed_out' | 'terminated'
  exitCode: number
  stdout: string
  stderr: string
  stdoutTruncated: boolean
  stderrTruncated: boolean
  sandboxMode: string
}

const BASH_PARAMETERS: ParameterSchemaSpec = {
  command: { type: 'string', required: true, description: 'Shell command in the session workspace; filter output to needed lines.' },
  timeoutMs: { type: 'integer', description: `Deadline in milliseconds; default ${DEFAULT_TIMEOUT_MS}, range 1-${MAX_TIMEOUT_MS}.` },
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

function renderOutput(value: BashOutput): Array<{ type: 'text'; text: string }> {
  const lines = [`${value.status} (exit ${value.exitCode}, ${value.sandboxMode})`]
  if (value.stdout) lines.push(`stdout\n${value.stdout}${value.stdoutTruncated ? '\n[truncated]' : ''}`)
  if (value.stderr) lines.push(`stderr\n${value.stderr}${value.stderrTruncated ? '\n[truncated]' : ''}`)
  return [{ type: 'text', text: lines.join('\n\n') }]
}

export function createBashTool(bashPath: string, host: BashServices) {
  const shellName = process.platform === 'win32' ? 'Git Bash' : 'Bash'
  return {
    name: 'forge_bash',
    description: `Run a fresh ${shellName} process in the session workspace. Returns status and output; use an explicit pwsh invocation for PowerShell cmdlets.`,
    parameters: BASH_PARAMETERS,
    output: { schema: BASH_OUTPUT, render: (_args: unknown, value: BashOutput) => renderOutput(value) },
    isConcurrencySafe: () => false,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        const command = args.command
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
        const argv = [bashPath, '--noprofile', '--norc', '-c', command]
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
          stdio: { stdin: { data: '' }, stdout: { maxBytes: MAX_OUTPUT_BYTES }, stderr: { maxBytes: MAX_OUTPUT_BYTES } },
        })

        try {
          const done = await handle.done
          await handle.waitForExit?.()
          const stdout = handle.collected.stdout?.readFrom(0) ?? { text: '', lossy: false }
          const stderr = handle.collected.stderr?.readFrom(0) ?? { text: '', lossy: false }
          return {
            status: timeout.aborted ? 'timed_out' : done.exitCode === null ? 'terminated' : 'completed',
            exitCode: done.exitCode ?? -1,
            stdout: stdout.text,
            stderr: stderr.text,
            stdoutTruncated: stdout.lossy,
            stderrTruncated: stderr.lossy,
            sandboxMode: policy.mode,
          } satisfies BashOutput
        } catch (error) {
          if (exec?.signal?.aborted) throw exec.signal.reason ?? error
          if (timeout.aborted) {
            return {
              status: 'timed_out', exitCode: -1, stdout: '',
              stderr: error instanceof Error ? error.message : String(error),
              stdoutTruncated: false, stderrTruncated: false, sandboxMode: policy.mode,
            } satisfies BashOutput
          }
          throw error
        } finally {
          await handle.waitForExit?.().catch(() => undefined)
        }
      } catch (error) {
        return failure(error)
      }
    },
  }
}

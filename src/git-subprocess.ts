/**
 * Execute `git` through the host's subprocess capability.
 *
 * The environment is scrubbed the way the harness spawns every child: ambient
 * `GIT_CONFIG_*` entries are dropped (`GIT_CONFIG_COUNT=0`, because credential
 * cleaning removes the indexed keys), prompting is disabled, `GIT_OPTIONAL_LOCKS=0`
 * keeps a read-only status from taking `index.lock` while the user works, and the
 * message locale is pinned so the parsers see the spellings they expect.
 *
 * There is deliberately no `node:child_process` fallback: when the host offers no
 * subprocess capability the Git page says so instead of spawning outside the sandbox.
 *
 * @module dsh-forge/git-subprocess
 */

import { open, realpath } from 'node:fs/promises'
import { within } from './fs-paths.ts'
import { GitReadError, type GitRun, type GitRunResult, type ReadWorktree } from './git-reader.ts'

/** Milliseconds one git child may run before it is abandoned. */
const TIMEOUT_MS = 30_000
/** Bytes of stdout kept for one command; larger output is reported as truncated. */
const OUTPUT_MAX_BYTES = 8 * 1024 * 1024
/** Bytes of stderr kept for diagnostics. */
const STDERR_MAX_BYTES = 16 * 1024
/** Milliseconds a git child gets after termination starts. */
const TERMINATE_GRACE_MS = 2_000
/** One side of a diff is refused above this size rather than truncated. */
export const DIFF_SIDE_MAX_BYTES = 1024 * 1024

/** The slice of `ctx.subprocess` this module needs. */
export interface SubprocessLike {
  spawn(spec: {
    argv: string[]
    cwd?: string
    stdio?: { stdin?: 'ignore' | { data: string }; stdout?: { maxBytes: number } | 'inherit'; stderr?: { maxBytes: number } | 'inherit' }
    graceMs?: number
    signal?: AbortSignal
    env?: Record<string, string>
  }): {
    done: Promise<{ exitCode: number | null; signal?: string | null }>
    collected: { stdout?: { readFrom(offset: number): { text: string; lossy: boolean } }; stderr?: { readFrom(offset: number): { text: string; lossy: boolean } } }
  }
}

/** The scrubbed, git-specific child environment. */
export function gitEnvironment(): Record<string, string> {
  return {
    GIT_CONFIG_COUNT: '0',
    GIT_TERMINAL_PROMPT: '0',
    GIT_OPTIONAL_LOCKS: '0',
    LC_MESSAGES: 'C',
  }
}

/**
 * Build a {@link GitRun} over the host subprocess service.
 *
 * @param service - `ctx.subprocess`, read through the host accessor.
 * @param options - timeout override, for one slow repository.
 * @returns a runner that never throws for a non-zero exit; the reader classifies.
 */
export function createGitRun(service: SubprocessLike, options: { timeoutMs?: number; signal?: AbortSignal } = {}): GitRun {
  const timeoutMs = options.timeoutMs ?? TIMEOUT_MS
  return async (args: string[], runOptions: { cwd?: string } = {}): Promise<GitRunResult> => {
    const timeout = AbortSignal.timeout(timeoutMs)
    const handle = service.spawn({
      argv: ['git', '-c', 'core.fsmonitor=false', '-c', 'core.untrackedCache=false', ...args],
      ...(runOptions.cwd === undefined ? {} : { cwd: runOptions.cwd }),
      stdio: { stdin: 'ignore', stdout: { maxBytes: OUTPUT_MAX_BYTES }, stderr: { maxBytes: STDERR_MAX_BYTES } },
      graceMs: TERMINATE_GRACE_MS,
      signal: options.signal ? AbortSignal.any([timeout, options.signal]) : timeout,
      env: gitEnvironment(),
    })
    let outcome: { exitCode: number | null }
    try { outcome = await handle.done }
    catch (error) {
      // A spawn rejection (git missing) and an abort are both facts the page must show.
      if (timeout.aborted) throw new Error(`git ${args[0] ?? ''} 在 ${timeoutMs}ms 后超时`)
      throw new Error(`无法运行 git：${error instanceof Error ? error.message : String(error)}`)
    }
    const stdout = handle.collected.stdout?.readFrom(0) ?? { text: '', lossy: false }
    const stderr = handle.collected.stderr?.readFrom(0).text ?? ''
    if (stdout.lossy) throw new Error(`git ${args[0] ?? ''} 输出超过 ${OUTPUT_MAX_BYTES} 字节，已放弃本次读取`)
    return { exitCode: outcome.exitCode ?? -1, stdout: stdout.text, stderr }
  }
}

/**
 * Read a worktree file as text within a byte cap.
 *
 * When `toplevel` is supplied, canonical containment inside `toplevel` is
 * verified so symlinks escaping the repository are rejected. Returns `null`
 * only when the file does not exist (`ENOENT`); permission, directory, and
 * containment failures throw {@link GitReadError}.
 */
export const readWorktreeText: ReadWorktree = async (absolute, maxBytes = DIFF_SIDE_MAX_BYTES, toplevel) => {
  let target = absolute
  if (toplevel !== undefined) {
    let canonicalRoot: string
    try { canonicalRoot = await realpath(toplevel) }
    catch (error) {
      throw new GitReadError(`无法解析仓库根目录：${error instanceof Error ? error.message : String(error)}`)
    }
    try { target = await realpath(absolute) }
    catch (error) {
      if ((error as NodeJS.ErrnoException)?.code === 'ENOENT') return null
      throw new GitReadError(`读取工作区文件失败：${error instanceof Error ? error.message : String(error)}`)
    }
    if (!within(canonicalRoot, target)) {
      throw new GitReadError('路径不能超出仓库根目录')
    }
  }

  let handle: Awaited<ReturnType<typeof open>>
  try { handle = await open(target, 'r') }
  catch (error) {
    const code = (error as NodeJS.ErrnoException)?.code
    if (code === 'ENOENT') return null
    if (code === 'EISDIR') throw new GitReadError('目标路径是目录，无法读取文本内容')
    throw new GitReadError(`读取工作区文件失败：${error instanceof Error ? error.message : String(error)}`)
  }
  try {
    const stats = await handle.stat()
    if (stats.isDirectory()) throw new GitReadError('目标路径是目录，无法读取文本内容')
    if (!stats.isFile()) throw new GitReadError('目标路径不是常规文件')
    if (stats.size > maxBytes) return { oversized: true, bytes: stats.size }
    const cap = maxBytes + 1
    const chunks: Buffer[] = []
    let used = 0
    const chunkSize = Math.min(cap, Math.max(stats.size + 1, 4096), 64 * 1024)
    while (used < cap) {
      const buf = Buffer.allocUnsafe(Math.min(chunkSize, cap - used))
      const { bytesRead } = await handle.read(buf, 0, buf.length, null)
      if (bytesRead === 0) break
      chunks.push(bytesRead === buf.length ? buf : buf.subarray(0, bytesRead))
      used += bytesRead
    }
    if (used > maxBytes) return { oversized: true, bytes: Math.max(stats.size, used) }
    return Buffer.concat(chunks, used).toString('utf8')
  } finally {
    await handle.close()
  }
}

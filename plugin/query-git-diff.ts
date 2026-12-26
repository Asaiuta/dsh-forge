/** Prepare bounded read-only Git rows for the Rust Query pipeline. */
import path from 'node:path'
import { forwardSlashes } from './fs-paths.ts'
import { GitReadError, parseNumstat, readGitStatus, resolveInside, type GitEntry, type GitRun } from './git-reader.ts'
import { readGitReview } from './git-review.ts'
import { createGitRun, type SubprocessLike } from './git-subprocess.ts'
import type { ForgeExec } from './exec.ts'

const MAX_FILES = 200
const MAX_PATHS = 20
const MAX_SNAPSHOT_FILES = 2_000
const MAX_PATCH_BYTES = 12 * 1024

export interface GitDiffRequest {
  stepIndex: number
  target: 'worktree' | 'staged' | 'head'
  paths?: string[]
  glob?: string
  maxFiles?: number
  includePatch?: boolean
}

const GIT_DIFF_ARGS = new Set(['stepIndex', 'target', 'paths', 'glob', 'maxFiles', 'includePatch'])
const BATCH_DIFF_EXAMPLE = 'diff("worktree", paths=["a.ts","b.ts"], includePatch=true)'
const DIFF_HELP = `Use diff("head", maxFiles=200), diff("staged"), diff("worktree") or diff("b1"). For patches use ${BATCH_DIFF_EXAMPLE}.`

export function diffTarget(value: unknown): 'worktree' | 'staged' | 'head' | 'ledger' {
  const target = typeof value === 'string' ? value.trim() : ''
  if (target === 'worktree' || target === 'staged' || target === 'head') return target
  if (/^b?0*[1-9]\d*$|^b[1-9]\d*:n\d+$/.test(target)) return 'ledger'
  throw new Error('EPARAM: invalid q.diff target. ' + DIFF_HELP)
}

function hostService<T>(exec: ForgeExec | undefined, name: string, hostService?: (name: string) => unknown): T | undefined {
  try {
    const scoped = exec?.agent?.ctx?.get(name)
    if (scoped !== undefined && scoped !== null) return scoped as T
  }
  catch { /* Fall through to the host context. */ }
  try { return hostService?.(name) as T | undefined }
  catch { return undefined }
}

function relativeToWorkspace(repoPath: string, prefix: string): string | undefined {
  if (!prefix) return repoPath
  if (repoPath === prefix) return ''
  return repoPath.startsWith(`${prefix}/`) ? repoPath.slice(prefix.length + 1) : undefined
}

function exactPaths(root: string, paths: unknown): string[] | undefined {
  if (paths === undefined) return undefined
  if (!Array.isArray(paths) || paths.length < 1 || paths.length > MAX_PATHS) {
    throw new Error(`q.diff paths must be an array of 1-${MAX_PATHS} exact paths. Use ${BATCH_DIFF_EXAMPLE}.`)
  }
  const unique = new Set<string>()
  for (const file of paths) {
    if (typeof file !== 'string' || !file.trim() || file.includes('\0')) {
      throw new Error('q.diff requires nonempty workspace-relative paths')
    }
    const raw = forwardSlashes(file.trim())
    const normalized = resolveInside(root, raw)
    if (raw.split('/').includes('..') || normalized === '.' || normalized.endsWith('/')) {
      throw new Error('Each entry in q.diff paths must name a file inside the active workspace')
    }
    unique.add(normalized)
  }
  return [...unique]
}

function boundedPatch(text: string): { text: string; bytes: number; truncated: boolean } {
  const bytes = Buffer.byteLength(text, 'utf8')
  if (bytes <= MAX_PATCH_BYTES) return { text, bytes, truncated: false }
  let used = 0
  let end = 0
  for (const character of text) {
    const width = Buffer.byteLength(character, 'utf8')
    if (used + width > MAX_PATCH_BYTES) break
    used += width
    end += character.length
  }
  return { text: text.slice(0, end), bytes, truncated: true }
}

/**
 * The model only supplies the query target and optional filters. Git rows are
 * always replaced here from the DSH subprocess service before reaching Rust.
 */
export async function prepareQueryGitDiff(
  root: string,
  args: GitDiffRequest,
  exec?: ForgeExec,
  getHostService?: (name: string) => unknown,
): Promise<Record<string, unknown>> {
  const target = diffTarget(args.target)
  if (target === 'ledger') throw new Error('q.diff requires a Git target. ' + DIFF_HELP)
  if ('view' in args) throw new Error('q.diff view is only supported for ledger batches. ' + DIFF_HELP)
  // Reject unknown selectors before an unfiltered Git snapshot can be taken.
  for (const key of Object.keys(args)) {
    if (!GIT_DIFF_ARGS.has(key)) {
      throw new Error(`EPARAM: steps[${args.stepIndex}].args.${key} (q.diff) is unknown for this operation. ${DIFF_HELP}`)
    }
  }
  const paths = exactPaths(root, args.paths)
  if (paths && args.glob !== undefined) throw new Error('q.diff paths cannot be combined with glob')
  if (args.includePatch !== undefined && typeof args.includePatch !== 'boolean') {
    throw new Error('q.diff includePatch must be a boolean')
  }
  if (args.glob !== undefined && typeof args.glob !== 'string') {
    throw new Error('q.diff glob must be a comma-separated string')
  }
  if (typeof args.glob === 'string' && args.glob.length > 2_048) {
    throw new Error('q.diff glob exceeds 2048 characters')
  }
  if (args.maxFiles !== undefined && (!Number.isSafeInteger(args.maxFiles) || args.maxFiles < 1 || args.maxFiles > MAX_FILES)) {
    throw new Error(`q.diff maxFiles must be from 1 to ${MAX_FILES}`)
  }
  const includePatch = args.includePatch === true
  if (includePatch && !paths) {
    throw new Error(`q.diff includePatch requires paths. Use ${BATCH_DIFF_EXAMPLE}.`)
  }

  const subprocess = hostService<SubprocessLike>(exec, 'subprocess', getHostService)
  if (!subprocess?.spawn) throw new Error('q.diff Git views require the DSH subprocess service')
  const rawRun = createGitRun(subprocess, { signal: exec?.signal })
  const repository = await rawRun(['rev-parse', '--show-toplevel'], { cwd: root })
  let blockedFilters: string[] = []
  if (repository.exitCode === 0) {
    const filters = await rawRun(
      ['config', '--includes', '--null', '--name-only', '--get-regexp', '^filter\\..*\\.(clean|smudge|process|required)$'],
      { cwd: path.resolve(repository.stdout.trim()) },
    )
    if (filters.exitCode !== 0 && filters.exitCode !== 1) {
      throw new GitReadError(`cannot read Git filter configuration: ${filters.stderr.trim() || filters.exitCode}`)
    }
    blockedFilters = [...new Set(filters.stdout.split('\0').filter(Boolean))].flatMap(key => {
      if (/[=\r\n\uFFFD]/.test(key)) throw new GitReadError('unsafe Git filter configuration key')
      return ['-c', `${key}=${key.endsWith('.required') ? 'false' : ''}`]
    })
  }
  const run: GitRun = (args, options) => {
    const safeArgs = [
      '--no-pager',
      '-c', 'core.fsmonitor=false',
      '-c', 'core.untrackedCache=false',
      '-c', 'status.renames=true',
      '-c', 'diff.external=',
      '-c', 'core.pager=cat',
      ...blockedFilters,
      ...args,
    ]
    return rawRun(safeArgs, options)
  }
  const status = await readGitStatus(root, run)
  if (!status.isRepo) throw new Error('q.diff Git views require a workspace inside a Git repository')

  const pathFilter = paths && new Set(paths.map(file => status.prefix ? `${status.prefix}/${file}` : file))
  const candidates = target === 'worktree' ? status.changes : target === 'staged' ? status.staged : []
  const unique = new Map<string, GitEntry>()
  for (const entry of [...candidates, ...status.conflicts]) {
    if (!relativeToWorkspace(entry.path, status.prefix)) continue
    if (pathFilter && !pathFilter.has(entry.path)) continue
    unique.set(entry.path, entry)
  }
  let headCounts: Map<string, { added: number; removed: number } | null> | undefined
  if (target === 'head') {
    // Read paths, rename pairs and counts from one Git comparison. A staged
    // rename may have further edits, so porcelain alone cannot supply the pair.
    const counts = await run(['diff', '--numstat', '-z', '--find-renames', '--no-ext-diff', '--no-textconv', 'HEAD'], { cwd: status.toplevel })
    if (counts.exitCode !== 0) throw new Error(`q.diff could not read HEAD statistics: ${counts.stderr.trim() || counts.exitCode}`)
    const renames = new Map<string, string>()
    headCounts = parseNumstat(counts.stdout, renames)
    const statusByPath = new Map([...status.staged, ...status.changes, ...status.conflicts].map(entry => [entry.path, entry]))
    for (const repoPath of headCounts.keys()) {
      if (!relativeToWorkspace(repoPath, status.prefix) || (pathFilter && !pathFilter.has(repoPath))) continue
      const entry = statusByPath.get(repoPath)
      const origPath = renames.get(repoPath) ?? null
      unique.set(repoPath, {
        path: repoPath, origPath, status: entry?.status ?? 'M', x: entry?.x ?? '.', y: entry?.y ?? 'M',
        kind: entry?.kind === 'unmerged' ? 'unmerged' : origPath ? 'renamed' : 'ordinary',
        added: null, removed: null, binary: headCounts.get(repoPath) === null,
      })
    }
  }

  // One status snapshot for all paths. Preserve request order for exact lists
  // so an output cap keeps the first requested changes and retry is predictable.
  const ordered = pathFilter ? [...pathFilter].filter(file => unique.has(file))
    : [...unique.keys()].sort((left, right) => left.localeCompare(right))
  const cap = includePatch && typeof args.maxFiles === 'number' ? args.maxFiles : MAX_SNAPSHOT_FILES
  const items: Record<string, unknown>[] = []
  for (const repoPath of ordered.slice(0, cap)) {
    const entry = unique.get(repoPath)!
    const workspacePath = relativeToWorkspace(repoPath, status.prefix)
    if (!workspacePath) continue
    const originalPath = entry.origPath ? relativeToWorkspace(entry.origPath, status.prefix) : undefined
    const counts = headCounts?.get(repoPath)
    const row: Record<string, unknown> = {
      path: workspacePath,
      target,
      status: target === 'head' ? `${entry.x}${entry.y}` : entry.status,
      kind: entry.kind,
      added: headCounts ? (counts && counts !== null ? counts.added : null) : entry.added,
      removed: headCounts ? (counts && counts !== null ? counts.removed : null) : entry.removed,
      binary: counts === null || entry.binary,
      ...(originalPath ? { origPath: originalPath } : {}),
    }
    if (includePatch) {
      const review = await readGitReview(status.toplevel, repoPath, run, {
        scope: target,
        ...(entry.origPath ? { original: entry.origPath } : {}),
        untracked: entry.kind === 'untracked',
      })
      const patch = boundedPatch(review.patch)
      row.patch = patch.text
      row.patchBytes = patch.bytes
      row.patchTruncated = patch.truncated
    }
    items.push(row)
  }

  const truncated = unique.size > cap
  const notes: string[] = []
  if (truncated) notes.push(`q.diff returned ${cap} files. Narrow the selection or raise maxFiles within the host cap.`)
  if (items.some(item => item.patchTruncated === true)) notes.push(`q.diff patch text is capped at ${MAX_PATCH_BYTES} bytes per file`)
  return {
    target,
    items,
    complete: !truncated && !items.some(item => item.patchTruncated === true),
    notes,
  }
}

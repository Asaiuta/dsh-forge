/** Native Git computes the patch; the browser only parses and windows rows. */
import path from 'node:path'
import { createHash } from 'node:crypto'
import { GitReadError, resolveInside, type GitRun } from './git-reader.ts'

export type GitScope = 'staged' | 'worktree' | 'head' | 'conflict'
export interface GitReview {
  path: string
  scope: GitScope
  context: 'changes' | 'all'
  patch: string
  identity: string
  complete: true
}

export async function readGitReview(workspace: string, file: string, run: GitRun,
  options: { scope?: string; context?: string; original?: string; untracked?: boolean } = {}): Promise<GitReview> {
  if (!path.isAbsolute(workspace)) throw new GitReadError('workspace 必须是绝对路径')
  const scope = options.scope ?? 'worktree', context = options.context ?? 'changes'
  if (!['staged', 'worktree', 'head', 'conflict'].includes(scope)) throw new GitReadError('scope 必须为 staged、worktree、head 或 conflict')
  if (!['changes', 'all'].includes(context)) throw new GitReadError('context 必须为 changes 或 all')
  const found = await run(['rev-parse', '--show-toplevel'], { cwd: workspace })
  if (found.exitCode !== 0) throw new GitReadError(`读取仓库失败：${found.stderr.trim()}`)
  const root = path.resolve(found.stdout.trim()), inside = resolveInside(root, file)
  const original = options.original ? resolveInside(root, options.original) : undefined
  const flags = ['--no-ext-diff', '--no-textconv', '--no-color', '--no-relative', `--unified=${context === 'all' ? 2147483647 : 3}`]
  // --no-index compares an untracked file without touching the real index.
  // /dev/null is Git's portable empty-file sentinel, including Git for Windows.
  const args = options.untracked && (scope === 'worktree' || scope === 'head')
    ? ['diff', '--no-index', ...flags, '--', '/dev/null', inside]
    : ['diff', ...flags, '--find-renames', ...(scope === 'staged' ? ['--cached'] : scope === 'head' || scope === 'conflict' ? ['HEAD'] : []), '--', inside, ...(original ? [original] : [])]
  const result = await run(['--literal-pathspecs', ...args], { cwd: root })
  if (result.exitCode !== 0 && !(options.untracked && (scope === 'worktree' || scope === 'head') && result.exitCode === 1)) {
    throw new GitReadError(`读取差异失败：${result.stderr.trim() || result.exitCode}`)
  }
  return { path: inside, scope: scope as GitScope, context: context as 'changes' | 'all', patch: result.stdout,
    identity: createHash('sha256').update(result.stdout).digest('hex'), complete: true }
}

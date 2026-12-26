/** Wire shapes consumed by both the HTTP routes and the browser. */
export type GitScope = 'staged' | 'worktree' | 'head' | 'conflict'
export interface GitReview {
  path: string
  scope: GitScope
  context: 'changes' | 'all'
  patch: string
  identity: string
  complete: true
}

export interface DependencyScope {
  selected: number
  added: number
  unresolved: number
  limited: boolean
}

/**
 * The archived verdict for a batch.
 *
 * `recorded` and `effective` are two separate facts and stay separate: a record
 * whose inputs have moved since is `applicable: false` and `effective: 'stale'`
 * while `recorded` keeps what was actually decided. Collapsing them into one
 * word would let an old pass read as a current pass.
 */
export interface LedgerCheckRow {
  kind: string
  files: string[]
  checks: number
  dependencyScope?: DependencyScope
  id: string
  recorded: string
  effective: string
  applicable: boolean
  drifted: string[]
  finishedAt: string
}

export interface LedgerSymbolChange {
  node: string
  path: string
  change: 'added' | 'modified' | 'removed'
  qualifiedName: string
  kind: string
  ambiguousIdentity?: boolean
  before?: [number, number]
  after?: [number, number]
}

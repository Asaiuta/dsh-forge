/** Correlation only; file atomicity and recovery remain owned by the ledger. */
import { AsyncLocalStorage } from 'node:async_hooks'
export interface OperationIdentity { id: string; digest: string }
export const operationContext = new AsyncLocalStorage<OperationIdentity & { workspace: string }>()
export function operationFor(workspace: string): OperationIdentity | undefined {
  const current = operationContext.getStore()
  return current?.workspace === workspace ? { id: current.id, digest: current.digest } : undefined
}

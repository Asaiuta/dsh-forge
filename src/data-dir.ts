/** Shared private storage location; importing it does not load the native indexer. */
import { homedir } from 'node:os'
import path from 'node:path'

export function dataDir(): string {
  const override = process.env.DSH_FORGE_DATA_DIR
  if (override && override.trim() !== '') return path.resolve(override)
  return path.join(homedir(), '.dsh', 'forge')
}

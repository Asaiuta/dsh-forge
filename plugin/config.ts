/**
 * Minimal ng config (spec §3). The host validates the plugin's exported
 * Config with `.validate` — it must be a schemastery schema, not a plain
 * object (the plain-object shape was why the first install failed to load).
 *
 * @module dsh-forge-ng/config
 */
import z from '@deepseek-ai/schemastery'
import path from 'node:path'

export interface NgConfig {
  /** Sidecar binary override; default resolves to rust_indexer/target/release. */
  sidecarPath?: string
  /** Explicit Bash executable; otherwise the host installation is detected. */
  bashPath?: string
  /** Override the default <Forge data directory>/fbr installation for confined Windows Bash. */
  fbrRoot?: string
  /** Exact trusted workspace for running its lint configuration through DSH. */
  diagnosticsRoot?: string
  /** Hide built-in read/glob/grep/edit/write where forge_* owns the capability. Default true. */
  hideBuiltinTools: boolean
  /** Prefer Forge's source/hex reader over overlapping platform entry points. */
  preferForgeTools: boolean
  /** Compact repeated Native reads only with current-request evidence. */
  deduplicateReads: boolean
  /** Register the /forge-ng-status command. Default true. */
  statusCommand: boolean
}

export const Config: ReturnType<typeof z.object> = z.object({
  sidecarPath: z.string(),
  bashPath: z.string(),
  fbrRoot: z.string(),
  diagnosticsRoot: z.string(),
  hideBuiltinTools: z.boolean().default(true),
  preferForgeTools: z.boolean().default(true),
  deduplicateReads: z.boolean().default(true),
  statusCommand: z.boolean().default(true),
})

export function resolveConfig(raw: unknown): NgConfig {
  if (raw === undefined || raw === null) raw = {}
  if (typeof raw !== 'object' || Array.isArray(raw)) throw new TypeError('dsh-forge-ng: config must be a mapping')
  const source = raw as Record<string, unknown>
  const flag = (key: string): boolean => {
    const value = source[key]
    if (value !== undefined && typeof value !== 'boolean') throw new TypeError(`dsh-forge-ng: config.${key} must be boolean`)
    return value === undefined ? true : value
  }
  const sidecarPath = source.sidecarPath
  if (sidecarPath !== undefined && sidecarPath !== '' && typeof sidecarPath !== 'string') {
    throw new TypeError('dsh-forge-ng: config.sidecarPath must be a string')
  }
  const bashPath = source.bashPath
  if (bashPath !== undefined && typeof bashPath !== 'string') {
    throw new TypeError('dsh-forge-ng: config.bashPath must be a string')
  }
  const fbrRoot = source.fbrRoot
  if (fbrRoot !== undefined && fbrRoot !== '' && (typeof fbrRoot !== 'string' || !path.isAbsolute(fbrRoot))) {
    throw new TypeError('dsh-forge-ng: config.fbrRoot must be an absolute installation path')
  }
  const diagnosticsRoot = source.diagnosticsRoot
  if (diagnosticsRoot != null && diagnosticsRoot !== '' && (typeof diagnosticsRoot !== 'string' || !path.isAbsolute(diagnosticsRoot))) {
    throw new TypeError('dsh-forge-ng: config.diagnosticsRoot must be an absolute workspace path')
  }
  return {
    ...(typeof fbrRoot === 'string' && fbrRoot ? { fbrRoot } : {}),
    ...(typeof diagnosticsRoot === 'string' && diagnosticsRoot ? { diagnosticsRoot: path.resolve(diagnosticsRoot) } : {}),
    ...(sidecarPath !== undefined && sidecarPath !== '' ? { sidecarPath } : {}),
    ...(typeof bashPath === 'string' && bashPath.trim() ? { bashPath: bashPath.trim() } : {}),
    hideBuiltinTools: flag('hideBuiltinTools'),
    preferForgeTools: flag('preferForgeTools'),
    deduplicateReads: flag('deduplicateReads'),
    statusCommand: flag('statusCommand'),
  }
}

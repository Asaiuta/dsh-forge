/**
 * Minimal ng config (spec §3). The host validates the plugin's exported
 * Config with `.validate` — it must be a schemastery schema, not a plain
 * object (the plain-object shape was why the first install failed to load).
 *
 * @module dsh-forge-ng/config
 */
import z from '@deepseek-ai/schemastery'

export interface NgConfig {
  /** Sidecar binary override; default resolves to rust_indexer/target/release. */
  sidecarPath?: string
  /** Hide built-in read/glob/grep/edit/write where forge_* owns the capability. Default true. */
  hideBuiltinTools: boolean
  /** Prefer Forge's source/hex reader over overlapping platform entry points. */
  preferForgeTools: boolean
  /** Compact repeated Native reads only with current-request evidence. */
  deduplicateReads: boolean
  /** Register the governance stub + conditional pack. Default true. */
  governPack: boolean
  /** Register the /forge-ng-status command. Default true. */
  statusCommand: boolean
}

export const Config: ReturnType<typeof z.object> = z.object({
  sidecarPath: z.string(),
  hideBuiltinTools: z.boolean().default(true),
  preferForgeTools: z.boolean().default(true),
  deduplicateReads: z.boolean().default(true),
  governPack: z.boolean().default(true),
  statusCommand: z.boolean().default(true),
})

export function resolveConfig(raw: unknown): NgConfig {
  if (raw === undefined || raw === null) return { hideBuiltinTools: true, preferForgeTools: true, deduplicateReads: true, governPack: true, statusCommand: true }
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
  return {
    ...(sidecarPath !== undefined && sidecarPath !== '' ? { sidecarPath } : {}),
    hideBuiltinTools: flag('hideBuiltinTools'),
    preferForgeTools: flag('preferForgeTools'),
    deduplicateReads: flag('deduplicateReads'),
    governPack: flag('governPack'),
    statusCommand: flag('statusCommand'),
  }
}

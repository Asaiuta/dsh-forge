/**
 * Minimal ng config (spec §3). The old plugin's config surface shrinks to
 * what the thin shell needs; everything else lives in the sidecar.
 *
 * @module dsh-forge-ng/config
 */

export interface NgConfig {
  /** Sidecar binary override; default resolves to rust_indexer/target/release. */
  sidecarPath?: string
  /** Hide built-in read/glob/grep/edit/write where forge_* owns the capability. Default true. */
  hideBuiltinTools: boolean
  /** Register the governance stub. Default true. */
  governPack: boolean
  /** Register the /forge-ng-status command. Default true. */
  statusCommand: boolean
}

export const Config = {
  sidecarPath: 'string',
  hideBuiltinTools: 'boolean',
  governPack: 'boolean',
  statusCommand: 'boolean',
} as const

export function resolveConfig(raw: Record<string, unknown> | undefined): NgConfig {
  return {
    ...(raw?.sidecarPath !== undefined && raw.sidecarPath !== '' ? { sidecarPath: String(raw.sidecarPath) } : {}),
    governPack: raw?.governPack === undefined ? true : raw.governPack !== false,
    hideBuiltinTools: raw?.hideBuiltinTools === undefined ? true : raw.hideBuiltinTools !== false,
    statusCommand: raw?.statusCommand === undefined ? true : raw.statusCommand !== false,
  }
}

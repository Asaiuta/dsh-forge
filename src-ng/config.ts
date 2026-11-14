/**
 * Minimal ng config (spec §3). The old plugin's config surface shrinks to
 * what the thin shell needs; everything else lives in the sidecar.
 *
 * @module dsh-forge-ng/config
 */

export interface NgConfig {
  /** Sidecar binary override; default resolves to rust_indexer/target/release. */
  sidecarPath?: string
  /** Register the governance stub. Default true. */
  governPack: boolean
  /** Register the /forge-ng-status command. Default true. */
  statusCommand: boolean
}

export const Config = {
  sidecarPath: 'string',
  governPack: 'boolean',
  statusCommand: 'boolean',
} as const

export function resolveConfig(raw: Record<string, unknown> | undefined): NgConfig {
  return {
    ...(raw?.sidecarPath !== undefined && raw.sidecarPath !== '' ? { sidecarPath: String(raw.sidecarPath) } : {}),
    governPack: raw?.governPack === undefined ? true : raw.governPack !== false,
    statusCommand: raw?.statusCommand === undefined ? true : raw.statusCommand !== false,
  }
}

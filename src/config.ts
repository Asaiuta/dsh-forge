/** The small configuration surface for dsh-forge. */
import z from '@deepseek-ai/schemastery'

export type ForgeSurface = 'retrieval' | 'full'

export interface ForgeConfig {
  surface: ForgeSurface
  /**
   * Hide the built-in tool each forge replacement answers for.
   *
   * Covers read, glob, grep, edit and write. On by default: a replacement that is
   * mounted but leaves the original schema visible pays for two tools and invites
   * the model to pick the slower one. Every mask is reversible and re-checked per
   * scope, and a mask is refused whenever its replacement is not actually visible
   * there — so the default cannot hide a tool it cannot stand in for.
   */
  hideBuiltinTools: boolean
}

export const Config: ReturnType<typeof z.object> = z.object({
  surface: z.union(['retrieval', 'full']).default('retrieval'),
  hideBuiltinTools: z.boolean().default(true),
})

export function resolveConfig(raw?: unknown): ForgeConfig {
  if (raw === undefined || raw === null) return { surface: 'retrieval', hideBuiltinTools: true }
  if (typeof raw !== 'object' || Array.isArray(raw)) throw new TypeError('dsh-forge: config must be a mapping')
  const value = (raw as { surface?: unknown }).surface
  const source = raw as { hideBuiltinTools?: unknown; hideBuiltinWrites?: unknown }
  // The old key named only half of what the mask does. Refused rather than
  // aliased, so a deployment that still sets it learns the new name instead of
  // silently losing the setting it thought it had.
  if (source.hideBuiltinWrites !== undefined) {
    throw new TypeError('dsh-forge: config.hideBuiltinWrites is now config.hideBuiltinTools (it covers read, glob and grep too)')
  }
  const hideBuiltinTools = source.hideBuiltinTools ?? true
  if (typeof hideBuiltinTools !== 'boolean') throw new TypeError('dsh-forge: config.hideBuiltinTools must be boolean')
  if (value === undefined || value === null || value === '') return { surface: 'retrieval', hideBuiltinTools }
  if (value !== 'retrieval' && value !== 'full') {
    throw new TypeError(`dsh-forge: config.surface must be "retrieval" or "full" — got: ${JSON.stringify(value)}`)
  }
  return { surface: value, hideBuiltinTools }
}

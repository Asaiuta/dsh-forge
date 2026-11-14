/**
 * Grep-domain constants and the shared GrepItem shape, extracted from core.ts
 * so the ledger/overlay chain (http bundle) does not pull the fff finder.
 * core.ts re-exports them for its remaining consumers.
 *
 * @module dsh-forge/grep-shared
 */

export const GREP_MAX_MATCHES_PER_FILE = 2_000
export const LINE_MAX_CHARS = 500

export interface GrepItem {
  file: string
  line: number
  /**
   * 0-based **byte** offset of the match within the line, as the engine reports
   * it — not a 1-based character column. A caller that needs to point at the
   * text must index by bytes (`Buffer.byteLength(line.slice(0, at), 'utf8')`),
   * which is what `overlay.ts` does to stay in the same unit.
   */
  col: number
  text: string
  git: string
  frecency: number
  context?: Array<{ line: number; text: string; before: boolean }>
}

/** Truncate-to-int clamp with fallback; unspecified or NaN yields the fallback. */
export function clampInt(value: unknown, fallback: number, min: number, max: number): number {
  const n = typeof value === 'number' && Number.isFinite(value) ? Math.trunc(value) : Number.NaN
  return Number.isNaN(n) ? fallback : Math.min(max, Math.max(min, n))
}

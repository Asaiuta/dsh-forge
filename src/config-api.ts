/** Pure config read/write helpers used by the settings route. */
import type { ForgeSurface } from './config.ts'

export const FORGE_ROW_ID = 'dsh-forge'
export const HARNESSMM_ROW_ID = 'dsh-forge-harnessmm'
export const CONFIG_PATH = '/forge-config'
const SURFACES = ['retrieval', 'full'] as const

export interface ForgeSettingsState { surface: ForgeSurface; hideBuiltinTools: boolean }

export class ConfigEditError extends Error {
  constructor(message: string) { super(message); this.name = 'ConfigEditError' }
}

function record(value: unknown): Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value) ? value as Record<string, unknown> : {}
}

export function readSettings(raw: unknown): ForgeSettingsState {
  const surface = record(raw).surface
  // Absent means the schema default, which is on.
  const hideBuiltinTools = record(raw).hideBuiltinTools
  return {
    surface: (SURFACES as readonly unknown[]).includes(surface) ? surface as ForgeSurface : 'retrieval',
    hideBuiltinTools: typeof hideBuiltinTools === 'boolean' ? hideBuiltinTools : true,
  }
}

export function nextConfig(current: unknown, body: unknown): Record<string, unknown> {
  const input = record(body)
  const surface = input.surface
  if (!(SURFACES as readonly unknown[]).includes(surface)) {
    throw new ConfigEditError('surface 必须是 retrieval 或 full')
  }
  if (input.hideBuiltinTools !== undefined && typeof input.hideBuiltinTools !== 'boolean') throw new ConfigEditError('hideBuiltinTools 必须是布尔值')
  return { ...record(current), surface, hideBuiltinTools: input.hideBuiltinTools ?? readSettings(current).hideBuiltinTools }
}

/** Each immediately saved control edits one field in the scheduler's row. */
export function nextHarnessConfig(current: unknown, body: unknown): Record<string, unknown> {
  const input = record(body)
  const keys = Object.keys(input)
  if (keys.length !== 1 || !['harnessmmEnabled', 'harnessmmSelector'].includes(keys[0]!)) {
    throw new ConfigEditError('HarnessMM 设置必须单独保存')
  }
  if (keys[0] === 'harnessmmEnabled') {
    if (typeof input.harnessmmEnabled !== 'boolean') throw new ConfigEditError('harnessmmEnabled 必须是布尔值')
    return { ...record(current), enabled: input.harnessmmEnabled }
  }
  if (input.harnessmmSelector !== 'abstain' && input.harnessmmSelector !== 'model') {
    throw new ConfigEditError('harnessmmSelector 必须是 abstain 或 model')
  }
  return { ...record(current), selector: input.harnessmmSelector }
}

export function readHarnessSettings(raw: unknown, available: boolean, active: boolean) {
  return { harnessmmEnabled: record(raw).enabled === true,
    harnessmmSelector: record(raw).selector === 'model' ? 'model' as const : 'abstain' as const,
    harnessmmAvailable: available, harnessmmActive: active }
}

/** Pure config read/write helpers used by the settings route (ng keys). */
export const FORGE_ROW_ID = 'dsh-forge-ng'
export const HARNESSMM_ROW_ID = 'dsh-forge-ng-harnessmm'
export const CONFIG_PATH = '/forge-config'

export interface ForgeSettingsState { hideBuiltinTools: boolean; statusCommand: boolean }

export class ConfigEditError extends Error {
  constructor(message: string) { super(message); this.name = 'ConfigEditError' }
}

function record(value: unknown): Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value) ? value as Record<string, unknown> : {}
}

const BOOLEAN_KEYS = ['hideBuiltinTools', 'statusCommand'] as const

export function readSettings(raw: unknown): ForgeSettingsState {
  // Absent means the schema default, which is on.
  const r = record(raw)
  return {
    hideBuiltinTools: typeof r.hideBuiltinTools === 'boolean' ? r.hideBuiltinTools : true,
    statusCommand: typeof r.statusCommand === 'boolean' ? r.statusCommand : true,
  }
}

export function nextConfig(current: unknown, body: unknown): Record<string, unknown> {
  if (typeof body !== 'object' || body === null || Array.isArray(body)) throw new ConfigEditError('配置必须是对象')
  const input = record(body)
  const current_ = readSettings(current)
  const next: Record<string, unknown> = { ...record(current) }
  delete next.governPack
  delete next.toolProfile

  for (const key of BOOLEAN_KEYS) {
    if (input[key] === undefined) continue
    if (typeof input[key] !== 'boolean') throw new ConfigEditError(`${key} 必须是布尔值`)
    next[key] = input[key]
  }
  if (input.sidecarPath !== undefined) {
    if (typeof input.sidecarPath !== 'string') throw new ConfigEditError('sidecarPath 必须是字符串')
    next.sidecarPath = input.sidecarPath
  }
  // Fields the caller did not touch keep their current value.
  for (const key of BOOLEAN_KEYS) if (next[key] === undefined) next[key] = current_[key]
  return next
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

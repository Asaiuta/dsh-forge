import { validateJsonSchemaValue, type JsonSchemaNode } from '@deepseek-ai/dsh-tools'

/**
 * 参数卫生：为 strict 化的上游（Responses/Codex 后端）兜底。
 *
 * 这类上游把 function schema 的每个 property 都当必填，模型于是把整张参数表
 * 补齐——`choice: ""`、`steps: []`、`edit: "none"`、`indent: "auto"` 一起塞进来。
 * 补出来的值不携带意图，只是形状；若按「显式传入」对待，每一次正常调用都会被
 * 误判成误用（实测：一次会话 17 次 ff_edit 全部拒绝，无一落盘）。
 *
 * `defineForgeTool` 在 SDK 校验前处理这些通用规则。各工具可以声明
 * `hygiene`，并在校验通过后将公开参数映射为 sidecar 请求。
 *
 * 收窄原则：只归一空值与缺省形态，非默认值照旧触发原有的严格拒绝。
 */

/** 一个工具的参数卫生声明；省略即只吃通用规则。 */
export interface ArgHygiene {
  /** 空串有语义、不能删的字段（`replaceWith: ""` 是删除匹配块）。 */
  keepEmpty?: readonly string[]
  /** Some modes treat whitespace as literal data rather than an omitted field. */
  keepEmptyWhen?: (input: Record<string, unknown>) => readonly string[]
  /** 0 表示「没有选择」的数值字段（1-based 的批号之类）。 */
  zeroMeansAbsent?: readonly string[]
  /** 决定互斥分组的字段名。 */
  modeField?: string
  /** 从参数本身推导模式（target 前缀这类没有独立字段的情形）。 */
  modeFrom?: (args: Record<string, unknown>) => string
  /** 模式不匹配且值等于 defaults 中的占位时删除字段。 */
  defaultOnlyIn?: Record<string, readonly string[]>
  /** 缺省形态表，供 defaultOnlyIn 判断。 */
  defaults?: Record<string, unknown>
}

function isBlankString(value: string): boolean {
  return value.trim() === ''
}

/** 空值形态：空串（含纯空白）或空数组。 */
function isEmptyArg(value: unknown): boolean {
  if (typeof value === 'string') return isBlankString(value)
  return Array.isArray(value) && value.length === 0
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function schemaAllowsNull(schema: JsonSchemaNode): boolean {
  if (schema.type === 'null' || schema.const === null || schema.enum?.includes(null)) return true
  if (schema.oneOf?.some(schemaAllowsNull)) return true
  // An annotation-only schema accepts every JSON value, including null.
  return schema.type === undefined && schema.oneOf === undefined
}

/**
 * Responses-style strict schemas require every property in `required` and use
 * null for optional values. Restore those null placeholders before
 * `defineTool` validates against the canonical (optional) DSH schema.
 */
function cleanOptionalNulls(input: unknown, schema: JsonSchemaNode): unknown {
  if (Array.isArray(input)) {
    if (!schema.items) return input
    let next: unknown[] | undefined
    for (let index = 0; index < input.length; index++) {
      const item = cleanOptionalNulls(input[index], schema.items)
      if (item === input[index]) continue
      next ??= input.slice()
      next[index] = item
    }
    return next ?? input
  }

  if (!isRecord(input)) return input

  if (schema.oneOf) {
    const matching: unknown[] = []
    for (const branch of schema.oneOf) {
      const candidate = cleanOptionalNulls(input, branch)
      if (validateJsonSchemaValue(branch, candidate).length === 0) matching.push(candidate)
      if (matching.length > 1) return input
    }
    return matching[0] ?? input
  }

  if (schema.type !== 'object' || !schema.properties) return input

  const required = new Set(schema.required ?? [])
  let next: Record<string, unknown> | undefined
  for (const [key, propertySchema] of Object.entries(schema.properties)) {
    if (!(key in input)) continue
    const value = input[key]
    if (value === null && !required.has(key) && !schemaAllowsNull(propertySchema)) {
      next ??= { ...input }
      delete next[key]
      continue
    }
    const normalized = cleanOptionalNulls(value, propertySchema)
    if (normalized !== value) {
      next ??= { ...input }
      next[key] = normalized
    }
  }
  return next ?? input
}

function drop(args: Record<string, unknown>, key: string): void {
  delete args[key]
}

/**
 * 通用归一。模式未确定（比如 view 传了非法值）时只做空值清理，不动互斥字段：
 * 让工具自己报那条更准确的错误。
 */
function cleanArgs(input: Record<string, unknown>, schema: JsonSchemaNode, hygiene?: ArgHygiene): Record<string, unknown> {
  const args = { ...input }
  const keep = new Set([...(hygiene?.keepEmpty ?? []), ...(hygiene?.keepEmptyWhen?.(input) ?? [])])
  const zero = new Set(hygiene?.zeroMeansAbsent ?? [])
  const defaults = hygiene?.defaults ?? {}
  const isDefault = (key: string) => key in defaults && Object.is(args[key], defaults[key])

  for (const key of Object.keys(args)) {
    if (!Object.hasOwn(schema.properties ?? {}, key) || keep.has(key)) continue
    if (zero.has(key) && args[key] === 0) {
      // 选择器补成 0 与「没选」同义；宁可报「请指定一个选择」，也不拿 0 去执行。
      drop(args, key)
      continue
    }
    if (isEmptyArg(args[key])) drop(args, key)
  }

  const mode = hygiene?.modeFrom
    ? hygiene.modeFrom(args)
    : hygiene?.modeField
      ? String(args[hygiene.modeField] ?? '')
      : ''

  if (mode !== '') {
    for (const [key, modes] of Object.entries(hygiene?.defaultOnlyIn ?? {})) {
      if (key in args && !modes.includes(mode) && isDefault(key)) drop(args, key)
    }
  }

  return args
}

/** Normalize strict-upstream placeholders before the SDK validates arguments. */
export function normalizeToolArgs(input: unknown, schema: JsonSchemaNode, hygiene?: ArgHygiene): unknown {
  const withoutOptionalNulls = cleanOptionalNulls(input, schema)
  return isRecord(withoutOptionalNulls) ? cleanArgs(withoutOptionalNulls, schema, hygiene) : withoutOptionalNulls
}

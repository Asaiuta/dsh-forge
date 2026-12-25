import { validateJsonSchemaValue, type JsonSchemaNode } from '@deepseek-ai/dsh-tools'

type Args = Record<string, unknown>

export interface ArgHygiene {
  /**
   * Unconditionally normalize tool-specific placeholders after null stripping
   * and top-level empty/zero cleanup, before SDK schema validation.
   */
  normalize?: (input: Args) => Args
  keepEmpty?: readonly string[]
  keepEmptyWhen?: (input: Args) => readonly string[]
  zeroMeansAbsent?: readonly string[]
}

function isBlankString(value: string): boolean {
  return value.trim() === ''
}

/** Empty placeholder forms: blank string or empty array. */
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
  // Only an unconstrained annotation-only schema accepts every JSON value, including null.
  return schema.type === undefined && schema.oneOf === undefined && schema.enum === undefined && schema.const === undefined
}

/**
 * Responses-style strict schemas require every property in `required` and use
 * null for optional values. Strip null placeholders on optional fields before
 * `defineTool` validates against the canonical DSH schema.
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

function cleanArgs(input: Record<string, unknown>, schema: JsonSchemaNode, hygiene?: ArgHygiene): Record<string, unknown> {
  let next: Record<string, unknown> | undefined
  const required = new Set(schema.required ?? [])
  const keep = new Set([...(hygiene?.keepEmpty ?? []), ...(hygiene?.keepEmptyWhen?.(input) ?? [])])
  const zero = new Set(hygiene?.zeroMeansAbsent ?? [])
  for (const key of Object.keys(input)) {
    if (!Object.hasOwn(schema.properties ?? {}, key) || required.has(key) || keep.has(key)) continue
    if (zero.has(key) && input[key] === 0) {
      next ??= { ...input }
      delete next[key]
      continue
    }
    if (isEmptyArg(input[key])) {
      next ??= { ...input }
      delete next[key]
    }
  }
  return next ?? input
}

/**
 * Normalize upstream placeholders (nulls, empty strings/arrays, zeroed positive
 * selectors, and discriminator-irrelevant fillers) unconditionally so sparse,
 * strict-null, forced-zero, adversarial, and hybrid payloads behave identically.
 */
export function normalizeToolArgs(input: unknown, schema: JsonSchemaNode, hygiene?: ArgHygiene): unknown {
  const withoutOptionalNulls = cleanOptionalNulls(input, schema)
  if (!isRecord(withoutOptionalNulls)) return withoutOptionalNulls
  const cleaned = cleanArgs(withoutOptionalNulls, schema, hygiene)
  return hygiene?.normalize ? hygiene.normalize(cleaned) : cleaned
}

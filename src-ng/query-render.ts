/** Keep SDK values, revision checks and DSL field paths untouched. Only the
 * model-facing JSON shares repeated metadata across consecutive rows. */
type Row = Record<string, unknown>
const SHARED = ['path', 'revision', 'evidence'] as const

export function renderQueryRows(value: Row, original: string): string {
  if (!original.startsWith('{') || !Array.isArray(value.items) || value.items.length < 2) return original
  const { items, ...page } = value
  if ('common' in page || 'groups' in page) return original
  const groups: Array<{ common: Row, items: Row[] }> = []
  for (const row of items as Row[]) {
    if (!row || typeof row.path !== 'string') return original
    let group = groups.at(-1)
    const shared = group?.common
    if (!group || SHARED.some(key => shared?.[key] !== row[key])) {
      const common: Row = {}
      for (const key of SHARED) {
        if (row[key] !== undefined && typeof row[key] !== 'string') return original
        if (typeof row[key] === 'string') common[key] = row[key]
      }
      group = { common, items: [] }
      groups.push(group)
    }
    const { path, revision, evidence, ...fields } = row
    // A path-only projection is already compact and clearer as flat rows.
    if (!Object.keys(fields).length) return original
    group.items.push(fields)
  }
  if (groups.length === items.length) return original
  const compact = JSON.stringify(groups.length === 1 ? { ...page, ...groups[0] } : { ...page, groups })
  return Buffer.byteLength(compact) + 48 < Buffer.byteLength(original) ? compact : original
}

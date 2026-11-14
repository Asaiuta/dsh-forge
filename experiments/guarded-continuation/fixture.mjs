// Full SHA-256 of the predeclared fixed source bytes; ff_edit.hash is a display prefix.
export const expectedSourceHash = 'a4d428515bf4f53eaa146881e036fbb7156f0437c7afb53f8ceff7f3d7bcbc49'
export function fixturePlan() {
  const watch = [{ path: 'sum.mjs', sha256: expectedSourceHash }]
  return { nodes: [
    { id: 'read', tool: 'ff_file', args: { action: 'read', files: [{ path: 'sum.mjs' }] }, accept: { field: ['read', 'complete'], equals: true } },
    { id: 'edit', tool: 'ff_edit', args: { path: 'sum.mjs', match: 'literal', find: 'return a-b', replaceWith: 'return a+b', reason: 'Fix the supplied sum fixture' }, accept: { field: ['status'], equals: 'applied' } },
    { id: 'build', tool: 'pilot_check', args: { kind: 'build' }, accept: { field: ['exitCode'], equals: 0 }, watch },
    { id: 'test', tool: 'pilot_check', args: { kind: 'test' }, accept: { field: ['exitCode'], equals: 0 }, watch },
  ] }
}

/** Independently written ordinary PTC baseline. No plan interpreter or result-dependent arguments. */
export async function directFixture(tools, expectedHash) {
  const receipts = []
  let at = 'read'
  const rejected = reason => ({ status: 'deferred', at, reason, receipts })
  try {
    const read = await tools.ff_file({ action: 'read', files: [{ path: 'sum.mjs' }] })
    receipts.push({ node: 'read', kind: 'action', value: read })
    if (read?.read?.complete !== true) return rejected('guard_rejected')
    at = 'edit'
    const edit = await tools.ff_edit({ path: 'sum.mjs', match: 'literal', find: 'return a-b', replaceWith: 'return a+b', reason: 'Fix the supplied sum fixture' })
    receipts.push({ node: 'edit', kind: 'action', value: edit })
    if (edit?.status !== 'applied') return rejected('guard_rejected')
    const unchanged = async () => {
      if (typeof expectedHash !== 'string' || !/^[a-f0-9]{64}$/.test(expectedHash)) return 'missing_snapshot'
      const value = await tools.ff_file({ action: 'read', files: [{ path: 'sum.mjs', startLine: 1, endLine: 1 }] })
      receipts.push({ node: at, kind: 'watch', path: 'sum.mjs', value })
      const page = value?.read
      return page?.complete === true && page.total === 1 && page.items?.length === 1 && page.items[0].snapshot === expectedHash ? undefined : 'source_changed_or_unreadable'
    }
    at = 'build'
    const buildGuard = await unchanged()
    if (buildGuard) return rejected(buildGuard)
    const build = await tools.pilot_check({ kind: 'build' })
    receipts.push({ node: 'build', kind: 'action', value: build })
    if (build?.exitCode !== 0) return rejected('guard_rejected')
    at = 'test'
    const testGuard = await unchanged()
    if (testGuard) return rejected(testGuard)
    const test = await tools.pilot_check({ kind: 'test' })
    receipts.push({ node: 'test', kind: 'action', value: test })
    if (test?.exitCode !== 0) return rejected('guard_rejected')
    return { status: 'completed', receipts }
  } catch (error) {
    return { ...rejected('tool_error'), error: String(error?.message ?? error) }
  }
}

export const directCall = () => ({ code: `return await (${directFixture.toString()})(tools,${JSON.stringify(expectedSourceHash)});`, description: 'Run the fixed Forge fixture with ordinary PTC' })

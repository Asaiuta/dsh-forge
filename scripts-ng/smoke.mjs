/** Small engine smoke test; every write and ledger entry stays in an isolated fixture. */
import assert from 'node:assert/strict'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { Sidecar } from '../src-ng/sidecar.ts'

const root = mkdtempSync(path.join(tmpdir(), 'forge-ng-smoke-'))
const previousData = process.env.DSH_FORGE_DATA_DIR
process.env.DSH_FORGE_DATA_DIR = path.join(root, 'ledger')
const sidecar = new Sidecar(Sidecar.defaultBinary())
try {
  assert.equal(await sidecar.ping(), true)
  const created = await sidecar.run({ method: 'fileops', action: 'create', path: 'probe.ts', root,
    content: 'export const smoke_probe = 1;\n', reason: 'smoke' })
  assert.equal(created.value.status, 'ok')
  const search = await sidecar.run({ method: 'search', what: 'content', mode: 'plain', pattern: 'smoke_probe', root, rel: 'probe.ts' })
  assert.equal(search.value.items.length, 1)
  const read = await sidecar.run({ method: 'read', path: path.join(root, 'probe.ts'), root })
  assert.equal(read.value.items[0].revision, created.value.revision)
  const removed = await sidecar.run({ method: 'fileops', action: 'remove', path: 'probe.ts', root,
    revision: created.value.revision, reason: 'smoke cleanup' })
  assert.equal(removed.value.removed, true)
  console.log('SMOKE PASS — ping, create, search, read revision, remove')
} finally {
  sidecar.dispose()
  if (previousData === undefined) delete process.env.DSH_FORGE_DATA_DIR
  else process.env.DSH_FORGE_DATA_DIR = previousData
  rmSync(root, { recursive: true, force: true })
}

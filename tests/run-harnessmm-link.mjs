import assert from 'node:assert/strict'
import test from 'node:test'
import fs from 'node:fs'
import path from 'node:path'
import { runHost } from './lib/harnessmm-host.mjs'
import { verifyAudit } from '../src/harnessmm.ts'

const modules = process.env.DSH_FORGE_HARNESSMM_MODULES
if (!modules || !fs.existsSync(path.join(modules, 'dsh-app-boot/lib/index.js'))) throw new Error('Set DSH_FORGE_HARNESSMM_MODULES to installed modules including dsh-app-boot; link tests never silently skip')
const records = []
test('missing peer declaration reproduces ERR_MODULE_NOT_FOUND in the real profile resolver', async () => {
  await assert.rejects(runHost({ modules, mode: 'native', enabled: true, mountEntry: true, linkedProfile: { omitPeer: true } }), /Cannot find package '@deepseek-ai\/dsh-llm'/)
})
for (const mode of ['native', 'ptc']) test(`${mode}: source link without a local SDK mounts and reuses the host request identity`, async () => {
  const result = await runHost({ modules, mode, enabled: true, staged: true, mountEntry: true, linkedProfile: {} })
  assert.equal(verifyAudit(result.auditRows).closed, true)
  assert.equal(verifyAudit(result.auditRows).certificates, 3)
  assert.equal(result.physical.length, 2)
  assert.match(result.source, /return a\+b/)
  records.push(result)
})
test('declared host peer takes precedence over an incompatible checkout-local SDK', async () => {
  const result = await runHost({ modules, mode: 'native', enabled: true, mountEntry: true, linkedProfile: { shadowSdk: true }, scenario: 'side-call' })
  assert.equal(verifyAudit(result.auditRows).certificates, 3)
  assert.equal(result.physical.length, 3, 'unmarked auxiliary request still forwards')
  records.push(result)
})
test.after(() => {
  if (!process.env.DSH_FORGE_HARNESSMM_REPORT) return
  const file = path.resolve(process.env.DSH_FORGE_HARNESSMM_REPORT)
  fs.mkdirSync(path.dirname(file), { recursive: true })
  fs.writeFileSync(file, JSON.stringify({ upstreamRequests: 0, costEvidence: false, records }, null, 2), { flag: 'wx' })
})

import assert from 'node:assert/strict'
import { CONFIG_PATH, ConfigEditError, FORGE_ROW_ID, nextConfig, readSettings } from '../src/config-api.ts'

let passed = 0
const ok = (label) => console.log(`  ok ${++passed} - ${label}`)
const rejects = (run, pattern) => assert.throws(run, (error) => error instanceof ConfigEditError && pattern.test(error.message))

// Forge settings expose only switches that remain user-configurable.
assert.deepEqual(readSettings(undefined), { hideBuiltinTools: true, statusCommand: true })
assert.deepEqual(readSettings({ governPack: false, toolProfile: 'full', hideBuiltinTools: false }), { hideBuiltinTools: false, statusCommand: true })
ok('retired discovery settings do not enter the settings state')

const foreign = { legacy: { endpoint: 'secret' }, governPack: false, toolProfile: 'full' }
assert.deepEqual(nextConfig(foreign, { hideBuiltinTools: false }), { legacy: foreign.legacy, hideBuiltinTools: false, statusCommand: true })
ok('save removes retired flags while preserving unrelated configuration')
assert.deepEqual(nextConfig({}, { hideBuiltinTools: false }), { hideBuiltinTools: false, statusCommand: true })
assert.deepEqual(nextConfig({ hideBuiltinTools: false }, { statusCommand: false }), { hideBuiltinTools: false, statusCommand: false })
rejects(() => nextConfig({}, { hideBuiltinTools: 'true' }), /hideBuiltinTools/)
rejects(() => nextConfig({}, { statusCommand: 1 }), /statusCommand/)
rejects(() => nextConfig({}, ['full']), /./)
ok('remaining settings validate and persist independently')

assert.equal(FORGE_ROW_ID, 'dsh-forge-ng')
assert.equal(CONFIG_PATH, '/forge-config')
ok('route path and row id are pinned')

for (const body of [{}, { unrelated: true }]) rejects(() => nextConfig(foreign, body), /Forge/)
const current = { deduplicateReads: false, preferForgeTools: true, statusCommand: false }
const before = structuredClone(current)
const updated = nextConfig(current, { sidecarPath: 'custom-engine', unrelated: true })
assert.deepEqual(updated, { ...before, sidecarPath: 'custom-engine', hideBuiltinTools: true })
assert.deepEqual(readSettings(updated), { hideBuiltinTools: true, statusCommand: false })
assert.deepEqual(current, before)
rejects(() => nextConfig(current, { sidecarPath: 1 }), /sidecarPath/)
ok('edits require a supported key and preserve advanced options without exposing them')

console.log(`\n${passed} checks passed`)

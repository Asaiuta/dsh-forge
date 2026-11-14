/** Real DSH profile resolution for a source-linked dsh-forge-ng with no local runtime SDK. */
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { pathToFileURL } from 'node:url'

export async function installLinkedResolution(ctx, modules, root, { omitPeer = false, shadowSdk = false } = {}) {
  const { PluginPackages, createRuntimeResolution } = await import(pathToFileURL(path.join(modules, 'dsh-app-boot/lib/index.js')))
  const manifest = JSON.parse(fs.readFileSync(new URL('../../package.json', import.meta.url)))
  if (omitPeer) delete manifest.peerDependencies['@deepseek-ai/dsh-llm']
  fs.writeFileSync(path.join(root, 'package.json'), JSON.stringify(manifest))
  const localScope = path.join(root, 'node_modules/@deepseek-ai')
  fs.mkdirSync(localScope, { recursive: true })
  // Schemastery is an ordinary dependency. Only host-owned peers use the profile router.
  fs.symlinkSync(path.join(modules, 'schemastery'), path.join(localScope, 'schemastery'), 'junction')
  const localSdk = path.join(localScope, 'dsh-llm')
  if (shadowSdk) {
    fs.mkdirSync(localSdk)
    fs.writeFileSync(path.join(localSdk, 'package.json'), JSON.stringify({ name: '@deepseek-ai/dsh-llm', version: '0.0.0', type: 'module', exports: './index.js' }))
    fs.writeFileSync(path.join(localSdk, 'index.js'), 'throw new Error("wrong local SDK was imported")')
  } else assert.equal(fs.existsSync(localSdk), false)

  const install = path.join(root, 'installation'), profileHome = path.join(root, 'home')
  const profileDir = path.join(profileHome, 'profiles/desktop')
  fs.mkdirSync(install)
  fs.symlinkSync(path.dirname(modules), path.join(install, 'node_modules'), 'junction')
  const installAnchor = path.join(install, 'package.json')
  fs.writeFileSync(installAnchor, JSON.stringify({ name: 'offline-host', dependencies: { '@deepseek-ai/dsh-llm': '*' } }))
  fs.mkdirSync(path.join(profileDir, 'node_modules'), { recursive: true })
  fs.symlinkSync(root, path.join(profileDir, 'node_modules/dsh-forge-ng'), 'junction')
  fs.writeFileSync(path.join(profileDir, 'package.json'), JSON.stringify({ name: 'offline-profile', dependencies: { 'dsh-forge-ng': `link:${root}` } }))
  const resolution = await createRuntimeResolution({ installAnchor, home: profileHome,
    profile: { dir: profileDir, skippedBundles: [], layers: [{ packageName: 'dsh-forge-ng', packageDir: root }] } })
  assert.equal(resolution.linkedRoots.some(row => row.name === 'dsh-forge-ng' && path.resolve(row.realPath) === path.resolve(root)), true)
  const fork = ctx.plugin(PluginPackages, { resolution })
  try { await fork } catch (error) { await fork.dispose(); throw error }
  return fork
}

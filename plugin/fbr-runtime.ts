/** Read-only consumer of a separately provisioned P5-A installation. */
import { lstatSync, readdirSync, realpathSync } from 'node:fs'
import path from 'node:path'
import sdk from '../scripts/fbr/sdk.lock.json' with { type: 'json' }
import { readLimited, readState, sha256, verifySlot } from './fbr-package.mjs'
import { samePath, within } from './fs-paths.ts'
import type { ForgeSandboxPolicy } from './execution.ts'

// Trust comes from the plugin release, never the installation, download or tool arguments.
export const packageId = 'fbr-runtime-0.1.0-p6a.1-win32-x64-40a0f919055d7435'
export const archiveSha256 = 'bdc8c3632ccabd4e966f8ce5c4c1bf8b04f8411d6c19888504d8626e251bb7c1'
const analysisPath = /(?:^|[\\/])\.tmp-analysis(?:[\\/]|$)/i

export function runtimeRoot(value: string): string {
  if (process.platform !== 'win32' || process.arch !== 'x64') throw new Error('FBR requires win32-x64')
  if (!/^[a-z]:[\\/]/i.test(value) || /[;\0]/.test(value) || analysisPath.test(value)) {
    throw new Error('FBR requires an absolute local installation outside .tmp-analysis')
  }
  const root = realpathSync.native(value)
  if (!samePath(root, value) || analysisPath.test(root) || !lstatSync(root).isDirectory()) {
    throw new Error('FBR requires a canonical installation directory')
  }
  return root
}

export function activeRelease(root: string) {
  if (!lstatSync(path.join(root, 'state.jsonl')).isFile() || !lstatSync(path.join(root, 'slots')).isDirectory()) {
    throw new Error('FBR requires a regular state file and slots directory')
  }
  const state = readState(root, 4 * 1024 * 1024)
  if (state.activeId !== packageId || state.artifacts.get(packageId) !== archiveSha256) {
    throw new Error('FBR active package is not pinned by this Forge release')
  }
  // Reconstruct the canonical tar from installed bytes, including the manifest and sums.
  const slot = verifySlot(root, packageId, archiveSha256)
  return {
    shell: path.join(root, `shell-${packageId}`),
    dll: slot.dllBytes,
    hashes: {
      ...sdk.sha256,
      'msys-2.0.dll': slot.manifest.payload.sha256,
      'fbr-job.exe': '1cd3dc3e0bbddc6659d973b6a60eaf2a95b87104be6528bdfa3aa05baabf906c',
    },
  }
}

function exactDirectory(dir: string, names: string[]) {
  if (!lstatSync(dir).isDirectory()) throw new Error(`FBR expected a directory: ${dir}`)
  const actual = readdirSync(dir)
  if (actual.length !== names.length || actual.some(name => !names.includes(name))) {
    throw new Error(`FBR unexpected directory contents: ${dir}`)
  }
}

export function verifyShell(shell: string, hashes: Record<string, string>): string {
  const usr = path.join(shell, 'usr')
  const bin = path.join(usr, 'bin')
  exactDirectory(shell, ['usr', 'tmp'])
  exactDirectory(path.join(shell, 'tmp'), [])
  exactDirectory(usr, ['bin'])
  exactDirectory(bin, Object.keys(hashes))
  for (const [name, hash] of Object.entries(hashes)) {
    const file = path.join(bin, name)
    const stat = lstatSync(file)
    if (!stat.isFile() || stat.nlink !== 1 || sha256(readLimited(file, 16 * 1024 * 1024)) !== hash) {
      throw new Error(`FBR shell integrity failure: ${name}`)
    }
  }
  return bin
}

export function resolveRuntime(configured: string, policy: ForgeSandboxPolicy, cwd: string) {
  const root = runtimeRoot(configured)
  for (const dir of [policy.workspaceRoot, cwd, ...(policy.additionalWritableRoots ?? [])]) {
    const canonical = realpathSync.native(dir)
    if (within(canonical, root) || within(root, canonical)) {
      throw new Error('FBR installation must be outside workspace and write roots')
    }
  }
  if (policy.mode === 'workspace-write' && !policy.sessionId?.trim()) {
    throw new Error('FBR workspace-write requires a session with provider-managed temporary grants')
  }
  const { shell, hashes } = activeRelease(root)
  const bin = path.join(shell, 'usr', 'bin')
  // Keep native tools on PATH, but never borrow an ambient MSYS usr/bin or shell startup script.
  const native = (process.env.PATH ?? '').split(';').filter(entry => entry && !analysisPath.test(entry)
    && !/[\\/]usr[\\/]bin[\\/]?"?$/i.test(entry))
  return {
    prefix: [path.join(bin, 'fbr-job.exe'), path.join(bin, 'bash.exe')],
    // confine() can await a slow workspace grant. Check the actual files after it returns.
    verifyBeforeSpawn() {
      runtimeRoot(root)
      verifyShell(shell, hashes)
    },
    env: { PATH: [bin, ...native].join(';'), BASH_ENV: '', ENV: '', MSYS: '', NODE_OPTIONS: '' },
  }
}

/** Accept only the Desktop windows-acl built runner contract. Never synthesize grants or wrap a second time. */
export function checkConfinement(wrapped: string[], argv: string[], policy: ForgeSandboxPolicy) {
  const writable = policy.mode === 'workspace-write'
  const separator = writable ? 12 : 8
  if (wrapped.length !== separator + 1 + argv.length || wrapped[separator] !== '--'
    || argv.some((value, index) => wrapped[separator + 1 + index] !== value)
    || !samePath(wrapped[0], process.execPath) || !path.isAbsolute(wrapped[1]) || path.basename(wrapped[1]) !== 'runner.js'
    || wrapped[2] !== '--workspace' || !samePath(wrapped[3], realpathSync.native(policy.workspaceRoot))
    || wrapped[4] !== '--temp' || !path.isAbsolute(wrapped[5]) || wrapped[6] !== '--mode' || wrapped[7] !== policy.mode) {
    throw new Error('FBR requires the exact Windows ACL runner envelope for this command and policy')
  }
  if (writable && (wrapped[8] !== '--write-sid' || !/^S-1-4-\d+-\d+$/.test(wrapped[9])
    || wrapped[10] !== '--temp-write-sid' || !/^S-1-4-\d+-\d+-1$/.test(wrapped[11])
    || within(wrapped[3], realpathSync.native(wrapped[5])))) {
    throw new Error('FBR requires separate provider-managed workspace and private temp grants')
  }
}

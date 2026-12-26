// Pure P5-A archive and slot checks, shared by the lifecycle CLI and Forge. No build tree or CLI entry point.
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { closeSync, existsSync, fstatSync, lstatSync, openSync, readFileSync, readdirSync, readSync } from 'node:fs'
import path from 'node:path'

const maxPayloadBytes = 16 * 1024 * 1024
const maxMetadataBytes = 64 * 1024
const packageFiles = ['runtime-manifest.json', 'msys-2.0.dll', 'SHA256SUMS']

function sha256(bytes) {
  return createHash('sha256').update(bytes).digest('hex')
}

function canonical(value) {
  if (value === null || typeof value !== 'object') return JSON.stringify(value)
  if (Array.isArray(value)) return `[${value.map(canonical).join(',')}]`
  return `{${Object.keys(value).sort().map(key => `${JSON.stringify(key)}:${canonical(value[key])}`).join(',')}}`
}

function jsonBytes(value) {
  return Buffer.from(`${canonical(value)}\n`, 'utf8')
}

function fail(message) {
  throw new Error(message)
}

function requireString(value, name, pattern) {
  if (typeof value !== 'string' || (pattern && !pattern.test(value))) fail(`invalid ${name}`)
  return value
}

function octal(value, digits) {
  const text = value.toString(8)
  if (text.length > digits) fail('tar field overflow')
  return text.padStart(digits, '0')
}

function tarHeader(name, size) {
  const header = Buffer.alloc(512)
  header.write(name, 0, 100, 'utf8')
  header.write(octal(0o644, 7), 100, 'ascii')
  header.write(octal(0, 7), 108, 'ascii')
  header.write(octal(0, 7), 116, 'ascii')
  header.write(octal(size, 11), 124, 'ascii')
  header.write(octal(0, 11), 136, 'ascii')
  header.fill(0x20, 148, 156)
  header[156] = 0x30
  header.write('ustar\0', 257, 6, 'ascii')
  header.write('00', 263, 2, 'ascii')
  header.write('root', 265, 32, 'ascii')
  header.write('root', 297, 32, 'ascii')
  let sum = 0
  for (const byte of header) sum += byte
  // USTAR checksum: six octal digits, NUL, space.
  header.write(`${octal(sum, 6)}\0 `, 148, 'ascii')
  return header
}

function createTar(files) {
  const chunks = []
  for (const name of Object.keys(files).sort()) {
    const bytes = files[name]
    if (!Buffer.isBuffer(bytes)) fail(`tar entry is not bytes: ${name}`)
    if (!/^[-A-Za-z0-9_.]+$/.test(name) || name.length > 100) fail(`unsafe tar entry: ${name}`)
    chunks.push(tarHeader(name, bytes.length), bytes)
    const padding = (512 - (bytes.length % 512)) % 512
    if (padding) chunks.push(Buffer.alloc(padding))
  }
  chunks.push(Buffer.alloc(1024))
  return Buffer.concat(chunks)
}

function readLimited(file, limit) {
  const fd = openSync(file, 'r')
  try {
    const stat = fstatSync(fd)
    if (!stat.isFile() || stat.size > limit) fail(`invalid file or size limit exceeded: ${file}`)
    const bytes = Buffer.alloc(stat.size)
    let offset = 0
    while (offset < bytes.length) {
      const count = readSync(fd, bytes, offset, bytes.length - offset, null)
      if (!count) fail(`file truncated while reading: ${file}`)
      offset += count
    }
    if (fstatSync(fd).size !== bytes.length) fail(`file changed size while reading: ${file}`)
    return bytes
  } finally {
    closeSync(fd)
  }
}

function verifyEntries(entries, expectedArtifact = null) {
  for (const name of packageFiles) if (!entries.has(name)) fail(`package missing ${name}`)
  const manifestBytes = entries.get('runtime-manifest.json')
  const dllBytes = entries.get('msys-2.0.dll')
  const sums = entries.get('SHA256SUMS').toString('utf8')
  const manifest = JSON.parse(manifestBytes.toString('utf8'))
  assert.equal(manifest.schemaVersion, 1)
  requireString(manifest.format, 'format', /^fbr-runtime-tar-v1$/)
  requireString(manifest.product, 'product', /^[a-z][a-z0-9-]+$/)
  if (manifest.product !== 'fbr-runtime') fail('package product is not Forge Bash Runtime')
  requireString(manifest.variant, 'variant', /^[a-z0-9-]+$/)
  requireString(manifest.packageId, 'packageId', /^[a-z0-9][a-z0-9.+-]+$/)
  requireString(manifest.version, 'version', /^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?$/)
  requireString(manifest.target, 'target', /^win32-x64$/)
  assert.equal(manifest.build?.reproducible, true)
  const payloadSha256 = sha256(dllBytes)
  const expectedPackageId = `${manifest.product}-${manifest.version}-${manifest.target}-${payloadSha256.slice(0, 16)}`
  if (manifest.packageId !== expectedPackageId) fail('package identity does not match manifest and payload')
  assert.deepEqual(manifest.payload, {
    path: 'msys-2.0.dll',
    sha256: payloadSha256,
    size: dllBytes.length,
  })
  if (!dllBytes.length || dllBytes.length > maxPayloadBytes) fail('invalid runtime payload size')
  const expectedSums = `${sha256(manifestBytes)}  runtime-manifest.json\n${payloadSha256}  msys-2.0.dll\n`
  if (sums !== expectedSums) fail('SHA256SUMS mismatch')
  if (!manifestBytes.equals(jsonBytes(manifest))) fail('non-canonical runtime manifest')
  // The canonical archive binds entry types, paths, order and padding, even after installation.
  const artifactSha256 = sha256(createTar(Object.fromEntries(entries)))
  if (expectedArtifact && artifactSha256 !== expectedArtifact) fail('non-canonical runtime archive')

  return {
    manifest,
    manifestBytes,
    dllBytes,
    sumsBytes: entries.get('SHA256SUMS'),
    artifactSha256,
  }
}

function slotPath(root, packageId) {
  requireString(packageId, 'packageId', /^[a-z0-9][a-z0-9.+-]+$/)
  return path.join(root, 'slots', packageId)
}

function statePath(root) {
  return path.join(root, 'state.jsonl')
}

function readState(root, limit) {
  const file = statePath(root)
  const bytes = !existsSync(file) ? Buffer.alloc(0)
    : limit === undefined ? readFileSync(file) : readLimited(file, limit)
  // Only LF commits a record. Preserve byte offsets even if a write stopped inside UTF-8.
  const committed = bytes.lastIndexOf(0x0a) + 1
  const artifacts = new Map()
  let activeId = null
  let previousId = null
  let historyLength = 0
  for (const line of bytes.toString('utf8', 0, committed).split('\n')) {
    if (!line) continue
    const record = JSON.parse(line)
    if (record.schemaVersion !== 1 || !['install', 'rollback'].includes(record.operation)) fail('invalid state record')
    requireString(record.activeId, 'state activeId', /^[a-z0-9][a-z0-9.+-]+$/)
    requireString(record.packageSha256, 'state packageSha256', /^[0-9a-f]{64}$/)
    if (record.previousId !== activeId || record.packageId !== record.activeId || record.target !== 'win32-x64' ||
        !record.activeId.startsWith(`fbr-runtime-${record.version}-${record.target}-`)) fail('invalid state pointer')
    const known = artifacts.get(record.activeId)
    if (known && known !== record.packageSha256) fail('conflicting state artifact digest')
    artifacts.set(record.activeId, record.packageSha256)
    previousId = activeId
    activeId = record.activeId
    historyLength++
  }
  return { activeId, previousId, historyLength, artifacts, committed, partial: committed < bytes.length }
}

function verifySlotContents(dir, packageId, expectedSha256) {
  if (!existsSync(dir) || !lstatSync(dir).isDirectory()) fail(`slot is missing: ${packageId}`)
  const files = readdirSync(dir, { withFileTypes: true })
  if (files.length !== packageFiles.length + 1 || files.some(file => !file.isFile())) fail('invalid slot files')
  const entries = new Map()
  for (const name of packageFiles) {
    const limit = name === 'msys-2.0.dll' ? maxPayloadBytes : maxMetadataBytes
    entries.set(name, readLimited(path.join(dir, name), limit))
  }
  const result = verifyEntries(entries)
  if (result.manifest.packageId !== packageId) fail('slot directory does not match package identity')
  const slot = JSON.parse(readLimited(path.join(dir, 'slot.json'), maxMetadataBytes))
  assert.equal(slot.schemaVersion, 1)
  assert.equal(slot.packageId, packageId)
  assert.equal(slot.manifestSha256, sha256(result.manifestBytes))
  if (slot.artifactSha256 !== result.artifactSha256 || (expectedSha256 && expectedSha256 !== result.artifactSha256)) {
    fail(`slot artifact digest mismatch: ${packageId}`)
  }
  return result
}

function verifySlot(root, packageId, expectedSha256) {
  return verifySlotContents(slotPath(root, packageId), packageId, expectedSha256)
}

export {
  maxPayloadBytes, maxMetadataBytes, packageFiles, sha256, jsonBytes, fail, requireString,
  createTar, readLimited, verifyEntries, slotPath, statePath, readState, verifySlotContents, verifySlot,
}

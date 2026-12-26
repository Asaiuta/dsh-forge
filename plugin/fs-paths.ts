import { constants, existsSync, lstatSync, openSync, closeSync, fstatSync, readSync, realpathSync, statSync, type Stats } from 'node:fs'
import path from 'node:path'

/** Preserve display case. Device paths have no ordinary drive/UNC spelling. */
export function ordinaryPath(file: string): string {
  if (process.platform !== 'win32' || !/^[\\/]{2}\?[\\/]/.test(file)) return file
  const rest = file.slice(4)
  if (/^unc[\\/]/i.test(rest)) return '\\\\' + rest.slice(4)
  return /^[a-z]:[\\/]/i.test(rest) ? rest : file
}

/** Filesystem provider spelling; stripping before resolve preserves drive/share roots. */
export function providerPath(root: string, raw = ''): string {
  return path.resolve(ordinaryPath(root), ordinaryPath(raw))
}

/** In-memory identity only. Persistent workspace digests use the original store schema. */
export function normalizePathKey(file: string): string {
  const absolute = providerPath(file)
  return process.platform === 'win32' ? absolute.toLowerCase() : absolute
}

export function samePath(a: string, b: string): boolean {
  return normalizePathKey(a) === normalizePathKey(b)
}

export function forwardSlashes(file: string): string {
  return file.replaceAll('\\', '/')
}

/** Native relative path in wire format. On POSIX a backslash is a filename byte. */
export function relativeForward(root: string, target: string): string {
  const relative = path.relative(ordinaryPath(root), ordinaryPath(target))
  return process.platform === 'win32' ? forwardSlashes(relative) : relative
}

class FileReadError extends Error {
  readonly code: string
  constructor(code: 'EISDIR' | 'ENOTFILE' | 'EFBIG', message: string) {
    super(message)
    this.code = code
  }
}

export function assertRegularFile(file: string, info: Stats): void {
  if (info.isDirectory()) throw new FileReadError('EISDIR', `${file} is a directory, expected a regular file`)
  if (!info.isFile()) throw new FileReadError('ENOTFILE', `${file} is not a regular file`)
}

/** Raw byte budget applies before decoding; a growing file never exceeds it. */
export function readBoundedFile(file: string, maxBytes: number): Buffer {
  // A FIFO substituted before open must not block the descriptor check.
  const fd = openSync(file, constants.O_RDONLY | (constants.O_NONBLOCK ?? 0))
  try {
    const info = fstatSync(fd)
    assertRegularFile(file, info)
    const size = info.size
    if (size > maxBytes) throw new FileReadError('EFBIG', `${file} exceeds the ${maxBytes}-byte read cap`)
    const buffer = Buffer.allocUnsafe(size + 1)
    let used = 0
    while (used < buffer.length) {
      const count = readSync(fd, buffer, used, buffer.length - used, null)
      if (!count) break
      used += count
    }
    if (used > size) throw new Error(`${file} grew while reading; retry with a stable file`)
    return buffer.subarray(0, used)
  } finally { closeSync(fd) }
}

/** Link identity exists even when its destination does not. Other I/O errors propagate. */
export function isSymbolicLink(file: string): boolean {
  return lstatSync(file, { throwIfNoEntry: false })?.isSymbolicLink() ?? false
}

/** Real path of an existing workspace root; refuses a file or a missing directory. */
export function canonicalWorkspace(root: string): string {
  const canonical = realpathSync(root)
  if (!statSync(canonical).isDirectory()) throw new Error('workspace must be an existing directory')
  return canonical
}
/** True when `target` is `root` itself or lies under it. Both sides must already be canonical. */
export function within(root: string, target: string): boolean {
  const relative = relativeForward(root, target)
  return relative === '' || !path.isAbsolute(relative) && relative !== '..' && !relative.startsWith('../')
}
/** Canonical form of a file that may not exist yet: realpath the deepest existing ancestor. */
export function canonicalTarget(target: string): string {
  if (existsSync(target)) return realpathSync(target)
  if (isSymbolicLink(target)) throw new Error(`native operation refuses dangling symbolic link identity: ${target}`)
  const parent = path.dirname(target)
  return parent === target ? target : path.join(canonicalTarget(parent), path.basename(target))
}

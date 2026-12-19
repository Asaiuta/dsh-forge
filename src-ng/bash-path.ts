/** Resolve local Bash, avoiding the WSL launcher when selecting Git Bash on Windows. */
import { statSync } from 'node:fs'
import path from 'node:path'

function isFile(file: string): boolean {
  try { return statSync(file).isFile() }
  catch { return false }
}

export function resolveBashPath(configuredPath?: string): string | undefined {
  if (configuredPath?.trim()) {
    const configured = path.resolve(configuredPath.trim())
    return isFile(configured) ? configured : undefined
  }

  if (process.platform !== 'win32') {
    const entries = (process.env.PATH ?? '').split(path.delimiter).filter(Boolean)
    for (const entry of entries) {
      const candidate = path.join(entry, 'bash')
      if (isFile(candidate)) return candidate
    }
    return undefined
  }

  const environment = process.env as Record<string, string | undefined>
  const roots = [
    environment.GIT_INSTALL_ROOT,
    environment.ProgramFiles && path.join(environment.ProgramFiles, 'Git'),
    environment['ProgramFiles(x86)'] && path.join(environment['ProgramFiles(x86)'], 'Git'),
    environment.LOCALAPPDATA && path.join(environment.LOCALAPPDATA, 'Programs', 'Git'),
  ].filter((root): root is string => Boolean(root))

  for (const root of roots) {
    const candidate = path.join(root, 'bin', 'bash.exe')
    if (isFile(candidate)) return candidate
  }

  for (const entry of (environment.Path ?? environment.PATH ?? '').split(path.delimiter)) {
    const directory = entry.trim().replace(/^"|"$/g, '')
    if (!directory || path.basename(directory).toLowerCase() !== 'cmd') continue
    const candidate = path.resolve(directory, '..', 'bin', 'bash.exe')
    if (isFile(candidate)) return candidate
  }

  return undefined
}

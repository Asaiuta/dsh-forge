import { execFile } from 'node:child_process'
import fs from 'node:fs/promises'
import path from 'node:path'
export function runGit(args, options = {}) {
  return new Promise(resolve => {
    const child = execFile('git', args, { cwd: options.cwd, env: { ...process.env, GIT_OPTIONAL_LOCKS: '0', LC_MESSAGES: 'C' }, signal: options.signal, maxBuffer: 16 * 1024 * 1024, encoding: 'utf8' },
      (error, stdout, stderr) => resolve({ exitCode: error ? typeof error.code === 'number' ? error.code : 1 : 0, stdout, stderr }))
    if (options.input) child.stdin.end(options.input); else child.stdin.end()
  })
}
export const gitService = { spawn(spec) {
  let stdout = '', stderr = ''
  const done = runGit(spec.argv.slice(1), { cwd: spec.cwd, signal: spec.signal }).then(result => { stdout = result.stdout; stderr = result.stderr; return { exitCode: result.exitCode } })
  return { done, collected: { stdout: { readFrom: () => ({ text: stdout, lossy: Buffer.byteLength(stdout) > spec.stdio.stdout.maxBytes }) }, stderr: { readFrom: () => ({ text: stderr, lossy: false }) } } }
} }
export async function seedGit(workspace, { large = 0 } = {}) {
  await fs.mkdir(path.join(workspace, 'src/audio'), { recursive: true })
  const git = async args => { const r = await runGit(args, { cwd: workspace }); if (r.exitCode) throw new Error(r.stderr); return r }
  await git(['init', '-b', 'feature/gapless-playback'])
  const original = Array.from({ length: 120 }, (_, i) => i === 10 ? 'export const bufferSize = 512;' : i === 60 ? 'export const crossfade = false;' : `// audio pipeline ${i}`).join('\n') + '\n'
  await fs.writeFile(path.join(workspace, 'src/audio/engine.ts'), original)
  await fs.writeFile(path.join(workspace, 'src/audio/old-name.ts'), 'export const legacy = true;\n'.repeat(10))
  await fs.writeFile(path.join(workspace, 'src/audio/obsolete.ts'), 'export const obsolete = true;\n')
  await fs.writeFile(path.join(workspace, 'README.md'), '# Audio engine\n')
  await fs.writeFile(path.join(workspace, 'binary.dat'), Buffer.from([1, 0, 2]))
  await fs.writeFile(path.join(workspace, 'literal[1].ts'), 'before\n')
  const huge = Array.from({ length: 30000 }, (_, i) => `export const value${i} = ${i};`).join('\n') + '\n'
  await fs.writeFile(path.join(workspace, 'src/audio/large.ts'), huge)
  await git(['add', '.']); await git(['-c', 'user.name=Forge UI Test', '-c', 'user.email=fixture@localhost', '-c', 'core.hooksPath=/dev/null', 'commit', '-m', 'Fixture baseline'])
  const staged = original.replace('bufferSize = 512', 'bufferSize = 1024')
  await fs.writeFile(path.join(workspace, 'src/audio/engine.ts'), staged)
  await git(['add', 'src/audio/engine.ts'])
  await git(['mv', 'src/audio/old-name.ts', 'src/audio/output.ts'])
  const working = staged.replace('crossfade = false', 'crossfade = true')
  await fs.writeFile(path.join(workspace, 'src/audio/engine.ts'), working)
  await fs.writeFile(path.join(workspace, 'src/audio/large.ts'), huge.replace('value10 = 10', 'value10 = 100').replace('value29000 = 29000', 'value29000 = 42'))
  await fs.unlink(path.join(workspace, 'src/audio/obsolete.ts'))
  await fs.writeFile(path.join(workspace, 'src/audio/device.ts'), 'export function openDevice() {\n  return { sampleRate: 48000 };\n}\n')
  await fs.writeFile(path.join(workspace, 'README.md'), '# Audio engine\n\nGapless playback and crossfade.\n')
  await fs.writeFile(path.join(workspace, 'binary.dat'), Buffer.from([1, 0, 3]))
  await fs.writeFile(path.join(workspace, 'literal[1].ts'), 'after\n')
  if (large) {
    await fs.mkdir(path.join(workspace, 'generated'), { recursive: true })
    for (let offset = 0; offset < large; offset += 100) await Promise.all(Array.from({ length: Math.min(100, large - offset) }, (_, i) => fs.writeFile(path.join(workspace, `generated/file-${String(offset + i).padStart(5, '0')}.ts`), `export const id = ${offset + i};\n`)))
  }
  return { original, staged, working }
}

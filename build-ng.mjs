/**
 * ng shell build: one ESM bundle for src-ng → lib-ng (old build.mjs shape,
 * externalizing the host SDK packages). Staging entry — cutover replaces
 * build.mjs's entry points after the comparison harness passes.
 */
import { build } from 'esbuild'
import { mkdirSync } from 'node:fs'

mkdirSync('lib-ng', { recursive: true })

await build({
  entryPoints: ['src-ng/index.ts'],
  outfile: 'lib-ng/index.js',
  bundle: true,
  platform: 'node',
  target: 'node22',
  format: 'esm',
  sourcemap: true,
  external: ['@deepseek-ai/dsh-tools', '@deepseek-ai/dsh-client-locale', '@deepseek-ai/dsh-client-ui-settings', '@deepseek-ai/dsh-client-ui-plugin-manager', '@deepseek-ai/cordis', '@ff-labs/fff-node', 'ffi-rs'],
  metafile: true,
})
console.log('build-ng: lib-ng/index.js written')

import { build } from 'esbuild'
import { mkdirSync, writeFileSync } from 'node:fs'
import path from 'node:path'

const host = process.env.DSH_FORGE_NATIVE_MODULES
const react = process.env.DSH_FORGE_REACT_MODULES
if (!host || !react) throw new Error('Set DSH_FORGE_NATIVE_MODULES and DSH_FORGE_REACT_MODULES to local module directories')
// Use the host's Button with its own CSS. The settings form needs no sidebar.
const button = path.join(host, '@deepseek-ai/dsh-client-ui-primitives/src/client/Button.tsx')
const out = path.resolve('.tmp-analysis/settings-layout')
mkdirSync(out, { recursive: true })
await build({
  stdin: { contents: `import React from 'react'; import {createRoot} from 'react-dom/client'; import {ForgeSettingsPage} from './src/client/index'; import {zh,en} from './src/client/locales'; import {mountStyles} from './src/client/styles'; mountStyles(); const dict=window.__fixtureLanguage==='en'?en:zh; createRoot(document.getElementById('root')).render(React.createElement(ForgeSettingsPage,{t:key=>dict[key]}));`, resolveDir: process.cwd(), loader: 'tsx' },
  outfile: path.join(out, 'app.js'), bundle: true, format: 'iife', platform: 'browser', jsx: 'automatic',
  loader: { '.css': 'local-css' },
  alias: {
    react: path.join(react, 'react'), 'react-dom': path.join(react, 'react-dom'),
    '@deepseek-ai/dsh-client-ui-primitives': button,
  },
  nodePaths: [host, react],
  plugins: [{ name: 'settings-only', setup(b) {
    b.onResolve({ filter: /ledger-tab[.]tsx$/ }, () => ({ path: 'sidebar', namespace: 'fixture' }))
    b.onLoad({ filter: /.*/, namespace: 'fixture' }, () => ({ contents: 'export const LedgerTab = () => null' }))
  } }],
})
writeFileSync(path.join(out, 'index.html'), `<!doctype html><html lang="zh">
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Forge settings fixture</title><link rel="stylesheet" href="app.css">
<style>
:root{--dsw-alias-bg-layer-1:#fafafa;--dsw-alias-bg-layer-2:#f0f0f0;--dsw-alias-label-primary:#252525;--dsw-alias-label-secondary:#656565;--dsw-alias-label-tertiary:#707070;--dsw-alias-border-l2:#dedede;--dsw-alias-interactive-bg-hover:#8882;--dsw-alias-interactive-bg-active:#8883;--dsw-alias-button-primary-fill:#303030;--dsw-alias-button-primary-hover:#444;--dsw-alias-label-primary-foreground:#fafafa;--dsw-alias-state-error-primary:#bf3340;--dsw-radius-md:8px;--dsw-radius-sm:4px}
*{box-sizing:border-box}body{margin:0;background:var(--dsw-alias-bg-layer-2);font-family:sans-serif}#root{max-width:600px;padding:24px;margin:auto}
</style>
<div id="root"></div><script>
window.__fixtureState = { hideBuiltinTools: false, statusCommand: true }
window.__fixturePosts = []
window.fetch = async (url, options = {}) => {
  if (options.method === 'POST') {
    const input = JSON.parse(options.body)
    window.__fixturePosts.push(input)
    Object.assign(window.__fixtureState, input)
  }
  return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true, state: window.__fixtureState }) }
}
</script><script src="app.js"></script></html>`, 'utf8')
console.log('Built settings fixture using exact native controls and CSS; local mock HTTP only, not a deployed GUI E2E.')

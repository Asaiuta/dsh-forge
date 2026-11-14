import { build } from 'esbuild'
import { readFileSync, mkdirSync, writeFileSync } from 'node:fs'
import path from 'node:path'

const host = process.env.DSH_FORGE_NATIVE_MODULES
const react = process.env.DSH_FORGE_REACT_MODULES
if (!host || !react) throw new Error('Set DSH_FORGE_NATIVE_MODULES and DSH_FORGE_REACT_MODULES to local module directories')
const nativeDir = path.join(host, '@deepseek-ai/dsh-client-ui-primitives/lib')
const source = readFileSync(path.join(nativeDir, 'index.js'), 'utf8')
function section(name) {
  const i = source.indexOf(`//#region lib/types/${name}.js`)
  const end = source.indexOf('//#endregion', i)
  if (i < 0 || end < 0) throw new Error(`Missing native section: ${name}`)
  return source.slice(i, end)
}
const iconStart = source.indexOf('const IconInfoOutlineArtwork =')
const iconEnd = source.indexOf('/** Medium IconInfoOutline', iconStart)
if (iconStart < 0 || iconEnd < 0) throw new Error('Missing native info icon')
const native = [
  "import {jsx,jsxs} from 'react/jsx-runtime'; import {forwardRef,useRef,useEffect,useCallback,useState,useId,useContext,createContext,cloneElement} from 'react'; import {createPortal} from 'react-dom'; import clsx from 'clsx';",
  ...[['css$3','Button'],['css$4','Pill'],['css$5','SegmentedTabs'],['css$9','SegmentedControl'],['css$11','Input'],['css$13','ShortcutKeys'],['css$23','Tooltip']].map(([id, name]) => `import ${id} from ${JSON.stringify(path.join(nativeDir, `${name}.module.css`).replaceAll('\\', '/'))};`),
  ...['Button', 'Pill', 'SegmentedTabs', 'Input', 'SegmentedControl', 'ShortcutKeys', 'useDismissOnOutsidePointer', 'tooltip-placement', 'input-modality', 'Tooltip'].map(section),
  source.slice(iconStart, iconEnd),
  'export {Button,Input,SegmentedTabs,SegmentedControl,Tooltip,IconInfoOutlineRegular};',
].join('\n')
const out = path.resolve('.tmp-analysis/settings-layout')
mkdirSync(out, { recursive: true })
await build({
  stdin: { contents: `import React from 'react'; import {createRoot} from 'react-dom/client'; import {ForgeSettingsPage} from './src/client/index'; import {zh,en} from './src/client/locales'; import {mountStyles} from './src/client/styles'; mountStyles(); const dict=window.__fixtureLanguage==='en'?en:zh; createRoot(document.getElementById('root')).render(React.createElement(ForgeSettingsPage,{t:key=>dict[key]}));`, resolveDir: process.cwd(), loader: 'tsx' },
  outfile: path.join(out, 'app.js'), bundle: true, format: 'iife', platform: 'browser', jsx: 'automatic',
  loader: { '.css': 'local-css' }, alias: { react: path.join(react, 'react'), 'react-dom': path.join(react, 'react-dom') }, nodePaths: [host, react],
  plugins: [{ name: 'native-settings-controls', setup(b) {
    b.onResolve({ filter: /^@deepseek-ai\/dsh-client-ui-primitives$/ }, () => ({ path: 'native-controls', namespace: 'native' }))
    b.onLoad({ filter: /.*/, namespace: 'native' }, () => ({ contents: native, loader: 'js', resolveDir: nativeDir }))
  } }],
})
writeFileSync(path.join(out, 'index.html'), `<!doctype html><html lang="zh"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Forge settings fixture</title><link rel="stylesheet" href="app.css"><style>:root{--dsw-alias-bg-layer-1:#fafafa;--dsw-alias-bg-layer-2:#f0f0f0;--dsw-alias-label-primary:#252525;--dsw-alias-label-secondary:#656565;--dsw-alias-label-tertiary:#707070;--dsw-alias-border-l2:#dedede;--dsw-alias-interactive-bg-hover:#8882;--dsw-alias-interactive-bg-active:#8883;--dsw-alias-interactive-bg-primary:#303030;--dsw-alias-interactive-label-on-primary:#fafafa;--dsw-alias-state-error-primary:#bf3340;--dsw-radius-md:8px;--dsw-radius-sm:4px}*{box-sizing:border-box}body{margin:0;background:var(--dsw-alias-bg-layer-2);font-family:sans-serif}#root{max-width:600px;padding:24px;margin:auto}</style><div id="root"></div><script>window.__fixtureState={surface:'retrieval',hideBuiltinTools:false,harnessmmEnabled:false,harnessmmSelector:'abstain',harnessmmAvailable:true,harnessmmActive:false};window.__fixturePosts=[];window.fetch=async(url,options={})=>{if(options.method==='POST'){const input=JSON.parse(options.body);window.__fixturePosts.push(input);if('harnessmmSelector'in input)window.__fixtureState.harnessmmSelector=input.harnessmmSelector;else if('harnessmmEnabled'in input){window.__fixtureState.harnessmmEnabled=input.harnessmmEnabled;window.__fixtureState.harnessmmActive=input.harnessmmEnabled}else Object.assign(window.__fixtureState,input)}return{ok:true,status:200,text:async()=>JSON.stringify({ok:true,state:window.__fixtureState})}};</script><script src="app.js"></script></html>`, 'utf8')
console.log('Built settings fixture using exact native controls and CSS; local mock HTTP only, not a deployed GUI E2E.')

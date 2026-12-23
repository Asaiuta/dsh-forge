import assert from 'node:assert/strict'
import { test, after } from 'node:test'
import { mkdtempSync, mkdirSync, readdirSync, statSync, utimesSync, renameSync, symlinkSync, writeFileSync, readFileSync, existsSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { ToolRuntime } from '@deepseek-ai/dsh-tools'
import { Sidecar } from '../src/sidecar.ts'
import { defineForgeTool } from '../src-ng/host.ts'
import { createExecutionGuard } from '../src-ng/execution.ts'
import {
  createQueryTool, createEditTool, createResolveTool, createProjectTool,
} from '../src-ng/tools.ts'
import { createFileOpsTool } from '../src-ng/tools-file-ops.ts'
import { createGovernanceTools } from '../src-ng/govern-pack.ts'
import { workdirOf } from '../src-ng/exec.ts'
import { createReadDedup } from '../src-ng/read-dedup.ts'
import { resolveLedgerAuthor } from '../src-ng/ledger-origin.ts'
import { runRequest } from '../src-ng/requests.ts'
import { revisionRefs, forgetRevisions } from '../src-ng/revision-refs.ts'
import { createBashTool } from '../src-ng/tools-bash.ts'
import { resolveBashPath } from '../src-ng/bash-path.ts'
import { ledgerList } from '../src/ledger-api.ts'
import { testSubprocess } from '../tests/lib/eval-subprocess.mjs'
import { createVerifyTool, interpretRun } from '../src-ng/verify.ts'
import { captureInputs, changedInputs } from '../src-ng/verify-inputs.ts'
import { applicabilityOf, listRecords, verificationStore } from '../src/verification.ts'
import { resolveConfig } from '../src-ng/config.ts'
import { createProjectDiagnostics, introducedIssues } from '../src-ng/project-diagnostics.ts'
import { docxFixture, pdfFixture } from './document-fixtures.mjs'

test('retired profile settings are ignored by the dynamic tool surface', () => {
  assert.deepEqual(resolveConfig({ toolProfile: 'full', governPack: false }), resolveConfig())
  assert.deepEqual(resolveConfig({ toolProfile: 'core', governPack: true }), resolveConfig())
})

const base = mkdtempSync(path.join(tmpdir(), 'forge-ng-host-regression-'))
const previousData = process.env.DSH_FORGE_DATA_DIR
process.env.DSH_FORGE_DATA_DIR = path.join(base, 'ledger')
const sidecar = new Sidecar(Sidecar.defaultBinary())
after(() => {
  sidecar.dispose()
  if (previousData === undefined) delete process.env.DSH_FORGE_DATA_DIR
  else process.env.DSH_FORGE_DATA_DIR = previousData
  rmSync(base, { recursive: true, force: true })
})
const sdk = Object.create(ToolRuntime.prototype)
sdk.canonicalResults = new WeakMap()
sdk.concludingExecutions = new WeakSet()
const hash = text => createHash('sha256').update(text).digest('hex')

function workspace(name, diagnosticRunner) {
  const root = path.join(base, name)
  mkdirSync(root)
  const observed = new Map()
  const counters = { locks: 0, intents: 0, observations: 0, activeLocks: 0, maxActiveLocks: 0 }
  const provider = {
    resolve: async file => ({ targetKey: path.resolve(file), displayPath: path.resolve(file) }),
    processPath: target => target.displayPath,
    processPathFromHostPath: file => path.resolve(file),
    stat: async target => existsSync(target.displayPath)
      ? { type: 'file', size: readFileSync(target.displayPath).length, version: hash(readFileSync(target.displayPath)) } : undefined,
    withLock: async (_key, operation) => {
      counters.locks++; counters.activeLocks++
      counters.maxActiveLocks = Math.max(counters.maxActiveLocks, counters.activeLocks)
      try { return await operation() } finally { counters.activeLocks-- }
    },
  }
  const events = {
    waterfall: async (_event, target) => {
      counters.intents++
      return observed.has(target.targetKey)
        ? { kind: 'replaceIfVersion', version: observed.get(target.targetKey) } : { kind: 'createIfAbsent' }
    },
    emit: (_event, target, state) => {
      counters.observations++
      if (state.kind === 'present') observed.set(target.targetKey, state.version)
      else observed.delete(target.targetKey)
    },
  }
  let cwd = root
  const directories = { ensure: async () => cwd }
  const agent = { id: name, session: { header: { id: name, cwd: base } }, ctx: {
    get: key => ({ fs: provider, workingDirectory: directories })[key],
  } }
  const guard = createExecutionGuard(provider, events)
  const projectDiagnostics = diagnosticRunner && createProjectDiagnostics(root, diagnosticRunner)
  const definitions = new Map([
    createEditTool(sidecar, { workdirOf }), createResolveTool(sidecar), createFileOpsTool(sidecar),
    createQueryTool(sidecar, { workdirOf }), createProjectTool(sidecar),
  ].map(factory => [factory.name, defineForgeTool(factory, guard)]))
  async function call(name, args) {
    const definition = definitions.get(name)
    const exec = { agent, arguments: args, token: Symbol(name), signal: new AbortController().signal, projectDiagnostics }
    const value = await definition.execute(args, exec)
    return sdk.createSuccessResult(exec, definition, value)
  }
  function dslValue(v) {
    if (Array.isArray(v)) return `[${v.map(dslValue).join(', ')}]`
    if (v && typeof v === 'object') return `{${Object.entries(v).filter(([, val]) => val !== undefined && val !== null).map(([k, val]) => `${k}: ${dslValue(val)}`).join(', ')}}`
    return JSON.stringify(v)
  }
  function dslStep(op, args = {}) {
    const flat = { ...args }
    if (flat.options && typeof flat.options === 'object') {
      const opts = flat.options
      delete flat.options
      Object.assign(flat, opts)
    }
    const entries = Object.entries(flat).filter(([, val]) => val !== undefined && val !== null)
    return `${op}(${entries.map(([k, val]) => `${k}=${dslValue(val)}`).join(', ')})`
  }
  const query = (op, args) => call('forge_query', { query: dslStep(op, args) })
  const read = args => query('read', args)
  const search = args => query('search', args)
  const symbolEdit = ({ path, revision, reason, dryRun, allowSyntaxErrors, ...step }) =>
    call('forge_edit', { files: [{ path, ...(revision ? { revision } : {}), steps: [step] }],
      ...(reason ? { reason } : {}), ...(dryRun ? { dryRun } : {}), ...(allowSyntaxErrors ? { allowSyntaxErrors } : {}) })
  return { root, agent, guard, call, query, read, search, symbolEdit, counters, changeDirectory: next => { cwd = next } }
}

test('semantic cache reuses symbols and facts across sidecars, revalidates bytes and heals corrupt snapshots', async () => {
  const ws = workspace('persistent-semantics')
  const file = path.join(ws.root,'a.ts'), dir = path.join(process.env.DSH_FORGE_DATA_DIR,'semantic')
  const source = "import {b} from './b'\nexport function alpha() { return b() }\n"
  writeFileSync(file, source)
  writeFileSync(path.join(ws.root,'b.ts'), 'export function b() { return 4 }')
  const fixed = new Date('2024-01-01T00:00:00Z')
  utimesSync(file,fixed,fixed)
  const existing = new Set(existsSync(dir)?readdirSync(dir):[])
  const run = async (engine,method,req={}) => (await engine.run({root:ws.root,method,...req})).value
  const stats = async engine => (await engine.call({method:'ping', cacheStats:true})).semanticCache
  const graph = e => run(e,'query',{steps:[{op:'graph',args:{includeBridges:false}}]})
  const outline = e => run(e,'symbols',{view:'outline',path:'a.ts'})
  async function restart(fn) {
    const engine = new Sidecar(Sidecar.defaultBinary())
    try { return await fn(engine) } finally { engine.dispose() }
  }
  const first = await restart(async engine => {
    const result=await graph(engine)
    assert.equal((await stats(engine)).snapshots,1)
    assert.equal((await stats(engine)).misses,2)
    return result
  })
  const snapshot = path.join(dir,readdirSync(dir).find(f=>!existing.has(f)&&f.endsWith('.gz')))
  const before=statSync(snapshot)
  await restart(async engine => {
    assert.deepEqual(await graph(engine),first)
    const item=(await outline(engine)).items[0]
    assert.equal(item.name,'alpha')
    assert.equal((await stats(engine)).diskHits,3)
    assert.equal((await stats(engine)).misses,0)
    assert.equal(statSync(snapshot).mtimeMs,before.mtimeMs)
  })
  writeFileSync(file,source.replace('alpha','bravo').replace('./b','./c'))
  utimesSync(file,fixed,fixed)
  await restart(async engine => {
    const changed=await graph(engine)
    assert.equal(changed.items.find(row=>row.path==='a.ts').deps[0].path,null)
    assert.equal((await outline(engine)).items[0].name,'bravo')
    assert.equal((await stats(engine)).misses,1)
    assert.equal((await stats(engine)).diskHits,1)
  })
  writeFileSync(snapshot,'damaged')
  await restart(async engine => {
    assert.equal((await outline(engine)).items[0].name,'bravo')
    assert.equal((await stats(engine)).errors,1)
    assert.equal((await stats(engine)).snapshots,1)
  })
  await restart(async engine => {
    assert.equal((await outline(engine)).items[0].name,'bravo')
    assert.equal((await stats(engine)).diskHits,1)
    await engine.call({method:'resetCache',root:ws.root})
    assert.ok(!existsSync(snapshot))
    assert.equal((await outline(engine)).items[0].name,'bravo')
    assert.equal((await stats(engine)).misses,1)
  })
})

test('Trace follows the page, preload method, IPC pair, globals and actual binary exports', async () => {
  const ws = workspace('trace-cross-process')
  const put = (file, text) => writeFileSync(path.join(ws.root, file), text)
  put('main.js', `const win = new BrowserWindow({webPreferences:{preload:path.join(__dirname, 'preload.js')}})
ipcMain.handle('save', save)
ipcMain.on('print', print)
ipcMain.handle('mismatch', wrong)
ipcMain.handle('unrelated', unrelated)
win.loadFile('index.html')`)
  put('preload.js', `contextBridge.exposeInMainWorld('desk', {
  save: (data) => ipcRenderer.invoke('save', data),
  print: () => ipcRenderer.send('print'),
  cancel: () => ipcRenderer.send('mismatch'),
  dynamic: x => ipcRenderer.invoke(x)
})`)
  put('index.html', '<script src="./globals.js"></script><script src="./renderer.js?v=1"></script>')
  put('globals.js', 'window.theme = "dark"')
  put('renderer.js', 'window.desk.save(window.theme)\nwindow.desk.print()')
  put('shadow.js', 'function call(desk) { desk.save() }')
  put('native.rs', 'extern "C" { fn sum(a: i32, b: i32) -> i32; }')
  // Valid wasm module exporting one function named sum. No binary code is loaded.
  const wasm = Buffer.from('0061736d0100000001070160027f7f017f030201000707010373756d00000a09010700200020016a0b', 'hex')
  assert.equal(WebAssembly.validate(wasm), true)
  put('lib.wasm', wasm)
  const run = async query => (await ws.call('forge_query', {query})).value
  const groups = (await run('bridges()')).items
  const get = (kind, key) => {
    const group = groups.find(g => g.kind === kind + '_candidate' && g.key === key)
    assert.ok(group, JSON.stringify(groups))
    assert.equal(group.semanticComplete, false)
    assert.equal(group.evidence, 'static_candidate')
    return group.sites
  }
  const save = get('ipc_channel','save')
  assert.deepEqual(save.map(s => s.path).sort(), ['main.js','preload.js','renderer.js'])
  assert.deepEqual(save.find(s => s.side === 'use').pages, ['index.html'])
  assert.equal(save.find(s => s.side === 'call').api, 'desk.save')
  assert.equal(save.find(s => s.side === 'use').line, 1)
  assert.equal(get('ipc_channel','print').find(s => s.side === 'use').line, 2)
  assert.deepEqual(groups.filter(g => g.kind === 'ipc_channel_candidate').map(g => g.key).sort(), ['print','save'])
  assert.deepEqual(get('preload_api','desk.save').map(s => s.side).sort(), ['expose','use'])
  assert.deepEqual(get('global','theme').map(s => s.side).sort(), ['define','use'])
  const ffi = get('ffi_symbol','sum')
  assert.deepEqual(ffi.map(s => s.kind).sort(), ['binary-export','foreign-declaration'])
  assert.equal(ffi.find(s => s.kind === 'binary-export').revision, hash(wasm))
  assert.deepEqual((await run('bridges("ipc",key="save")')).items, groups.filter(g => g.key === 'save'))
  assert.deepEqual((await run('dependencies("index.html")')).items.map(r => r.path).sort(), ['globals.js','renderer.js'])
  assert.deepEqual((await run('pathBetween("main.js","renderer.js")')).items.map(r => r.path), ['main.js','index.html','renderer.js'])
  assert.ok((await run('dependencies("main.js")')).items.some(r => r.path === 'preload.js'))
  put('renderer.js', 'window.desk.print()')
  assert.deepEqual((await run('bridges("preload",key="desk.save")')).items, [])
})

test('bridge issues preserve unmatched IPC, preload, role and same-page order evidence without changing pairs', async () => {
  const ws = workspace('bridge-issues')
  const put = (file, text) => writeFileSync(path.join(ws.root, file), text)
  put('main.js',"new BrowserWindow({ webPreferences:{preload:path.join(__dirname,'preload.js')} }); ipcMain.handle('ok', f); ipcMain.on('wrong', f)")
  put('preload.js',"contextBridge.exposeInMainWorld('desk',{save:()=>ipcRenderer.invoke('ok')}); ipcRenderer.invoke('wrong'); ipcRenderer.invoke('missing')")
  put('use.js',"window.desk.broken(window.theme); ipcMain.handle('wrong-role',f)")
  put('init.js',"window.theme='dark'")
  put('a.html','<script src="use.js"></script><script src="init.js"></script>')
  put('b.html','<script src="init.js"></script><script src="use.js"></script>')
  put('c.html','<script defer src="use.js"></script><script src="init.js"></script>')
  const run = async query => (await ws.call('forge_query',{query})).value.items
  const issues = await run('bridges(view="issues")')
  const get = key => issues.find(r=>r.key===key)
  assert.equal(get('wrong')?.issue,'protocol_mismatch',JSON.stringify(issues))
  assert.deepEqual(get('wrong').sites.map(r=>r.method),['invoke','on'])
  assert.equal(get('missing')?.issue,'missing_receiver')
  assert.equal(get('desk.broken')?.issue,'missing_exposure')
  assert.equal(get('wrong-role')?.issue,'role_conflict')
  assert.deepEqual(issues.filter(r=>r.issue==='load_order').map(r=>[r.key,r.page]),[['theme','a.html']])
  assert.equal(get('ok'),undefined)
  assert.deepEqual((await run('bridges("ipc")')).map(r=>r.key),['ok'])
  assert.deepEqual(await run('bridges("ipc",key="wrong",view="issues")'),[get('wrong')])
  put('main.js',"ipcMain.handle('wrong', f)")
  assert.deepEqual(await run('bridges("ipc",key="wrong",view="issues")'),[])
})

test('bridge visibility follows individual windows and distinguishes dynamic channels and callback reads', async () => {
  const ws = workspace('bridge-window-scope')
  const put = (file, text) => writeFileSync(path.join(ws.root, file), text)
  const main = [
    "const a = new BrowserWindow({webPreferences:{preload:path.join(__dirname,'one.js')}})",
    "const b = new electron.BrowserWindow({'webPreferences':{'preload':'two.js'}})",
    "a.loadFile('a.html'); b.loadFile('b.html'); ipcMain.handle('ok',f); ipcMain.handle('channel',f)",
  ].join('\n')
  put('main.js',main)
  put('one.js',"contextBridge.exposeInMainWorld('desk',{save:()=>ipcRenderer.invoke('ok')})")
  put('two.js',"contextBridge.exposeInMainWorld('desk',{print:()=>ipcRenderer.invoke(channel)})")
  put('a.html','<script src="both.js"></script><script src="only-a.js"></script>')
  put('b.html','<script src="both.js"></script><script src="init.js"></script>')
  put('both.js',"window.desk.save(); setTimeout(()=>window.theme,1); window.color; contextBridge.exposeInMainWorld('bad',{x:1})")
  put('only-a.js','window.other')
  put('init.js','window.theme=1;window.color=2;window.other=3')
  const run = async query => (await ws.call('forge_query',{query})).value.items
  const pairs = await run('bridges()')
  for (const key of ['desk.save','ok']) {
    assert.deepEqual(pairs.find(p=>p.key===key)?.sites.find(s=>s.side==='use')?.pages,['a.html'])
  }
  assert.ok(!pairs.some(p=>['channel','other'].includes(p.key)))
  const issues = await run('bridges(view="issues")')
  const missing = issues.find(i=>i.issue==='missing_exposure')
  assert.deepEqual([missing.key,missing.page,missing.preload,missing.sites[0].pages],['desk.save','b.html','two.js',['b.html']])
  assert.deepEqual(issues.filter(i=>i.issue==='load_order').map(i=>i.key),['color'])
  assert.equal(issues.find(i=>i.key==='bad.x')?.issue,'role_conflict')
  const dynamic = await run('bridges("ipc",key="channel",view="issues")')
  assert.deepEqual(dynamic.map(i=>[i.issue,i.sites[0].expr,i.sites[0].role]),[['dynamic_channel','channel','preload']])
  const check = () => run('bridges("preload",key="desk.save",view="issues")')
  // Neither a reassigned binding, a shadowing parameter, nor multiple
  // windows loading one page establishes an exclusive preload.
  for (const source of [main+"; a.loadFile('b.html')",main.replace('const b','let b')+'; b=other',
    main.replace("b.loadFile('b.html')","function f(b){ b.loadFile('b.html') }")]) {
    put('main.js',source)
    assert.deepEqual(await check(),[])
  }
  put('main.js',main)
  put('b.html','<script>window.desk.save()</script>')
  assert.equal((await check())[0]?.sites[0].path,'b.html')
  put('b.html','<script async src="init.js"></script><script src="both.js"></script><script src="init.js"></script>')
  assert.deepEqual(await run('bridges("global",view="issues")'),[])
})

test('warm dependency and bridge views share syntax while wrapper resolution and file contents stay live', async () => {
  const ws = workspace('warm-bridge-inputs')
  const put = (file,text) => writeFileSync(path.join(ws.root,file),text)
  const config = name => put('tsconfig.json',JSON.stringify({compilerOptions:{paths:{sender:['./'+name+'.ts']}}}))
  const fixed = new Date('2024-01-01T00:00:00Z')
  const change = channel => {
    put('use.ts',"import {ask} from 'sender'; ask('"+channel+"')")
    utimesSync(path.join(ws.root,'use.ts'),fixed,fixed)
  }
  config('one')
  change('save')
  put('one.ts','export function ask(channel:string){return ipcRenderer.invoke(channel)}')
  put('two.ts','export function ask(channel:string){return ipcRenderer.send(channel)}')
  put('main.ts',"ipcMain.handle('save',save);ipcMain.on('load',load)")
  const run = async query => (await ws.call('forge_query',{query})).value.items
  const stats = async () => (await sidecar.call({method:'ping',cacheStats:true})).semanticCache
  await run('dependencies("use.ts")')
  const before = await stats()
  const ipc = () => run('bridges("ipc")')
  assert.deepEqual((await ipc()).map(g=>g.key),['save'])
  config('two')
  assert.deepEqual(await ipc(),[])
  assert.equal((await run('bridges("ipc",key="save",view="issues")'))[0]?.issue,'protocol_mismatch')
  await run('graph()')
  assert.deepEqual(await stats(),before)
  change('load')
  const pairs = await ipc()
  assert.deepEqual(pairs.map(g=>g.key),['load'])
  assert.equal(pairs[0].sites.find(s=>s.side==='call').wrapper.path,'two.ts')
  assert.equal((await stats()).misses,before.misses+1)
  await sidecar.call({method:'resetCache',root:ws.root})
  assert.deepEqual(await ipc(),pairs)
  assert.equal((await stats()).misses,before.misses+5)
})

test('parallel trace preserves order, per-file errors and both bridge caps across warm queries', async () => {
  const ws = workspace('trace-batch-bounds')
  const files = Array.from({length:17},(_,i)=>path.join(ws.root,i+'.js'))
  for (const [index,file] of files.entries()) {
    writeFileSync(file,Array.from({length:129},(_,i)=>"ipcRenderer.invoke('"+index+'-'+i+"')").join('\n'))
  }
  const trace = async selected => (await sidecar.run({root:ws.root,method:'trace',files:selected,includeBridgeFacts:true})).value
  const forward = await trace(files)
  assert.equal(forward.bridgeFactCount,2048)
  assert.equal(forward.bridgeFactsTruncated,true)
  assert.equal(forward.files[0].bridgeFacts.length,128)
  assert.equal(forward.files[16].bridgeFacts.length,0)
  const reverse = await trace(files.toReversed())
  assert.equal(reverse.files[0].bridgeFacts[0].channel,'16-0')
  assert.equal(reverse.files[16].bridgeFacts.length,0)
  writeFileSync(files[5],Buffer.from([0xff]))
  writeFileSync(files[6],Buffer.from([0]))
  const partial = await trace(files)
  assert.match(partial.files[5].error,/UTF-8/)
  assert.match(partial.files[6].error,/binary/)
  assert.equal(partial.files[16].bridgeFacts[0].channel,'16-0')
  assert.equal(partial.bridgeFactCount,15*128)
  assert.equal(partial.bridgeFactsTruncated,true)
})

test('Trace requires compatible protocols, explicit path pieces and matching exported wrappers', async () => {
  const ws = workspace('trace-compatible')
  const put = (file, text) => writeFileSync(path.join(ws.root, file), text)
  put('main.ts', `ipcMain.handle('save', save)
ipcMain.on('save', other)
ipcMain.handle('wrong', wrong)
new BrowserWindow({ webPreferences: { preload: path.join(__dirname, variable, 'preload.ts') }})`)
  put('send.ts', `export function ask(channel: string, ...args: string[]) { return ipcRenderer.invoke(channel, ...args) }
export function wrong(a:string, channel:string) { return ipcRenderer.invoke(channel) }
function privateMethod(channel:string) { return ipcRenderer.invoke(channel) }`)
  put('preload.ts', `import {ask as call, wrong, privateMethod} from './send'
contextBridge.exposeInMainWorld('desk', {save: () => call('save')})
wrong('wrong', 'missing')
privateMethod('wrong')`)
  put('page.ts', 'window.desk.save()')
  put('import.rs', 'extern "C" {fn same();}')
  put('another.rs', 'extern "C" {fn same();}')
  const run = async query => (await ws.call('forge_query', {query})).value
  const result = await run('bridges()')
  const ipc = result.items.filter(row => row.kind === 'ipc_channel_candidate')
  assert.deepEqual(ipc.map(row => row.key), ['save'], JSON.stringify(result))
  assert.deepEqual(ipc[0].sites.map(s => s.path).sort(), ['main.ts', 'page.ts', 'preload.ts'])
  assert.deepEqual(ipc[0].sites.find(s => s.side === 'call').wrapper, {path:'send.ts',name:'ask'})
  assert.ok(!result.items.some(row => row.kind === 'ffi_symbol_candidate'))
  assert.deepEqual((await run('dependencies("main.ts")')).items, [])
})

test('graph, qualified references and callers agree across configs, conditional packages and re-exports', async () => {
  const ws = workspace('resolution-agreement')
  const files = {
    'package.json':JSON.stringify({workspaces:['packages/*']}),
    'packages/calc/package.json':JSON.stringify({name:'@local/calc', exports:{'./*':{import:'./src/*.js', require:'./cjs/*.cjs'},'./blocked':null}}),
    'packages/calc/src/math.ts':'export function sum(n:number) { return n + 1 }',
    'packages/calc/cjs/math.cjs':'exports.sum = n => n',
    'packages/calc/src/blocked.ts':'export const other = 1',
    'tsconfig.base.json':'{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}',
    'tsconfig.json':'{"extends":"./tsconfig.base"}',
    'src/barrel.ts':"export * from '@local/calc/math'",
    'src/中文.ts':"export {sum as 计算} from './barrel'",
    'src/a.ts':"import {计算 as 调用} from '@/中文'\n调用(0)",
    'src/b.ts':"import {sum as plus} from '@local/calc/math'\nplus(1)",
    'src/c.cjs':"const math = require('@local/calc/math')",
    'src/d.ts':"import {other} from '@local/calc/blocked'",
    'src/def.ts':'export default function base() {}',
    'src/uses.ts':"import rename from '../src/def'\nrename()",
    'src/same.js':'export const value = 1',
    'src/same.ts':'export const value = 2',
    'src/consumer.ts':"import {value} from '../src/same.js'",
    'src/wild.ts':"export * from './same.js'\nexport * from './barrel'",
    'src/unsafe.ts':"import {sum as ambiguous} from './wild'\nambiguous(3)",
  }
  for (const [name, source] of Object.entries(files)) {
    const file = path.join(ws.root, name)
    mkdirSync(path.dirname(file), {recursive:true}); writeFileSync(file,source)
  }
  const run = async query => (await ws.call('forge_query',{query})).value.items
  const graph = await run('graph(includeBridges=false)')
  const dep = file => graph.find(r => r.path === 'src/'+file).deps[0].path
  assert.equal(dep('consumer.ts'),'src/same.js')
  assert.equal(dep('a.ts'),'src/中文.ts')
  assert.equal(dep('b.ts'),'packages/calc/src/math.ts')
  assert.equal(dep('c.cjs'),'packages/calc/cjs/math.cjs')
  assert.equal(dep('d.ts'),null)
  const target = '"packages/calc/src/math.ts#sum"'
  const callers = await run('unitCallers('+target+')')
  assert.deepEqual(callers.map(r => [r.path, r.importRelation]).sort(), [['src/a.ts','reexport'],['src/b.ts','direct']])
  const references = await run('refs('+target+')')
  assert.deepEqual([...new Set(references.filter(r=>r.evidence==='import_binding').map(r=>r.path))].sort(), ['src/a.ts','src/b.ts'])
  assert.deepEqual((await run('unitCallers("src/def.ts#base")')).map(r => r.callee), ['rename'])
})

test('query reductions respect full scans, explicit pages, joined evidence and node provenance', async () => {
  const ws = workspace('reductions')
  const run = async query => (await ws.call('forge_query', { query })).value
  writeFileSync(path.join(ws.root, 'a.ts'), 'export const x = 1; // hit\n' + '// hit\n'.repeat(2000))
  writeFileSync(path.join(ws.root, 'b.ts'), 'export const y = 1; // hit\n// hit\n')
  writeFileSync(path.join(ws.root, 'c.ts'), 'export const z = 1;\n')
  const all = await run('search("hit") | count()')
  const text = async query => (await ws.call('forge_query', { query })).content[0].text
  assert.equal(await text('search("hit") | count()'), '2003 matches · 2 files · complete')
  assert.match(await text('search("hit",limit=1) | count()'), /nextCursor/)
  assert.match(await text('search("hit") | groupBy(path)'), /2001  a.ts/)
  assert.deepEqual(all.items, [{ count: 2003 }])
  assert.deepEqual((await run('search("hit",after=1) | count()')).items, all.items)
  assert.equal(all.complete, true)
  const page = await run('search("hit", limit=1) | count()')
  assert.deepEqual(page.items, [{ count: 1 }])
  assert.equal(page.complete, false)
  assert.ok(page.sources[0].nextCursor)
  assert.deepEqual((await run('search("hit") | groupBy(path) | top(1, by=count)')).items, [{ path: 'a.ts', count: 2001 }])
  assert.deepEqual((await run('search("hit") | groupBy(path) | sortBy(count) | top(1)')).items, [{ path: 'b.ts', count: 2 }])
  assert.deepEqual((await run('search("hit") | groupBy(path) | aggregate(sum=count, avg=count, min=count, max=count)')).items,
    [{ count: 2, sum: 2003, avg: 1001.5, min: 2, max: 2001 }])
  assert.deepEqual((await run('search("hit",path="b.ts") | distinct(path)')).items, [{ path: 'b.ts' }])
  assert.deepEqual((await run('search("none") | count()')).items, [{ count: 0 }])
  const joined = await run('files("*.ts") | join(search("hit", path="b.ts"), on=path) | project(path, joined.line) | sortBy(joined.line, desc=true)')
  assert.deepEqual(joined.items, [{ path: 'b.ts', 'joined.line': 2 }, { path: 'b.ts', 'joined.line': 1 }])
  assert.equal(joined.sources[1].joinRight, true)
  assert.deepEqual((await run('files("*.ts") | join(search("hit", path="b.ts"), on=path, kind="left") | count()')).items, [{count:4}])
  for (const query of ['count()', 'files() | aggregate(sum=path)', 'files() | sortBy(path, desc=1)', 'files() | groupBy(count)', 'files() | top(-1)', 'files() | join(stageEdit("a.ts"), on=path)', 'unit("a.ts") | count() | stageEdit(appendParam="p")']) {
    await assert.rejects(run(query), /EPARAM|requires|node|argument/i, query)
  }
})

test('warm graph rechecks content, missing targets, config inheritance, workspace exports and file order', async () => {
  const ws = workspace('warm-graph')
  const file = name => path.join(ws.root,name)
  const put = (name,text) => writeFileSync(file(name),text)
  mkdirSync(file('pkgs/p'),{recursive:true})
  put('package.json',JSON.stringify({workspaces:['pkgs/*']}))
  const pkg = entry => put('pkgs/p/package.json',JSON.stringify({name:'@local/p',exports:'./'+entry+'.ts'}))
  const config = entry => put('base.json',JSON.stringify({compilerOptions:{paths:{'@alias':['./'+entry+'.ts']}}}))
  put('tsconfig.json','{"extends":"./base.json"}')
  for (const f of ['a','b','pkgs/p/a','pkgs/p/b']) put(f+'.ts','export const n=1')
  put('main.ts',"import '@alias'; import '@local/p'; import './later'; import './later'")
  const fixed = new Date('2024-01-01T00:00:00Z')
  const swap = entry => {
    put('other.ts',"import './"+entry+"'")
    utimesSync(file('other.ts'),fixed,fixed)
  }
  const run = async query => (await ws.call('forge_query',{query})).value
  const paths = async q => (await run(q)).items.map(r=>r.path)
  const deps = async () => {
    const direct = await run('dependencies("main.ts")')
    const piped = await run('graph(includeBridges=false) | dependencies("main.ts")')
    assert.deepEqual(direct.items,piped.items)
    assert.deepEqual(direct.sources,piped.sources)
    return direct.items.map(r=>r.path)
  }
  pkg('a');config('a');swap('a')
  assert.deepEqual(await deps(),['a.ts','pkgs/p/a.ts'])
  assert.equal((await run('dependencies("main.ts")')).sources.at(-1).unresolvedEdges,2)
  pkg('b');config('b');swap('b')
  put('later.ts',"import './main.ts'")
  assert.deepEqual(await deps(),['b.ts','later.ts','pkgs/p/b.ts'])
  assert.deepEqual(await paths('dependents("a.ts")'),[])
  assert.deepEqual(await paths('dependents("b.ts")'),['main.ts','other.ts'])
  const order = async files => (await ws.query('graph',{files,includeBridges:false})).value.items.find(r=>r.path==='b.ts').rdeps.map(e=>e.path)
  assert.deepEqual(await order(['other.ts','main.ts','b.ts']),['other.ts','main.ts'])
  assert.deepEqual(await order(['main.ts','other.ts','b.ts']),['main.ts','other.ts'])
  assert.deepEqual(await paths('dependents("b.ts",files=["other.ts"])'),['other.ts'])
  assert.deepEqual(await paths('dependencies("other.ts",files=["other.ts"])'),['b.ts'])
  put('later.js','export {}') // two eligible extensions are ambiguous
  assert.deepEqual(await deps(),['b.ts','pkgs/p/b.ts'])
  rmSync(file('later.ts'))
  assert.deepEqual(await deps(),['b.ts','later.js','pkgs/p/b.ts'])
  renameSync(file('later.js'),file('moved.js'))
  assert.deepEqual(await deps(),['b.ts','pkgs/p/b.ts'])
  await sidecar.call({method:'resetCache',root:ws.root})
  assert.deepEqual(await deps(),['b.ts','pkgs/p/b.ts'])
})

test('graph traversal follows normalized edges and stops at cycles and depth limits', async () => {
  const ws = workspace('traversal')
  const run = async query => (await ws.call('forge_query', { query })).value
  for (const [file, source] of Object.entries({
    'a.ts': "import './b'; import './c';", 'b.ts': "export * from './d';", 'c.ts': "import './d';", 'd.ts': "import './a';", 'e.ts': 'export {}',
  })) writeFileSync(path.join(ws.root, file), source)
  const paths = async q => (await run(q)).items.map(row => row.path)
  assert.deepEqual(await paths('dependencies("a.ts")'), ['b.ts','c.ts'])
  assert.deepEqual(await paths('graph() | dependents("d.ts")'), ['b.ts','c.ts'])
  assert.deepEqual(await paths('impact("d.ts")'), ['b.ts','c.ts','a.ts'])
  assert.deepEqual(await paths('pathBetween("a.ts", "d.ts")'), ['a.ts','b.ts','d.ts'])
  assert.deepEqual(await paths('pathBetween("a.ts", "e.ts")'), [])
  assert.equal((await run('impact("d.ts", maxDepth=1)')).complete, false)
  assert.equal((await run('pathBetween("a.ts", "d.ts", maxDepth=1)')).sources.at(-1).depthLimited, true)
  await assert.rejects(run('files() | impact("a.ts")'), /discard|preceding/)
  await assert.rejects(run('pathBetween("a.ts", "../missing.ts")'), /resolve|workspace/)
})

test('DSH attribution resolves root and child ownership against live Team state', () => {
  const rootAgent = { id: 'session-root', session: { header: { id: 'session-root', cwd: base } } }
  const childAgent = { id: 'session-child', session: { header: { id: 'session-child', cwd: base } } }
  const subagents = {
    rootOf: agent => agent === childAgent ? rootAgent : rootAgent,
    namesOf: agent => agent === childAgent ? { self: 'lead/parser', parent: 'lead' } : { self: 'lead' },
  }
  rootAgent.ctx = childAgent.ctx = { get: key => key === 'subagents' ? subagents : undefined }
  const activeTasks = [
    { id: 'task-1', revision: 3, subject: 'Implement parser', status: 'in_progress', ownerId: childAgent.id },
    { id: 'task-2', revision: 1, subject: 'Review parser', status: 'pending' },
  ]
  const services = {
    subagents: {
      rootOf: agent => agent === childAgent ? rootAgent : rootAgent,
      namesOf: agent => agent === childAgent ? { self: 'lead/parser', parent: 'lead' } : { self: 'lead' },
    },
    agentTeams: {
      enabled: true,
      isEnabled(agent) { return this.enabled && (agent === childAgent || agent === rootAgent) },
      listTasks() { return activeTasks },
      getTask(_agent, id) { return activeTasks.find(task => task.id === id) ?? { id, revision: 1, subject: 'missing', status: 'deleted' } },
    },
  }

  const child = resolveLedgerAuthor({ agent: childAgent }, undefined, services)
  assert.equal(child.actor, 'session-child')
  assert.deepEqual(child.dsh, {
    sessionId: 'session-child', agentId: 'session-child', rootSessionId: 'session-root', agentName: 'lead/parser',
    parentAgentName: 'lead', teamId: 'session-root',
    task: { id: 'task-1', revision: 3, subject: 'Implement parser', ownerId: 'session-child' },
  })
  const root = resolveLedgerAuthor({ agent: rootAgent }, undefined, {
    ...services,
    agentTeams: { ...services.agentTeams, listTasks: () => [{ id: 'task-3', revision: 2, subject: 'Root work', status: 'in_progress', ownerId: rootAgent.id }] },
  })
  assert.equal(root.dsh.agentName, 'lead')
  assert.equal(root.dsh.task.ownerId, rootAgent.id)

  const multiple = { ...services, agentTeams: { ...services.agentTeams,
    listTasks: () => [...activeTasks, { id: 'task-3', revision: 1, subject: 'Second', status: 'in_progress', ownerId: childAgent.id }] } }
  assert.throws(() => resolveLedgerAuthor({ agent: childAgent }, undefined, multiple), /pass teamTaskId/)
  assert.equal(resolveLedgerAuthor({ agent: childAgent }, 'task-1', multiple).dsh.task.id, 'task-1')
  assert.throws(() => resolveLedgerAuthor({ agent: childAgent }, 'task-1', {
    ...services, agentTeams: { ...services.agentTeams, enabled: false },
  }), /disabled/)
  assert.throws(() => resolveLedgerAuthor({ agent: childAgent }, 'task-1', {
    ...services, agentTeams: { ...services.agentTeams, getTask: () => ({ ...activeTasks[0], status: 'completed' }) },
  }), /in progress/)
  assert.throws(() => resolveLedgerAuthor({ agent: childAgent }, 'task-1', {
    ...services, agentTeams: { ...services.agentTeams, getTask: () => ({ ...activeTasks[0], ownerId: rootAgent.id }) },
  }), /owned by the current Agent/)
})

test('file mutation RPC records the resolved actor and Team task origin', async () => {
  const agent = { id: 'session-child', session: { header: { id: 'session-child', cwd: base } } }
  const root = { id: 'session-root', session: { header: { id: 'session-root', cwd: base } } }
  const subagents = { rootOf: () => root, namesOf: () => ({ self: 'lead/parser', parent: 'lead' }) }
  agent.ctx = root.ctx = { get: key => key === 'subagents' ? subagents : undefined }
  const services = {
    subagents: { rootOf: () => root, namesOf: () => ({ self: 'lead/parser', parent: 'lead' }) },
    agentTeams: {
      isEnabled: () => true,
      listTasks: () => [],
      getTask: (_agent, id) => ({ id, revision: 7, subject: 'Parser changes', status: 'in_progress', ownerId: agent.id }),
    },
  }
  let received
  const sidecarStub = { async run(request) {
    if (request.method === 'recoveryTargets') return { rendered: '', value: { files: [] } }
    received = request
    return { rendered: '', value: { status: 'ok' } }
  } }
  const exec = { cwd: base, agent, signal: new AbortController().signal, withNativeWrite: (_files, operation) => operation() }
  await runRequest(sidecarStub, { method: 'fileops', action: 'create', path: 'new.txt', reason: 'create', teamTaskId: 'task-7' }, exec, services)
  assert.equal(received.actor, 'session-child')
  assert.equal(received.teamTaskId, undefined)
  assert.deepEqual(received.dsh, {
    sessionId: 'session-child', agentId: 'session-child', rootSessionId: 'session-root', agentName: 'lead/parser',
    parentAgentName: 'lead', teamId: 'session-root',
    task: { id: 'task-7', revision: 7, subject: 'Parser changes', ownerId: 'session-child' },
  })
})

test('rollback uses one strict-safe target and pins apply to a preview plan', async () => {
  const received = []
  const written = []
  const sidecarStub = { async run(request) {
    if (request.method === 'recoveryTargets') return { rendered: '', value: { files: [] } }
    received.push(request)
    if (request.dryRun === true) return { rendered: '', value: {
      status: 'plan', planRevision: 'plan-1100', items: [{ file: 'a.ts', action: 'restore' }],
    } }
    return { rendered: '', value: { status: 'applied' } }
  } }
  const agent = { id: 'session-root', session: { header: { id: 'session-root', cwd: base } } }
  const exec = {
    cwd: base,
    agent,
    signal: new AbortController().signal,
    withNativeWrite: async (files, operation) => { written.push(...files); return operation() },
  }

  await runRequest(sidecarStub, {
    method: 'rollback', rollbackMode: 'preview', target: 'batch:1100',
    reason: 'strict selector regression',
  }, exec)
  assert.equal(received[0].batch, 1100)
  assert.equal(received[0].dryRun, true)

  await assert.rejects(() => runRequest(sidecarStub, {
    method: 'rollback', rollbackMode: 'preview', target: 'batch:1100', batch: 0,
    reason: 'obsolete selector regression',
  }, exec), /target as its only selector/)
  assert.equal(received.length, 1)

  await assert.rejects(() => runRequest(sidecarStub, {
    method: 'rollback', rollbackMode: 'apply', target: 'batch:1100', reason: 'strict selector regression',
  }, exec), /apply requires planRevision/)
  assert.equal(received.length, 1)

  await assert.rejects(() => runRequest(sidecarStub, {
    method: 'rollback', rollbackMode: 'apply', target: 'batch:1100', planRevision: 'stale-plan',
    reason: 'strict selector regression',
  }, exec), /changed since preview/)
  assert.equal(received.filter(request => request.dryRun === false).length, 0)
  assert.deepEqual(written, [])

  const applied = await runRequest(sidecarStub, {
    method: 'rollback', rollbackMode: 'apply', target: 'batch:1100', planRevision: 'plan-1100',
    reason: 'strict selector regression',
  }, exec)
  assert.equal(applied.value.status, 'applied')
  assert.equal(received.at(-2).batch, 1100)
  assert.equal(received.at(-2).dryRun, true)
  assert.equal(received.at(-1).batch, 1100)
  assert.equal(received.at(-1).dryRun, false)
  assert.equal(received.at(-1).expectedPlan, 'plan-1100')
  assert.deepEqual(written, [path.resolve(base, 'a.ts')])

  await runRequest(sidecarStub, {
    method: 'rollback', rollbackMode: 'preview', target: 'through:0', reason: 'initial-state preview',
  }, exec)
  assert.equal(received.at(-1).throughBatch, 0)
  assert.equal(received.at(-1).dryRun, true)
})

test('a Team task is revalidated inside the host write lock and previews omit ledger metadata', async () => {
  const agent = { id: 'session-child', session: { header: { id: 'session-child', cwd: base } } }
  const rootAgent = { id: 'session-root', session: { header: { id: 'session-root', cwd: base } } }
  const subagents = { rootOf: () => rootAgent, namesOf: () => ({ self: 'lead/worker', parent: 'lead' }) }
  agent.ctx = rootAgent.ctx = { get: key => key === 'subagents' ? subagents : undefined }
  let currentTask = { id: 'task-9', revision: 1, subject: 'Implement', status: 'in_progress', ownerId: agent.id }
  let reads = 0
  let dispatched = false
  const services = {
    agentTeams: { isEnabled: () => true, listTasks: () => [currentTask], getTask: () => { reads++; return currentTask } },
  }
  const exec = { cwd: base, agent, signal: new AbortController().signal, withNativeWrite: (_files, operation) => {
    currentTask = { ...currentTask, status: 'completed', revision: 2 }
    return operation()
  } }
  const sidecarStub = { async run(request) {
    if (request.method === 'recoveryTargets') return { rendered: '', value: { files: [] } }
    dispatched = true
    return { rendered: '', value: { status: 'ok' } }
  } }
  await assert.rejects(() => runRequest(sidecarStub, { method: 'fileops', action: 'create', path: 'stale.txt', reason: 'stale', teamTaskId: 'task-9' }, exec, services), /in progress/)
  assert.equal(dispatched, false)
  assert.ok(reads >= 2)

  const previewRequests = []
  await runRequest({ async run(request) {
    if (request.method === 'recoveryTargets') return { rendered: '', value: { files: [] } }
    previewRequests.push(request)
    return { rendered: '', value: {} }
  } },
    { path: path.join(base, 'preview.txt'), steps: [], method: 'edit', dryRun: true, reason: 'preview' }, exec, {})
  assert.equal(previewRequests[0].actor, undefined)
  assert.equal(previewRequests[0].dsh, undefined)
})

test('ordinary and pipelined reads use no transaction file and stay responsive on one sidecar', { timeout: 10000 }, async () => {
  const ws = workspace('ordinary-reads')
  const key = hash(ws.root.replaceAll('/', '\\').toLowerCase()).slice(0, 16)
  const store = path.join(process.env.DSH_FORGE_DATA_DIR, 'snapshots', key)
  writeFileSync(path.join(ws.root, 'sample.ts'), 'const value = 1\n')
  for (let n = 0; n < 10; n++) {
    const [single, batch, pipeline] = await Promise.all([
      ws.read({ path: 'sample.ts' }), ws.read({ files: [{ path: 'sample.ts' }] }),
      ws.call('forge_query', { query: 'files("*.ts") | read() | project(path)' }),
    ])
    for (const result of [single, batch, pipeline]) assert.equal(result.value.items[0].path, 'sample.ts')
  }
  assert.equal(ws.counters.locks, 0)
  assert.equal(existsSync(path.join(store, 'transaction.lock')), false)
})

test('a second sidecar never recovers a live batch and concurrent writers have distinct receipts', { timeout: 30000 }, async () => {
  const ws = workspace('live-batch')
  const other = new Sidecar(Sidecar.defaultBinary())
  const root = ws.root
  const key = hash(root.replaceAll('/', '\\').toLowerCase()).slice(0, 16)
  const store = path.join(process.env.DSH_FORGE_DATA_DIR, 'snapshots', key)
  const files = Array.from({ length: 6 }, (_, index) => {
    const file = path.join(root, 'file-' + index + '.txt')
    writeFileSync(file, 'before\n' + 'x'.repeat(index ? 500000 : 1))
    return { path: file, steps: [{ find: 'before', replaceWith: 'after' }] }
  })
  try {
    assert.equal(await other.ping(), true)
    let done = false
    const writing = sidecar.run({ method: 'edit', root, files, reason: 'atomic batch' }).finally(() => { done = true })
    const reading = async () => {
      do {
        const pending = await other.run({ method: 'recoveryTargets', root })
        assert.deepEqual(pending.value.files, [], 'the reader must never offer to roll back the active writer')
        if (!done) await new Promise(resolve => setTimeout(resolve, 1))
      } while (!done)
    }
    const [receipt] = await Promise.all([writing, reading()])
    assert.equal(receipt.value.applied, files.length)
    const read = await runRequest(other, { method: 'read', path: files[0].path }, { cwd: root })
    assert.equal(read.value.items[0].revision, hash('after\nx'))
    const more = await Promise.all([sidecar, other].map((engine, index) => engine.run({
      method: 'fileops', root, action: 'create', path: 'concurrent-' + index, content: 'ok', reason: 'parallel publication',
    })))
    const batches = readFileSync(path.join(store, 'ledger.jsonl'), 'utf8').trim().split('\n').map(line => JSON.parse(line))
    assert.deepEqual(batches.map(b => b.id), [1, 2, 3])
    assert.deepEqual(more.map(r => r.value.batch).sort(), [2, 3])
    assert.equal(batches[0].nodes.length, files.length)
    for (const node of batches[0].nodes) assert.equal(hash(readFileSync(path.join(root, node.file))), node.after)
  } finally { other.dispose() }
})

test('pending transaction targets are authorized and locked before reads recover them', async () => {
  const root = path.join(base, 'pending-recovery')
  mkdirSync(root)
  const target = path.join(root, 'target.txt')
  const sequence = []
  const requests = []
  const sidecarStub = { async run(request) {
    requests.push(request)
    if (request.method === 'recoveryTargets') return { rendered: '', value: { files: [target] } }
    if (request.method === 'fileops' && request.action === 'recover') {
      sequence.push('recover')
      return { rendered: 'recovered', value: { status: 'recovered', files: [target], restored: [target] } }
    }
    if (request.method === 'read') {
      sequence.push('read')
      return { rendered: 'read', value: { items: [], complete: true, total: 0 } }
    }
    throw new Error(`unexpected ${request.method}`)
  } }
  const authorized = []
  const locked = []
  const exec = {
    cwd: root,
    signal: new AbortController().signal,
    authorizeNativePaths: async files => { authorized.push(...files) },
    withNativeWrite: async (files, operation) => { locked.push([...files]); return operation() },
  }

  await runRequest(sidecarStub, { method: 'read', path: 'target.txt' }, exec)
  assert.deepEqual(authorized, [target])
  assert.deepEqual(locked, [[target]])
  assert.deepEqual(sequence, ['recover', 'read'])
  assert.deepEqual(requests.find(request => request.action === 'recover').expectedTargets, [target])
})

test('verification records are revision-bound and stale batches cannot start commands', async () => {
  const ws = workspace('verification')
  const target = path.join(ws.root, 'input.ts')
  writeFileSync(target, 'export const input = 1;')
  await ws.read({ path: 'input.ts' })
  const commit = await ws.call('forge_edit', {files:[{path:'input.ts', steps:[{find:'export const input = 1;',text:'export const input = 2;'}]}],reason:'test verification'})
  const subprocess = testSubprocess()
  const tool = defineForgeTool(createBashTool(resolveBashPath() ?? 'bash',{get:key=>key==='subprocess' ? subprocess : key==='sandboxPolicy'
    ? {resolve:()=>({mode:'danger-full-access',workspaceRoot:ws.root})} : undefined}),ws.guard)
  const run = async (command, selection=['batch:'+commit.value.batch], agent=ws.agent) => (await tool.execute({check:['tap',...selection],command},{agent,signal:new AbortController().signal})).verification
  const receipt=await run("printf 'ok 1 - verified\\n1..1\\n'")
  assert.equal(receipt.status,'passed')
  assert.equal(receipt.archived,true)
  const record=listRecords(verificationStore(ws.root),{batchIds:[commit.value.batch]}).records[0]
  assert.equal(record.id,receipt.recordId)
  assert.equal(record.afterHashes[0].hash,commit.value.files[0].revision)
  assert.equal(applicabilityOf(record,ws.root).effective,'passed')
  await assert.rejects(run('check',undefined,{...ws.agent,id:'other',session:{header:{id:'other',cwd:ws.root}}}),/root session/)
  await assert.rejects(run('check',['../outside.ts']),/workspace/)
  await assert.rejects(run('check',['batch:0']),/positive/)
  await assert.rejects(run('check',[]),/batch/)
  assert.equal((await run('echo changed > input.ts')).status,'stale')
  assert.equal(applicabilityOf(record,ws.root).effective,'stale')
  await assert.rejects(run('stale batch'), /stale/)
  assert.equal(subprocess.launches,2)
})

test('nested Node TAP and batch evidence keep command, test and function scope distinct', async () => {
  const ws = workspace('nested-suite')
  const file = path.join(ws.root,'sum.cjs')
  writeFileSync(file,'exports.total = () => 1;')
  await ws.read({path:'sum.cjs'})
  const {value:{batch}}=await ws.call('forge_edit',{files:[{path:'sum.cjs',steps:[{find:'exports.total = () => 1;',text:'exports.total = () => 2;'}]}],reason:'change sum'})
  const test = path.join(ws.root,'sum.test.cjs')
  writeFileSync(test,"const {describe,it}=require('node:test');describe('nested',()=>{it.skip('x',()=>{});it.skip('y',()=>{})})")
  const bash = createBashTool(resolveBashPath() ?? 'bash',{get:key=>key==='subprocess' ? testSubprocess() : key==='sandboxPolicy'
    ? {resolve:()=>({mode:'danger-full-access',workspaceRoot:ws.root})} : undefined})
  const exec={agent:ws.agent,signal:AbortSignal.timeout(30000)}
  const tool = defineForgeTool(bash, ws.guard)
  const check = () => ledgerList(ws.root).batches[0].check
  const result = await tool.execute({command:'env -u NODE_TEST_CONTEXT node --test --test-reporter=tap sum.test.cjs',check:['tap','batch:'+batch,'sum.test.cjs']},exec)
  assert.equal(result.status,'completed')
  assert.equal(result.verification.status,'not_run',JSON.stringify(result))
  assert.equal(result.verification.skipped,2)
  assert.equal(check().effective,'not_run')
  const fn = defineForgeTool(createVerifyTool(bash),ws.guard)
  const assertion = await fn.execute({kind:'javascript',target:'sum.cjs#total',expectJson:'3',batch},exec)
  assert.equal(assertion.status,'failed')
  assert.match(assertion.limitation,/Other dependencies/)
  const built = await tool.execute({command:'node --check sum.cjs',check:['process','batch:'+batch]},exec)
  assert.equal(built.verification.status,'passed')
  assert.equal(check().kind,'function'); assert.equal(check().effective,'failed')
  assert.deepEqual(check().files,['sum.cjs']); assert.equal(check().checks,3)
  writeFileSync(file,'exports.total = () => 3;')
  assert.equal(check().effective,'stale')
})

test('verification follows transitive JS dependencies, expires on same-size edits and retires stale reruns', async () => {
  const ws = workspace('verify-dependency')
  const put = (name, text) => writeFileSync(path.join(ws.root,name),text)
  const arithmetic = op => {
    put('math.js','exports.combine=(a,b)=>a'+op+'b')
    const fixed = new Date('2024-01-01T00:00:00Z')
    utimesSync(path.join(ws.root,'math.js'),fixed,fixed)
  }
  arithmetic('+')
  put('barrel.cjs',"module.exports=require('./math')")
  put('sum.cjs',"const {combine}=require('./barrel.cjs'); exports.total=()=>combine(0,2)")
  await ws.read({path:'sum.cjs'})
  const {value:{batch}} = await ws.call('forge_edit',{files:[{path:'sum.cjs',steps:[{find:'combine(0,2)',text:'combine(1,2)'}]}],reason:'sum'})
  const bash = createBashTool(resolveBashPath() ?? 'bash',{get:key=>key==='subprocess' ? testSubprocess() : key==='sandboxPolicy'
    ? {resolve:()=>({mode:'danger-full-access',workspaceRoot:ws.root})} : undefined})
  const fn=defineForgeTool(createVerifyTool(bash),ws.guard)
  const exec={agent:ws.agent,signal:AbortSignal.timeout(30000),verificationIndexer:sidecar}
  const run=()=>fn.execute({kind:'javascript',target:'sum.cjs#total',expectJson:'3',batch},exec)
  const check=()=>ledgerList(ws.root).batches[0].check
  const receipt=await run()
  assert.equal(receipt.status,'passed',JSON.stringify(receipt))
  assert.equal(receipt.value,3)
  assert.deepEqual(receipt.files,['sum.cjs','barrel.cjs','math.js'])
  assert.deepEqual(check().dependencyScope,{selected:1,added:2,unresolved:0,limited:false})
  put('unrelated.js','throw Error()')
  assert.equal(check().effective,'passed')
  arithmetic('-')
  assert.equal(check().recorded,'passed')
  assert.equal(check().effective,'stale')
  assert.deepEqual(check().drifted,['math.js'])
  const failed=await run()
  assert.equal(failed.status,'failed')
  assert.equal(failed.value,-1)
  assert.equal(check().effective,'failed')
  put('barrel.cjs',"module.exports=require('./other.js')")
  put('other.js','exports.combine=(a,b)=>a+b')
  assert.equal(check().effective,'stale')
  assert.equal((await run()).status,'passed')
  assert.equal(check().checks,1)
  assert.equal(check().effective,'passed')
  const command = defineForgeTool(bash,ws.guard)
  const changed=await command.execute({command:'echo changed > other.js',check:['process','sum.cjs']},exec)
  assert.equal(changed.verification.status,'stale')
  assert.deepEqual(changed.verification.changed,['other.js'])
  assert.equal(check().effective,'stale')
})

test('verification records missing imports, package boundaries, python siblings and bounded scans', async () => {
  const ws=workspace('verify-scope')
  const put=(name,text)=>writeFileSync(path.join(ws.root,name),text)
  const bash=createBashTool('unused',{get:key=>key==='subprocess' ? testSubprocess() : key==='sandboxPolicy'
    ? {resolve:()=>({mode:'danger-full-access',workspaceRoot:ws.root})} : undefined})
  const fn=defineForgeTool(createVerifyTool(bash),ws.guard)
  const exec={agent:ws.agent,signal:AbortSignal.timeout(30000),verificationIndexer:sidecar}
  const run=(target,kind='javascript')=>fn.execute({kind,target,expectJson:'3'},exec)
  const view=id=>applicabilityOf(listRecords(verificationStore(ws.root),{}).records.find(r=>r.id===id),ws.root)
  put('entry.mjs',"export {total} from './core.mjs'; import './cycle.mjs'; if(false){ import('bare'); import(foo); import('../outside.js') }")
  put('cycle.mjs',"import './entry.mjs'")
  put('core.mjs',"export function total(){return 3}")
  const esm=await run('entry.mjs#total')
  assert.equal(esm.status,'passed',JSON.stringify(esm))
  assert.equal(esm.dependencyScope.added,2)
  assert.equal(esm.dependencyScope.unresolved,3)
  put('optional.cjs',"exports.total=()=>{try{return require('./missing.js').n}catch{return 3}}")
  const optional=await run('optional.cjs#total')
  assert.equal(optional.status,'passed')
  assert.equal(optional.dependencyScope.unresolved,1)
  assert.equal(view(optional.recordId).effective,'passed')
  put('missing.js','exports.n=4')
  assert.equal(view(optional.recordId).effective,'stale')
  mkdirSync(path.join(ws.root,'py'))
  put('py/helper.py','n=3')
  put('py/main.py','from helper import n\ndef total(): return n\n')
  const python=await run('py/main.py#total','python')
  assert.equal(python.status,'passed',JSON.stringify(python))
  assert.deepEqual(python.files,['py/main.py','py/helper.py'])
  put('py/helper.py','n=4')
  assert.equal(view(python.recordId).effective,'stale')
  for (let i=0;i<=10;i++) put('link'+i+'.cjs',i===10?'exports.total=()=>3':"module.exports=require('./link"+(i+1)+".cjs')")
  const deep=await run('link0.cjs#total')
  assert.equal(deep.dependencyScope.limited,true)
  assert.equal(deep.dependencyScope.added,8)
  assert.match(deep.limitation,/Incomplete/)
})

test('verification follows CommonJS directory main, index fallback and missing manifests within host authorization', async () => {
  const ws=workspace('verify-directory-main')
  const put=(file,text)=>writeFileSync(path.join(ws.root,file),text)
  mkdirSync(path.join(ws.root,'calc/lib'),{recursive:true})
  put('entry.cjs',"exports.total=()=>require('./calc').n")
  put('calc/index.js','exports.n=2')
  put('calc/lib/index.js','exports.n=3')
  const manifest='calc/package.json'
  const capture=(extra={})=>captureInputs(ws.root,['entry.cjs'],new Map(),{verificationIndexer:sidecar,...extra})
  const drift=({hashes,missing})=>changedInputs(ws.root,hashes,missing)
  const fallback=await capture()
  assert.deepEqual(fallback.hashes.map(h=>h.file),['entry.cjs','calc/index.js'])
  assert.ok(fallback.missing.includes(manifest))
  assert.deepEqual(await drift(fallback),[])
  put(manifest,'{"main":"./lib"}')
  assert.deepEqual(await drift(fallback),[manifest])
  const main=await capture()
  assert.deepEqual(main.hashes.map(h=>h.file),['entry.cjs',manifest,'calc/lib/index.js'])
  assert.deepEqual(main.scope,{selected:1,added:2,unresolved:0,limited:false})
  put('calc/index.js','exports.n=4')
  assert.deepEqual(await drift(main),[])
  put('calc/lib.js','exports.n=5')
  assert.deepEqual(await drift(main),['calc/lib.js'])
  const denied=await capture({authorizeNativePaths:async ([file])=>{
    if (file.endsWith('package.json')) throw Error('denied')
  }})
  assert.ok(denied.scope.limited)
  assert.ok(!denied.hashes.some(h=>h.file===manifest || h.file.startsWith('calc/lib')))
  put(manifest,'{"main":"../../outside.js"}')
  const blocked=await capture({authorizeNativePaths:async ([file])=>assert.ok(!file.includes('outside.js'))})
  assert.ok(blocked.scope.limited)
  assert.equal(blocked.scope.unresolved,1)
  assert.deepEqual(blocked.hashes.map(h=>h.file),['entry.cjs',manifest])
})

test('real function receipts expire after CommonJS main, Python package or relative child changes', async () => {
  const ws=workspace('verify-package-receipts')
  const put=(file,text)=>writeFileSync(path.join(ws.root,file),text)
  const bash=createBashTool('unused',{get:key=>key==='subprocess' ? testSubprocess() : key==='sandboxPolicy'
    ? {resolve:()=>({mode:'danger-full-access',workspaceRoot:ws.root})} : undefined})
  const fn=defineForgeTool(createVerifyTool(bash),ws.guard)
  const exec={agent:ws.agent,signal:AbortSignal.timeout(30000),verificationIndexer:sidecar}
  const run=(kind,target)=>fn.execute({kind,target,expectJson:'3'},exec)
  const view=id=>applicabilityOf(listRecords(verificationStore(ws.root),{}).records.find(r=>r.id===id),ws.root)
  mkdirSync(path.join(ws.root,'calc'))
  put('entry.cjs',"exports.total=()=>require('./calc').n")
  put('calc/package.json','{"main":"./sum.cjs"}')
  put('calc/sum.cjs','exports.n=3')
  put('calc/sub.cjs','exports.n=-1')
  const js=await run('javascript','entry.cjs#total')
  assert.equal(js.status,'passed',JSON.stringify(js))
  assert.deepEqual(js.files,['entry.cjs','calc/package.json','calc/sum.cjs'])
  assert.equal(view(js.recordId).effective,'passed')
  put('calc/package.json','{"main":"./sub.cjs"}')
  assert.deepEqual(view(js.recordId).drifted,['calc/package.json'])
  assert.equal((await run('javascript','entry.cjs#total')).value,-1)

  mkdirSync(path.join(ws.root,'py/pkg/sub'),{recursive:true})
  put('py/main.py','from pkg.sub import ops as impl\ndef total(): return impl.total()\n')
  put('py/pkg/__init__.py','offset=1')
  put('py/pkg/sub/__init__.py','from . import numbers as nums')
  put('py/pkg/sub/ops.py','from .. import offset\nfrom . import nums\ndef total(): return nums.n + offset\n')
  put('py/pkg/sub/numbers.py','n=2')
  const py=await run('python','py/main.py#total')
  assert.equal(py.status,'passed',JSON.stringify(py))
  assert.deepEqual(py.files,['py/main.py','py/pkg/__init__.py','py/pkg/sub/__init__.py','py/pkg/sub/ops.py','py/pkg/sub/numbers.py'])
  assert.equal(view(py.recordId).effective,'passed')
  put('py/pkg/__init__.py','offset=5')
  assert.deepEqual(view(py.recordId).drifted,['py/pkg/__init__.py'])
  put('py/pkg/__init__.py','offset=1')
  put('py/pkg/sub/numbers.py','n=-2')
  assert.deepEqual(view(py.recordId).drifted,['py/pkg/sub/numbers.py'])
  const rerun=await run('python','py/main.py#total')
  assert.equal(rerun.status,'failed')
  assert.equal(rerun.value,-1)
})

test('dependency evidence respects provider denial, abort, source caps and candidate priority', async () => {
  const ws=workspace('dependency-bounds')
  const put=(file,source)=>writeFileSync(path.join(ws.root,file),source)
  put('entry.ts',"import './dependency.js'; import './omitted.js'; import './large'; import './missing';")
  put('dependency.ts','export const n=1')
  put('omitted.js','export const other=2')
  put('large.ts',' '.repeat(512*1024+1))
  const seen=[]
  const exec={verificationIndexer:sidecar,authorizeNativePaths:async ([file])=>{
    seen.push(file)
    if(file.endsWith('omitted.js')) throw Error('denied')
  }}
  const capture=()=>captureInputs(ws.root,['entry.ts'],new Map(),exec)
  const {scope,hashes,missing}=await capture()
  assert.equal(scope.limited,true)
  assert.equal(scope.unresolved,2)
  assert.deepEqual(hashes.map(row=>row.file),['entry.ts','dependency.ts','large.ts'])
  assert.ok(seen.some(file=>file.endsWith('omitted.js')))
  assert.ok(!missing.includes('omitted.js'))
  assert.deepEqual(await changedInputs(ws.root,hashes,missing,exec),[])
  put('dependency.js','export const n=2')
  assert.deepEqual(await changedInputs(ws.root,hashes,missing,exec),['dependency.js'])
  await assert.rejects(captureInputs(ws.root,['omitted.js'],new Map(),exec),/denied/)
  const controller=new AbortController()
  const aborted={verificationIndexer:sidecar,signal:controller.signal,authorizeNativePaths:async ([file])=>{
    if(file.endsWith('dependency.js')) controller.abort()
  }}
  await assert.rejects(captureInputs(ws.root,['entry.ts'],new Map(),aborted),{name:'AbortError'})
  put('entry.ts',Array.from({length:100},(_,i)=>"import './absent"+i+"'").join('\n'))
  const many=await capture()
  assert.equal(many.scope.limited,true)
  assert.equal(many.missing.length,256)
  const noEngine=await captureInputs(ws.root,['entry.ts'],new Map(),{})
  assert.equal(noEngine.scope.limited,true)
  assert.equal(noEngine.hashes.length,1)
})

test('targeted verification runs JS, CJS, async Python and a real exact Cargo test with revision evidence', async () => {
  const ws = workspace('target-verify')
  const subprocess = testSubprocess()
  const service = createBashTool('unused', {get(key){
    if (key === 'subprocess') return subprocess
    if (key === 'sandboxPolicy') return {resolve:()=>({mode:'danger-full-access',workspaceRoot:ws.root})}
  }})
  const tool = defineForgeTool(createVerifyTool(service),ws.guard)
  const run = args => tool.execute(args,{agent:ws.agent,signal:AbortSignal.timeout(60000)})
  const put = (file, text) => writeFileSync(path.join(ws.root,file),text)
  put('a.mjs', 'export async function sum(a,b) { console.log("message"); return {n:a+b} }')
  put('b.cjs', 'module.exports = (v) => v')
  put('c.js','exports.zero = () => 0')
  put('d.py', 'async def echo(text):\n    return [text, False]\n')
  const args={kind:'javascript', target:'a.mjs#sum', argsJson:'[1,2]'}
  const returned=await run({...args,suite:'',batch:0,files:[],expectJson:null})
  assert.equal(returned.status,'partial')
  assert.equal(returned.returned,true)
  assert.deepEqual(returned.value,{n:3})
  const checked=await run({...args,expectJson:'{"n":3}'})
  assert.equal(checked.status,'passed');assert.equal(checked.archived,true)
  // Forced placeholder suite on JS/Python and argsJson/expectJson on Rust are stripped cleanly.
  assert.equal((await run({...args,expectJson:'{"n":3}',suite:'lib'})).status,'passed')
  const record=listRecords(verificationStore(ws.root),{}).records.find(r=>r.id===checked.recordId)
  assert.equal(record.checks[0].kind,'function')
  assert.equal(record.afterHashes[0].file,'a.mjs')
  assert.equal((await run({...args,expectJson:'null'})).status,'failed')
  assert.equal((await run({...args,target:'a.mjs#missing'})).status,'failed')
  assert.equal((await run({kind:'javascript',target:'b.cjs#default',argsJson:'[null]',expectJson:'null'})).matched,true)
  assert.equal((await run({kind:'javascript',target:'c.js#zero',expectJson:'0'})).matched,true)
  const unicode = "'中文\n $HOME $(unexpanded)"
  const python=await run({kind:'python',target:'d.py#echo',argsJson:JSON.stringify([unicode]),expectJson:JSON.stringify([unicode,false]),suite:'lib'})
  assert.equal(python.status,'passed',JSON.stringify(python))
  put('a.mjs','export function sum() {return 2}')
  assert.equal(applicabilityOf(record,ws.root).effective,'stale')
  const previous=subprocess.launches
  await assert.rejects(run({...args,target:'../outside.js#f'}),/workspace-relative/)
  await assert.rejects(run({...args,command:'not allowed'}),/command/)
  await assert.rejects(run({...args,argsJson:'{}'}),/array/)
  assert.equal(subprocess.launches,previous)
  mkdirSync(path.join(ws.root,'src'))
  put('Cargo.toml','[package]\nname="forge_verify_fixture"\nversion="0.0.1"\nedition="2021"\n[workspace]\n')
  put('src/lib.rs','#[cfg(test)] mod tests { #[test] fn passes() {} #[test] fn passes_longer(){ panic!() } #[test] #[ignore] fn skip() {} }')
  const cargo={kind:'rust',target:'Cargo.toml#tests::passes',files:['src/lib.rs'],suite:'lib'}
  const result=await run(cargo)
  assert.equal(result.status,'passed',JSON.stringify(result))
  assert.equal(result.passed,1)
  assert.equal(result.test,'tests::passes')
  assert.equal((await run({...cargo,argsJson:'[]',expectJson:'null'})).status,'passed')
  assert.equal((await run({...cargo,target:'Cargo.toml#tests::absent'})).status,'not_run')
  assert.equal((await run({...cargo,target:'Cargo.toml#tests::skip'})).status,'not_run')
  assert.equal((await run({...cargo,target:'Cargo.toml#tests::passes_longer'})).status,'failed')
})

test('a successful exit alone, truncated TAP and zero tests are not passing tests', () => {
  const check = (stdout, kind='tap', extra={}) => interpretRun({status:'completed',exitCode:0,stdout,stderr:'',...extra},kind).status
  assert.equal(check('','process'),'passed')
  assert.equal(check(''),'partial')
  assert.equal(check('1..0 # SKIP no tests'),'not_run')
  assert.equal(check('ok 1 - first # SKIP\n1..1'),'not_run')
  assert.equal(check('ok 1\n1..2'),'partial')
  assert.equal(check('not ok 1\n1..1'),'failed')
  assert.equal(check('ok 1\n1..1','tap',{stderrTruncated:true}),'partial')
  assert.equal(check('ok 1\n1..1','tap',{exitCode:1}),'failed')
  assert.equal(check('ok 1\n1..1','tap',{status:'timed_out'}),'partial')
  assert.equal(check('running 0 tests\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out','cargo'),'partial')
  assert.equal(check('running 2 tests\ntest result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out','cargo'),'partial')
  assert.equal(check('    ok 1 # SKIP\n    1..1\nok 1\n1..1'),'partial')
  assert.equal(check('ok 1\n1..1\n# tests 2\n# pass 1\n# fail 0\n# skipped 0'),'partial')
  assert.equal(check('ok 1\n1..1\n# tests 1\n# pass 1'),'partial')
  assert.equal(check('running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out','cargo'),'not_run')
})

test('revision references expire and never transfer across agents, roots, paths or sessions', () => {
  const agent = { session: { header: { id: 'a' } } }
  const issue = () => revisionRefs(agent, base, 0).issue('a.ts', hash('alpha'))
  const ref = issue()
  assert.equal(revisionRefs(agent, base, 1).resolve('./a.ts', ref), hash('alpha'))
  assert.throws(() => revisionRefs(agent, base, 1).resolve('b.ts', ref), /EREV/)
  assert.throws(() => revisionRefs({ ...agent }, base, 1).resolve('a.ts', ref), /EREV/)
  assert.throws(() => revisionRefs(agent, base, 15 * 60_000).resolve('a.ts', ref), /EREV/)
  const next = issue()
  assert.notEqual(next, ref)
  assert.throws(() => revisionRefs(agent, path.join(base, 'other'), 1).resolve('a.ts', next), /EREV/)
  const old = issue()
  agent.session.header.id = 'b'
  assert.throws(() => revisionRefs(agent, base, 1).resolve('a.ts', old), /EREV/)
  const forgotten = issue()
  forgetRevisions(agent)
  assert.throws(() => revisionRefs(agent, base, 1).resolve('a.ts', forgotten), /EREV/)
})

test('short revisions round-trip to the sidecar, preserve bodies and reject source drift', async () => {
  const ws = workspace('revision-refs')
  const file = path.join(ws.root, 'a.ts')
  const body = 'export const a = 1;\n// [revision=' + hash('pretend') + ']\n'
  writeFileSync(file, body)
  writeFileSync(path.join(ws.root, 'b.ts'), body)
  const read = await ws.call('forge_query', { query: 'read(["a.ts","b.ts"])' })
  const refs = [...read.content[0].text.matchAll(/revision=(r[\w-]+\.\w+)/g)].map(m => m[1])
  assert.equal(refs.length, 2)
  assert.notEqual(refs[0], refs[1])
  assert.equal(read.value.items[0].revision, hash(body))
  assert.ok(read.content[0].text.includes(body.trimEnd()))
  const edit = (path, revision) => ws.call('forge_edit', { files: [{ path, revision, steps: [{ find:'export const a = 1;', text:'export const a = 2;' }] }], reason:'rev test' })
  await assert.rejects(edit('b.ts', refs[0]), /EREV/)
  const result = await edit('a.ts', refs[0])
  assert.equal(result.value.written, true)
  assert.equal(readFileSync(file, 'utf8'), body.replace('a = 1', 'a = 2'))
  await assert.rejects(edit('a.ts', refs[0]), /revision|EREV/)
  const query = `stageEdit("b.ts",revision="${refs[1]}",target="export const a = 1;",replace="export const a = 3;")`
  const preview = await ws.call('forge_query', { query })
  assert.ok(preview.content[0].text.includes(preview.value.items[0].capsuleId))
  assert.match(preview.content[0].text, /\+export const a = 3;/)
  assert.ok(preview.content[0].text.length < JSON.stringify(preview.value).length)
  assert.equal(readFileSync(path.join(ws.root, 'b.ts'), 'utf8'), body)
  await ws.call('forge_file', {action:'remove', path:'b.ts',revision:refs[1],reason:'remove temporary file'})
  assert.ok(!existsSync(path.join(ws.root, 'b.ts')))
})

test('forge_edit creates nonempty text once, fences a mixed batch and leaves empty creation to forge_file', async () => {
  const ws = workspace('create-once')
  const file = (path, text) => ({ path, revision: 'absent', steps: [{ target: 'before:1', text }] })
  const edit = (...files) => ws.call('forge_edit', { files, reason: 'Add files' })
  for (const [i, text] of ['one\n', 'one', 'one\ntwo\n', 'one\r\ntwo\r\n'].entries()) {
    const name = `file${i}.txt`, target = path.join(ws.root, name)
    const { value, content, meta } = await edit(file(name, text))
    assert.equal(value.written, true)
    assert.equal(value.batch, i + 1)
    assert.equal(meta.forgeEvidence.committed, true)
    assert.equal(value.files[0].revision, hash(text))
    assert.match(content[0].text, /revision=r[\w-]+\.\w+ \[created\]/)
    await ws.read({ path: name })
    await assert.rejects(edit(file('other.txt', 'new'), file(name, 'overwrite')), /EREV/)
    assert.equal(existsSync(path.join(ws.root, 'other.txt')), false)
    assert.equal(readFileSync(target, 'utf8'), text)
  }
  await assert.rejects(edit(file('empty.txt', '')), /text is required.*forge_file.*file_ops/)
  assert.equal(existsSync(path.join(ws.root, 'empty.txt')), false)
  await ws.call('forge_file', { action: 'create', path: 'empty.txt', content: '', reason: 'Empty file' })
  assert.equal(statSync(path.join(ws.root, 'empty.txt')).size, 0)
})

test('compact reads and literal edits retain numbered source, full revisions, ranges and impact', async () => {
  const ws = workspace('compact-edit')
  const source = '// </content>\nexport const level = 1;\n// [revision=' + hash('source') + ']\n'
  writeFileSync(path.join(ws.root, 'a.ts'), source)
  const read = await ws.call('forge_query', { query: 'read("a.ts:1-3")' })
  const shown = read.content[0].text
  assert.match(shown, /^a\.ts L1-3\/4 \[revision=r/)
  assert.ok(shown.includes('1: // </content>\n2: export const level = 1;\n3: // [revision=' + hash('source') + ']'))
  assert.equal(read.value.items[0].revision, hash(source))
  const revision = shown.match(/revision=(r[\w-]+\.\w+)/)[1]
  const edit = await ws.call('forge_edit', { files: [{ path: 'a.ts', revision, steps: [{ find: 'level = 1', text: 'level = 2' }] }],
    match: 'literal', reason: 'Raise level' })
  assert.match(edit.content[0].text, /written=true.*batch #1/)
  assert.match(edit.content[0].text, /1 replaced L2/)
  assert.match(edit.content[0].text, /impact: export changed a\.ts#level/)
  assert.doesNotMatch(edit.content[0].text, /originalRange|0 skipped/)
  assert.equal(edit.value.reports[0].originalRange.start, 2)
  assert.equal(edit.value.files[0].revision, hash(source.replace('level = 1', 'level = 2')))
})

test('path and search projections keep source scope, zero columns and cursor evidence', async () => {
  const ws = workspace('projection-scope')
  writeFileSync(path.join(ws.root, 'a.txt'), 'needle one\nneedle two\n')
  writeFileSync(path.join(ws.root, 'b.txt'), 'needle three\n')
  const run = query => ws.call('forge_query', { query })
  for (const suffix of ['', ' | project(path)', ' | project(path) | sortBy(path)']) {
    const { value, content } = await run('files("*.txt")' + suffix)
    assert.deepEqual(content[0].text.split('\n'), [...value.items.map(r => r.path), '[2 files · complete]'])
    assert.equal(value.sources[0].totalMatched, 2)
  }
  assert.equal((await run('files("*.txt") | count()')).content[0].text, '2 files · complete')
  const single = await run('search("needle one")')
  assert.match(single.content[0].text, /^a\.txt:1:0 needle one\n\[insensitive complete\]$/)
  assert.equal(single.value.sources[0].mode, 'plain')
  const grouped = await run('search("needle") | groupBy(path)')
  assert.match(grouped.content[0].text, /^count  path\n/)
  assert.match(grouped.content[0].text, /2  a\.txt/)
  const partial = await run('search("needle",limit=1) | project(path,line)')
  assert.equal(partial.value.complete, false)
  assert.ok(partial.content[0].text.includes('nextCursor=' + partial.value.sources[0].nextCursor))
  assert.match(partial.content[0].text, /incomplete/)
  const count = await run('search("needle",limit=1) | count()')
  assert.equal(count.value.items[0].count, 1)
  assert.ok(count.content[0].text.includes(count.value.sources[0].nextCursor))
  assert.match(count.content[0].text, /incomplete/)
  const clipped = await run('files("*.txt") | project(path) | limit(1)')
  assert.match(clipped.content[0].text, /scoped rows=1/)
  const projected = await run('search("needle one",after=1) | project(path,line)')
  assert.match(projected.content[0].text, /project removed.*context/)
})

test('live cwd, native read rendering and aggregate search survive real SDK normalization', async () => {
  const ws = workspace('read')
  writeFileSync(path.join(ws.root, 'sample.ts'), 'export const alpha = 1;\nexport const beta = alpha;\n')
  const first = await ws.read({ path: 'sample.ts' })
  assert.match(first.content[0].text, /<content>/)
  assert.match(first.content[0].text, /revision=r[\w-]+\.\w+/)
  assert.equal(first.value.items[0].revision, hash(readFileSync(path.join(ws.root, 'sample.ts'))))
  assert.equal(first.value.items[0].text.includes('alpha'), true)
  const batch = await ws.read({ files: [{ path: 'sample.ts', startLine: 1, endLine: 1 }] })
  assert.equal(batch.value.items[0].index, 0)
  for (const mode of ['content', 'summary', 'count', 'files_with_matches']) {
    const result = await ws.search({ what: 'content', mode: 'plain', pattern: 'alpha', outputMode: mode })
    assert.ok(result.value.sources[0].totalMatched >= 2)
    const body = result.content[0].text
    assert.match(body, /2 matches in 1 files.*complete/)
    assert.equal(result.value.sources[0].scanComplete, true)
    assert.ok(Buffer.byteLength(body) < Buffer.byteLength(JSON.stringify(result.value)))
    if (mode !== 'summary') assert.ok(body.includes('sample.ts'))
    if (mode === 'content') for (const hit of result.value.items) assert.ok(body.includes(hit.text))
  }
  const name = await ws.search({ what: 'name', pattern: 'sample' })
  assert.equal(name.value.items[0].path, 'sample.ts')
  const padded = await ws.call('forge_query', {
    query: 'search(patterns=["alpha", "beta"], glob="*.ts", outputMode="content")',
    reason: '',
    teamTaskId: '',
  })
  assert.equal(padded.value.items.length, 2)
  const batchPadded = await ws.call('forge_query', {
    query: 'read(["sample.ts"], format="text")',
    reason: null,
    teamTaskId: '',
  })
  const unpadded = await ws.read({ files: [{ path: 'sample.ts' }] })
  assert.deepEqual(batchPadded.value, unpadded.value)
  assert.match(batchPadded.value.items[0].text, /const beta/)
  const next = path.join(ws.root, 'changed'); mkdirSync(next)
  writeFileSync(path.join(next, 'sample.ts'), 'export const newDirectory = true;\n')
  ws.changeDirectory(next)
  assert.match((await ws.read({ path: 'sample.ts' })).content[0].text, /newDirectory/)
})

test('batch read range errors identify the selection and preserve absolute inclusive coordinates', async () => {
  const ws = workspace('read-range-error')
  const bad = 'read(["queue_order.rs:150-235", "queue.rs:1070-290"], format="text")'
  await assert.rejects(ws.call('forge_query', { query: bad }), error => {
    assert.match(error.message, /EPARAM: files\[1\].*queue\.rs.*endLine \(290\).*startLine \(1070\)/)
    assert.match(error.message, /absolute inclusive line numbers/)
    assert.match(error.message, /endLine = startLine \+ N - 1/)
    assert.match(error.message, /offset\/limit do not apply/)
    return true
  })

  // The actual session retry selected 1070-1145, not the swapped or count-derived range.
  const body = Array.from({ length: 1400 }, (_, i) => `line ${i + 1}`).join('\n')
  writeFileSync(path.join(ws.root, 'queue_order.rs'), body)
  writeFileSync(path.join(ws.root, 'queue.rs'), body)
  const result = await ws.call('forge_query', { query: 'read(["queue_order.rs:150-235", "queue.rs:1070-1145"], format="text")' })
  assert.equal(result.value.items.length, 2)
  assert.equal(result.value.items[0].text, body.split('\n').slice(149, 235).join('\n'))
  assert.equal(result.value.items[1].text, body.split('\n').slice(1069, 1145).join('\n'))
  assert.equal(result.value.successComplete, true)
})

test('read → edit → edit and file operations preserve observations, locks and success receipts', async () => {
  const ws = workspace('write')
  const file = path.join(ws.root, 'sample.ts')
  writeFileSync(file, 'export const alpha = 1;\n')
  const read = await ws.read({ path: 'sample.ts' })
  const edited = await ws.call('forge_edit', { files: [{ path: 'sample.ts', revision: read.value.items[0].revision, steps: [{ find: 'export const alpha = 1;', text: 'export const alpha = 2;' }] }], reason: 'first' })
  assert.equal(edited.value.status, 'ok')
  assert.ok(Array.isArray(edited.value.reports))
  assert.match(edited.content[0].text, /batch #/)
  assert.equal(edited.meta.forgeEvidence.committed, true)
  await ws.call('forge_edit', { files: [{ path: 'sample.ts', steps: [{ find: 'alpha = 2', text: 'alpha = 3' }] }], match: 'literal', reason: 'second' })
  assert.match(readFileSync(file, 'utf8'), /alpha = 3/)
  const created = await ws.call('forge_file', { action: 'create', path: 'empty.txt', content: '', reason: 'empty file' })
  assert.equal(created.value.bytes, 0)
  assert.match(created.content[0].text, new RegExp(created.value.revision))
  const moved = await ws.call('forge_file', { action: 'move', path: 'empty.txt', destination: 'moved.txt', revision: created.value.revision, reason: 'move' })
  assert.equal(moved.value.moved, true)
  const removed = await ws.call('forge_file', { action: 'remove', path: 'moved.txt', revision: created.value.revision, reason: 'remove' })
  assert.equal(removed.value.removed, true)
  const recovered = await ws.call('forge_file', { action: 'recover' })
  assert.equal(recovered.value.status, 'clean')
  const codeSource = path.join(ws.root, 'code-source.ts')
  const codeDestination = path.join(ws.root, 'code-destination.ts')
  await ws.call('forge_file', { action: 'create', path: 'code-source.ts', content: 'export function helper() { return 1; }\nexport function stay() {}\n', reason: 'transfer fixture' })
  await ws.call('forge_file', { action: 'create', path: 'code-destination.ts', content: 'export function anchor() {}\n', reason: 'transfer fixture' })
  const transfer = await ws.call('forge_file', {
    action: 'move_code', path: 'code-source.ts', destination: 'code-destination.ts',
    sourceSymbol: 'helper', destinationAnchor: 'afterSymbol:anchor', reason: 'move helper',
  })
  assert.equal(transfer.value.moved, true)
  assert.doesNotMatch(readFileSync(codeSource, 'utf8'), /function helper/)
  assert.match(readFileSync(codeDestination, 'utf8'), /function anchor[\s\S]*function helper/)
  const paddedFile = { action: 'copy_code', path: 'code-source.ts', destination: 'code-destination.ts',
    fromLines: 'L1', destinationAnchor: '', overwrite: false, omitLeadingComment: false,
    indent: 'auto', content: '', sourceSymbol: '', revision: '', destinationRevision: null,
    reason: 'copy at start', teamTaskId: null }
  await assert.rejects(ws.call('forge_file', paddedFile), /destinationAnchor is required/)
  assert.match(readFileSync(codeDestination, 'utf8'), /^export function anchor/)
  await ws.call('forge_file', { ...paddedFile, destinationAnchor: 'after:0' })
  assert.match(readFileSync(codeDestination, 'utf8'), /^export function stay/)
  await assert.rejects(ws.call('forge_file', { action: 'remove', path: 'code-source.ts', overwrite: true }), /overwrite is only valid/)
  assert.ok(ws.counters.locks >= 6)
  assert.ok(ws.counters.intents >= 6)
  assert.ok(ws.counters.observations >= 6)
  assert.equal(ws.counters.activeLocks, 0)
})

test('workspace serialization queues writes to different file targets', async () => {
  const ws = workspace('parallel-writes')
  const results = await Promise.all([
    ws.call('forge_file', { action: 'create', path: 'first.txt', content: 'first', reason: 'parallel write' }),
    ws.call('forge_file', { action: 'create', path: 'second.txt', content: 'second', reason: 'parallel write' }),
  ])
  assert.ok(results.every(result => result.value.status === 'ok'))
  assert.equal(ws.counters.maxActiveLocks, 1)
  assert.equal(ws.counters.activeLocks, 0)
})

test('per-file CAS and ticket confirmation remain one host mutation', async () => {
  const ws = workspace('batch')
  for (const [name, text] of [['a.txt', 'one\n'], ['b.txt', 'two\n'], ['amb.txt', 'same\nsame\n']]) writeFileSync(path.join(ws.root, name), text)
  const read = await ws.read({ files: [{ path: 'a.txt' }, { path: 'b.txt' }, { path: 'amb.txt' }] })
  const rev = new Map(read.value.items.map(item => [item.path, item.revision]))
  await ws.call('forge_edit', { files: ['a.txt', 'b.txt'].map((file, index) => ({ path: file, revision: rev.get(file), steps: [{ find: index ? 'two' : 'one', text: 'changed' }] })), reason: 'batch' })
  const ticket = await ws.call('forge_edit', { files: [{ path: 'amb.txt', steps: [{ find: 'same', text: 'chosen' }] }], reason: 'choice' })
  assert.ok(ticket.value.ticket)
  const done = await ws.call('forge_resolve', { ticket: ticket.value.ticket, choice: '1' })
  assert.equal(done.value.status, 'ok')
  assert.equal(done.meta.forgeEvidence.committed, true)
  assert.equal(readFileSync(path.join(ws.root, 'amb.txt'), 'utf8').match(/chosen/g).length, 1)
})

test('strict-upstream placeholders are normalized before SDK validation', async () => {
  const tool = defineForgeTool({
    name: 'nullable_arguments', description: 'test nullable optional parameters',
    parameters: {
      required: { type: 'string', required: true }, optional: { type: 'string' },
      explicitNull: { type: 'null' },
      mode: { type: 'string', enum: ['read', 'write'] }, emptyText: { type: 'string' },
      nested: { type: 'object', additionalProperties: false, properties: {
        required: { type: 'boolean', required: true }, optional: { type: 'integer' },
      } },
      rows: { type: 'array', items: { type: 'object', additionalProperties: false, properties: {
        id: { type: 'string', required: true }, label: { type: 'string' },
      } } },
    },
    output: {
      schema: { type: 'object', additionalProperties: true },
      render: (_args, value) => [{ type: 'text', text: JSON.stringify(value) }],
    },
    hygiene: { keepEmpty: ['emptyText'] },
    isConcurrencySafe: () => true,
    async execute(args) {
      return Object.fromEntries(Object.entries(args).filter(([, value]) => value !== undefined))
    },
  })
  const input = {
    required: 'keep', optional: null, explicitNull: null, mode: '', emptyText: '',
    nested: { required: true, optional: null },
    rows: [{ id: 'keep', label: null }],
  }
  const exec = { agent: { session: { header: { cwd: base } } }, arguments: input,
    token: Symbol('nullable arguments'), signal: new AbortController().signal }
  assert.equal(tool.isConcurrencySafe(input), true)
  const value = await tool.execute(input, exec)
  const result = sdk.createSuccessResult(exec, tool, value)
  assert.deepEqual(result.value, {
    required: 'keep', explicitNull: null, emptyText: '',
    nested: { required: true }, rows: [{ id: 'keep' }],
  })
  assert.match(result.content[0].text, /"explicitNull":null/)
  await assert.rejects(() => tool.execute({ required: null }, exec), /required/)
})

test('focused text edits preserve nullable options, inline matching and empty deletion', async () => {
  const ws = workspace('focused-text')
  const file = path.join(ws.root, 'sample.ts')
  writeFileSync(file, 'export const one = 1;\nexport const two = 2;\n')
  const read = await ws.read({ path: 'sample.ts' })
  const edited = await ws.call('forge_edit', {
    files: [{ path: 'sample.ts', revision: read.value.items[0].revision, steps: [{ find: 'one = 1', text: 'one = 10' }] }],
    match: 'inline', reason: 'inline regression', dryRun: null, receipt: null, teamTaskId: null, allowSyntaxErrors: null,
  })
  assert.equal(edited.value.status, 'ok')
  assert.equal(edited.meta.forgeEvidence.committed, true)
  assert.equal(edited.meta.forgeEvidence.request.files[0].path, 'sample.ts')
  const deletion = await ws.call('forge_edit', { files: [{ path: 'sample.ts', revision: null,
    steps: [{ find: 'export const two = 2;', text: '' }] }], match: null, reason: 'delete block' })
  assert.equal(deletion.value.status, 'ok')
  assert.equal(readFileSync(file, 'utf8'), 'export const one = 10;\n')
  await ws.call('forge_edit', { files: [{ path: 'sample.ts', steps: [{ find: ' = 10', text: '' }] }], match: 'literal', reason: 'delete substring' })
  assert.equal(readFileSync(file, 'utf8'), 'export const one;\n')
})

test('line edits retain atomic CAS, original coordinates, previews and no-write validation', async () => {
  const ws = workspace('focused-lines')
  for (const file of ['a.txt', 'b.txt']) writeFileSync(path.join(ws.root, file), 'one\ntwo\nthree\nfour\n')
  const read = await ws.read({ files: [{ path: 'a.txt' }, { path: 'b.txt' }] })
  const revision = read.value.items[0].revision
  const files = ['a.txt', 'b.txt'].map(path => ({ path, revision, steps: [
    { target: 'before:1', text: 'header', expect: null },
    { target: 'lines:2-3', text: 'TWO-THREE', expect: 'two' },
    { target: 'before:5', text: 'tail', expect: 'four' },
  ] }))
  const preview = await ws.call('forge_edit', { files, dryRun: true })
  assert.equal(preview.value.status, 'preview')
  assert.equal(preview.value.written, false)
  assert.ok(preview.content[0].text.startsWith('[status=preview written=false]'))
  assert.equal(preview.meta.forgeEvidence.committed, false)
  assert.equal(readFileSync(path.join(ws.root, 'a.txt'), 'utf8'), 'one\ntwo\nthree\nfour\n')
  await assert.rejects(ws.call('forge_edit', { files: [files[0], { ...files[1], revision: '0'.repeat(64) }], reason: 'stale second file' }), /revision/i)
  assert.equal(readFileSync(path.join(ws.root, 'a.txt'), 'utf8'), 'one\ntwo\nthree\nfour\n')
  const edited = await ws.call('forge_edit', { files, reason: 'atomic lines' })
  assert.equal(edited.value.status, 'ok')
  assert.equal(edited.value.written, true)
  assert.ok(edited.content[0].text.startsWith('[status=ok written=true]'))
  assert.equal(edited.meta.forgeEvidence.committed, true)
  for (const file of ['a.txt', 'b.txt']) assert.equal(readFileSync(path.join(ws.root, file), 'utf8'), 'header\none\nTWO-THREE\nfour\ntail\n')
  const before = readFileSync(path.join(ws.root, 'a.txt'))
  for (const target of ['lines:1070-290', 'before:0', 'lines:9007199254740992']) {
    await assert.rejects(ws.call('forge_edit', { files: [{ path: 'a.txt', steps: [{ target, text: '' }] }], reason: 'invalid selector' }), /files\[0\].steps\[0\].target/)
    assert.deepEqual(readFileSync(path.join(ws.root, 'a.txt')), before)
  }
  await ws.call('forge_edit', { files: [{ path: 'a.txt', steps: [{ target: 'lines:1', text: '' }] }], reason: 'remove header' })
  assert.equal(readFileSync(path.join(ws.root, 'a.txt'), 'utf8'), 'one\nTWO-THREE\nfour\ntail\n')
})

test('symbol edits keep explicit operations, syntax protection and mutation evidence', async () => {
  const ws = workspace('focused-symbol')
  const file = path.join(ws.root, 'source.ts'), original = 'export function alpha() {}\n'
  writeFileSync(file, original)
  await ws.read({ path: 'source.ts' })
  const args = { path: 'source.ts', symbol: 'alpha', reason: 'change symbol' }
  await assert.rejects(ws.symbolEdit({ ...args, operation: 'replace', text: '' }), /nonempty text/)
  const invalid = { ...args, operation: 'replace', text: 'export function alpha( {' }
  const protectedEdit = await ws.symbolEdit(invalid)
  assert.match(protectedEdit.value.reason, /syntax error.*source\.ts:1:/)
  assert.equal(readFileSync(file, 'utf8'), original)
  const preview = await ws.symbolEdit({ ...args, operation: 'replace', text: 'export function alpha() { return 1; }', dryRun: true })
  assert.equal(preview.value.status, 'preview')
  assert.equal(readFileSync(file, 'utf8'), original)
  for (const [operation, text] of [['insert_before', 'export const before = 1;'], ['insert_after', 'export const after = 2;'], ['replace', 'export function alpha() { return 3; }']]) {
    const edited = await ws.symbolEdit({ ...args, operation, text })
    assert.equal(edited.value.status, 'ok')
    assert.equal(edited.meta.forgeEvidence.committed, true)
    assert.equal(edited.meta.forgeEvidence.request.symbol, 'alpha')
  }
  const deleted = await ws.symbolEdit({ ...args, operation: 'delete', text: null })
  assert.equal(deleted.value.status, 'ok')
  assert.doesNotMatch(readFileSync(file, 'utf8'), /function alpha/)
  assert.match(readFileSync(file, 'utf8'), /before = 1;[\s\S]*after = 2;/)
  const allow = path.join(ws.root, 'allow.ts')
  writeFileSync(allow, original)
  await ws.read({ path: 'allow.ts' })
  const allowed = await ws.symbolEdit({ ...invalid, path: 'allow.ts', allowSyntaxErrors: true })
  assert.equal(allowed.value.status, 'ok')
  assert.match(readFileSync(allow, 'utf8'), /alpha\( \{/)
})

test('edit failures and ambiguity recovery retain actionable SDK rendering', async () => {
  const ws = workspace('edit-diagnostics')
  const file = path.join(ws.root, 'source.txt')
  const original = 'same\r\nsame\r\nunique tail\r\n'
  writeFileSync(file, original)
  await ws.read({ path: 'source.txt' })
  const failed = await ws.call('forge_edit', { files: [{ path: 'source.txt', steps: [{ find: 'unique tail\n', text: '' }] }], match: 'literal', reason: 'missing literal' })
  assert.equal(failed.value.status, 'error')
  assert.equal(failed.value.written, false)
  assert.equal(failed.value.applied, 0)
  assert.equal(failed.meta.forgeEvidence.committed, false)
  assert.match(failed.content[0].text, /^\[status=error written=false\]/)
  assert.match(failed.content[0].text, /step 0: literal text not found.*line endings/)
  assert.equal(readFileSync(file, 'utf8'), original)

  const duplicate = await ws.call('forge_edit', { files: [{ path: 'source.txt', steps: [{ find: 'same', text: 'changed' }] }], match: 'literal', reason: 'duplicate literal' })
  assert.equal(duplicate.value.status, 'error')
  assert.match(duplicate.content[0].text, /include more surrounding text in find, or use forge_edit replace/)
  assert.equal(readFileSync(file, 'utf8'), original)

  const edit = { files: [{ path: 'source.txt', steps: [{ find: 'same', text: 'changed' }] }], reason: 'resolve ambiguity' }
  const preview = await ws.call('forge_edit', { ...edit, dryRun: true })
  assert.equal(preview.value.status, 'ambiguous')
  assert.equal(preview.value.written, false)
  assert.ok(preview.content[0].text.startsWith('[status=ambiguous written=false]'))
  assert.match(preview.content[0].text, /no ticket was created/)
  assert.doesNotMatch(preview.content[0].text, /resend edit with the ticket/)
  const ticket = await ws.call('forge_edit', edit)
  assert.equal(ticket.value.status, 'ticket')
  assert.equal(ticket.value.written, false)
  assert.ok(ticket.content[0].text.startsWith('[status=ticket written=false]'))
  assert.equal(readFileSync(file, 'utf8'), original)
  assert.match(ticket.content[0].text, /forge_resolve \{ticket: .*choice: "<index>"/)
  const applied = await ws.call('forge_resolve', { ticket: ticket.value.ticket, choice: '0' })
  assert.equal(applied.value.status, 'ok')
  assert.equal(readFileSync(file, 'utf8'), 'changed\r\nsame\r\nunique tail\r\n')
})

test('ledger content, time, node and explicit Todo links stay scoped to immutable session batches', async () => {
  const ws=workspace('history-selectors')
  const query=async query=>(await ws.call('forge_query',{query})).value
  const project=async args=>(await ws.call('forge_project',args)).value
  for (const file of ['a.js','b.js']) writeFileSync(path.join(ws.root,file),'export const a = 0;')
  await ws.read({files:[{path:'a.js'},{path:'b.js'}]})
  const edit=await ws.call('forge_edit',{files:['a.js','b.js'].map((file,i)=>({path:file,steps:[{find:'export const a = 0;',text:'export const a = '+(i+1)+';'}]})), reason:'history test'})
  const id=edit.value.batch
  writeFileSync(path.join(ws.root,'a.js'),'export const a = 99;')
  const history=await ws.call('forge_query',{query:'history(content="a = 1;")'})
  assert.equal(history.value.items[0].batch,id)
  assert.match(history.content[0].text,/#1 .*history test/)
  assert.ok(history.content[0].text.includes(history.value.items[0].actor))
  assert.ok(history.content[0].text.includes(history.value.items[0].dsh.agentName))
  const ts=history.value.items[0].ts
  assert.equal((await query('history(since='+ts+',until='+ts+')')).count,1)
  assert.equal((await query('history(until='+(ts-1)+')')).count,0)
  assert.equal((await query('history(content="a = 99;")')).count,0)
  assert.equal((await query('history(content="a = 1;",pathContains="b.js")')).count,0)
  const node='b'+id+':n1'
  const rows=(await query('diff("'+node+'",view="both")')).items
  assert.ok(rows.length && rows.every(r=>r.node===node && r.path==='b.js'))
  assert.equal((await query('history(node="'+node+'",content="a = 1;")')).count,0)
  await assert.rejects(query('diff("b'+id+':n2")'),/node not found/)
  await project({action:'create',name:'History'})
  const todo=await project({action:'todo',text:'First edit',linkBatch:id,revision:1})
  assert.equal((await query('history(todoId='+todo.todoId+')')).items[0].batch,id)
  await assert.rejects(project({action:'todo',todoId:todo.todoId,linkBatch:id+1,revision:2}),/unavailable/)
  const other = await sidecar.run({method:'history',root:ws.root,rootSessionId:'foreign-session',content:'a = 1;'})
  assert.deepEqual(other.value.items,[])
  await assert.rejects(sidecar.run({method:'history',root:ws.root,rootSessionId:'foreign-session',batch:id,node}),/not found/)
  rmSync(path.join(verificationStore(ws.root).blobsDir,hash('export const a = 1;')+'.gz'))
  const incomplete = await ws.call('forge_query',{query:'history(content="a = 1;")'})
  assert.equal(incomplete.value.complete,false)
  assert.match(incomplete.content[0].text,/history content scan incomplete/)
})

test('governance schema/renderer, rollback plan pinning and symbol endpoints', async () => {
  const ws = workspace('govern')
  writeFileSync(path.join(ws.root, 'source.ts'), 'export function sample() { return 1; }\nsample();\n')
  await ws.read({ path: 'source.ts' })
  await ws.call('forge_edit', { files: [{ path: 'source.ts', steps: [{ find: 'return 1;', text: 'return 2;' }] }], match: 'literal', reason: 'change' })
  const definitions = new Map(createGovernanceTools(sidecar).map(factory => [factory.name, defineForgeTool(factory, ws.guard)]))
  {
    const invoke = (name, args) => definitions.get(name).execute(args, {
      agent: ws.agent, arguments: args, token: Symbol(name), signal: new AbortController().signal,
    })
    const history = definitions.get('forge_history')
    const args = { batch: 0, limit: 0, pathContains: '', keyword: null,
      teamId: '', teamTaskId: '', agentName: '', parentAgentName: '' }
    const exec = { agent: ws.agent, arguments: args, token: Symbol('history'), signal: new AbortController().signal }
    const result = sdk.createSuccessResult(exec, history, await history.execute(args, exec))
    assert.match(result.content[0].text, /change/)
    assert.notEqual(result.content[0].text, JSON.stringify(args))
    assert.ok((await invoke('forge_history', { batch: 1, limit: 0 })).hunks.length > 0)
    const detail = await invoke('forge_history', { batch: 1, view: 'both' })
    assert.equal(detail.symbols[0].change, 'modified')
    assert.equal(detail.symbols[0].qualifiedName, 'sample')
    assert.ok(detail.hunks.length)
    assert.equal(detail.symbols[0].node, 'b1:n0')
    const byBatch = await ws.query('diff', { target: 'b1', view: 'symbols' })
    assert.deepEqual(byBatch.value.items, detail.symbols)
    assert.equal(byBatch.value.sources[0].symbolChanges, 1)
    await assert.rejects(ws.query('diff', { target: 'b1', view: 'wrong' }), /lines, symbols or both/)
    // Under strict-safe normalization, batch-only view is ignored in list mode and list-only limit is ignored in batch mode,
    // while real nonblank filter conflicts with batch are still rejected.
    assert.ok(Array.isArray((await invoke('forge_history', { view: 'both' })).items))
    assert.ok((await invoke('forge_history', { batch: 1, limit: 20 })).hunks.length > 0)
    await assert.rejects(invoke('forge_history', { batch: 1, pathContains: 'source' }), /exclusive with listing parameter pathContains/)
    const preview = await invoke('forge_rollback', {
      rollbackMode: 'preview', target: 'batch:1', reason: 'change', path: 'source.ts',
    })
    assert.equal(preview.status, 'plan')
    assert.ok(preview.planRevision)
    const shownPlan = /\[planRevision=([a-f0-9]{64})\]/.exec(preview.rendered)?.[1]
    assert.equal(shownPlan, preview.planRevision)
    assert.match(preview.rendered, /rollbackMode=apply/)
    assert.doesNotMatch(preview.rendered, /dryRun: false/)
    await assert.rejects(invoke('forge_rollback', {
      rollbackMode: 'apply', target: 'batch:1', reason: 'missing preview revision',
    }), error => {
      assert.match(error.message, /^apply requires planRevision/)
      return true
    })
    assert.match(readFileSync(path.join(ws.root, 'source.ts'), 'utf8'), /return 2/)
    assert.equal((await ws.query('graph', { files: [{ path: 'source.ts' }] })).value.items[0].path, 'source.ts')
    assert.equal(definitions.has('forge_project'), false)
    const rollback = definitions.get('forge_rollback')
    assert.equal(rollback.parameters.batch, undefined)
    assert.equal(rollback.parameters.latest, undefined)
    assert.equal(rollback.parameters.throughBatch, undefined)
    assert.equal(rollback.parameters.dryRun, undefined)
    assert.equal(rollback.parameters.node, undefined)
    assert.equal(rollback.parameters.version, undefined)

    const strictPreviewArgs = {
      rollbackMode: 'preview', target: 'batch:1', planRevision: null,
      reason: 'strict nullable rollback arguments', path: null, teamTaskId: null,
    }
    const strictPreviewExec = {
      agent: ws.agent, arguments: strictPreviewArgs, token: Symbol('strict-rollback-preview'),
      signal: new AbortController().signal,
    }
    const strictPreview = await rollback.execute(strictPreviewArgs, strictPreviewExec)
    assert.equal(strictPreview.status, 'plan')
    assert.ok(strictPreview.planRevision)

    const applyArgs = {
      rollbackMode: 'apply', target: 'batch:1',
      planRevision: /\[planRevision=([a-f0-9]{64})\]/.exec(strictPreview.rendered)[1], reason: 'change', path: null, teamTaskId: null,
    }
    const applyExec = {
      agent: ws.agent, arguments: applyArgs, token: Symbol('rollback-apply'),
      signal: new AbortController().signal,
    }
    const rolled = await rollback.execute(applyArgs, applyExec)
    assert.equal(rolled.status, 'applied')
    assert.match(readFileSync(path.join(ws.root, 'source.ts'), 'utf8'), /return 1/)
    for (const view of ['outline', 'definitions', 'references']) {
      const op = { outline: 'outline', definitions: 'symbols', references: 'refs' }[view]
      const result = await ws.query(op, { path: 'source.ts', ...(op === 'outline' ? {} : { name: 'sample' }), cursor: null })
      assert.ok(result.value.sources[0].total > 0)
      if (view === 'references') {
        assert.equal(result.value.items[0].kind, 'declaration')
        assert.equal(result.value.sources[0].semanticComplete,false)
      }
    }
  }
})

test('search totals count past display caps and expose incomplete scans through the SDK', async () => {
  const ws = workspace('search-counts')
  writeFileSync(path.join(ws.root, 'counts.txt'), 'needle\n'.repeat(2001))
  for (const outputMode of ['summary', 'count']) {
    const result = await ws.search({ what: 'content', mode: 'plain', path: 'counts.txt', pattern: 'needle', outputMode })
    assert.equal(result.value.sources[0].totalMatched, 2001)
    assert.equal(result.value.sources[0].matchedTotal, 2001)
    assert.equal(result.value.sources[0].scanComplete, true)
    if (outputMode === 'count') assert.equal(result.value.items[0].count, 2001)
  }
  writeFileSync(path.join(ws.root, 'bad.txt'), Buffer.from([0xff, 0xfe, 0x61]))
  const incomplete = await ws.search({ what: 'content', mode: 'plain', pattern: 'needle', outputMode: 'summary' })
  assert.equal(incomplete.value.sources[0].scanComplete, false)
  assert.equal(incomplete.value.sources[0].matchedObserved, 2001)
  assert.equal(incomplete.value.sources[0].matchedTotal, undefined)
  assert.ok(Object.values(incomplete.value.sources[0].skipReasons).some(value => value > 0))
  assert.match(incomplete.content[0].text, /at least 2001 matches.*scan incomplete.*skipped=/)
})

test('binary reads enforce the supplied revision against the inspected bytes', async () => {
  const ws = workspace('binary-guard')
  const bytes = Buffer.from([0, 97, 115, 109, 1, 0, 0, 0])
  writeFileSync(path.join(ws.root, 'sample.wasm'), bytes)
  const args = { path: 'sample.wasm', format: 'binary' }
  const read = await ws.read({ ...args, revision: hash(bytes) })
  assert.equal(read.value.revision, hash(bytes))
  await assert.rejects(ws.read({ ...args, revision: '0'.repeat(64) }), /EREV/)
  await assert.rejects(ws.read({ ...args, revision: 'invalid' }), /EPARAM/)
})

test('resolve uses the issuing Team task when multiple tasks are active', async () => {
  const ws = workspace('team-resolve')
  const tasks = ['one', 'two'].map(id => ({ id, ownerId: ws.agent.id, subject: id, revision: 1, status: 'in_progress' }))
  const team = { isEnabled: () => true, listTasks: () => tasks, getTask: (_, id) => tasks.find(task => task.id === id) }
  const get = ws.agent.ctx.get
  ws.agent.ctx.get = key => key === 'agentTeams' ? team : get(key)
  const file = path.join(ws.root, 'dup.txt')
  writeFileSync(file, 'dup\ndup\n')
  await ws.read({ path: 'dup.txt' })
  const issued = await ws.call('forge_edit', { files: [{ path: 'dup.txt', steps: [{ find: 'dup', text: 'chosen' }] }],
    teamTaskId: 'one', reason: 'select one occurrence' })
  assert.equal(issued.value.status, 'ticket')
  const args = { ticket: issued.value.ticket, choice: '0' }
  await assert.rejects(ws.call('forge_resolve', args), /teamTaskId/)
  await assert.rejects(ws.call('forge_resolve', { ...args, teamTaskId: 'two' }), /ticket/i)
  await ws.call('forge_resolve', { ...args, teamTaskId: 'one' })
  assert.equal(readFileSync(file, 'utf8'), 'chosen\ndup\n')
})

test('streaming reads, mixed batches and binary revisions survive the real SDK', async () => {
  const ws = workspace('streaming')
  const large = 'abcdefghi\n'.repeat(950000)
  writeFileSync(path.join(ws.root, 'large.txt'), large)
  const result = await ws.read({ path: 'large.txt', limit: 1 })
  assert.equal(result.value.items[0].revision, hash(large))
  assert.match(result.content[0].text, /1: abcdefghi/)
  assert.equal(result.value.complete, true)
  assert.equal(result.value.eof, false)
  assert.equal(result.value.nextOffset, undefined)
  writeFileSync(path.join(ws.root, 'small.txt'), 'small\r\nvalue\n')
  const before = ws.counters.observations
  const batch = await ws.read({ files: [{ path: 'small.txt' }, { path: 'missing.txt' }] })
  assert.equal(batch.value.items.length, 2)
  assert.match(batch.value.items[0].text, /small/)
  assert.equal(batch.value.items[1].error.code, 'EIO')
  assert.equal(batch.value.complete, false)
  assert.equal(batch.value.pageComplete, true)
  assert.equal(batch.value.nextCursor, undefined)
  assert.match(batch.content[0].text, /^\[batch deliveredThisPage=1, failed=1, more=false/)
  assert.equal(batch.value.successComplete, false)
  assert.equal(batch.value.failed, 1)
  assert.equal(ws.counters.observations - before, 1)
  writeFileSync(path.join(ws.root, 'paged.txt'), 'x'.repeat(80_000))
  let page = await ws.read({ files: [{ path: 'paged.txt' }, { path: 'recovered.txt' }] })
  assert.equal(typeof page.value.nextCursor, 'string')
  writeFileSync(path.join(ws.root, 'recovered.txt'), 'recovered value')
  while (page.value.nextCursor) page = await ws.read({ cursor: page.value.nextCursor })
  assert.ok(page.value.items.some(item => item.text === 'recovered value'))
  await ws.call('forge_edit', { files: [{ path: 'recovered.txt', steps: [{ find: 'recovered', text: 'edited' }] }], match: 'literal', reason: 'read continuation preserves host observation' })
  assert.equal(readFileSync(path.join(ws.root, 'recovered.txt'), 'utf8'), 'edited value')
  const bytes = Buffer.from([0, 1, 0xff, 0x80])
  writeFileSync(path.join(ws.root, 'raw.bin'), bytes)
  const hex = await ws.read({ path: 'raw.bin', format: 'hex', limit: 1 })
  assert.equal(hex.value.items[0].revision, hash(bytes))
  assert.equal(hex.value.items[0].view, 'hex')
  assert.match(hex.content[0].text.toLowerCase(), /00 01 ff 80/)
  const moved = await ws.call('forge_file', { action: 'move', path: 'raw.bin', destination: 'moved.bin', revision: hex.value.items[0].revision, reason: 'binary revision round trip' })
  assert.equal(moved.value.moved, true)
  assert.deepEqual(readFileSync(path.join(ws.root, 'moved.bin')), bytes)
})

test('document formats auto-detect and preserve structured values through the SDK', async () => {
  const ws = workspace('documents')
  const csv = Buffer.from('\ufeffname,note\r\n绫织,"a,b\nsecond line"\r\n', 'utf16le')
  writeFileSync(path.join(ws.root, 'sample.csv'), csv)
  const table = await ws.read({ path: 'sample.csv', options: { encoding: 'utf-16le' } })
  assert.equal(table.value.format, 'csv')
  assert.equal(table.value.revision, hash(csv))
  assert.deepEqual(table.value.columns, ['name', 'note'])
  assert.deepEqual(table.value.items[0].cells, ['绫织', 'a,b\nsecond line'])
  const padded = await ws.call('forge_query', { query: 'read("sample.csv", format="auto", encoding="auto", headerMode="first-row-header")', reason: '', teamTaskId: '' })
  assert.equal(padded.value.encoding, 'utf-16le')
  assert.deepEqual(padded.value.columns, ['name', 'note'])
  const noHeader = await ws.read({ path: 'sample.csv', options: { headerMode: 'no-header' } })
  assert.deepEqual(noHeader.value.items[0].cells, ['name', 'note'])
  await assert.rejects(ws.read({ path: 'sample.csv', format: 'text', options: { headerMode: 'no-header' } }), /CSV\/TSV/)
  writeFileSync(path.join(ws.root, 'sample.tsv'), 'name\tvalue\none\ttwo\n')
  const tsv = await ws.read({ path: 'sample.tsv' })
  assert.deepEqual(tsv.value.items[0].cells, ['one', 'two'])
  const raw = await ws.read({ path: 'sample.tsv', format: 'text', limit: 1 })
  assert.match(raw.value.items[0].text, /name\tvalue/)
  writeFileSync(path.join(ws.root, 'sample.docx'), docxFixture())
  const word = await ws.read({ path: 'sample.docx' })
  assert.equal(word.value.format, 'docx')
  assert.match(word.value.items.map(item => item.text).join('\n'), /绫织 & Forge/)
  assert.ok(word.value.items.some(item => item.text.includes('Cell value') && Number.isInteger(item.table)))
  writeFileSync(path.join(ws.root, 'sample.pdf'), pdfFixture())
  const pdf = await ws.read({ path: 'sample.pdf' })
  assert.equal(pdf.value.format, 'pdf')
  assert.match(pdf.value.items[0].text, /Hello Forge PDF/)
  assert.equal(pdf.value.items[0].page, 1)
  const longCell = '甲"\\'.repeat(12000)
  writeFileSync(path.join(ws.root, 'long.csv'), `"${longCell.replaceAll('"', '""')}"\n`)
  let request = { path: 'long.csv', options: { headerMode: 'no-header' } }, fragments = '', pages = 0
  for (;;) {
    const page = await ws.read(request)
    assert.equal(page.value.items[0].recordEncoding, 'json')
    fragments += page.value.items[0].text
    assert.ok(++pages < 10)
    if (page.value.complete) break
    request = { ...request, offset: page.value.nextOffset, options: { ...request.options, revision: page.value.revision, charOffset: page.value.nextCharOffset ?? 0 } }
  }
  assert.deepEqual(JSON.parse(fragments).cells, [longCell])
  assert.ok(pages > 1)
})

test('stat and binary copy preserve the read/write boundary and CAS through the SDK', async () => {
  const ws = workspace('stat-copy')
  const bytes = Buffer.from([0, 0xff, 1, 2])
  writeFileSync(path.join(ws.root, 'source.bin'), bytes)
  const state = await ws.call('forge_file', { action: 'stat', path: 'source.bin' })
  assert.equal(state.value.revision, hash(bytes))
  assert.equal(state.value.bytes, 4)
  assert.equal(state.value.exists, true)
  assert.equal(ws.counters.intents, 0)
  assert.equal(ws.counters.locks, 0)
  const missing = await ws.call('forge_file', { action: 'stat', path: 'missing.bin' })
  assert.equal(missing.value.revision, 'absent')
  const copy = await ws.call('forge_file', { action: 'copy', path: 'source.bin', destination: 'copy.bin', revision: state.value.revision, reason: 'copy fixture' })
  assert.equal(copy.value.copied, true)
  assert.equal(copy.meta.forgeEvidence.committed, true)
  assert.deepEqual(readFileSync(path.join(ws.root, 'copy.bin')), bytes)
  assert.equal(ws.counters.intents, 1, 'only destination needs write intent')
  await assert.rejects(ws.call('forge_file', { action: 'copy', path: 'source.bin', destination: 'copy.bin', revision: state.value.revision, reason: 'no clobber' }), /destination exists/)
  assert.deepEqual(readFileSync(path.join(ws.root, 'copy.bin')), bytes)
})

test('preview is read-only and directory replacement observes its own pinned inputs', async () => {
  const ws = workspace('preview')
  writeFileSync(path.join(ws.root, 'source.ts'), 'export const answer = 1;\n')
  const preview = await ws.call('forge_edit', { files: [{ path: 'source.ts', steps: [{ find: 'answer = 1', text: 'answer = 2' }] }], match: 'literal', dryRun: true })
  assert.equal(preview.value.status, 'preview')
  assert.equal(preview.meta.forgeEvidence.committed, false)
  assert.equal(preview.value.applied, 0)
  assert.equal(preview.value.wouldApply, 1)
  assert.match(readFileSync(path.join(ws.root, 'source.ts'), 'utf8'), /answer = 1/)
  assert.equal(ws.counters.intents, 0)
  assert.equal(ws.counters.locks, 0)
  assert.deepEqual((await sidecar.run({ method: 'history', root: ws.root, rootSessionId: ws.agent.session.header.id })).value.items, [])
  writeFileSync(path.join(ws.root, 'a.txt'), 'old old\r\n')
  writeFileSync(path.join(ws.root, 'b.txt'), 'old\n')
  await assert.rejects(ws.call('forge_edit', { replace: { pattern: 'old', replacement: 'new', path: '' } }), /replace.path is required/)
  const changed = await ws.call('forge_edit', { replace: { path: '.', pattern: 'old', replacement: 'new', glob: ['*.txt'],
    maxReplacements: 0 }, reason: 'replace literal throughout scope' })
  assert.equal(changed.value.matched, 3)
  assert.equal(changed.value.filesMatched, 2)
  assert.equal(changed.meta.forgeEvidence.committed, true)
  assert.equal(readFileSync(path.join(ws.root, 'a.txt'), 'utf8'), 'new new\r\n')
  assert.equal(readFileSync(path.join(ws.root, 'b.txt'), 'utf8'), 'new\n')
  assert.equal(ws.counters.activeLocks, 0)
})

test('multiline search has exact coordinates and stable aggregate/cursor counts', async () => {
  const ws = workspace('multiline')
  writeFileSync(path.join(ws.root, 'sample.txt'), 'alpha\nbeta\nalpha\nbeta')
  const args = { what: 'content', path: 'sample.txt', mode: 'regex', pattern: 'alpha\\nbeta', options: { multiline: true } }
  const summary = await ws.search({ ...args, outputMode: 'summary' })
  assert.equal(summary.value.sources[0].matchedTotal, 2)
  const first = await ws.search({ ...args, limit: 1 })
  assert.equal(first.value.items[0].line, 1)
  assert.equal(first.value.items[0].endLine, 2)
  assert.equal(first.value.items[0].endCol, 4)
  const next = await ws.search({ ...args, limit: 1, cursor: first.value.sources[0].nextCursor })
  assert.equal(next.value.items[0].line, 3)
  assert.equal(next.value.sources[0].totalMatched, 2)
  assert.equal(next.value.sources[0].pageComplete, true)
})

test('Native read dedup wraps fresh sidecar execution without replacing its value', async () => {
  const ws = workspace('read-dedup-integration'), listeners = new Map()
  ws.agent.session.id = 'read-dedup-integration'
  ws.agent.session.surface = { contentGeneration: 0 }
  const projection = createReadDedup({ on: (name, listener) => { listeners.set(name, listener); return () => listeners.delete(name) } })
  const definition = projection.wrap(defineForgeTool(createQueryTool(sidecar, { workdirOf }), ws.guard))
  sdk.contentFinalizers = new WeakMap()
  const args = { query: 'read("source.txt")', reason: '', teamTaskId: '' }
  writeFileSync(path.join(ws.root, 'source.txt'), 'line of repeated evidence\n'.repeat(100))
  async function read(callId) {
    const exec = { name: 'forge_query', callId, agent: ws.agent, arguments: args, token: Symbol(callId), signal: new AbortController().signal }
    const value = await definition.execute(args, exec)
    const original = sdk.createSuccessResult(exec, definition, value)
    sdk.contentFinalizers.set(exec, definition.finalizeContent)
    const result = sdk.applyFinalContent(exec, original)
    listeners.get('internal/dispatch')('emit', 'tools/result', [exec, result])
    return { exec, result, original }
  }
  try {
    const first = await read('first-read')
    const message = { id: 'first-message', role: 'tool', toolCallId: 'first-read', source: { kind: 'tool', callId: 'first-read' }, content: first.result.content, isError: false }
    listeners.get('internal/dispatch')('emit', 'session/event', [ws.agent.session, { type: 'tool/result', data: { message } }])
    const request = { sessionId: ws.agent.session.id, signal: new AbortController().signal, messages: [
      { role: 'assistant', source: { kind: 'model' }, content: [{ type: 'tool-call', id: 'first-read', name: 'forge_query', arguments: JSON.stringify(args) }] }, message,
    ] }
    for await (const _ of listeners.get('llm/stream')(request, async function* () { yield { type: 'finish', reason: { kind: 'tool-calls' } } })) {}
    const observed = ws.counters.observations
    const repeated = await read('second-read')
    assert.match(repeated.result.content[0].text, /Unchanged read/)
    assert.ok(repeated.result.content[0].text.length < first.result.content[0].text.length)
    assert.deepEqual(repeated.result.value, first.result.value)
    assert.equal(repeated.result.value, repeated.original.value)
    assert.equal(ws.counters.observations, observed + 1, 'fresh file I/O/observation still runs')
    assert.match(repeated.result.value.items[0].text, /line of repeated evidence/)
    writeFileSync(path.join(ws.root, 'source.txt'), 'changed content\n')
    assert.match((await read('third-read')).result.content[0].text, /changed content/)
  } finally { projection.dispose() }
})

test('sidecar exit restarts on next request; pre-aborted calls never dispatch', async () => {
  assert.equal(await sidecar.ping(), true)
  const previous = sidecar.child
  const exit = once(previous, 'exit'); previous.kill(); await exit
  assert.equal(await sidecar.ping(), true)
  assert.notEqual(sidecar.child, previous)
  const signal = AbortSignal.abort()
  await assert.rejects(sidecar.call({ method: 'read', root: base, path: 'absent' }, signal), { name: 'AbortError' })
  assert.equal(sidecar.pending.size, 0)
})


test('Query and scoped edits use real SDK validation, observation, capsule commit and syntax gates', async () => {
  const ws = workspace('query-scoped')
  const file = path.join(ws.root, 'scope.ts')
  const before = 'function alpha() {\n  return 1;\n}\n// beta\nfunction beta() {\n  return 1;\n}\n'
  writeFileSync(file, before)
  const result = await ws.call('forge_query', {
    query: 'unit("scope.ts#beta", snippet=0) | project(name, startLine)',
  })
  assert.equal(result.value.items[0].name, 'beta')
  const preview = await ws.call('forge_edit', { files: [{ path: 'scope.ts', steps: [
    { symbol: 'beta', find: 'return 1;', text: 'return 2;' },
  ] }] })
  assert.equal(preview.value.status, 'staged')
  assert.equal(preview.value.written, false)
  assert.equal(preview.value.dryRun, false)
  assert.equal(preview.meta.forgeEvidence.committed, false)
  assert.match(preview.content[0].text, /^\[status=staged written=false\].*expires in 15 minutes/)
  assert.doesNotMatch(preview.content[0].text + preview.value.notes.join(' '), /nothing written or recorded|known state changed|Read-only preview/i)
  assert.equal(readFileSync(file, 'utf8'), before)
  const commit = { capsuleId: preview.value.capsuleId, reason: 'edit beta only' }
  const done = await ws.call('forge_edit', commit)
  assert.equal(done.value.status, 'ok')
  assert.equal(done.value.written, true)
  assert.match(done.content[0].text, /^\[status=ok written=true\]/)
  assert.equal(done.content[0].text.match(/\[status=/g).length, 1)
  assert.equal(readFileSync(file, 'utf8'), before.replace(/1;\n}\n$/, '2;\n}\n'))
  await assert.rejects(ws.call('forge_edit', commit))
  const anchored = await ws.call('forge_edit', { files: [{ path: 'scope.ts', steps: [
    { target: 'before:symbol:beta', text: '// before' },
    { target: 'after:symbol:beta', text: '// after' },
  ] }], reason: 'use symbol anchors' })
  assert.equal(anchored.value.status, 'ok')
  assert.match(readFileSync(file, 'utf8'), /\/\/ before\n\/\/ beta\nfunction beta[\s\S]+\/\/ after\n$/)
  assert.equal(ws.counters.intents, 2)
})

test('project diagnostics use archived bytes, count repeated findings and fail open on timeout', async () => {
  const old={line:1,column:2,rule:'no-undef',message:'x is not defined',severity:'error'}
  const second={...old,line:5}
  assert.deepEqual(introducedIssues([old],[{...old,line:3},second]),[second])
  let calls=0
  const ws=workspace('project-timeout',async (_argv,stdin,timeout)=>{
    calls++
    assert.ok(timeout>0 && timeout<=15_000)
    assert.equal(ws.counters.activeLocks,0)
    const [job]=JSON.parse(stdin)
    if (job.before) { assert.equal(job.before,'const a = 1'); assert.equal(job.after,'const a = x') }
    return {status:'timed_out',exitCode:-1}
  })
  writeFileSync(path.join(ws.root,'a.js'),'const a = 1')
  await ws.read({path:'a.js'})
  const preview=await ws.call('forge_edit',{files:[{path:'a.js',steps:[{find:'const a = 1',text:'const a = x'}]}]})
  assert.equal(calls,0)
  const done=await ws.call('forge_edit',{capsuleId:preview.value.capsuleId,reason:'test advisory timeout'})
  assert.equal(done.value.written,true)
  assert.match(done.content[0].text,/timed_out/)
  const inspect=await ws.call('forge_query',{query:'diagnostics("a.js")'})
  assert.equal(inspect.value.complete,false)
  assert.equal(inspect.value.items[0].status,'incomplete')
  assert.equal(calls,2)
})

test('direct stageEdit reports bounded diagnostics after unlocking and preserves incomplete evidence', async () => {
  const issue = {line:1,column:10,rule:'no-undef',severity:'error',message:'not declared'}
  const jobs = []
  const ws = workspace('direct-project-check', async (_argv, stdin) => {
    jobs.push({lockCount:ws.counters.activeLocks, job:JSON.parse(stdin)[0]})
    const after = Array.from({length:15}, (_,i) => ({...issue,line:i+1}))
    return {status:'completed',exitCode:0,stdout:JSON.stringify([{before:[],after}])}
  })
  writeFileSync(path.join(ws.root,'a.js'),'const a = 1;')
  const query = 'stageEdit("a.js",target="const a = 1;",replace="const a = missing;")'
  const preview = await ws.call('forge_query',{query})
  assert.ok(preview.value.sources.at(-1).capsuleId)
  assert.equal(jobs.length,0)
  const done = await ws.call('forge_query',{query,reason:'direct diagnostics'})
  assert.deepEqual(jobs,[{lockCount:0,job:{path:'a.js',tool:'eslint',before:'const a = 1;',after:'const a = missing;'}}])
  assert.equal(done.value.items[0].written,true)
  assert.equal(done.value.items[0].diagnostics.length,12)
  assert.match(done.content[0].text,/incomplete: showing 12\/15 issues/)
  assert.match(done.content[0].text,/no-undef/)
  // Direct stageEdit JSON rendering must stay valid JSON (no raw text appended after closing brace).
  const parsedDone = JSON.parse(done.content[0].text)
  assert.equal(parsedDone.items[0].diagnostics.length, 12)
  assert.ok(parsedDone.items[0].notes.some(n => /incomplete: showing 12\/15 issues/.test(n)))
  const inspect = await ws.call('forge_query',{query:'diagnostics("a.js")'})
  assert.equal(inspect.value.items[0].truncated,true)
  assert.equal(inspect.value.items[0].status,'failed')
  assert.equal(inspect.value.complete,false)
  assert.equal(inspect.value.sources[0].scanComplete,false)
  // Prior Rust diagnostic notes on diagnostics() must be preserved, not overwritten.
  const diagHook = createProjectDiagnostics(ws.root, async () => ({ status: 'completed', exitCode: 0, stdout: JSON.stringify([{ before: [], after: [] }]) }))
  const synthetic = {
    rendered: '',
    value: {
      items: [{ path: 'a.js', revision: hash('const a = missing;'), status: 'passed', issues: [] }],
      complete: true,
      sources: [{ op: 'diagnostics', scanComplete: true }],
      notes: ['Syntax only. JSON stops at the first error.', 'prior rust diagnostic note'],
    },
  }
  await diagHook({ method: 'query', steps: [{ op: 'diagnostics', args: { path: 'a.js' } }] }, synthetic, { cwd: ws.root, agent: ws.agent })
  assert.ok(synthetic.value.notes.includes('prior rust diagnostic note'))
  assert.ok(synthetic.value.notes.includes('Syntax plus project tools on marked rows. JSON stops at the first error.'))
  assert.deepEqual(JSON.parse(synthetic.rendered), synthetic.value)
  // Edits to unsupported file types return early without invoking linters.
  writeFileSync(path.join(ws.root,'notes.txt'),'before\n')
  await ws.read({path:'notes.txt'})
  const beforeJobs = jobs.length
  const txtEdit = await ws.call('forge_edit',{files:[{path:'notes.txt',steps:[{find:'before',text:'after'}]}],reason:'edit unsupported'})
  assert.equal(txtEdit.value.written,true)
  assert.equal(jobs.length,beforeJobs)
})

test('project Python diagnostics run through DSH, cache identical checks and reject stale results', async () => {
  const subprocess=testSubprocess()
  const bash=createBashTool('unused',{get:key=>key==='subprocess'?subprocess:key==='sandboxPolicy'?
    {resolve:()=>({mode:'danger-full-access',workspaceRoot:ws.root})}:undefined})
  const ws=workspace('project-python',bash.runProgram)
  const source=path.join(ws.root,'main.py')
  writeFileSync(source,'return 3')
  const inspect=async()=> (await ws.call('forge_query',{query:'diagnostics("main.py")'})).value.items[0]
  const issue=await inspect()
  assert.ok(issue.issues.some(i=>i.tool==='python' && i.rule==='SyntaxError'),JSON.stringify(issue))
  assert.deepEqual(await inspect(),issue)
  assert.equal(subprocess.launches,1)
  writeFileSync(source,'x = 3')
  assert.equal((await inspect()).status,'passed')
  assert.equal(subprocess.launches,2)
})

test('installed ESLint and Stylelint compare project snapshots and surface new issues', {skip:!process.env.FORGE_TEST_LINTERS}, async () => {
  const bash=createBashTool('unused',{get:key=>key==='subprocess'?testSubprocess():key==='sandboxPolicy'?
    {resolve:()=>({mode:'danger-full-access',workspaceRoot:ws.root})}:undefined})
  const ws=workspace('project-ecosystem',bash.runProgram)
  symlinkSync(process.env.FORGE_TEST_LINTERS,path.join(ws.root,'node_modules'),process.platform==='win32'?'junction':'dir')
  const put=(f,s)=>writeFileSync(path.join(ws.root,f),s)
  put('eslint.config.cjs',"module.exports=[{rules:{'no-undef':'error'}}]")
  put('stylelint.config.cjs',"module.exports={rules:{'property-no-unknown':true}}")
  put('a.js','const a = oldMissing;\nexport function total(x) { return x; }')
  put('a.css','a { color: #abc; }')
  await ws.read({files:[{path:'a.js'},{path:'a.css'}]})
  const edit=await ws.call('forge_edit',{reason:'lint snapshots',files:[
    {path:'a.js',steps:[{find:'export function total(x) { return x; }',text:'export function total(x) { return x + missingValue; }'}]},
    {path:'a.css',steps:[{find:'a { color: #abc; }',text:'a { colooor: #abc; }'}]},
  ]})
  assert.equal(edit.value.written,true)
  assert.match(edit.content[0].text,/no-undef.*missingValue/)
  assert.doesNotMatch(edit.content[0].text,/oldMissing/)
  assert.match(edit.content[0].text,/property-no-unknown/)
  assert.equal(edit.value.diagnostics.length,2)
  const inspect=async()=> (await ws.call('forge_query',{query:'diagnostics("a.js")'})).value.items[0]
  assert.equal((await inspect()).issues.length,2)
  put('eslint.config.cjs',"module.exports=[{rules:{'no-undef':'off'}}]")
  assert.equal((await inspect()).status,'passed')
})

test('JSON and CSS diagnostics block bad plans before publication and preserve allowed warnings', async () => {
  const ws = workspace('format-diagnostics')
  const json = '{"ok":true}', css = '.a { color: red; }'
  const malformed = '{"ok":}', brokenStyle = '.a { color red; }'
  const plan = (path, text) => ({ path, steps: [{ target: 'lines:1', text }] })
  for (const [name, source] of [['a.json',json],['b.css',css],['tsconfig.json','{/*文*/"compilerOptions":{},}'], ['c.txt', 'notes']]) {
    writeFileSync(path.join(ws.root, name), source)
    await ws.read({path:name})
  }
  const checks = async () => (await ws.call('forge_query', { query: 'diagnostics(["a.json","b.css","tsconfig.json","c.txt"])' })).value
  const inspected = await checks()
  assert.deepEqual(inspected.items.map(x => x.status), ['passed','passed','passed','unsupported'])
  assert.equal(inspected.complete,false)
  for (const [name, source, bad] of [['a.json',json,malformed],['b.css',css,brokenStyle]]) {
    for (const args of [{}, {dryRun:true}, {reason:'should fail'}]) {
      const result = await ws.call('forge_edit', {files:[plan(name,bad)], ...args})
      assert.equal(result.value.status,'error')
      assert.equal(result.value.diagnostics[0].path,name)
      assert.equal(result.value.diagnostics[0].line,1)
      assert.equal(result.value.written,false)
      assert.equal(result.value.capsuleId,undefined)
      assert.match(result.content[0].text,/ESYNTAX/)
      assert.equal(readFileSync(path.join(ws.root, name),'utf8'),source)
    }
  }
  await assert.rejects(ws.call('forge_edit', {files:[plan('a.json','{}'),plan('b.css',brokenStyle)],reason:'bad batch'}), /syntax/i)
  assert.equal(readFileSync(path.join(ws.root,'a.json'),'utf8'),json)
  await assert.rejects(ws.call('forge_file', {action:'create',path:'new.json',content:malformed,reason:'bad create'}), /syntax/i)
  assert.ok(!existsSync(path.join(ws.root,'new.json')))
  const allowed = await ws.call('forge_edit',{files:[plan('a.json',malformed)],reason:'test broken fixture',allowSyntaxErrors:true})
  assert.equal(allowed.value.written,true)
  assert.equal(allowed.value.diagnostics[0].introduced,true)
  assert.match(allowed.content[0].text,/syntax error/i)
  const bad = (await checks()).items[0]
  assert.equal(bad.status,'failed')
  assert.equal(bad.revision,hash(readFileSync(path.join(ws.root,'a.json'))))
  assert.equal((await ws.call('forge_edit',{files:[plan('a.json', json)],reason:'repair'})).value.written,true)
})

test('Query read resolves target, path and batch selections inside its workspace', async () => {
  const ws = workspace('query-read-paths')
  mkdirSync(path.join(ws.root, 'nested'))
  writeFileSync(path.join(base, 'outside-query-read.ts'), 'export const outside = true\n')
  const source = 'export function readTarget() { return "inside"; }\n'
  writeFileSync(path.join(ws.root, 'nested', 'source.ts'), source)

  const byTarget = await ws.call('forge_query', { query: 'read("nested/source.ts#readTarget")' })
  assert.match(JSON.stringify(byTarget.value), /inside/)
  assert.equal(byTarget.value.items[0].symbol, 'readTarget')

  const byPath = await ws.call('forge_query', { query: 'read("nested/source.ts", offset=1, limit=1)' })
  assert.match(JSON.stringify(byPath.value), /inside/)

  const batch = await ws.call('forge_query', { query: 'read(["nested/source.ts#readTarget"])' })
  assert.match(JSON.stringify(batch.value), /inside/)

  writeFileSync(path.join(ws.root, 'notes#1.md'), 'line 1\nline 2\nline 3\nline 4\nline 5\n')
  const hashRange = await ws.call('forge_query', { query: 'read(["notes#1.md:2-4"])' })
  assert.equal(hashRange.value.items[0].path, 'notes#1.md')
  assert.equal(hashRange.value.items[0].text, 'line 2\nline 3\nline 4')

  const hashHead = await ws.call('forge_query', { query: 'read(["notes#1.md:head:2"])' })
  assert.equal(hashHead.value.items[0].path, 'notes#1.md')
  assert.equal(hashHead.value.items[0].text, 'line 1\nline 2')

  const hashWhole = await ws.call('forge_query', { query: 'read(["notes#1.md"])' })
  assert.equal(hashWhole.value.items[0].path, 'notes#1.md')
  assert.equal(hashWhole.value.items[0].text, 'line 1\nline 2\nline 3\nline 4\nline 5\n')

  await assert.rejects(ws.call('forge_query', { query: 'read(["notes#1.md:tail:2"])' }), /EPARAM:.*:tail:N.*read\("notes#1\.md:tail:2"\)/)

  await assert.rejects(ws.call('forge_query', { query: 'read("../outside-query-read.ts")' }), /inside the workspace/)
})

test('Vue SFC Query and node edits preserve original template and script positions', async () => {
  const ws = workspace('query-sfc')
  const file = path.join(ws.root, 'Page.vue')
  const source = '<template>\n<div>fake()</div>\n</template>\n<script>\nexport function render() { return 1; }\n</script>\n<script setup lang="ts">\nexport function setupOnly() { return 2; }\n</script>\n'
  writeFileSync(file, source)
  const symbols = await ws.call('forge_query', { query: 'symbols(path="Page.vue", view="outline")' })
  assert.deepEqual(symbols.value.items.map(row => row.name).sort(), ['render', 'setupOnly'])
  assert.equal(symbols.value.items.find(row => row.name === 'render').startLine, 5)

  const reviewed = await ws.call('forge_query', {
    query: 'unit("Page.vue#render") | stageEdit(node="return:0", replace="3")',
  })
  assert.equal(reviewed.value.items[0].status, 'staged')
  assert.equal(readFileSync(file, 'utf8'), source)
  const applied = await ws.call('forge_edit', {
    capsuleId: reviewed.value.items[0].capsuleId,
    reason: 'update Vue component function',
  })
  assert.equal(applied.value.status, 'ok')
  assert.equal(readFileSync(file, 'utf8'), source.replace('return 1;', 'return 3;'))
})

test('Unicode SFC symbols and body edits preserve tags and source positions', async () => {
  const ws = workspace('unicode-sfc')
  const file = path.join(ws.root, 'Page.vue')
  const source = '<template>中文🧭</template>\r\n<script lang="ts">\r\nconst title = "雪🧭";\r\nexport function render() { return title; }\r\n</script>\r\n'
  writeFileSync(file, source)
  const outline = await ws.call('forge_query', { query: 'symbols(path="Page.vue", view="outline")' })
  const render = outline.value.items.find(row => row.name === 'render')
  assert.ok(render)
  assert.equal(render.startLine, 4)

  const read = await ws.read({ path: 'Page.vue#render' })
  assert.match(JSON.stringify(read.value), /return title/)
  const edit = await ws.symbolEdit({
    path: 'Page.vue', symbol: 'render', operation: 'replace',
    scope: 'body', text: '{ return "身体🧭"; }', reason: 'update component body',
  })
  assert.equal(edit.value.status, 'ok')
  const expected = source.replace('return title;', 'return "身体🧭";')
  assert.equal(readFileSync(file, 'utf8'), expected)
  const unit = await ws.call('forge_query', { query: 'unit("Page.vue#render")' })
  assert.match(JSON.stringify(unit.value), /身体🧭/)
})

test('Query direct edits, node capsules, scope and stale selectors run under provider locks', async () => {
  const ws = workspace('query-writes')
  const file = path.join(ws.root, 'a.ts')
  const source = 'export function calc(x: number) { return x; }\n'
  writeFileSync(file, source)
  const pipeline = 'unit("a.ts#calc") | stageEdit(appendParam="y: number") | stagedEdits()'
  await assert.rejects(ws.call('forge_query', { query: pipeline, reason: ' ' }), /reason/)
  await assert.rejects(ws.call('forge_query', { query: 'unit("a.ts#calc") | project(name, startLine, path) | stageEdit(appendParam="y: number")' }), /unit/)
  const skipped = await ws.call('forge_query', { query: 'unit("a.ts#calc") | limit(0) | stageEdit(appendParam="y: number")', reason: 'no hits' })
  assert.equal(skipped.value.items[0].status, 'skipped')
  assert.equal(skipped.value.items[0].written, false)
  assert.equal(ws.counters.intents, 0)
  const reviewed = await ws.call('forge_query', { query: pipeline })
  assert.equal(reviewed.value.items[0].status, 'staged')
  assert.equal(readFileSync(file, 'utf8'), source)
  const applied = await ws.call('forge_edit', { capsuleId: reviewed.value.items[0].capsuleId, reason: 'extend calc' })
  assert.equal(applied.value.status, 'ok')
  assert.match(readFileSync(file, 'utf8'), /calc\(x: number, y: number\)/)
  const direct = await ws.call('forge_query', { query: 'unit("a.ts#calc") | stageEdit(appendParam="z: number")', reason: 'extend calc again' })
  assert.equal(direct.value.items[0].status, 'ok')
  assert.equal(direct.value.items[0].written, true)
  assert.ok(direct.value.items[0].batch > 0)
  assert.equal(direct.meta.forgeEvidence.committed, true)
  assert.equal(direct.value.items[0].capsuleId, undefined)
  assert.equal(ws.counters.intents, 2)
  assert.match(readFileSync(file, 'utf8'), /y: number, z: number/)
  const callers = path.join(ws.root, 'calls.ts')
  writeFileSync(callers, "import { calc } from './a'\ncalc(1, 2);\ncalc(1, 2);\n")
  const edited = await ws.call('forge_query', {
    query: 'unitCallers("a.ts#calc", files=["calls.ts"]) | stageEdit(appendArg="3")',
    reason: 'extend both calls',
  })
  assert.equal(edited.value.items[0].applied, 2)
  assert.equal(readFileSync(callers, 'utf8'), "import { calc } from './a'\ncalc(1, 2, 3);\ncalc(1, 2, 3);\n")
  const preview = await ws.call('forge_query', {
    query: 'stageEdit("calls.ts", target="calc(1, 2, 3);", replace="calc(3);", nearLine=3)',
  })
  assert.equal(preview.value.items[0].status, 'staged')
  writeFileSync(callers, 'changed()\n')
  await assert.rejects(ws.call('forge_edit', { capsuleId: preview.value.items[0].capsuleId, reason: 'stale' }), /write-intent|revision/)
  assert.equal(readFileSync(callers, 'utf8'), 'changed()\n')
})

test('joint decisions retain scope, all files, exact and weak tiers, and CAS', async () => {
  const ws = workspace('joint-ticket')
  const a = path.join(ws.root, 'a.ts'), b = path.join(ws.root, 'b.ts'), c = path.join(ws.root, 'c.ts')
  const initial = 'function x() {\n  run();\n}\nfunction y() {\n  run();\n  more();\n  run();\n}\n'
  writeFileSync(a, initial)
  writeFileSync(b, 'let x=1;\n')
  writeFileSync(c, 'doIt();\n')
  const request = { files: [
    { path: 'a.ts', steps: [{ symbol: 'y', nearLine: 6, find: 'run();', text: 'again();' }] },
    { path: 'b.ts', steps: [{ find: 'let x = 1;', text: 'let x = 2;' }] },
    { path: 'c.ts', steps: [{ find: 'doIt();', text: 'done();' }] },
  ], reason: 'apply one reviewed batch' }
  const preview = await ws.call('forge_edit', { files: request.files })
  assert.equal(preview.value.status, 'ambiguous')
  const issued = await ws.call('forge_edit', request)
  const ticket = issued.value.ticket
  const groups = issued.value.ambiguities
  assert.deepEqual(groups.map(group => group.tier), ['indent', 'token'])
  assert.deepEqual(groups[0].candidates.map(hit => [hit.start, hit.scope]), [[5, 'y'], [7, 'y']])
  assert.equal(readFileSync(c, 'utf8'), 'doIt();\n')
  for (const choice of ['0.0:1', '0.0:1;0.0:0', '0.0:0,0;1.0:0']) await assert.rejects(ws.call('forge_resolve', { ticket, choice }))
  const result = await ws.call('forge_resolve', { ticket, choice: '0.0:1;1.0:0' })
  assert.equal(result.value.applied, 3)
  assert.equal(readFileSync(a, 'utf8'), initial.replace('more();\n  run()', 'more();\n  again()'))
  assert.equal(readFileSync(b, 'utf8'), 'let x = 2;\n')
  assert.equal(readFileSync(c, 'utf8'), 'done();\n')
  for (const [file, content] of [[a, initial], [b, 'let x=1;\n'], [c, 'doIt();\n']]) writeFileSync(file, content)
  await ws.call('forge_edit', { ...request, dryRun: true })
  const second = await ws.call('forge_edit', request)
  writeFileSync(c, 'external();\n')
  await ws.read({ path: 'c.ts' })
  await assert.rejects(ws.call('forge_resolve', { ticket: second.value.ticket, choice: '0.0:all;1.0:0' }), /revision/)
  assert.equal(readFileSync(a, 'utf8'), initial)
  assert.equal(readFileSync(b, 'utf8'), 'let x=1;\n')
  assert.equal(readFileSync(c, 'utf8'), 'external();\n')
})

test('AST node edits compose on the same UTF-8 line and reject overlapping or missing selections', async () => {
  const ws = workspace('query-node')
  const file = path.join(ws.root, 'a.ts')
  const source = 'function f(x: number) { let y; y = 3; print("中文"); print(x); return y; }\r\n'
  writeFileSync(file, source)
  const apply = (...edits) => ws.call('forge_query', { query: ['unit("a.ts#f")', ...edits].join(' | '), reason: 'edit syntax sites' })
  await assert.rejects(apply('stageEdit(node="param:3", replace="b")'), /missing/)
  const overlapping = await apply('stageEdit(node="call:0", appendArg="0")', 'stageEdit(node="arg:0:0", replace="x")')
  assert.equal(overlapping.value.items[0].status, 'error')
  assert.equal(readFileSync(file, 'utf8'), source)
  const changed = await apply(
    'stageEdit(node="param:0", replace="x: string")',
    'stageEdit(node="write:0", replace="4")',
    'stageEdit(node="call:0", appendArg="1")',
    'stageEdit(node="arg:1:0", wrap=["String(", ")"])',
    'stageEdit(node="return:0", replace="y + 1")',
  )
  assert.equal(changed.value.items[0].applied, 5)
  assert.equal(readFileSync(file, 'utf8'), 'function f(x: string) { let y; y = 4; print("中文", 1); print(String(x)); return y + 1; }\r\n')
})

test('Query literal OR, multiline search and scope validation work via DSL', async () => {
  const ws = workspace('matching-search')
  mkdirSync(path.join(ws.root, 'docs'))
  writeFileSync(path.join(ws.root, 'docs', 'plan.md'), 'TODO\nmilestone\nroadmap\n')
  writeFileSync(path.join(ws.root, 'misc.txt'), 'TODO\n')
  const matched = await ws.call('forge_query', {
    query: 'search(["roadmap", "TODO", "milestone", "checklist", "status"], glob="docs/*.md,docs/*.rs", limit=100)',
  })
  assert.deepEqual(matched.value.items.map(row => row.line), [1, 2, 3])
  assert.ok(matched.value.items.every(row => row.path === 'docs/plan.md'))
  assert.equal((await ws.search({ query: 'TODO OR milestone', mode: 'plain' })).value.count, 0)
  assert.equal((await ws.search({ pattern: 'TODO', mode: 'plain', glob: '*.txt' })).value.count, 1)
  assert.equal((await ws.search({ query: '\nmilestone\n', mode: 'plain', options: { multiline: true } })).value.count, 1)
  await assert.rejects(ws.call('forge_query', { query: 'search("TODO", maxFiles=2)' }), /steps\[0\]\.args\.maxFiles/)
  await assert.rejects(ws.call('forge_query', { query: 'files() | read(path="")' }), /must not be blank/)
  for (const query of [
    'files() | search(["roadmap","TODO"])',
    'files("missing/*.ts") | search("TODO")',
    'read("docs/plan.md") | read("misc.txt")',
    'files() | limit(0) | diff("head")',
    'files() | stageEdit("misc.txt", target="TODO", replace="oops")',
  ]) await assert.rejects(ws.call('forge_query', { query }), /EPARAM.*discard the previous scope/)
  const empty = await ws.call('forge_query', { query: 'files("missing/*.ts") | read()' })
  assert.equal(empty.value.count, 0)
  assert.equal((await ws.call('forge_query', { query: 'search("TODO", path="docs")' })).value.count, 1)
})

test('scopes reject paths and links outside the workspace but keep missing file coverage honest', async () => {
  const ws = workspace('scoped')
  const other = workspace('scoped-other')
  writeFileSync(path.join(other.root, 'x.ts'), 'function sentinel() {}\n')
  symlinkSync(other.root, path.join(ws.root, 'alias'), process.platform === 'win32' ? 'junction' : 'dir')
  for (const scope of ['../scoped-other', other.root, 'alias']) {
    for (const [op, args] of [['search', { query: 'sentinel' }], ['files', {}], ['refs', { name: 'sentinel' }], ['symbols', { name: 'sentinel' }]]) {
      await assert.rejects(ws.query(op, { ...args, path: scope }), /inside the workspace/)
    }
    await assert.rejects(ws.query('outline', { path: path.join(scope, 'x.ts') }), /inside the workspace/)
  }
  const missing = await ws.search({ query: 'sentinel', path: 'missing.ts' })
  assert.equal(missing.value.complete, false)
  assert.equal(missing.value.sources[0].skipReasons.walkError, 1)
})

test('composed reads preserve delivered file observations and do not grant writes to failures', async () => {
  const ws = workspace('query-composed-observations')
  const file = path.join(ws.root, 'f.ts')
  writeFileSync(file, 'const a = 1;\n')
  const edit = (before, after) => ws.call('forge_edit', {
    files: [{ path: 'f.ts', steps: [{ find: before, text: after }] }], reason: 'observed edit',
  })
  const result = await ws.call('forge_query', {
    query: 'read(["f.ts", "missing.ts"]) | project(text)',
  })
  assert.equal(result.value.complete, false)
  assert.equal(result.value.sources[0].complete, false)
  assert.equal(result.value.sources[0].pageComplete, true)
  assert.equal(result.value.sources[0].successComplete, false)
  assert.equal(ws.counters.observations, 1)
  await edit('const a = 1;', 'const a = 2;')
  writeFileSync(file, 'const a = 3;\n')
  await ws.call('forge_query', { query: 'files("*.ts") | read()' })
  await edit('const a = 3;', 'const a = 4;')
  assert.equal(readFileSync(file, 'utf8'), 'const a = 4;\n')
})

test('single-step batches use the read window and composed batches retain a resumable 32 KiB page', async () => {
  const ws = workspace('query-batch-pages')
  const a = 'alpha中\n'.repeat(3000), b = 'beta\n'.repeat(5000)
  writeFileSync(path.join(ws.root, 'a.txt'), a)
  writeFileSync(path.join(ws.root, 'b.txt'), b)
  const query = 'read(["a.txt","b.txt"])'
  const batch = await ws.call('forge_query', { query, reason: '', teamTaskId: '' })
  assert.equal(batch.value.successComplete, true)
  assert.deepEqual(batch.value.items.map(item => item.text), [a, b])
  for (const channel of [batch.content[0].text, JSON.stringify(batch.value)]) {
    assert.ok(Buffer.byteLength(channel) > 32 * 1024 && Buffer.byteLength(channel) <= 64 * 1024)
  }
  const pieces = ['', '']
  let next = query
  for (let page = 0; page < 6; page++) {
    const result = await ws.call('forge_query', { query: next + ' | project(index, text)' })
    assert.ok(Buffer.byteLength(result.content[0].text) <= 32 * 1024)
    for (const row of result.value.items) pieces[row.index] += row.text
    if (page === 0) assert.equal(result.value.complete, false)
    if (result.value.complete) break
    const cursor = result.value.sources[0].nextCursor
    assert.equal(typeof cursor, 'string')
    next = `read(cursor=${JSON.stringify(cursor)})`
  }
  assert.deepEqual(pieces, [a, b])
})

test('a cursor header never rewrites identical text in the selected source', async () => {
  const ws = workspace('batch-footer')
  const marker = '[batch deliveredThisPage=1, failed=0, more=true, snapshot='
  writeFileSync(path.join(ws.root, 'text.txt'), marker.repeat(5000))
  const page = await ws.call('forge_query', { query: 'read(["text.txt"])' })
  assert.ok(page.value.nextCursor)
  assert.ok(page.content[0].text.includes(page.value.items[0].text))
  assert.equal(page.content[0].text.split(page.value.nextCursor).length, 2)
})

test('read coordinates and completion agree across batch, single and path fanout', async () => {
  const ws = workspace('read-feedback')
  const run = query => ws.call('forge_query', { query })
  mkdirSync(path.join(ws.root, 'src'))
  writeFileSync(path.join(ws.root, 'src', 'a.ts'), '// one\r\n// two\r\n// three\r\n')
  writeFileSync(path.join(ws.root, 'src', 'b.ts'), '// one\n')
  writeFileSync(path.join(ws.root, 'long.txt'), '中'.repeat(2000) + '🧭END')
  const single = await run('read("src/a.ts:1-2")')
  const batch = await run('read(["./src/a.ts:1-2"])')
  for (const { value } of [single, batch]) {
    assert.equal(value.complete, true)
    const [row] = value.items
    assert.equal(row.path, 'src/a.ts')
    assert.equal(row.eof, false)
    assert.equal(row.fileLines, 4)
    assert.equal(row.displayTruncated, false)
    assert.equal(row.text, '// one\n// two')
    assert.equal(value.nextOffset, undefined)
  }
  assert.match(single.content[0].text, /1: \/\/ one/)
  assert.doesNotMatch(single.content[0].text, /continue/)
  for (const read of ['read("src/a.ts")', 'read(["src/a.ts"])']) {
    assert.equal((await run(read + ' | filter(path == "src/a.ts")')).value.count, 1)
  }
  assert.equal((await run('files("src/*.ts") | read() | filter(path ^= "src/")')).value.count, 2)
  for (const read of ['read("long.txt")', 'read("long.txt", tail=1)']) {
    const clipped = await run(read)
    assert.equal(clipped.value.complete, false)
    assert.equal(clipped.value.displayTruncated, true)
    assert.equal(clipped.value.eof, true)
    assert.equal(clipped.value.items[0].text, '中'.repeat(2000))
    assert.match(clipped.content[0].text, /read\(\["long.txt:1"\]\)/)
    assert.equal(clipped.value.nextOffset, undefined)
  }
  assert.ok((await run('read(["long.txt:1"])')).value.items[0].text.endsWith('🧭END'))
})

test('read-only failure can retry the original page, and success consumes it once', async () => {
  const ws = workspace('cursor-feedback')
  const run = query => ws.call('forge_query', { query })
  const lines = Array.from({ length: 4000 }, (_, i) => 'KEYWORD ' + i + ' ' + 'ABC'.repeat(16))
  writeFileSync(path.join(ws.root, 'large.txt'), lines.join('\n'))
  for (const conflict of ['offset=50', 'limit=1', 'offset=50,limit=1']) {
    await assert.rejects(run('read(["large.txt"],' + conflict + ')'), /EPARAM.*read\(\["a.ts:50"/)
  }
  const line = await run('read(["large.txt:50"])')
  assert.equal(line.value.items[0].text, lines[49])
  assert.ok(Buffer.byteLength(line.content[0].text) < 512)
  const first = await run('search("KEYWORD",limit=1)')
  const page = 'search("KEYWORD",limit=1,cursor="' + first.value.sources[0].nextCursor + '")'
  await assert.rejects(run(page + ' | read()'), /EPAGE.*read\(limit=2\)/)
  await assert.rejects(run(page + ' | project(filename)'), /EPARAM.*filename.*path/)
  const retried = await run(page + ' | read(limit=2)')
  assert.equal(retried.value.items[0].text, lines.slice(0, 2).join('\n'))
  assert.match(retried.value.notes.join(' '), /paths only/)
  assert.ok(retried.value.sources[0].nextCursor)
  await assert.rejects(run(page), /ECURSOR.*consumed/)
  const next = await run('search("KEYWORD",limit=1,cursor="' + retried.value.sources[0].nextCursor + '")')
  assert.equal(next.value.items[0].line, 3)
  assert.equal(next.value.sources[0].mode, 'plain')
  const batch = await run('read(["large.txt"])')
  const cursor = batch.value.nextCursor
  assert.ok(cursor)
  await assert.rejects(run('read(cursor="' + cursor + '",limit=1)'), /EPARAM.*cursor/)
  await assert.rejects(run('read(cursor="' + cursor + '") | filter(filename == "large.txt")'), /EPARAM.*filename/)
  const recovered = await run('read(cursor="' + cursor + '")')
  assert.equal(recovered.value.items[0].offset, batch.value.items[0].end)
  await assert.rejects(run('read(cursor="' + cursor + '")'), /cursor/)
})

test('search modes, field diagnostics and recovery examples survive SDK rendering', async () => {
  const ws = workspace('search-feedback')
  const run = async query => (await ws.call('forge_query', { query })).value
  writeFileSync(path.join(ws.root, 'case.txt'), 'abc\naXbYc\nABC\nAXBYC\nDEF\ndef')
  writeFileSync(path.join(ws.root, 'solo.txt'), 'one')
  for (const [query, mode, expected] of [
    ['search("abc")', 'plain', ['abc', 'ABC']],
    ['search("abc", after=1)', 'plain', ['abc', 'ABC']],
    ['search("abc", mode="fuzzy", after=1)', 'fuzzy', ['abc', 'aXbYc', 'ABC', 'AXBYC']],
    ['search(["abc","DEF"])', 'plain', ['abc', 'ABC', 'DEF']],
  ]) {
    const result = await run(query)
    assert.deepEqual(result.items.map(item => item.text), expected)
    assert.equal(result.sources[0].mode, mode)
  }
  const removed = await run('search("abc", after=1) | project(path,line)')
  assert.match(removed.notes.join(' '), /project removed.*context/)
  assert.deepEqual((await run('search("one", after=1) | project(path,line,text,context)')).items[0].context, [])
  await assert.rejects(run('search("abc") | project(filename,lineNumber)'), /EPARAM.*filename, lineNumber.*path/)
  await assert.rejects(run('search("abc") | filter(filename == "x")'), /EPARAM.*filename.*path/)
  assert.equal((await run('search("no-such-text") | project(filename)')).count, 0)
  assert.equal((await run('search("abc") | filter(exists(filename))')).count, 0)
  await assert.rejects(run('search("abc",mode="text",outputMode="compact")'), /EPARAM.*mode.*plain.*outputMode.*summary/)
  let fixes
  await assert.rejects(run('search(["needle"])'), error => {
    assert.doesNotMatch(error.message, /"op"|"args"/)
    fixes = error.message.match(/search\([^)]*\)/g)
    return fixes?.length === 2
  })
  for (const fix of fixes) await run(fix)
})

test('outline rendering preserves names, locations, signatures and per-row SDK evidence', async () => {
  const ws = workspace('outline-feedback')
  for (const file of ['a.ts', 'b.ts']) {
    writeFileSync(path.join(ws.root, file), Array.from({ length: 30 }, (_, i) =>
      'export function act' + i + '() { return ' + i + ' }').join('\n'))
  }
  for (const query of ['outline("a.ts")', 'files("*.ts") | outline()']) {
    const { value, content } = await ws.call('forge_query', { query })
    for (const r of value.items) {
      assert.ok(content[0].text.includes(r.path + ' revision=r'))
      assert.ok(content[0].text.includes(r.startLine + ' function ' + r.qualifiedName + '  ' + r.signature.trim()))
    }
    assert.match(content[0].text,/summary .*complete/)
    assert.ok(value.items.length >= 30)
    assert.ok(value.items.every(row => row.path && row.revision && row.evidence))
    assert.ok(Buffer.byteLength(content[0].text) < 0.75 * Buffer.byteLength(JSON.stringify(value)))
  }
  const projected = await ws.call('forge_query', { query: 'outline("a.ts") | project(name,kind,startLine,endLine)' })
  const [columns, ...lines] = projected.content[0].text.split('\n')
  const fields = JSON.parse(columns)
  assert.deepEqual(fields, ['name', 'kind', 'startLine', 'endLine'])
  assert.equal(lines.pop(), '[summary 30/30 complete]')
  assert.deepEqual(lines.map(line => {
    const values = JSON.parse(line)
    assert.equal(values.length, fields.length)
    return Object.fromEntries(fields.map((key, i) => [key, values[i]]))
  }), projected.value.items)
  assert.equal(projected.value.complete, true)
  assert.equal(projected.value.sources[0].coverage.scanComplete, true)
})

test('summary filters fields before pagination and retains local method signatures and nested methods', async () => {
  const ws = workspace('outline-fields')
  writeFileSync(path.join(ws.root,'a.ts'), 'export const opts = { nested: { run() {},\n' +
    Array.from({length:300},(_,i)=>'key'+i+': '+i).join(',\n') +
    ' }};\nfunction make(){ const a = { get: () => 1 }; const b = a as { get?():number }; return { status:true } }')
  const run = query => ws.call('forge_query',{query})
  const summary = (await run('outline("a.ts")')).value
  assert.equal(summary.complete,true)
  assert.deepEqual(summary.items.map(r=>r.qualifiedName),['opts','opts.nested.run','make','make.get','make.get'])
  const full = await run('outline("a.ts",detail="full")')
  assert.ok(full.value.items.some(r=>r.kind==='field'))
  const cursor = full.value.sources[0].nextCursor
  assert.ok(cursor && full.content[0].text.includes(cursor))
  const partial = await run('outline("a.ts",detail="full") | project(name,startLine)')
  assert.equal(partial.value.complete, false)
  assert.ok(partial.value.sources[0].nextCursor)
  assert.deepEqual(JSON.parse(partial.content[0].text), partial.value)
  await assert.rejects(run('outline("a.ts",cursor="'+cursor+'")'),/ECURSOR/)
  assert.ok((await run('outline("a.ts",detail="full",cursor="'+cursor+'")')).value.count)
  assert.equal((await run('symbols("opts.nested.key299")')).value.count,1)
  assert.match((await run('read("a.ts#opts.nested.key299")')).value.items[0].text,/key299/)
})

test('read cursor cannot be replayed under a different root or after losing its source', async () => {
  const ws = workspace('cursor-first'), other = workspace('cursor-other')
  const text = 'long source\n'.repeat(12000)
  for (const dir of [ws.root, other.root]) writeFileSync(path.join(dir, 'large.txt'), text)
  const first = await ws.read({ files: [{ path: 'large.txt' }] })
  const cursor = first.value.nextCursor
  assert.ok(cursor)
  await assert.rejects(other.read({ cursor }), /workspace changed/)
  await assert.rejects(sidecar.run({ method: 'query', root: other.root, steps: [{ op: 'read', args: { cursor } }] }), /ECURSOR/)
  rmSync(path.join(ws.root, 'large.txt'))
  await assert.rejects(ws.read({ cursor }), /ECURSOR.*unavailable/)
})

test('deleting a repeated line keeps the next edit at its original coordinate alongside a symbol', async () => {
  const ws = workspace('mixed-repeated-lines')
  const file = path.join(ws.root, 'a.ts')
  writeFileSync(file, 'a();\na();\na();\nfunction demo() { return 1; }\n')
  await ws.read({ path: 'a.ts' })
  const result = await ws.call('forge_edit', { files: [{ path: 'a.ts', steps: [
    { target: 'lines:1', text: '' }, { target: 'lines:2', text: 'second();' },
    { symbol: 'demo', operation: 'replace', text: 'function demo() { return 2; }' },
  ] }], reason: 'edit original coordinates' })
  assert.equal(result.value.status, 'ok')
  assert.equal(result.value.applied, 3)
  assert.equal(readFileSync(file, 'utf8'), 'second();\na();\nfunction demo() { return 2; }\n')
})

test('symbol, range and text edits share original coordinates, overlap checks and joint ticket replay', async () => {
  const ws = workspace('mixed-selectors')
  const f = path.join(ws.root, 'a.ts'), g = path.join(ws.root, 'b.ts')
  const original = 'const first = 1;\nfunction run() {\n  return 1;\n}\nconst last = 1;\n'
  writeFileSync(f, original)
  writeFileSync(g, 'call();\ncall();\n')
  await ws.read({ files: [{ path: 'a.ts' }, { path: 'b.ts' }] })
  const symbol = { symbol: 'run', operation: 'replace', text: 'function run() { return 2; }' }
  const overlap = await ws.call('forge_edit', { files: [{ path: 'a.ts', steps: [
    symbol, { target: 'lines:3', text: '  return 4;' },
  ] }], dryRun: true }).catch(error => ({ value: { status: 'error', error: error.message } }))
  assert.equal(overlap.value.status, 'error')
  assert.match(JSON.stringify(overlap.value), /overlap/i)
  assert.equal(readFileSync(f, 'utf8'), original)
  const request = { files: [
    { path: 'a.ts', steps: [symbol, { target: 'lines:5', text: 'const last = 3;' }, { find: 'const first = 1;', text: 'const first = 0;' }] },
    { path: 'b.ts', steps: [{ find: 'call();', text: 'done();' }] },
  ], reason: 'mixed batch' }
  const issued = await ws.call('forge_edit', request)
  assert.equal(issued.value.status, 'ticket')
  assert.equal(readFileSync(f, 'utf8'), original)
  const confirmed = await ws.call('forge_resolve', { ticket: issued.value.ticket, choice: '1' })
  assert.equal(confirmed.value.applied, 4)
  assert.equal(readFileSync(f, 'utf8'), 'const first = 0;\nfunction run() { return 2; }\nconst last = 3;\n')
  assert.equal(readFileSync(g, 'utf8'), 'call();\ndone();\n')
})

test('workspace project uses the live root, revision-checked todos and the root session ledger only', async () => {
  const ws = workspace('project-controls')
  const project = args => ws.call('forge_project', args)
  const info = (await project({action:'info'})).value
  assert.equal(info.initialized,false)
  assert.equal(info.revision,0)
  assert.equal((await project({action:'check'})).value.integrity.status,'unknown')
  await assert.rejects(project({action:'create',root:base}),/root/)
  await assert.rejects(project({action:'select',projectId:'elsewhere'}),/active workspace/)
  await assert.rejects(project({action:'todo',text:'late init'}),/create/)
  const created = await project({action:'create',name:'Release'})
  assert.equal(created.value.projectId,info.projectId)
  await assert.rejects(project({action:'create',name:'reset'}),/already exists/)
  const add = (await project({action:'todo',text:'Run tests',revision:1})).value
  assert.equal(add.todoId,1)
  await assert.rejects(project({action:'todo',status:'done',revision:1,todoId:1}),/EREV/)
  await assert.rejects(project({action:'todo',todoId:1,status:'done',fromBatch:1,revision:2}),/fromBatch/)
  await project({action:'todo',status:'done',revision:2,todoId:1})
  const selected = (await project({action:'select',projectId:info.projectId})).value
  assert.equal(selected.todos[0].done,true)
  assert.equal(selected.open,0)
  // Reopen and update text in the same call without boolean placeholder ambiguity
  await project({action:'todo',status:'open',text:'Run tests again',revision:3,todoId:1})
  const reopened = (await project({action:'select',projectId:info.projectId})).value
  assert.equal(reopened.todos[0].done,false)
  assert.equal(reopened.todos[0].text,'Run tests again')
  await project({action:'todo',status:'done',revision:4,todoId:1})
  const second = { ...ws.agent, id:'elsewhere', session:{header:{id:'elsewhere',cwd:ws.root}} }
  const shadow = (await runRequest(sidecar,{method:'project',action:'info'},{cwd:ws.root,agent:second})).value
  assert.equal(shadow.initialized,false)
  assert.equal(shadow.projectId,info.projectId)
  assert.deepEqual(shadow.todos,[])
  await ws.call('forge_file',{action:'create',path:'main.ts',reason:'Create API',content:'export function entry() {}\n'})
  assert.equal((await ws.read({path:'main.ts'})).value.projectId,info.projectId)
  assert.equal((await ws.search({query:'entry'})).value.projectId,info.projectId)
  assert.equal((await project({action:'check'})).value.integrity.status,'matches')
  writeFileSync(path.join(ws.root,'main.ts'),'// external\n')
  const drift = (await project({action:'check'})).value.integrity
  assert.equal(drift.status,'drift')
  assert.equal(drift.changed,1)
  const report = await project({action:'report',includePatch:true})
  assert.match(report.content[0].text,/Run tests/)
  assert.match(report.content[0].text,/added function entry/)
  assert.doesNotMatch(report.content[0].text,/external/)
  assert.equal(report.value.report.batches,1)
  const otherRoot = workspace('project-other').root
  ws.changeDirectory(otherRoot)
  assert.notEqual((await project({action:'info'})).value.projectId,info.projectId)
  await assert.rejects(project({action:'select',projectId:info.projectId}),/active workspace/)
})

test('shared plans are opt-in, archived atomically and keep session snapshot evidence isolated', async () => {
  const ws=workspace('shared-plans')
  const project=async args=>(await ws.call('forge_project',args)).value
  const second={...ws.agent,id:'next',session:{header:{id:'second',cwd:ws.root}}}
  const other=async args=>(await runRequest(sidecar,{method:'project',...args},{agent:second,cwd:ws.root})).value
  await project({action:'create',name:'Private'})
  const {projectId}=await project({action:'register',name:'Release 2'})
  await project({action:'register',name:'Build tools'})
  await assert.rejects(project({action:'register',name:'release 2'}),/already exists/)
  assert.deepEqual((await other({action:'list',text:'Release'})).projects.map(r=>r.projectId),[projectId])
  assert.ok(!(await other({action:'list'})).projects.some(p=>p.name==='Private'))
  await project({action:'todo',text:'Build',projectId,revision:1,status:'in_progress'})
  assert.equal((await other({action:'info',projectId})).todos[0].status,'in_progress')
  await project({action:'todo',projectId,revision:2,todoId:1,status:'blocked'})
  assert.equal((await other({action:'info',projectId})).todos[0].status,'blocked')
  await other({action:'topic',projectId,revision:3,text:'Check fixtures'})
  assert.equal((await project({action:'topics',projectId})).topics[0].text,'Check fixtures')
  assert.equal((await project({action:'members',projectId})).participants.length,2)
  await project({action:'layer',revision:4,projectId,prefix:'app',name:'UI'})
  await assert.rejects(project({action:'layer',revision:5,projectId,prefix:'../lib',name:'Library'}),/relative/)
  await project({action:'layer',revision:5,projectId,prefix:'lib',name:'Library'})
  for(const dir of ['app','lib']) mkdirSync(path.join(ws.root,dir))
  await ws.call('forge_file',{action:'create',path:'lib/a.ts',reason:'Add lib',content:'export const a = 1\n'})
  writeFileSync(path.join(ws.root,'app/entry.ts'),"import {a} from '../lib/a'\nimport 'external'\nimport './missing'")
  const canvas=(await project({action:'canvas',projectId})).canvas
  assert.deepEqual(canvas.links,[{from:'UI',to:'Library',count:1}])
  assert.equal(canvas.unknownImports,1);assert.equal(canvas.unresolved,1)
  rmSync(path.join(ws.root,'lib/a.ts'))
  const stale=(await project({action:'canvas',projectId})).canvas
  assert.equal(stale.historical,1)
  assert.equal(stale.issues.find(issue=>issue.batch===1).target,'lib/a.ts')
  assert.equal((await other({action:'canvas',projectId})).canvas.historical,0)
  await project({action:'archive',revision:6,projectId})
  await assert.rejects(project({action:'todo',text:'should fail',revision:7,projectId}),/restore/)
  await assert.rejects(other({action:'restore',revision:6,projectId}),/EREV/)
  await other({action:'restore',revision:7,projectId})
  assert.equal((await project({action:'select',projectId})).todos[0].text,'Build')
  assert.equal((await project({action:'unlayer',projectId,revision:8,prefix:'lib'})).revision,9)
  const another=workspace('separate-workspace')
  await assert.rejects(another.call('forge_project',{action:'select',projectId}),/active workspace/)
})

test('two plugin processes cannot both save stale todos, and paging preserves each ID',async()=>{
  const ws=workspace('project-stale')
  const project=args=>ws.call('forge_project',args)
  await project({action:'create'})
  const another=new Sidecar(Sidecar.defaultBinary())
  try {
    const todo={action:'todo',text:'first',revision:1}
    const writes=await Promise.allSettled([project(todo),runRequest(another,{method:'project',...todo},{agent:ws.agent,cwd:ws.root})])
    assert.equal(writes.filter(r=>r.status==='fulfilled').length,1)
    assert.match(writes.find(r=>r.status==='rejected').reason.message,/EREV/)
    for(let revision=2;revision<=12;revision++) await project({...todo,revision,text:'task '+revision})
    const page=(await project({action:'info'})).value
    const end=(await project({action:'info',offset:page.nextOffset})).value
    assert.deepEqual([...page.todos,...end.todos].map(t=>t.id), Array.from({length:12},(_,i)=>i+1))
    assert.equal(end.nextOffset,undefined)
    assert.equal(page.revision,end.revision)
  } finally {another.dispose()}
})

test('geo outline, binary UBAM inspection, write impact, tsconfig aliases, and expanded replace work end-to-end', async () => {
  const ws = workspace('roadmap-parity')

  // 1. Geo outline on non-grammar files (.ps1, .toml, .md)
  writeFileSync(path.join(ws.root, 'deploy.ps1'), '# Deploy script\nfunction Deploy-App {\n  Write-Host "ok"\n}\n')
  writeFileSync(path.join(ws.root, 'config.toml'), '[server]\nport = 8080\n\n[[routes]]\npath = "/api"\n')
  const psOutline = await ws.call('forge_query', { query: 'outline("deploy.ps1")' })
  assert.equal(psOutline.value.items[0].name, 'Deploy-App')
  assert.equal(psOutline.value.items[0].confidence, 'geo_green')
  assert.equal(psOutline.value.items[0].evidence, 'geo_outline')
  assert.equal(psOutline.value.sources[0].semanticComplete, false)
  const tomlOutline = await ws.call('forge_query', { query: 'outline("config.toml")' })
  assert.deepEqual(tomlOutline.value.items.map(r => r.name), ['server', 'routes'])

  // 2. Binary UBAM static inspection on a minimal valid WebAssembly module
  const wasmBytes = Buffer.from([
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // \0asm v1
    0x01, 0x04, 0x01, 0x60, 0x00, 0x00,             // Type: () -> ()
    0x03, 0x02, 0x01, 0x00,                         // Function: type 0
    0x07, 0x07, 0x01, 0x03, 0x72, 0x75, 0x6e, 0x00, 0x00, // Export: "run" func 0
    0x0a, 0x04, 0x01, 0x02, 0x00, 0x0b,             // Code: empty body
  ])
  writeFileSync(path.join(ws.root, 'mod.wasm'), wasmBytes)
  await assert.rejects(ws.call('forge_query', { query: 'read("mod.wasm")' }), /format="binary"/)
  const bin = await ws.call('forge_query', { query: 'read("mod.wasm", format="binary")' })
  assert.equal(bin.value.format, 'binary')
  assert.equal(bin.value.binaryFormat, 'wasm')
  assert.equal(bin.value.exports[0].name, 'run')
  assert.ok(bin.value.sections.length >= 4)

  // 3. Post-write impact feedback (export signature change -> callers + affected test + verify hint)
  mkdirSync(path.join(ws.root, 'src'))
  mkdirSync(path.join(ws.root, 'tests'))
  writeFileSync(path.join(ws.root, 'tsconfig.json'), JSON.stringify({
    compilerOptions: { baseUrl: '.', paths: { '@/*': ['src/*'] } },
  }))
  writeFileSync(path.join(ws.root, 'src', 'math.ts'), 'export function compute(a: number) { return a + 1; }\n')
  writeFileSync(path.join(ws.root, 'src', 'caller.ts'), 'import { compute } from "@/math";\nexport const val = compute(5);\n')
  writeFileSync(path.join(ws.root, 'tests', 'math.test.mjs'), 'import { compute } from "../src/math.ts";\nconsole.log(compute(1));\n')

  // Verify tsconfig @/* alias resolves in refs and unitCallers
  const aliasRefs = await ws.call('forge_query', { query: 'refs("src/math.ts#compute")' })
  assert.ok(aliasRefs.value.items.some(row => row.path === 'src/caller.ts' && row.evidence === 'import_binding'))
  const aliasCallers = await ws.call('forge_query', { query: 'unitCallers("src/math.ts#compute")' })
  assert.ok(aliasCallers.value.items.some(row => row.path === 'src/caller.ts' && row.evidence === 'import_binding'))

  // Edit exported signature and verify write_impact notes + immediate indexed search freshness
  await ws.read({ path: 'src/math.ts' })
  const edited = await ws.call('forge_edit', {
    files: [{ path: 'src/math.ts', steps: [{ find: 'export function compute(a: number)', text: 'export function compute(a: number, b: number)' }] }],
    reason: 'add second param',
  })
  assert.equal(edited.value.status, 'ok')
  const joinedNotes = (edited.value.notes ?? []).join('\n')
  assert.match(joinedNotes, /impact: export changed src\/math\.ts#compute -> .*src\/caller\.ts/)
  assert.match(joinedNotes, /affected tests: tests\/math\.test\.mjs/)
  assert.match(joinedNotes, /verify:/)

  // Search immediately after edit must find the updated signature via workspace_index mark_dirty
  const found = await ws.call('forge_query', { query: 'search("b: number", mode="plain")' })
  assert.ok(found.value.items.some(row => row.path === 'src/math.ts'))

  // 4. Expanded replace capacity (default 20, maxFiles up to 64)
  mkdirSync(path.join(ws.root, 'bulk'))
  for (let i = 0; i < 21; i++) writeFileSync(path.join(ws.root, 'bulk', `f${i}.txt`), 'token_old\n')
  await assert.rejects(ws.call('forge_edit', {
    replace: { path: 'bulk', pattern: 'token_old', replacement: 'token_new' },
    reason: 'exceeds default 20',
  }), /more than 20 files/)
  const bulkOk = await ws.call('forge_edit', {
    replace: { path: 'bulk', pattern: 'token_old', replacement: 'token_new', maxFiles: 25 },
    reason: 'within expanded 25 limit',
  })
  assert.equal(bulkOk.value.status, 'ok')
  assert.equal(bulkOk.value.filesMatched, 21)
})

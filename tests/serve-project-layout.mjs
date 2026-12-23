/** Local-only browser fixture. Real native controls and ledger routes, temporary workspace. */
import {build} from 'esbuild'
import {createServer} from 'node:http'
import {mkdtempSync, mkdirSync, writeFileSync,rmSync} from 'node:fs'
import {tmpdir} from 'node:os'
import path from 'node:path'
import {createLedgerHandler} from '../src/http-plugin.ts'
import {Sidecar} from '../src/sidecar.ts'

const ui=process.env.DSH_FORGE_PRIMITIVES_SRC, react=process.env.DSH_FORGE_REACT_MODULES
if (!ui||!react) throw Error('Set DSH_FORGE_PRIMITIVES_SRC to the primitives src/client folder and DSH_FORGE_REACT_MODULES to node_modules with React')
const sandbox=mkdtempSync(path.join(tmpdir(),'forge-project-view-'))
const workspace=path.join(sandbox,'demo'),sessionId='ui-session'
process.env.DSH_FORGE_DATA_DIR=path.join(sandbox,'data')
process.on('exit',()=>rmSync(sandbox,{recursive:true,force:true}))
for (const dir of ['app','core','tests']) mkdirSync(path.join(workspace,dir),{recursive:true})
writeFileSync(path.join(workspace,'app/index.ts'),"import {run} from '../core/run'\nimport './missing'\n")
writeFileSync(path.join(workspace,'core/run.ts'),'export const run = () => 42')
writeFileSync(path.join(workspace,'tests/main.ts'),"import '../app/index'\nimport '../core/run'")
const scope={workspace,agent:{},sessionId,agentId:'local',agentName:'工作区',rootSessionId:sessionId,rootAgentId:'local'}
const engine=new Sidecar(Sidecar.defaultBinary())
const dsh={sessionId,agentName:scope.agentName,agentId:scope.agentId,rootSessionId:sessionId}
try {
  const plan=args=>engine.run({method:'project',root:workspace,rootSessionId:sessionId,dsh,...args})
  await plan({action:'create',name:'桌面端发布'})
  const titles=['校准播放队列的切换顺序','记录跨端同步的异常分支','复查封面加载时的占位状态','验证原生窗口缩放','确认离线播放回退','核对快捷键的焦点行为','检查导出的会话报告','复测共享工程的归档流程','更新工作区安装说明','发布前回归','比对冷启动日志','整理验收结论']
  for (const [i,text] of titles.entries()) await plan({action:'todo',revision:i+1,text,status:['done','blocked','in_progress'][i]??'open'})
} finally {engine.dispose()}
const output=await build({stdin:{contents:`import React from 'react'
import {createRoot} from 'react-dom/client'
import {LedgerTab} from './src/client/ledger-tab'
import {mountStyles} from './src/client/styles'
mountStyles()
createRoot(document.getElementById('root')).render(<LedgerTab scope={${JSON.stringify({cwd:workspace,sessionId})}}/>)`,loader:'tsx',resolveDir:process.cwd()},
  outfile:'app.js',write:false,platform:'browser',bundle:true,jsx:'automatic',loader:{'.css':'local-css'},
  alias:{react:path.join(react,'react'),'react-dom':path.join(react,'react-dom')},nodePaths:[react,...(process.env.DSH_FORGE_EXTRA_MODULES??'').split(path.delimiter).filter(Boolean)],
  plugins:[{name:'native-primitives',setup(b){
    b.onResolve({filter:/^@deepseek-ai\/dsh-client-ui-primitives$/},()=>({path:'ui',namespace:'fixture'}))
    b.onLoad({filter:/.*/,namespace:'fixture'},()=>({contents:['Button','Input','SegmentedTabs','Tooltip','icons/index'].map(name=>"export * from './"+name+".tsx'").join('\n'),resolveDir:path.resolve(ui)}))
  }}]})
const assets=Object.fromEntries(output.outputFiles.map(f=>['/'+path.basename(f.path),f.contents]))
const handler=createLedgerHandler({resolveSessionScope:id=>{if(id!==sessionId)throw Error('unknown session');return scope},guard:async exec=>exec})
const server=createServer(async (req,res)=>{
  if (req.headers.host!=='127.0.0.1:'+server.address().port) {res.writeHead(400);res.end();return}
  const url=new URL(req.url,'http://localhost')
  if (url.pathname==='/forge-ledger') return handler(req,res)
  if (assets[url.pathname]) {res.setHeader('content-type',url.pathname.endsWith('.css')?'text/css':'text/javascript');res.end(assets[url.pathname]);return}
  if(url.pathname!=='/'){res.writeHead(404);res.end();return}
  res.setHeader('content-type','text/html; charset=utf-8')
  res.end(`<!doctype html><html lang="zh"><meta charset="utf-8"><link rel="stylesheet" href="app.css"><style>
  :root{--dsw-alias-bg-layer-1:#fafafa;--dsw-alias-bg-layer-2:#efeff0;--dsw-alias-label-primary:#252525;--dsw-alias-label-secondary:#55565a;--dsw-alias-label-tertiary:#6e6e72;--dsw-alias-border-l2:#dedede;--dsw-alias-border-l4:#b0b0b0;--dsw-alias-interactive-bg-hover:#8882;--dsw-alias-interactive-bg-active:#8883;--dsw-alias-state-business-primary:#346ab8;--dsw-radius-md:8px}
  @media(prefers-color-scheme:dark){:root{--dsw-alias-bg-layer-1:#232426;--dsw-alias-bg-layer-2:#303133;--dsw-alias-label-primary:#eaebeb;--dsw-alias-label-secondary:#ceced0;--dsw-alias-label-tertiary:#aaaab0;--dsw-alias-border-l2:#414246;--dsw-alias-border-l4:#65656b;--dsw-alias-state-success-primary:#75c591;--dsw-alias-state-error-primary:#ff8f8f;--dsw-alias-state-business-primary:#84b3f8}}
  body{margin:0;background:var(--dsw-alias-bg-layer-1);font:14px sans-serif}#root{height:100vh;display:flex;flex-direction:column}
  </style><div id="root"></div><script src="app.js"></script></html>`)
})
server.listen(0,'127.0.0.1',()=>console.log('http://127.0.0.1:'+server.address().port))
process.stdin.resume()
process.stdin.on('end',()=>{server.close();server.closeAllConnections()})

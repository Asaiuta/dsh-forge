/** Isolated browser acceptance server: real private state + HTTP handlers, no installed profile. */
import http from 'node:http'
import fs from 'node:fs'
import path from 'node:path'
fs.mkdirSync('.tmp-analysis', { recursive: true })
const root = fs.mkdtempSync(path.resolve('.tmp-analysis/ui-browser-'))
process.env.DSH_FORGE_DATA_DIR = path.join(root, 'private')
const workspace = path.join(root, 'work'); fs.mkdirSync(workspace)
const { projectAction, getProject, captureTodoProject } = await import('../src/projects.ts')
const { createProjectsHandler, createOperationsHandler, createLedgerHandler, createGitHandler } = await import('../src/http-plugin.ts')
const gitFixture = process.env.DSH_FORGE_UI_GIT === '1'
const { seedGit, gitService } = await import('./lib/git-fixture.mjs')
if (gitFixture) await seedGit(workspace, { large: Number(process.env.DSH_FORGE_UI_GIT_FILES ?? 0) })
const gitHandler = createGitHandler(() => gitService)
const { runOperation } = await import('../src/operations.ts')
const { createFileTool } = await import('../src/tools-files.ts')
let p = await projectAction({ workspace, action: 'create', name: '音频渲染改进' })
async function add(title, coordinated = true, dependencies) {
  p = await projectAction({ workspace, action: 'task_add', projectId: p.id, revision: p.revision, title, ...(coordinated ? { coordinated: true } : {}), ...(dependencies ? { dependencies } : {}) }, undefined, 'session-alice')
  return p.tasks.at(-1).id
}
const first = await add('修复音轨切换'), next = await add('验证无缝播放', true, [first])
await add('整理变更说明', false)
const reference = process.env.DSH_FORGE_UI_REFERENCE === '1'
if (reference) {
  p = await captureTodoProject(workspace, {sessionId:'session-alice',turn:1,callId:'reference-plan'}, [
    ['验证工程结构与静态配置 (ReadCode)','completed'], ['探查核心模块 AST 与符号解析 (Outline / FindSymbol)','completed'],
    ['追踪 IPC / 全局 API 依赖拓扑 (Trace)','in_progress'], ['沙箱代码多步原子编辑与快照审计 (CreateFile / EditCode / GetNodeDiff)','pending'],
    ['验证版本回退与无损清理 (Rollback / RemoveFile)','pending'], ['提交全链路测试报告 (SubmitReport)','pending'],
  ].map(([content,status])=>({content,status})))
  p = await projectAction({workspace,action:'update',projectId:p.id,revision:p.revision,name:'VCPChat_Feature_TestBench'})
}
const agents = ['alice','bob'].map((id, i) => ({ session: { header: { cwd: workspace, id: `session-${id}`, title: i ? '回归验证' : reference ? 'Nova' : '音轨实现' } } }))
const projects = createProjectsHandler(() => agents), operations = createOperationsHandler(), ledger = createLedgerHandler()
const exec = { agent: agents[0] }
if (reference) {
  const content=Array.from({length:18},(_,i)=>`// initial line ${i}`).join('\n')+'\n'
  await createFileTool().execute({action:'create',path:'tests/pf_live_patch_demo.js',content,reason:'创建 V 工程现场演示测试目标文件',projectId:p.id,operationId:'fixture-file'},exec)
  const {createEditTool}=await import('../src/tools-edit.ts'), {FinderPool}=await import('../src/core.ts')
  const pool=new FinderPool()
  const result=await createEditTool(pool).execute({path:'tests/pf_live_patch_demo.js',match:'literal',steps:[{find:content.split('\n').slice(0,4).join('\n')+'\n',replaceWith:Array.from({length:9},(_,i)=>`// upgraded runSelfCheck ${i}`).join('\n')+'\n'}],reason:'升级 runSelfCheck 为异步自检并注入运行指标',projectId:p.id,operationId:'fixture-edit'},exec)
  if(result.error)throw new Error(result.error)
  pool.disposeAll()
} else await createFileTool().execute({ action: 'create', path: 'fixture.txt', content: 'browser fixture\n', reason: 'UI acceptance', projectId: p.id, operationId: 'fixture-file' }, exec)
for(let n=0;n<26;n++) await runOperation(`fixture-receipt-${n}`, 'ff_edit', {projectId:p.id}, exec, async()=>({data:n===0?'中文😀'.repeat(4500):n}))
let release
const running = runOperation('fixture-running', 'ff_edit', { projectId: p.id }, exec, async execution => {
  await new Promise((resolve, reject) => { release = resolve; execution.signal.addEventListener('abort', () => reject(execution.signal.reason), { once: true }) })
  return { status: 'applied' }
}).catch(() => {})
const out = path.resolve('.tmp-analysis/project-ui'); fs.mkdirSync(out, { recursive: true })
const html = `<!doctype html><html lang="zh"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Forge project UI acceptance</title><link rel="stylesheet" href="/app.css"><style>:root{--dsw-alias-button-primary-fill:#303030;--dsw-alias-button-primary-hover:#505050;--dsw-alias-label-primary-foreground:#fafafa;--dsw-alias-bg-layer-1:#fafafa;--dsw-alias-bg-layer-2:#f0f0f0;--dsw-alias-label-primary:#252525;--dsw-alias-label-secondary:#656565;--dsw-alias-label-tertiary:#707070;--dsw-alias-border-l2:#dedede;--dsw-alias-interactive-bg-hover:#8882;--dsw-alias-interactive-bg-active:#8883;--dsw-alias-interactive-bg-primary:#303030;--dsw-alias-interactive-label-on-primary:#fafafa;--dsw-alias-state-error-primary:#bf3340;--dsw-radius-md:8px;--dsw-radius-sm:4px}*{box-sizing:border-box}body{margin:0;background:var(--dsw-alias-bg-layer-2);font:13px sans-serif}#root{height:640px;max-width:1100px;margin:20px auto;background:var(--dsw-alias-bg-layer-1)}</style><div id="root"></div><script>window.__errors=[];window.addEventListener('error',e=>window.__errors.push(e.message));const fetchReal=window.fetch;window.fetch=(url,options)=>{const u=new URL(url,location.href);if(u.searchParams.get('workspace')==='/fixture')u.searchParams.set('workspace',${JSON.stringify(workspace)});return fetchReal(u,options)};</script><script src="/app.js"></script></html>`
const server = http.createServer(async (req, res) => {
  try {
    const url = new URL(req.url, 'http://localhost')
    if (url.pathname === '/forge-projects') return await projects(req, res)
    if (url.pathname === '/forge-operations') return await operations(req, res)
    if (url.pathname === '/forge-ledger') return await ledger(req,res)
    if (url.pathname === '/forge-git') return await gitHandler(req,res)
    if (url.pathname === '/fixture-race' && req.method === 'POST') {
      const live = getProject(workspace, p.id); await projectAction({ workspace, action: 'update', projectId: p.id, revision: live.revision, name: live.name })
      return res.end('{}')
    }
    if (url.pathname === '/' || url.pathname === '/index.html') { res.setHeader('content-type', 'text/html; charset=utf-8'); return res.end(html) }
    if (['/app.js','/app.css'].includes(url.pathname)) { res.setHeader('content-type', url.pathname.endsWith('js') ? 'text/javascript' : 'text/css'); return res.end(fs.readFileSync(path.resolve('.tmp-analysis/ledger-layout', url.pathname.slice(1)))) }
    res.writeHead(404); res.end()
  } catch (error) { res.writeHead(500); res.end(String(error)) }
})
server.listen(0, '127.0.0.1', () => { const result = { port: server.address().port, workspace, projectId: p.id, first, next }; fs.writeFileSync(path.join(out,'runtime.json'),JSON.stringify(result)); console.log(JSON.stringify(result)) })
const close = () => { release?.(); server.close(); fs.rmSync(root, { recursive: true, force: true }); process.exit(0) }
process.on('SIGINT',close); process.on('SIGTERM',close)

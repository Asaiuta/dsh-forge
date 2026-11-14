import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import { compactionEvidence } from '../src/compaction-evidence.ts'

const temp=fs.mkdtempSync(path.join(os.tmpdir(),'forge-compaction-'))
process.env.DSH_FORGE_DATA_DIR=path.join(temp,'private')
const workspace=path.join(temp,'work');fs.mkdirSync(workspace)
const {defineForgeTool}=await import('../src/host.ts')
const {createEditTool}=await import('../src/tools-edit.ts')
const {createFileTool}=await import('../src/tools-files.ts')
const {FinderPool}=await import('../src/core.ts')
const {ToolRuntime}=await import('@deepseek-ai/dsh-tools')
const runtime=Object.create(ToolRuntime.prototype);runtime.canonicalResults=new WeakMap();runtime.concludingExecutions=new WeakSet()
const pool=new FinderPool(), editFactory=createEditTool(pool)
const tools={ff_edit:defineForgeTool(editFactory),ff_file:defineForgeTool(createFileTool())}
const events=[], messages=[]
const add=(message,meta)=>{const event={seq:events.length+1,type:message.role==='tool'?'tool/result':'assistant/message',data:{message,...(meta?{meta}:{})}};events.push(event);messages.push(message);return event}
async function call(name,args) {
  const id=`call-${events.length}`,tool=tools[name]
  add({id:id+'-call',role:'assistant',content:[{type:'tool-call',id,name,arguments:JSON.stringify(args)}]})
  const exec={arguments:args,token:{},callId:id,agent:{session:{header:{cwd:workspace,id:'forge-compaction'}}}}
  const value=await tool.execute(args,exec),result=runtime.createSuccessResult(exec,tool,value)
  assert.equal(result.isError,false,JSON.stringify(result))
  assert.ok(result.meta.forgeEvidence)
  add({id:id+'-result',role:'tool',toolCallId:id,isError:false,content:tool.output.render(args,result.value)},result.meta)
  return result
}
try {
  fs.mkdirSync(path.join(workspace,'src'));fs.writeFileSync(path.join(workspace,'src/parser.ts'),'export const value = 1;\n')
  const edited=await call('ff_edit',{path:'src/parser.ts',find:'export const value = 1;',replaceWith:'export const value = 2;',reason:'fixture',operationId:'edit-parser'})
  const created=await call('ff_file',{action:'create',path:'src/helper.ts',content:'export const helper = 1;\n',reason:'fixture'})
  const moved=await call('ff_file',{action:'move',path:'src/helper.ts',destination:'src/renamed.ts',reason:'fixture'})
  assert.equal(edited.meta.forgeEvidence.committed,true)
  assert.equal(edited.meta.forgeEvidence.result.operation.state,'committed')
  assert.equal(created.meta.forgeEvidence.committed,true)
  assert.equal(moved.meta.forgeEvidence.request.destination,'src/renamed.ts')
  assert.ok(!JSON.stringify(moved.meta.forgeEvidence).includes('export const'))
  // Durable metadata survives JSON replay without a live plugin or filesystem.
  assert.deepEqual(JSON.parse(JSON.stringify(moved.meta.forgeEvidence)),moved.meta.forgeEvidence)
  for(const [name,args,result] of [
    ['ff_edit',{path:'src/parser.ts'},{status:'ticket',ticket:'ticket-1'}],
    ['ff_edit',{path:'src/parser.ts'},{status:'unchanged',applied:0}],
    ['ff_rollback',{batch:1},{status:'preview',batch:1,dryRun:true}],
  ]) assert.equal(compactionEvidence(name,args,result,workspace).committed,false)
  assert.equal(compactionEvidence('ff_edit',{}, {error:'failed'},workspace),undefined)
  const history=compactionEvidence('ff_history',{batch:1,checks:true},{items:[{batch:1,checks:[{id:'v1',recorded:'passed',effective:'stale',applicable:false}]}],page:{complete:false,nextCursor:'expiring',snapshot:'snapshot-a'}},workspace)
  assert.deepEqual(history.result.items[0].checks[0],{id:'v1',recorded:'passed',effective:'stale',applicable:false})
  assert.equal(history.result.page.complete,false);assert.ok(!JSON.stringify(history).includes('expiring'))
  const archived=compactionEvidence('ff_edit',{path:'src/parser.ts'},{status:'applied',applied:1,batch:7,archived:{id:'archive-1',persisted:true}},workspace)
  assert.deepEqual(archived.result.archived,{id:'archive-1',persisted:true})
  const captured=compactionEvidence('ff_trace',{capture:true},{snapshot:{snapshotId:'frozen-snapshot',strength:'content'}},workspace)
  assert.equal(captured.result.snapshot.snapshotId,'frozen-snapshot')
  const task=compactionEvidence('ff_project',{action:'task_update',projectId:'p1',taskId:'t1'}, {ok:true,payload:{project:{id:'p1',revision:3,status:'active'},task:{id:'t1',status:'doing',coordination:{revision:2,owner:'session-a'}}}},workspace)
  assert.equal(task.result.payload.task.coordination.owner,'session-a')
  const receiptRef='b'.repeat(64)
  assert.equal(compactionEvidence('ff_edit',{}, {status:'ticket',receiptRef,receiptComplete:false},workspace).result.receiptRef,receiptRef)
  console.log('PASS real edit/create/move metadata, JSON replay, non-commits, stale checks, identities and ephemeral cursors')
  if(process.env.DSH_BLACKHOLE_ENTRY) {
    const {RoutingCompactionEngine,recallSession,estimateEntryTokens}=await import(pathToFileURL(path.resolve(process.env.DSH_BLACKHOLE_ENTRY)))
    const {Context}=await import('@deepseek-ai/cordis')
    const ctx=new Context();for(const level of ['info','warn','debug','error'])ctx.logger[level]=()=>{}
    const engine=new RoutingCompactionEngine(ctx,{auto:false,stateDir:path.join(temp,'blackhole'),checkpointScale:0})
    const user={id:'request',role:'user',source:{kind:'user'},content:[{type:'text',text:'Fix the parser and preserve tests.\n'+'background '.repeat(10000)}]}
    const session={events,deriveEventMessage:event=>event.data.message}
    const agent={session,options:{}}
    for(const mode of ['blackhole','ledger','index']) {
      await engine.modeController.setMode(mode)
      const summary=(await engine.summarize({messages:[user,...messages]},agent)).summary[0].text
      assert.ok(summary.includes('src/renamed.ts'));assert.ok(summary.includes('edit-parser'))
      assert.equal((summary.match(/^FORGE #/gm)||[]).length,3)
      assert.ok(estimateEntryTokens(summary)<=8192)
    }
    const resultEvent=events.find(event=>event.type==='tool/result')
    assert.ok(recallSession(session,{query:`#${resultEvent.seq}`}).text.includes('edit-parser'))
    const source=recallSession(session,{query:'#1:src/parser.ts:full'}).text
    assert.ok(source.includes('export const value = 2;'))
    console.log('PASS joint Forge SDK result -> durable metadata -> all three Blackhole modes -> recall')
  } else console.log('joint Blackhole integration SKIPPED (set DSH_BLACKHOLE_ENTRY to its built lib/index.js)')
} finally {editFactory.dispose();pool.disposeAll();fs.rmSync(temp,{recursive:true,force:true})}

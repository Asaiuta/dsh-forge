import assert from 'node:assert/strict'
import { build } from 'esbuild'
import vm from 'node:vm'
let active
const React = {
 createElement(type, props, ...children) { return { type, props: { ...props, children: children.flat(Infinity).filter(x => x !== null && x !== false && x !== undefined) } } }, Fragment: 'fragment',
 useState(initial) { const h=active,i=h.i++; if(!(i in h.state))h.state[i]=typeof initial==='function'?initial():initial;return [h.state[i],v=>{h.state[i]=typeof v==='function'?v(h.state[i]):v}] },
 useRef(initial) { const h=active,i=h.i++;return h.state[i]??={current:initial} },
 useEffect(fn,deps) { const h=active,i=h.i++;if(!h.state[i]||!deps||deps.some((v,j)=>v!==h.state[i].deps[j]))h.effects.push(()=>{h.state[i]?.cleanup?.();h.state[i]={deps,cleanup:fn()}}) }, useCallback(fn){return fn}, useMemo(fn){return fn()},
}
const pending=[]
const fetch=(url,options={})=>new Promise(resolve=>pending.push({url,options,resolve:body=>resolve({ok:body.ok!==false,status:body.ok===false?409:200,text:async()=>JSON.stringify(body)})}))
const output=await build({entryPoints:['src/client/ledger-tab.tsx'],bundle:true,write:false,format:'cjs',jsx:'transform',plugins:[{name:'react-test',setup(b){b.onResolve({filter:/^@deepseek-ai\/dsh-client-ui-primitives$/},()=>({path:process.cwd()+'/tests/native-ui-fixture.cjs'}));b.onResolve({filter:/^react$/},()=>({path:'react',namespace:'test'}));b.onLoad({filter:/.*/,namespace:'test'},()=>({contents:'module.exports=globalThis.__React',loader:'js'}))}}]})
const context={module:{exports:{}},exports:{},__React:React,React,fetch,AbortController,URLSearchParams,URL,Date,crypto:globalThis.crypto,structuredClone,console,setTimeout,clearTimeout};context.exports=context.module.exports;vm.runInNewContext(output.outputFiles[0].text,context)
function mount(component,props){const instances=new Map();const h={props};function expand(node,key){if(!node||typeof node!=='object')return node;if(typeof node.type==='function'){key+=':'+(node.props.key??node.type.name);let inst=instances.get(key);if(!inst){inst={state:[],effects:[],i:0};instances.set(key,inst)}inst.i=0;active=inst;const value=node.type(node.props);inst.effects.splice(0).forEach(f=>f());return expand(value,key)}return {...node,props:{...node.props,children:(node.props?.children??[]).map((n,i)=>expand(n,key+'.'+i))}}}h.render=()=>{h.tree=expand(React.createElement(component,h.props),'root')};h.render();return h}
function nodes(t){return !t||typeof t!=='object'?[]:[t,...(t.props?.children??[]).flatMap(nodes)]}
function control(h,label){const n=nodes(h.tree).find(n=>n.props?.['aria-label']===label||(n.type==='button'&&n.props.children.join('')===label));assert.ok(n,'control '+label);return n}
// A stand-in for better-sidebar's openTab: records the seed so the contract can
// assert WHICH tab the Git page asks for, and can be told to fail.
let openCalls=[]
const fakeOpenGit=(ok=true)=>()=>{openCalls.push('git'); return ok}
function take(route){const i=pending.findIndex(p=>p.url.includes(route)&&!p.options.signal?.aborted);assert.notEqual(i,-1,route);return pending.splice(i,1)[0]}

async function flush(h){for(let i=0;i<5;i++){await new Promise(r=>setImmediate(r));h.render()}}
const project={id:'p1',workspace:'/w',name:'Project',revision:1,status:'active',tasks:[{id:'t1',title:'Inspect',status:'pending'}],links:[{taskId:'t1',batchId:8}],reports:[{id:'r1',status:'review',conclusion:'Ready',issues:[],evidence:{version:1,projectRevision:1,batches:[{id:8,nodes:[{node:'b8:n0',file:'src/x.ts',before:'a',after:'b'}]}],verification:[{id:'v1',recorded:'passed',effective:'stale',applicable:false,drifted:['src/x.ts']}]}}]}
project.todoSource={sessionId:'session-todo',callId:'call-todo',capturedAt:1,todos:[{content:'Original Todo task',status:'in_progress'}]}
const overview={actors:[{actor:'agent',batches:1}],files:[{file:'src/x.ts',count:1}],batches:1,lineChanges:{added:1,deleted:0,unavailable:0,method:'LCS'}}
const batch={id:8,ts:1,kind:'edit',actor:'agent',reason:'change',files:[],membership:'direct',attribution:{projectId:'p1',taskId:'t1'}}
const h=mount(context.module.exports.LedgerTab,{scope:{cwd:'/w'},visible:true,openGitTab:fakeOpenGit()})
// Layout contracts run before network data: navigation exists for empty workspaces.
assert.ok(nodes(h.tree).some(n => n.props?.['aria-label'] === '工程索引'), 'project index exists outside an accordion')
for (const value of ['plan','timeline','files','detail','git']) assert.ok(nodes(h.tree).some(n => n.props?.id === `forge-panel-${value}`), `panel ${value} exists`)
assert.ok(nodes(h.tree).some(n => n.props?.['data-native-tabs'] === '工程视图'), 'host SegmentedTabs owns navigation')
const nodeText = n => typeof n === 'string' || typeof n === 'number' ? String(n) : (n?.props?.children??[]).map(nodeText).join('')
assert.deepEqual(nodes(h.tree).filter(n=>n.props?.role==='tab').map(n=>nodeText(n).replace(/\d+$/,'')), ['计划','施工线','文件','详情','Git'])
for (const value of ['plan','timeline','files','detail','git','timeline']) {
 const tab=nodes(h.tree).find(n=>n.props?.id===`forge-tab-${value}`); tab.props.onClick(); await flush(h)
 const visible=nodes(h.tree).filter(n=>n.props?.role==='tabpanel'&&!n.props.hidden)
 assert.equal(visible.length,1,'only one project page is visible'); assert.equal(visible[0].props.id,`forge-panel-${value}`)
 assert.ok(!pending.some(p=>p.options.body),'tab changes never mutate data')
}
take('/forge-projects').resolve({ok:true,projects:[project]});take('/forge-ledger').resolve({ok:true,batches:[batch],total:1});await flush(h)
nodes(h.tree).find(n=>n.props?.id==='forge-tab-plan').props.onClick(); await flush(h)
assert.ok(!nodes(h.tree).some(n=>n.props?.['aria-label']==='最近计划'),'no second selection surface: the menu is the only entry')
assert.ok(!nodes(h.tree).some(n=>n.type==='button'&&[...(n.props.children??[])].join('').includes('打开这份计划')),'no duplicate open action in the plan page')
assert.ok(control(h,'最新计划任务').props.children.length===1,'the newest plan content is shown before any selection')
assert.ok(nodes(h.tree).some(n=>n.props?.['aria-label']==='最新计划'),'plan preview owns the space the list used to take')
h.props={...h.props,visible:false}; h.render(); h.props={...h.props,visible:true}; h.render(); await flush(h)
assert.ok(take('/forge-projects'),'showing the tab again reloads plans')

control(h,'选择工程').props.onChange({target:{value:'p1'}});await flush(h)
let req=take('/forge-ledger');assert.equal(new URL(req.url,'http://test').searchParams.get('projectId'),'p1');req.resolve({ok:true,batches:[batch],total:1})
for(const r of pending.splice(0))if(!r.options.signal?.aborted)r.resolve({ok:true,project,overview});await flush(h)
assert.equal(control(h,'引用的 Todo 快照').props.children.length,1,'plan references Todo snapshot')
assert.ok(nodes(h.tree).some(n=>n.type==='p'&&n.props.children.join('').includes('session-todo')),'Todo source session is visible')
assert.equal(control(h,'查看任务 Inspect').props['aria-expanded'],false,'task actions start collapsed')
control(h,'查看任务 Inspect').props.onClick();h.render();assert.equal(control(h,'查看任务 Inspect').props['aria-expanded'],true)
assert.equal(control(h,'任务完成进度').props.max,1);assert.equal(control(h,'任务完成进度').props.value,0)
assert.deepEqual(nodes(h.tree).filter(n=>n.props?.role==='tab').slice(0,3).map(nodeText),['计划1','施工线1','文件1'])
control(h,'编辑').props.onClick({currentTarget:{focus(){}}}); h.render(); control(h,'任务备注 Inspect').props.onChange({target:{value:'unsaved task draft'}}); h.render()
for(const value of ['detail','files','plan']) { nodes(h.tree).find(n=>n.props?.id===`forge-tab-${value}`).props.onClick(); await flush(h) }
assert.equal(control(h,'任务备注 Inspect').props.value,'unsaved task draft','task draft survives page switching')
nodes(h.tree).find(n=>n.props?.id==='forge-tab-detail').props.onClick(); await flush(h)
control(h,'报告结论').props.onChange({target:{value:'unsaved report draft'}}); h.render()
for(const value of ['plan','detail']) { nodes(h.tree).find(n=>n.props?.id===`forge-tab-${value}`).props.onClick(); await flush(h) }
assert.equal(control(h,'报告结论').props.value,'unsaved report draft','report draft survives page switching')
assert.ok(!pending.some(p=>p.options.body),'editing drafts and navigating never submit them')
control(h,'更多操作 Inspect').props.onChange({target:{value:'history'}});await flush(h);req=take('/forge-ledger');assert.match(req.url,/taskId=t1/);assert.match(req.url,/projectId=p1/);req.resolve({ok:true,batches:[batch],total:1});await flush(h)
control(h,'查看文件历史 src/x.ts').props.onClick();await flush(h);req=take('/forge-ledger');assert.match(req.url,/file=src%2Fx.ts/);assert.doesNotMatch(req.url,/taskId=/);req.resolve({ok:true,batches:[batch],total:1});await flush(h)
control(h,'查看批次 #8').props.onClick();await flush(h);take('/forge-ledger').resolve({ok:true,batch,nodes:[{node:'b8:n0',file:'src/x.ts',op:'update',diff:'+new',truncated:true}]});await flush(h)
control(h,'恢复节点 b8:n0 完成后版本').props.onClick();await flush(h);control(h,'回退理由').props.onChange({target:{value:'restore after'}});h.render();control(h,'预览回退').props.onClick();await flush(h);req=take('/forge-ledger');assert.equal(JSON.parse(req.options.body).selection.version,'after');assert.equal(JSON.parse(req.options.body).selection.node,'b8:n0');req.resolve({ok:true,token:'t',expiresAt:new Date(Date.now()+60000).toISOString(),preview:{status:'plan',items:[]}});await flush(h)
control(h,'查看完整快照 b8:n0').props.onClick();await flush(h)
for(const side of ['before','after']){req=take('/forge-ledger');assert.match(req.url,/node=b8%3An0/);assert.equal(new URL(req.url,'http://test').searchParams.get('side'),side);req.resolve({ok:true,snapshot:{node:'b8:n0',file:'src/x.ts',side,status:'text',hash:side,bytes:70000,total:70000,offset:0,nextOffset:32768,text:side}})}await flush(h)
control(h,'after 快照下一页').props.onClick();await flush(h);req=take('/forge-ledger');assert.match(req.url,/offset=32768/)
req.resolve({ok:true,snapshot:{node:'b8:n0',file:'src/x.ts',side:'after',status:'text',hash:'after',bytes:70000,total:70000,offset:32768,nextOffset:65536,text:'next'}});await flush(h)
control(h,'← 返回台账').props.onClick();await flush(h);control(h,'仅看未归属批次').props.onChange({target:{checked:true}});await flush(h);req=take('/forge-ledger');assert.match(req.url,/unassigned=true/);assert.doesNotMatch(req.url,/projectId=/);req.resolve({ok:true,batches:[],total:0});await flush(h)
// Git is local by default; delegation happens only on explicit user action.
openCalls=[]
nodes(h.tree).find(n=>n.props?.id==='forge-tab-git').props.onClick(); await flush(h)
assert.equal(openCalls.length,0,'entering Git never changes host tabs')
const gitReq=take('/forge-git')
const gitRepo={isRepo:true,toplevel:'/w',branch:{head:'feature/audio',upstream:'origin/main',ahead:2,behind:0},staged:[{path:'src/a.ts',origPath:null,status:'M',added:1,removed:1,binary:false}],changes:[{path:'src/a.ts',origPath:null,status:'M',added:1,removed:1,binary:false},{path:'new.ts',origPath:null,status:'U',kind:'untracked',added:null,removed:null,binary:false}],conflicts:[],total:2}
gitReq.resolve({ok:true,repo:gitRepo});await flush(h)
control(h,'查看已暂存差异 src/a.ts').props.onClick();await flush(h)
let reviewReq=take('/forge-git');assert.match(reviewReq.url,/scope=staged/);assert.match(reviewReq.url,/view=review/)
const patch='diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1 +1 @@\n-const a = 1;\n+const a = 2;\n'
// A newly loaded client can reach a still-running legacy HTTP plugin.
reviewReq.resolve({ok:true,diff:{path:'src/a.ts',before:{text:'old'},after:{text:'new'}}});await flush(h)
assert.ok(nodes(h.tree).some(n=>n.props?.role==='alert'&&n.props.children.join('').includes('重载 dsh-forge')),'legacy response explains that the backend must reload')
assert.ok(!nodes(h.tree).some(n=>n.props?.['aria-label']==='统一差异'),'legacy index/worktree data must not be misrepresented as staged review')
control(h,'重试').props.onClick();await flush(h);reviewReq=take('/forge-git')
reviewReq.resolve({ok:true,review:{path:'src/a.ts',scope:'staged',context:'changes',patch:null,identity:'broken',complete:true}});await flush(h)
assert.ok(nodes(h.tree).some(n=>n.props?.role==='alert'&&n.props.children.join('').includes('格式不完整')),'malformed patches fail before entering the cache')
control(h,'重试').props.onClick();await flush(h);reviewReq=take('/forge-git')
reviewReq.resolve({ok:true,review:{path:'src/a.ts',scope:'staged',context:'changes',patch,identity:'one',complete:true}});await flush(h)
assert.ok(!nodes(h.tree).some(n=>n.props?.role==='alert'),'a valid retry clears the error without refreshing the page')
assert.ok(nodes(h.tree).some(n=>n.type==='code'),'patch text is rendered')
control(h,'展开上下文').props.onClick();await flush(h);reviewReq=take('/forge-git');assert.match(reviewReq.url,/context=all/)
reviewReq.resolve({ok:true,review:{path:'src/a.ts',scope:'staged',context:'all',patch,identity:'two',complete:true}});await flush(h)
control(h,'仅看变更').props.onClick();await flush(h)
assert.ok(!pending.some(p=>p.url.includes('/forge-git')&&!p.options.signal?.aborted),'the same snapshot and scope reuse the bounded cache')
control(h,'查看工作区差异 src/a.ts').props.onClick();await flush(h);reviewReq=take('/forge-git');assert.match(reviewReq.url,/scope=worktree/)
reviewReq.resolve({ok:true});await flush(h)
assert.ok(nodes(h.tree).some(n=>n.props?.role==='alert'&&n.props.children.join('').includes('格式不完整')))
control(h,'查看工作区差异 new.ts').props.onClick();await flush(h)
take('/forge-git').resolve({ok:true,review:{path:'new.ts',scope:'worktree',context:'changes',patch,identity:'new-file',complete:true}});await flush(h)
assert.ok(!nodes(h.tree).some(n=>n.props?.role==='alert'),'one failed file must not poison the cache for another file')
control(h,'查看工作区差异 src/a.ts').props.onClick();await flush(h);reviewReq=take('/forge-git')
nodes(h.tree).find(n=>n.props?.id==='forge-tab-plan').props.onClick();await flush(h)
assert.equal(reviewReq.options.signal.aborted,true,'hiding Git cancels the pending diff')
reviewReq.resolve({ok:true,review:{path:'src/a.ts',scope:'worktree',context:'changes',patch,identity:'late',complete:true}});await flush(h)
nodes(h.tree).find(n=>n.props?.id==='forge-tab-git').props.onClick();await flush(h)
take('/forge-git').resolve({ok:true,repo:gitRepo});await flush(h)
assert.equal(openCalls.length,0,'returning to Git also stays local')
const hostButton=nodes(h.tree).find(n=>n.type==='button'&&n.props.className==='dfg-git-host')
hostButton.props.onClick();await flush(h);assert.equal(openCalls.length,1,'the explicit host button delegates once')
assert.ok(!pending.some(p=>p.options.body),'review does not mutate the repository')
console.log('run-ledger-navigation: project navigation + Git local review, scope, context, cache isolation, legacy/malformed response retries, cancellation and explicit delegation passed')

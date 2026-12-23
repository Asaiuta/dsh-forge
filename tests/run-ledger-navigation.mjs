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
function take(route,post=false,contains=''){const i=pending.findIndex(p=>p.url.includes(route)&&p.url.includes(contains)&&!p.options.signal?.aborted&&(!post||p.options.body!==undefined));assert.notEqual(i,-1,route);return pending.splice(i,1)[0]}

async function flush(h){for(let i=0;i<5;i++){await new Promise(r=>setImmediate(r));h.render()}}
const batch = (id, sessionId, agentName, parentAgentName) => ({ id, ts:id, kind:'edit', actor:sessionId, reason:'change '+id, files:[], dsh:{sessionId,agentId:agentName,agentName,...(parentAgentName?{parentAgentName}:{})} })
const h=mount(context.module.exports.LedgerTab,{scope:{cwd:'/w',sessionId:'session-root'},visible:true,openGitTab:fakeOpenGit()})
const nodeText = n => typeof n === 'string' || typeof n === 'number' ? String(n) : (n?.props?.children??[]).map(nodeText).join('')
assert.deepEqual(nodes(h.tree).filter(n=>n.props?.role==='tab').map(nodeText),['计划','施工线','文件','详情','Git'])
assert.ok(!nodes(h.tree).some(n=>n.props?.['aria-label']==='工程索引'))
let req=take('/forge-ledger');assert.equal(new URL(req.url,'http://test').searchParams.get('sessionId'),'session-root')
const rootBatch=batch(8,'session-root','lead'),childBatch=batch(7,'session-child','parser','lead')
req.resolve({ok:true,workspace:'/w',batches:[rootBatch,childBatch],total:2,actors:['session-root','session-child'],signers:[{sessionId:'session-root',agentId:'lead',agentName:'lead'},{sessionId:'session-child',agentId:'parser',agentName:'parser',parentAgentName:'lead'}]});await flush(h)
assert.match(nodeText(h.tree),/父代理 lead/);assert.match(nodeText(h.tree),/子代理 parser · 父代理 lead/)
const signer=control(h,'实际署名'), signerOptions=signer.props.children.filter(node=>node?.type==='option')
assert.ok(signerOptions.some(option=>nodeText(option)==='父代理 lead'));assert.ok(signerOptions.some(option=>nodeText(option)==='子代理 parser · 父代理 lead'))
signer.props.onChange({target:{value:'session-child'}});h.render()
const search=nodes(h.tree).find(n=>n.type==='form'&&n.props['aria-label']==='台账筛选');search.props.onSubmit({preventDefault(){}});await flush(h)
req=take('/forge-ledger');assert.equal(new URL(req.url,'http://test').searchParams.get('sessionId'),'session-root');assert.equal(new URL(req.url,'http://test').searchParams.get('actor'),'session-child')
req.resolve({ok:true,workspace:'/w',batches:[childBatch],total:1,actors:['session-child'],signers:[{sessionId:'session-child',agentId:'parser',agentName:'parser',parentAgentName:'lead'}]});await flush(h)
control(h,'查看批次 #7').props.onClick();await flush(h);req=take('/forge-ledger');assert.equal(new URL(req.url,'http://test').searchParams.get('sessionId'),'session-root');assert.equal(new URL(req.url,'http://test').searchParams.get('batch'),'7')
req.resolve({ok:true,batch:childBatch,nodes:[{node:'b7:n0',file:'src/x.ts',op:'update',diff:'+new'}]});await flush(h)
control(h,'查看完整快照 b7:n0').props.onClick();await flush(h)
for(const side of ['before','after']){req=take('/forge-ledger');const url=new URL(req.url,'http://test');assert.equal(url.searchParams.get('sessionId'),'session-root');assert.equal(url.searchParams.get('node'),'b7:n0');assert.equal(url.searchParams.get('side'),side);req.resolve({ok:true,snapshot:{node:'b7:n0',file:'src/x.ts',side,status:'text',hash:side,bytes:70000,total:70000,offset:0,nextOffset:32768,text:side}})}await flush(h)
control(h,'after 快照下一页').props.onClick();await flush(h);req=take('/forge-ledger');assert.equal(new URL(req.url,'http://test').searchParams.get('sessionId'),'session-root');assert.equal(new URL(req.url,'http://test').searchParams.get('offset'),'32768');req.resolve({ok:true,snapshot:{node:'b7:n0',file:'src/x.ts',side:'after',status:'text',hash:'after',bytes:70000,total:70000,offset:32768,nextOffset:65536,text:'next'}});await flush(h)
control(h,'回退节点 b7:n0').props.onClick();await flush(h);control(h,'回退理由').props.onChange({target:{value:'restore after'}});h.render();control(h,'预览回退').props.onClick();await flush(h);req=take('/forge-ledger',true);assert.equal(JSON.parse(req.options.body).sessionId,'session-root');assert.equal(JSON.parse(req.options.body).selection.node,'b7:n0');req.resolve({ok:true,token:'t',expiresAt:new Date(Date.now()+60000).toISOString(),preview:{status:'plan',items:[]}});await flush(h)
control(h,'确认回退').props.onClick();await flush(h);req=take('/forge-ledger',true);assert.equal(JSON.parse(req.options.body).sessionId,'session-root');assert.equal(JSON.parse(req.options.body).token,'t');req.resolve({ok:true,result:{status:'applied',newBatch:9,dryRun:false}});await flush(h)
req=take('/forge-ledger');req.resolve({ok:true,workspace:'/w',batches:[childBatch],total:1,actors:['session-child'],signers:[{sessionId:'session-child',agentId:'parser',agentName:'parser',parentAgentName:'lead'}]});await flush(h)
control(h,'取消回退').props.onClick();h.render();control(h,'← 返回台账').props.onClick();await flush(h);control(h,'查看批次 #7').props.onClick();await flush(h);const staleDetail=take('/forge-ledger',false,'batch=7');h.props={...h.props,scope:{cwd:'/w',sessionId:'session-other'}};h.render();await flush(h);assert.equal(staleDetail.options.signal.aborted,true);staleDetail.resolve({ok:true,batch:childBatch,nodes:[]});await flush(h);req=take('/forge-ledger',false,'limit=50');assert.equal(new URL(req.url,'http://test').searchParams.get('sessionId'),'session-other');req.resolve({ok:true,workspace:'/w',batches:[],total:0});await flush(h)
// Git review remains read-only, and the external host tab opens only on request.
openCalls=[];nodes(h.tree).find(n=>n.props?.id==='forge-tab-git').props.onClick();await flush(h);assert.equal(openCalls.length,0);const gitReq=take('/forge-git');assert.equal(new URL(gitReq.url,'http://test').searchParams.get('workspace'),'/w')
const gitRepo={isRepo:true,toplevel:'/w',branch:{head:'feature/audio',upstream:'origin/main',ahead:2,behind:0},staged:[{path:'src/a.ts',origPath:null,status:'M',added:1,removed:1,binary:false}],changes:[],conflicts:[],total:1}
gitReq.resolve({ok:true,repo:gitRepo});await flush(h);control(h,'查看已暂存差异 src/a.ts').props.onClick();await flush(h);const reviewReq=take('/forge-git');assert.match(reviewReq.url,/scope=staged/);assert.match(reviewReq.url,/view=review/)
const patchText='diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1 +1 @@\n-const a = 1;\n+const a = 2;\n'
reviewReq.resolve({ok:true,review:{path:'src/a.ts',scope:'staged',context:'changes',patch:patchText,identity:'one',complete:true}});await flush(h);assert.ok(nodes(h.tree).some(n=>n.type==='code'))
assert.ok(!pending.some(p=>p.options.body),'navigation and Git review never mutate project or repository data')
const hostButton=nodes(h.tree).find(n=>n.type==='button'&&n.props.className==='dfg-git-host');hostButton.props.onClick();assert.equal(openCalls.length,1)
console.log('run-ledger-navigation: session signer filtering, session-bound detail/snapshots/rollback, project navigation and read-only Git passed')

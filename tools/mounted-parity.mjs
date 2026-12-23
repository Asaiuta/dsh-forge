/** DSH 0.3 offline task accounting. Never initializes a provider, sends requests or reads sessions. */
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { spawnSync } from 'node:child_process'
import { pathToFileURL } from 'node:url'
import { parseArgs } from 'node:util'
import { build } from 'esbuild'
import { getEncoding } from 'js-tiktoken'
import { createNativeParityHost, resolveHostModules } from './native-parity-host.mjs'
import { cases, fixture } from './native-parity-cases.mjs'

const { values: args } = parseArgs({ options: {
  host: {type:'string'}, exe: {type:'string'}, json: {type:'string'}, corpus: {type:'string', default:'src-ng'},
  tokenizer: {type:'string'}, python: {type:'string', default:'python'}, adapter: {type:'string'},
} })
const modules = resolveHostModules(args.host)
const exe = path.resolve(args.exe ?? process.env.DSH_FORGE_NG_SIDECAR ?? 'rust_indexer/bin/dsh_forge_indexer.exe')
const load = file => import(pathToFileURL(path.resolve(modules, file)).href)
const { createScope } = await load('@deepseek-ai/dsh-scope/lib/index.js')
const observation = await load('@deepseek-ai/dsh-fs-observation-policy/lib/index.js')
const { convertResponsesTools } = await load(args.adapter ?? '@earendil-works/pi-ai/dist/api/openai-responses-shared.js')
const digest = bytes => createHash('sha256').update(bytes).digest('hex')
const enc = getEncoding('o200k_base')
const strings = [], memo = new Map()
function ref(value) {
  const s = typeof value === 'string' ? value : JSON.stringify(value)
  if (!memo.has(s)) { memo.set(s, strings.length); strings.push(s) }
  return memo.get(s)
}
function tokenize() {
  const result = {o200k:strings.map(s => enc.encode(s, [], []).length)}
  if (args.tokenizer) {
    // Only a local tokenizer.json is accepted. No model downloads.
    const script = 'import json, sys\nfrom tokenizers import Tokenizer\nt = Tokenizer.from_file(sys.argv[1])\nif hasattr(t,"compile"): t = t.compile()\nprint(json.dumps([len(x.ids) for x in t.encode_batch(json.loads(sys.stdin.buffer.read()),add_special_tokens=False)]))'
    const p = spawnSync(args.python, ['-c', script, path.resolve(args.tokenizer)], {
      windowsHide:true, input:JSON.stringify(strings), encoding:'utf8', maxBuffer:32*1024*1024,
    })
    if (p.error || p.status) throw p.error ?? new Error(p.stderr)
    result.local = JSON.parse(p.stdout)
    assert.equal(result.local.length, strings.length)
  }
  return result
}
function padded(schema, value) {
  if (value == null) return null
  if (schema.anyOf) return padded(schema.anyOf.find(v => v.type !== 'null'), value)
  if (Array.isArray(value)) return value.map(v => padded(schema.items, v))
  if (typeof value !== 'object' || !schema.properties) return value
  return Object.fromEntries(Object.entries(schema.properties).map(([key, field]) => [key, padded(field, value[key])]))
}
const sandbox = mkdtempSync(path.join(tmpdir(), 'forge-mounted-'))
const previousData = process.env.DSH_FORGE_DATA_DIR
const pluginFile = path.join(sandbox, 'plugin.mjs')
const requireAtHost = createRequire(path.resolve(modules, '..', 'forge-test.cjs'))
const surfaces = {}, tasks = {}, checks = {}, samples = {}
const modes = ['workspace-write', 'danger-full-access']
const ordinary = cases.filter(c => !['search-context', 'replace-directory'].includes(c.id))
const query = query => ({ name:'forge_query', args:{query} })
let plugin, packages
async function mount(label, files, mode = 'danger-full-access') {
  const root = path.join(sandbox, label)
  for (const [name, content] of Object.entries(files)) {
    const file = path.join(root, name)
    mkdirSync(path.dirname(file), {recursive:true}); writeFileSync(file, content)
  }
  const host = await createNativeParityHost({root, modules, nativeMode: mode})
  const { context, prompt, registry, forks } = host
  packages = host.surface.packages
  forks.push(context.plugin(observation))
  await new Promise(resolve => setImmediate(resolve))
  const agent = { id:label, session:{id:label,header:{id:label,cwd:root},mode,surface:{contentGeneration:0}} }
  const scope = createScope(context, agent)
  agent.ctx = scope.ctx
  context.provide('commands',{register:()=>()=>{}})
  context.provide('agents',{list:()=>[agent]})
  let serial=0
  const surface = () => {
    const schemas = registry.getAll(agent).map(host.project)
    const guidance = prompt.sections.toSorted((a,b) => a.order-b.order)
      .map(s => typeof s.text==='function' ? s.text({scope:agent}) : s.text).filter(Boolean).join('\n\n')
    return {schemas, guidance}
  }
  const call = async ({name,args}) => {
    const tool = registry.get(name, agent)
    assert.ok(tool, `${name} unavailable in ${label}`)
    const exec = {agent,name,arguments:args,token:Symbol(name),callId:'call-'+(++serial),signal:AbortSignal.timeout(60000)}
    const value = structuredClone(await tool.execute(args,exec))
    const result = {content:tool.output.render(args,value),value,isError:false}
    result.content = tool.finalizeContent?.(exec,result) ?? result.content
    context.emit('tools/result',exec,result)
    return {name,args,value,text:result.content.map(p=>p.text).join('\n'),exec,result}
  }
  return {
    root,agent,context,surface,call,
    async enable() {
      forks.push(context.plugin(plugin,{sidecarPath:exe}))
      await new Promise(resolve => setImmediate(resolve))
      context.emit('agent/created',{agent})
      await new Promise(resolve => setImmediate(resolve))
      assert.ok(registry.get('forge_query', agent))
    },
    async close() {context.emit('agent/disposed',{agent}); await scope.dispose(); await host.close()},
  }
}
function meter(host) {
  const turns = []
  return {
    async turn(...plan) {
      const face = host.surface(), calls=[]
      for (const entry of plan) calls.push(await host.call(entry))
      turns.push({...face,calls}); return calls
    },
    finish(name) {
      for (const strict of [false,true]) {
        const history = []
        tasks[name + (strict ? '/strict' : '/sdk')] = [...turns,{...host.surface(),calls:[]}].map(turn => {
          const schemas = strict ? convertResponsesTools(turn.schemas,{strict:true}) : turn.schemas
          const calls = turn.calls.map(({name,args})=>{
            const tool = schemas.find(s=>s.name===name); assert.ok(tool)
            return {name,args:strict ? padded(tool.parameters,args) : args}
          })
          const row = {schema:ref(schemas),guide:ref(turn.guidance),history:ref(history.length ? history : ''),
            emitted:ref(calls.length ? calls : ''),args:calls.map(c=>ref(c.args)),results:turn.calls.map(c=>ref(c.text))}
          calls.forEach((call,i) => history.push({call,result:turn.calls[i].text}))
          return row
        })
      }
    },
  }
}
function capture(label, {schemas, guidance}) {
  surfaces[label] = {schemas:ref(schemas),guide:ref(guidance),strict:ref(convertResponsesTools(schemas,{strict:true})),
    perTool:Object.fromEntries(schemas.map(tool=>[tool.name,ref(tool)]))}
}
function totals(tokens) {
  const prices = {}
  for (const [name, face] of Object.entries(surfaces)) {
    const schema=tokens[face.schemas], guide=tokens[face.guide]
    prices[name] = {schema,guide,total:schema+guide,strict:tokens[face.strict]+guide,
      perTool:Object.fromEntries(Object.entries(face.perTool).map(([op,id])=>[op,tokens[id]]))}
  }
  const costs = {}
  for (const [name, turns] of Object.entries(tasks)) {
    const row = {calls:0,turns:turns.length-1,args:0,result:0,staticCost:0,history:0,emitted:0,total:0}
    for (const t of turns) {
      row.calls+=t.args.length; row.staticCost+=tokens[t.schema]+tokens[t.guide]
      row.history+=tokens[t.history]; row.emitted+=tokens[t.emitted]
      for (const key of t.args) row.args+=tokens[key]
      for (const key of t.results) row.result+=tokens[key]
    }
    // The final request carries one complete copy of the transcript. All
    // earlier prefixes are repeat cost, already included in history.
    row.historyOnce = tokens[turns.at(-1).history]
    row.repeatedHistory = row.history - row.historyOnce
    row.total=row.staticCost+row.history+row.emitted
    costs[name]=row
  }
  const paired = {}
  for (const mode of modes) for (const format of ['sdk', 'strict']) {
    const sum = (suite, arm) => suite.reduce((n, c) => n + costs[`${mode}/${c.id}/${arm}/${format}`].total, 0)
    const compare = suite => {
      const native = sum(suite, 'native'), forge = sum(suite, 'forge')
      return { native, forge, savedPct: Number((100 * (1 - forge / native)).toFixed(2)) }
    }
    paired[`${mode}/${format}`] = { all: compare(cases), ordinary: compare(ordinary) }
  }
  return {surfaces:prices, tasks:costs, paired, samples:Object.fromEntries(Object.entries(samples).map(([k,i])=>[k,tokens[i]]))}
}
async function paired(mode) {
  for (const test of cases) {
    const evidence=[]
    for (const arm of ['native','forge']) {
      const host=await mount(`${mode}-${test.id}-${arm[0]}`,fixture,mode)
      try {
        if (arm==='forge') await host.enable()
        const m=meter(host)
        evidence.push(await test.run(arm,m.turn,host.root))
        m.finish(`${mode}/${test.id}/${arm}`)
      } finally {await host.close()}
    }
    assert.deepEqual(...evidence); checks[`${mode}/${test.id}`]=true
  }
}

// Keep dependent calls and their growing history separate from the nine
// paired cases. Only the batch arm assumes every term is known up front.
async function repeatedSearch(mode) {
  const terms = Array.from({ length: 12 }, (_, i) => `ID_${i} =`)
  const files = { ...fixture, 'src/data.ts': terms.map((term, i) => `export const ${term} ${i};`).join('\n') }
  for (const arm of ['native', 'forge']) for (const style of ['serial', 'batch']) {
    const host = await mount(`${mode}-${style}-${arm}`, files, mode)
    try {
      if (arm === 'forge') await host.enable()
      const m = meter(host), lines = []
      for (const group of style === 'batch' ? [terms] : terms.map(t => [t])) {
        const [r] = await m.turn(arm === 'forge'
          ? query(`search(${JSON.stringify(group.length === 1 ? group[0] : group)},path="src")`)
          : { name: 'grep', args: { pattern: group.join('|'), path: 'src' } })
        if (arm === 'forge') assert.equal(r.value.complete, true)
        for (const term of group) assert.ok(r.text.includes(term))
        for (const row of r.value.items ?? r.value.matches) lines.push(row.lineNumber ?? row.line)
      }
      assert.deepEqual(lines.sort((a,b) => a-b), terms.map((_, i) => i+1))
      m.finish(`${mode}/search-${style}/${arm}`)
    } finally { await host.close() }
  }
}
async function routing() {
  for (const mode of modes) {
    const host=await mount(mode,{'a.ts':'x\nx\n'},mode)
    try {
      capture(mode+'/native',host.surface()); await host.enable()
      const has = name=>host.surface().schemas.some(s=>s.name===name)
      assert.ok(!has('forge_resolve') && !has('forge_file') && has('write'))
      if (mode === 'workspace-write') assert.ok(has('edit') && has('apply_patch'))
      const initial = host.surface()
      capture(mode+'/initial',initial)
      await host.call({name:'forge_discover',args:{packs:['file_ops','governance','project','verify']}})
      assert.ok(has('forge_file') && has('forge_verify'))
      if (mode === 'workspace-write') assert.ok(has('write') && has('edit'))
      assert.equal(has('apply_patch'),mode==='workspace-write')
      capture(mode+'/expanded',host.surface())
      if (mode==='danger-full-access') {
        await host.call(query('read("a.ts")'))
        const decision=await host.call({name:'forge_edit',args:{files:[{path:'a.ts',steps:[{find:'x',text:'y'}]}],reason:'change second line'}})
        assert.equal(decision.value.status,'ticket'); assert.ok(has('forge_resolve'))
        host.context.emit('session/event',host.agent.session,{type:'turn/end',data:{turn:1}})
        assert.deepEqual(host.surface(),initial)
        await host.call({name:'forge_discover',args:{packs:['resolve']}})
        await host.call({name:'forge_resolve',args:{ticket:decision.value.ticket, choice:'1'}})
        assert.equal(readFileSync(path.join(host.root,'a.ts'),'utf8'),'x\ny\n')
      }
      host.context.emit('session/event',host.agent.session,{type:'turn/end',data:{turn:2}})
      assert.deepEqual(host.surface(),initial, 'turn end must restore the initial tools and approvals')
      capture(mode+'/released',host.surface())
      checks[mode]=true
    } finally {await host.close()}
  }
}
async function corpus() {
  const files=Object.fromEntries(readdirSync(args.corpus).filter(f=>f.endsWith('.ts')&&!f.endsWith('.d.ts')).sort()
    .map(f=>['src-ng/'+f,readFileSync(path.join(args.corpus,f),'utf8').replaceAll('\r\n','\n')]))
  const host=await mount('corpus',files)
  try {
    checks.corpus={sha256:digest(JSON.stringify(files)),files:Object.keys(files).length}
    await host.enable()
    for (const word of ['forge_query','throw new Error']) {
      const expected=Object.entries(files).flatMap(([f,body])=>body.split('\n').flatMap((s,i)=>
        (word===word.toLowerCase()?s.toLowerCase():s).includes(word) ? [f+':'+(i+1)] : [])).sort()
      assert.ok(expected.length)
      for (const suffix of ['', ' | project(path,line)', ' | groupBy(path)', ' | count()']) {
        const m=meter(host), rows=[]
        let cursor
        do {
          const options = suffix.includes('count')||suffix.includes('groupBy') ? '' : ',limit=200'
          const [r]=await m.turn(query(`search(${JSON.stringify(word)}${options}${cursor ? ',cursor='+JSON.stringify(cursor) : ''})${suffix}`))
          const metadata=r.value.sources[0]
          assert.equal(metadata.scanComplete,true); assert.equal(metadata.matchedTotal,expected.length)
          rows.push(...r.value.items);cursor=metadata.nextCursor
          if (!cursor) assert.equal(r.value.complete,true)
        } while(cursor)
        if (suffix.includes('count')) assert.deepEqual(rows,[{count:expected.length}])
        else if (suffix.includes('groupBy')) assert.deepEqual(Object.fromEntries(rows.map(r=>[r.path,r.count])),
          Object.fromEntries(Object.entries(Object.groupBy(expected,s=>s.split(':')[0])).map(([p,sites])=>[p,sites.length])))
        else assert.deepEqual(rows.map(r=>r.path+':'+r.line).sort(),expected)
        m.finish('corpus/'+word+suffix)
      }
      checks.corpus[word]=expected.length
    }
  } finally {await host.close()}
}
async function refactor() {
  const callers=Array.from({length:12},(_,i)=>'use'+i+'.ts')
  const files={'lib.ts':'export function calc(x:number, n=0){return x+n}\n',...Object.fromEntries(callers.map((f,i)=>[f,`import {calc} from "./lib";\nexport const v = calc(${i});\n`]))}
  for (const review of [true,false]) {
    const name=review?'review':'direct', host=await mount(name,files)
    try {
      await host.enable(); const m=meter(host)
      const task=query('unitCallers("lib.ts#calc") | stageEdit(appendArg="3")'), reason='Pass 3 to calc at each call site'
      if (!review) task.args.reason=reason
      const [r]=await m.turn(task)
      if (review) {
        for (const f of callers) {assert.equal(readFileSync(path.join(host.root,f),'utf8'),files[f]);assert.ok(r.text.includes(f))}
        const {capsuleId}=r.value.items[0]; assert.ok(capsuleId && r.text.includes(capsuleId))
        await m.turn({name:'forge_edit',args:{capsuleId,reason}})
      }
      for (const f of callers) assert.equal(readFileSync(path.join(host.root,f),'utf8'),files[f].replace(');',', 3);'))
      m.finish(name); checks[name]=true
    } finally {await host.close()}
  }
}
async function mechanisms() {
  const source=Array.from({length:120},(_,i)=>`export const key${i} = "value ${i}";`).join('\n')
  const log=Array.from({length:900},(_,i)=>`test ${i} ${i===450?'ERROR expected 1 got 0':'passed this test'} ...`).join('\n')+'\n'
  const host=await mount('mechanisms',{'input.ts':source,'check.log':log,'sample.test.mjs':"import test from 'node:test'\ntest('addition',()=>{if(1+1!==2)throw Error('sum')})\n"})
  try {
    await host.enable()
    const {agent,context}=host, m=meter(host)
    const read=query('read("input.ts:1-120")')
    const first=await host.call(read), callId=first.exec.callId
    assert.equal(first.value.items[0].text,source)
    const message={id:'read-result',role:'tool',toolCallId:callId,source:{kind:'tool',callId},content:first.result.content,isError:false}
    context.emit('session/event',agent.session,{type:'tool/result',data:{message}})
    // Inert local generator is the complete continuation. No provider exists in this host.
    const messages=[{role:'assistant',source:{kind:'model'},content:[{type:'tool-call',name:read.name,id:callId,arguments:JSON.stringify(read.args)}]},message]
    const stream=await context.waterfall('llm/stream',{sessionId:agent.session.id,messages},async function*(){yield {type:'finish',reason:{kind:'tool-calls'}}})
    for await (const chunk of stream) assert.equal(chunk.type,'finish')
    const repeated=await host.call(read)
    assert.match(repeated.text,/Unchanged read/); assert.deepEqual(repeated.value,first.value)
    samples.initialRead=ref(first.text); samples.repeatedRead=ref(repeated.text)
    agent.session.surface.contentGeneration++
    assert.equal((await host.call(read)).text,first.text)
    const [summary]=await m.turn({name:'forge_bash',args:{command:'cat check.log'}})
    assert.equal(summary.value.stdout,log); assert.ok(summary.text.includes('ERROR expected 1 got 0'))
    context.emit('session/event',agent.session,{type:'turn/end',data:{turn:1}})
    const [slice]=await m.turn({name:'forge_bash_output',args:{outputRef:summary.value.outputRef,stream:'stdout',offset:12000,limit:256}})
    assert.equal(slice.value.stdout,log.slice(12000,12256))
    const full=await host.call({name:'forge_bash',args:{command:'cat check.log',outputMode:'full'}})
    samples.fullLog=ref(full.text); samples.summaryLog=ref(summary.text)
    const [verified]=await m.turn({name:'forge_bash',args:{command:'node --test --test-reporter=tap sample.test.mjs',check:['tap','input.ts','sample.test.mjs']}})
    assert.equal(verified.value.verification.status,'passed'); assert.equal(verified.value.verification.archived,true)
    const [failed]=await m.turn({name:'forge_bash',args:{command:'node --check input.ts.invalid',check:['process','input.ts']}})
    assert.equal(failed.value.verification.status,'failed'); assert.notEqual(failed.value.exitCode,0)
    for (let i=1;i<=8;i++) {
      const [hit]=await m.turn(query(`search("key${i} =") | project(path,line)`))
      assert.deepEqual(hit.value.items,[{path:'input.ts',line:i+1}])
    }
    m.finish('long-session'); checks.mechanisms=true
  } finally {await host.close()}
}
try {
  process.env.DSH_FORGE_DATA_DIR=path.join(sandbox,'ledger')
  // Use the extracted host SDK, including its real native registry and schema projector.
  await build({entryPoints:['src-ng/index.ts'],bundle:true,platform:'node',format:'esm',outfile:pluginFile,
    plugins:[{name:'host-sdk',setup(b){b.onResolve({filter:/^@deepseek-ai\//},({path:name})=>({path:pathToFileURL(requireAtHost.resolve(name)).href,external:true}))}}]})
  plugin=await import(pathToFileURL(pluginFile).href)
  await routing()
  for (const mode of modes) { await paired(mode); await repeatedSearch(mode) }
  await corpus(); await refactor(); await mechanisms()
  const metrics=Object.fromEntries(Object.entries(tokenize()).map(([key,tokens])=>[key,totals(tokens)]))
  const report={checks,packages,metrics,ordinaryCases:ordinary.map(c=>c.id),fixtureSha256:digest(JSON.stringify(fixture)),bundleSha256:digest(readFileSync(pluginFile)),binarySha256:digest(readFileSync(exe)),
    ...(args.tokenizer ? {tokenizerSha256:digest(readFileSync(args.tokenizer))}:{}),
    scope:'Offline scripted turns including final carry. Strict null padding is a projection. Model reasoning, provider envelopes and actual cache savings are unmeasured.'}
  if (args.json) writeFileSync(args.json,JSON.stringify(report,null,2)+'\n',{flag:'wx'})
  console.log(JSON.stringify({checks,totals:Object.fromEntries(Object.entries(metrics).map(([k,v])=>[k,v.paired]))},null,2))
} finally {
  if (previousData===undefined) delete process.env.DSH_FORGE_DATA_DIR
  else process.env.DSH_FORGE_DATA_DIR=previousData
  rmSync(sandbox,{recursive:true,force:true})
}

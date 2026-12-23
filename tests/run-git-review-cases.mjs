import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
import { EventEmitter } from 'node:events'
import { runGit, gitService } from './lib/git-fixture.mjs'
import { readGitReview } from '../src/git-review.ts'
import { readGitStatus } from '../src/git-reader.ts'
import { createGitHandler } from '../src/http-plugin.ts'
import { parsePatch, readReviewResponse } from '../src/client/git-view-model.ts'
const root=await fs.mkdtemp(path.join(os.tmpdir(),'dsh-forge-git-review-edge-'))
try {
const run=(args,options)=>runGit(args,options)
const git=async args=>{const r=await runGit(args,{cwd:root});assert.equal(r.exitCode,0,r.stderr);return r}
await git(['init','-b','main'])
await fs.writeFile(path.join(root,'new.ts'),'const value = 1;')
await git(['add','.'])
const initial=await readGitStatus(root,run)
assert.equal(initial.branch.initial,true)
const first=await readGitReview(root,'new.ts',run,{scope:'staged'})
assert.equal(parsePatch(first.patch).added,1)
assert.ok(parsePatch(first.patch).rows.some(r=>r.kind==='note'))
const commit=message=>git(['-c','user.name=Fixture','-c','user.email=fixture@localhost','-c','core.hooksPath=/dev/null','commit','-am',message])
await commit('initial')
await git(['checkout','-b','other'])
await fs.writeFile(path.join(root,'new.ts'),'const value = 2;\n');await commit('other')
await git(['checkout','main'])
await fs.writeFile(path.join(root,'new.ts'),'const value = 3;\n');await commit('main')
const merged=await runGit(['-c','user.name=Fixture','-c','user.email=fixture@localhost','merge','other'],{cwd:root})
assert.equal(merged.exitCode,1)
const conflicted=await readGitStatus(root,run)
assert.equal(conflicted.conflicts.length,1)
assert.equal(conflicted.staged.length,0)
const conflict=await readGitReview(root,'new.ts',run,{scope:'conflict'})
assert.ok(conflict.patch.includes('<<<<<<<'))
assert.ok(conflict.patch.includes('const value = 3'))
assert.ok(conflict.patch.includes('const value = 2'))

const handler=createGitHandler(()=>gitService)
async function request(query) {
  const req=Readable.from([]);req.method='GET';req.url='/forge-git?'+new URLSearchParams({workspace:root,...query})
  const out={};await handler(req,{writeHead(code){out.code=code},end(body){out.body=JSON.parse(body)}});return out
}
const response=await request({file:'new.ts',view:'review',scope:'conflict'})
assert.equal(response.code,200);assert.equal(response.body.review.complete,true)
const expected={path:'new.ts',scope:'conflict',context:'changes'}
assert.deepEqual(readReviewResponse(response.body,expected),response.body.review,'the real HTTP review satisfies the client boundary')
for (const malformed of [null, {}, {review:null}, {review:{}}, {review:{...response.body.review,patch:null}}, {review:{...response.body.review,identity:''}}, {review:{...response.body.review,complete:false}}]) {
  assert.throws(()=>readReviewResponse(malformed,expected),/格式不完整/)
}
assert.throws(()=>readReviewResponse({ok:true,diff:{path:'new.ts'}},expected),/重载 dsh-forge/)
for(const field of ['path','scope','context'])assert.throws(()=>readReviewResponse({review:{...response.body.review,[field]:'mismatch'}},expected),/不一致/)
assert.equal(readReviewResponse({review:{...response.body.review,patch:''}},expected).patch,'','an empty but valid patch is still a successful review')
assert.equal((await request({file:'new.ts',view:'review',scope:'invalid'})).code,400)

// Aborting an HTTP read reaches the host process signal; output over budget fails closed.
let signal, resolveChild
const service={spawn(spec){signal=spec.signal;return {done:new Promise(resolve=>{resolveChild=resolve}),collected:{stdout:{readFrom(){return {text:'',lossy:true}}}}}}}
const req=Readable.from([]);req.method='GET';req.url='/forge-git?'+new URLSearchParams({workspace:root})
const res=new EventEmitter();let result;res.writeHead=()=>{};res.end=body=>{result=JSON.parse(body)}
const pending=createGitHandler(()=>service)(req,res)
req.emit('aborted');assert.equal(signal.aborted,true)
resolveChild({exitCode:0});await pending
assert.equal(result.ok,false);assert.match(result.error,/输出超过/)
assert.equal(req.listenerCount('aborted'),0);assert.equal(res.listenerCount('close'),0)
console.log('PASS Git edge cases: unborn HEAD, no-final-newline, conflict, HTTP review and client validation, scope validation, cancellation and output cap')
} finally {
  await fs.rm(root, { recursive: true, force: true })
}

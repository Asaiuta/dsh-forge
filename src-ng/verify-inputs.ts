/** The sidecar only parses source already authorized and hashed by the host. */
import { statSync } from 'node:fs'
import { isBuiltin } from 'node:module'
import path from 'node:path'
import { canonicalTarget, readBoundedFile, within } from './fs-paths.ts'
import { sha256Bytes, matchesInput, type DependencyScope } from '../src/verification.ts'
import type { ForgeExec } from './exec.ts'

const MiB = 1024 * 1024
const MAX_DEPENDENCIES = 64
const MAX_PROBES = 256
const MAX_DEPTH = 8
const MAX_SOURCE = MiB / 2
const canParse = /\.(?:[cm]?[jt]s|[jt]sx|py)$/i

type Input = { file:string, hash:string|null, bytes?:number }
type Import = { spec:string, require:boolean, names?:string[] }
type Source = { file:string, content:Buffer, depth:number, pythonRoot?:string }
type Follow = (target:string, depth:number, pythonRoot?:string) => Promise<boolean>

async function firstFile(files:string[], depth:number, follow:Follow):Promise<boolean> {
  for (const file of files) if (await follow(file,depth)) return true
  return false
}

// Directory entry points are read from the very bytes recorded as inputs.
// Keep direct files ahead of package.json and the package main ahead of index.
async function javascriptImport(root:string, source:Source, entry:Import, follow:Follow,
  manifests:Map<string,Buffer>, scope:DependencyScope):Promise<boolean> {
  const {spec}=entry
  if (isBuiltin(spec)) return true
  if (!/^\.\.?(?:\/|$)/.test(spec) || /[\x00-\x1f\\:?#%]/.test(spec)) return false
  const depth=source.depth+1
  const file=path.resolve(path.dirname(path.resolve(root,source.file)),spec)
  if (!within(root,file)) return false
  const directoryOnly=/(?:^|\/)\.\.?$|\/$/.test(spec)
  const candidates=entry.require ? ['.js','.json','.node'] : ['.ts','.tsx','.js','.jsx']
  const extensions=(base:string)=>candidates.map(ext=>base+ext)
  if (!directoryOnly) {
    const direct=[file]
    if (entry.require || !path.extname(file)) direct.push(...extensions(file))
    else if (/\.[cm]?js$/.test(file) && /\.(?:[cm]?ts|tsx)$/i.test(source.file)) {
      direct.push(file.slice(0,-2)+'ts')
      if (file.endsWith('.js')) direct.push(file.slice(0,-2)+'tsx')
    }
    if (await firstFile(direct,depth,follow)) return true
  }
  if (!entry.require && path.extname(file)) return false
  if (entry.require) {
    const manifest=path.join(file,'package.json')
    if (await follow(manifest,depth)) {
      const bytes=manifests.get(manifest)
      if (!bytes || bytes.length>MAX_SOURCE) {scope.limited=true; return false}
      let main:unknown
      try { main=JSON.parse(new TextDecoder('utf-8',{fatal:true}).decode(bytes)).main }
      catch { scope.limited=true; return false }
      if (main) {
        if (typeof main!=='string' || main.length>1024 || path.isAbsolute(main) || /[\x00-\x1f\\:]/.test(main)) {
          scope.limited=true
          return false
        }
        const target=path.resolve(file,main)
        if (!within(root,target)) {scope.limited=true; return false}
        if (await firstFile([target,...extensions(target),...extensions(path.join(target,'index'))],depth,follow)) return true
      }
    }
  }
  return firstFile(extensions(path.join(file,'index')),depth,follow)
}

// Python imports execute each enclosing regular package's __init__.py. A
// from-list can also import child modules even when the package itself exists.
async function pythonImport(root:string, source:Source, entry:Import, follow:Follow):Promise<boolean> {
  const dir=path.dirname(path.resolve(root,source.file))
  const level=entry.spec.match(/^\.*/)?.[0].length ?? 0
  const name=entry.spec.slice(level)
  const parts=name ? name.split('.') : []
  const identifier=/^[\p{L}\p{N}\p{M}_]+$/u
  if (parts.some(part=>!identifier.test(part)) || (!level && !name)) return false
  const origin=source.pythonRoot ?? dir
  const bases=level ? [path.resolve(dir,'../'.repeat(level-1))] : [...new Set([origin,root])]
  for (const base of bases) {
    if (!within(root,base)) continue
    const probe=(target:string)=>follow(target,source.depth+1,level ? origin : base)
    let pkg=base
    for (const part of parts.slice(0,-1)) {
      pkg=path.join(pkg,part)
      if (!await probe(path.join(pkg,'__init__.py'))) await probe(pkg+'.py')
    }
    if (parts.length) pkg=path.join(pkg,parts.at(-1)!)
    let found=await probe(path.join(pkg,'__init__.py'))
    if (!found && name && await probe(pkg+'.py')) return true
    for (const child of entry.names ?? []) {
      if (!identifier.test(child)) continue
      const module=path.join(pkg,child)
      if (await probe(path.join(module,'__init__.py')) || await probe(module+'.py')) found=true
    }
    if (found) return true
  }
  return false
}

async function authorize(root:string, target:string, exec?:ForgeExec) {
  if (!within(root,target) || canonicalTarget(target)!==target) throw Error('verification requires workspace files without aliases')
  await exec?.authorizeNativePaths?.([target])
  exec?.signal?.throwIfAborted()
}

export async function captureInputs(root:string, files:string[], expected:ReadonlyMap<string,string|null>, exec?:ForgeExec) {
  if (!files.length || files.length>64) throw Error('verification requires 1–64 input files or a batch')
  const hashes:Input[] = []
  const queue:Source[] = []
  const missing:string[] = []
  const scope:DependencyScope = {selected:files.length, added:0, unresolved:0, limited:false}
  const seen = new Map<string, boolean>()
  const manifests = new Map<string,Buffer>()
  const engine=exec?.verificationIndexer
  let selectedBytes=0, addedBytes=0, probes=0
  function capture(file:string, content:Buffer|null, depth:number, pythonRoot?:string) {
    const hash=content && sha256Bytes(content)
    if (!depth && (expected.has(file) ? expected.get(file)!==hash : hash===null)) {
      throw Error('missing or stale verification input '+file)
    }
    hashes.push({file,hash,bytes:content?.length})
    const target=path.resolve(root,file)
    seen.set(target,content!==null)
    if (content && path.basename(target)==='package.json') manifests.set(target,content)
    if (!content || !canParse.test(file)) return
    if (content.length>MAX_SOURCE || !engine) {scope.limited=true; return}
    queue.push({file,content,depth,pythonRoot})
  }
  for (const file of files) {
    if (!file.trim() || path.isAbsolute(file)) throw Error('use workspace-relative verification inputs')
    const target=path.resolve(root,file)
    await authorize(root,target,exec)
    try {
      const content=readBoundedFile(target,Math.min(8*MiB,32*MiB-selectedBytes))
      selectedBytes+=content.length
      capture(file,content,0)
    } catch(error) {
      if ((error as NodeJS.ErrnoException).code!=='ENOENT') throw error
      capture(file,null,0)
    }
  }
  if (!engine) return {hashes,missing,scope}

  async function follow(target:string, depth:number, pythonRoot?:string) {
    if (seen.has(target)) return seen.get(target)!
    if (depth>MAX_DEPTH || scope.added>=MAX_DEPENDENCIES || ++probes>MAX_PROBES) {
      scope.limited=true
      return false
    }
    const file=path.relative(root,target).split(path.sep).join('/')
    if (!within(root,target) || !file || file.split('/').some(p=>['.git','.dsh','node_modules'].includes(p.toLowerCase()))) return false
    try {
      await authorize(root,target,exec)
      const info=statSync(target,{throwIfNoEntry:false})
      if (!info?.isFile()) {
        // A newly created higher-priority candidate can change resolution.
        missing.push(file)
        seen.set(target,false)
        return false
      }
      if (info.size>8*MiB-addedBytes) {scope.limited=true; return false}
      const content=readBoundedFile(target,8*MiB-addedBytes)
      addedBytes+=content.length
      scope.added++
      capture(file,content,depth,pythonRoot)
      return true
    } catch {
      exec?.signal?.throwIfAborted()
      scope.limited=true
      return false
    }
  }
  for (const source of queue) {
    exec?.signal?.throwIfAborted()
    let value:Record<string,unknown>
    try {
      const text=new TextDecoder('utf-8',{fatal:true}).decode(source.content)
      const parsed=await engine.run({method:'verificationImports',path:source.file,source:text},exec?.signal)
      value=parsed.value
    } catch {
      exec?.signal?.throwIfAborted()
      scope.limited=true
      continue
    }
    scope.limited ||= value.partial===true
    scope.unresolved+=Number(value.unresolved ?? 0)
    for (const entry of value.imports as Import[]) {
      const resolved=source.file.toLowerCase().endsWith('.py')
        ? await pythonImport(root,source,entry,follow)
        : await javascriptImport(root,source,entry,follow,manifests,scope)
      if (!resolved) scope.unresolved++
    }
  }
  return {hashes,missing,scope}
}

export async function changedInputs(root:string, inputs:Input[], missing:string[], exec?:ForgeExec) {
  const changed:string[]=[]
  for (const input of [...inputs,...missing.map(file=>({file,hash:null}))]) {
    try {
      await authorize(root,path.resolve(root,input.file),exec)
      if (matchesInput(root,input)) continue
    } catch { exec?.signal?.throwIfAborted() }
    changed.push(input.file)
  }
  return changed
}

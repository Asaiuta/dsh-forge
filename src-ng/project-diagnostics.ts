/** Optional advisory checks for one explicitly trusted project. Never load
 * project modules into the host. Both versions go to the same DSH process. */
import { createHash, randomUUID } from 'node:crypto'
import { realpathSync, statSync } from 'node:fs'
import path from 'node:path'
import { getBlob, readLedgerTail, storeFor } from '../src/ledger.ts'
import { dshAgentIdentity } from '../src/dsh-identity.ts'
import { canonicalTarget, readBoundedFile, within } from '../src/fs-paths.ts'
import { samePath, workdirOf, type ForgeExec } from './exec.ts'
import type { createBashTool } from './tools-bash.ts'

type Run = ReturnType<typeof createBashTool>['runProgram']
type Row = Record<string, any>
type Response = { rendered: string; value: Row }
export type ProjectDiagnostics = (request: Row, result: Response, exec: ForgeExec) => Promise<void>
type Tool = 'eslint' | 'stylelint' | 'python'
type Issue = { line: number; column: number; rule: string; severity: string; message: string }
type Job = { path: string; tool: Tool; before: string | null; after: string }
type Report = { before: Issue[]; after: Issue[] } | { error: string }
const MAX_FILE = 512 * 1024
const MAX_TOTAL = 2 * 1024 * 1024
const MAX_FILES = 16
const MAX_ISSUES = 12
const MAX_DETAIL_BYTES = 8 * 1024
const sha = (data: string | Buffer) => createHash('sha256').update(data).digest('hex')

const NODE = String.raw`
const fs = require('node:fs'), path = require('node:path')
const marker = process.argv[1] || ''
const jobs = JSON.parse(fs.readFileSync(0,'utf8'))
let eslint, stylelint
async function lint({tool,path:file}, text) {
  if (text == null) return []
  const filePath = path.resolve(file)
  const pkg = path.resolve('node_modules',tool)
  if (!fs.existsSync(path.join(pkg,'package.json'))) throw Error(tool+' is not installed in the project')
  if (tool === 'eslint') {
    eslint ??= new (require(pkg).ESLint)({cwd:process.cwd(),fix:false})
    if (await eslint.isPathIgnored(filePath)) throw Error('file ignored or no matching ESLint config')
    const [result] = await eslint.lintText(text,{filePath})
    if (!result) throw Error('no ESLint result')
    return result.messages.map(m=>({line:m.line||1,column:m.column||1,rule:m.ruleId||'parse',severity:m.severity===2?'error':'warning',message:m.message}))
  }
  stylelint ??= require(pkg)
  const [result] = (await stylelint.lint({code:text,codeFilename:filePath,fix:false})).results
  if (!result || result.ignored || result.invalidOptionWarnings?.length) throw Error('ignored or invalid Stylelint config')
  return [...(result.parseErrors??[]),...result.warnings].map(m=>({line:m.line||1,column:m.column||1,rule:m.rule||'parse',severity:m.severity||'error',message:m.text}))
}
;(async()=>{
  const reports=[]
  for (const job of jobs) {
    try {
      const before=await lint(job,job.before), after=await lint(job,job.after)
      if (before.length+after.length>256) throw Error('too many issues for a reliable comparison')
      reports.push({before,after})
    } catch(e) { reports.push({error:String(e?.message ?? e).split('\n')[0].slice(0,160)}) }
  }
  process.stdout.write('\n' + marker + JSON.stringify(reports) + '\n')
})()
`
const PYTHON = String.raw`
import json, sys
def inspect(file, source):
    if source is None: return []
    try: compile(source, file, 'exec', dont_inherit=True)
    except SyntaxError as e:
        return [dict(line=max(1,e.lineno or 1),column=max(1,e.offset or 1),rule=type(e).__name__,severity='error',message=e.msg)]
    return []
print(json.dumps([{k:inspect(j['path'],j[k]) for k in ('before','after')} for j in json.load(sys.stdin.buffer)]))
`

function toolFor(file: string): Tool | undefined {
  if (/\.[cm]?[jt]sx?$/i.test(file)) return 'eslint'
  if (/\.css$/i.test(file)) return 'stylelint'
  if (/\.py$/i.test(file)) return 'python'
}

// Compare multiplicities, independent of line numbers shifted by insertions.
export function introducedIssues(before: Issue[], after: Issue[]) {
  const key = (i: Issue) => JSON.stringify([i.rule, i.severity, i.message])
  const remaining = new Map<string, number>()
  for (const issue of before) remaining.set(key(issue), (remaining.get(key(issue)) ?? 0) + 1)
  return after.filter(issue => {
    const n = remaining.get(key(issue)) ?? 0
    if (n) remaining.set(key(issue), n - 1)
    return !n
  })
}

function validIssue(i: Issue) {
  return i && Number.isSafeInteger(i.line) && i.line > 0 && Number.isSafeInteger(i.column) && i.column > 0
    && [i.rule,i.severity,i.message].every(s => typeof s === 'string' && s.length <= 2048)
}

async function runGroup(jobs: Job[], run: Run, exec: ForgeExec, timeout: number): Promise<Report[]> {
  const python = jobs[0]!.tool === 'python'
  const marker = python ? undefined : 'forge-diag-' + randomUUID() + ' '
  const argv = python ? ['python','-I','-B','-c',PYTHON] : ['node','--input-type=commonjs','-e',NODE, marker!]
  const out = await run(argv, JSON.stringify(jobs), timeout, exec, { retainOutput: false })
  if ('error' in out) throw Error(out.error)
  if (out.status !== 'completed' || out.exitCode !== 0) throw Error(`${out.status} (exit ${out.exitCode})`)
  if (out.stdoutTruncated || out.stderrTruncated) throw Error('diagnostic output truncated')
  let payload = out.stdout
  if (marker) {
    const frames = out.stdout.split(/\r?\n/).filter(line => line.startsWith(marker))
    if (frames.length === 1) payload = frames[0]!.slice(marker.length)
    else if (frames.length > 1) throw Error('invalid diagnostic output')
  }
  const reports: Report[] = JSON.parse(payload)
  if (!Array.isArray(reports) || reports.length !== jobs.length || reports.some(r => !r || typeof r !== 'object'
    || ('error' in r ? typeof r.error !== 'string' : ![r.before,r.after].every(a => Array.isArray(a) && a.every(validIssue))))) {
    throw Error('invalid diagnostic output')
  }
  return reports
}

// Never reuse results across agents. Config, package and lockfile changes
// invalidate the short cache even if the source bytes stayed the same.
function configStamp(root: string, job: Job) {
  if (job.tool === 'python') return ''
  const names = job.tool === 'eslint' ? ['eslint.config', '.eslintrc'] : ['stylelint.config', '.stylelintrc']
  const files = ['package.json', ...names.flatMap(n => ['', '.js','.mjs','.cjs','.ts','.mts','.cts','.json','.yaml','.yml'].map(ext=>n+ext))]
  const stamp = createHash('sha256')
  const add = (file: string) => {
    const st = statSync(file,{throwIfNoEntry:false,bigint:true})
    if (st) stamp.update(JSON.stringify([file,String(st.ctimeNs),String(st.mtimeNs),String(st.size)]))
  }
  for (let dir=path.dirname(path.resolve(root,job.path)); within(root,dir);dir=path.dirname(dir)) {
    for (const name of files) add(path.join(dir,name))
    if (samePath(dir, root)) break
  }
  for (const name of ['pnpm-lock.yaml','package-lock.json','yarn.lock','node_modules/'+job.tool+'/package.json']) add(path.join(root,name))
  return stamp.digest('hex')
}

function findBatch(store: ReturnType<typeof storeFor>, id: unknown) {
  const scan = (records: ReturnType<typeof readLedgerTail>) => {
    for (let i = records.length - 1; i >= 0; i--) {
      if (records[i]!.id === id) return records[i]
    }
    return undefined
  }
  const recent = readLedgerTail(store, 64)
  const hit = scan(recent)
  if (hit || recent.length < 64) return hit
  return scan(readLedgerTail(store, Number.MAX_SAFE_INTEGER))
}

export function createProjectDiagnostics(trusted: string, run: Run): ProjectDiagnostics {
  const cache = new WeakMap<object, Map<string,{ expires: number; report: Report }>>()
  return async (request, response, exec) => {
    const value = response.value
    const inspect = request.method === 'query' && Array.isArray(value.sources) && value.sources.length === 1 && value.sources[0]?.op === 'diagnostics'
    const edit: Row | undefined = request.method === 'edit' || request.method === 'opsCommit' ? value : undefined
    if (!inspect && !(edit?.written && edit.status === 'ok' && edit.batch)) return
    const root = path.resolve(workdirOf(exec))
    if (!samePath(root, trusted)) return
    if (!inspect && edit && Array.isArray(edit.files) && edit.files.length > 0
      && edit.files.every((f: Row) => typeof f?.path === 'string' && (!toolFor(f.path) || f.changed === false))) {
      return
    }
    const notes: string[] = []
    const failures: string[] = []
    const fail = (message: string) => {
      if (failures.length < 5) failures.push('Project diagnostics incomplete: ' + message.replace(/[\r\n]/g,' ').slice(0,220))
      if (inspect) {
        value.complete = false
        if (value.sources?.[0]) value.sources[0].scanComplete = false
      }
    }
    let checked = 0, found = 0, shown = 0, detailBytes = 0
    const todo: Row[] = []
    try {
      if (!samePath(realpathSync(root), trusted)) throw Error('configured workspace is an alias')
      const store = inspect ? undefined : storeFor(root)
      const batch = inspect ? undefined : findBatch(store!, edit!.batch)
      if (!inspect && (!batch?.dsh || (batch.dsh.rootSessionId ?? batch.dsh.sessionId) !== dshAgentIdentity(exec.agent)?.rootSessionId)) {
        throw Error('committed snapshots unavailable in this session')
      }
      const rows = inspect ? (Array.isArray(value.items) ? value.items : []) : batch!.nodes
      for (const row of rows) {
        const file = inspect ? row.path : row.file
        const tool = toolFor(file)
        if (!tool || (!inspect && (!row.after || row.before === row.after))) continue
        todo.push({row,file,tool})
      }
      if (!todo.length) return
      const entries = exec.agent ? cache.get(exec.agent) ?? new Map() : new Map()
      if (exec.agent) cache.set(exec.agent,entries)
      const pending: Row[] = []
      let bytes = 0
      for (const item of todo.slice(0,MAX_FILES)) {
        const {row,file,tool} = item
        try {
          const target = path.resolve(root,file)
          if (!within(root,target) || !samePath(canonicalTarget(target), target)) throw Error('invalid project path')
          await exec.authorizeNativePaths?.([target])
          const before = !inspect && row.before ? getBlob(store!,row.before,MAX_FILE) : null
          const after = inspect ? readBoundedFile(target,MAX_FILE) : getBlob(store!,row.after,MAX_FILE)
          if (!after || (inspect ? sha(after)!==row.revision : row.before && !before)) throw Error('snapshot missing, changed or oversized')
          bytes += (before?.length ?? 0) + after.length
          if (bytes > MAX_TOTAL) throw Error('total input limit')
          const job: Job = {path:file,tool,before:before?.toString('utf8') ?? null,after:after.toString('utf8')}
          const key = sha(JSON.stringify([file,tool,row.before ?? null,inspect ? row.revision : row.after,configStamp(root,job)]))
          const hit = entries.get(key)
          if (hit?.expires > Date.now()) item.report = hit.report
          else pending.push(Object.assign(item,{job,key}))
        } catch (e) { item.report={error:String(e)} }
      }
      await Promise.all(['eslint','stylelint','python'].map(async tool => {
        const group = pending.filter(t=>t.tool===tool)
        if (!group.length) return
        try {
          const results = await runGroup(group.map(t=>t.job),run,exec,15_000)
          for (const [i,t] of group.entries()) {
            t.report=results[i]
            if (!('error' in t.report)) {
              if (entries.size >= 64) entries.delete(entries.keys().next().value)
              entries.set(t.key,{expires:Date.now()+10_000,report:t.report})
            }
          }
        } catch(e) { for (const t of group) t.report={error:String(e)} }
      }))
      for (const {file,tool,row,report} of todo) {
        if (!report || report.error !== undefined) {
          fail(`${file} ${tool} ${report?.error ?? 'file limit'}`)
          if (inspect && row.status==='passed') row.status='incomplete'
          continue
        }
        checked++
        const issues = introducedIssues(report.before,report.after)
        found+=issues.length
        if (inspect) {
          row.checker = tool
          if (issues.length) row.status='failed'
        }
        for (const issue of issues) {
          const detail = {tool,line:issue.line,column:issue.column,rule:issue.rule,severity:issue.severity,message:issue.message}
          const entry = inspect ? detail : {...detail,path:file,introduced:true}
          const note = inspect ? '' : [file, issue.line, issue.column].join(':') + ' ' + [tool, issue.rule, issue.message].join(' ')
          const summary = note.replace(/[\r\n]/g,' ').slice(0,300)
          const size = Buffer.byteLength(JSON.stringify(entry)) + Buffer.byteLength(JSON.stringify(summary)) + 2
          if (shown >= MAX_ISSUES || detailBytes + size > MAX_DETAIL_BYTES) {
            if (inspect) row.truncated=true
            continue
          }
          detailBytes += size
          shown++
          if (inspect) row.issues.push(entry)
          else {
            (edit!.diagnostics ??= []).push(entry)
            notes.push(summary)
          }
        }
      }
      if (found>shown) fail(`showing ${shown}/${found} issues`)
      if (checked) notes.push(`Project diagnostics ${checked}/${todo.length} files · ${found} ${inspect ? 'issues' : 'new issues'}`)
    } catch (e) {
      fail(String(e))
      if (inspect && Array.isArray(value.items)) for (const row of value.items) if (row?.status==='passed' && typeof row.path === 'string' && toolFor(row.path)) row.status='incomplete'
    }
    notes.push(...failures)
    if (inspect) {
      const prior: unknown[] = Array.isArray(value.notes) ? value.notes : []
      const upgraded = 'Syntax plus project tools on marked rows. JSON stops at the first error.'
      const merged = prior.map(note => note === 'Syntax only. JSON stops at the first error.' ? upgraded : note)
      if (!merged.includes(upgraded)) merged.unshift(upgraded)
      value.notes = [...merged, ...notes]
      response.rendered = JSON.stringify(value)
    } else {
      (edit!.notes ??= []).push(...notes)
      if (notes.length) {
        response.rendered += '\n' + notes.join('\n')
      }
    }
  }
}

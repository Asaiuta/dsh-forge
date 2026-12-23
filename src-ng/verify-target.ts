/** Fixed runtime recipes for explicit workspace checks. The host confines the
 * process exactly like forge_bash. Loading a module runs its top-level code. */
import { randomUUID } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'
import path from 'node:path'
import type { CheckStatus } from '../src/verification.ts'

const JS_RUNNER = String.raw`
import {readFileSync} from 'node:fs'
import {resolve} from 'node:path'
import {pathToFileURL} from 'node:url'
const {file,name,args,marker} = JSON.parse(readFileSync(0, 'utf8'))
const mod = await import(pathToFileURL(resolve(file)).href)
const fn = Object.hasOwn(mod,name) ? mod[name] : mod.default != null && Object.hasOwn(mod.default,name) ? mod.default[name] : undefined
if (typeof fn !== 'function') throw Error('Missing exported function ' + name)
const value = await fn(...args)
const body = JSON.stringify({value}, (_,v) => {
  if (v === undefined || typeof v === 'function' || typeof v === 'symbol' || (typeof v === 'number' && !Number.isFinite(v))) throw Error('Expected a JSON return value')
  return v
})
if (Buffer.byteLength(body) > 8192) throw Error('JSON result exceeds 8192 bytes')
process.stdout.write('\n' + marker + body + '\n')
`

const PYTHON_RUNNER = String.raw`
import asyncio, importlib.util, inspect, json, os, sys
request = json.load(sys.stdin.buffer)
file = os.path.abspath(request['file'])
sys.path.insert(0, os.path.dirname(file))
spec = importlib.util.spec_from_file_location('_forge_check', file)
module = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = module
spec.loader.exec_module(module)
fn = vars(module).get(request['name'])
if not callable(fn): raise ValueError('Missing module function ' + request['name'])
value = fn(*request['args'])
if inspect.isawaitable(value): value = asyncio.run(value)
body = json.dumps({'value': value}, ensure_ascii=False, allow_nan=False, separators=(',', ':')).encode('utf-8')
if len(body) > 8192: raise ValueError('JSON result exceeds 8192 bytes')
sys.stdout.flush()
sys.stdout.buffer.write(b'\n' + request['marker'].encode() + body + b'\n')
`

export type Verdict = { status: CheckStatus, reason?: string, passed?: number, failed?: number, skipped?: number,
  returned?: boolean, value?: unknown, matched?: boolean, test?: string }
export type Program = { argv: string[], stdin: string, file: string, name: string, marker?: string, expected?: unknown }

function jsonInput(input: unknown, key: string) {
  if (typeof input !== 'string' || Buffer.byteLength(input) > 8192) throw Error(key+' must be JSON up to 8192 bytes')
  try {
    return JSON.parse(input, (_key,v) => {
      if (typeof v==='number' && !Number.isFinite(v)) throw Error('non-finite')
      return v
    }) as unknown
  } catch { throw Error('Invalid JSON for '+key) }
}

export function programFor(args: Record<string, unknown>): Program {
  const kind = String(args.kind)
  if (!['javascript','python','rust'].includes(kind)) {
    throw Error('Target fields require javascript, python or rust')
  }
  if (args.command !== undefined) throw Error('A target cannot be combined with a command')
  const target = String(args.target ?? '')
  const sep = target.lastIndexOf('#'), file = target.slice(0, sep), name = target.slice(sep+1)
  if (sep<1 || file.length>1024 || name.length>512 || path.isAbsolute(file) || /[\x00-\x1f:]/.test(file) || file.split(/[\\/]/).includes('..')) {
    throw Error('Use a workspace-relative file#function or Cargo.toml#module::test')
  }
  if (kind === 'rust') {
    if (args.argsJson !== undefined || args.expectJson !== undefined || path.basename(file)!=='Cargo.toml' ||
        !/^[\p{L}_][\p{L}\p{N}_]*(?:::[\p{L}_][\p{L}\p{N}_]*)*$/u.test(name)) throw Error('Rust requires Cargo.toml#module::test without function arguments')
    const argv=['cargo','test','--offline','--manifest-path',file]
    if (args.suite !== undefined) {
      const suite=String(args.suite)
      if (suite === 'lib') argv.push('--lib')
      else if (/^(bin|test):[a-zA-Z0-9_][a-zA-Z0-9_-]*$/.test(suite)) {
        const [flag, value] = suite.split(':')
        argv.push('--'+flag,value!)
      } else throw Error('Use lib, bin:name or test:name for suite')
    }
    argv.push('--','--exact',name)
    return {argv,stdin:'',file,name}
  }
  if (args.suite !== undefined) throw Error('suite only applies to Rust tests')
  if (!(kind==='python' ? /\.py$/i : /\.[cm]?js$/i).test(file) || !/^[\p{L}_$][\p{L}\p{N}_$]*$/u.test(name)) {
    throw Error('Expected a .py, .js, .mjs or .cjs file and a function name')
  }
  const values = args.argsJson === undefined ? [] : jsonInput(args.argsJson,'argsJson')
  if (!Array.isArray(values) || values.length > 64) throw Error('argsJson must be an array of up to 64 arguments')
  const expected = args.expectJson === undefined ? undefined : jsonInput(args.expectJson,'expectJson')
  const argv = kind === 'python' ? ['python','-B','-X','utf8','-c',PYTHON_RUNNER] : ['node','--input-type=module','-e',JS_RUNNER]
  const marker = 'forge-return-'+randomUUID()+' '
  return {argv, file, name, marker, expected, stdin:JSON.stringify({file,name,args:values,marker})}
}

export function targetResult(p: Program, stdout: string, process: Verdict): Verdict {
  if (process.status !== 'passed') return process
  const lines=stdout.split(/\r?\n/)
  if (!p.marker) {
    const successes = lines.filter(line => line === 'test '+p.name+' ... ok')
    if (successes.length!==1 || process.passed!==1) return {status:'partial',reason:'Expected one passing test with the exact target name'}
    return {...process,test:p.name}
  }
  const frames=lines.filter(line => line.startsWith(p.marker!))
  if (frames.length!==1) return {status:'partial',returned:false,reason:'No unique function return observed'}
  try {
    const body=jsonInput(frames[0]!.slice(p.marker.length),'return')
    if (body===null || typeof body!=='object' || !('value' in body)) throw Error('Missing return value')
    const value=body.value
    if (p.expected===undefined) return {status:'partial',returned:true,value,reason:'Returned without an expectation'}
    const matched=isDeepStrictEqual(p.expected,value)
    return matched ? {status:'passed',returned:true,value,matched} : {status:'failed',returned:true,value,matched,reason:'Return value differs from expectJson'}
  } catch { return {status:'partial',returned:false,reason:'Missing or invalid function return'} }
}

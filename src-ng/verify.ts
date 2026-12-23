/** Input-bound evidence for Bash commands and opt-in function targets. */
import { createHash } from 'node:crypto'
import { realpathSync } from 'node:fs'
import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import { dshAgentIdentity } from '../src/dsh-identity.ts'
import { readLedgerTail, workspaceKey } from '../src/ledger.ts'
import { appendRecord, newRecordId, verificationStore, VERIFICATION_SCHEMA,
  type CheckResult, type VerificationRecord } from '../src/verification.ts'
import { captureInputs, changedInputs } from './verify-inputs.ts'
import { workdirOf, type ForgeExec } from './exec.ts'
import { programFor, targetResult, type Program, type Verdict } from './verify-target.ts'
import type { createBashTool } from './tools-bash.ts'

type Output = {status:string, exitCode:number, stdout:string, stderr:string, stdoutTruncated:boolean, stderrTruncated:boolean, outputRef?:string}
type Run = Verdict
const hash = (bytes: Buffer | string) => createHash('sha256').update(bytes).digest('hex')
const unknown = (reason:string): Run => ({status:'partial', reason})

/** Interpret only complete, recognizable top-level plans. Never equate exit 0 with a passing test. */
export function interpretRun(out:Output, kind:string):Run {
  if (out.status !== 'completed') return unknown(out.status)
  if (out.exitCode !== 0) return { status:'failed', reason:`exit ${out.exitCode}` }
  if (kind === 'process') return { status:'passed' }
  if (out.stdoutTruncated || out.stderrTruncated) return unknown('test output truncated')
  const text = out.stdout.replace(/\r\n/g,'\n')
  let passed = 0, failed = 0, skipped = 0
  if (kind === 'tap') {
    const plans = [...text.matchAll(/^1\.\.(\d+)(?:\s+#[^\n]*)?\s*$/gm)]
    if (/^\s*Bail out!/mi.test(text)) return {status:'failed', reason:'TAP bailout'}
    if (plans.length !== 1) return unknown('expected one TAP plan')
    const assertions = [...text.matchAll(/^(not ok|ok)\b(?:[ \t]+(\d+))?([^\n]*)$/gm)]
    for (const [index, match] of assertions.entries()) {
      if (match[2] && Number(match[2]) !== index+1) return unknown('out-of-order TAP sequence')
      if (/(?:^|\s)#\s*(?:skip|todo)\b/i.test(match[3]!)) skipped++
      else if (match[1] === 'ok') passed++
      else failed++
    }
    if (failed) return {status:'failed',passed,failed,skipped}
    if (assertions.length !== Number(plans[0]![1])) return unknown('incomplete TAP plan')
    // Node's outer assertions can be suites. Only the final totals count tests.
    const totals = new Map<string, number>()
    for (const m of text.matchAll(/^# (tests|suites|pass|fail|cancelled|skipped|todo) (\d+)[ \t]*$/gm)) {
      if (totals.has(m[1]!) || !Number.isSafeInteger(Number(m[2]))) return unknown('ambiguous TAP totals')
      totals.set(m[1]!, Number(m[2]))
    }
    const nested = /^[ \t]+(?:(?:not )?ok\b|1\.\.\d+|type: ['"]suite['"])/m.test(text)
    if (totals.size) {
      if (!['tests','pass','fail','skipped'].every(k => totals.has(k))) return unknown('incomplete TAP totals')
      const cancelled = totals.get('cancelled') ?? 0
      const passedTests = totals.get('pass')!, failedTests = totals.get('fail')!
      const skippedTests = totals.get('skipped')! + (totals.get('todo') ?? 0)
      if (failedTests) return {status:'failed',passed:passedTests,failed:failedTests,skipped:skippedTests}
      if (cancelled) return unknown('cancelled TAP tests')
      if (passedTests + skippedTests !== totals.get('tests') || (!nested && !totals.get('suites')
        && (passed !== passedTests || skipped !== skippedTests))) return unknown('inconsistent TAP totals')
      passed = passedTests
      skipped = skippedTests
    } else if (nested) return unknown('nested TAP needs test totals')
  } else if (kind === 'cargo') {
    const reports = [...text.matchAll(/^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out(?:; .*)?$/gm)]
    const counts = [...text.matchAll(/^running (\d+) tests?$/gm)]
    if (!reports.length || reports.length !== counts.length) return unknown('incomplete Cargo test report')
    for (const [i,m] of reports.entries()) {
      if (m[1] === 'FAILED' || Number(m[3])) return {status:'failed',reason:'Cargo reported a failing suite'}
      if (m.index < counts[i]!.index || (counts[i+1] && counts[i+1]!.index < m.index) ||
          Number(counts[i]![1]) !== Number(m[2])+Number(m[3])+Number(m[4])+Number(m[5])) return unknown('inconsistent Cargo test totals')
      passed+=Number(m[2]); failed+=Number(m[3]); skipped+=Number(m[4])
    }
  } else return unknown('unrecognized test format')
  if (failed) return {status:'failed',passed,failed,skipped}
  if (!passed) return {status:'not_run',passed,failed,skipped,reason:'no passing tests observed'}
  if (skipped) return {status:'partial',passed,failed,skipped,reason:'some tests were skipped'}
  return {status:'passed',passed,failed,skipped}
}

function outputDigest(out:Output) {
  const stream = (body:string,truncated:boolean)=>({sha256:hash(body),bytes:Buffer.byteLength(body),truncated})
  const stdout=stream(out.stdout,out.stdoutTruncated), stderr=stream(out.stderr,out.stderrTruncated)
  return {kind:'digest' as const, sha256:hash(JSON.stringify([stdout,stderr])),bytes:stdout.bytes+stderr.bytes,
    truncated:stdout.truncated||stderr.truncated,streams:{stdout,stderr}}
}

function normalizeVerifyArgs(input: Record<string, unknown>): Record<string, unknown> {
  const args = { ...input }
  // Drop discriminator-irrelevant placeholders filled by strict/forced-fill upstreams.
  if (args.kind === 'rust') {
    delete args.argsJson
    delete args.expectJson
  } else if (args.kind === 'javascript' || args.kind === 'python') {
    delete args.suite
  }
  return args
}

export function createVerifyTool(bash:ReturnType<typeof createBashTool>) {
  return {
    name:'forge_verify',
    description:'Check a JS/Python function (runs module initialization, needs expectJson to pass) or one exact Rust test. Use forge_bash for commands.',
    parameters:{
      kind:{type:'string',required:true,enum:['javascript','python','rust']},
      target:{type:'string',required:true,description:'file.js#export, file.py#function or Cargo.toml#module::test. Rust needs .rs inputs.'},
      argsJson:{type:'string',description:'Function arguments as a JSON array.'},
      expectJson:{type:'string',description:'Expected JSON return value.'},
      suite:{type:'string',description:'Rust lib, bin:name or test:name.'},
      batch:{type:'integer',description:'Positive ledger batch in this root session.'},
      files:{type:'array',items:{type:'string'},description:'Additional workspace-relative inputs, e.g. tests and config.'},
      timeoutMs:{type:'integer'},
    } satisfies ParameterSchemaSpec,
    hygiene:{zeroMeansAbsent:['batch','timeoutMs'], normalize: normalizeVerifyArgs},
    output:{schema:{type:'object',additionalProperties:true,properties:{status:{type:'string',required:true}}} as const,
      render:(_args:unknown,value:Record<string,unknown>)=>[{type:'text' as const,text:JSON.stringify(value)}]},
    isConcurrencySafe:()=>false,
    async execute(args:Record<string,unknown>,exec?:ForgeExec) {
      const program=programFor(args)
      const { verification } = await runChecked(args, exec,
        () => bash.runProgram(program.argv,program.stdin,args.timeoutMs,exec), program)
      return verification
    },
  }
}

export async function runChecked<T extends Output>(args:Record<string,unknown>, exec:ForgeExec | undefined,
    execute:()=>Promise<T | {error:string}>, program?:Program) {
  const kind=String(args.kind)
  const root=realpathSync(workdirOf(exec))
  const identity=dshAgentIdentity(exec?.agent)
  if (!identity) throw new Error('verification requires an active DSH session')
  const store=verificationStore(root)
  const batch=args.batch as number|undefined
  const expected=new Map<string,string|null>()
  if (batch!==undefined) {
    if (!Number.isSafeInteger(batch) || batch<1) throw new Error('provide a positive batch number')
    const record=readLedgerTail(store,Number.MAX_SAFE_INTEGER).find(row=>row.id===batch)
    if (!record?.dsh || (record.dsh.rootSessionId ?? record.dsh.sessionId)!==identity.rootSessionId) throw new Error('batch is unavailable in this root session')
    for (const node of record.nodes) expected.set(node.file,node.after)
  }
  const files=[...new Set([...expected.keys(), ...((args.files as string[] | undefined) ?? []), ...(program?[program.file]:[])])]
  const {hashes:before,missing,scope}=await captureInputs(root,files,expected,exec)
  if (program && !before.some(item=>item.file===program.file && item.hash)) throw Error('Missing target file')
  if (kind==='rust' && !before.some(item=>item.file.endsWith('.rs') && item.hash)) throw Error('Select the Rust test source in files or batch')
  const startedAt=new Date().toISOString()
  const out=await execute()
  if ('error' in out) throw new Error(out.error)
  const checkKind=program?.marker?'function':kind==='process'?'process':'tests'
  const process=interpretRun(out,program ? (program.marker?'process':'cargo') : kind)
  const run=program ? (process.status==='passed' && (out.stdoutTruncated || out.stderrTruncated)
    ? unknown('target output truncated') : targetResult(program,out.stdout,process)) : process
  const changed=await changedInputs(root,before,missing,exec)
  const recipeId=hash(JSON.stringify([kind,args.command,args.target,args.argsJson,args.expectJson,args.suite])), id=newRecordId()
  const status=changed.length ? 'stale' : run.status
  const reason=changed.length ? 'inputs changed during execution' : run.reason
  const limitation=[scope.unresolved ? scope.unresolved+' unresolved imports.' : '',
    scope.limited ? 'Incomplete dependency scan.' : '', 'Local JS/TS and Python imports only. Other dependencies can change.'].filter(Boolean).join(' ')
  const tracked=before.map(item=>item.file)
  const check:CheckResult={id:kind,kind:checkKind,status,reason,
    coverage:{files:tracked.length,limitation},
    ...(run.passed !== undefined ? {tests:{passed:run.passed,failed:run.failed ?? 0,skipped:run.skipped ?? 0}} : {}),
    findings:run.status==='failed' ? [{code:kind,message:run.reason ?? 'tests failed'}] : [],
    execution:{callId:(exec as {callId?:string})?.callId ?? id,recipeId,exitCode:out.exitCode,output:outputDigest(out)}}
  const record:VerificationRecord={schema:VERIFICATION_SCHEMA,id,workspaceId:workspaceKey(root),batchIds:batch?[batch]:[],
    afterHashes:before,dependencyScope:scope,missingCandidates:missing,checks:[check],requiredChecks:[kind],startedAt,finishedAt:new Date().toISOString(),
    provenance:'host-execution',recipeId,exitCode:out.exitCode}
  const saved=await appendRecord(store,root,record)
  const details=!program || status==='passed' || run.returned ? undefined : (out.stderr+'\n'+out.stdout).trim().slice(-1800)
  const verification={ ...run,status,kind,process:out.status,exitCode:out.exitCode,archived:saved.ok,inputs:tracked.length,files:tracked,dependencyScope:scope,limitation,
    ...(program?{target:args.target}:{}),
    ...(saved.ok ? {recordId:saved.id} : {archiveError:saved.detail}),...(batch?{batch}:{}),
    ...(reason?{reason}:{}),...(details?{details}:{}),...(changed.length?{changed}:{}),
    ...('outputRef' in out && out.outputRef ? {outputRef:out.outputRef}:{}),
  }
  return {out,verification}
}

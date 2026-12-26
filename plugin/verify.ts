/** Input-bound evidence for commands archived by forge_bash.check. */
import { createHash } from 'node:crypto'
import { realpathSync } from 'node:fs'
import { ToolArgsError } from '@deepseek-ai/dsh-tools'
import { dshAgentIdentity } from './dsh-identity.ts'
import { readLedgerTail, workspaceKey } from './ledger.ts'
import { appendRecord, newRecordId, verificationStore, VERIFICATION_SCHEMA,
  type CheckResult, type CheckStatus, type VerificationRecord } from './verification.ts'
import { captureInputs, changedInputs, VerificationInputError } from './verify-inputs.ts'
import { workdirOf, type ForgeExec } from './exec.ts'

export type Verdict = { status: CheckStatus, reason?: string, passed?: number, failed?: number, skipped?: number }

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

function findBatch(store: ReturnType<typeof verificationStore>, id: number) {
  const recent = readLedgerTail(store, 64)
  for (let i = recent.length - 1; i >= 0; i--) {
    if (recent[i]!.id === id) return recent[i]
  }
  if (recent.length < 64) return undefined
  const all = readLedgerTail(store, Number.MAX_SAFE_INTEGER)
  for (let i = all.length - 1; i >= 0; i--) {
    if (all[i]!.id === id) return all[i]
  }
  return undefined
}

/** Only for selector and input validation before the command starts. */
export function invalidCheck(message: string, code = 'CHECK_INVALID_SELECTOR'): ToolArgsError {
  return new ToolArgsError([
    `${code}: forge_bash.check: ${message}. Use workspace-relative regular files or batch:N, or omit check for normal commands. Command not executed.`,
  ])
}

export async function runChecked<T extends Output>(args:Record<string,unknown>, exec:ForgeExec | undefined,
    execute:()=>Promise<T | {error:string}>) {
  const kind=String(args.kind)
  const root=realpathSync(workdirOf(exec))
  const identity=dshAgentIdentity(exec?.agent)
  if (!identity) throw new Error('verification requires an active DSH session')
  const store=verificationStore(root)
  const batch=args.batch as number|undefined
  const expected=new Map<string,string|null>()
  if (batch!==undefined) {
    if (!Number.isSafeInteger(batch) || batch<1) throw invalidCheck('provide a positive batch number')
    const record=findBatch(store,batch)
    if (!record?.dsh || (record.dsh.rootSessionId ?? record.dsh.sessionId)!==identity.rootSessionId) throw invalidCheck('batch is unavailable in this root session')
    for (const node of record.nodes) expected.set(node.file,node.after)
  }
  const files=[...new Set([...expected.keys(), ...((args.files as string[] | undefined) ?? [])])]
  const {hashes:before,missing,scope} = await captureInputs(root, files, expected, exec).catch(error => {
    if (error instanceof VerificationInputError) throw invalidCheck(error.message, error.code)
    throw error
  })
  const startedAt=new Date().toISOString()
  const out=await execute()
  if ('error' in out) throw new Error(out.error)
  const checkKind=kind==='process'?'process':'tests'
  const process=interpretRun(out,kind)
  const changed=await changedInputs(root,before,missing,exec)
  const recipeId=hash(JSON.stringify([kind,args.command,args.target,args.argsJson,args.expectJson,args.suite])), id=newRecordId()
  const status=changed.length ? 'stale' : process.status
  const reason=changed.length ? 'inputs changed during execution' : process.reason
  const limitation=[scope.unresolved ? scope.unresolved+' unresolved imports.' : '',
    scope.limited ? 'Incomplete dependency scan.' : '', 'Local JS/TS and Python imports only. Other dependencies can change.'].filter(Boolean).join(' ')
  const tracked=before.map(item=>item.file)
  const check:CheckResult={id:kind,kind:checkKind,status,reason,
    coverage:{files:tracked.length,limitation},
    ...(process.passed !== undefined ? {tests:{passed:process.passed,failed:process.failed ?? 0,skipped:process.skipped ?? 0}} : {}),
    findings:process.status==='failed' ? [{code:kind,message:process.reason ?? 'tests failed'}] : [],
    execution:{callId:(exec as {callId?:string})?.callId ?? id,recipeId,exitCode:out.exitCode,output:outputDigest(out)}}
  const record:VerificationRecord={schema:VERIFICATION_SCHEMA,id,workspaceId:workspaceKey(root),batchIds:batch?[batch]:[],
    afterHashes:before,dependencyScope:scope,missingCandidates:missing,checks:[check],requiredChecks:[kind],startedAt,finishedAt:new Date().toISOString(),
    provenance:'host-execution',recipeId,exitCode:out.exitCode}
  const saved=await appendRecord(store,record)
  const verification={ ...process,status,kind,process:out.status,exitCode:out.exitCode,archived:saved.ok,inputs:tracked.length,files:tracked,dependencyScope:scope,limitation,
    ...(saved.ok ? {recordId:saved.id} : {archiveError:saved.detail}),...(batch?{batch}:{}),
    ...(reason?{reason}:{}),...(changed.length?{changed}:{}),
    ...('outputRef' in out && out.outputRef ? {outputRef:out.outputRef}:{}),
  }
  return {out,verification}
}

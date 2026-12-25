/**
 * Host routes for settings, the ledger, operations and Git.
 *
 * This is a *separate cordis row* (`dsh-forge-ng-http`) rather than part of the main
 * plugin, for the same reason `dsh-blackhole` splits its routes out: the main row
 * injects `tools`/`commands`/`fs`/`systemPrompt` and has to keep loading in
 * headless and SDK profiles, which serve no web server. A row that injects
 * `webServer` is simply never applied there — no routes, no warning, and the
 * browser half is unreachable anyway on a host that shows no UI.
 *
 * ## Why `configEditor.edit()` and not `dsh-settings`
 *
 * Built-in tool visibility and status command registration depend on the
 * Forge plugin lifecycle. `configEditor.edit()` validates the configuration,
 * writes the profile patch and lets the Loader remount the main row.
 *
 * ## What it does not do
 *
 * It writes only the row's `config` node. A key this page does not own is copied
 * through untouched by `nextConfig`, and resetting a value to what the row
 * already inherits lets `edit()` drop the override entirely instead of pinning
 * it.
 *
 * @module dsh-forge/http-plugin
 */

import type { Context } from '@deepseek-ai/cordis'
import path from 'node:path'
import type { IncomingMessage, ServerResponse } from 'node:http'
import {
  CONFIG_PATH,
  ConfigEditError,
  FORGE_ROW_ID,
  nextConfig,
  readSettings,
} from './config-api.ts'
import { ledgerBatchDetail, ledgerList, ledgerNodeSnapshot, LedgerApiError, type LedgerBatchView, type LedgerSymbolChange } from './ledger-api.ts'
import { isProjectWrite, PROJECT_READS, Sidecar, SidecarCallError } from './sidecar.ts'
import { createLedgerRollbackService, type LedgerRollbackOptions } from './ledger-rollback.ts'
import { createExecutionGuard, type ForgeFileSystem, type ForgePolicyService } from '../src-ng/execution.ts'
import { cancelOperation, inspectOperation, listOperationRecords } from './operations.ts'
import { GitReadError, readGitDiff, readGitStatus } from './git-reader.ts'
import { readGitReview } from './git-review.ts'
import { createGitRun, DIFF_SIDE_MAX_BYTES, readWorktreeText, type SubprocessLike } from './git-subprocess.ts'
import { dshSessionScope, type DshSessionScope } from './dsh-identity.ts'
import { canonicalWorkspace } from './fs-paths.ts'

export const name = 'dsh-forge-ng-http'

/**
 * Both services are required, not probed: without `webServer` there is no page to
 * serve, and without `configEditor` a save could not reach the profile patch.
 * A profile lacking either leaves this row inactive, which is the honest state.
 */
export const inject = ['webServer', 'configEditor'] as const

/** Upper bound on a save body. The real one is a few hundred bytes. */
const MAX_BODY_BYTES = 64 * 1024

/**
 * Route served for the sidebar ledger tab.
 *
 * Separate from {@link CONFIG_PATH} because the two pages have different
 * lifetimes: the ledger is read on every tab mount and after every write, while
 * the settings page is read once. Both live on this row because both need the
 * host's web server, and that is the row's only reason to exist.
 */
const LEDGER_PATH = '/forge-ledger'

/** Read-only git route for the Git page; GET only, no mutation surface. */
const GIT_PATH = '/forge-git'

/** The route surface this plugin registers into. */
export interface WebServerService {
  register(route: {
    kind: 'exact' | 'prefix'
    path: string
    handler: (request: IncomingMessage, response: ServerResponse) => void | Promise<void>
  }): () => void
}

type SessionScopeResolver = (sessionId: unknown) => DshSessionScope
interface AgentService { list(): unknown[] }

function resolveRequestScope(url: URL, resolve: SessionScopeResolver | undefined) {
  if (!resolve) throw new LedgerApiError('session-scoped ledger service is unavailable', 503)
  let scope: DshSessionScope
  try { scope = resolve(url.searchParams.get('sessionId')) }
  catch (error) {
    if (error instanceof LedgerApiError) throw error
    throw new LedgerApiError(error instanceof Error ? error.message : String(error))
  }
  const requestedWorkspace = url.searchParams.get('workspace')
  if (requestedWorkspace !== null && (!path.isAbsolute(requestedWorkspace) || canonicalWorkspace(requestedWorkspace) !== scope.workspace)) {
    throw new LedgerApiError('workspace does not match the current session')
  }
  return scope
}

/** One profile row, as `configEditor` addresses it. */
export interface ProfileEntryLike {
  options: { id: string; name?: string; config?: unknown }
}

/** The slice of `configEditor` this plugin uses. */
export interface ConfigEditorService {
  entries(): ProfileEntryLike[]
  edit(
    entry: ProfileEntryLike,
    change: (current: Record<string, unknown>, inherited: Record<string, unknown>) => Record<string, unknown>,
  ): Promise<void>
}

interface HttpHostContext {
  webServer: WebServerService
  configEditor: ConfigEditorService
  get?(name: string): unknown
  on?(event: string, listener: () => void): (() => void) | void
  effect(setup: () => Generator<unknown>, label?: string): unknown
  logger?: { warn(message: string): void }
}

/**
 * Reply with one JSON object. `no-store` because the page is the only reader and
 * a cached config is worse than a slow one.
 */
function send(response: ServerResponse, status: number, payload: unknown): void {
  const body = JSON.stringify(payload)
  response.writeHead(status, {
    'content-type': 'application/json; charset=utf-8',
    'content-length': Buffer.byteLength(body),
    'cache-control': 'no-store',
  })
  response.end(body)
}

function optionalHostService<T>(host: HttpHostContext, name: string): T | undefined {
  try { return host.get?.(name) as T | undefined } catch { return undefined }
}

function sessionScopeResolver(host: HttpHostContext): SessionScopeResolver {
  return sessionId => {
    const agents = optionalHostService<AgentService>(host, 'agents')
    if (!agents || typeof agents.list !== 'function') throw new LedgerApiError('DSH Agent 服务不可用', 503)
    try { return dshSessionScope(sessionId, agents.list()) }
    catch (error) { throw new LedgerApiError(error instanceof Error ? error.message : String(error)) }
  }
}

/** Reject cross-site form/fetch requests and DNS-rebinding Host values. */
export function assertMutationRequest(request: IncomingMessage): void {
  const host = request.headers?.host
  const origin = request.headers?.origin
  if (typeof host !== 'string' || typeof origin !== 'string') throw new LedgerApiError('同源 Origin 与 Host 是必需的')
  let target: URL
  let source: URL
  try { target = new URL(`http://${host}`); source = new URL(origin) }
  catch { throw new LedgerApiError('Origin 或 Host 无效') }
  const address = request.socket?.localAddress?.replace(/^::ffff:/, '')
  const allowed = new Set(['localhost', '127.0.0.1', '[::1]', ...(address ? [address, `[${address}]`] : [])])
  if (!allowed.has(target.hostname) || target.username || target.password || target.pathname !== '/' || target.search || target.hash
    || source.host !== target.host || !['http:', 'https:'].includes(source.protocol) || source.origin !== origin) throw new LedgerApiError('拒绝非同源请求或不受信任 Host')
  const encrypted = Boolean((request.socket as { encrypted?: boolean } | undefined)?.encrypted)
  if (source.protocol !== (encrypted ? 'https:' : 'http:')) throw new LedgerApiError('Origin 协议不匹配')
  const localPort = request.socket?.localPort
  if (localPort !== undefined && Number(target.port || (encrypted ? 443 : 80)) !== localPort) throw new LedgerApiError('Host 端口不匹配')
  const media = request.headers['content-type']?.split(';')[0]?.trim().toLowerCase()
  if (media !== 'application/json') throw new LedgerApiError('Content-Type 必须为 application/json')
}


/** Read and parse one JSON request body, refusing anything oversized. */
async function readJson(request: IncomingMessage): Promise<unknown> {
  const chunks: Buffer[] = []
  let size = 0
  for await (const chunk of request) {
    const buffer = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)
    size += buffer.length
    if (size > MAX_BODY_BYTES) throw new ConfigEditError('请求体过大')
    chunks.push(buffer)
  }
  const text = Buffer.concat(chunks).toString('utf8').trim()
  if (text === '') return {}
  try {
    return JSON.parse(text)
  } catch {
    throw new ConfigEditError('请求体不是合法 JSON')
  }
}

/**
 * Locate the row this page configures.
 *
 * Looked up per request, never cached: `configEditor.edit()` rejects an entry
 * object that is no longer in `entries()`, and a save remounts this very row, so
 * a handle held across two requests would be stale exactly when it matters.
 */
function findEntry(editor: ConfigEditorService): ProfileEntryLike {
  const entry = editor.entries().find((candidate) => candidate.options.id === FORGE_ROW_ID)
  if (entry === undefined) {
    throw new ConfigEditError(`当前 profile 里没有 id 为「${FORGE_ROW_ID}」的条目`)
  }
  return entry
}

/**
 * Serve `GET /forge-config` (current values) and `POST /forge-config` (save).
 *
 * The editor is looked up per request rather than captured: services can be
 * replaced under a running plugin (an HMR reload of the settings stack, a fiber
 * that re-provides `configEditor`), and a captured handle would keep writing
 * through the old one. One registry read per call is cheap; a stale handle is
 * a bug.
 *
 * @param editor - reads the host's config editor from the live context.
 * @returns the request handler.
 */
export function createConfigHandler(editor: () => ConfigEditorService | undefined) {
  return async function handle(request: IncomingMessage, response: ServerResponse): Promise<void> {
    try {
      const current = editor()
      if (current === undefined) {
        send(response, 503, { ok: false, error: '宿主没有提供配置编辑器' })
        return
      }
      if (request.method === 'GET') {
        send(response, 200, { ok: true, state: readSettings(findEntry(current).options.config) })
        return
      }
      if (request.method !== 'POST') {
        send(response, 405, { ok: false, error: '只支持 GET 与 POST' })
        return
      }
      assertMutationRequest(request)

      const body = await readJson(request)
      const entry = findEntry(current)
      let written: Record<string, unknown> = {}
      await current.edit(entry, (config) => {
        written = nextConfig(config, body)
        return written
      })
      // The write remounts this row; the new state is read back from what was
      // persisted rather than from the editor, so the page and the file agree
      // even if the remount is still in flight.
      send(response, 200, { ok: true, state: readSettings(written) })
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      // A rejected value is the user's to fix; anything else is ours.
      if (!response.writableEnded && !response.destroyed) {
        send(response, error instanceof ConfigEditError ? 400 : error instanceof LedgerApiError ? error.status : 500, { ok: false, error: message })
      }
    }
  }
}

/** Idle TTL before a warm ledger sidecar is disposed. */
const DEFAULT_SIDECAR_IDLE_MS = 45_000

const activeLedgerEngines = new Set<() => void>()
let ledgerEngineExitHookRegistered = false

function registerLedgerEngineCleanup(dispose: () => void): () => void {
  if (!ledgerEngineExitHookRegistered) {
    ledgerEngineExitHookRegistered = true
    process.on('exit', () => {
      for (const cleanup of [...activeLedgerEngines]) cleanup()
    })
  }
  activeLedgerEngines.add(dispose)
  return () => { activeLedgerEngines.delete(dispose) }
}

interface SidecarLike {
  run(request: Record<string, unknown> & { method: string }): Promise<{ rendered: string; value: Record<string, unknown> }>
  dispose(): void
  setIdle?(idle: boolean): void
}

interface LedgerEngineEntry {
  sidecar: SidecarLike
  binary: string
  pending: number
  timer?: ReturnType<typeof setTimeout>
  disposed: boolean
  unregisterExit: () => void
}

// Keep HTTP RPCs off the tool execution queue. Start the engine lazily,
// keep it warm across sequential requests until idle TTL expires or the
// plugin disposes, and drop broken instances so the next call respawns cleanly.
function ledgerEngine(options: {
  binary?: () => string | undefined
  idleTimeoutMs?: number
  createSidecar?: (binaryPath: string) => SidecarLike
} = {}) {
  const idleTimeoutMs = options.idleTimeoutMs ?? DEFAULT_SIDECAR_IDLE_MS
  const createSidecar = options.createSidecar ?? ((binaryPath: string) => new Sidecar(binaryPath))
  let current: LedgerEngineEntry | undefined
  const entries = new Set<LedgerEngineEntry>()

  function disposeEntry(entry: LedgerEngineEntry | undefined): void {
    if (!entry) return
    if (entry.timer !== undefined) {
      clearTimeout(entry.timer)
      entry.timer = undefined
    }
    if (current === entry) current = undefined
    entries.delete(entry)
    if (entry.disposed) return
    entry.disposed = true
    entry.unregisterExit()
    try { entry.sidecar.dispose() } catch { /* best-effort teardown */ }
  }

  function scheduleIdle(entry: LedgerEngineEntry): void {
    if (entry.disposed || current !== entry || entry.pending > 0) return
    if (idleTimeoutMs <= 0) {
      disposeEntry(entry)
      return
    }
    entry.sidecar.setIdle?.(true)
    entry.timer = setTimeout(() => {
      entry.timer = undefined
      if (entry.pending === 0) disposeEntry(entry)
    }, idleTimeoutMs)
    entry.timer.unref?.()
  }

  const call = async (request: Record<string, unknown> & { method: string }) => {
    const binary = options.binary?.() || Sidecar.defaultBinary()
    if (current && (current.disposed || current.binary !== binary)) {
      const stale = current
      current = undefined
      if (stale.pending === 0) disposeEntry(stale)
    }
    let entry = current
    if (!entry) {
      const sidecar = createSidecar(binary)
      const created: LedgerEngineEntry = {
        sidecar,
        binary,
        pending: 0,
        disposed: false,
        unregisterExit: () => {},
      }
      created.unregisterExit = registerLedgerEngineCleanup(() => disposeEntry(created))
      entries.add(created)
      current = created
      entry = created
    }
    if (entry.timer !== undefined) {
      clearTimeout(entry.timer)
      entry.timer = undefined
    }
    entry.pending++
    entry.sidecar.setIdle?.(false)
    let transportError = false
    try {
      return await entry.sidecar.run(request)
    } catch (error) {
      if (!(error instanceof SidecarCallError)) {
        transportError = true
        disposeEntry(entry)
      }
      throw error
    } finally {
      entry.pending--
      if (entry.pending === 0) {
        if (transportError || entry.disposed || current !== entry) {
          disposeEntry(entry)
        } else {
          scheduleIdle(entry)
        }
      }
    }
  }

  const dispose = () => {
    for (const entry of [...entries]) disposeEntry(entry)
  }

  return { call, dispose }
}

function attachSymbolChanges(detail: LedgerBatchView, result: Record<string, unknown>) {
  if (result.view !== 'symbols' || !Array.isArray(result.symbols) || !Array.isArray(result.skipped)) {
    detail.symbolStatus = 'unavailable'
    return
  }
  detail.symbolStatus = result.complete === true ? 'complete' : 'partial'
  const byAddress = new Map(detail.nodes.map(node => [node.node, node]))
  for (const change of result.symbols as LedgerSymbolChange[]) {
    const node = byAddress.get(change.node)
    if (node && node.file === change.path) (node.symbols ??= []).push(change)
  }
  for (const row of result.skipped) {
    const node = byAddress.get(row.node)
    if (node && node.file === row.path) node.symbolSkipped = row.reason
  }
}

/**
 * GET lists batches with keyword/pathContains/actor/kind filters and an opaque
 * nextCursor, or opens one batch via ?batch=<positive id>. Cursors pin the
 * workspace, filters, page size and ledger prefix while allowing new appends.
 * POST accepts preview/confirm actions. Only the live host fs/sandboxPolicy
 * guard can authorize writes; a preview never grants recovery permission.
 * Workspaces must be absolute. POST requires same-origin JSON, a nonempty
 * reason, and confirmation of a short-lived, single-use preview token.
 *
 * @returns the request handler.
 */
export type LedgerHandler = ((request: IncomingMessage, response: ServerResponse) => Promise<void>) & {
  dispose(): void
}

export function createLedgerHandler(options: LedgerRollbackOptions & {
  resolveSessionScope?: SessionScopeResolver
  sidecarPath?: () => string | undefined
  idleTimeoutMs?: number
  createSidecar?: (binaryPath: string) => SidecarLike
} = {}): LedgerHandler {
  const engine = ledgerEngine({
    binary: options.sidecarPath,
    idleTimeoutMs: options.idleTimeoutMs,
    createSidecar: options.createSidecar,
  })
  const call = engine.call
  const rollback = createLedgerRollbackService(options, call)
  async function plan(input: Record<string,unknown>, scope: DshSessionScope, writing:boolean) {
    const { project:action, sessionId, workspace, ...args } = input
    if (!options.guard) throw new LedgerApiError('DSH filesystem execution guard is unavailable',503)
    if (sessionId !== scope.sessionId || typeof workspace !== 'string' || !path.isAbsolute(workspace) || canonicalWorkspace(workspace) !== scope.workspace) {
      throw new LedgerApiError('workspace does not match the current session')
    }
    if (!(writing ? isProjectWrite(action) : PROJECT_READS.some(name=>name===action && name!=='report'))) throw new LedgerApiError('工程操作或请求方法不匹配')
    const allowed=writing ? ['projectId','text','revision','todoId','status','name','prefix'] : ['projectId','offset','text']
    if (Object.keys(args).some(key=>!allowed.includes(key))) throw new LedgerApiError('未知的工程参数')
    if (!writing && args.offset !== undefined) {
      if (!/^\d{1,5}$/.test(String(args.offset))) throw new LedgerApiError('工程分页参数无效')
      args.offset=Number(args.offset)
    }
    const {agent,agentId,agentName,rootSessionId}=scope
    await options.guard({agent,cwd:scope.workspace}, {}, 'forge_project')
    try {
      const result=await call({method:'project',root:scope.workspace,rootSessionId,action,...args,
        ...(writing?{dsh:{sessionId,agentId,agentName,rootSessionId}}:{})})
      return {ok:true,...result.value}
    } catch(error) {
      if(error instanceof SidecarCallError) throw new LedgerApiError(error.message,error.detail.code==='EREV'?409:400)
      throw error
    }
  }
  const handle = async function handle(request: IncomingMessage, response: ServerResponse): Promise<void> {
    if (request.method !== 'GET' && request.method !== 'POST') {
      send(response, 405, { ok: false, error: '只支持 GET 与 POST' })
      return
    }
    try {
      if (request.method === 'POST') {
        assertMutationRequest(request)
        const body = await readJson(request) as Record<string, unknown>
        if (!body || typeof body !== 'object' || Array.isArray(body)) throw new LedgerApiError('请求体必须是 JSON 对象')
        if (!options.resolveSessionScope) throw new LedgerApiError('session-scoped rollback service is unavailable', 503)
        const scope = options.resolveSessionScope(body.sessionId)
        if (Object.hasOwn(body,'project')) {
          send(response,200,await plan(body,scope,true))
          return
        }
        send(response, 200, { ok: true, ...await rollback(body, scope) })
        return
      }
      const url = new URL(request.url ?? '/', 'http://localhost')
      const scope = resolveRequestScope(url, options.resolveSessionScope)
      const workspace = scope.workspace
      if (url.searchParams.has('project')) {
        send(response,200,await plan(Object.fromEntries(url.searchParams),scope,false))
        return
      }
      const address = url.searchParams.get('node')
      if (url.searchParams.has('action')) {
        const allowed = new Set(['action','sessionId','workspace','fromBatch','toBatch','includePatch'])
        if (url.searchParams.get('action') !== 'export' || [...url.searchParams.keys()].some(k => !allowed.has(k))) {
          throw new LedgerApiError('导出只接受会话、批次范围和 includePatch')
        }
        const range: Record<string, number> = {}
        for (const key of ['fromBatch','toBatch']) {
          if (!url.searchParams.has(key)) continue
          const id = Number(url.searchParams.get(key))
          if (!Number.isSafeInteger(id) || id < 1) throw new LedgerApiError('批次必须是正整数')
          range[key] = id
        }
        const patch = url.searchParams.get('includePatch') ?? '0'
        if (!['0','1'].includes(patch) || range.fromBatch > range.toBatch) throw new LedgerApiError('导出选项或批次范围无效')
        const report = await call({ method: 'report', root: workspace, rootSessionId: scope.rootSessionId, ...range, includePatch: patch === '1' })
        send(response, 200, { ok: true, markdown: report.rendered, ...report.value })
        return
      }
      const symbols = url.searchParams.get('symbols')
      if (symbols !== null && (symbols !== '1' || !url.searchParams.has('batch'))) throw new LedgerApiError('symbols=1 requires a batch')
      if (address !== null) {
        if (url.searchParams.has('batch')) throw new LedgerApiError('node snapshot and batch detail are exclusive')
        const side = url.searchParams.get('side')
        if (side !== 'before' && side !== 'after') throw new LedgerApiError('side must be before or after')
        let snapshot
        try { snapshot = ledgerNodeSnapshot(workspace, address, side, Number(url.searchParams.get('offset') ?? '0'), Number(url.searchParams.get('limit') ?? '32768'), scope) }
        catch (e) { if (e instanceof LedgerApiError) throw e; throw new LedgerApiError(e instanceof Error ? e.message : String(e)) }
        send(response, 200, { ok: true, snapshot })
        return
      }
      if (url.searchParams.has('side') || url.searchParams.has('offset')) throw new LedgerApiError('side/offset require node')
      const rawBatch = url.searchParams.get('batch')
      if (rawBatch !== null) {
        const id = Number(rawBatch)
        if (!Number.isSafeInteger(id) || id < 1) {
          send(response, 400, { ok: false, error: 'batch 必须是正整数' })
          return
        }
        const detail = ledgerBatchDetail(workspace, id, scope)
        if (detail === undefined) {
          send(response, 404, { ok: false, error: `没有批次 #${id}` })
          return
        }
        if (symbols === '1') {
          try {
            attachSymbolChanges(detail, (await call({ method: 'history', root: workspace, rootSessionId: scope.rootSessionId, batch: id, view: 'symbols' })).value)
          } catch {
            // Snapshot review remains available when the engine is offline.
            detail.symbolStatus = 'unavailable'
          }
        }
        send(response, 200, { ok: true, ...detail })
        return
      }
      const rawLimit = Number(url.searchParams.get('limit') ?? '50')
      if (!Number.isSafeInteger(rawLimit) || rawLimit < 1 || rawLimit > 200) throw new LedgerApiError('limit 必须是 1–200 的整数')
      const filters = Object.fromEntries(['keyword', 'pathContains', 'actor', 'kind', 'teamId', 'teamTaskId', 'agentName', 'parentAgentName', 'cursor', 'file'].flatMap(key => url.searchParams.has(key) ? [[key, url.searchParams.get(key)!]] : []))
      send(response, 200, { ok: true, ...ledgerList(workspace, { limit: rawLimit, ...filters, sessionScope: scope }) })
    } catch (error) {
      send(response, error instanceof LedgerApiError ? error.status : error instanceof ConfigEditError ? 400 : 503, { ok: false, error: error instanceof Error ? error.message : String(error) })
    }
  }
  return Object.assign(handle, { dispose: engine.dispose })
}


/**
 * Read-only git facts for the Git page.
 *
 * GET only: there is no route that stages, commits, or writes an index, so an
 * unreachable page cannot change a repository. The subprocess capability is read
 * at call time — a host that offers none answers 503 instead of spawning git
 * outside its sandbox.
 */
export function createGitHandler(service: () => SubprocessLike | undefined, resolveSessionScope?: SessionScopeResolver) {
  return async (request: IncomingMessage, response: ServerResponse): Promise<void> => {
    const controller = new AbortController()
    const disconnect = () => { if (!response.writableEnded) controller.abort() }
    request.once?.('aborted', disconnect)
    response.once?.('close', disconnect)
    try {
      if (request.method !== 'GET') { send(response, 405, { ok: false, error: 'Git 页只读，仅支持 GET' }); return }
      const url = new URL(request.url ?? '/', 'http://localhost')
      const scope = resolveRequestScope(url, resolveSessionScope)
      const workspace = scope.workspace
      const subprocess = service()
      if (!subprocess) throw new LedgerApiError('宿主未提供子进程能力，无法读取 git', 503)
      const run = createGitRun(subprocess, { signal: controller.signal })
      const file = url.searchParams.get('file')
      if (file !== null) {
        if (!file) throw new LedgerApiError('file 不能为空')
        if (url.searchParams.get('view') === 'review') {
          const review = await readGitReview(workspace, file, run, {
            scope: url.searchParams.get('scope') ?? undefined, context: url.searchParams.get('context') ?? undefined,
            original: url.searchParams.get('original') ?? undefined, untracked: url.searchParams.get('untracked') === 'true',
          })
          send(response, 200, { ok: true, review }); return
        }
        send(response, 200, { ok: true, diff: await readGitDiff(workspace, file, run, readWorktreeText, { maxBytes: DIFF_SIDE_MAX_BYTES }) })
        return
      }
      const status = await readGitStatus(workspace, run)
      if (!status.isRepo) { send(response, 200, { ok: true, repo: { isRepo: false } }); return }
      send(response, 200, { ok: true, repo: status })
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      if (!response.writableEnded && !response.destroyed) {
        send(response, error instanceof LedgerApiError ? error.status : error instanceof GitReadError ? 400 : 503, { ok: false, error: message })
      }
    } finally {
      request.removeListener?.('aborted', disconnect)
      response.removeListener?.('close', disconnect)
    }
  }
}

export function createOperationsHandler(resolveSessionScope?: SessionScopeResolver) {
  return async (request: IncomingMessage, response: ServerResponse): Promise<void> => {
    try {
      if (request.method === 'GET') {
        const url = new URL(request.url ?? '/', 'http://localhost'), scope = resolveRequestScope(url, resolveSessionScope), workspace = scope.workspace
        const id = url.searchParams.get('operationId')
        send(response, 200, { ok: true, ...(id ? inspectOperation(workspace, id, scope.rootSessionId, Number(url.searchParams.get('offset') ?? 0), url.searchParams.get('snapshot') ?? undefined)
          : listOperationRecords(workspace, scope.rootSessionId, url.searchParams.get('cursor') ?? undefined)) })
        return
      }
      if (request.method !== 'POST') { send(response, 405, { ok: false, error: '只支持 GET 与 POST' }); return }
      assertMutationRequest(request)
      const body = await readJson(request) as Record<string, unknown>
      if (!body || Array.isArray(body) || body.action !== 'cancel' || Object.keys(body).some(k => !['action', 'workspace', 'operationId', 'sessionId'].includes(k))
        || typeof body.workspace !== 'string' || !path.isAbsolute(body.workspace)) throw new LedgerApiError('无效的取消请求')
      if (!resolveSessionScope) throw new LedgerApiError('session-scoped operations service is unavailable', 503)
      const scope = resolveSessionScope(body.sessionId)
      if (canonicalWorkspace(body.workspace) !== scope.workspace) throw new LedgerApiError('workspace does not match the current session')
      send(response, 200, { ok: true, operation: cancelOperation(scope.workspace, body.operationId, scope.rootSessionId) })
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      send(response, error instanceof LedgerApiError ? error.status : /snapshot changed/.test(message) ? 409 : 400, { ok: false, error: message })
    }
  }
}

/**
 * Mount the route for as long as this row is active.
 *
 * @param ctx - the browser-serving host context.
 */
export function apply(ctx: Context): void {
  const host = ctx as unknown as HttpHostContext
  const resolveSessionScope = sessionScopeResolver(host)
  host.effect(function* () {
    yield host.webServer.register({
      kind: 'exact',
      path: CONFIG_PATH,
      handler: createConfigHandler(() => host.configEditor),
    })
    const ledgerHandler = createLedgerHandler({ resolveSessionScope, sidecarPath: () => {
      const config = host.configEditor?.entries().find(row => row.options.id === FORGE_ROW_ID)?.options.config as { sidecarPath?: string } | undefined
      return config?.sidecarPath
    }, guard: async (exec, args, tool) => {
      const provider = optionalHostService<ForgeFileSystem>(host, 'fs')
      if (!provider) throw new LedgerApiError('宿主没有提供 DSH 文件系统', 503)
      const policy = optionalHostService<ForgePolicyService>(host, 'sandboxPolicy')
      return createExecutionGuard(provider, {}, policy)(exec, args, tool)
    } })
    const disposeLedger = () => ledgerHandler.dispose()
    yield disposeLedger
    const offDispose = host.on?.('dispose', disposeLedger)
    if (typeof offDispose === 'function') yield offDispose
    yield host.webServer.register({
      kind: 'exact',
      path: LEDGER_PATH,
      handler: ledgerHandler,
    })
    yield host.webServer.register({ kind: 'exact', path: '/forge-operations', handler: createOperationsHandler(resolveSessionScope) })
    yield host.webServer.register({
      kind: 'exact',
      path: GIT_PATH,
      handler: createGitHandler(() => optionalHostService<SubprocessLike>(host, 'subprocess'), resolveSessionScope),
    })
  }, 'dsh-forge: config and ledger routes')
}

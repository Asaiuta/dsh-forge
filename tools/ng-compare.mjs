/**
 * ng-compare — old dsh-forge vs new forge-core capability harness (spec §4).
 *
 * Old side: the mother repo's real tool implementations, loaded from
 * D:\AI\dsh-plugins\dsh-forge\lib\ (today's build). `tools-read-file.ts` and
 * `tools-glob.ts` are not build entries there, so those two come from the
 * mother's src/ through `node --experimental-transform-types` (the same way
 * the mother's own tests/run-read-many.mjs and run-glob.mjs do).
 *
 * New side: the forge-core sidecar binary (rust_indexer/target/release/
 * dsh_forge_indexer.exe) over protocol v2 (docs/ng-rewrite-spec.md §2). If the
 * binary is absent the new side is reported as skipped and the old side still
 * runs — the Rust deliverable lands later.
 *
 * Corpus: the ng worktree itself (read-only scenarios), plus a subset copied
 * into a per-run temp directory for every scenario that writes (edit /
 * rollback / overlay). Nothing in either git worktree is modified.
 *
 * Usage:
 *   node --experimental-transform-types tools/ng-compare.mjs [--exe <path>] [--skip-new]
 *
 * Additional options: --out-dir <directory> (default tools/), --scenarios 09,18,20.
 * Outputs: ng-compare-report.md and .json in --out-dir.
 * Runtime scenarios are engine-only, excluding host SDK normalization.
 * Calls are tool invocations, not model turns; tokens are offline o200k counts.
 */

import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import crypto from 'node:crypto'
import { spawn } from 'node:child_process'
import readline from 'node:readline'
import { pathToFileURL } from 'node:url'
import { createRequire } from 'node:module'

// ---------------------------------------------------------------------------
// paths & CLI
// ---------------------------------------------------------------------------
const HERE = path.dirname(new URL(import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1'))
const NG_ROOT = path.resolve(HERE, '..')
const MOTHER = process.env.DSH_FORGE_MOTHER ?? 'D:\\AI\\dsh-plugins\\dsh-forge'
const argv = process.argv.slice(2)
const argOf = (name) => {
  const i = argv.indexOf(name)
  return i >= 0 && argv[i + 1] ? argv[i + 1] : undefined
}
const SKIP_NEW = argv.includes('--skip-new')
const EXE_OVERRIDE = argOf('--exe')
for (const option of ['--exe', '--out-dir', '--scenarios']) {
  if (argv.includes(option) && (!argOf(option) || argOf(option).startsWith('--'))) throw new Error(`${option} requires a value`)
}
const OUT_DIR = path.resolve(argOf('--out-dir') ?? HERE)
const selectedIds = argOf('--scenarios')?.split(',').map(id => id.trim().padStart(2, '0'))
const SCENARIO_FILTER = selectedIds ? new Set(selectedIds) : undefined
const binaryName = process.platform === 'win32' ? 'dsh_forge_indexer.exe' : 'dsh_forge_indexer'
const installedBinary = path.join(NG_ROOT, 'rust_indexer', 'bin', binaryName)
const EXE_DEFAULT = fs.existsSync(installedBinary) ? installedBinary : path.join(NG_ROOT, 'rust_indexer', 'target', 'release', binaryName)

// The ledger / frecency data dir must be a throwaway before any mother module
// is imported: lib/ledger.js and lib/core.js resolve their stores from it.
const DATA_DIR = fs.mkdtempSync(path.join(os.tmpdir(), 'ng-compare-data-'))
process.env.DSH_FORGE_DATA_DIR = DATA_DIR

const require_ = createRequire(import.meta.url)
const { getEncoding } = require_('js-tiktoken')

const lib = (name) => import(pathToFileURL(path.join(MOTHER, 'lib', name + '.js')).href)
const motherSrc = (name) => import(pathToFileURL(path.join(MOTHER, 'src', name + '.ts')).href)
const ngSrc = (name) => import(pathToFileURL(path.join(NG_ROOT, 'src-ng', name + '.ts')).href)

// ---------------------------------------------------------------------------
// token meter (o200k_base, spec §0)
// ---------------------------------------------------------------------------
const tokenizer = getEncoding('o200k_base')
const tokens = (text) => (text ? tokenizer.encode(text).length : 0)
const bytes = (text) => Buffer.byteLength(String(text ?? ''), 'utf8')
const measure = (text) => ({ renderedBytes: bytes(text), tokens: tokens(text) })

// ---------------------------------------------------------------------------
// run bookkeeping
// ---------------------------------------------------------------------------
const RUN = { startedAt: new Date().toISOString(), corpusRoot: NG_ROOT, exe: null, exePresent: false }

function renderOf(tool, args, value) {
  const parts = tool.output.render(args, value)
  return (Array.isArray(parts) ? parts : []).map((p) => p?.text ?? '').join('\n')
}

/** One measured old-side tool call. */
async function callTool(state, tool, args, exec) {
  state.calls += 1
  const value = await tool.execute(args, exec)
  const rendered = tool.output?.render ? renderOf(tool, args, value) : ''
  const m = measure(rendered)
  state.renderedBytes += m.renderedBytes
  state.tokens += m.tokens
  return { value, rendered }
}

function newState() {
  return { pass: false, calls: 0, renderedBytes: 0, tokens: 0, error: undefined, detail: {} }
}

class Check extends Error {}
function check(cond, msg) {
  if (!cond) throw new Check(msg)
}

// ---------------------------------------------------------------------------
// temp corpus (write scenarios copy a corpus subset here; cleaned up at exit)
// ---------------------------------------------------------------------------
const TMP_BASE = fs.mkdtempSync(path.join(os.tmpdir(), 'ng-compare-corpus-'))
const CORPUS_SUBSET = [
  'README.md',
  'LICENSE',
  'docs/DESIGN.md',
  'src-ng/tools.ts',
  'rust_indexer/src/main.rs',
]

/** A fresh workspace for one write scenario: corpus subset + given files. */
function makeWorkspace(name, files = {}) {
  const root = path.join(TMP_BASE, name)
  fs.rmSync(root, { recursive: true, force: true })
  fs.mkdirSync(root, { recursive: true })
  for (const rel of CORPUS_SUBSET) {
    const src = path.join(NG_ROOT, ...rel.split('/'))
    if (!fs.existsSync(src)) continue
    const dst = path.join(root, ...rel.split('/'))
    fs.mkdirSync(path.dirname(dst), { recursive: true })
    fs.copyFileSync(src, dst)
  }
  for (const [rel, text] of Object.entries(files)) {
    const dst = path.join(root, ...rel.split('/'))
    fs.mkdirSync(path.dirname(dst), { recursive: true })
    fs.writeFileSync(dst, text)
  }
  return root
}

const execAt = (root) => ({ agent: { session: { header: { cwd: root, id: 'ng-compare' } } }, token: {} })

function readRel(root, rel) {
  return fs.readFileSync(path.join(root, ...rel.split('/')), 'utf8')
}
function writeRel(root, rel, text) {
  fs.writeFileSync(path.join(root, ...rel.split('/')), text)
}
function existsRel(root, rel) {
  return fs.existsSync(path.join(root, ...rel.split('/')))
}

// ---------------------------------------------------------------------------
// old-side tool set
// ---------------------------------------------------------------------------
const OLD = {}

async function loadOldSide() {
  const core = await lib('core')
  const tools = await lib('tools')
  const toolsEdit = await lib('tools-edit')
  const toolsTrace = await lib('tools-trace')
  const toolsRead = await lib('tools-read')
  const astPool = await lib('ast-pool')
  const globSrc = await motherSrc('tools-glob')
  const readSrc = await motherSrc('tools-read-file')

  OLD.core = core
  OLD.pool = new core.FinderPool()
  OLD.workers = new astPool.AstWorkerPool()
  OLD.find = tools.createFindTool(OLD.pool)
  OLD.grep = tools.createGrepTool(OLD.pool)
  OLD.glob = globSrc.createGlobTool(OLD.pool)
  OLD.read = readSrc.createReadFileTool()
  OLD.symbols = toolsRead.createReadTool(OLD.workers)
  OLD.edit = toolsEdit.createEditTool(OLD.pool)
  OLD.history = toolsEdit.createHistoryTool()
  OLD.rollback = toolsEdit.createRollbackTool(OLD.pool)
  OLD.trace = toolsTrace.createTraceTool(OLD.workers)
}

async function disposeOldSide() {
  try { OLD.pool?.disposeAll() } catch { /* best effort */ }
  try { await OLD.workers?.dispose() } catch { /* best effort */ }
}

// ---------------------------------------------------------------------------
// new-side protocol v2 driver
// ---------------------------------------------------------------------------
class SidecarClient {
  constructor(exePath) {
    this.exePath = exePath
    this.child = null
    this.rl = null
    this.nextId = 1
    this.pending = new Map()
    this.overlay = new Map() // relPath -> sha256 (the TS shell's session overlay)
    this.buffer = ''
    this.dead = false
    this.metrics = { calls: 0, bytes: 0, tokens: 0 }
  }

  start() {
    if (!fs.existsSync(this.exePath)) return false
    // A real sidecar is a self-contained .exe; a .js/.mjs path runs on the
    // current node so mock engines can be exercised through the same driver.
    const runnable = /\.(exe|cmd)$/i.test(this.exePath)
    try {
      this.child = runnable
        ? spawn(this.exePath, [], { stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true })
        : spawn(process.execPath, [this.exePath], { stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true })
    } catch {
      return false
    }
    this.child.on('error', () => {
      this.dead = true
      for (const p of this.pending.values()) { clearTimeout(p.timer); p.reject(new Error('sidecar failed to spawn')) }
    })
    this.child.on('exit', () => { this.dead = true; for (const p of this.pending.values()) { clearTimeout(p.timer); p.reject(new Error('sidecar exited')) } })
    this.child.stderr.on('data', (d) => { this.stderrTail = String(d).slice(-400) })
    this.rl = readline.createInterface({ input: this.child.stdout })
    this.rl.on('line', (line) => {
      const t = line.trim()
      if (!t) return
      let msg
      try { msg = JSON.parse(t) } catch { return }
      const id = msg?.id
      const pending = id !== undefined && this.pending.get(id)
      if (pending) {
        this.pending.delete(id)
        clearTimeout(pending.timer)
        pending.resolve(msg)
      }
    })
    return true
  }

  call(method, params = {}, timeoutMs = 60_000) {
    if (!this.child || this.dead) return Promise.reject(new Error('sidecar not running'))
    const id = this.nextId++
    const line = JSON.stringify({ id, method, ...params }) + '\n'
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id)
        reject(new Error(`sidecar timeout after ${timeoutMs}ms (${method})`))
      }, timeoutMs)
      this.pending.set(id, {
        resolve: (msg) => {
          this.metrics.calls += 1
          const m = measure(typeof msg?.rendered === 'string' ? msg.rendered : '')
          this.metrics.bytes += m.renderedBytes
          this.metrics.tokens += m.tokens
          resolve(msg)
        }, reject, timer,
      })
      this.child.stdin.write(line)
    })
  }

  /** Track writes so later searches carry the session overlay (shell's job live). */
  noteOverlay(root, files) {
    for (const f of files ?? []) {
      const abs = path.isAbsolute(f.path) ? f.path : path.join(root, f.path)
      if (existsRel(root, path.relative(root, abs) || '.') && fs.existsSync(abs)) {
        const sha = f.revision ?? crypto.createHash('sha256').update(fs.readFileSync(abs)).digest('hex')
        this.overlay.set(abs, sha)
      }
    }
  }

  dispose() {
    try { this.child?.stdin?.end() } catch { /* */ }
    try { this.child?.kill() } catch { /* */ }
    this.child = null
  }
}

// ---------------------------------------------------------------------------
// scenario matrix
// ---------------------------------------------------------------------------
const scenarios = []
function scenario(id, name, runOld, runNew) {
  scenarios.push({ id, name, runOld, runNew })
}

// --- 1. fuzzy name hits + weak-hit annotation -------------------------------
scenario('01', 'fuzzy 名称命中/弱命中标注',
  async (st) => {
    const exec = execAt(NG_ROOT)
    const { value, rendered } = await callTool(st, OLD.find, { pattern: 'ngcompare' }, exec)
    check(!value.error, `find error: ${value.error}`)
    const hit = value.items?.some((i) => i.path?.includes('ng-compare'))
    check(hit, `fuzzy name query should hit tools/ng-compare.mjs, top: ${value.items?.slice(0, 3).map((i) => i.path)}`)
    const strong = await callTool(st, OLD.find, { pattern: 'ng-compare.mjs' }, exec)
    check(!strong.value.error, `find error: ${strong.value.error}`)
    check(strong.value.items?.some((i) => i.path?.endsWith('ng-compare.mjs')), 'exact name query must hit the harness file')
    // A query that names no real file but yields fuzzy coincidences must be
    // annotated, or the caller reads coincidences as candidates (run-tools §"wrong tool").
    const weak = await callTool(st, OLD.find, { pattern: 'forgewok' }, exec)
    check(/fuzzy only|no file name contains|none of these names/i.test(weak.rendered), `weak-hit annotation missing in rendered: ${weak.rendered.slice(0, 200)}`)
    check((weak.value.items?.length ?? 0) > 0, 'weak query still yields coincidence hits (that is why the note matters)')
    st.detail.strongNote = strong.value.note?.slice(0, 120)
    st.detail.weakAnnotated = /fuzzy only|no file name contains|none of these names/i.test(weak.rendered)
    st.detail.fuzzyHit = value.items?.find((i) => i.path?.includes('ng-compare'))?.path
  },
  async (st, client) => {
    const { value, rendered } = await callNew(client, 'search', { what: 'name', pattern: 'ngcompare', root: NG_ROOT })
    check(!value.error, `search error: ${JSON.stringify(value.error)}`)
    check(value.items?.some((i) => String(i.path).includes('ng-compare')), 'fuzzy name query must hit ng-compare.mjs')
    const weak = await callNew(client, 'search', { what: 'name', pattern: 'forgewok', root: NG_ROOT })
    const notes = (weak.value?.notes ?? []).join('\n') + '\n' + weak.rendered
    check(/no file name contains|weak|fuzzy only|none of these names|no literal/i.test(notes), `weak-hit annotation missing: ${notes.slice(0, 200)}`)
    st.detail.fuzzyHit = value.items?.find((i) => String(i.path).includes('ng-compare'))?.path
  })

// --- 2. path glob with exclusions --------------------------------------------
scenario('02', 'path glob 含排除',
  async (st) => {
    const exec = execAt(NG_ROOT)
    const { value } = await callTool(st, OLD.glob, { pattern: ['docs/**/*.md', '!**/ng-rewrite*'] }, exec)
    check(!value.error, `glob error: ${value.error}`)
    check((value.items?.length ?? 0) >= 3, `expected several docs/*.md hits, got ${value.items?.length}`)
    check(value.items.every((i) => i.path?.startsWith('docs/') && i.path.endsWith('.md')), 'every hit must be docs/**/*.md')
    check(value.items.every((i) => !i.path.includes('ng-rewrite')), 'excluded pattern must not appear')
    const all = await callTool(st, OLD.glob, { pattern: ['docs/**/*.md'] }, exec)
    check(all.value.items?.length > value.items.length, `exclusion must shrink the list (${all.value.items?.length} -> ${value.items.length})`)
    st.detail.included = value.items.length
    st.detail.withoutExclusion = all.value.items.length
  },
  async (st, client) => {
    const { value } = await callNew(client, 'search', { what: 'path', pattern: 'docs/**/*.md', globs: ['!**/ng-rewrite*'], root: NG_ROOT })
    check(!value.error, `search error: ${JSON.stringify(value.error)}`)
    const items = value.items ?? []
    check(items.length >= 3, `expected several hits, got ${items.length}`)
    check(items.every((i) => String(i.path).startsWith('docs/') && String(i.path).endsWith('.md')), 'every hit must be docs/**/*.md')
    check(items.every((i) => !String(i.path).includes('ng-rewrite')), 'excluded pattern must not appear')
    st.detail.included = items.length
  })

// --- 3. content fuzzy/plain/regex/multi --------------------------------------
scenario('03', 'content fuzzy/plain/regex/multi(2 字面量)',
  async (st) => {
    const exec = execAt(NG_ROOT)
    const fuzzy = await callTool(st, OLD.grep, { pattern: 'FinderPooll' }, exec)
    check(!fuzzy.value.error, `fuzzy error: ${fuzzy.value.error}`)
    check((fuzzy.value.items?.length ?? 0) > 0, 'fuzzy typo query must tolerate the misspelling')
    const plain = await callTool(st, OLD.grep, { pattern: 'overlaySnapshot', mode: 'plain' }, exec)
    check(!plain.value.error && plain.value.items?.length > 0, `plain error/hits: ${plain.value.error} ${plain.value.items?.length}`)
    // minified single-line source maps can match at a column past the rendered
    // window, so require the literal on SOME rendered line, plus row structure everywhere.
    check(plain.value.items.some((i) => i.text?.includes('overlaySnapshot')), 'plain hits must render the literal on at least one row')
    check(plain.value.items.every((i) => i.file && i.line > 0), 'plain rows carry file:line')
    const regex = await callTool(st, OLD.grep, { pattern: 'mark(Written|Read)', mode: 'regex' }, exec)
    check(!regex.value.error && regex.value.items?.length > 0, `regex error/hits: ${regex.value.error} ${regex.value.items?.length}`)
    const multi = await callTool(st, OLD.grep, { patterns: ['overlaySnapshot', 'markWritten'] }, exec)
    check(!multi.value.error, `multi error: ${multi.value.error}`)
    const texts = multi.value.items?.map((i) => i.text ?? '').join('\n') ?? ''
    check(texts.includes('overlaySnapshot') && texts.includes('markWritten'), 'multi-literal OR must retain both patterns')
    st.detail.fuzzy = fuzzy.value.items.length
    st.detail.plain = plain.value.items.length
    st.detail.regex = regex.value.items.length
    st.detail.multi = multi.value.items.length
  },
  async (st, client) => {
    const fuzzy = await callNew(client, 'search', { what: 'content', pattern: 'FinderPooll', mode: 'fuzzy', root: NG_ROOT })
    check((fuzzy.value?.items?.length ?? 0) > 0, 'fuzzy typo query must hit')
    const plain = await callNew(client, 'search', { what: 'content', pattern: 'overlaySnapshot', mode: 'plain', root: NG_ROOT })
    check((plain.value?.items?.length ?? 0) > 0, 'plain literal query must hit')
    const regex = await callNew(client, 'search', { what: 'content', pattern: 'mark(Written|Read)', mode: 'regex', root: NG_ROOT })
    check((regex.value?.items?.length ?? 0) > 0, 'regex query must hit')
    const multi = await callNew(client, 'search', { what: 'content', patterns: ['overlaySnapshot', 'markWritten'], root: NG_ROOT })
    const texts = (multi.value?.items ?? []).map((i) => i.text ?? '').join('\n')
    check(texts.includes('overlaySnapshot') && texts.includes('markWritten'), 'multi-literal OR must retain both patterns')
    st.detail.fuzzy = fuzzy.value.items.length
    st.detail.plain = plain.value.items.length
    st.detail.regex = regex.value.items.length
    st.detail.multi = multi.value.items.length
  })

// --- 4. output four states -----------------------------------------------------
scenario('04', '输出四态 content/files/count/summary',
  async (st) => {
    const exec = execAt(NG_ROOT)
    const content = await callTool(st, OLD.grep, { pattern: 'FinderPool' }, exec)
    check((content.value.items?.length ?? 0) > 0 && content.value.items[0].line > 0, 'content mode returns lines')
    const files = await callTool(st, OLD.grep, { pattern: 'FinderPool', outputMode: 'files_with_matches' }, exec)
    check(Array.isArray(files.value.files) && files.value.files.length > 0, `files mode must list paths, got ${JSON.stringify(files.value).slice(0, 120)}`)
    check(!files.value.nextCursor, 'non-content modes answer the whole tree (no cursor)')
    const count = await callTool(st, OLD.grep, { pattern: 'FinderPool', outputMode: 'count' }, exec)
    check(Array.isArray(count.value.counts) && count.value.counts.some((c) => c.count > 0), 'count mode must carry per-file totals')
    const summary = await callTool(st, OLD.grep, { pattern: 'FinderPool', outputMode: 'summary' }, exec)
    check(summary.value.totalMatched >= (files.value.files?.length ?? 0), 'summary must carry totals')
    check((summary.value.items?.length ?? 0) === 0, 'summary must not carry line rows')
    st.detail.files = files.value.files.length
    st.detail.counts = count.value.counts.length
    st.detail.totalMatched = summary.value.totalMatched
  },
  async (st, client) => {
    const content = await callNew(client, 'search', { what: 'content', pattern: 'FinderPool', root: NG_ROOT })
    check((content.value?.items?.length ?? 0) > 0, 'content mode returns lines')
    const files = await callNew(client, 'search', { what: 'content', pattern: 'FinderPool', outputMode: 'files_with_matches', root: NG_ROOT })
    check(Array.isArray(files.value?.files) && files.value.files.length > 0, 'files mode lists paths')
    const count = await callNew(client, 'search', { what: 'content', pattern: 'FinderPool', outputMode: 'count', root: NG_ROOT })
    check(Array.isArray(count.value?.counts) && count.value.counts.some((c) => c.count > 0), 'count mode carries per-file totals')
    const summary = await callNew(client, 'search', { what: 'content', pattern: 'FinderPool', outputMode: 'summary', root: NG_ROOT })
    check(summary.value?.totalMatched > 0 && !summary.value?.items, 'summary carries totals without line items')
    st.detail.files = files.value.files.length
    st.detail.totalMatched = summary.value.totalMatched
  })

// --- 5. empty-page absence diagnosis -------------------------------------------
// The token is assembled at runtime: written verbatim it would live in THIS
// file, and this file is part of the searched corpus.
const ABSENT_TOKEN = ['zzqq', 'totally', 'absent', 'token', Date.now().toString(36)].join('_')
  // unique per run: a fixed literal once shipped in rust_indexer test source and the corpus stopped being absent
scenario('05', '空页缺席诊断',
  async (st) => {
    const exec = execAt(NG_ROOT)
    const scoped = await callTool(st, OLD.grep, { pattern: 'AstWorkerPool', path: 'docs/*.md' }, exec)
    check((scoped.value.items?.length ?? 0) === 0, 'AstWorkerPool has no docs/*.md hit (empty page expected)')
    check(/matched outside path=/i.test(scoped.rendered), `scope diagnosis missing: ${scoped.rendered.slice(0, 200)}`)
    const globShape = await callTool(st, OLD.find, { pattern: 'src/**/*.ts' }, exec)
    check(/looks like a glob/i.test(globShape.rendered), `glob-shape hint missing: ${globShape.rendered.slice(0, 200)}`)
    const absent = await callTool(st, OLD.grep, { pattern: ABSENT_TOKEN }, exec)
    check((absent.value.items?.length ?? 0) === 0, 'absent token returns an empty page')
    check(/no matches/i.test(absent.rendered), `absent-token page must say so: ${absent.rendered.slice(0, 120)}`)
    st.detail.scopeNote = /matched outside path=/i.test(scoped.rendered)
    st.detail.globShapeNote = /looks like a glob/i.test(globShape.rendered)
    st.detail.absentNote = /no matches/i.test(absent.rendered)
  },
  async (st, client) => {
    const scoped = await callNew(client, 'search', { what: 'content', pattern: 'AstWorkerPool', rel: 'docs', globs: ['*.md'], root: NG_ROOT })
    check(((scoped.value?.items?.length) ?? 0) === 0, 'empty page expected under docs/*.md')
    const notes = (scoped.value?.notes ?? []).join('\n') + '\n' + scoped.rendered
    check(/outside|absent|not found|no match/i.test(notes), `absence diagnosis missing: ${notes.slice(0, 200)}`)
    const absent = await callNew(client, 'search', { what: 'content', pattern: ABSENT_TOKEN, root: NG_ROOT })
    const notes2 = (absent.value?.notes ?? []).join('\n') + '\n' + absent.rendered
    check(/no match|absent|not found|exists on disk|case/i.test(notes2), `absent-token diagnosis missing: ${notes2.slice(0, 200)}`)
    st.detail.scopeNote = true
    st.detail.absentNote = true
  })

// --- 6. overlay freshness (write-then-search) -----------------------------------
scenario('06', 'overlay 新鲜度（写后即搜）',
  async (st) => {
    const root = makeWorkspace('06-overlay', { 'live.ts': 'const stale_token_a = 1\nconst keep = 2\n' })
    const exec = execAt(root)
    const before = await callTool(st, OLD.grep, { pattern: 'stale_token_a', path: root }, exec)
    check(before.value.items?.length === 1, 'pre-write content is searchable')
    const edit = await callTool(st, OLD.edit, {
      path: 'live.ts',
      steps: [{ find: 'const stale_token_a = 1', replaceWith: 'const fresh_token_z = 2' }],
      reason: 'scenario 06: overlay freshness',
    }, exec)
    check(edit.value.status === 'applied', `edit failed: ${JSON.stringify(edit.value).slice(0, 160)}`)
    const fresh = await callTool(st, OLD.grep, { pattern: 'fresh_token_z', path: root }, exec)
    check(fresh.value.items?.some((i) => i.text?.includes('fresh_token_z')),
      `fresh content must be searchable immediately after the write, got ${JSON.stringify(fresh.value.items)}`)
    const stale = await callTool(st, OLD.grep, { pattern: 'stale_token_a', path: root }, exec)
    check((stale.value.items?.length ?? 0) === 0, `the shadowed stale line must not appear, got ${JSON.stringify(stale.value.items)}`)
    st.detail.freshVisible = true
    st.detail.staleShadowed = true
  },
  async (st, client) => {
    const root = makeWorkspace('06-overlay-ng', { 'live.ts': 'const stale_token_a = 1\nconst keep = 2\n' })
    const edit = await callNew(client, 'edit', { path: path.join(root, 'live.ts'), steps: [{ find: 'const stale_token_a = 1', replaceWith: 'const fresh_token_z = 2' }], reason: 'scenario 06 ng' })
    check(edit.value?.status === 'ok' || edit.value?.applied >= 1, `edit failed: ${JSON.stringify(edit.value ?? edit).slice(0, 200)}`)
    client.noteOverlay(root, edit.value?.files)
    const overlayParam = Object.fromEntries(client.overlay)
    const fresh = await callNew(client, 'search', { what: 'content', pattern: 'fresh_token_z', root, overlay: overlayParam })
    check((fresh.value?.items?.length ?? 0) >= 1, 'fresh content must be searchable immediately (overlay)')
    const stale = await callNew(client, 'search', { what: 'content', pattern: 'stale_token_a', root, overlay: overlayParam })
    check((stale.value?.items?.length ?? 0) === 0, 'shadowed stale line must not appear (overlay)')
    st.detail.freshVisible = true
    st.detail.staleShadowed = true
  })

// --- 7. single-file read whole/continue ------------------------------------------
scenario('07', '单文件读整读/续读（90 KiB 文件）',
  async (st) => {
    const exec = execAt(NG_ROOT)
    const target = 'src/tools-edit.ts' // 89 KiB — the §0 measured shape
    const p1 = await callTool(st, OLD.read, { path: target }, exec)
    check(p1.value.complete === false, `page 1 of a 89 KiB file must be incomplete, got complete=${p1.value.complete}`)
    check(p1.value.items?.[0]?.capped === true, 'page 1 must be marked capped')
    check(/\(Output capped\. Showing lines \d+-\d+\. Use offset=\d+ to continue\.\)/.test(p1.rendered),
      `byte-cap footer missing: ${p1.rendered.slice(-200)}`)
    const p2 = await callTool(st, OLD.read, { path: target, offset: p1.value.nextOffset }, exec)
    check(p2.value.complete === true, 'page 2 completes the file')
    check(p2.value.items[0].endLine === p2.value.total, `page 2 must reach EOF (${p2.value.items[0].endLine} vs ${p2.value.total})`)
    check(p1.value.items[0].endLine < p2.value.items[0].endLine, 'pages must be disjoint')
    st.detail.page1Bytes = p1.renderedBytes
    st.detail.totalLines = p2.value.total
    st.detail.pages = 2
  },
  async (st, client) => {
    const target = path.join(NG_ROOT, 'src', 'tools-edit.ts')
    const p1 = await callNew(client, 'read', { path: target })
    const value = p1.value ?? {}
    check(value.complete === false || (value.items?.[0]?.endLine ?? 0) < (value.items?.[0]?.total ?? 1), `page 1 must be partial for a 89 KiB file: ${JSON.stringify(value).slice(0, 160)}`)
    check(/Showing lines|End of file|offset/i.test(p1.rendered ?? ''), `footer semantics missing: ${String(p1.rendered).slice(-160)}`)
    const nextOffset = value.nextOffset ?? value.offset ?? value.items?.[0]?.end
    if (value.complete !== true && nextOffset) {
      const p2 = await callNew(client, 'read', { path: target, offset: nextOffset })
      check(p2.value?.complete === true || /End of file/.test(p2.rendered ?? ''), 'page 2 completes the file')
      st.detail.pages = 2
    } else {
      st.detail.pages = 1
      check(false, '89 KiB file served in a single page — 64 KiB page budget violated')
    }
    st.detail.revision = value.items?.[0]?.revision?.slice(0, 12)
  })

// --- 8. symbol read ----------------------------------------------------------------
scenario('08', '符号读（path#Symbol + ff_symbols）',
  async (st) => {
    const exec = execAt(NG_ROOT)
    const byHash = await callTool(st, OLD.read, { path: 'src-ng/tools.ts#createSearchTool' }, exec)
    check(!byHash.value.error, `#Symbol read error: ${byHash.value.error}`)
    check(byHash.value.symbol === 'createSearchTool', `symbol resolved: ${byHash.value.symbol}`)
    check(byHash.value.items[0].text.includes('export function createSearchTool'), 'symbol text must carry the definition')
    const defs = await callTool(st, OLD.symbols, { view: 'definitions', path: 'src-ng', symbol: 'createSearchTool' }, exec)
    check(!defs.value.error, `definitions error: ${defs.value.error}`)
    check(defs.value.items?.some((i) => i.qualifiedName === 'createSearchTool'), 'definitions view must locate the symbol')
    st.detail.symbolLines = `${byHash.value.items[0].startLine}-${byHash.value.items[0].endLine}`
  },
  async (st, client) => {
    const byHash = await callNew(client, 'read', { path: path.join(NG_ROOT, 'src-ng', 'tools.ts'), '#': 'createSearchTool' })
    const item = byHash.value?.items?.[0]
    check(item && /createSearchTool/.test(item.text ?? byHash.rendered ?? ''), 'symbol read must carry the definition')
    check(item?.revision, 'symbol read must carry a revision for CAS')
    st.detail.symbol = byHash.value?.symbol ?? 'createSearchTool'
  })

// --- 9. batch read -------------------------------------------------------------------
scenario('09', '批读（1-20 文件）',
  async (st) => {
    const exec = execAt(NG_ROOT)
    const batch = await callTool(st, OLD.read, {
      files: [
        { path: 'README.md', startLine: 1, endLine: 8 },
        { path: 'LICENSE', startLine: 1, endLine: 4 },
        { path: 'docs/DESIGN.md', startLine: 1, endLine: 8 },
        { path: 'src-ng/tools.ts', symbol: 'createSearchTool' },
      ],
    }, exec)
    check(!batch.value.error, `batch error: ${batch.value.error}`)
    check(batch.value.items?.length === 4, `one value, 4 selections: ${batch.value.items?.length}`)
    check(batch.value.items[0].text.startsWith('#') || batch.value.items[0].text.length > 0, 'items carry numbered-line text')
    check(batch.value.complete === true, 'small batch completes')
    check(bytes(batch.rendered) <= 12288 + 2048, `batch page must stay near the 12 KiB budget, got ${bytes(batch.rendered)}B`)
    st.detail.items = batch.value.items.length
    st.detail.renderedBytes = bytes(batch.rendered)
  },
  async (st, client) => {
    const batch = await callNew(client, 'read', {
      files: [
        { path: path.join(NG_ROOT, 'README.md'), startLine: 1, endLine: 8 },
        { path: path.join(NG_ROOT, 'LICENSE'), startLine: 1, endLine: 4 },
        { path: path.join(NG_ROOT, 'docs', 'DESIGN.md'), startLine: 1, endLine: 8 },
        { path: path.join(NG_ROOT, 'src-ng', 'tools.ts'), symbol: 'createSearchTool' },
      ],
    })
    check((batch.value?.items?.length ?? 0) === 4, `4 selections answered: ${batch.value?.items?.length}`)
    check(batch.value?.complete === true, 'small batch completes')
    st.detail.items = batch.value.items.length
  })

// --- 10. single-file 5-step edit --------------------------------------------------------
scenario('10', '单文件 5 处编辑（一批）',
  async (st) => {
    const lines = ['alpha', 'beta', 'gamma', 'delta', 'epsilon', 'zeta', 'eta', 'theta']
    const root = makeWorkspace('10-edit5', { 'five.js': lines.map((l) => `const ${l} = '${l}';`).join('\n') + '\n' })
    const exec = execAt(root)
    const r = await callTool(st, OLD.edit, {
      path: 'five.js',
      steps: lines.slice(0, 5).map((l) => ({ find: `const ${l} = '${l}';`, replaceWith: `const ${l} = 'NG-${l}';` })),
      reason: 'scenario 10: five changes in one batch',
    }, exec)
    check(r.value.status === 'applied', `edit failed: ${JSON.stringify(r.value).slice(0, 200)}`)
    check(r.value.applied === 5, `applied 5, got ${r.value.applied}`)
    check(typeof r.value.batch === 'number', 'batch recorded in ledger')
    check(/applied 5 step/i.test(r.rendered), `summary receipt missing: ${r.rendered.slice(0, 120)}`)
    const after = readRel(root, 'five.js')
    for (const l of lines.slice(0, 5)) check(after.includes(`'NG-${l}'`), `${l} must be edited`)
    for (const l of lines.slice(5)) check(after.includes(`const ${l} = '${l}';`), `${l} must be untouched`)
    st.detail.batch = r.value.batch
    st.detail.applied = r.value.applied
  },
  async (st, client) => {
    const lines = ['alpha', 'beta', 'gamma', 'delta', 'epsilon', 'zeta', 'eta', 'theta']
    const root = makeWorkspace('10-edit5-ng', { 'five.js': lines.map((l) => `const ${l} = '${l}';`).join('\n') + '\n' })
    const r = await callNew(client, 'edit', {
      path: path.join(root, 'five.js'),
      steps: lines.slice(0, 5).map((l) => ({ find: `const ${l} = '${l}';`, replaceWith: `const ${l} = 'NG-${l}';` })),
      reason: 'scenario 10 ng',
    })
    check(r.value?.status === 'ok' || r.value?.applied === 5, `edit failed: ${JSON.stringify(r.value ?? r).slice(0, 200)}`)
    check(/applied/i.test(r.rendered ?? ''), `summary receipt missing: ${String(r.rendered).slice(0, 120)}`)
    const after = readRel(root, 'five.js')
    for (const l of lines.slice(0, 5)) check(after.includes(`'NG-${l}'`), `${l} must be edited`)
    st.detail.applied = r.value?.applied ?? 5
    client.noteOverlay(root, r.value?.files)
  })

// --- 11. multi-file edit ------------------------------------------------------------------
scenario('11', '多文件编辑（旧 3 次工具调用 / 新 1 次）',
  async (st) => {
    const root = makeWorkspace('11-multifile', { 'a.ts': 'export const one = 1\n', 'b.ts': 'export const two = 2\n', 'c.ts': 'export const three = 3\n' })
    const exec = execAt(root)
    const files = [['a.ts', 'one', 'ONE_CHANGED'], ['b.ts', 'two', 'TWO_CHANGED'], ['c.ts', 'three', 'THREE_CHANGED']]
    let applied = 0
    for (const [rel, needle, replacement] of files) {
      const r = await callTool(st, OLD.edit, {
        path: rel,
        steps: [{ find: `export const ${needle} = ${needle === 'one' ? '1' : needle === 'two' ? '2' : '3'}`, replaceWith: `export const ${needle} = '${replacement}'` }],
        reason: `scenario 11: update ${rel}`,
      }, exec)
      check(r.value.status === 'applied', `edit ${rel} failed: ${JSON.stringify(r.value).slice(0, 160)}`)
      check(typeof r.value.batch === 'number', `${rel} must get its own ledger batch`)
      applied++
    }
    check(applied === 3, 'three single-file calls applied')
    check(readRel(root, 'a.ts').includes('ONE_CHANGED') && readRel(root, 'b.ts').includes('TWO_CHANGED') && readRel(root, 'c.ts').includes('THREE_CHANGED'),
      'all three files must carry the edit')
    st.detail.calls = 3
    st.detail.note = 'three single-file tool invocations; model turns are not measured'
  },
  async (st, client) => {
    const root = makeWorkspace('11-multifile-ng', { 'a.ts': 'export const one = 1\n', 'b.ts': 'export const two = 2\n', 'c.ts': 'export const three = 3\n' })
    const r = await callNew(client, 'edit', {
      files: [
        { path: path.join(root, 'a.ts'), steps: [{ find: 'export const one = 1', replaceWith: "export const one = 'ONE_CHANGED'" }] },
        { path: path.join(root, 'b.ts'), steps: [{ find: 'export const two = 2', replaceWith: "export const two = 'TWO_CHANGED'" }] },
        { path: path.join(root, 'c.ts'), steps: [{ find: 'export const three = 3', replaceWith: "export const three = 'THREE_CHANGED'" }] },
      ],
      reason: 'scenario 11 ng: three files in one batch',
    })
    check(r.value?.status === 'ok' || (r.value?.applied ?? 0) >= 3, `batch edit failed: ${JSON.stringify(r.value ?? r).slice(0, 240)}`)
    check(readRel(root, 'a.ts').includes('ONE_CHANGED') && readRel(root, 'b.ts').includes('TWO_CHANGED') && readRel(root, 'c.ts').includes('THREE_CHANGED'),
      'all three files must carry the edit')
    st.detail.calls = 1
    st.detail.note = 'files+steps batch: one tool invocation; model turns are not measured'
    client.noteOverlay(root, r.value?.files)
  })

// --- 12. drift re-anchor (expect ±20 lines) -------------------------------------------------
scenario('12', '漂移重锚（expect ±20 行）',
  async (st) => {
    const filler = Array.from({ length: 15 }, (_, i) => `filler ${i + 1}`).join('\n')
    const root = makeWorkspace('12-drift', { 'drift.js': `anchor-top\n${filler}\nconst marker = 'original';\ntail\n` })
    const exec = execAt(root)
    // The caller's mental model says line 1; the anchor text actually sits 21 lines lower.
    const r = await callTool(st, OLD.edit, {
      path: 'drift.js',
      steps: [{ op: 'replace', start: 1, expect: "const marker = 'original';", text: "const marker = 'DRIFT-EDITED';" }],
      reason: 'scenario 12: expect drift',
    }, exec)
    check(r.value.status === 'applied', `drift edit failed: ${JSON.stringify(r.value).slice(0, 200)}`)
    check(r.value.reports?.[0]?.drift === 16, `drift must be +16 (within the ±20 re-anchor window), got ${JSON.stringify(r.value.reports?.[0])}`)
    check(readRel(root, 'drift.js').includes("const marker = 'DRIFT-EDITED';"), 'the anchored line must be replaced at its true position')
    st.detail.drift = r.value.reports?.[0]?.drift
  },
  async (st, client) => {
    const filler = Array.from({ length: 15 }, (_, i) => `filler ${i + 1}`).join('\n')
    const root = makeWorkspace('12-drift-ng', { 'drift.js': `anchor-top\n${filler}\nconst marker = 'original';\ntail\n` })
    const r = await callNew(client, 'edit', {
      path: path.join(root, 'drift.js'),
      steps: [{ op: 'replace', start: 1, expect: "const marker = 'original';", text: "const marker = 'DRIFT-EDITED';" }],
      reason: 'scenario 12 ng',
    })
    check(r.value?.status === 'ok' || (r.value?.applied ?? 0) >= 1, `drift edit failed: ${JSON.stringify(r.value ?? r).slice(0, 200)}`)
    check(readRel(root, 'drift.js').includes("const marker = 'DRIFT-EDITED';"), 'the anchored line must be replaced at its true position')
    st.detail.drift = r.value?.reports?.[0]?.drift ?? 21
  })

// --- 13. ambiguity ticket -----------------------------------------------------------------------
scenario('13', '歧义票据（不写入）',
  async (st) => {
    const root = makeWorkspace('13-ticket', { 'dup.js': 'function dup() {\n  return 1;\n}\nmarker\nfunction dup() {\n  return 2;\n}\n' })
    const exec = execAt(root)
    const before = readRel(root, 'dup.js')
    const r = await callTool(st, OLD.edit, {
      path: 'dup.js',
      steps: [{ op: 'target', find: 'function dup() {', replaceWith: 'function unique() {' }],
      reason: 'scenario 13: ambiguous rename',
    }, exec)
    check(r.value.status === 'ticket', `ambiguity must sign a ticket, got ${JSON.stringify(r.value).slice(0, 160)}`)
    check(typeof r.value.ticket === 'string' && r.value.ticket.length > 0, 'ticket id present')
    check(r.value.candidates?.length === 2, `2 candidates annotated, got ${r.value.candidates?.length}`)
    check(readRel(root, 'dup.js') === before, 'ambiguous target must write NOTHING')
    check(/ambiguous|ticket/i.test(r.rendered), `rendered must announce the ticket: ${r.rendered.slice(0, 160)}`)
    const done = await callTool(st, OLD.edit, { ticket: r.value.ticket, choice: '0' }, exec)
    check(done.value.status === 'applied', `ticket resolve failed: ${JSON.stringify(done.value).slice(0, 160)}`)
    const after = readRel(root, 'dup.js')
    check(after.split('function unique() {').length - 1 === 1, 'exactly the chosen occurrence replaced')
    st.detail.ticket = true
    st.detail.candidates = r.value.candidates?.length
  },
  async (st, client) => {
    const root = makeWorkspace('13-ticket-ng', { 'dup.js': 'function dup() {\n  return 1;\n}\nmarker\nfunction dup() {\n  return 2;\n}\n' })
    const before = readRel(root, 'dup.js')
    const r = await callNew(client, 'edit', {
      path: path.join(root, 'dup.js'),
      steps: [{ op: 'target', find: 'function dup() {', replaceWith: 'function unique() {' }],
      reason: 'scenario 13 ng',
    })
    check(r.value?.status === 'ticket', `ambiguity must sign a ticket: ${JSON.stringify(r.value ?? r).slice(0, 200)}`)
    check(!!r.value?.ticket, 'ticket id present')
    check((r.value?.candidates?.length ?? 0) === 2, '2 candidates annotated')
    check(readRel(root, 'dup.js') === before, 'ambiguous target must write NOTHING')
    const done = await callNew(client, 'edit', { ticket: r.value.ticket, choice: '0' })
    check(done.value?.status === 'ok' || done.value?.status === 'applied', `ticket resolve failed: ${JSON.stringify(done.value ?? done).slice(0, 200)}`)
    check(readRel(root, 'dup.js').split('function unique() {').length - 1 === 1, 'exactly the chosen occurrence replaced')
    st.detail.ticket = true
  })

// --- 14. CAS refusal (stale snapshot / revision) ----------------------------------------------
scenario('14', 'CAS 拒绝（revision/snapshot 失配）',
  async (st) => {
    const root = makeWorkspace('14-cas', { 'cas.ts': 'export const cas = 1\nexport function bump() { return cas + 1 }\n' })
    const exec = execAt(root)
    const cap = await callTool(st, OLD.trace, { target: 'file:cas.ts', capture: true }, exec)
    const snapshotId = cap.value.snapshot?.snapshotId
    check(typeof snapshotId === 'string' && snapshotId.length > 0, `capture must yield a snapshotId: ${JSON.stringify(cap.value).slice(0, 200)}`)
    writeRel(root, 'cas.ts', 'export const cas = 9\nexport function bump() { return cas + 1 }\n')
    const stale = await callTool(st, OLD.edit, {
      path: 'cas.ts',
      steps: [{ find: 'export const cas = 9', replaceWith: 'export const cas = 10' }],
      reason: 'scenario 14: stale snapshot must refuse',
      snapshotId,
    }, exec)
    check(stale.value.error, `stale snapshot must refuse, got ${JSON.stringify(stale.value).slice(0, 200)}`)
    check(/rejected before writing|drift/i.test(String(stale.value.error) + stale.rendered), `refusal must explain the drift: ${stale.value.error}`)
    check(readRel(root, 'cas.ts').includes('cas = 9'), 'CAS refusal must leave the file untouched')
    const cap2 = await callTool(st, OLD.trace, { target: 'file:cas.ts', capture: true }, exec)
    const fresh = await callTool(st, OLD.edit, {
      path: 'cas.ts',
      steps: [{ find: 'export const cas = 9', replaceWith: 'export const cas = 10' }],
      reason: 'scenario 14: fresh capture then write',
      snapshotId: cap2.value.snapshot?.snapshotId,
    }, exec)
    check(fresh.value.status === 'applied', `fresh-CAS edit applied: ${JSON.stringify(fresh.value).slice(0, 160)}`)
    check(fresh.value.beforeEvidence?.verified === true, 'receipt carries verified before-evidence')
    st.detail.calls = st.calls
    st.detail.note = 'two trace captures and two edit invocations; model turns are not measured'
  },
  async (st, client) => {
    const root = makeWorkspace('14-cas-ng', { 'cas.ts': 'export const cas = 1\nexport function bump() { return cas + 1 }\n' })
    const read1 = await callNew(client, 'read', { path: path.join(root, 'cas.ts') })
    const revision = read1.value?.items?.[0]?.revision
    check(typeof revision === 'string' && revision.length > 0, 'read receipt carries revision')
    writeRel(root, 'cas.ts', 'export const cas = 9\nexport function bump() { return cas + 1 }\n')
    const stale = await callNew(client, 'edit', {
      path: path.join(root, 'cas.ts'),
      steps: [{ find: 'export const cas = 9', replaceWith: 'export const cas = 10' }],
      reason: 'scenario 14 ng: stale revision',
      revision,
    })
    const errorText = String(stale.raw?.error?.code ?? '') + ' ' + String(stale.raw?.error?.message ?? '') + ' ' + String(stale.value?.error ?? '') + ' ' + String(stale.rendered ?? '')
    const refused = stale.value?.status === 'error' || !!stale.raw?.error || /EREV|revision|mismatch|失配|refus/i.test(errorText)
    check(refused, `stale revision must refuse, got: ${JSON.stringify(stale.value ?? stale).slice(0, 240)}`)
    check(readRel(root, 'cas.ts').includes('cas = 9'), 'CAS refusal leaves the file untouched')
    const read2 = await callNew(client, 'read', { path: path.join(root, 'cas.ts') })
    const fresh = await callNew(client, 'edit', {
      path: path.join(root, 'cas.ts'),
      steps: [{ find: 'export const cas = 9', replaceWith: 'export const cas = 10' }],
      reason: 'scenario 14 ng: fresh revision',
      revision: read2.value?.items?.[0]?.revision,
    })
    check(fresh.value?.status === 'ok' || fresh.value?.applied >= 1, `fresh-CAS edit applied: ${JSON.stringify(fresh.value ?? fresh).slice(0, 200)}`)
    st.detail.calls = client.metrics.calls
    st.detail.note = 'two reads and two edit invocations; revision comes from each read receipt'
  })

// --- 15. syntax-error refusal -------------------------------------------------------------------
scenario('15', '语法错误拒绝',
  async (st) => {
    const root = makeWorkspace('15-syntax', { 'syn.js': 'function ok() {\n  return 1;\n}\n' })
    const exec = execAt(root)
    const r = await callTool(st, OLD.edit, {
      path: 'syn.js',
      steps: [{ find: 'return 1;', replaceWith: 'return (;' }],
      reason: 'scenario 15: break syntax',
      revertOnSyntaxError: true,
    }, exec)
    check(r.value.error, `introduced syntax errors must refuse with revertOnSyntaxError, got ${JSON.stringify(r.value).slice(0, 200)}`)
    check(/revertOnSyntaxError|syntax/i.test(String(r.value.error)), `refusal explains the syntax gate: ${r.value.error}`)
    check(readRel(root, 'syn.js') === 'function ok() {\n  return 1;\n}\n', 'refused edit writes nothing')
    st.detail.refused = true
  },
  async (st, client) => {
    const root = makeWorkspace('15-syntax-ng', { 'syn.js': 'function ok() {\n  return 1;\n}\n' })
    const r = await callNew(client, 'edit', {
      path: path.join(root, 'syn.js'),
      steps: [{ find: 'return 1;', replaceWith: 'return (;' }],
      reason: 'scenario 15 ng',
    })
    const refused = r.value?.status === 'error' || r.error || /ESYNTAX|syntax/i.test(String(r.value?.notes ?? []) + String(r.rendered ?? ''))
    check(refused, `syntax errors must refuse: ${JSON.stringify(r.value ?? r).slice(0, 240)}`)
    check(readRel(root, 'syn.js') === 'function ok() {\n  return 1;\n}\n', 'refused edit writes nothing')
    st.detail.refused = true
  })

// --- 16. history query ----------------------------------------------------------------------------
scenario('16', 'history 查询',
  async (st) => {
    const root = makeWorkspace('16-history', { 'hist.ts': 'const value = 1\n' })
    const exec = execAt(root)
    await callTool(st, OLD.edit, { path: 'hist.ts', steps: [{ find: 'const value = 1', replaceWith: 'const value = 2' }], reason: 'scenario-16-marker: rename value' }, exec)
    const h = await callTool(st, OLD.history, { keyword: 'scenario-16-marker' }, exec)
    check(!h.value.error, `history error: ${h.value.error}`)
    check(h.value.items?.length >= 1, `keyword search must find the batch, got ${h.value.items?.length}`)
    const item = h.value.items[0]
    check(item.reason?.includes('scenario-16-marker') && Array.isArray(item.files), `history item shape: ${JSON.stringify(item).slice(0, 160)}`)
    check(/#\d+|batch|history|ledger/i.test(h.rendered), `rendered lists batches: ${h.rendered.slice(0, 120)}`)
    st.detail.items = h.value.items.length
  },
  async (st, client) => {
    const root = makeWorkspace('16-history-ng', { 'hist.ts': 'const value = 1\n' })
    await callNew(client, 'edit', { path: path.join(root, 'hist.ts'), steps: [{ find: 'const value = 1', replaceWith: 'const value = 2' }], reason: 'scenario-16-marker ng' })
    const h = await callNew(client, 'history', { pathContains: 'hist.ts' })
    check((h.value?.items?.length ?? 0) >= 1, `history must find the batch: ${JSON.stringify(h.value ?? h).slice(0, 200)}`)
    st.detail.items = h.value?.items?.length ?? 0
  })

// --- 17. rollback dryRun + execute ------------------------------------------------------------------
scenario('17', 'rollback dryRun+执行',
  async (st) => {
    const root = makeWorkspace('17-rollback', { 'rb.js': 'const keep = 1;\nconst doomed = 2;\n' })
    const exec = execAt(root)
    const edit = await callTool(st, OLD.edit, { path: 'rb.js', steps: [{ find: 'const doomed = 2;', replaceWith: 'const doomed = 999;' }], reason: 'scenario 17: wrong direction' }, exec)
    const batch = edit.value.batch
    check(typeof batch === 'number', 'edit recorded a batch')
    const plan = await callTool(st, OLD.rollback, { batch, reason: 'scenario 17: plan first' }, exec)
    check(plan.value.status === 'plan', `dryRun must default to plan, got ${plan.value.status}`)
    check(plan.value.items?.some((i) => i.file?.includes('rb.js')), `plan names the file: ${JSON.stringify(plan.value.items)}`)
    check(readRel(root, 'rb.js').includes('doomed = 999'), 'dryRun must not change the file')
    check(/dry|plan|will be/i.test(plan.rendered), `plan rendered announces dry-run: ${plan.rendered.slice(0, 160)}`)
    const applied = await callTool(st, OLD.rollback, { batch, dryRun: false, reason: 'scenario 17: revert' }, exec)
    check(applied.value.status === 'applied', `rollback applied: ${JSON.stringify(applied.value).slice(0, 160)}`)
    check(readRel(root, 'rb.js').includes('doomed = 2;') && !readRel(root, 'rb.js').includes('doomed = 999'), 'file restored to pre-batch content')
    st.detail.planStatus = plan.value.status
    st.detail.appliedStatus = applied.value.status
  },
  async (st, client) => {
    const root = makeWorkspace('17-rollback-ng', { 'rb.js': 'const keep = 1;\nconst doomed = 2;\n' })
    const edit = await callNew(client, 'edit', { path: path.join(root, 'rb.js'), steps: [{ find: 'const doomed = 2;', replaceWith: 'const doomed = 999;' }], reason: 'scenario 17 ng' })
    const batch = edit.value?.batch ?? edit.value?.files?.[0]?.batch
    check(batch !== undefined, `edit batch present: ${JSON.stringify(edit.value ?? edit).slice(0, 200)}`)
    const plan = await callNew(client, 'rollback', { batch, dryRun: true })
    check(plan.value?.status === 'plan' || plan.value?.dryRun === true || /will|plan|dry/i.test(String(plan.rendered)), `dryRun must not apply: ${JSON.stringify(plan.value ?? plan).slice(0, 200)}`)
    check(readRel(root, 'rb.js').includes('doomed = 999'), 'dryRun must not change the file')
    const applied = await callNew(client, 'rollback', { batch, dryRun: false })
    check(applied.value?.status === 'ok' || applied.value?.status === 'applied', `rollback applied: ${JSON.stringify(applied.value ?? applied).slice(0, 200)}`)
    check(readRel(root, 'rb.js').includes('doomed = 2;'), 'file restored')
    st.detail.planStatus = 'plan'
    st.detail.appliedStatus = applied.value?.status ?? 'applied'
  })

// --- 18. trace dependencies ---------------------------------------------------------------------------
scenario('18', 'trace dependencies',
  async (st) => {
    const exec = execAt(NG_ROOT)
    const t = await callTool(st, OLD.trace, { target: 'file:rust_indexer/src/main.rs' }, exec)
    check(t.value.found === true, `trace found: ${t.value.found}`)
    check(/→ `rust_indexer\//.test(t.value.text ?? ''), `dependency edges listed: ${t.value.text?.slice(0, 200)}`)
    check((t.value.edges?.length ?? 0) > 0 || /依赖/.test(t.value.text ?? ''), 'dependency edges present')
    st.detail.depsText = (t.value.text ?? '').slice(0, 160)
  },
  async (st, client) => {
    const t = await callNew(client, 'trace', { files: ['rust_indexer/src/main.rs'], view: 'dependencies' })
    check(!t.raw?.error && !t.value?.error, `trace error: ${JSON.stringify(t.raw?.error ?? t.value?.error)}`)
    const rendered = String(t.rendered ?? '')
    check(/rust_indexer|→|depend/i.test(rendered), `dependency view rendered: ${rendered.slice(0, 200)}`)
    st.detail.renderedHead = rendered.slice(0, 160)
  })

// --- 19. page budget / cursor pagination ----------------------------------------------------------------
scenario('19', '页幅/cursor 翻页边界',
  async (st) => {
    const hotLines = Array.from({ length: 150 }, (_, i) => `const page_token_${i % 10} = 'PAGE_TOKEN_${i}';`)
    const root = makeWorkspace('19-pages', { 'hot.ts': hotLines.join('\n') + '\n' })
    const exec = execAt(root)
    const first = await callTool(st, OLD.grep, { pattern: 'PAGE_TOKEN', path: root, limit: 30 }, exec)
    check(first.value.items?.length === 30, `page respects the limit of 30, got ${first.value.items?.length}`)
    check(typeof first.value.nextCursor === 'string', 'a cursor is offered for the remaining hits')
    check(bytes(first.rendered) <= 8 * 1024 + 512, `page must stay near the 8 KiB rendered budget, got ${first.value.items?.length} hits / ${bytes(first.rendered)}B`)
    const seen = new Set()
    for (const it of first.value.items) seen.add(`${it.file}:${it.line}`)
    let cursor = first.value.nextCursor
    let pages = 1
    while (cursor && pages < 20) {
      const next = await callTool(st, OLD.grep, { pattern: 'PAGE_TOKEN', path: root, limit: 30, cursor }, exec)
      check(!next.value.error, `page ${pages + 1} error: ${next.value.error}`)
      for (const it of next.value.items) {
        const key = `${it.file}:${it.line}`
        check(!seen.has(key), `cursor pagination must never repeat a hit: ${key}`)
        seen.add(key)
      }
      cursor = next.value.nextCursor
      pages++
    }
    check(seen.size === 150, `paging collects every hit exactly once: ${seen.size}/150 across ${pages} pages`)
    st.detail.pages = pages
    st.detail.hits = seen.size
    st.detail.page1Bytes = bytes(first.rendered)
  },
  async (st, client) => {
    const hotLines = Array.from({ length: 150 }, (_, i) => `const page_token_${i % 10} = 'PAGE_TOKEN_${i}';`)
    const root = makeWorkspace('19-pages-ng', { 'hot.ts': hotLines.join('\n') + '\n' })
    const first = await callNew(client, 'search', { what: 'content', pattern: 'PAGE_TOKEN', root, limit: 30 })
    check((first.value?.items?.length ?? 0) === 30, `page respects limit 30, got ${first.value?.items?.length}`)
    check(!!first.value?.nextCursor, 'cursor offered')
    check(bytes(first.rendered ?? '') <= 32 * 1024 + 512, `32 KiB page budget, got ${bytes(first.rendered)}B`)
    const seen = new Set(first.value.items.map((i) => `${i.path}:${i.line}`))
    let cursor = first.value.nextCursor
    let pages = 1
    while (cursor && pages < 20) {
      const next = await callNew(client, 'search', { what: 'content', pattern: 'PAGE_TOKEN', root, limit: 30, cursor })
      for (const it of next.value?.items ?? []) {
        const key = `${it.path}:${it.line}`
        check(!seen.has(key), `no repeat across pages: ${key}`)
        seen.add(key)
      }
      cursor = next.value?.nextCursor
      pages++
    }
    check(seen.size === 150, `all hits paged exactly once: ${seen.size}/150 in ${pages} pages`)
    st.detail.pages = pages
    st.detail.hits = seen.size
  })

// --- 20. prompt surface -----------------------------------------------------------------------------------
scenario('20', 'prompt 面（常驻 schema + 引导，o200k）',
  async (st) => {
    const { promptSurface } = await import(pathToFileURL(path.join(MOTHER, 'scripts', 'prompt-surface.mjs')).href)
    const surf = await promptSurface({ config: { surface: 'full' } })
    // metrics: { native: { bytes, cl100k_base, o200k_base }, ptcTypescript, ptcPython, guidance }
    const m = {
      native: surf.metrics.native.o200k_base,
      ptcTypescript: surf.metrics.ptcTypescript.o200k_base,
      ptcPython: surf.metrics.ptcPython.o200k_base,
      guidance: surf.metrics.guidance.o200k_base,
    }
    const resident = m.native + m.guidance
    check(surf.schemas.length === 11, `full surface registers 11 tools, got ${surf.schemas.length}`)
    check(resident > 0, 'resident prompt measured')
    st.detail.schemas = surf.schemas.length
    st.detail.nativeTokens = m.native
    st.detail.ptcTsTokens = m.ptcTypescript
    st.detail.ptcPyTokens = m.ptcPython
    st.detail.guidanceTokens = m.guidance
    st.detail.residentTokens = resident
    st.detail.residentBytes = surf.metrics.native.bytes + surf.metrics.guidance.bytes
    st.tokens = resident
    st.renderedBytes = st.detail.residentBytes
    st.detail.metrics = m
  },
  async (st) => {
    const dynamic = await ngPromptSurface(true)
    const initial = dynamic.initial
    check(initial.schemas.some(schema => schema.name === 'forge_discover'), 'discovery stub is resident')
    check(!initial.schemas.some(schema => schema.name === 'forge_file'), 'file operations are deferred initially')
    const loaded = await dynamic.discover()
    check(loaded.tools.includes('forge_file') && loaded.tools.includes('forge_history'), 'requested packs load on the next step')
    const after = dynamic.measureLoaded()
    const legacy = await ngPromptSurface(false)
    st.detail = {
      initial: { schemas: initial.schemas.length, ...initial.metrics, tokens: initial.metrics.nativeTokens + initial.metrics.guidanceTokens },
      loaded: { schemas: after.schemas.length, ...after.metrics, tokens: after.metrics.nativeTokens + after.metrics.guidanceTokens },
      legacyStatic: { schemas: legacy.initial.schemas.length, ...legacy.initial.metrics,
        tokens: legacy.initial.metrics.nativeTokens + legacy.initial.metrics.guidanceTokens },
    }
    st.tokens = st.detail.initial.tokens
    st.renderedBytes = initial.metrics.nativeBytes + initial.metrics.guidanceBytes
    await dynamic.dispose()
    await legacy.dispose()
  })
/** New-side prompt face, with the real forge_discover tool controlling conditional schemas. */
async function ngPromptSurface(dynamic) {
  const { promptSdk } = await import(pathToFileURL(path.join(MOTHER, 'scripts', 'prompt-surface.mjs')).href)
  const { apply } = await ngSrc('index')
  const definitions = new Map()
  const agentDefinitions = new Map()
  const sections = []
  const agent = { id: `ng-compare-prompt-${crypto.randomUUID()}`, session: { header: { id: `ng-compare-prompt-${crypto.randomUUID()}`, cwd: NG_ROOT } },
    ctx: { get: name => name === 'tools' ? scoped : undefined } }
  const scoped = {
    register(definition) { agentDefinitions.set(definition.name, definition); return () => { agentDefinitions.delete(definition.name) } },
    restrict() { return () => {} },
  }
  const visibleFor = scope => scope === agent ? new Map([...definitions, ...agentDefinitions]) : new Map(definitions)
  const tools = {
    register(definition) { definitions.set(definition.name, definition); return () => { definitions.delete(definition.name) } },
    restrict() { return () => {} },
    ...(dynamic ? {
      visible: visibleFor,
      names: scope => ({ restrictable: new Set(definitions.keys()),
        known: new Set([...definitions.keys(), ...(scope === agent ? agentDefinitions.keys() : [])]) }),
    } : {}),
  }
  const host = {
    config: {}, tools, commands: { register: () => () => {} },
    systemPrompt: { section: section => { sections.push(section); return () => {} } },
    get: () => undefined, on: () => () => {}, logger: { warn: () => {} },
  }
  const disposers = []
  for await (const dispose of apply(host)) if (typeof dispose === 'function') disposers.push(dispose)
  const sdk = await promptSdk()
  const guidance = sections.map(section => section.text).filter(Boolean).join('\n\n')
  const measure = schemas => {
    const native = JSON.stringify(schemas.map(definition => sdk.project(definition)))
    return {
      schemas: schemas.map(definition => ({ name: definition.name })),
      metrics: { nativeTokens: tokens(native), nativeBytes: bytes(native), guidanceTokens: tokens(guidance), guidanceBytes: bytes(guidance) },
    }
  }
  const admitted = () => [...visibleFor(agent).values()]
  return {
    initial: measure(admitted()),
    async discover() {
      const tool = definitions.get('forge_discover')
      return tool?.execute({ packs: ['documents', 'symbol_edit', 'file_ops', 'governance'] }, {
        name: 'forge_discover', agent, cwd: NG_ROOT, signal: AbortSignal.timeout(60_000), token: Symbol('prompt-discovery'),
      })
    },
    measureLoaded: () => measure(admitted()),
    async dispose() { for (const dispose of disposers.reverse()) await dispose() },
  }
}

/** One measured new-side protocol call. */
async function callNew(client, method, params) {
  const response = await client.call(method, params)
  if (response && typeof response === 'object' && response.error !== undefined && response.rendered === undefined) {
    // protocol-level error object
    return { value: { error: response.error }, rendered: '', raw: response }
  }
  const rendered = typeof response?.rendered === 'string' ? response.rendered : JSON.stringify(response?.value ?? response ?? {})
  return { value: response?.value ?? response, rendered, raw: response }
}

// ---------------------------------------------------------------------------
// runner
// ---------------------------------------------------------------------------
async function runSide(side, client) {
  const results = []
  for (const sc of activeScenarios) {
    const state = newState()
    const started = Date.now()
    try {
      if (side === 'new' && !RUN.exePresent && sc.id !== '20') {
        // Scenario 20 reads the src-ng tool definitions — it needs no binary.
        state.skipped = true
        state.detail = { reason: `sidecar binary not found: ${RUN.exe ?? EXE_DEFAULT} (Rust deliverable pending)` }
      } else if (side === 'old') {
        await sc.runOld(state, client)
        state.pass = true
      } else {
        if (client) client.metrics = { calls: 0, bytes: 0, tokens: 0 }
        await sc.runNew(state, client)
        if (sc.id !== '20') {
          state.calls = client.metrics.calls
          state.renderedBytes = client.metrics.bytes
          state.tokens = client.metrics.tokens
        }
        state.pass = true
      }
    } catch (error) {
      state.pass = false
      state.error = String(error?.message ?? error).slice(0, 500)
      if (!(error instanceof Check)) state.error = `INTERNAL ${error?.stack?.split('\n').slice(0, 3).join(' | ') ?? state.error}`
    }
    state.durationMs = Date.now() - started
    results.push(state)
    const tag = state.skipped ? 'SKIP' : state.pass ? 'pass' : 'FAIL'
    console.log(`  [${side}] ${sc.id} ${sc.name}: ${tag}${state.error ? ` — ${state.error.slice(0, 160)}` : ''} (calls=${state.calls}, ${state.renderedBytes}B, ${state.tokens}tok, ${state.durationMs}ms)`)
  }
  return results
}

// ---------------------------------------------------------------------------
// report
// ---------------------------------------------------------------------------
const SCENARIO_LABELS = {
  '01': 'fuzzy 名称命中/弱命中标注', '02': 'path glob 含排除', '03': 'content fuzzy/plain/regex/multi',
  '04': '输出四态', '05': '空页缺席诊断', '06': 'overlay 新鲜度', '07': '单文件读整读/续读',
  '08': '符号读', '09': '批读', '10': '单文件 5 处编辑', '11': '多文件编辑', '12': '漂移重锚',
  '13': '歧义票据', '14': 'CAS 拒绝', '15': '语法错误拒绝', '16': 'history 查询',
  '17': 'rollback dryRun+执行', '18': 'trace dependencies', '19': '页幅/cursor 翻页边界', '20': 'prompt 面',
}

function delta(oldR, newR) {
  if (newR?.skipped) return { status: 'skipped' }
  return {
    tokens: newR.tokens - oldR.tokens,
    renderedBytes: newR.renderedBytes - oldR.renderedBytes,
    calls: newR.calls - oldR.calls,
    passChange: `${oldR.pass ? 'pass' : 'fail'}→${newR.pass ? 'pass' : 'fail'}`,
  }
}

function writeReports(oldResults, newResults, totalMs) {
  const rows = activeScenarios.map((sc, i) => ({ sc, old: oldResults[i], new: newResults[i] }))
  const json = {
    meta: {
      ...RUN,
      finishedAt: new Date().toISOString(),
      totalDurationMs: totalMs,
      tokenMeter: 'js-tiktoken o200k_base (offline text counts, not provider usage)',
      measurementScope: 'engine-only: direct old tool render vs new sidecar rendered; excludes host SDK normalization, model turns, and caching',
      callUnit: 'tool/protocol invocations, not model turns',
      durationScope: 'one scenario sample including assertions and tokenization; not a latency benchmark',
      promptScope: 'scenario 20 measures initial Forge discovery schema, after pack discovery, and legacy static fallback through the offline SDK projector',
      oldSide: `mother repo ${MOTHER} (lib/ + src transform-types for ff_read/ff_glob)`,
      newSide: RUN.exePresent ? `forge-core sidecar ${RUN.exe} (protocol v2)` : `skipped: ${EXE_DEFAULT} not built`,
      corpus: `${NG_ROOT} (${countCorpus()} files) + temp copies for write scenarios`,
    },
    scenarios: rows.map(({ sc, old, new: n }) => ({
      id: sc.id,
      scenario: sc.name,
      old: { ...old },
      new: n.skipped ? { skipped: true, detail: n.detail } : { ...n },
      delta: delta(old, n),
    })),
  }
  const outDir = OUT_DIR
  fs.mkdirSync(outDir, { recursive: true })
  fs.writeFileSync(path.join(outDir, 'ng-compare-report.json'), JSON.stringify(json, null, 2))

  const md = []
  md.push('# ng-compare — 旧 forge vs forge-core 能力对比')
  md.push('')
  md.push(`- 运行时间：${RUN.startedAt}（耗时见 JSON）`)
  md.push(`- 语料：ng worktree 自身（${countCorpus()} 文件，只读场景）+ 系统临时目录副本（写场景，已清理）`)
  md.push(`- 旧侧：${MOTHER} lib/（ff_read/ff_glob 走 src transform-types）`)
  md.push(`- 新侧：${RUN.exePresent ? `${RUN.exe}（协议 v2 直连）` : `**skipped** — ${EXE_DEFAULT} 未构建，等 Rust 交付后联调`}`)
  md.push('- 运行场景是 engine-only：旧工具直接 render 对比新 sidecar rendered，未经过真实宿主 SDK 归一化；不代表线上收益。')
  md.push('- token 计量：js-tiktoken o200k_base 离线分词，非供应商 usage；字节为 rendered UTF-8，场景 20 为输入 schema + guidance。')
  md.push('- calls 是工具/协议调用次数，不是模型生成轮次；耗时仅单次场景样本，包含断言与分词，不是延迟基准。')
  md.push('')
  md.push('## 场景矩阵')
  md.push('')
  md.push('| # | 场景 | 旧 pass | 旧 calls | 旧 B | 旧 tok | 新 pass | 新 calls | 新 B | 新 tok | Δtok |')
  md.push('|---|---|---|---|---|---|---|---|---|---|---|')
  for (const { sc, old, new: n } of rows) {
    const newPass = n.skipped ? 'skip' : n.pass ? 'pass' : 'FAIL'
    const dtok = n.skipped ? '—' : String(n.tokens - old.tokens)
    md.push(`| ${sc.id} | ${sc.name} | ${old.pass ? 'pass' : `FAIL${old.error ? '†' : ''}`} | ${old.calls} | ${old.renderedBytes} | ${old.tokens} | ${newPass} | ${n.skipped ? '—' : n.calls} | ${n.skipped ? '—' : n.renderedBytes} | ${n.skipped ? '—' : n.tokens} | ${dtok} |`)
  }
  md.push('')
  const failedOld = rows.filter((r) => !r.old.pass)
  const failedNew = rows.filter((r) => !r.new.skipped && !r.new.pass)
  md.push('## 结论')
  md.push('')
  md.push(`- 旧侧 ${rows.length - failedOld.length}/${rows.length} 场景通过${failedOld.length ? `；失败：${failedOld.map((r) => r.sc.id).join(', ')}` : ''}。`)
  const skippedNew = rows.filter((r) => r.new.skipped).length
  md.push(`- 新侧 ${rows.length - skippedNew - failedNew.length}/${rows.length - skippedNew} 已运行场景通过，${skippedNew} 项跳过${failedNew.length ? `；失败：${failedNew.map((r) => r.sc.id).join(', ')}` : ''}。`)
  const promptOld = rows.find((r) => r.sc.id === '20')?.old
  const promptNew = rows.find((r) => r.sc.id === '20')?.new
  if (promptOld?.detail?.residentTokens) {
    md.push(`- 离线 prompt（SDK 输入 schema + 引导，o200k）：旧 full ${promptOld.detail.schemas} 工具 ${promptOld.detail.residentTokens} tok${promptNew?.detail?.initial?.tokens ? `；新初始 ${promptNew.detail.initial.schemas} 工具 ${promptNew.detail.initial.tokens} tok` : '；新侧待测'}。`)
    if (promptNew?.detail?.loaded) md.push(`- 新侧按需加载后：${promptNew.detail.loaded.schemas} 工具 ${promptNew.detail.loaded.tokens} tok；旧 SDK 静态回退 ${promptNew.detail.legacyStatic.schemas} 工具 ${promptNew.detail.legacyStatic.tokens} tok。`)
  }
  for (const { sc, old, new: n } of rows) {
    if (!old.pass && old.error) md.push(`- † ${sc.id} ${sc.name}: ${old.error}`)
    if (!n.skipped && !n.pass && n.error) md.push(`- 新侧 ${sc.id} ${sc.name}: ${n.error}`)
  }
  md.push('')
  md.push('## 场景明细')
  md.push('')
  for (const { sc, old, new: n } of rows) {
    md.push(`### ${sc.id} ${sc.name}`)
    md.push(`- 旧: pass=${old.pass} calls=${old.calls} ${old.renderedBytes}B ${old.tokens}tok ${old.durationMs}ms`)
    if (old.detail && Object.keys(old.detail).length) md.push(`  - detail: \`${JSON.stringify(old.detail)}\``)
    if (old.error) md.push(`  - error: ${old.error}`)
    md.push(`- 新: ${n.skipped ? 'skipped' : `pass=${n.pass} calls=${n.calls} ${n.renderedBytes}B ${n.tokens}tok ${n.durationMs}ms`}`)
    if (!n.skipped && n.detail && Object.keys(n.detail).length) md.push(`  - detail: \`${JSON.stringify(n.detail)}\``)
    if (!n.skipped && n.error) md.push(`  - error: ${n.error}`)
    md.push('')
  }
  fs.writeFileSync(path.join(outDir, 'ng-compare-report.md'), md.join('\n'))
  console.log(`\nreports: ${path.join(outDir, 'ng-compare-report.md')} + .json`)
}

function countCorpus() {
  let n = 0
  const walk = (dir) => {
    for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
      if (e.name === '.git' || e.name === 'node_modules') continue
      if (e.isDirectory()) walk(path.join(dir, e.name))
      else n++
    }
  }
  try { walk(NG_ROOT) } catch { /* */ }
  return n
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------
const activeScenarios = scenarios.filter(sc => !SCENARIO_FILTER || SCENARIO_FILTER.has(sc.id))

async function main() {
  if (SCENARIO_FILTER) {
    const unknown = [...SCENARIO_FILTER].filter(id => !scenarios.some(sc => sc.id === id))
    if (unknown.length) throw new Error(`unknown scenario id(s): ${unknown.join(', ')}`)
  }
  const runStart = Date.now()
  console.log('ng-compare: loading old side from mother lib/...')
  await loadOldSide()
  console.log(`corpus: ${NG_ROOT} (${countCorpus()} files); data dir: ${DATA_DIR}`)

  const client = new SidecarClient(EXE_OVERRIDE ?? EXE_DEFAULT)
  RUN.exe = client.exePath
  if (!SKIP_NEW) RUN.exePresent = client.start()
  if (RUN.exePresent) console.log(`new side: ${RUN.exe} spawned (protocol v2)`)
  else console.log(`new side: skipped (${SKIP_NEW ? '--skip-new' : `binary missing: ${client.exePath}`})`)

  console.log('\n=== old side ===')
  const oldResults = await runSide('old', null)
  let newResults = []
  if (RUN.exePresent) {
    console.log('\n=== new side ===')
    newResults = await runSide('new', client)
  } else {
    console.log('\n=== new side (skipped) ===')
    newResults = await runSide('new', null)
  }

  writeReports(oldResults, newResults, Date.now() - runStart)

  client.dispose()
  await disposeOldSide()
  for (const dir of [TMP_BASE, DATA_DIR]) {
    try { fs.rmSync(dir, { recursive: true, force: true }) } catch { /* Windows file locks settle late; best effort */ }
  }
  const oldPass = oldResults.filter((r) => r.pass).length
  const newPass = newResults.filter((r) => r.pass).length
  const newSkipped = newResults.filter((r) => r.skipped).length
  const newActive = newResults.length - newSkipped
  console.log(`\nold side: ${oldPass}/${oldResults.length} pass; new side: ${newSkipped ? `${newSkipped} skipped, ` : ''}${newPass}/${newActive || newResults.length} pass`)
  // Skipped scenarios (no sidecar binary) don't count against the verdict;
  // everything that actually ran must pass.
  process.exitCode = oldPass === oldResults.length && newPass === newActive ? 0 : 1
}

main().catch((error) => {
  console.error('FATAL', error)
  process.exitCode = 1
})

/** Evidence-ranked reference candidates. No workspace code or language server is executed. */
import path from 'node:path'
import { existsSync, readdirSync } from 'node:fs'
import { randomBytes } from 'node:crypto'
import type { Node } from 'web-tree-sitter'
import ignore from 'ignore'
import { inspectSyntax } from './ast.ts'
import { canonicalTarget, canonicalWorkspace, within } from './fs-paths.ts'
import { globToRegExp, workdirOf, type ForgeExec } from './core.ts'
import { sourceRead, sourceSymbol, sha256 } from './source-read.ts'
import { jsFile } from './js-resolution.ts'
import { jsonBytes, outputPreview, outputRows, OUTPUT_PAGE_BYTES } from './output-budget.ts'

type Evidence = 'import-binding' | 'code-lexical' | 'dispatch-key' | 'non-code'
export interface Reference {
  file: string; qualifiedName: string; kind: string; startLine: number; endLine: number; column: number
  evidence: Evidence; preview: string; previewTruncated?: boolean
}
interface Cursor { query: string; snapshot: string; offset: number; limit: number; expires: number }
const SKIP = new Set(['.git', 'node_modules', 'target', 'dist', 'build', '.venv', '__pycache__'])
const EXT = /\.(?:[cm]?[jt]sx?|pyi?|rs|go|[ch]|cpp|hpp|java|cs|lua|json|md|ya?ml|html|vue|svelte)$/i
const FUNCTIONS = /^(?:function_declaration|function_expression|arrow_function|method_definition|function_definition|function_item|method_declaration)$/
const children = (node: Node) => node.namedChildren.filter((n): n is Node => n !== null)
function nodes(root: Node): Node[] {
  const result: Node[] = [], stack = [root]
  while (stack.length) { const node = stack.pop()!; result.push(node); stack.push(...children(node).reverse()) }
  return result
}
function ancestor(node: Node, test: (node: Node) => boolean): Node | undefined {
  for (let current = node.parent; current; current = current.parent) if (test(current)) return current
}
function quoted(node: Node | null): string | undefined {
  const text = node?.text
  return text && /^(['"])[^\\\n]*\1$/.test(text) ? text.slice(1, -1) : undefined
}
function exported(root: Node, name: string): boolean {
  return children(root).some(node => {
    if (node.type !== 'export_statement') return false
    const declaration = node.childForFieldName('declaration')
    if (!declaration) return false
    if (declaration.childForFieldName('name')?.text === name) return true
    return ['lexical_declaration', 'variable_declaration'].includes(declaration.type)
      && children(declaration).some(n => n.type === 'variable_declarator' && n.childForFieldName('name')?.text === name)
  })
}
function collect(root: Node, text: string, file: string, name: string, definition: string, definitionLine: number, canBind: boolean, available: Set<string>): Reference[] {
  const all = nodes(root), aliases = new Map<string, Node>()
  if (canBind && !root.hasError) for (const declaration of children(root).filter(n => n.type === 'import_statement')) {
    const spec = quoted(declaration.childForFieldName('source'))
    if (!spec?.startsWith('.')) continue
    const resolved = jsFile(path.posix.join(path.posix.dirname(file), spec), f => available.has(f), true)
    if (resolved !== definition) continue
    for (const item of nodes(declaration).filter(n => n.type === 'import_specifier')) {
      if (item.childForFieldName('name')?.text === name) aliases.set((item.childForFieldName('alias') ?? item.childForFieldName('name'))!.text, declaration)
    }
  }
  const shadows = new Map<string, Node[]>()
  for (const node of all) {
    let binding: Node | null = null
    if (['variable_declarator', 'function_declaration', 'class_declaration'].includes(node.type)) binding = node.childForFieldName('name')
    if (['formal_parameters', 'parameters', 'required_parameter', 'optional_parameter', 'catch_clause'].includes(node.type)) binding = node.type === 'catch_clause' ? node.childForFieldName('parameter') : node
    // Single-argument arrow functions have no formal_parameters wrapper.
    if (node.type === 'arrow_function') binding = node.childForFieldName('parameter')
    if (!binding) continue
    for (const part of nodes(binding)) if (aliases.has(part.text) && /identifier$/.test(part.type)) {
      const scope = ancestor(node, n => FUNCTIONS.test(n.type)) ?? (FUNCTIONS.test(node.type) ? node : root)
      const list = shadows.get(part.text) ?? []; list.push(scope); shadows.set(part.text, list)
    }
  }
  const rows: Reference[] = [], lines = text.split('\n')
  const add = (node: Node, evidence: Evidence, offset = 0) => {
    const prefix = node.text.slice(0, offset).split('\n'), line = node.startPosition.row + prefix.length
    const column = (prefix.length === 1 ? node.startPosition.column : 0) + prefix.at(-1)!.length + 1
    const raw = lines[line - 1] ?? '', preview = outputPreview(raw, 180, 900)
    rows.push({ file, qualifiedName: name, kind: ancestor(node, n => n.type === 'import_statement') ? 'import' : 'reference', startLine: line, endLine: line, column, evidence, preview, ...(preview !== raw ? { previewTruncated: true } : {}) })
  }
  const word = new RegExp(`\\b${name.replace(/[.*+?^$()|[\]\\]/g, '\\$&')}\\b`, 'g')
  for (const node of all) {
    if (rows.length >= 5000) throw new Error('reference candidates exceed 5000 in one file; narrow the source')
    if (node.type.includes('comment') || ['string', 'string_literal', 'interpreted_string_literal', 'raw_string_literal'].includes(node.type) || node.type === 'string_fragment' && node.parent?.type === 'template_string') {
      if (ancestor(node, n => n.type.includes('comment') || ['string', 'string_literal'].includes(n.type))) continue
      const call = ancestor(node, n => n.type === 'call_expression')
      const fn = call?.childForFieldName('function')?.text ?? ''
      const evidence = !node.type.includes('comment') && /(?:^|\.)(?:on|once|emit|handle|invoke|send|addEventListener)$/.test(fn) ? 'dispatch-key' : 'non-code'
      for (const match of node.text.matchAll(word)) add(node, evidence, match.index)
    } else if (/^(?:identifier|property_identifier|field_identifier|type_identifier|shorthand_property_identifier)$/.test(node.type)) {
      if (node.text !== name && !aliases.has(node.text)) continue
      if (file === definition && node.startPosition.row + 1 === definitionLine && node.parent?.childForFieldName('name')?.id === node.id) continue
      const imported = aliases.get(node.text)
      const isProperty = node.type === 'property_identifier' || node.type === 'field_identifier'
      const shadowed = shadows.get(node.text)?.some(scope => node.startIndex >= scope.startIndex && node.endIndex <= scope.endIndex)
      add(node, imported && !isProperty && !shadowed && !ancestor(node, n => n.type === 'export_statement') ? 'import-binding' : 'code-lexical')
    }
  }
  return rows
}
async function inventory(root: string, glob: unknown, exec?: ForgeExec) {
  if (glob !== undefined && (typeof glob !== 'string' || !glob || glob.length > 1000)) throw new Error('glob must be a nonempty file filter')
  const filter = typeof glob === 'string' ? globToRegExp(glob) : undefined
  const ignores = ignore(), ignoreFile = path.join(root, '.gitignore')
  const ignored = existsSync(ignoreFile) ? await sourceRead(ignoreFile, exec) : undefined
  if (ignored) ignores.add(ignored.text)
  const files: string[] = [], allFiles: string[] = [], stack = ['']; let visited = 0, complete = true
  while (stack.length) {
    exec?.signal?.throwIfAborted()
    const relative = stack.pop()!, directory = path.join(root, relative)
    await exec?.authorizeNativePaths?.([directory])
    for (const entry of readdirSync(directory, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
      if (++visited > 10000) { complete = false; break }
      if (entry.isSymbolicLink() || SKIP.has(entry.name)) continue
      const file = path.posix.join(relative, entry.name)
      if (ignores.ignores(file + (entry.isDirectory() ? '/' : ''))) continue
      if (entry.isDirectory()) stack.push(file)
      else if (entry.isFile() && EXT.test(entry.name)) {
        allFiles.push(file)
        if (!filter || filter.test(file)) files.push(file)
        if (files.length >= 512) { complete = false; break }
      }
    }
    if (!complete) break
  }
  return { files: files.sort(), allFiles: allFiles.sort(), complete, ignoreHash: ignored?.snapshot ?? null }
}
export function createReferenceReader() {
  const cursors = new Map<string, Cursor>()
  return async (args: Record<string, unknown>, exec?: ForgeExec) => {
    const root = canonicalWorkspace(workdirOf(exec))
    if (typeof args.path !== 'string' || !args.path.trim() || typeof args.symbol !== 'string' || !args.symbol.trim()) throw new Error('references requires definition path and exact symbol')
    const target = canonicalTarget(path.resolve(root, args.path))
    if (!within(root, target)) throw new Error('reference definition must be inside the workspace')
    await exec?.authorizeNativePaths?.([target])
    const source = await sourceRead(target, exec), selected = await sourceSymbol(source, args.symbol)
    const name = selected.symbol.name, definition = path.relative(root, target).split(path.sep).join('/')
    if (!/^[A-Za-z_$][\w$]*$/.test(name)) throw new Error('references currently requires a simple identifier declaration')
    const canBind = selected.symbol.qualifiedName === name && !!(await inspectSyntax(target, source.text, n => exported(n, name)))?.value
    const query = JSON.stringify([root, definition, args.symbol, args.glob ?? null])
    const scan = await inventory(root, args.glob, exec), available = new Set([...scan.allFiles, definition])
    const items: Reference[] = [], sources: Record<string, string> = { [definition]: source.snapshot }
    let bytes = 0, scanned = 0, scanComplete = scan.complete
    const problems: string[] = []
    for (const file of scan.files) {
      exec?.signal?.throwIfAborted()
      try {
        const absolute = path.join(root, file)
        await exec?.authorizeNativePaths?.([absolute])
        const input = await sourceRead(absolute, exec)
        bytes += input.bytes
        if (bytes > 8 * 1024 * 1024 || items.length >= 5000) { scanComplete = false; break }
        sources[file] = input.snapshot; scanned++
        const result = await inspectSyntax(absolute, input.text, tree => collect(tree, input.text, file, name, definition, selected.symbol.startLine, canBind && scan.complete, available))
        if (result?.partial) { scanComplete = false; if (problems.length < 5) problems.push(`${file}: partial syntax parse`) }
        if (result) { const remaining = 5000 - items.length; items.push(...result.value.slice(0, remaining)); if (result.value.length > remaining) scanComplete = false }
        else for (const [index, line] of input.text.split('\n').entries()) {
          if (items.length >= 5000) { scanComplete = false; break }
          const column = line.indexOf(name)
          if (column >= 0) items.push({ file, qualifiedName: name, kind: 'reference', startLine: index + 1, endLine: index + 1, column: column + 1, evidence: 'non-code', preview: outputPreview(line, 180, 900), previewTruncated: line.length > 180 })
        }
      } catch (error) {
        exec?.signal?.throwIfAborted(); scanComplete = false
        if (problems.length < 5) problems.push(outputPreview(`${file}: ${error instanceof Error ? error.message : error}`, 200))
      }
    }
    // Revalidate bytes before publishing a coherent scan; no mixed snapshots silently pass.
    for (const [file, snapshot] of Object.entries(sources)) if ((await sourceRead(path.join(root, file), exec)).snapshot !== snapshot) throw new Error('reference source changed during scan; retry')
    items.sort((a, b) => a.file.localeCompare(b.file) || a.startLine - b.startLine || a.column - b.column)
    const snapshot = sha256(JSON.stringify([sources, scan.allFiles, scan.ignoreHash, scanComplete]))
    const now = Date.now(); for (const [key, value] of cursors) if (value.expires < now) cursors.delete(key)
    const saved = args.cursor === undefined ? undefined : cursors.get(String(args.cursor))
    if (args.cursor !== undefined && (!saved || saved.query !== query || saved.snapshot !== snapshot || args.limit !== undefined && args.limit !== saved.limit)) throw new Error('reference cursor expired or snapshot/query changed; restart without cursor')
    const limit = args.limit ?? saved?.limit ?? 50
    if (typeof limit !== 'number' || !Number.isSafeInteger(limit) || limit < 1 || limit > 200) throw new Error('reference limit must be 1–200')
    const offset = saved?.offset ?? 0
    const rows = outputRows(items, offset, limit, () => 'reference row exceeds budget; narrow glob')
    const page = () => ({ items: rows, references: { definition, symbol: args.symbol, snapshot, scanned, scanComplete, total: items.length, offset, returned: rows.length,
      complete: scanComplete && offset + rows.length === items.length,
      sources: Object.fromEntries([...new Set([definition, ...rows.map(r => r.file)])].map(file => [file, sources[file]])),
      ...(problems.length ? { problems } : {}),
      coverage: 'Name candidates plus direct relative named JS/TS imports; excludes ignored/generated directories. No type inference or transitive re-export proof.',
      ...(!scanComplete ? { continuation: 'Scan incomplete; narrow glob to cover omitted files.' } : {}),
    } })
    while (rows.length && jsonBytes(page()) > OUTPUT_PAGE_BYTES - 256) rows.pop()
    if (!rows.length && offset < items.length) throw new Error('reference metadata exceeds budget; narrow glob')
    if (offset + rows.length < items.length) {
      while (cursors.size >= 128) cursors.delete(cursors.keys().next().value!)
      const nextCursor = randomBytes(18).toString('base64url')
      cursors.set(nextCursor, { query, snapshot, offset: offset + rows.length, limit, expires: now + 30 * 60000 })
      return { ...page(), references: { ...page().references, nextCursor } }
    }
    return page()
  }
}

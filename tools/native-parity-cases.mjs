/** Shared frozen workflows for standalone and mounted parity measurements. */
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
import path from 'node:path'
const digest = bytes => createHash('sha256').update(bytes).digest('hex')

export const fixture = Object.freeze({
  'src/a.ts': 'export const start = true;\n// before alpha\nexport const theme = "alpha";\n// after alpha\nexport const level = 1;\n',
  'src/b.ts': 'export const startB = true;\n// before beta\nexport const theme = "beta";\n// after beta\nexport const levelB = 2;\n',
  'src/c.ts': 'export function shape() {\n  return "circle";\n}\n',
  'config/a.txt': 'theme=old\nfeature=1\ntheme=old\n',
  'config/b.txt': 'theme=old\nfeature=2\n',
  'config/unrelated.md': 'theme=old\n',
})
const probe = (name, args) => ({ name, args })
const query = query => probe('forge_query', { query })
const batchRead = files => query(`read(${JSON.stringify(files)})`)
const read = (arm, file, offset, limit) => arm === 'forge'
  ? query(`read(${JSON.stringify(offset === undefined ? file : `${file}:${offset}-${offset + limit - 1}`)})`)
  : probe('read', { file_path: file, ...(offset === undefined ? {} : { offset, limit }) })
const rel = (root, file) => (path.isAbsolute(file) ? path.relative(root, file) : file).replaceAll('\\', '/')
const sorted = entries => [...entries].sort((a, b) => String(a).localeCompare(String(b), 'en'))
const literal = pattern => pattern.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')

const batchFiles = ['src/a.ts', 'src/b.ts', 'src/c.ts']
const configFiles = ['config/a.txt', 'config/b.txt']
function readRefs(observation) {
  const refs = [...observation.text.matchAll(/revision=(r[\w-]+\.\w+)/g)].map(m => m[1])
  assert.equal(refs.length, observation.value.items.length)
  return refs
}
const readWindow = value => value.lines.map(line => line.text).join('\n')
const printedLines = text => text.split('\n').filter(line => /^\d+: /.test(line)).map(line => line.replace(/^\d+: /, '')).join('\n')
function matches(arm, root, value) {
  return (arm === 'forge' ? value.items : value.matches).map(item => ({
    path: rel(root, item.path), line: item.lineNumber ?? item.line,
  }))
}

// Same end state is not the same guarantee. Multi-edit and replace remain a separate cohort.
export const cases = [
  {
    id: 'read-range', cohort: 'same-evidence',
    async run(arm, turn) {
      const [call] = await turn(read(arm, 'src/a.ts', 2, 3))
      const text = arm === 'forge' ? printedLines(call.text) : readWindow(call.value)
      assert.equal(text, fixture['src/a.ts'].split('\n').slice(1, 4).join('\n'))
      return text
    },
  },
  {
    id: 'read-batch', cohort: 'same-evidence',
    async run(arm, turn) {
      const results = arm === 'forge'
        ? await turn(batchRead(batchFiles.map(file => file + ':2-4')))
        : await turn(...batchFiles.map(file => read(arm, file, 2, 3)))
      const bodies = arm === 'forge' ? results[0].value.items.map(item => item.text.replace(/\n$/, '')) : results.map(call => readWindow(call.value))
      assert.deepEqual(bodies, batchFiles.map(file => fixture[file].trimEnd().split('\n').slice(1, 4).join('\n')))
      return bodies
    },
  },
  {
    id: 'path-glob', cohort: 'same-evidence',
    async run(arm, turn, root) {
      const [call] = await turn(arm === 'forge'
        ? query('files("src/**/*.ts")')
        : probe('glob', { pattern: '**/*.ts', path: 'src' }))
      const paths = sorted((arm === 'forge' ? call.value.items.map(item => item.path) : call.value.paths)
        .map(file => rel(root, file)))
      assert.deepEqual(paths, batchFiles)
      return paths
    },
  },
  {
    id: 'literal-or', cohort: 'same-evidence',
    async run(arm, turn, root) {
      const queries = ['theme = "alpha"', 'theme = "beta"']
      const [call] = await turn(arm === 'forge'
        ? query(`search(${JSON.stringify(queries)},path="src",glob="*.ts")`)
        : probe('grep', { pattern: queries.map(literal).join('|'), path: 'src', include: '*.ts' }))
      const rows = sorted(matches(arm, root, call.value).map(hit => `${hit.path}:${hit.line}`))
      assert.deepEqual(rows, ['src/a.ts:3', 'src/b.ts:3'])
      return rows
    },
  },
  {
    id: 'search-context', cohort: 'same-evidence',
    async run(arm, turn, root) {
      const pattern = 'export const theme'
      const [call] = await turn(arm === 'forge'
        ? query(`search(${JSON.stringify(pattern)},path="src",before=1,after=1)`)
        : probe('grep', { pattern: literal(pattern), path: 'src' }))
      const hits = matches(arm, root, call.value)
      assert.deepEqual(sorted(hits.map(hit => `${hit.path}:${hit.line}`)), ['src/a.ts:3', 'src/b.ts:3'])
      const bodies = arm === 'forge'
        ? call.value.items.map(item => [...item.context, { line: item.line, text: item.text }]
          .toSorted((a, b) => a.line - b.line).map(line => line.text).join('\n'))
        : (await turn(...hits.map(hit => read(arm, hit.path, hit.line - 1, 3)))).map(result => readWindow(result.value))
      const evidence = hits.map((hit, index) => [hit.path, bodies[index]]).toSorted((a, b) => a[0].localeCompare(b[0]))
      assert.deepEqual(evidence, batchFiles.slice(0, 2).map(file => [file, fixture[file].split('\n').slice(1, 4).join('\n')]))
      return evidence
    },
  },
  {
    id: 'create-file', cohort: 'same-outcome',
    note: 'Both create a new UTF-8 file. Native write also permits overwrite; Forge create defaults to no-clobber and records a ledger entry.',
    async run(arm, turn, root) {
      const file = 'src/new.ts', content = 'export const created = true;\n'
      const [call] = await turn(arm === 'forge'
        ? probe('forge_edit', { files: [{ path: file, revision: 'absent', steps: [{ target: 'before:1', text: content }] }], reason: 'Add a fixture source file' })
        : probe('write', { file_path: file, content }))
      if (arm === 'forge') {
        assert.equal(call.value.written, true)
        assert.equal(call.value.files[0].created, true)
        assert.ok(call.value.batch)
      }
      const bytes = readFileSync(path.join(root, file), 'utf8')
      assert.equal(bytes, content)
      return digest(bytes)
    },
  },
  {
    id: 'edit-literal', cohort: 'same-outcome',
    note: 'Both observe first; only Forge echoes the read revision with the edit and records a ledger batch.',
    async run(arm, turn, root) {
      const file = 'src/a.ts', find = 'export const level = 1;', text = 'export const level = 3;'
      const [observation] = await turn(read(arm, file))
      await turn(arm === 'forge'
        ? probe('forge_edit', { files: [{ path: file, revision: readRefs(observation)[0], steps: [{ find, text }] }], match: 'literal', reason: 'Change the level' })
        : probe('edit', { file_path: file, old_string: find, new_string: text }))
      const bytes = readFileSync(path.join(root, file), 'utf8')
      assert.equal(bytes, fixture[file].replace(find, text))
      return digest(bytes)
    },
  },
  {
    id: 'edit-batch', cohort: 'same-outcome',
    note: 'Disjoint anchors allow sequential native edits. The built-in has no multi-file transaction.',
    async run(arm, turn, root) {
      const edits = [
        { path: 'src/a.ts', steps: [{ find: 'start = true', text: 'start = false' }, { find: 'level = 1', text: 'level = 7' }] },
        { path: 'src/b.ts', steps: [{ find: 'levelB = 2', text: 'levelB = 8' }] },
      ]
      if (arm === 'forge') {
        const [observation] = await turn(batchRead(edits.map(file => file.path)))
        const refs = readRefs(observation)
        await turn(probe('forge_edit', { files: edits.map((file, i) => ({ ...file, revision: refs[i] })), match: 'literal', reason: 'Update settings together' }))
      } else {
        await turn(...edits.map(file => read(arm, file.path)))
        await turn(...edits.flatMap(file => file.steps.map(({ find, text }) => probe('edit', { file_path: file.path, old_string: find, new_string: text }))))
      }
      return edits.map(file => {
        const bytes = readFileSync(path.join(root, file.path), 'utf8')
        assert.equal(bytes, file.steps.reduce((body, step) => body.replace(step.find, step.text), fixture[file.path]))
        return digest(bytes)
      })
    },
  },
  {
    id: 'replace-directory', cohort: 'same-outcome',
    note: 'Native grep + read + edit replaces the same literals; Forge occurrence limits and atomic all-file guard have no built-in counterpart.',
    async run(arm, turn, root) {
      const pattern = 'theme=old', replacement = 'theme=new'
      if (arm === 'forge') {
        await turn(batchRead(configFiles))
        await turn(probe('forge_edit', { replace: { path: 'config', glob: ['*.txt'], pattern, replacement }, reason: 'Migrate themes' }))
      } else {
        const [discovery] = await turn(probe('grep', { path: 'config', include: '*.txt', pattern: literal(pattern) }))
        const paths = sorted(new Set(matches(arm, root, discovery.value).map(hit => hit.path)))
        assert.deepEqual(paths, configFiles)
        await turn(...paths.map(file => read(arm, file)))
        await turn(...paths.map(file => probe('edit', { file_path: file, old_string: pattern, new_string: replacement, replace_all: true })))
      }
      return [...configFiles, 'config/unrelated.md'].map(file => {
        const bytes = readFileSync(path.join(root, file), 'utf8')
        assert.equal(bytes, configFiles.includes(file) ? fixture[file].replaceAll(pattern, replacement) : fixture[file])
        return digest(bytes)
      })
    },
  },
]

import assert from 'node:assert/strict'
import { execFile } from 'node:child_process'
import { access, mkdtemp, mkdir, rm, unlink, writeFile } from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { testSubprocess } from '../tests/lib/eval-subprocess.mjs'
import { Sidecar } from '../src/sidecar.ts'
import { runRequest } from '../src-ng/requests.ts'
import { parseQueryDsl } from '../src-ng/query-dsl.ts'

const root = await mkdtemp(path.join(os.tmpdir(), 'forge-query-git-'))
const dataDir = path.join(root, '.forge-data')
const source = path.join(root, 'src')
await mkdir(source)

const runGit = (...args) => new Promise((resolve, reject) => {
  execFile('git', args, { cwd: root, encoding: 'utf8', windowsHide: true }, (error, stdout, stderr) => {
    if (error) reject(new Error(stderr || error.message))
    else resolve(stdout)
  })
})

let sidecar
try {
  await runGit('init', '-b', 'main')
  await writeFile(path.join(root, 'a.ts'), 'export const value = 1\n')
  await writeFile(path.join(root, '.gitattributes'), 'a.ts filter=forge-test\n')
  await writeFile(path.join(root, 'stage-only.ts'), 'export const stageOnly = 1\n')
  await writeFile(path.join(root, 'work-only.ts'), 'export const workOnly = 1\n')
  for (let index = 0; index < 42; index += 1) {
    await writeFile(path.join(source, `skip-${String(index).padStart(2, '0')}.ts`), `export const skip${index} = 1\n`)
  }
  await writeFile(path.join(source, 'match-target.ts'), 'export const match = 1\n')
  await runGit('add', '.')
  await runGit('-c', 'user.name=Forge test', '-c', 'user.email=fixture@localhost', '-c', 'core.hooksPath=/dev/null', 'commit', '-m', 'baseline')

  const stageMarker = path.join(root, 'filter-ran-while-staging')
  const queryMarker = path.join(root, 'filter-ran-during-query')
  const filter = path.join(root, 'clean-filter.mjs')
  await writeFile(filter, `import { writeFileSync } from 'node:fs'; writeFileSync(process.env.FORGE_QUERY_GIT_FILTER_MARKER, 'ran\\n'); process.stdin.pipe(process.stdout);\n`)
  await runGit('config', 'filter.forge-test.clean', `node "${filter}"`)
  await writeFile(path.join(root, 'a.ts'), 'export const value = 2\n')
  process.env.FORGE_QUERY_GIT_FILTER_MARKER = stageMarker
  await runGit('add', 'a.ts')
  await access(stageMarker)
  await writeFile(path.join(root, 'a.ts'), 'export const value = 3\n')
  await writeFile(path.join(root, 'stage-only.ts'), 'export const stageOnly = 2\n')
  await runGit('add', 'stage-only.ts')
  await unlink(stageMarker)
  process.env.FORGE_QUERY_GIT_FILTER_MARKER = queryMarker
  await writeFile(path.join(root, 'work-only.ts'), 'export const workOnly = 2\n')
  for (let index = 0; index < 42; index += 1) {
    await writeFile(path.join(source, `skip-${String(index).padStart(2, '0')}.ts`), `export const skip${index} = 2\n`)
  }
  await writeFile(path.join(source, 'match-target.ts'), 'export const match = 2\n')
  await writeFile(path.join(root, 'untracked.ts'), 'export const untracked = true\n')

  process.env.DSH_FORGE_DATA_DIR = dataDir
  sidecar = new Sidecar(Sidecar.defaultBinary())
  const subprocess = testSubprocess()
  const exec = {
    cwd: root,
    signal: new AbortController().signal,
    agent: {
      session: { header: { cwd: root, id: 'query-git-diff-test' } },
      ctx: { get: name => name === 'subprocess' ? subprocess : undefined },
    },
  }
  const query = async (...steps) => runRequest(sidecar, { method: 'query', steps }, exec)
  const items = result => result.value.items.map(row => row.path)

  await assert.rejects(access(queryMarker), { code: 'ENOENT' }, 'Git fixture setup must not run a clean filter after the explicit staging check')
  const worktree = await query({ op: 'diff', args: { target: 'worktree', maxFiles: 200 } })
  assert.ok(items(worktree).includes('a.ts'))
  assert.ok(items(worktree).includes('work-only.ts'))
  assert.ok(items(worktree).includes('untracked.ts'))
  assert.ok(!items(worktree).includes('stage-only.ts'))
  let filterRan = false
  try { await access(queryMarker); filterRan = true }
  catch (error) { assert.equal(error.code, 'ENOENT') }
  assert.equal(filterRan, false, 'q.diff must not execute a repository-configured clean filter')

  const staged = await query({ op: 'diff', args: { target: 'staged' } })
  assert.deepEqual(items(staged).sort(), ['a.ts', 'stage-only.ts'])

  const head = await query({ op: 'diff', args: { target: 'head', maxFiles: 200 } })
  assert.ok(items(head).includes('stage-only.ts'))
  assert.ok(items(head).includes('work-only.ts'))
  assert.ok(!items(head).includes('untracked.ts'))

  const patch = await query(...parseQueryDsl('diff("head", paths=["a.ts"], includePatch=true)'))
  assert.deepEqual(items(patch), ['a.ts'])
  assert.match(patch.value.items[0].patch, /value = 1/)
  assert.match(patch.value.items[0].patch, /value = 3/)

  const batch = await query(...parseQueryDsl('diff("worktree", paths=["work-only.ts","a.ts","./a.ts","untracked.ts","stage-only.ts"], includePatch=true)'))
  assert.deepEqual(items(batch), ['work-only.ts', 'a.ts', 'untracked.ts'])
  assert.equal(batch.value.complete, true)
  assert.match(batch.value.items[0].patch, /workOnly = 2/)
  assert.match(batch.value.items[1].patch, /value = 2/)
  assert.match(batch.value.items[2].patch, /untracked = true/)
  const stagedBatch = await query(...parseQueryDsl('diff("staged", paths=["stage-only.ts","a.ts"], includePatch=true)'))
  assert.deepEqual(items(stagedBatch), ['stage-only.ts', 'a.ts'])
  assert.match(stagedBatch.value.items[1].patch, /value = 2/)
  assert.doesNotMatch(stagedBatch.value.items[1].patch, /value = 3/)
  const limited = await query(...parseQueryDsl('diff("head", paths=["work-only.ts","a.ts"], includePatch=true, maxFiles=1)'))
  assert.deepEqual(items(limited), ['work-only.ts'])
  assert.equal(limited.value.complete, false)
  const scoped = steps => runRequest(sidecar, { method: 'query', steps }, { ...exec, cwd: source })
  const nested = await scoped(parseQueryDsl('diff("head", paths=["skip-05.ts","skip-02.ts"], includePatch=true) | project(path, patch)'))
  assert.deepEqual(items(nested), ['skip-05.ts', 'skip-02.ts'])
  assert.match(nested.value.items[0].patch, /skip5 = 2/)
  await assert.rejects(scoped(parseQueryDsl('diff("worktree", paths=["skip-01.ts","../a.ts"], includePatch=true)')), /仓库根目录|active workspace/)
  const launches = subprocess.launches
  for (const dsl of [
    'diff("head", path="a.ts")',
    'diff("worktree", path="a.ts", includePatch=true)',
    'diff("staged", paths=["a.ts"], path="a.ts")',
  ]) {
    const steps = parseQueryDsl(dsl)
    await assert.rejects(query(...steps), /args\.path \(q\.diff\) is unknown.*paths=\[/)
    await assert.rejects(sidecar.run({ method: 'query', root, steps }), /args\.path \(q\.diff\) is unknown/)
  }
  for (const args of [
    { paths: [] }, { paths: ['a.ts', ''] }, { paths: [null] }, { paths: 'a.ts' },
    { paths: Array(21).fill('a.ts') },
    { paths: ['a.ts'], glob: '*.ts' }, { paths: ['.git/config'] }, { paths: ['a.ts', '../out'] },
  ]) {
    await assert.rejects(query({ op: 'diff', args: { target: 'head', includePatch: true, ...args } }), /paths|\.git|仓库根目录/)
  }
  assert.equal(subprocess.launches, launches, 'invalid file selectors must fail before Git runs')

  const bigPaths = ['large-a.ts', 'large-b.ts', 'large-c.ts']
  for (const file of bigPaths) await writeFile(path.join(root, file), '中文'.repeat(3000))
  const big = await query({ op: 'diff', args: { target: 'worktree', paths: bigPaths, includePatch: true } })
  assert.deepEqual(items(big), bigPaths)
  assert.equal(big.value.complete, false)
  assert.ok(Buffer.byteLength(big.rendered) <= 32 * 1024)
  assert.ok(big.value.items[0].patchTruncated && Buffer.byteLength(big.value.items[0].patch) <= 12 * 1024)
  assert.ok(!big.value.items[0].patch.includes('\uFFFD'))
  assert.equal(big.value.items.at(-1).patchOmitted, true)
  assert.equal(big.value.items.at(-1).patch, undefined)
  assert.match(big.value.notes.join(' '), /patchOmitted/)
  const retry = await query({ op: 'diff', args: { target: 'worktree', paths: [bigPaths.at(-1)], includePatch: true } })
  assert.deepEqual(items(retry), [bigPaths.at(-1)])
  assert.ok(retry.value.items[0].patch.includes('中文'))

  const filteredAfterBroadScan = await query({ op: 'diff', args: { target: 'worktree', glob: 'match-*.ts', maxFiles: 1 } })
  assert.deepEqual(items(filteredAfterBroadScan), ['src/match-target.ts'])
  assert.equal(filteredAfterBroadScan.value.complete, true)

  const matchingCap = await query({ op: 'diff', args: { target: 'worktree', glob: 'skip-*.ts', maxFiles: 1 } })
  assert.equal(matchingCap.value.items.length, 1)
  assert.equal(matchingCap.value.complete, false)
  assert.match(matchingCap.value.notes.join(' '), /returned 1 files/)

  const pipeline = await query(
    { op: 'diff', args: { target: 'worktree', glob: 'match-*.ts' } },
    { op: 'project', fields: ['path', 'status'] },
  )
  assert.deepEqual(items(pipeline), ['src/match-target.ts'])

  await assert.rejects(query({ op: 'diff', args: { target: 'worktree', paths: ['../outside.ts'] } }), /超出仓库根目录/)
  await assert.rejects(query({ op: 'diff', args: { target: 'worktree', includePatch: true } }), /includePatch requires paths/)
  await assert.rejects(query({ op: 'diff', args: { target: 'worktree', unknown: true } }), /steps\[0\]\.args\.unknown \(q\.diff\) is unknown/)

  await assert.rejects(
    sidecar.run({ method: 'query', root, steps: [{ op: 'diff', args: { target: 'worktree' } }] }),
    /requires the DSH host adapter/,
  )
  await assert.rejects(access(queryMarker), { code: 'ENOENT' }, 'all q.diff Git views must avoid repository-configured clean filters')
  for (const target of ['HEAD', 'index', 'bogus']) {
    await assert.rejects(query({ op: 'diff', args: { target, includePatch: true, maxFiles: 200 } }),
      /invalid q.diff target.*diff\("head".*diff\("staged".*paths=\["a.ts","b.ts"\]/)
  }

  // Continue in this disposable repository, without the clean filter.
  await runGit('config', '--unset', 'filter.forge-test.clean')
  const git = (...args) => runGit('-c', 'user.name=Forge test', '-c', 'user.email=fixture@localhost',
    '-c', 'commit.gpgSign=false', '-c', 'core.hooksPath=/dev/null', ...args)
  await git('commit', '-am', 'setup')
  await git('mv', 'stage-only.ts', 'renamed file.ts')
  const renamed = await query(...parseQueryDsl('diff("head")'))
  assert.deepEqual(items(renamed), ['renamed file.ts'])
  const [row] = renamed.value.items
  assert.deepEqual([row.kind, row.origPath, row.added, row.removed], ['renamed', 'stage-only.ts', 0, 0])
  const renamePatch = await query(...parseQueryDsl('diff("head", paths=["renamed file.ts"], includePatch=true)'))
  assert.match(renamePatch.value.items[0].patch, /similarity index 100%/)
  await git('commit', '-m', 'rename')
  // Renaming from outside a subdirectory workspace into it must still pass repo-relative original to git diff.
  await git('mv', 'renamed file.ts', 'src/moved-into-src.ts')
  for (const target of ['head', 'staged']) {
    const crossSubdir = await scoped(parseQueryDsl(`diff("${target}", paths=["moved-into-src.ts"], includePatch=true)`))
    assert.deepEqual(items(crossSubdir), ['moved-into-src.ts'])
    const [moved] = crossSubdir.value.items
    assert.equal(moved.kind, 'renamed')
    assert.equal(moved.origPath, undefined)
    assert.match(moved.patch, /similarity index 100%/)
    assert.match(moved.patch, /rename from renamed file\.ts/)
    assert.match(moved.patch, /rename to src\/moved-into-src\.ts/)
  }
  await git('commit', '-m', 'move into src')
  await git('checkout', '-b', 'other')
  await writeFile(path.join(root, 'work-only.ts'), 'other\n')
  await git('commit', '-am', 'other')
  await git('checkout', 'main')
  await writeFile(path.join(root, 'work-only.ts'), 'main\n')
  await git('commit', '-am', 'main')
  await assert.rejects(git('merge', '--no-edit', 'other'))
  assert.match(await git('status', '--porcelain'), /UU work-only.ts/)
  for (const target of ['worktree', 'staged', 'head']) {
    const conflict = await query({ op: 'diff', args: { target, paths: ['work-only.ts'] } })
    assert.deepEqual(items(conflict), ['work-only.ts'])
    assert.equal(conflict.value.items[0].kind, 'unmerged')
    assert.equal(conflict.value.items[0].status, 'UU')
  }
  console.log('PASS forge_query Git diff: worktree/staged/head semantics, patch, glob-before-cap, row limit, path and field guards')
} finally {
  sidecar?.dispose()
  delete process.env.DSH_FORGE_DATA_DIR
  delete process.env.FORGE_QUERY_GIT_FILTER_MARKER
  await rm(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
}

/**
 * Three-way resident prompt-face meter (o200k_base), same basis as
 * ng-compare scenario 20: project every registered tool definition through
 * the host SDK schema renderer, serialize, tokenize; guidance sections
 * tokenized separately.
 *
 *   ng resident  — dsh-forge-ng built lib, only always-admitted schemas
 *                  (the 4 conditional govern schemas mount post-discover, so
 *                  they are NOT resident; the govern stub is).
 *   ng post-disc — same + the 4 conditional schemas (after forge_govern call).
 *   ops resident — installed dsh-ops 0.5.0 native face, assembled from its own
 *                  catalogue (NATIVE_RESIDENT_RAW + bash + discover_tools) and
 *                  its own renderToolingPolicy; host bash base schema inlined
 *                  from the live asar (dsh-tool-bash), ops overlay applied.
 *
 * Run: node --experimental-transform-types tools/prompt-3way.mjs
 */
import { pathToFileURL, fileURLToPath } from 'node:url'
import path from 'node:path'
import { getEncoding } from 'js-tiktoken'
import { readFileSync } from 'node:fs'

const ROOT = path.dirname(fileURLToPath(import.meta.url))
const NG_ROOT = path.resolve(ROOT, '..')
const OPS_LIB = 'C:/Users/Yukina Asaka/.dsh/profiles/desktop/node_modules/dsh-ops/lib'

const tokenizer = getEncoding('o200k_base')
const tokens = (s) => tokenizer.encode(String(s)).length
const bytes = (s) => Buffer.byteLength(String(s), 'utf8')

// The SDK projector resolves @deepseek-ai/dsh-tools from the mother repo's deps.
const { promptSdk } = await import(pathToFileURL(path.join('D:/AI/dsh-plugins/dsh-forge', 'scripts', 'prompt-surface.mjs')).href)
const sdk = await promptSdk()

function measure(definitions, sections) {
  const schemas = definitions.map((d) => sdk.project(d))
  const native = JSON.stringify(schemas)
  const guidance = sections
    .map((s) => (typeof s?.text === 'string' ? s.text : ''))
    .filter(Boolean).join('\n\n')
  return {
    tools: schemas.map((s) => s.name),
    nativeTokens: tokens(native),
    guidanceTokens: tokens(guidance),
    residentTokens: tokens(native) + tokens(guidance),
  }
}

// --- ng (built lib) --------------------------------------------------------------------------------------------
{
  const { apply } = await import(pathToFileURL(path.join(NG_ROOT, 'lib', 'index.js')).href)
  const definitions = []
  const sections = []
  const host = {
    fs: { resolve: async (f) => ({ targetKey: f, displayPath: f }), processPath: (t) => t?.displayPath ?? t, processPathFromHostPath: (f) => f },
    get: () => undefined,
    on: () => () => {},
    logger: { warn: () => {} },
    tools: { register: (d, options) => { definitions.push({ d, when: options?.when }); return () => {} }, get: () => undefined, view: () => undefined, restrict: () => () => {} },
    commands: { register: () => {} },
    systemPrompt: { section: (s) => { sections.push(s); return () => {} } },
  }
  for await (const d of apply(host, { hideBuiltinTools: true, governPack: true, statusCommand: true })) { /* registrations captured above */ }
  const resident = definitions.filter((r) => r.when === undefined).map((r) => r.d)
  const postDisc = definitions.map((r) => r.d)
  const mResident = measure(resident, sections)
  const mPost = measure(postDisc, sections)
  console.log('=== dsh-forge-ng (built lib) ===')
  console.log(`resident  : ${mResident.residentTokens} tok (native ${mResident.nativeTokens} + guidance ${mResident.guidanceTokens}) — ${mResident.tools.join(', ')}`)
  console.log(`post-disc : ${mPost.residentTokens} tok (native ${mPost.nativeTokens} + guidance ${mPost.guidanceTokens}) — ${mPost.tools.length} schemas`)
}

// --- dsh-ops 0.5.0 native face (from its own catalogue) -----------------------------------------------------------
{
  const { FILE_CAPABILITIES, DISCOVERY_CAPABILITIES } = await import(pathToFileURL(path.join(OPS_LIB, 'capabilities/registry.js')).href)
  const { NATIVE_RESULT_PARAMETERS, NATIVE_RESULT_DESCRIPTION } = await import(pathToFileURL(path.join(OPS_LIB, 'capabilities/result.js')).href)
  const { bashOperationDescription } = await import(pathToFileURL(path.join(OPS_LIB, 'shells/prompt.js')).href)
  const { renderToolingPolicy, publicToolName } = await import(pathToFileURL(path.join(OPS_LIB, 'policy.js')).href)

  const cap = (raw) => FILE_CAPABILITIES.find((c) => c.rawName === raw)
  const defs = []
  for (const raw of ['inspect_local_file', 'glob', 'grep', 'read_files']) {
    const c = cap(raw)
    defs.push({ name: publicToolName(raw), description: c.description, parameters: c.parameters, output: { schema: c.output, render: () => [] } })
  }
  // ops_result: native projection of the PTC result tool (NATIVE_RESIDENT_RAW includes it).
  defs.push({ name: 'ops_result', description: NATIVE_RESULT_DESCRIPTION, parameters: NATIVE_RESULT_PARAMETERS, output: { schema: { type: 'object' }, render: () => [] } })
  // ops_bash: host builtin bash base (extracted from live asar dsh-tool-bash) + ops overlay (shells/host-tool.js).
  const hostBashBase = {
    name: 'bash',
    description: 'Execute a bash command (`bash -c`) and return its stdout/stderr. Each call runs in a fresh shell; pass `workdir` instead of using `cd`. Managed `$DSH_*` variables expose current harness environment facts. Long output is truncated to its tail; the full output is saved to a file whose path is reported when available. Provide `description` before `command` in the arguments. Before any delete or move, verify that the resolved absolute target path is the intended one; never run it against a computed path you have not checked. An unset variable expands to an empty string, so guard variables in such paths with `${VAR:?}`. Commands may run under a file sandbox; a blocked file operation is reported as `[sandbox: file access denied under <mode> mode]`, a policy denial: do not retry another way.',
    parameters: {
      required: ['description', 'command'],
      properties: {
        description: { type: 'string', required: true, description: 'Clear, concise description of what this command does in active voice, 5-10 words (shown in the UI). Examples: "ls" → "List files in current directory"; "git status" → "Show working tree status"; "npm install" → "Install package dependencies".' },
        command: { type: 'string', required: true, description: 'The bash command to execute.' },
        timeoutMs: { type: 'number', description: 'Timeout in milliseconds. The executor applies its configured default and cap, and kills the command on expiry.' },
        workdir: { type: 'string', description: 'Working directory for this command. Defaults to the session workspace; a relative path is resolved against it.' },
        run_in_background: { type: 'boolean', description: 'Run in the background and return a job id immediately (collect with job_output, stop with job_kill). No timeout applies.' },
        sandbox_permissions: { type: 'string', enum: ['workspace-write', 'danger-full-access'], description: 'After a real denial, request the narrowest wider mode for this exact command with justification. Approval applies only to this call. Do not bypass a rejection.' },
        justification: { type: 'string', description: "Required with sandbox_permissions: one sentence for the user explaining why this exact command needs the wider access. Use the language of the user's current request." },
      },
    },
  }
  const opsBashDescription = bashOperationDescription() +
    'Execution uses the host sandbox, approvals and jobs. Relative workdir uses the current session workspace. Output is bounded with spill paths. Use command for short commands; script_path is an OPS extension for an existing Bash script file. description is required. Check kind: foreground includes status and exitCode; background/promoted includes jobId, not a completed exit. Failures return failure.code/effectState/retry; inspect unknown effects before repeating. Verify resolved absolute targets before delete or move. Never bypass a sandbox denial by switching shells.'
  const bashOverlay = {
    ...hostBashBase.parameters.properties,
    description: { type: 'string', description: 'Required: clear active-voice description of this command, 5–10 words.' },
    timeoutMs: { type: 'number', description: 'Defaults to 120000 ms; capped at 600000 ms. With host jobs, expiry hands the running command to job_output/job_kill; otherwise it stops the command.' },
    run_in_background: { type: 'boolean', description: 'Return a host job id immediately; collect with job_output and stop with job_kill. No execution timeout.' },
    sandbox_permissions: { type: 'string', enum: ['workspace-write', 'danger-full-access'], description: 'After a real denial, request the narrowest wider mode for this exact command with justification. Approval applies only to this call. Do not bypass a rejection.' },
    justification: { type: 'string', description: "One sentence explaining why this command needs wider access, in the user's language. Required when changing sandbox_permissions." },
  }
  defs.push({ ...hostBashBase, name: 'ops_bash', description: opsBashDescription, parameters: { ...hostBashBase.parameters, required: ['description'], properties: bashOverlay } })
  // ops_discover_tools.
  const disc = DISCOVERY_CAPABILITIES[0]
  defs.push({ name: publicToolName(disc.rawName), description: disc.description, parameters: disc.parameters, output: { schema: disc.output, render: () => [] } })

  // In-session policy section: published = residents + bash + discover (publication/native.js semantics).
  const policy = renderToolingPolicy({
    published: ['inspect_local_file', 'glob', 'grep', 'read_files', 'result', 'bash', 'discover_tools'].map(publicToolName),
    levels: { files: true, bash: true, pwsh: false },
  })
  // Upper bound: the CLI full-ladder policy (all file tools listed).
  const ladderFull = JSON.parse(readFileSync('C:/Users/Yukina Asaka/AppData/Local/Temp/ng-cmd-probe/ops-ladder.json', 'utf8')).policy

  const m = measure(defs, [{ text: policy }])
  const mFullLadder = tokens(ladderFull)
  // Fairness cross-note: outside ops, the host's own bash stays resident — its
  // schema (base above, before the ops overlay) is the comparable quantity.
  const hostBashTokens = tokens(JSON.stringify(sdk.project(hostBashBase)))
  console.log('=== dsh-ops 0.5.0 native face (catalogue-assembled) ===')
  console.log(`resident  : ${m.residentTokens} tok (native ${m.nativeTokens} + guidance ${m.guidanceTokens}) — ${m.tools.join(', ')}`)
  console.log(`note      : host builtin bash alone = ${hostBashTokens} tok (ng/old world keep it; ops replaces it with ops_bash)`)
  console.log(`note      : full-ladder policy variant = ${mFullLadder} tok guidance (upper bound if every preset row published at once)`)
}

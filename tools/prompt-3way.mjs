/**
 * Prompt-face meter for Forge's deferred capability packs and dsh-ops' resident face.
 * The dynamic fake host captures registration conditions, measures the initially
 * admitted tools, then executes the real forge_discover tool with an agent before
 * measuring the loaded packs. The legacy fake host ignores registration options,
 * exercising the static all-tools fallback without a discovery stub.
 *
 * Run: node --experimental-transform-types tools/prompt-3way.mjs
 */
import { pathToFileURL, fileURLToPath } from 'node:url'
import path from 'node:path'
import { homedir } from 'node:os'
import { getEncoding } from 'js-tiktoken'
import { existsSync, readFileSync } from 'node:fs'

const ROOT = path.dirname(fileURLToPath(import.meta.url))
const NG_ROOT = path.resolve(ROOT, '..')
const OPS_LIB = process.env.DSH_OPS_LIB ?? path.join(homedir(), '.dsh/profiles/desktop/node_modules/dsh-ops/lib')

const tokenizer = getEncoding('o200k_base')
const tokens = (s) => tokenizer.encode(String(s)).length
const bytes = (s) => Buffer.byteLength(String(s), 'utf8')

// Measure the current SDK schema separately from the local strict wire projection.
const { promptSdk } = await import(pathToFileURL(path.join(NG_ROOT, 'scripts', 'prompt-surface.mjs')).href)
const sdk = await promptSdk()

const strictAdapter = process.env.DSH_FORGE_TEST_RESPONSES_ADAPTER
  ? await import(pathToFileURL(path.resolve(process.env.DSH_FORGE_TEST_RESPONSES_ADAPTER)).href) : undefined

function padded(schema, input) {
  if (input === undefined || input === null) return null
  if (schema.anyOf) return padded(schema.anyOf.find(variant => variant.type !== 'null'), input)
  if (Array.isArray(input)) return input.map(item => padded(schema.items, item))
  if (typeof input !== 'object') return input
  return Object.fromEntries(Object.entries(schema.properties).map(([key, field]) => [key, padded(field, input[key])]))
}

function measureStrict(definitions, guidanceTokens) {
  if (!strictAdapter) return
  const wire = strictAdapter.convertResponsesTools?.(definitions, { strict: true })
    ?? definitions.map(({ name, description, parameters }) =>
      ({ type: 'function', name, description, parameters: strictAdapter.makeStrictJsonSchema(parameters), strict: true }))
  const query = wire.find(tool => tool.name === 'forge_query')
  if (!query) return
  const schemaTokens = tokens(JSON.stringify(wire))
  console.log('Forge strict local projection: ' + (schemaTokens + guidanceTokens) + ' tok (' + schemaTokens + ' schema + ' + guidanceTokens + ' guidance)')
  for (const [label, queryText] of [['search', 'search("TODO")'], ['read', 'read("a.ts:1-30")']]) {
    const args = { query: queryText }
    const minimal = tokens(JSON.stringify(args)), paddedCost = tokens(JSON.stringify(padded(query.parameters, args)))
    console.log('  ' + label + ' arguments: ' + minimal + ' compact, ' + paddedCost + ' null-filled tok')
  }
}

function measure(definitions, sections) {
  const schemas = definitions.map((definition) => sdk.project(definition))
  const serialized = JSON.stringify(schemas)
  const guidance = sections.map((section) => typeof section?.text === 'string' ? section.text : '').filter(Boolean).join('\n\n')
  return {
    tools: schemas.map((schema) => schema.name),
    perToolTokens: schemas.map((schema) => ({ name: schema.name, tokens: tokens(JSON.stringify(schema)) })),
    schemaTokens: tokens(serialized),
    guidanceTokens: tokens(guidance),
    schemaBytes: bytes(serialized),
    guidanceBytes: bytes(guidance),
    totalTokens: tokens(serialized) + tokens(guidance),
    totalBytes: bytes(serialized) + bytes(guidance),
  }
}

function fakeRegistry({ dynamic }) {
  const definitions = new Map()
  const agentDefinitions = new Map()
  const inherited = new Map(['read', 'write', 'edit', 'glob', 'grep', 'pwsh'].map((name) => [name, { name }]))
  const agent = { id: 'prompt-meter-agent', session: { header: { id: 'prompt-meter-session', cwd: NG_ROOT } },
    ctx: { get: (name) => name === 'tools' ? scoped : undefined } }
  const scoped = {
    register(definition) { agentDefinitions.set(definition.name, definition); return () => { agentDefinitions.delete(definition.name) } },
    restrict() { return () => {} },
  }
  const visibleFor = (scope) => new Map([...inherited, ...definitions, ...(scope === agent ? agentDefinitions : [])])
  const tools = {
    register(definition) { definitions.set(definition.name, definition); return () => { definitions.delete(definition.name) } },
    get(name) { return definitions.get(name) ?? inherited.get(name) },
    restrict() { return () => {} },
    ...(dynamic ? {
      visible: visibleFor,
      names: () => ({ restrictable: new Set([...inherited.keys(), ...definitions.keys()]),
        known: new Set([...inherited.keys(), ...definitions.keys(), ...agentDefinitions.keys()]) }),
    } : {}),
  }
  return { tools, definitions, agentDefinitions, agent, visibleFor }
}

async function mountForge({ dynamic }) {
  const { apply } = await import(pathToFileURL(path.join(NG_ROOT, 'src-ng', 'index.ts')).href)
  const sections = []
  const registry = fakeRegistry({ dynamic })
  const host = {
    fs: { resolve: async (file) => ({ targetKey: file, displayPath: file }), processPath: (target) => target?.displayPath ?? target, processPathFromHostPath: (file) => file },
    tools: registry.tools,
    get: () => undefined,
    logger: { warn: () => {} },
    commands: { register: () => () => {} },
    systemPrompt: { section: (section) => { sections.push(section); return () => {} } },
  }
  const disposers = []
  for await (const dispose of apply(host)) if (typeof dispose === 'function') disposers.push(dispose)
  return {
    ...registry,
    sections,
    // Measure the schemas this plugin registers. The host's inherited `read`
    // and `pwsh` entries are not Forge definitions and lack Forge's lossless
    // JSON schema shape, so projecting the entire visible registry both
    // over-counts the plugin face and fails strict schema projection.
    admitted: () => [...registry.definitions.values(), ...registry.agentDefinitions.values()],
    async discover() {
      const tool = registry.definitions.get('forge_discover')
      if (!tool) return undefined
      return tool.execute({ packs: ['file_ops', 'governance', 'project'] }, {
        name: 'forge_discover', agent: registry.agent, cwd: NG_ROOT,
        signal: new AbortController().signal, token: Symbol('prompt-meter-discovery'),
      })
    },
    async dispose() { for (const dispose of disposers.reverse()) await dispose() },
  }
}

// --- Forge dynamic initial/loaded faces and legacy static fallback ------------------------------------------------
{
  const dynamic = await mountForge({ dynamic: true })
  try {
    const initial = measure(dynamic.admitted(), dynamic.sections)
    measureStrict(dynamic.admitted(), initial.guidanceTokens)
    const discoveryResult = await dynamic.discover()
    const loaded = measure(dynamic.admitted(), dynamic.sections)
    console.log(`Forge initial: ${initial.totalTokens} tok (schema ${initial.schemaTokens} + guidance ${initial.guidanceTokens}), ${initial.tools.length} tools`)
    console.log(`Forge per-tool schemas: ${initial.perToolTokens.map(({ name, tokens: count }) => `${name}=${count}`).join(', ')}`)
    console.log(`Forge loaded: ${loaded.totalTokens} tok (schema ${loaded.schemaTokens} + guidance ${loaded.guidanceTokens}), ${loaded.tools.length} tools`)
    console.log(`Forge discovery: ${discoveryResult?.tools?.length ?? 0} tools (${(discoveryResult?.tools ?? []).join(', ')}); ${dynamic.agentDefinitions.size} agent-scoped tools admitted`)
  } finally {
    await dynamic.dispose()
  }

  const legacy = await mountForge({ dynamic: false })
  try {
    const fallback = measure(legacy.admitted(), legacy.sections)
    console.log(`Forge legacy static fallback: ${fallback.totalTokens} tok (schema ${fallback.schemaTokens} + guidance ${fallback.guidanceTokens}), ${fallback.tools.length} tools`)
  } finally {
    await legacy.dispose()
  }
}

// --- dsh-ops 0.5.0 native face (from its own catalogue) -----------------------------------------------------------
{
  if (!existsSync(path.join(OPS_LIB, 'capabilities/registry.js'))) process.exit(0)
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
  const m = measure(defs, [{ text: policy }])
  // Fairness cross-note: outside ops, the host's own bash stays resident — its
  // schema (base above, before the ops overlay) is the comparable quantity.
  const hostBashTokens = tokens(JSON.stringify(sdk.project(hostBashBase)))
  console.log('=== dsh-ops 0.5.0 native face (catalogue-assembled) ===')
  console.log(`resident  : ${m.totalTokens} tok (schema ${m.schemaTokens} + guidance ${m.guidanceTokens}) — ${m.tools.join(', ')}`)
  console.log(`note      : host builtin bash alone = ${hostBashTokens} tok (ng/old world keep it; ops replaces it with ops_bash)`)
  const ladderPath = 'C:/Users/Yukina Asaka/AppData/Local/Temp/ng-cmd-probe/ops-ladder.json'
  if (existsSync(ladderPath)) {
    const { policy } = JSON.parse(readFileSync(ladderPath, 'utf8'))
    console.log(`note      : full-ladder policy variant = ${tokens(policy)} tok guidance (upper bound if every preset row published at once)`)
  }
}

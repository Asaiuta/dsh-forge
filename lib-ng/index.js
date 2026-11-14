// src/host.ts
import { defineTool } from "@deepseek-ai/dsh-tools";

// src/core.ts
import { FileFinder } from "@ff-labs/fff-node";

// src/data-dir.ts
import { homedir } from "node:os";
import path from "node:path";
function dataDir() {
  const override = process.env.DSH_FORGE_DATA_DIR;
  if (override && override.trim() !== "") return path.resolve(override);
  return path.join(homedir(), ".dsh", "forge");
}

// src/core.ts
function workdirOf(exec) {
  return exec?.agent?.session?.header?.cwd ?? process.cwd();
}

// src/param-hygiene.ts
function isBlankString(value) {
  return value.trim() === "";
}
function isEmptyArg(value) {
  if (typeof value === "string") return isBlankString(value);
  return Array.isArray(value) && value.length === 0;
}
function drop(args, key) {
  delete args[key];
}
function cleanArgs(input, hygiene) {
  const args = { ...input };
  const keep = /* @__PURE__ */ new Set([...hygiene?.keepEmpty ?? [], ...hygiene?.keepEmptyWhen?.(input) ?? []]);
  const zero = new Set(hygiene?.zeroMeansAbsent ?? []);
  const defaults = hygiene?.defaults ?? {};
  const isDefault = (key) => key in defaults && Object.is(args[key], defaults[key]);
  for (const key of Object.keys(args)) {
    if (keep.has(key)) continue;
    if (zero.has(key) && args[key] === 0) {
      drop(args, key);
      continue;
    }
    if (isEmptyArg(args[key])) drop(args, key);
  }
  const mode = hygiene?.modeFrom ? hygiene.modeFrom(args) : hygiene?.modeField ? String(args[hygiene.modeField] ?? "") : "";
  if (mode !== "") {
    for (const [key, modes] of Object.entries(hygiene?.onlyIn ?? {})) {
      if (key in args && !modes.includes(mode)) drop(args, key);
    }
    for (const [key, modes] of Object.entries(hygiene?.defaultOnlyIn ?? {})) {
      if (key in args && !modes.includes(mode) && isDefault(key)) drop(args, key);
    }
  }
  for (const [key, dependsOn] of Object.entries(hygiene?.requires ?? {})) {
    const dependencies = typeof dependsOn === "string" ? [dependsOn] : dependsOn;
    if (key in args && !dependencies.some((field) => field in args) && isDefault(key)) drop(args, key);
  }
  return args;
}

// src/presentation.ts
import path4 from "node:path";
import { createHash as createHash2 } from "node:crypto";
import { readFileSync as readFileSync2 } from "node:fs";

// src/ledger.ts
import { createHash, randomUUID } from "node:crypto";
import { gzipSync, gunzipSync } from "node:zlib";
import {
  existsSync as existsSync2,
  mkdirSync,
  readFileSync,
  writeFileSync,
  rmSync,
  readdirSync,
  statSync as statSync2,
  renameSync,
  openSync as openSync2,
  closeSync as closeSync2,
  fsyncSync,
  realpathSync as realpathSync2,
  ftruncateSync,
  writeSync
} from "node:fs";
import path3 from "node:path";

// src/operation-context.ts
import { AsyncLocalStorage } from "node:async_hooks";
var operationContext = new AsyncLocalStorage();

// src/overlay.ts
var MAX_FILE_BYTES = 10 * 1024 * 1024;

// src/fs-paths.ts
import { existsSync, lstatSync, openSync, closeSync, fstatSync, readSync, realpathSync, statSync } from "node:fs";
import path2 from "node:path";
function isSymbolicLink(file) {
  return lstatSync(file, { throwIfNoEntry: false })?.isSymbolicLink() ?? false;
}
function canonicalTarget(target) {
  if (existsSync(target)) return realpathSync(target);
  if (isSymbolicLink(target)) throw new Error(`native operation refuses dangling symbolic link identity: ${target}`);
  const parent = path2.dirname(target);
  return parent === target ? target : path2.join(canonicalTarget(parent), path2.basename(target));
}

// src/ledger.ts
function atomicWrite(file, bytes) {
  if (isSymbolicLink(file)) {
    throw new Error(`atomic replacement requires the real target path: ${file}`);
  }
  const temporary = `${file}.forge-${process.pid}-${randomUUID()}.tmp`;
  let fd;
  try {
    fd = openSync2(temporary, "wx", existsSync2(file) ? statSync2(file).mode : 438);
    writeFileSync(fd, bytes);
    fsyncSync(fd);
    closeSync2(fd);
    fd = void 0;
    for (let attempt = 0; ; attempt++) {
      try {
        renameSync(temporary, file);
        break;
      } catch (cause) {
        const code = cause.code;
        if (process.platform !== "win32" || !["EPERM", "EACCES", "EBUSY"].includes(code ?? "") || attempt >= 3) throw cause;
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10 * (attempt + 1));
      }
    }
  } finally {
    if (fd !== void 0) closeSync2(fd);
    rmSync(temporary, { force: true });
  }
}
function workspaceKey(root) {
  return createHash("sha256").update(path3.resolve(root).toLowerCase()).digest("hex").slice(0, 16);
}
function storeFor(workspaceRoot) {
  const requested = path3.resolve(workspaceRoot);
  const root = existsSync2(requested) ? realpathSync2(requested) : requested;
  let ledgerRoot = root;
  const base = path3.join(dataDir(), "snapshots");
  let dir = path3.join(base, workspaceKey(root));
  const matches = [];
  if (existsSync2(base)) {
    for (const entry of readdirSync(base)) {
      const candidate = path3.join(base, entry);
      const meta = path3.join(candidate, "workspace.json");
      if (!existsSync2(meta)) continue;
      try {
        const saved = JSON.parse(readFileSync(meta, "utf8"));
        if (typeof saved.root === "string" && existsSync2(saved.root) && realpathSync2(saved.root) === root) matches.push({ dir: candidate, root: saved.root });
      } catch {
      }
    }
  }
  if (matches.length > 1) throw new Error(`multiple snapshot stores resolve to ${root}; reconcile histories before writing`);
  if (matches.length === 1) {
    dir = matches[0].dir;
    ledgerRoot = matches[0].root;
  }
  return {
    // Existing node.file paths are relative to this persisted spelling.
    root: ledgerRoot,
    dir,
    ledgerFile: path3.join(dir, "ledger.jsonl"),
    stateFile: path3.join(dir, "state.json"),
    blobsDir: path3.join(dir, "blobs")
  };
}
function getBlob(store, id) {
  const target = path3.join(store.blobsDir, `${id}.gz`);
  if (!existsSync2(target)) return null;
  try {
    const bytes = gunzipSync(readFileSync(target));
    return createHash("sha256").update(bytes).digest("hex") === id ? bytes : null;
  } catch {
    return null;
  }
}
function readLedgerTail(store, max = 2e3) {
  return ledgerView(store).records.slice(-max);
}
var ledgerViews = /* @__PURE__ */ new Map();
function ledgerFingerprint(store) {
  return [store.ledgerFile, path3.join(store.dir, "workspace.json")].map((file) => {
    const stat = statSync2(file, { bigint: true, throwIfNoEntry: false });
    return stat ? `${stat.dev}:${stat.ino}:${stat.size}:${stat.mtimeNs}:${stat.ctimeNs}` : "absent";
  }).join("|");
}
function applyState(state, batch) {
  for (const node of batch.nodes) {
    if (node.after !== null) state.files[node.file] = { hash: node.after, blob: node.after, batch: batch.id };
    else if (node.op === "delete") delete state.files[node.file];
  }
}
function freezeRecord(value) {
  if (value && typeof value === "object") {
    Object.values(value).forEach(freezeRecord);
    Object.freeze(value);
  }
  return value;
}
function validateRecord(rec, previousId, line) {
  if (!rec || rec.t !== "b" || !Number.isSafeInteger(rec.id) || rec.id !== previousId + 1 || !Number.isFinite(rec.ts) || !["edit", "rollback", "external", "project"].includes(rec.kind) || typeof rec.reason !== "string" || typeof rec.actor !== "string" || !Array.isArray(rec.nodes) || rec.attribution !== void 0 && (!rec.attribution || typeof rec.attribution !== "object" || Array.isArray(rec.attribution) || typeof rec.attribution.projectId !== "string" || !rec.attribution.projectId.trim() || rec.attribution.taskId !== void 0 && (typeof rec.attribution.taskId !== "string" || !rec.attribution.taskId.trim()) || Object.keys(rec.attribution).some((key) => !["projectId", "taskId"].includes(key))) || rec.operation !== void 0 && (!rec.operation || typeof rec.operation.id !== "string" || !/^[A-Za-z0-9][A-Za-z0-9_.:-]{0,79}$/.test(rec.operation.id) || typeof rec.operation.digest !== "string" || !/^[a-f0-9]{64}$/.test(rec.operation.digest)) || rec.nodes.some((node) => !node || typeof node.file !== "string" || !["update", "create", "delete", "external"].includes(node.op) || ![node.before, node.after].every((hash) => hash === null || typeof hash === "string" && /^[a-f0-9]{64}$/.test(hash)) || !Number.isSafeInteger(node.bytes) || node.bytes < 0 || !["LF", "CRLF", "CR"].includes(node.eol) || typeof node.bom !== "boolean") || rec.kind === "project" && rec.nodes.length !== 0) {
    throw new Error(`invalid ledger record at line ${line}; history preserved, writing refused`);
  }
}
function decodeLedger(store, text) {
  const lines = text.split("\n");
  const out = [];
  const meta = path3.join(store.dir, "workspace.json");
  let strict = existsSync2(meta) && JSON.parse(readFileSync(meta, "utf8")).projectLedger === true;
  let torn = false;
  for (let i = 0; i < lines.length; i++) {
    if (!lines[i].trim()) continue;
    let value;
    try {
      value = JSON.parse(lines[i]);
    } catch {
      if (i !== lines.length - 1 || text.endsWith("\n")) throw new Error(`corrupt ledger line ${i + 1}; history preserved, writing refused`);
      torn = true;
      continue;
    }
    const rec = value;
    validateRecord(rec, out.at(-1)?.id ?? 0, i + 1);
    strict ||= rec.kind === "project";
    out.push(freezeRecord(rec));
  }
  if (strict && torn) throw new Error("corrupt project ledger tail; project state unavailable, writing refused");
  return { records: out, tail: torn ? "torn" : text && !text.endsWith("\n") ? "unterminated" : "clean" };
}
function recoverAppend(store) {
  const intentFile = path3.join(store.dir, "ledger-append.json");
  if (!existsSync2(intentFile)) return;
  if (isSymbolicLink(intentFile) || isSymbolicLink(store.ledgerFile)) throw new Error("ledger append recovery refuses symbolic links");
  const intent = JSON.parse(readFileSync(intentFile, "utf8"));
  if (!intent || intent.version !== 1 || !Number.isSafeInteger(intent.offset) || intent.offset < 0 || typeof intent.prefixHash !== "string" || !/^[a-f0-9]{64}$/.test(intent.prefixHash) || typeof intent.line !== "string" || !intent.line.endsWith("\n") || intent.line.slice(0, -1).includes("\n")) {
    throw new Error("invalid ledger append intent; history preserved, writing refused");
  }
  const raw = existsSync2(store.ledgerFile) ? readFileSync(store.ledgerFile) : Buffer.alloc(0);
  const prefix = raw.subarray(0, intent.offset);
  const suffix = raw.subarray(intent.offset);
  const proposed = Buffer.from(intent.line);
  if (raw.length < intent.offset || createHash("sha256").update(prefix).digest("hex") !== intent.prefixHash || suffix.length > proposed.length || !suffix.equals(proposed.subarray(0, suffix.length))) {
    throw new Error("ledger append recovery bytes do not match intent; history preserved, writing refused");
  }
  const previous = decodeLedger(store, prefix.toString("utf8"));
  if (previous.tail !== "clean") throw new Error("ledger append recovery requires a complete valid prefix");
  validateRecord(JSON.parse(intent.line), previous.records.at(-1)?.id ?? 0, previous.records.length + 1);
  if (suffix.length < proposed.length && suffix.length > 0) {
    atomicWrite(path3.join(store.dir, `torn-ledger-${randomUUID()}.jsonl`), raw);
    const fd = openSync2(store.ledgerFile, "r+");
    try {
      ftruncateSync(fd, intent.offset);
      fsyncSync(fd);
    } finally {
      closeSync2(fd);
    }
  } else if (suffix.length === proposed.length) {
    const fd = openSync2(store.ledgerFile, "r+");
    try {
      fsyncSync(fd);
    } finally {
      closeSync2(fd);
    }
  }
  rmSync(intentFile);
  ledgerViews.delete(store.ledgerFile);
}
function ledgerView(store) {
  recoverAppend(store);
  const fingerprint = ledgerFingerprint(store);
  const cached = ledgerViews.get(store.ledgerFile);
  if (cached?.fingerprint === fingerprint) return cached;
  const raw = existsSync2(store.ledgerFile) ? readFileSync(store.ledgerFile) : Buffer.alloc(0);
  const decoded = decodeLedger(store, raw.toString("utf8"));
  if (ledgerFingerprint(store) !== fingerprint) throw new Error("ledger changed while validating; retry with stable history");
  const view = { fingerprint, ...decoded, state: { files: /* @__PURE__ */ Object.create(null) }, digest: createHash("sha256").update(raw) };
  decoded.records.forEach((batch) => applyState(view.state, batch));
  ledgerViews.set(store.ledgerFile, view);
  if (ledgerViews.size > 4) ledgerViews.delete(ledgerViews.keys().next().value);
  return view;
}

// src/output-budget.ts
var OUTPUT_PAGE_BYTES = 12 * 1024;
var OUTPUT_CONTENT_BYTES = 8 * 1024;
var OUTPUT_ITEM_BYTES = 8 * 1024;

// src/history.ts
function snapshot(store, hash) {
  if (hash === null) return null;
  const bytes = getBlob(store, hash);
  if (!bytes) throw new Error(`snapshot missing or corrupt: ${hash}`);
  return bytes;
}

// src/presentation.ts
function decode(bytes) {
  if (bytes === null) return null;
  if (bytes.includes(0)) throw new Error("binary diff");
  return new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes);
}
async function freezePresentation(name2, args, value, exec, provider, events = {}) {
  if (!["ff_edit", "ff_rollback", "ff_file"].includes(name2)) return;
  const id = Number(value.newBatch ?? value.batch);
  if (!Number.isSafeInteger(id) || id < 1) return;
  let root = workdirOf(exec);
  if (typeof value.workspace === "string") root = value.workspace;
  const store = storeFor(root);
  const batch = readLedgerTail(store, Number.MAX_SAFE_INTEGER).find((batch2) => batch2.id === id);
  if (!batch) return;
  const result = { diffs: [], batch: id, omitted: 0 };
  let remaining = 256 * 1024;
  for (const node of batch.nodes) {
    const absolute = path4.resolve(store.root, node.file);
    const before = snapshot(store, node.before), after = snapshot(store, node.after);
    try {
      const size = (before?.length ?? 0) + (after?.length ?? 0);
      if (size > remaining) throw new Error("presentation byte cap");
      const oldText = decode(before), newText = decode(after) ?? "";
      result.diffs.push({ path: absolute, oldText, newText });
      remaining -= size;
    } catch {
      result.omitted++;
    }
    try {
      if (!provider?.stat || !events.emit) continue;
      const target = await provider.resolve(absolute, { cwd: root, signal: exec.signal });
      const state = await provider.stat(target, exec.signal);
      if (after === null && state === void 0) events.emit("fs/observed", target, { kind: "absent" }, exec);
      else if (state && after && createHash2("sha256").update(readFileSync2(absolute)).digest("hex") === node.after) {
        events.emit("fs/observed", target, { kind: "present", version: state.version }, exec);
      }
    } catch {
    }
  }
  return result;
}

// src/compaction-evidence.ts
var record = (value) => value !== null && typeof value === "object" && !Array.isArray(value) ? value : {};
var scalar = (value) => value === null || typeof value === "string" || typeof value === "boolean" || typeof value === "number" && Number.isFinite(value);
function pick(value, keys) {
  const source = record(value);
  return Object.fromEntries(keys.filter((key) => scalar(source[key])).map((key) => [key, source[key]]));
}
var IDENTITIES = [
  "id",
  "projectId",
  "taskId",
  "revision",
  "taskRevision",
  "owner",
  "status",
  "archived",
  "batch",
  "batchId",
  "node",
  "file",
  "workspace",
  "recorded",
  "effective",
  "applicable",
  "persisted",
  "provenance",
  "linked"
];
function identity(value) {
  const result = pick(value, IDENTITIES), coordination = record(value).coordination;
  if (coordination) result.coordination = pick(coordination, ["revision", "owner", "evidence"]);
  return result;
}
function compactionEvidence(tool, args, value, workspace) {
  if (!["ff_edit", "ff_file", "ff_history", "ff_rollback", "ff_project", "ff_trace"].includes(tool)) return;
  const source = record(value);
  if (source.error || source.ok === false) return;
  const action = typeof args.action === "string" ? args.action : tool === "ff_edit" ? "edit" : tool;
  const request = pick(args, [
    "action",
    "path",
    "destination",
    "projectId",
    "taskId",
    "operationId",
    "snapshotId",
    "ticket",
    "choice",
    "batch",
    "node",
    "detail",
    "receiptRef",
    "reportId",
    "sourceSymbol",
    "taskAction",
    "nextTaskId"
  ]);
  const result = pick(source, [
    "status",
    "ok",
    "batch",
    "newBatch",
    "revertedBatch",
    "hash",
    "applied",
    "skipped",
    "dryRun",
    "receiptComplete",
    "receiptRef",
    "operationReceiptRef",
    "ticket",
    "snapshotId",
    "resultId",
    "resultComplete"
  ]);
  for (const key of ["operation", "taskContext", "verification", "archived", "check", "audit", "beforeEvidence", "evaluation", "snapshot", "capture"]) {
    if (!source[key]) continue;
    result[key] = { ...identity(source[key]), ...pick(source[key], [
      "state",
      "reason",
      "snapshotId",
      "verified",
      "resultId",
      "resultComplete",
      "exitCode",
      "returned",
      "replayed",
      "strength",
      "complete",
      "stale"
    ]) };
    const archived = record(source[key]).verification;
    if (archived) result[key].verification = identity(archived);
    const checks = record(source[key]).checks;
    if (Array.isArray(checks)) result[key].checks = checks.map(identity);
    const batches = record(source[key]).batches;
    if (Array.isArray(batches)) result[key].batches = batches.filter(scalar);
  }
  if (Array.isArray(source.files)) result.files = source.files.filter((item) => typeof item === "string");
  if (Array.isArray(source.items)) result.items = source.items.map((item) => {
    const row = identity(item), checks = record(item).checks;
    if (Array.isArray(checks)) row.checks = checks.map(identity);
    return row;
  });
  const payload = record(source.payload);
  if (Object.keys(payload).length) {
    const projected = pick(payload, ["projectId", "taskId", "reportId", "deletedTaskId", "receiptComplete", "available"]);
    for (const key of ["project", "task", "nextTask", "report", "link"]) if (payload[key]) projected[key] = identity(payload[key]);
    for (const key of ["tasks", "projects", "reports"]) if (Array.isArray(payload[key])) projected[key] = payload[key].map(identity);
    result.payload = projected;
  }
  for (const key of ["page", "diff", "read"]) {
    if (source[key]) result[key] = pick(source[key], ["complete", "snapshot", "snapshotId", "total", "returned"]);
  }
  if (Object.keys(payload).length) result.payloadPage = pick(payload, ["complete", "total", "returned"]);
  const batch = source.newBatch ?? source.batch;
  const mutation = tool === "ff_edit" && action === "edit" || tool === "ff_file" && ["create", "remove", "move", "copy_code", "move_code"].includes(action) || tool === "ff_rollback";
  return {
    version: 1,
    tool,
    workspace,
    action,
    request,
    result,
    committed: mutation && Number.isSafeInteger(batch) && Number(batch) > 0 && source.dryRun !== true
  };
}

// src/host.ts
var FORGE_DEFINITION_TAG = "dshForgeName";
function assertJson(value) {
  if (value === null || typeof value === "string" || typeof value === "boolean") return;
  if (typeof value === "number" && Number.isFinite(value)) return;
  if (Array.isArray(value)) {
    value.forEach(assertJson);
    return;
  }
  if (typeof value === "object") {
    Object.values(value).forEach(assertJson);
    return;
  }
  throw new TypeError("forge returned a non-JSON value");
}
function defineForgeTool(factory, guard, integration) {
  const compile = defineTool;
  const sourceSchema = factory.output.schema;
  const outputSchema = { ...sourceSchema, properties: {
    ...sourceSchema.properties,
    workspace: { type: "string" }
  } };
  const presentations = /* @__PURE__ */ new WeakMap();
  const evidence = /* @__PURE__ */ new WeakMap();
  const coordinate = (value) => JSON.stringify([value.workspace ?? null, value.newBatch ?? value.batch]);
  const definition = compile({
    name: factory.name,
    description: factory.description,
    parameters: factory.parameters,
    isConcurrencySafe: () => factory.isConcurrencySafe(),
    output: { schema: outputSchema, render: (args, value) => factory.output.render(args, value) },
    async execute(input, exec) {
      const args = cleanArgs(input, factory.hygiene);
      const guarded = guard ? await guard(exec, args, factory.name) : exec;
      const value = await factory.execute(args, guarded, exec);
      if (typeof value === "object" && value !== null && "error" in value && typeof value.error === "string") {
        throw new Error(value.error);
      }
      assertJson(value);
      const resultEvidence = compactionEvidence(
        factory.name,
        args,
        value,
        typeof value?.workspace === "string" ? value.workspace : factory.name === "ff_project" && typeof args.workspace === "string" ? args.workspace : workdirOf(guarded)
      );
      let presentation;
      try {
        presentation = await freezePresentation(factory.name, args, value, guarded ?? {}, integration?.fs, integration?.events);
      } catch {
      }
      if (presentation || resultEvidence) {
        const result = { ...value, workspace: value.workspace ?? workdirOf(guarded) };
        if (resultEvidence) {
          result.workspace = resultEvidence.workspace;
          const entries = evidence.get(input) ?? /* @__PURE__ */ new Map();
          entries.set(JSON.stringify(result), resultEvidence);
          evidence.set(input, entries);
        }
        if (presentation) {
          const entries = presentations.get(input) ?? /* @__PURE__ */ new Map();
          entries.set(coordinate(result), presentation);
          presentations.set(input, entries);
        }
        return result;
      }
      return value;
    }
  });
  definition[FORGE_DEFINITION_TAG] = factory.name;
  definition.output.presentationMeta = (args, value) => {
    if (typeof args !== "object" || args === null || typeof value !== "object" || value === null || Array.isArray(value)) return null;
    const presentation = presentations.get(args)?.get(coordinate(value));
    const forgeEvidence = evidence.get(args)?.get(JSON.stringify(value));
    return presentation || forgeEvidence ? { ...presentation, ...forgeEvidence ? { forgeEvidence } : {} } : null;
  };
  definition.presentResult = (_args, result) => {
    const meta = result.meta;
    if (result.isError || !meta || typeof meta !== "object" || Array.isArray(meta) || !Array.isArray(meta.diffs) || meta.diffs.length === 0) return;
    return {
      card: "diff",
      title: `Forge batch #${meta.batch}${meta.omitted ? ` (${meta.omitted} files omitted; use ff_history)` : ""}`,
      diffs: meta.diffs
    };
  };
  return definition;
}

// src/execution.ts
import path5 from "node:path";
function createExecutionGuard(hostProvider, events = {}, hostPolicy) {
  return async (exec, args, tool) => {
    exec?.signal?.throwIfAborted();
    const provider = exec?.agent?.ctx ? exec.agent.ctx.get("fs") : hostProvider;
    const policyService = exec?.agent?.ctx ? exec.agent.ctx.get("sandboxPolicy") : hostPolicy;
    if (!provider) throw new Error("forge host requires the DSH filesystem service");
    if (typeof provider.resolve !== "function" || typeof provider.processPath !== "function" || typeof provider.processPathFromHostPath !== "function") {
      throw new Error("forge requires a shared-local DSH filesystem provider with native path mapping");
    }
    const cwd = path5.resolve(workdirOf(exec));
    const policy = provider.sandboxMode === void 0 ? void 0 : policyService?.resolve({ session: exec?.agent?.session });
    const authorizeNativePaths = async (files) => {
      for (const file of files) {
        exec?.signal?.throwIfAborted();
        const absolute = path5.resolve(file);
        const mapped = provider.processPathFromHostPath(absolute);
        const target = await provider.resolve(absolute, { cwd, signal: exec?.signal });
        if (!mapped || canonicalTarget(path5.resolve(mapped)) !== canonicalTarget(absolute) || canonicalTarget(path5.resolve(provider.processPath(target))) !== canonicalTarget(absolute)) {
          throw new Error("forge native target is not shared with this DSH execution world; use provider-backed DSH file tools");
        }
      }
    };
    await authorizeNativePaths([cwd]);
    for (const key of ["path", "destination", "root"]) {
      if (typeof args[key] !== "string" || !String(args[key]).trim()) continue;
      const raw = tool === "ff_read" && key === "path" ? String(args[key]).split("#")[0] : String(args[key]);
      const wildcard = raw.search(/[?*{[]/);
      const prefix = wildcard < 0 ? raw : raw.slice(0, wildcard).replace(/[^\\/]*$/, "") || ".";
      await authorizeNativePaths([path5.resolve(cwd, prefix)]);
    }
    const prepareNativeWrite = async (files) => {
      await authorizeNativePaths(files);
      for (const file of [...new Set(files)]) {
        exec?.signal?.throwIfAborted();
        const target = await provider.resolve(file, { cwd, signal: exec?.signal });
        if (provider.sandboxMode !== void 0) {
          if (!policy || !provider.checkedTarget) throw new Error("forge requires the DSH sandbox policy and canonical mutation fence for this provider");
          const checked = await provider.checkedTarget(target, policy);
          if (canonicalTarget(provider.processPath(checked)) !== canonicalTarget(file)) throw new Error("DSH sandbox target changed while preparing the write");
        }
        if (!events.waterfall) continue;
        if (!provider.stat) throw new Error("DSH write-intent requires provider.stat");
        const intent = await events.waterfall("fs/write-intent", target, exec, () => void 0);
        if (intent === void 0) continue;
        const state = await provider.stat(target, exec?.signal);
        const guard = intent;
        if (guard.kind === "createIfAbsent" ? state !== void 0 : guard.kind === "replaceIfVersion" ? !state || state.version !== guard.version : true) {
          throw new Error(`DSH write-intent refused ${file}; read the current file through DSH/forge before editing`);
        }
      }
    };
    const withNativeWrite2 = async (files, operation) => {
      await authorizeNativePaths(files);
      if (provider.sandboxMode !== void 0 && !provider.withLock) throw new Error("forge requires the DSH shared-local provider transaction lock");
      const targets = await Promise.all(files.map((file) => provider.resolve(file, { cwd, signal: exec?.signal })));
      const keys = [...new Set(targets.map((target) => target.targetKey))].sort((a, b) => String(a).localeCompare(String(b)));
      const lock = async (index) => {
        if (index < keys.length && provider.withLock) return provider.withLock(keys[index], () => lock(index + 1));
        const current = await Promise.all(files.map((file) => provider.resolve(file, { cwd, signal: exec?.signal })));
        if (current.some((target, i) => target.targetKey !== targets[i].targetKey)) throw new Error("native target changed while waiting for the DSH provider lock");
        await prepareNativeWrite(files);
        exec?.signal?.throwIfAborted();
        return operation();
      };
      return lock(0);
    };
    const beginNativeRead = async (file) => {
      await authorizeNativePaths([file]);
      const target = await provider.resolve(file, { cwd, signal: exec?.signal });
      const before = await provider.stat?.(target, exec?.signal);
      const finish = async () => {
        exec?.signal?.throwIfAborted();
        if (!provider.stat || !events.emit) return;
        const current = await provider.resolve(file, { cwd, signal: exec?.signal });
        if (current.targetKey !== target.targetKey) return;
        const after = await provider.stat(current, exec?.signal);
        if (before && after && before.version === after.version) events.emit("fs/observed", target, { kind: "present", version: after.version }, exec);
        else if (!before && !after) events.emit("fs/observed", target, { kind: "absent" }, exec);
      };
      return { path: provider.processPath(target), finish };
    };
    return { ...exec, authorizeNativePaths, prepareNativeWrite, withNativeWrite: withNativeWrite2, beginNativeRead };
  };
}

// src-ng/sidecar.ts
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { existsSync as existsSync3 } from "node:fs";
import path6 from "node:path";
var BOOT_TIMEOUT_MS = 3e4;
var CALL_TIMEOUT_MS = 12e4;
var Sidecar = class {
  constructor(binaryPath) {
    this.binaryPath = binaryPath;
  }
  child;
  nextId = 1;
  pending = /* @__PURE__ */ new Map();
  starting;
  /** Set by the first failed boot; retries are pointless until the config changes. */
  fatal;
  static defaultBinary() {
    const candidates = [
      path6.join(process.env.DSH_FORGE_NG_SIDECAR ?? "", "dsh_forge_indexer.exe"),
      path6.resolve(import.meta.dirname ?? ".", "../rust_indexer/target/release/dsh_forge_indexer.exe"),
      path6.resolve(import.meta.dirname ?? ".", "../rust_indexer/target/debug/dsh_forge_indexer.exe")
    ];
    for (const candidate of candidates) {
      if (candidate !== "dsh_forge_indexer.exe" && existsSync3(candidate)) return candidate;
    }
    return candidates[1];
  }
  /** Raw request. Resolves with the sidecar's response, error payloads included. */
  async call(request, signal) {
    if (this.fatal) throw new Error(`forge-core unavailable: ${this.fatal}`);
    await this.ensureStarted();
    const child = this.child;
    const id = this.nextId++;
    const response = new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`forge-core ${request.method} timed out after ${CALL_TIMEOUT_MS}ms`));
      }, CALL_TIMEOUT_MS);
      this.pending.set(id, { resolve, reject, timer });
    });
    const onAbort = () => {
      const entry = this.pending.get(id);
      if (entry) {
        clearTimeout(entry.timer);
        this.pending.delete(id);
        entry.reject(new Error("forge-core call aborted"));
      }
    };
    signal?.addEventListener("abort", onAbort, { once: true });
    try {
      child.stdin.write(JSON.stringify({ ...request, id }) + "\n");
    } catch (error) {
      this.pending.delete(id);
      this.dropChild();
      throw error;
    }
    try {
      return await response;
    } finally {
      signal?.removeEventListener("abort", onAbort);
    }
  }
  /** Convenience wrapper: calls that expect a value reject on error payloads. */
  async run(request, signal) {
    const response = await this.call(request, signal);
    if (response.error) throw new SidecarCallError(response.error);
    return { rendered: response.rendered ?? "", value: response.value ?? {} };
  }
  async ping() {
    try {
      await this.ensureStarted();
      return true;
    } catch {
      return false;
    }
  }
  dispose() {
    this.fatal = "disposed";
    this.dropChild();
  }
  async ensureStarted() {
    if (this.child !== void 0) return;
    this.starting ??= this.start().catch((error) => {
      this.starting = void 0;
      throw error;
    });
    return this.starting;
  }
  start() {
    if (!existsSync3(this.binaryPath)) {
      this.fatal = `binary missing at ${this.binaryPath} \u2014 build with: cargo build --release (in rust_indexer/)`;
      return Promise.reject(new Error(this.fatal));
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.dropChild();
        reject(new Error(`forge-core did not answer ping within ${BOOT_TIMEOUT_MS}ms`));
      }, BOOT_TIMEOUT_MS);
      const child = spawn(this.binaryPath, [], { stdio: ["pipe", "pipe", "pipe"], windowsHide: true });
      this.child = child;
      child.on("error", (error) => {
        clearTimeout(timer);
        this.dropChild();
        reject(error);
      });
      child.stderr.on("data", (chunk) => process.env.DSH_FORGE_NG_DEBUG && process.stderr.write(`[forge-core] ${chunk}`));
      createInterface({ input: child.stdout }).on("line", (line) => this.onLine(line));
      this.call({ method: "ping" }).then(() => {
        clearTimeout(timer);
        resolve();
      }).catch((error) => {
        clearTimeout(timer);
        this.dropChild();
        reject(error);
      });
    });
  }
  onLine(line) {
    if (line.trim() === "") return;
    let response;
    try {
      response = JSON.parse(line);
    } catch {
      return;
    }
    const entry = this.pending.get(response.id ?? -1);
    if (!entry) return;
    clearTimeout(entry.timer);
    this.pending.delete(response.id);
    entry.resolve(response);
  }
  dropChild() {
    const child = this.child;
    this.child = void 0;
    if (child === void 0) return;
    for (const [, entry] of this.pending) {
      clearTimeout(entry.timer);
      entry.reject(new Error("forge-core restarted; retry the call"));
    }
    this.pending.clear();
    try {
      child.stdin.end();
    } catch {
    }
    try {
      child.kill();
    } catch {
    }
  }
};
var SidecarCallError = class extends Error {
  constructor(detail) {
    super(`${detail.code}: ${detail.message}${detail.recover ? ` \u2014 ${detail.recover}` : ""}`);
    this.detail = detail;
  }
};

// src-ng/tools.ts
var renderedByValue = /* @__PURE__ */ new WeakMap();
function sidecarText(rendered) {
  return [{ type: "text", text: rendered }];
}
function withRendered(rendered, value) {
  renderedByValue.set(value, rendered);
  return value;
}
function renderStored(_args, value) {
  return sidecarText(renderedByValue.get(value) ?? JSON.stringify(value));
}
function failure(error) {
  return { error };
}
var LIMIT = { default: 100, max: 500 };
var SEARCH_PARAMETERS = {
  what: { type: "string", required: true, enum: ["name", "path", "content"], description: "name: fuzzy filename (typos tolerated); path: glob pattern relative to path root; content: text search." },
  pattern: { type: "string", description: 'name/path: the query or glob ("!" prefix excludes, in path mode). content: the text to find.' },
  patterns: { type: "array", items: { type: "string" }, description: "content only: 2-16 literals OR-matched in one pass. Excludes pattern." },
  mode: { type: "string", enum: ["fuzzy", "plain", "regex"], description: "content only: default fuzzy for a word; plain literal; regex case-sensitive unless (?i)." },
  path: { type: "string", description: "Root directory or file; absolute or workspace-relative, default workspace." },
  glob: { type: "array", items: { type: "string" }, description: 'Relative-path glob filter; "!" excludes. Applies after path.' },
  beforeContext: { type: "integer", description: "content: lines before each hit, 0-20; default 0." },
  afterContext: { type: "integer", description: "content: lines after each hit, 0-20; default 0." },
  outputMode: { type: "string", enum: ["content", "files_with_matches", "count", "summary"], description: "content (default) returns lines; the others answer the whole tree." },
  limit: { type: "integer", description: `Hits per page (default ${LIMIT.default}, max ${LIMIT.max}); pages also stop at 32 KiB rendered.` },
  cursor: { type: "string", description: "Previous nextCursor; keep all other arguments unchanged." }
};
var SEARCH_ITEM_SCHEMA = {
  type: "object",
  additionalProperties: false,
  properties: {
    path: { type: "string", required: true },
    line: { type: "integer" },
    col: { type: "integer" },
    text: { type: "string" },
    score: { type: "number" },
    frecency: { type: "number" },
    context: { type: "array", items: { type: "object", additionalProperties: true } }
  }
};
function createSearchTool(sidecar, _execProps) {
  return {
    name: "forge_search",
    description: "Search the workspace: fuzzy file names (what=name, typo-tolerant), path patterns (what=path, glob syntax), or contents (what=content: fuzzy/plain/regex, 2-16 literal OR via patterns). Pages stop at 32 KiB rendered; paginate with cursor. Empty pages explain what the disk holds.",
    parameters: SEARCH_PARAMETERS,
    output: {
      schema: {
        type: "object",
        additionalProperties: false,
        properties: {
          items: { type: "array", required: true, items: SEARCH_ITEM_SCHEMA },
          totalMatched: { type: "integer", required: true },
          filesMatched: { type: "integer" },
          outputMode: { type: "string" },
          files: { type: "array", items: { type: "string" } },
          counts: { type: "array", items: { type: "object", additionalProperties: true } },
          nextCursor: { type: "string" },
          notes: { type: "array", items: { type: "string" } }
        }
      },
      render: renderStored
    },
    isConcurrencySafe: () => true,
    async execute(args, exec) {
      try {
        const { rendered, value } = await sidecar.run({
          method: "search",
          what: args.what,
          pattern: args.pattern ?? "",
          ...args.patterns !== void 0 ? { patterns: args.patterns } : {},
          ...args.mode !== void 0 ? { mode: args.mode } : {},
          root: workdirOf(exec),
          ...args.path !== void 0 ? { rel: args.path } : {},
          ...args.glob !== void 0 ? { globs: args.glob } : {},
          ...args.beforeContext !== void 0 ? { before: args.beforeContext } : {},
          ...args.afterContext !== void 0 ? { after: args.afterContext } : {},
          ...args.outputMode !== void 0 ? { outputMode: args.outputMode } : {},
          ...args.limit !== void 0 ? { limit: args.limit } : {},
          ...args.cursor !== void 0 ? { cursor: args.cursor } : {}
        }, exec?.signal);
        return withRendered(rendered, value);
      } catch (error) {
        return failure(callErrorMessage(error));
      }
    }
  };
}
var READ_PARAMETERS = {
  path: { type: "string", description: "Single file, absolute or workspace-relative; `<file>#<Symbol>` reads that definition. Literal, including #." },
  symbol: { type: "string", description: "With path: exact qualified symbol, including its leading comment. Excludes offset/limit." },
  offset: { type: "integer", description: "First line, 1-based; default 1. Also the continuation from an incomplete page." },
  limit: { type: "integer", description: "Maximum lines; default and maximum 2000." },
  files: { type: "array", description: "1-20 selections instead of path: [{path, symbol?, startLine?, endLine?}]. Shared 32 KiB page.", items: { type: "object", additionalProperties: false, properties: {
    path: { type: "string", required: true },
    symbol: { type: "string" },
    startLine: { type: "integer" },
    endLine: { type: "integer" }
  } } },
  cursor: { type: "string", description: "Continue the same batch snapshot, alone." }
};
var READ_ITEM_SCHEMA = {
  type: "object",
  additionalProperties: false,
  properties: {
    path: { type: "string", required: true },
    revision: { type: "string", required: true },
    startLine: { type: "integer", required: true },
    endLine: { type: "integer", required: true },
    total: { type: "integer", required: true },
    complete: { type: "boolean", required: true },
    capped: { type: "boolean" },
    symbol: { type: "string" },
    offset: { type: "integer" },
    end: { type: "integer" },
    text: { type: "string" }
  }
};
function createReadTool(sidecar, _execProps) {
  return {
    name: "forge_read",
    description: "Read source: path with optional offset/limit, path#Symbol for one definition, or files for 1-20 files in one call. Numbered lines; single-file pages up to 64 KiB. Every item carries revision for forge_edit CAS.",
    parameters: READ_PARAMETERS,
    output: {
      schema: {
        type: "object",
        additionalProperties: false,
        properties: {
          items: { type: "array", required: true, items: READ_ITEM_SCHEMA },
          complete: { type: "boolean", required: true },
          total: { type: "integer", required: true },
          snapshot: { type: "string" },
          nextCursor: { type: "string" },
          nextOffset: { type: "integer" },
          symbol: { type: "string" }
        }
      },
      render: renderStored
    },
    isConcurrencySafe: () => true,
    async execute(args, exec) {
      try {
        const { rendered, value } = await sidecar.run({
          method: "read",
          root: workdirOf(exec),
          ...args.path !== void 0 ? { path: args.path } : {},
          ...args.symbol !== void 0 ? { symbol: args.symbol } : {},
          ...args.offset !== void 0 ? { offset: args.offset } : {},
          ...args.limit !== void 0 ? { limit: args.limit } : {},
          ...args.files !== void 0 ? { files: args.files } : {},
          ...args.cursor !== void 0 ? { cursor: args.cursor } : {}
        }, exec?.signal);
        return withRendered(rendered, value);
      } catch (error) {
        return failure(callErrorMessage(error));
      }
    }
  };
}
var STEP_SCHEMA = {
  type: "object",
  additionalProperties: false,
  properties: {
    find: { type: "string", description: "Text to locate (whole lines unless match=literal)." },
    replaceWith: { type: "string", description: "Replacement; empty deletes the match." },
    start: { type: "integer", description: "First line, 1-based. With text replaces those lines; alone deletes; with after omitted." },
    end: { type: "integer", description: "Inclusive last line; default start." },
    after: { type: "integer", description: "Insert after this line instead; 0 = file start." },
    text: { type: "string", description: "New content for start/end or after." },
    expect: { type: "string", description: "Expected existing text; re-anchor within \xB120 lines when it moved." },
    inline: { type: "boolean", description: "Single-line find: match a substring." }
  }
};
var EDIT_PARAMETERS = {
  path: { type: "string", description: "File to edit; required unless files or ticket." },
  steps: { type: "array", items: STEP_SCHEMA, description: "1-50 edits to path in ONE call; the present fields pick the verb. All steps address the ORIGINAL snapshot; overlaps fail." },
  files: { type: "array", description: "1-10 files instead: [{path, steps:[...], revision?}]. One ledger batch.", items: { type: "object", additionalProperties: false, properties: {
    path: { type: "string", required: true },
    steps: { type: "array", required: true, items: STEP_SCHEMA },
    revision: { type: "string" }
  } } },
  match: { type: "string", enum: ["block", "literal"], description: "Default block (indentation tolerance); literal is exact substrings." },
  reason: { type: "string", description: "Why this change; recorded in the ledger. Required." },
  revision: { type: "string", description: "Optional CAS from forge_read; mismatch refuses the write." },
  receipt: { type: "string", enum: ["summary", "diff"], description: "Default summary; diff appends committed hunks." },
  sourceSymbol: { type: "string", description: "Exact qualified symbol to replace/delete or anchor an insert." },
  edit: { type: "string", enum: ["replace", "delete", "insert_before", "insert_after"], description: "Required with sourceSymbol." },
  content: { type: "string", description: "Required for symbol edit except delete." },
  ticket: { type: "string", description: "Ticket id from an ambiguous edit. Path-less resend with choice." },
  choice: { type: "string", description: 'Ticket only: one index, "2,3", or "all".' },
  revertOnSyntaxError: { type: "boolean", description: "Default false: reject syntax errors introduced into a clean file." }
};
function createEditTool(sidecar, _execProps) {
  return {
    name: "forge_edit",
    description: "Batch independent edits in ONE call: {path,steps:[...]} or files:[{path,steps}] for 1-10 files. Block matching tolerates indentation; expect re-anchors \xB120 lines; ambiguity writes nothing and returns a ticket. revision (from forge_read) makes the write content-bound.",
    parameters: EDIT_PARAMETERS,
    output: {
      schema: {
        type: "object",
        additionalProperties: false,
        properties: {
          status: { type: "string", required: true },
          batch: { type: "integer" },
          applied: { type: "integer" },
          skipped: { type: "integer" },
          files: { type: "array", items: { type: "object", additionalProperties: true } },
          ticket: { type: "string" },
          candidates: { type: "array", items: { type: "object", additionalProperties: true } },
          diff: { type: "object", additionalProperties: true },
          notes: { type: "array", items: { type: "string" } }
        }
      },
      render: renderStored
    },
    isConcurrencySafe: () => false,
    async execute(args, exec) {
      try {
        const { rendered, value } = await sidecar.run({
          method: "edit",
          root: workdirOf(exec),
          ...args.path !== void 0 ? { path: args.path } : {},
          ...args.steps !== void 0 ? { steps: args.steps } : {},
          ...args.files !== void 0 ? { files: args.files } : {},
          ...args.match !== void 0 ? { match: args.match } : {},
          ...args.reason !== void 0 ? { reason: args.reason } : {},
          ...args.revision !== void 0 ? { revision: args.revision } : {},
          ...args.receipt !== void 0 ? { receipt: args.receipt } : {},
          ...args.sourceSymbol !== void 0 ? { sourceSymbol: args.sourceSymbol } : {},
          ...args.edit !== void 0 ? { edit: args.edit } : {},
          ...args.content !== void 0 ? { content: args.content } : {},
          ...args.ticket !== void 0 ? { ticket: args.ticket } : {},
          ...args.choice !== void 0 ? { choice: args.choice } : {},
          ...args.revertOnSyntaxError !== void 0 ? { revertOnSyntaxError: args.revertOnSyntaxError } : {}
        }, exec?.signal);
        return withRendered(rendered, value);
      } catch (error) {
        return failure(callErrorMessage(error));
      }
    }
  };
}
var SYMBOLS_PARAMETERS = {
  view: { type: "string", required: true, enum: ["outline", "definitions", "references"], description: "outline: definitions in one file; definitions: locate a symbol across the workspace; references: usage candidates by evidence type." },
  path: { type: "string", description: "outline: one file. definitions/references: scope root, default workspace." },
  symbol: { type: "string", description: "definitions/references: symbol name, exact or qualified." },
  cursor: { type: "string", description: "Continue a paged result." }
};
function createSymbolsTool(sidecar, _execProps) {
  return {
    name: "forge_symbols",
    description: "Symbol layer: view=outline lists definitions of one file; view=definitions locates a symbol; view=references shows usage candidates (not rename-proof). 11 languages via tree-sitter.",
    parameters: SYMBOLS_PARAMETERS,
    output: {
      schema: {
        type: "object",
        additionalProperties: false,
        properties: {
          items: { type: "array", required: true, items: { type: "object", additionalProperties: true } },
          total: { type: "integer", required: true },
          nextCursor: { type: "string" },
          notes: { type: "array", items: { type: "string" } }
        }
      },
      render: renderStored
    },
    isConcurrencySafe: () => true,
    async execute(args, exec) {
      try {
        const { rendered, value } = await sidecar.run({
          method: "symbols",
          view: args.view,
          root: workdirOf(exec),
          ...args.path !== void 0 ? { path: args.path } : {},
          ...args.symbol !== void 0 ? { symbol: args.symbol } : {},
          ...args.cursor !== void 0 ? { cursor: args.cursor } : {}
        }, exec?.signal);
        return withRendered(rendered, value);
      } catch (error) {
        return failure(callErrorMessage(error));
      }
    }
  };
}
function callErrorMessage(error) {
  if (error instanceof SidecarCallError) return error.message;
  if (error instanceof Error) return error.message;
  return String(error);
}

// src-ng/discovery.ts
var GOVERN_PARAMETERS = {
  action: { type: "string", required: true, enum: ["discover", "history", "rollback", "trace", "project"], description: "discover: list pack capabilities and parameter summary. history: ledger query. rollback: restore a recorded batch. trace: dependency/impact views. project: private projects/tasks." },
  // history
  batch: { type: "integer", description: "history/rollback: ledger batch number." },
  pathContains: { type: "string", description: "history: list paths containing this substring." },
  latest: { type: "boolean", description: "rollback: restore the latest batch." },
  throughBatch: { type: "integer", description: "rollback: restore batches up to this number." },
  dryRun: { type: "boolean", description: "rollback: preview without writing." },
  // trace
  files: { type: "array", items: { type: "string" }, description: "trace: files to analyze." },
  view: { type: "string", enum: ["dependencies", "impact", "ipc", "exposes", "ffi"], description: "trace: evidence view; default dependencies." },
  // project
  project: { type: "string", description: "project: project id." },
  task: { type: "string", description: "project: task id." },
  title: { type: "string", description: "project: create title." }
};
var GOVERN_SCHEMA = {
  type: "object",
  additionalProperties: true,
  properties: {
    status: { type: "string" },
    action: { type: "string" },
    payload: { type: "object", additionalProperties: true },
    error: { type: "string" }
  }
};
function createGovernTool(sidecar) {
  return {
    name: "forge_govern",
    description: "Governance pack (pulled on demand): action=discover lists capabilities; history queries the edit ledger; rollback restores recorded batches; trace answers dependency/impact questions; project manages private tasks. Rarely needed \u2014 loaded by discovery.",
    parameters: GOVERN_PARAMETERS,
    output: { schema: GOVERN_SCHEMA, render: (_args, value) => [{ type: "text", text: value.rendered ?? JSON.stringify(value) }] },
    isConcurrencySafe: () => false,
    async execute(args, exec) {
      try {
        const { rendered, value } = await sidecar.run({
          method: args.action === "discover" ? "discover" : "govern",
          action: args.action,
          root: workdirOf(exec),
          ...args.batch !== void 0 ? { batch: args.batch } : {},
          ...args.pathContains !== void 0 ? { pathContains: args.pathContains } : {},
          ...args.latest !== void 0 ? { latest: args.latest } : {},
          ...args.throughBatch !== void 0 ? { throughBatch: args.throughBatch } : {},
          ...args.dryRun !== void 0 ? { dryRun: args.dryRun } : {},
          ...args.files !== void 0 ? { files: args.files } : {},
          ...args.view !== void 0 ? { view: args.view } : {},
          ...args.project !== void 0 ? { project: args.project } : {},
          ...args.task !== void 0 ? { task: args.task } : {},
          ...args.title !== void 0 ? { title: args.title } : {}
        }, exec?.signal);
        return { ...value, rendered };
      } catch (error) {
        return { status: "error", error: error instanceof SidecarCallError ? error.message : String(error) };
      }
    }
  };
}

// src-ng/config.ts
var Config = {
  sidecarPath: "string",
  governPack: "boolean",
  statusCommand: "boolean"
};
function resolveConfig(raw) {
  return {
    ...raw?.sidecarPath !== void 0 && raw.sidecarPath !== "" ? { sidecarPath: String(raw.sidecarPath) } : {},
    governPack: raw?.governPack === void 0 ? true : raw.governPack !== false,
    statusCommand: raw?.statusCommand === void 0 ? true : raw.statusCommand !== false
  };
}

// src-ng/guidance.ts
var NG_GUIDANCE_SECTION = "plugin:dsh-forge-ng";
var NG_GUIDANCE_ORDER = 130;
var NG_GUIDANCE = [
  "dsh-forge-ng tools:",
  "- Search: forge_search what=name (fuzzy filename), what=path (glob patterns), what=content (text; mode=plain for literal, mode=regex for Rust regex, patterns=[...] for 2-16 literal OR).",
  "- Read: forge_read path=<file> (offset=<line> continues an incomplete page); path=<file>#<Symbol> reads one definition; files=[{path,...}] batches 1-20 files.",
  "- Edit: forge_edit {path, steps:[{find,replaceWith},...]} batches 1-50 changes in ONE call; match=literal for exact substrings; files=[{path,steps}] edits several files in one batch; pass revision from forge_read to make the write content-bound.",
  "- Symbols: forge_symbols view=definitions locates; view=outline lists one file; references are candidates, not rename-proof.",
  "- Governance (history/rollback/trace/project) loads via forge_govern action=discover when needed.",
  "- Write-only file ops (create/move/remove) use forge_edit files or the built-in write."
].join("\n");

// src-ng/index.ts
var name = "dsh-forge-ng";
var inject = ["tools", "commands", "fs", "systemPrompt"];
function optionalService(host, name2) {
  return typeof host.get === "function" ? host.get(name2) : void 0;
}
async function* apply(ctx) {
  const rawConfig = ctx.config;
  const config = resolveConfig(rawConfig);
  const host = ctx;
  const sidecar = new Sidecar(config.sidecarPath ?? Sidecar.defaultBinary());
  yield () => sidecar.dispose();
  const guard = createExecutionGuard(host.fs, host, optionalService(host, "sandboxPolicy"));
  const registered = [];
  const register = (factory) => {
    const definition = defineForgeTool(factory, guard, { fs: host.fs, events: host });
    registered.push(definition);
    host.tools.register(definition);
  };
  register(createSearchTool(sidecar, { workdirOf: workdirOfCompat }));
  register(createReadTool(sidecar, { workdirOf: workdirOfCompat }));
  register(createEditTool(sidecar, { workdirOf: workdirOfCompat }));
  register(createSymbolsTool(sidecar, { workdirOf: workdirOfCompat }));
  if (config.governPack) register(createGovernTool(sidecar));
  yield () => {
    for (const definition of registered) {
    }
  };
  if (host.systemPrompt?.section) {
    const removeSection = host.systemPrompt.section({ name: NG_GUIDANCE_SECTION, order: NG_GUIDANCE_ORDER, text: NG_GUIDANCE });
    yield () => removeSection?.();
  } else {
    host.logger?.warn("dsh-forge-ng: systemPrompt service absent; guidance not registered");
  }
  if (config.statusCommand && host.commands) {
    host.commands.register(createNgStatusCommand(sidecar, registered.length));
  }
}
function workdirOfCompat(exec) {
  return exec?.agent?.session?.header?.cwd ?? process.cwd();
}
function createNgStatusCommand(sidecar, toolCount) {
  return {
    name: "forge-ng-status",
    description: "\u67E5\u770B dsh-forge-ng \u5F15\u64CE\u72B6\u6001\uFF08sidecar \u8FDE\u901A\u6027\u3001\u5E38\u9A7B\u5DE5\u5177\u9762\uFF09\u3002",
    input: { hint: "" },
    async handler() {
      const alive = await sidecar.ping();
      const lines = [
        `dsh-forge-ng ${alive ? "sidecar: connected" : "sidecar: UNAVAILABLE\uFF08\u68C0\u67E5 rust_indexer/target/release \u6784\u5EFA\uFF09"}`,
        `\u5E38\u9A7B\u5DE5\u5177\uFF1A${toolCount}\uFF08forge_search / forge_read / forge_edit / forge_symbols${toolCount > 4 ? " + forge_govern" : ""}\uFF09`,
        "\u534F\u8BAE\uFF1Aforge-core v2\uFF08docs/ng-rewrite-spec.md \xA72\uFF09"
      ];
      return { text: lines.join("\n") };
    }
  };
}
export {
  Config,
  apply,
  inject,
  name
};
//# sourceMappingURL=index.js.map

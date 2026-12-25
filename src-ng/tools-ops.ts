/**
 * forge_ops({ cmd }): short write, governance, and AST batch rewrite commands
 * parsed and validated in Rust (`opsPlan` -> host locks -> `opsCommit`).
 */
import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import type { ForgeExec } from './exec.ts'
import type { Sidecar } from '../src/sidecar.ts'
import { runOpsRequest } from './requests.ts'
import type { DshLedgerServices } from './ledger-origin.ts'

const renderedByValue = new WeakMap<object, string>()

const OPS_EXAMPLE = 'commit(capsuleId="...", reason="...")'

const OPS_OUTPUT_SCHEMA = {
  type: 'object',
  additionalProperties: true,
  properties: {
    status: { type: 'string', required: true },
  },
} as const

export function createOpsTool(sidecar: Sidecar, ledgerServices?: DshLedgerServices) {
  return {
    name: 'forge_ops',
    description: 'Short write/governance/rewrite commands: resolve(ticket,choice), commit(capsuleId,reason), move/copy/remove(path,...,revision,reason), replace(path,pattern,replacement,...), rollback(target,reason,mode,planRevision), recover(), rewrite(from=..., ...).',
    parameters: {
      cmd: {
        type: 'string',
        required: true,
        description: `One short command. Examples: ${OPS_EXAMPLE}; resolve("t1","0"); move("a.ts","b.ts",revision="r1",reason="rename"); replace("src","old","new",glob=["*.ts"],reason="rename"); rollback("latest",reason="undo",mode="preview"); rewrite(from='unitCallers("a.ts#fn")',appendArg="3",reason="add arg"); recover().`,
      },
    } satisfies ParameterSchemaSpec,
    argumentHelp: [
      `forge_ops takes one short command in cmd. ${OPS_EXAMPLE}.`,
      'Ticket/capsule: resolve(ticket="...", choice="0"|"all"); commit(capsuleId="...", reason="...").',
      'Files: move|copy("a.ts","b.ts",revision="...",reason="..."); remove("a.ts",revision="...",reason="..."); replace("src","old","new",glob=["*.ts"],reason="...").',
      'AST/batch rewrite: rewrite(from=\'unit("a.ts#fn")\', node="return:0", replace="x + 1", reason="fix") or rewrite("a.ts", target="old", replace="new", reason="fix"); omit reason to stage a capsule.',
      'Rollback/recover: rollback(target="latest"|"batch:N"|"through:N", reason="...", mode="preview"|"apply", planRevision="..."); recover().',
    ].join(' '),
    output: {
      schema: OPS_OUTPUT_SCHEMA,
      render: (_args: unknown, value: Record<string, unknown>) =>
        [{ type: 'text' as const, text: renderedByValue.get(value) ?? JSON.stringify(value) }],
    },
    isConcurrencySafe: () => false,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        if (typeof args.cmd !== 'string' || !args.cmd.trim()) {
          throw new Error(`EPARAM: cmd is required. Example: ${OPS_EXAMPLE}`)
        }
        const { rendered, value } = await runOpsRequest(sidecar, args.cmd, exec, ledgerServices)
        renderedByValue.set(value, rendered)
        return value
      } catch (error) {
        return { status: 'error', error: error instanceof Error ? error.message : String(error) }
      }
    },
  } as const
}

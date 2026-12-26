/**
 * forge_ops({ cmd }): short write, governance, and AST batch rewrite commands
 * parsed and validated in Rust (`opsPlan` -> host locks -> `opsCommit`).
 */
import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import * as dsl from './dsl.generated.ts'
import type { ForgeExec } from './exec.ts'
import type { Sidecar } from './sidecar.ts'
import { runOpsRequest } from './requests.ts'
import type { DshLedgerServices } from './ledger-origin.ts'

const renderedByValue = new WeakMap<object, string>()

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
    description: `Short write/governance/rewrite commands: ${dsl.commands}. Move, copy and remove need a revision and reason.`,
    parameters: {
      cmd: {
        type: 'string',
        required: true,
        description: `One short command. Examples: ${dsl.commit}; ${dsl.resolve}; ${dsl.move}; ${dsl.replace}; ${dsl.rollback}; ${dsl.rewrite}; ${dsl.recover}.`,
      },
    } satisfies ParameterSchemaSpec,
    argumentHelp: [
      `forge_ops takes one short command in cmd. Ticket/capsule: ${dsl.resolve} (or choice "all"); ${dsl.commit}.`,
      `Files: ${dsl.move}; ${dsl.copy}; ${dsl.remove}; ${dsl.replace}.`,
      `AST/batch rewrite: ${dsl.rewrite} or ${dsl.rewriteFile}; omit reason to stage a capsule.`,
      `Rollback: ${dsl.rollback}. Targets: latest, batch:N, through:N. For apply, pass the preview planRevision. Recovery: ${dsl.recover}.`,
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
          throw new Error(`EPARAM: cmd is required. Example: ${dsl.commit}`)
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

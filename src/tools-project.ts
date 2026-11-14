import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import { workdirOf, type ForgeExec } from './core.ts'
import { projectAction, type Project, type ProjectOverview } from './projects.ts'
import { ProjectOutput, projectOverviewSummary, projectView, type ProjectPayload } from './project-output.ts'
import { operationTool } from './operations.ts'

export interface ProjectToolResult {
 ok: boolean
 action: string
 payload: ProjectPayload
 error?: string
}

export function createProjectTool() {
 return operationTool(projectToolDefinition(), args => !['list', 'get', 'overview'].includes(String(args.action)))
}
function projectToolDefinition() {
 const output = new ProjectOutput()
 return {
  name: 'ff_project',
  description: 'Manage private projects, tasks, batch links and immutable reports. Mutations return receipts; get returns counts. Use detail for paged previews or full records; concatenate record/evidence fragment text before JSON parsing. All mutations except create require current revision. Human acceptance is separate from machine verification; acceptance requires all tasks done, including archived tasks. Deleting tasks removes live links but preserves reports.',
  parameters: {
   action: {type:'string',required:true,enum:['create','list','get','overview','update','task_add','task_update','task_delete','link','unlink','report'],description:'Operation to perform. Every field below names the actions it applies to; no field is valid for every verb.'},
   workspace: {type:'string',description:'Existing absolute workspace directory; list omission searches all private stores.'},
   projectId: {type:'string',description:'Project UUID, required except create/list.'},
   revision: {type:'integer',description:'Current project revision, required for every mutation except create.'},
   name: {type:'string',description:'Project name for create/update.'},
   query: {type:'string',description:'Case-insensitive private project search, list only.'},
   status: {type:'string',description:'Project: active/review/accepted/archived. Task: pending/doing/done/blocked. Report: draft/review/accepted. Which set applies follows the action.'},
   title: {type:'string',description:'Task title; task_add always, task_update to rename.'},
   note: {type:'string',description:'Independent task note; task_add/task_update only. Empty clears the note.'},
   taskId: {type:'string',description:'Task UUID for task_update/delete/link/unlink; optional selector for get detail=tasks/record.'},
   coordinated: {type:'boolean',description:'task_add/update: true opts this task into ownership and evidence; daily Todos need no opt-in. First attributed write claims it.'},
   taskAction: {type:'string',enum:['claim','handoff','release','complete','advance'],description:'task_update only. advance completes and claims nextTaskId in one call. Completion evidence is reported, not compiler certification.'},
   taskRevision: {type:'integer',description:'task_update/task_delete: current coordination.revision for an owned task.'},
   dependencies: {type:'array',items:{type:'string'},description:'task_add/task_update: coordinated task IDs in this project; require completion evidence before claiming/writing.'},
   expectedOwner: {type:'string',description:'handoff: current owner, checked with taskRevision.'},
   targetSessionId: {type:'string',description:'handoff recipient; defaults to the caller session.'},
   reason: {type:'string',description:'Required for handoff/release.'},
   evidence: {type:'object',additionalProperties:false,properties:{summary:{type:'string',required:true,description:'Completed work.'},check:{type:'string',required:true,description:'How it was checked.'}},description:'complete/advance: reported evidence; full details stay in task record.'},
   nextTaskId: {type:'string',description:'advance: next coordinated task.'},
   nextTaskRevision: {type:'integer',description:'advance: current revision of nextTaskId.'},
   archived: {type:'boolean',description:'task_update: archive flag; does not waive acceptance completion requirements.'},
   batchId: {type:'integer',description:'link/unlink: existing positive batch ID in the same workspace.'},
   conclusion: {type:'string',description:'report: nonempty conclusion.'},
   issues: {type:'array',items:{type:'string'},description:'report: issue strings; empty array allowed.'},
   detail: {type:'string',enum:['summary','tasks','reports','evidence','record'],description:'get only; default summary. Preview truncation names fields; record retrieves complete data. evidence is historical, not a fresh verification.'},
   reportId: {type:'string',description:'Required for get detail=evidence; optional selector for reports/record. Exclusive with taskId.'},
   limit: {type:'integer',description:'list or get detail=tasks/reports: rows per page, 1-100, default 20; byte budget can shorten a page.'},
   cursor: {type:'string',description:'list/get: nextCursor from the same paged query. Expires after 30 minutes; limit must match or be omitted.'},
  } satisfies ParameterSchemaSpec,
  output: {
   schema: {
    type: 'object' as const,
    additionalProperties: false,
    properties: {
     ok: { type: 'boolean' as const, required: true },
     action: { type: 'string' as const, required: true },
     payload: { type: 'object' as const, required: true, additionalProperties: true, description: 'Compact summary/change, bounded rows with total/returned/complete/nextCursor, or lossless JSON-fragment text. Empty on error.' },
     error: { type: 'string' as const },
    },
   } as const,
   render: (_args: unknown, result: ProjectToolResult) => [{ type: 'text' as const, text: result.ok ? JSON.stringify(result.payload) : result.error ?? 'Project action failed' }],
  },
  // Empty note clears it; an empty issues list is a valid report.
  hygiene: { keepEmpty: ['note', 'issues', 'dependencies'] },
  isConcurrencySafe: () => false,
  async execute(args: Record<string,unknown>, exec?: ForgeExec): Promise<ProjectToolResult> {
   const action = typeof args.action === 'string' ? args.action : ''
   try {
    const { view, serviceArgs } = projectView(args)
    const value = await projectAction(serviceArgs, action === 'list' ? undefined : workdirOf(exec), exec?.agent?.session?.header?.id ?? 'unknown')
    const payload = action === 'list' ? output.list(value as Project[], serviceArgs.workspace, serviceArgs.query, view)
     : action === 'overview' ? projectOverviewSummary(value as ProjectOverview)
     : output.project(value as Project, action, serviceArgs, view)
    return { ok: true, action, payload }
   } catch(cause) { return {ok:false,action,payload:{},error:cause instanceof Error?cause.message:String(cause)} }
  },
 }
}

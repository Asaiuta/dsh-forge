import type { ForgeExec } from './exec.ts';
interface DshTeamTaskView {
    id: string;
    revision: number;
    subject: string;
    status: string;
    ownerId?: string;
}
export interface DshLedgerServices {
    agentTeams?: {
        isEnabled(caller: unknown): boolean;
        listTasks(caller: unknown): DshTeamTaskView[];
        getTask(caller: unknown, id: string): DshTeamTaskView;
    };
}
export interface DshLedgerTask {
    id: string;
    revision: number;
    subject: string;
    ownerId: string;
}
export interface DshLedgerOrigin {
    sessionId: string;
    agentId: string;
    rootSessionId: string;
    agentName: string;
    parentAgentName?: string;
    teamId?: string;
    task?: DshLedgerTask;
}
export interface LedgerAuthor {
    actor: string;
    dsh?: DshLedgerOrigin;
}
/** Resolve actor and current DSH Team ownership at the actual mutation boundary. */
export declare function resolveLedgerAuthor(exec: ForgeExec | undefined, teamTaskId: unknown, services?: DshLedgerServices): LedgerAuthor;
export {};

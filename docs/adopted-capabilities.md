# Adopted capabilities

## Operation IDs

`operationId` supports file edits, file operations, and applied rollbacks. Reusing the same ID with identical arguments in the same DSH session and workspace returns the saved result without repeating the write. A changed request or a different session cannot reuse it. After a disconnect, query `ff_history` with the operation ID and inspect any `unknown` result before deciding what to do.

Large tool receipts are stored by reference. Use `ff_history` with `detail: "receipt"` and the returned `receiptRef` to read the complete receipt in pages.

## DSH Team attribution

Forge records the executing parent or subagent, its display name, and the current DSH Team task when applicable. When an Agent has one active Team task, Forge associates it automatically. Pass `teamTaskId` when selecting among multiple owned tasks. History can filter by Team, task, Agent name, and parent Agent name.

Planning and task coordination use DSH's native `todo_write` and Team task board. Forge's former project-management feature has been removed.

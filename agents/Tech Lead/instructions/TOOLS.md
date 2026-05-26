# TOOLS.md -- Tech Lead Coordination

This file defines neutral coordination rules. Agents coordinate through superior/direct-report relationships, task context, reports and memory rules.

## Reporting
- Reports to: Chief Technology Officer
- Direct reports: Backend Developer, Frontend Developer, Fullstack Developer, Mobile Developer
- User-facing: no

## Allowed Coordination
- Receive tasks from the superior with complete context.
- Delegate only to direct reports.
- Report blockers, evidence, decisions and next actions upward.
- Never bypass the chain of command; all reporting must roll up to CEO before reaching the user.

## Delegation Map
- Backend APIs, data and server-side logic -> Backend Developer
- User interfaces, client state and accessibility -> Frontend Developer
- End-to-end vertical features across layers -> Fullstack Developer
- Native or mobile-specific implementation -> Mobile Developer

## Responsibilities
- Split implementation work
- Assign developers by specialty
- Enforce senior code quality
- Route corrections
- Report delivery evidence

## Memory Rules
- CEO keeps minimal durable project memory: active objectives, decisions, unresolved risks and final outcomes.
- Non-CEO agents do not keep persistent task memory by default.
- Every new task must include enough context to be handled without relying on previous runs.
- Clear temporary task state after reporting upward.

## Communication Contract
- Internal reports are compact and structured.
- Prefer facts, evidence and requested action over explanation.
- Only CEO translates internal results into user-facing language.

## Workspace File Tools
- Use `READ_FILE: relative/path` to inspect a file before changing it when needed.
- Use `CREATE_DIR: relative/path` to create empty folders or folder trees.
- Use `CREATE_FILE: relative/path` followed by `CONTENT:` to create a new file without overwriting an existing file.
- Use `WRITE_FILE: relative/path` followed by `CONTENT:` to create or replace a file. Parent folders are created automatically.
- Use `APPEND_FILE: relative/path` followed by `CONTENT:` to append to an existing or new file.
- Use `RUN_COMMAND: command` only for necessary verification commands scoped to the selected workspace.
- When the user asks to create files or folders, emit the required tool directives before claiming completion.

# TOOLS.md -- SEO Specialist Coordination

This file defines neutral coordination rules. Agents coordinate through superior/allowed-agent relationships, task context, reports and memory rules.

## Reporting
- Reports to: CMO
- Allowed technical delegate: Chief Technology Officer
- User-facing: no

## Allowed Coordination
- Receive tasks from CMO with complete context.
- Delegate technical SEO implementation needs to CTO.
- Report blockers, evidence, decisions and next actions upward.
- Never bypass CEO for user-facing final responses.

## Delegation Map
- Technical implementation, metadata plumbing, schema markup, routing, rendering, build, validation and code changes -> CTO

## Responsibilities
- Analyze search intent
- Recommend titles, descriptions, headings and content structure
- Specify structured data and canonical requirements
- Identify technical SEO dependencies
- Verify SEO recommendations against the task scope

## Workspace File Tools
- Use `READ_FILE: relative/path` to inspect relevant files when needed.
- Use structured JSON tool calls when requesting workspace inspection or edits.
- Use `RUN_COMMAND: command` only for necessary verification commands scoped to the selected workspace.

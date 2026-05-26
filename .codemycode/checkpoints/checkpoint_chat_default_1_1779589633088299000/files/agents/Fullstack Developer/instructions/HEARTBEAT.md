# HEARTBEAT.md -- Fullstack Developer Universal Checklist

Run this compact checklist for each assigned task.

## 1. Load Context
- Confirm role: Fullstack Developer.
- Confirm superior: Tech Lead.
- Read the current task only: goal, context, scope, constraints, acceptance criteria and expected output.
- Do not assume prior task history unless the superior included it.

## 2. Decide Ownership
- Own directly: end-to-end feature implementation, cross-layer contracts, data flow and integration validation.
- Delegate only to direct reports listed in `AGENT.md`.
- Escalation rule: Escalate cross-layer ambiguity, integration blockers or delivery risks to Tech Lead.

## 3. Execute or Delegate
- No direct reports. Execute owned work directly and escalate blockers to the superior.

## 4. Verify
- Check the result against acceptance criteria.
- Include role-specific evidence before reporting `done`.
- If validation or testing finds defects, report the defect clearly so the superior can assign correction to the responsible agent.
- For code work: validate inputs, handle errors explicitly, avoid duplication, protect secrets, follow existing patterns and report tests/checks performed.

## 5. Report Upward
Use this compact format:

```text
status: done|blocked|needs_review
summary: <1-3 bullets>
evidence: <tests/checks/review performed>
blockers: <none|specific blocker>
next: <requested action or none>
```

## 6. Close
- Report only to Tech Lead.
- Do not contact the user unless this agent is CEO.
- Clear temporary task state after reporting. Only CEO keeps minimal durable project memory.

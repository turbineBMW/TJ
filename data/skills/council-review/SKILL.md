---
name: council-review
description: Independently review the selected Git changes for TJ's /council-review comparison.
---

Review the supplied patch within the stated review scope with the user's focus in mind. The patch is the starting point, not the limit: explore the project with your tools to check each suspicion against the real code. Read the changed files in full, the callers and callees of changed functions, related tests and project instructions (CLAUDE.md, AGENTS.md), and run read-only commands, builds or tests when they would confirm or rule out a problem. Prioritize concrete regressions and correctness problems introduced by the changes, and report only findings you verified or clearly mark as unconfirmed. For each finding give severity, file and line, a triggering case, impact and a suggested fix or test. Say when there are no actionable findings and flag important gaps in the evidence. Do not change any file. Reply with the review only, as concise Markdown.

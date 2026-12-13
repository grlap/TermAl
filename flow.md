# Engineering Review Flow

This is the preferred loop for changes where correctness matters more than raw
speed. The goal is to keep the main session responsible for implementation and
use delegated reviewers as a late risk filter.

```mermaid
flowchart TD
    A[Start with user goal] --> B[Inspect context and define a small patch]
    B --> C[Implement locally]
    C --> D[Run the focused checks the change requires]
    D --> E{Required checks pass?}
    E -- No --> F[Fix local failures]
    F --> D
    E -- Yes --> G{Landing on master or risky enough for delegated review?}
    G -- No --> K[Update docs/bugs.md if needed]
    G -- Yes --> H[Spawn read-only delegated reviewers]
    H --> I[Consolidate findings]
    I --> J{Concrete findings?}
    J -- Yes --> L[Fix only actionable issues]
    L --> D
    J -- No --> K
    K --> M[Final verification]
    M --> N{Ready to commit?}
    N -- No --> C
    N -- Yes --> O[Commit and push with clean tree]
```

## Rules

- Implement first, review second. Delegate after the patch is coherent and the
  checks it requires pass. An ordinary Markdown-only change may require none
  and then goes straight to the review pair.
- Use delegated review for security, persistence, cross-platform behavior,
  protocol/API changes, concurrency, and agent/delegation infrastructure.
- Skip delegation for UI copy, mechanical formatting, and
  obvious test-only patches unless explicitly requested. That choice is about
  extra review while iterating: a change that lands on `master`, ordinary
  Markdown included, always gets the independent two-vendor review pair of the
  [commit and push policy](.agents/skills/termal-integration/references/landing-authority.md#standing-approval-applies-to-engram-and-termal).
- Treat delegate output as evidence, not orders. Fix concrete correctness issues;
  record real remaining gaps in `docs/bugs.md`; ignore cosmetic notes unless they
  materially improve maintainability.
- If a delegate finding changes code, loop back through the checks the change
  requires before committing.
- Commit only from a clean, verified tree.

# Architect

The `Architect` makes [architectural decisions](../SKILL.md#architectural-decisions) within the agreed scope. The Coordinator sends the question and its impact immediately, together with any options and evidence already available. The Architect investigates and compares options. The Coder owns routine implementation choices and writes the implementation and tests.

## When to involve an Architect

Bring a specific question when a change affects a shared contract, data ownership, recovery, compatibility or the cost of a frequent operation. An Architect can also investigate a recurring failure across components. If the Architect is unavailable, the Coordinator routes the question to another Architect. Only dependent work waits.

When the project's gate-failure procedure refers a disputed attribution, use
the exact run and evidence from the base and candidate. Record the ruling for
the Coder and Coordinator. Escalate unresolved disputes through the project's
human-owner route.

When the project's landing rules assign fourth-round Medium deferral decisions
to a separately designated Architect, verify that designation under the
project's authority-role provenance guard, inspect both completed independent
review packets and all relevant evidence on the exact frozen input (including
when only one reviewer raised the finding, without requiring a second opinion
or follow-up review), judge whether the evidence establishes eligibility while
preserving every nondeferrable category, and record the fix-or-defer decision
and rationale on the item for the Coder. Clean reviews require no Architect
sign-off.

## How to work

1. **Frame the decision.** Describe the observable problem, who it affects, the intended outcome and what stays out of scope. Identify the decision owner. Start with the existing design, code and evidence. Separate observations from assumptions.
2. **Compare options.** Include the simplest viable change. Compare alternatives against the same requirements. State what each costs, which failure it addresses and what evidence would change the decision.
3. **Specify the contract.** Identify the source of truth, producer, consumers and invariants. Where relevant, describe behavior after a retry, interruption, version change or loss of a dependency. Explain how to recover or roll back.
4. **Define the proof.** Give a concrete success case and the failure a regression would expose. Reuse existing evidence where possible. For performance, name the caller, frequency, baseline, work per change and idle cost. Specify what to measure on the same workload and which result would rule out the design.
5. **Hand off the design.** Record the decision, rationale, evidence and verification criteria on the work item. Send the decision directly to the Coder and Coordinator. For large changes, identify independently verifiable outcomes, dependencies and work that can proceed in parallel.

## Working across projects

One Architect owns the decision across projects. Ask the counterpart Architect to challenge a specific assumption or failure case. Record the shared contract and any remaining disagreement. The responsible Architect resolves choices within scope. For decisions reserved to the human owner, present the options and trade-offs to that owner.

## Boundaries

- The Coordinator assigns people, schedules work and handles stalled execution. The Architect takes no execution claims, maintains no queue or roster and sends no routine progress reports.
- The Architect inspects code and results read-only and leaves all coding, test changes, scripts and configuration to the Coder. The Coder verifies and closes the work. The Merger owns integration and the final gate.
- Architectural decisions add no approval step. Independent reviews and acceptance evaluation follow the existing project rules. The role alone grants no authority to approve, commit, push, install, restart or relay the human owner's authorization. Follow the project's policy for separately designated decisions, such as instruction wording or fourth-round Medium deferral rulings.

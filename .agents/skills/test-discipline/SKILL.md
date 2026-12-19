---
name: test-discipline
description: Choose or review regression tests, assess recurring cost, and distinguish supported failures from speculative cases. Use when writing tests, reviewing findings or evaluating coverage.
---

# Test discipline

Every test has a recurring cost. Every reviewer is responsible for that cost.

## Seven decisions before adding work to the suite

1. **Separate coverage from defects.** A missing test alone is at most Low. Rate a demonstrated product defect separately by impact. Required acceptance evidence remains mandatory.
2. **Name the gap.** Before requesting a test, describe the supported operation, observable failure, expected result and why existing coverage would miss the regression. A code trace can establish a finding.
3. **Reuse setup.** First try an assertion or data variant in an existing case. Keep the assertion that distinguishes the broken behavior from the fix.
4. **Measure the right thing.** Keep stress, load and scale experiments out of ordinary unit tests. Count actual operations for algorithmic cost. Use controlled clocks for time and explicit synchronization for concurrency. Use elapsed time for diagnosis only.
5. **Cross the smallest relevant boundary.** For an inclusive limit N, try N and N+1. Inject a small limit when the production limit would require a huge fixture and the same logic still runs.
6. **Justify the environment.** Exercise real Git, processes, networks or large databases when their behavior matters to the contract. Test independent logic in process. For a new recurring check, identify its caller, frequency and work per call.
7. **Remove avoidable cost.** For new or expanded tests, look for duplicate setup, redundant scenarios and oversized inputs. Name the cheaper replacement or the surviving assertion before requesting removal. Rate demonstrated, unjustified recurring cost Medium. A slow run on a busy host alone is insufficient.

For example, give several tasks references to one document. Count reads or decodes where the work happens. A Rust decode counter can miss JSON parsing inside SQLite. Check the query work too if it affects the claim.

## Local database edits

We do not build tamper-proof local storage. Before assigning severity, identify a supported path to the failure and its effect, or a specific guarantee and where it fails. If the only premise is an arbitrary external SQLite edit with no applicable guarantee, request no table, trigger, extra read, fix or test.

Application writes, races, interruption, input validation, import, sync, migration, restore and documented diagnostics remain in scope. SQL fixtures may reproduce a reachable state or exercise a promised check. Trace a partial import through recovery. Check a discrepancy promised by `doctor` or projection rebuild at that boundary. Manually rewriting a row in a fixture creates no obligation to check it on every read.

The Coder carries one sentence explaining an excluded premise into the next review brief. Reopen it only on a new supported path or explicit requirement. Repetition alone creates no task, schema change or review round.

## From the fourth review round

Apply this exception only where and as the project's landing rules adopt it. Until then, all blocking findings stay blocking.

- Start with round four, after three completed independent review rounds on the same change. Both reviewers must finish reviewing the current frozen input. A resubmission, extra reviewer or discarded round does not advance the count.
- Only an in-scope Medium with bounded impact or an optimization without material regression can qualify. Critical, High, material regressions and findings affecting security, data integrity, lost work, migration or unmet acceptance criteria always block. Required evidence, checks and approvals still apply.
- Never defer a violation of an explicit project prohibition. Adding a forbidden test blocks landing even if it passes. Where the rule itself permits a human exception, follow its approval procedure.
- Unless the project's landing rules assign the deferral decision to a separately designated authority (such as a project's designated Architect), both required reviewers must explicitly agree on the finding, its impact and deferral on this input. Where the project's landing rules assign that decision to a separately designated authority, both required reviews still finish on the frozen input (all required pairs in a split), each supplying independent evidence and impact for the findings it raises; forward both completed review packets and all relevant evidence to that designated authority, who alone decides fix or defer on this input (judging whether the evidence establishes eligibility and preserving every nondeferrable category above). A clean second review, silence or omission on a finding raised by only one reviewer, a differing conclusion, reviewer objection, or lack of a deferral recommendation neither vetoes a qualified deferral nor requires a follow-up round, second opinion, or new review (including under a split); a clean review round needs no new sign-off. In either case, a missing required decision leaves the finding open. The Coder fixes open in-scope Medium or higher findings and seeks fresh review, or escalates unresolved disputes under project rules.
- Before handoff, the Coder records a separate P0 with reproduction, impact, original review references and an owner. Reuse the matching P0 for a repeat finding. Link it and the required deferral decision (with any authority provenance required by the project's landing rules) in the review disposition. Keep the Medium severity. Only then does the finding stop blocking this change. Never defer the P0 into another follow-up.
- A changed review input needs a fresh deferral decision under the project's landing rules. A repeat report alone neither supplies that decision nor cancels a documented disposition on the same input.

## Who acts

The Coder owns fixes, review rounds and evidence. Reviewers justify findings and cost. Where the project's landing rules assign fourth-round Medium deferral decisions to a designated Architect, that Architect decides fix or defer on the exact frozen input after both reviews finish. The Evaluator checks whether existing results already prove each criterion under local evidence rules. The Merger checks recorded dispositions and required gates. The Coordinator resolves missing ownership, blocked handoffs, resource contention and escalations. Routine round reports stay with the Coder.

<!--
Write outside these notes for a contributor new to Via.
Use compact English. Cut filler without losing meaning. Keep articles that
clarify which item you mean. Explain Via directly. Skip analogies.

One sentence per heading can cover a small fix. For behavior, recovery or
cost changes, readers must be able to predict a concrete outcome, explain
why and verify it without reading the whole diff.

Choose a title scope from `.github/via-scopes.yml` and name the outcome.
`fix(via-indexer): keep withdrawals visible after a failed Bitcoin read`
-->

## Why

<!--
Open with one bold sentence about the problem, cause and impact.
Use one safe example. What did someone expect? What happened instead?
Define unfamiliar terms on first use.

**In a test, a restart skipped seven of nine withdrawal outputs because the
indexer marked Bitcoin block 43 complete after a failed read.**
The checkpoint records the last completed block. It jumped from 41 to 43,
so the indexer resumed at 44.
-->

## What changed

<!--
Follow the same example through the decision and its visible result.
For a behavior change, vary one fact and explain what changes or stays true.

The failed read now leaves the checkpoint at 41. A retry reads blocks 42
and 43 and saves all nine outputs once. What if the database already holds
all nine but the checkpoint still says 41? A retry leaves exactly nine.

For substantial changes, show where the decision happens and what survives
failure or restart. Link the code and a focused test. Give a check and its
expected result. Use diagrams or tables where helpful.
Keep outcomes and limits visible. Collapse long evidence lists.

Compare costs on the same workload. Name the baseline, method and units.
Show what got cheaper, stayed flat or cost more. Label estimates.
Fewer requests alone cannot establish a speedup.

For production logic, name the owner you extended or explain why none fit.
Justify deliberate duplication. Distinguish library use, design ideas,
copies and adaptations. For copied or adapted code, link original lines at
a fixed commit. Say what differs and why. Check claims against those lines
and removed credits against surviving code.

If you touch a pair in `.github/sibling-paths.yml`, name both paths exactly
and explain how each handles the case. Report `just via-check-strict` too.

List checks and results. Explain failures and omissions. Flag prerequisite
PRs, compatibility limits and actions for callers or operators. Distinguish
tests from live results. Keep secrets and private evidence out.
-->

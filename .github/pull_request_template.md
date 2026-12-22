<!--
Write for someone new to Via. Write outside these hidden notes.
One sentence under each heading can cover a small fix.

Choose a title scope from `.github/via-scopes.yml` and name the outcome.
`fix(via-indexer): keep withdrawals visible after a failed Bitcoin read`
-->

## Why

<!--
Open with one bold sentence about the problem, cause and impact.
Define unfamiliar terms as you explain how it happened. Use safe examples.

**In a test, a restart skipped seven of nine withdrawal outputs because the
indexer marked Bitcoin block 43 complete after a failed read.**
The checkpoint records the last completed block. It jumped from 41 to 43,
so the indexer resumed at 44.
-->

## What changed

<!--
Show the new behavior with the same example or a small diagram.

The failed read now leaves the checkpoint at 41. A retry reads blocks 42
and 43 and saves all nine outputs exactly once.

For production logic, name the owner you extended or explain why none fit.
For example, the indexer reuses the retry loop in `via_btc_client` because
a second loop would multiply Bitcoin requests.
jscpd can find copies. Explain why any deliberate copy needs to stay separate.

If you touch a pair in `.github/sibling-paths.yml`, name both paths exactly
and explain how each handles the case. Report `just via-check-strict` too.

List checks and results. Explain failures and omissions. Flag prerequisite
PRs and any action for callers or operators. Distinguish tests from live
results. Keep secrets and private evidence out.
-->

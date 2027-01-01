# Distinguish the bill from the evidence

These small synthetic cases from the payment review explain what can invalidate a cost comparison. They are
specifications for a later replay against verified inputs. The [included fee tests](experiments/fees) exercise the fee
and cohort cases. The additional deposit, payout and storage examples below are worked examples only. No private payment
records are included.

## What counts as a payment

| Question                         | Required evidence                                                                                                            | Counterexample to a shortcut                                                                                                                               |
| -------------------------------- | ---------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Did the bridge credit a deposit? | Follow the Bitcoin output, its active inclusion, conversion, queued work, executed amount and receiver effect.               | Two observations of one output are not two deposits. A queued item need not have credited anyone.                                                          |
| Was each withdrawal paid?        | Start from each finalized request. Preserve its identity, destination, amount, fee evidence and all candidate outputs.       | X, Y and Z each request 100,000 sat. Payments for X, X and Y also total 300,000. X repeats and Z still lacks evidence.                                     |
| Who paid the miner?              | Resolve previous outputs and the wallet role at that height. Count a transaction once even if several databases observed it. | Three votes at 3,743 sat cost 11,229. Four copies of each vote would appear to cost 44,916.                                                                |
| Which branch counts?             | Use a shared verified block hash and its ancestry. Record disconnected observations separately.                              | Equal heights, a saved cursor or a fulfillment flag can agree while the underlying blocks differ. An archived copy can also be present on the active path. |

Distinguish a unique payment, a repeat, conflicting evidence and an unseen request. Keep disputed links and holds
visible even when the chain amounts agree. Missing wallet coverage, including after rotation, leaves the result unknown.
Recheck the relevant rules for [local deposit observations](../../adr/0025-wait-for-locally-observed-deposits.md),
[withdrawal intent and observation](../withdrawal-intent-and-observation.md),
[history repair](../../adr/0024-repair-only-verified-payment-history.md) and
[evidence membership](../../adr/0013-keep-evidence-membership-and-derived-state-apart.md). The source revision matters
because repair and sender implementations have changed.

A payout quote depends on the final input and recipient counts. At 10 sat/vB the
[withdrawal fee rule](https://github.com/vianetwork/via-core/blob/6113c46e4d3f70ce663bffb33e655523f886f661/via_verifier/lib/via_musig2/src/fee.rs#L12-L40)
gives 2,540 sat for one input and one recipient, 2,880 for one input and two recipients, and 4,302 for two inputs and
three recipients after rounding to equal shares. Keep the requested gross amount, observed net output and miner fee
distinct. Never reconstruct a gross amount from an unknown writer rule.

## Reconcile a block range and a batch cohort

For a fixed range, count active miner fees even when a batch link has been lost. For a selected group of batches,
include associated votes even if they confirm later. Keep each batch's number and commitment together. Reconcile at the
intersection of wallet identity, transaction and canonical inclusion. Verify byte order before joining identifiers from
different readers.

A separate example uses two 400-byte scripts costing 4,468 sat each, plus three 3,743 sat votes. The batch costs 20,165.
One vote lands outside the block range. Two votes for other batches and one unallocated commit land inside it. The range
total is `20,165 − 3,743 + 7,486 + 1,256 = 25,164`. With 2,500 sat-equivalent credit the batch covers 28.0% of its two
pairs or 12.4% including all three votes. Report the ratio of summed credits to summed comparable costs. Averaging
percentages would give a small batch as much influence as a large one.

[The cohort tests](experiments/fees/cohorts_test.go) use a different vote fixture to separate membership from amount.
Require a link for the exact commit and reveal. Two crossed links do not make a pair. Withhold an incomplete batch from
both sides of the comparison and report withheld counts and known costs. A missing vote can leave a complete sequencer
subtotal. Retain the gap in any wider total. [The closing transfer tests](experiments/fees/coverage_test.go) distinguish
actual charged gas, refunds, sponsored work and deposit principal.

## Bound the cost of the comparison

Reduce by outpoint and inclusion before joining observations to requests. Preserve a second grouping by request so
repeats survive. For a historical schema with multiple repairs at one height, join a repair's block by both repair and
height, and check uniqueness. Counting every copy as a payment or joining by height alone overstates the total.

For 100,000 invented outpoints with eight links each, 800,000 rows of 48 bytes occupy 38.4 MB of row backing. At 100 sat
per inclusion, half current, the active sum is 5,000,000 sat and the sum across all inclusions is 10,000,000. Neither
sum should be multiplied by eight. An ordered stream can avoid retaining the array only if ordering and duplicate checks
survive. Account for sorting, decoding, temporary files and archive retrieval in any comparison. The backing-array
calculation alone establishes no change in resident memory, CPU or production storage.

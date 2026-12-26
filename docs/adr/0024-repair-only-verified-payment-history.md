---
status: accepted
date: 2026-12-24
---

# Repair payment history only after verifying the replacement

Payment history can show a Bitcoin payment as soon as it is mined because the history reader can correct its own records
without changing credits, votes, signatures or payouts. For this reader, the stop in
[ADR 0023](0023-check-bridge-proposals-at-the-approval-block.md) can end automatically only after a verified replay.
Keep the previous records and publish the new history in one transaction.

## Two reasons to replay

- **Bitcoin replaced blocks.** Keep block hashes, parents and wallet dependencies. Prove the last common block within
  the [100-block search limit](0008-one-bitcoin-reader-per-node-owns-reorg-recovery.md). Replay all affected payments
  and decisions. If block 43 relied on block 44, replacing only 44 also requires reconsidering 43.
- **The restored tables disagree.** A payment from 43 above a saved position of 41 can be harmless, but it can also
  conceal a missing payment at 39. Rebuild independently from the configured bootstrap. Switch automatically only if the
  saved block, its dependencies and every earlier wallet and payment agree. A disagreement requires a person to
  reconcile the two copies. A missing block hash cannot be supplied by reading today's chain.

The extra writes and temporary space for replay let routine repairs finish without an operator. An unavailable source
delays recovery. Missing evidence or a fork beyond the search limit keeps the reader paused. These limits apply only to
payment history. The [maturity policy](0009-observe-at-the-tip-and-act-behind-maturity-depth.md) and the
[restrictions on irreversible effects](0014-repair-only-reversible-provable-steps-and-inspect-read-only.md) still apply.

## What survives a restart

Save the stop and identity of the old history before preparing a replacement. A return to the original branch alone
cannot clear a stop. A repair can resume only while the stop still identifies the same saved work. An older stop without
repair records requires investigation.

Run the same scanner on an isolated copy in bounded batches. One replaced block can invalidate a wallet decision
hundreds of blocks earlier, so the search limit cannot also bound how many blocks must be replayed. A second fork can
invalidate a partial copy. Replan a fork from the original history, or resume a rebuild at its own proved common
ancestor. If replay starts before the search limit, verify that the final histories still share the block at that limit.
Never discard a disputed comparison.

Keep the agreed records in place. Archive the old rows that will change, publish their replacements and remove the stop
in one transaction. Check the active Bitcoin branch immediately before commit. If publication fails, the old history,
stop and replay remain together. See the
[design comparison](../research/bitcoin-reorg-handling.md#when-can-payment-history-repair-itself) and
[operator checks](../../via_indexer/README.md#if-payment-history-stops-updating).

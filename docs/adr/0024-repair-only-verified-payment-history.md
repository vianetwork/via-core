---
status: accepted
date: 2026-12-27
---

# Repair payment history in one verified transaction

Payment history can show a Bitcoin payment as soon as it is mined because the reader only displays it. It can correct
its own records without changing credits, votes, signatures or payouts. When Bitcoin replaces a saved block, the next
poll repairs the history in one database transaction. The reader saves no stop, plan or partial copy.

## What one repair does

While holding the history lock, the reader

1. compares the history with [its ledger](0027-check-payment-history-before-repairing-it.md) and refuses any difference.
2. walks back to the last common block, within the
   [100-block search limit](0008-one-bitcoin-reader-per-node-owns-reorg-recovery.md).
3. returns to the last wallet decision both branches share. If block 43 relied on block 44, replacing only 44 also
   requires deciding 43 again.
4. archives and removes every later row, then scans the new branch up to the height people could already see. The next
   poll reads newer blocks, so an approval nobody can verify there cannot keep replaced payments on display.
5. confirms the branch with Bitcoin, checks the search limit again in case a deeper fork arrived meanwhile, and commits.

PostgreSQL shows the old rows until the commit, so people see one complete history or the other. An error, a crash or a
stop signal before the commit rolls everything back. A connection lost during the commit leaves the outcome unknown to
the reader. In every case the next poll decides again from the database and Bitcoin.

## Why a replacement seen once is not recorded

A saved block's hash fixes all of its parents. If the original branch is active again, the saved rows are correct. If
another branch is active, the next poll sees it. A branch missed in between cannot leave a wrong payment behind.

An earlier version of this decision saved a stop as soon as Bitcoin confirmed a replacement and replayed into a second
copy. A branch that left for one poll and then returned froze that reader until someone intervened. Testnet4 had
[about 1,430 reorganizations in 90 days](../research/bitcoin-reorg-handling.md#measured-reorg-depths-per-network).

The main node and the verifier keep their durable stops. A credit or signature given while a block was active remains
after Bitcoin switches back. Forgetting the replacement could hide work that needs reconciliation under
[ADR 0014](0014-repair-only-reversible-provable-steps-and-inspect-read-only.md).

## What this gives up

- **Automatic rebuild after a mixed restore.** The reader refuses. An operator restores one complete backup or
  explicitly scans again from the bootstrap.
- **Progress across an interruption.** A repair starts again from the beginning. It needs more than one batch of 100
  blocks only when an approval depends on a much later proposal. The transaction and the lock stay open while the reader
  waits for Bitcoin.
- **A saved record of a refusal.** The reason is in the logs of every poll. An alert must cover a height that stands
  still.

A fork beyond the search limit, a replaced bootstrap or a missing record keeps the old history visible and refuses. The
[maturity policy](0009-observe-at-the-tip-and-act-behind-maturity-depth.md) still applies to everything that credits or
signs. See the [design comparison](../research/bitcoin-reorg-handling.md#when-can-payment-history-repair-itself) and
[operator checks](../../via_indexer/README.md#if-payment-history-stops-updating).

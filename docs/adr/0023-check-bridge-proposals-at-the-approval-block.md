---
status: accepted
date: 2026-12-22
---

# Check bridge proposals at the approval block

A governance approval names a Bitcoin transaction. It can name a transaction that has yet to be
mined. Looking it up by ID alone lets a reader catching up tomorrow choose a different wallet
from one that read the same approval today.

The proposal must be in the active Bitcoin chain by the end of the approval block. Either
transaction may come first within that block. The old wallet still covers the whole block.
An otherwise valid change takes effect in the next block.

Two lookups by height can both succeed if Bitcoin switches to another branch and back between
calls. Follow parent hashes from the later block to the earlier height and require the exact
earlier hash. Recheck that the later block is still active. The proposal's witness carries
the wallet addresses, so check the witness commitment as well as the transaction ID.

If Bitcoin includes the proposal later, keep the old wallet and advance. Governance can issue
a new approval. If inclusion cannot be verified, keep the scan position and retry. A mempool entry
or a failed lookup cannot establish when the proposal was mined. A permanently missing proposal
can therefore stop the reader and requires investigation.

## Compatibility and recovery

The main and external nodes, verifier and history indexer must agree on this rule before the
next approval. An older reader can still accept a late proposal. Reconcile earlier approvals
against the active Bitcoin chain before rollout. Upgrading cannot correct past decisions.

The checks cover the current scan. A reorganization after commit can still leave a wallet
from a discarded block. Suppose block 43 held both transactions. The replacement block 43
retains the approval, but the proposal moves to 44. A fresh reader keeps the old bridge.
The main and external nodes can rewind to 42 without removing the wallet saved at 43.
The verifier can retain it when no batch is affected. History has no automatic rewind.
The replacement scan can then disagree with a fresh reader even though both reject the
late proposal. Verify wallet recovery and agreement before allowing a bridge change.

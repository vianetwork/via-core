---
status: accepted
date: 2026-12-25
---

# Wait for the local Bitcoin reader before importing deposits

A Via external node can receive a deposit from the main node before its own Bitcoin reader reaches the payment. If
Bitcoin replaces that block, checking existing executions during recovery cannot catch a write that commits later.

Wait for the local reader to record every accepted deposit in the incoming L2 block. Check again under the reader's lock
when saving the block. Preserve the observed Bitcoin transaction ID and height. A recovery marker or a missing match
prevents the block from committing. Keep the checks for earlier executions in
[ADR 0023](0023-check-bridge-proposals-at-the-approval-block.md).

An imported L2 transaction cannot replace a recorded deposit. If the import arrived first and occupies the deposit hash,
stop the scan. A matching L2 hash or signature alone cannot establish that an earlier reader saved the Bitcoin payment.
Only a priority transaction with the matching Bitcoin transaction ID can establish replay.

This can delay that node and all following blocks if its reader falls behind. Continuing independently would require
keeping unchecked executions across restarts and reconciling them before reporting the node ready. Waiting uses the
existing reader records and adds no confirmation depth. Reconcile imported history before enabling the new writer.

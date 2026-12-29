---
status: accepted
date: 2026-12-25
---

# Pause a new patch of an already registered Via protocol version

## Establish approval before comparing versions

The main node and verifier require the proposal on the approval's Bitcoin chain by the end of the approval block. Either
transaction can come first within that block. Use the same inclusion and witness checks as
[bridge approvals](0023-check-bridge-proposals-at-the-approval-block.md). A missing or unmined proposal leaves the scan
uncommitted. A proposal proved late is skipped. Keep its block as a dependency until the scan reaches it. Governance can
approve the same proposal again after inclusion.

Older readers could use an unmined proposal or one from a different branch. Before switching versions, reconcile the
ordered approvals and installed versions on both nodes. A verifier replay cannot undo an upgrade on the sequencer.
External sync and payment history do not select local protocol upgrades, so a missing upgrade proposal does not stop
those readers.

## Compare with the registered version

Via's upgrade transaction identifies the minor version. The verifier also keeps one execution record per minor. It
cannot stage a newer patch of that version while retaining the identity of the executed upgrade.

The main node and verifier skip approvals at or below the latest registered version. If a newer approval changes only
the patch, both readers stop before saving the scan. The existing upgrade, Bitcoin checkpoint and earlier effects stay
intact. Later work waits, including deposits. Retrying the same approval with the same software will pause again. A new
minor still follows the existing eligibility checks.

This is a temporary compatibility rule. Before enabling patch upgrades, both roles must agree on how to identify the
pending and executed versions separately. Test replay and restart before and after the upgrade takes effect. A software
release alone does not count as an on-chain upgrade.

## Replace proof history without losing the execution boundary

The verifier can see a replacement proof while its local verdict on the parent is still pending. Require a recorded
child with the same batch number and parent hash, joined to the preceding batch by number and hash. Exclude parents with
a legacy local rejection. The time at which negative votes reach a final tally does not change this ancestry check.
Indexing the replacement grants no local approval and leaves the vote selection rules unchanged.

The verifier records the executing batch with each new upgrade verdict. Bootstrap uses batch zero. Replacing batch N
reopens upgrades executed in N or later in the transaction that removes those proofs, resets deposits and invalidates
withdrawal sources. Earlier executions and the registered upgrade proposals remain. This changes only the verifier's
record of execution.

Older records have no execution batch. A verified suffix could contain any such non-bootstrap execution. In that case
the reader refuses to replace it. Preserve the store and establish the execution batch from the approved upgrade and the
corresponding batch data before a separately reviewed repair. Neither a timestamp nor the latest protocol version can
identify that batch. The down migration refuses to discard recorded non-bootstrap execution batches.

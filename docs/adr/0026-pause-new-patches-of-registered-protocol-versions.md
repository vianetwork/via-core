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
ordered approvals and installed versions on both nodes. A replay cannot undo an executed upgrade. External sync and
payment history do not select local protocol upgrades, so a missing upgrade proposal does not stop those readers.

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

---
status: accepted
date: 2026-12-25
---

# Pause a new patch of an already registered Via protocol version

Via's upgrade transaction identifies the minor version. The verifier also keeps one execution record per minor. It
cannot stage a newer patch of that version while retaining the identity of the executed upgrade.

The main node and verifier skip approvals at or below the latest registered version. If a newer approval changes only
the patch, both readers stop before saving the scan. The existing upgrade, Bitcoin checkpoint and earlier effects stay
intact. Later work waits, including deposits. Retrying the same approval with the same software will pause again. A new
minor still follows the existing eligibility checks.

This is a temporary compatibility rule. Before enabling patch upgrades, both roles must agree on how to identify the
pending and executed versions separately. Test replay and restart before and after the upgrade takes effect. A software
release alone does not count as an on-chain upgrade.

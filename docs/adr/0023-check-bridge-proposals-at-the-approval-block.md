---
status: accepted
date: 2026-12-22
---

# Check bridge proposals at the approval block

> [ADR 0030](0030-count-only-real-work-above-a-block.md) removes the detectors and their unread headers described below,
> and replaces the check right before a scan commits.

A governance approval names a Bitcoin transaction. It can name a transaction that has yet to be mined. Looking it up by
ID alone lets a reader catching up tomorrow choose a different wallet from one that read the same approval today.

The proposal must be in the active Bitcoin chain by the end of the approval block. Either transaction may come first
within that block. The old wallet still covers the whole block. An otherwise valid change takes effect in the next
block.

Two lookups by height can both succeed if Bitcoin switches to another branch and back between calls. Follow parent
hashes from the later block to the earlier height and require the exact earlier hash. Recheck that the later block is
still active. The proposal's witness carries the wallet addresses, so check the witness commitment as well as the
transaction ID.

If Bitcoin includes the proposal later, keep the old wallet and advance. Governance can issue a new approval. If
inclusion cannot be verified, keep the scan position and retry. A mempool entry or a failed lookup cannot establish when
the proposal was mined. A permanently missing proposal can therefore stop the reader and requires investigation.

## One decision for each block

Check each proposed address against the configured Bitcoin network and the role it would take. Governance accepts P2WPKH
or P2WSH, a sequencer or verifier must use P2WPKH, and a bridge must use Taproot.

Governance tools push the tag and its value separately. Read the raw script of the first OP_RETURN output after its
opcode and length byte. Skip one byte after the tag, which is the length of the second push. Released readers use the
same rule, so mixed versions agree on every message.

A bridge proposal must include a nonempty list of distinct verifiers. Reject the entire instruction if even one member
is missing, malformed, duplicated or ineligible. Dropping that member would install a set governance never approved. An
invalid instruction cannot cancel a valid one in the same block.

The main node, external node, verifier and payment history indexer use the same rule. Count eligible instructions before
comparing addresses with the opening wallets. Two or more instructions for one role cancel all changes to that role,
even if they agree. Independent roles can still change. A bridge and its verifier set change together. An approval that
keeps the same bridge does not change just the verifier set.

Identify the change by the approval's normalized transaction ID. Use the referenced transaction's ordinary Bitcoin ID to
find the proposal. If governance approves P, then Q, then P again in different blocks, the third approval must be able
to restore P.

## Which checks can be reused

A block hash commits to its parents. A reader can reuse those links after checking the stored hashes against the proved
path. It must still ask the authoritative Bitcoin node which blocks are active. Reading a block by hash can return a
block from an abandoned branch.

During catch-up a local row can identify a header to request. Check its hash, height and active status before using its
parent or successor. If the row is wrong or missing, ask Bitcoin by height. Always verify each body and its parent, stop
at the first wallet decision and confirm the end of the proved path just before commit.

The existing readers share those checks in `via_btc_client`. The pure height comparison stays in `via_reorg`. Each node
still owns its transactions, locks and recovery decisions. The single-reader design in
[ADR 0011](0011-shared-reader-in-via-reorg-with-copied-ldk-walk.md) also requires a fork walk beyond this comparison.

## Compatibility and recovery

Save each scan's effects with the height and hash of its last block. If an approval in 43 depends on a late proposal in
44, block 43 can survive a fork that removes the evidence in 44. Prove all such inclusions lie on a single path and keep
the furthest height and hash until the scan reaches it. An unrelated branch sharing block 43 cannot justify a decision.

Check the saved path on restart and before scanning, including when there is no new block. Older stores that saved only
a height require reconciliation. Today's hash cannot prove which branch an earlier reader processed. Ordinary history
startup preserves existing data when progress is missing. Only an empty history database can bootstrap automatically.

Ordinary payment history scans cannot resume with a wallet, deposit or withdrawal above the saved scan height. Even a
matching scan hash cannot identify the branch that supplied those rows. Payment history signs and credits nothing, so
[ADR 0024](0024-repair-only-verified-payment-history.md) lets it replace its records after a fork and archive the old
ones. It keeps no stop. The stops below apply to the other readers.

If Bitcoin Core knows a saved header above its active tip, wait for the node to catch up. If a different block is active
at that height, preserve the old effects and stop. An active header can identify a changed parent or successor. Keep the
scan position and its path to the last dependency protected until the new position commits. A later failed lookup or the
return of the original block cannot erase a confirmed replacement. A change confined to new work only requires a retry.

The detectors may discard unread headers above all consumed evidence after rechecking the retained path. External sync
can persist an executed deposit before assigning it to a batch, even while the Bitcoin reader waits for a reply. A gap
in the detector's headers can hide an earlier replacement. Before clearing the marker, check for executions above the
reader's scan position or with an unknown Bitcoin height. Either blocks cleanup. Even a matching detector header cannot
establish which block supplied a deposit executed independently through L2 sync. This follows the
[recovery decision](0014-repair-only-reversible-provable-steps-and-inspect-read-only.md).

Older readers could count wrong-network addresses and skip malformed members. A replay can therefore choose different
wallets. Stop older writers before migration. Reconcile earlier approvals and verify agreement across the four roles
before allowing a bridge change.
[ADR 0015](0015-verifier-set-at-proof-inclusion-decides-finalization.md) fixes the verifier set at proof inclusion and
rejects a rotation while an earlier proof remains open. Enforcing both rules from the same Bitcoin history remains
separate work. Until then, keep approvals out of Bitcoin while any earlier proof is open. A code upgrade cannot repair
missed payments or release a withdrawal hold.

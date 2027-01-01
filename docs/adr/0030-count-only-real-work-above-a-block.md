---
status: accepted
date: 2027-01-01
---

# Count only blocks with real work, and ask Bitcoin once per process

This changes which blocks [ADR 0009](0009-observe-at-the-tip-and-act-behind-maturity-depth.md) counts and what
[ADR 0023](0023-check-bridge-proposals-at-the-approval-block.md) checks right before a scan commits. It also removes the
separate reorg detectors that [ADR 0008](0008-one-bitcoin-reader-per-node-owns-reorg-recovery.md) set out to replace.

## Problem

Testnet4 accepts a block at minimum difficulty once 20 minutes pass without another. Anyone can mine such a block, and
one block with real work replaces a long run of them. Via counted 12 blocks on testnet4 and treated each as equal
evidence. A deeper reorg replaces blocks it has already acted on, and each one needs manual repair.

A replay of 15,013 tip changes that one testnet4 node logged in 47 days shows where the work is. None of the 4,030
branches that lost contained a single block above the minimum difficulty.

| Rule | Times a used block was replaced | Mean wait | 95% | Longest |
| --- | --- | --- | --- | --- |
| 12 blocks | 7 | 1.5 h | 2.9 h | 7.1 h |
| 24 blocks | 0 | 3.2 h | 5.0 h | 7.4 h |
| 1 block with real work | 0 | 0.9 h | 3.0 h | 7.4 h |
| **2 blocks with real work** | **0** | **1.9 h** | **4.8 h** | **9.4 h** |

The [Bitcoin backbone analysis](https://eprint.iacr.org/2016/1048) measures security for a varying difficulty in
accumulated difficulty, not in blocks. Bitcoin Core likewise compares the work of two branches.

## Decision

1. **Settled.** A block is settled when enough counted blocks follow it. On testnet4 two blocks with real work must
   follow. A block at minimum difficulty does not count unless it is the first of a difficulty period, where the
   20-minute exception does not apply. The rule is fixed in code. On other networks every block counts and
   `block_confirmations` sets the number, as before.
2. **One answer per process.** `BitcoinClient::head` keeps the headers from the tip down to the settled block. The
   clients of one process share it, so a new block costs them one header request. The sender's metrics keep their own,
   as [ADR 0001](0001-isolate-btc-inscription-observability.md) requires. It fails when Bitcoin does not answer and
   never returns an answer that was older than the caller allows when it asked. It also checks that Bitcoin serves the
   configured network.
3. **Readers judge, others wait.** A reader scans up to the settled block. Only a reader, or the same check at startup,
   records that Bitcoin replaced a saved block. The signer, the proof verifier and the senders act only while the saved
   position is the settled block, and ask again right before each signature, verdict, broadcast and reveal. Otherwise
   they wait. A sender may always record that its own reveal has settled.
4. **No detectors.** The two detectors, the verifier's reverter and their unread headers are gone. A stop always
   concerns saved work and always needs an operator.
5. **A vote needs only its proof on Bitcoin.** The main node counts a vote when the proof is mined in the same block or
   an earlier one. It no longer depends on when the sender records its own confirmation. If Bitcoin has dropped the
   proof, the vote is skipped so the sender can publish the proof again.

## Consequences

- A testnet4 action waits a little longer on average and up to several hours when few real blocks arrive. Signing
  continues with the wallets of the settled block during such a gap. A wallet change needs its own settled approval.
- The check before a commit no longer walks the saved path again. On testnet4 two real blocks would have to disappear
  and return within one scan to pass it unseen, elsewhere `block_confirmations` blocks. For a later proposal above the
  settled block one real block is enough.
- The longest wait of one block in the replay was 9.4 hours. Alert when the settled block has not moved for 12.
- A reader still depends on a later proposal that made it reject an approval. That proposal can sit in a block at
  minimum difficulty, so one real block can replace it and stop the reader. It takes an approval mined before its own
  proposal.
- `withdrawal_fulfillment_confirmations` counts from the last block the verifier read. 1 means final once read.
- Two real blocks could still be replaced. The reader then stops, as it did before.
- If testnet4's own difficulty ever falls to the minimum, only one block in 2016 counts and nothing settles for weeks.
  The alert shows it, and the rule then needs another look.
- A test network without the 20-minute exception does not need the special rule. Testnet3 has the exception too. Via
  does not run there, and every block still counts.

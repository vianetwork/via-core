# When a Bitcoin vote reaches the reader before local confirmation

**Design research, 26 December 2026.** The current vote rule stays in place. This note proposes a change for later
review. It does not authorize a new tally, storage migration or replay of history.

A proof appears in Bitcoin block 100 and a verifier votes for it in block 101. The main node scans both blocks before
its sender records the proof as confirmed. It advances its checkpoint past the vote. The sender catches up a second
later. Restarting the reader does not bring that vote back.

**Recommendation.** Keep evidence of an authorized proof and its subsequent votes as the reader sees them. Wait for the
remaining local checks before counting. A vote from an earlier block than its proof has a different meaning. Never use
later knowledge of a proof to move it ahead of that vote.

**Update, 29 December 2026.** Order within one block no longer decides. Testnet blocks 112450 and 113175 each hold two
votes that stand before their proof. The verifier skipped them on a fresh read, so batches 48 and 75 could never become
final there. The main node counts such votes. Bitcoin can swap two transactions when it replaces a block, and each vote
names its exact proof by transaction ID. The verifier now counts a vote in the same block as its proof in either order.
A vote from an earlier block than its proof stays skipped. The text below describes the revision studied before this
change.

## What determines the result today

- The
  [main reader](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/node/via_btc_watch/src/message_processors/votable.rs#L12-L62)
  looks up the proof and its batch on Bitcoin, then checks the
  [sender's confirmed history row](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/lib/dal/src/via_blocks_dal.rs#L308-L332).
  A confirmation committed during the lookups can count. An unconfirmed reference is skipped, including when its lookup
  failed. A read failure for a locally confirmed proof instead holds the scan. The
  [restart and failure tests](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/node/via_btc_watch/src/test/checkpoint.rs#L631-L706)
  exercise both outcomes.
- The
  [sender](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/node/via_btc_sender/src/btc_inscription_manager.rs#L191-L233)
  writes the reveal history **after** the
  [broadcast](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/lib/via_btc_client/src/inscriber/mod.rs#L189-L214).
  The
  [confirmation update](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/lib/dal/src/via_btc_sender_dal.rs#L229-L275)
  identifies a history row and records time. Neither establishes the reveal's block, position or continued membership. A
  crash before recording the reveal can leave even the local binding missing.
- The
  [verifier](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/via_verifier/node/via_btc_watch/src/message_processors/verifier.rs#L18-L77)
  processes proof and vote messages in order. It needs a locally recorded proof, so
  [reversing two transactions in one block changes the result](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/via_verifier/node/via_btc_watch/src/test/checkpoint.rs#L132-L163).
  It still needs its local proof verdict to finalize.
- The
  [external node](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/bin/via_external_node/src/node_builder.rs#L591-L603)
  also reaches
  [vote processing](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/node/via_btc_watch/src/lib.rs#L100-L136).
  Its builder has no main sender to supply that confirmation. Its
  [batch status updater](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/node/node_sync/src/batch_status_updater/mod.rs#L194-L214)
  uses finalization reported by the main node. Do not design a queue that requires an absent local writer.

Even with perfect polling, depth settings can make the delay predictable. Let the proof and vote heights be `p` and `v`,
the
[reader offset](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/lib/via_btc_client/src/client/chain.rs#L36-L40)
be `W` and the
[sender's required confirmation count](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/lib/via_btc_client/src/client/mod.rs#L141-L151)
be `S`. At the first possible scan of an active vote the tip is `v + W`. The proof then has `1 + v - p + W`
confirmations. If `S` exceeds that number, the sender cannot be ready yet. Otherwise polling, outages or a retired
sender can still delay it. This describes the current implementation.
[ADR 0009](../adr/0009-observe-at-the-tip-and-act-behind-maturity-depth.md) separates reversible observation from
maturity for irreversible actions.

## Options

| Approach                                               | What it buys                                                                                                          | What it costs or misses                                                                                                                                   |
| ------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Keep skipping                                          | No new storage or compatibility change                                                                                | A late local update can permanently lose a vote. Monitoring can reveal loss but cannot restore it.                                                        |
| Pause the scan until confirmation                      | Reuses the existing checkpoint and confirmation rule                                                                  | One unresolved proof stops unrelated deposits and rotations. A missing sender may never unblock it.                                                       |
| Check all sender history and prove inclusion on demand | Smallest candidate without new persistent state                                                                       | Changes the depth gate, misses a crash before history insertion and may require old blocks and a long header walk.                                        |
| Store only waiting votes                               | Preserves a separate sender gate through restarts                                                                     | Still needs proof of order and membership, a durable retry trigger, duplicate handling and removal on recovery. A size or age limit can reintroduce loss. |
| Retain ordered evidence and derive the count           | The same rule works before and after restart and across different arrival schedules. Each proof can be resolved once. | Needs storage and recovery changes, a coordinated upgrade and an explicit historical baseline.                                                            |
| Replay a historical range                              | Can repair a specific known gap                                                                                       | Requires trusted bounds, original wallets, archived blocks and reconciliation of any previous effects. Reserve this for separately approved repair.       |

The smallest alternative deserves a closer look. Via already checks a
[referenced transaction and its path](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/lib/via_btc_client/src/client/chain.rs#L448-L519)
for [bridge approvals](../adr/0023-check-bridge-proposals-at-the-approval-block.md). That helper requires a mined
transaction. Applying it unchanged to an unmined proof could stall the whole reader. Its block-level check allows either
order within a block. The verifier needs proof first. Replacing the confirmation flag with that helper would decide more
than the timing question.

## What established implementations can supply

I checked the following source and tests at the linked revisions. The donor tests were read, not run.
[Ethereum's client documentation](https://ethereum.org/developers/docs/nodes-and-clients/) describes the consensus
clients. [Cosmos documents CometBFT's role](https://docs.cosmos.network/sdk/latest/learn/intro/overview). Via already
has an inherited
[Era event reader](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/node/eth_watch/src/lib.rs#L214-L236).
None of the four implementations has Via's complete contract.

- **ZKsync Era.** Its
  [priority operation processor](https://github.com/matter-labs/zksync-era/blob/438a5e2fda4e53b2c7fb3809e6a88b4b6aef86c8/core/node/eth_watch/src/event_processors/priority_ops.rs#L76-L114)
  accepts a prefix. Its
  [watcher](https://github.com/matter-labs/zksync-era/blob/438a5e2fda4e53b2c7fb3809e6a88b4b6aef86c8/core/node/eth_watch/src/lib.rs#L237-L259)
  saves the next block per processor and chain, tested with
  [gradual gateway progress](https://github.com/matter-labs/zksync-era/blob/438a5e2fda4e53b2c7fb3809e6a88b4b6aef86c8/core/node/eth_watch/src/tests/mod.rs#L716-L760).
  Keep the rule that progress must cover the evidence consumed. Via currently shares one Bitcoin checkpoint across
  message types. A per-processor wait would change ownership and recovery.
- **Lighthouse.** The
  [attestation queue](https://github.com/sigp/lighthouse/blob/b31bb4ede94963a33392ab1925f530650dd70ea0/beacon_node/beacon_processor/src/scheduler/work_reprocessing_queue.rs#L631-L693)
  indexes work by the missing block. It drops new work at
  [16,384 entries](https://github.com/sigp/lighthouse/blob/b31bb4ede94963a33392ab1925f530650dd70ea0/beacon_node/beacon_processor/src/scheduler/work_reprocessing_queue.rs#L96-L103),
  retries on
  [arrival](https://github.com/sigp/lighthouse/blob/b31bb4ede94963a33392ab1925f530650dd70ea0/beacon_node/beacon_processor/src/scheduler/work_reprocessing_queue.rs#L1018-L1103)
  or
  [timeout](https://github.com/sigp/lighthouse/blob/b31bb4ede94963a33392ab1925f530650dd70ea0/beacon_node/beacon_processor/src/scheduler/work_reprocessing_queue.rs#L1315-L1380)
  and uses a
  [12 second delay](https://github.com/sigp/lighthouse/blob/b31bb4ede94963a33392ab1925f530650dd70ea0/beacon_node/beacon_processor/src/scheduler/work_reprocessing_queue.rs#L55-L60).
  The
  [release and pruning tests](https://github.com/sigp/lighthouse/blob/b31bb4ede94963a33392ab1925f530650dd70ea0/beacon_node/beacon_processor/src/scheduler/work_reprocessing_queue.rs#L2070-L2164)
  exercise delayed work. Attestations carried in blocks also have a
  [block import path](https://github.com/sigp/lighthouse/blob/b31bb4ede94963a33392ab1925f530650dd70ea0/beacon_node/beacon_chain/src/block_verification.rs#L1779-L1790).
  Via cannot rely on another delivery after the reader commits.
- **Prysm.** Its
  [current queue](https://github.com/OffchainLabs/prysm/blob/536398569e03cf34f2cfd6d171ff0c47690d3e18/beacon-chain/sync/pending_attestations_queue.go#L32-L75)
  retries a block's attestations when the block, state and fork choice are ready. The
  [insertion path](https://github.com/OffchainLabs/prysm/blob/536398569e03cf34f2cfd6d171ff0c47690d3e18/beacon-chain/sync/pending_attestations_queue.go#L514-L541)
  counts pending entries across roots, checks duplicates for one root and drops new work at 32,768 entries. It
  [prunes after an epoch](https://github.com/OffchainLabs/prysm/blob/536398569e03cf34f2cfd6d171ff0c47690d3e18/beacon-chain/sync/pending_attestations_queue.go#L590-L623)
  and
  [tests expiry, duplicates and overflow](https://github.com/OffchainLabs/prysm/blob/536398569e03cf34f2cfd6d171ff0c47690d3e18/beacon-chain/sync/pending_attestations_queue_test.go#L1315-L1392).
  The
  [older 10,000 limit](https://github.com/OffchainLabs/prysm/blob/ea3fbe48b48170e7f7252fbc15e9591d462a0f87/beacon-chain/sync/pending_attestations_queue.go#L26-L33)
  is stale. Reuse the exact dependency key and revalidation, avoid a growing collection in memory.
- **CometBFT.** Its
  [evidence pool](https://github.com/cometbft/cometbft/blob/3cab722c416e49ba3354d1ea8e3f0be5a5321344/evidence/pool.go#L136-L170)
  checks and stores pending evidence. It
  [recovers from the database](https://github.com/cometbft/cometbft/blob/3cab722c416e49ba3354d1ea8e3f0be5a5321344/evidence/pool.go#L70-L86)
  and
  [tests a fresh pool over the same store](https://github.com/cometbft/cometbft/blob/3cab722c416e49ba3354d1ea8e3f0be5a5321344/evidence/pool_test.go#L306-L351).
  That restart test is the closest model. Its
  [expiry policy](https://github.com/cometbft/cometbft/blob/3cab722c416e49ba3354d1ea8e3f0be5a5321344/evidence/pool.go#L265-L283)
  and in-memory list do not fit a payment system that needs durable history.

[General gossip limits](https://github.com/ethereum/consensus-specs/blob/b7568632697193ad344fb4146e6596f7c37fc225/specs/phase0/p2p-interface.md#L603-L609)
and
[optional queuing for unknown blocks](https://github.com/ethereum/consensus-specs/blob/b7568632697193ad344fb4146e6596f7c37fc225/specs/phase0/p2p-interface.md#L1031-L1040)
explain the Ethereum choices. The Bitcoin messages here already have a durable order. **No queue code is a direct fit.**
Reuse Via's ordered scanner, role filtering and transaction boundaries. Keep role-specific scheduling and any database
changes outside the shared parser.

## What must be preserved

1. Capture the valid proof reveal, its referenced batch and the voter on the accepted chain. The
   [scanner](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/lib/via_btc_client/src/indexer/mod.rs#L82-L122)
   already processes system transactions in block order and checks
   [role eligibility](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/lib/via_btc_client/src/indexer/mod.rs#L219-L245).
   Keep the actual Bitcoin transaction index for proof and vote. The
   [two message constructors](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/lib/via_btc_client/src/indexer/parser.rs#L894-L950)
   leave it unset. An ordinal in a filtered list is insufficient for independent replay.
2. Require the exact proof in the vote's block or an earlier one on one verified path. Record each block's height and
   hash with its transaction ID and index. Check the original payload on replay. A re-mined transaction has a new
   position. Preserve the distinction between an unknown reference and an unavailable read for required evidence. Never
   queue arbitrary unknown IDs.
3. Keep the sender binding and maturity gates while their removal is undecided. Commit evidence with the checkpoint.
   Recompute the same tally on new evidence, local readiness and restart. Serialize the recomputation with reader
   progress and cover both orders of concurrent commits. A one-shot notification can be lost. Missing binding,
   historical keys or proof position must never make a vote count.
4. Implement [ADR 0015](../adr/0015-verifier-set-at-proof-inclusion-decides-finalization.md) before broadening
   eligibility. Use the verifier set through height `p - 1` for both voters and threshold. Count once per voter for one
   exact proof. The
   [main insert and count](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/lib/dal/src/via_votes_dal.rs#L10-L70)
   deduplicate per proof but total by batch ([#454](https://github.com/vianetwork/via-core/issues/454)). A second proof
   for the same batch must not inherit the first proof's votes. Test conflicting votes explicitly, including an earlier
   vote learned last. Normalize the
   [main raw txid](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/node/via_btc_watch/src/message_processors/votable.rs#L21-L47)
   and the
   [verifier's reversed bytes](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/via_verifier/lib/via_verifier_types/src/utils.rs#L4-L8)
   with an asymmetric fixture.
5. On replacement, follow [ADR 0013](../adr/0013-keep-evidence-membership-and-derived-state-apart.md). Remove membership
   only for displaced positions. Recompute derived state and retain evidence, holds and signed history. Stop for
   reconciliation when prior effects may already be irreversible. A new reader cannot reconstruct votes absent from its
   starting store without a separately approved baseline or replay.

## Resource check

The current
[vote lookup](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/lib/via_btc_client/src/indexer/mod.rs#L181-L216)
reads the proof and batch once per well-formed vote. Three votes for one proof cost six transaction lookups before
retries. Reusing verified scan evidence can avoid those repeated reads if the batch was also resolved during the scan.
Reading the batch once per proof would cost one lookup instead. Either saving is conditional on preserving the existing
validation. Moving the local confirmation check before the reads would change the tested timing rule.

I used a disposable PostgreSQL 18.7 database with 8 KiB pages to compare record sizes. These are **synthetic
allocations** for 10,000 proofs, one per batch, with one vote per voter. Each column includes heap and primary index
storage. The final column is extra space for a separate queue if every tenth proof is late.

| Voters per proof | Vote rows today | Proof positions plus vote evidence | Separate waiting rows only |
| ---------------- | --------------: | ---------------------------------: | -------------------------: |
| 3                |        6.93 MiB |                          10.35 MiB |                   0.90 MiB |
| 16               |       36.83 MiB |                          46.70 MiB |                   4.54 MiB |

To reproduce, copy the
[vote table's columns and primary key](https://github.com/vianetwork/via-core/blob/0a1bc65dd47c8b7c47e84c51ec5e5b673fbc4b82/core/lib/dal/migrations/20241209150000_create_via_votes.up.sql)
to an empty temporary table. Compare it with the following sizing model.

- One proof row has a 32-byte ID as key, a 64-bit batch number, a 64-bit height, a 32-byte block hash and a 32-bit
  transaction index.
- One receipt has a 32-byte proof ID and 42-character voter as key, a boolean decision, a 32-byte vote ID, a 64-bit
  height, a 32-byte block hash and a 32-bit transaction index. The waiting sample uses the same rows for batches
  divisible by ten.
- Use sequential fixed-width synthetic byte strings and insert in batch and voter order, with indexes present. Run
  `ANALYZE` and sum `pg_total_relation_size` for each alternative. For the proof model the average row sizes from
  `pg_column_size` were 120 and 184 bytes. Both a batch lookup and an exact proof lookup used a single index search at
  both voter counts.

This compares equal complete histories. It omits secondary indexes, full payload retention, alternate inclusions,
invalidations, write-ahead logging and migration overlap. The waiting rows alone cannot prove order. Do not budget a
deployment from these figures. A separate in-memory queue would consume space proportional to unresolved work and lose
it on restart. The evidence approach can process one scan group at a time. CPU time, peak resident memory, lock
duration, reads from a pruned Bitcoin node and recovery costs need measurement against a working implementation.

## Decision before implementation

In a separate nine-case SQL exercise, the rule compared the proof and vote positions, required the exact proof and both
blocks on the accepted path, then checked sender readiness. An earlier proof with a late confirmation left the vote
waiting. Restoring readiness made it count. Only the proof-first order passed within one block. A later, unknown or
different proof and replacement of either block all left the vote out. These were synthetic inputs to the proposed rule.
The current reader still follows the restart tests above.

Start with prospective evidence only. Keep the existing confirmation requirement for counting until the common maturity
and exact-proof rules are in place. Decide how to handle a missing sender binding, conflicting votes and pre-upgrade
history separately. In particular, a vote backed by an earlier canonical proof must never be treated like a vote for a
proof that was only mined later.

Before changing acceptance, replay both confirmation orders, a crash between broadcast and recording, restart with
pending evidence, same-block ordering, duplicate and competing proofs, a verifier rotation, replacement of either block
and re-inclusion of the same transaction. Compare the three node roles and their durable effects. Stop the upgrade if
they can silently disagree. No live chain history or deployed configuration was inspected for this study.

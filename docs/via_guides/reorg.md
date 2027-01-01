# Reorg handling

A reorganization replaces Bitcoin blocks. The replacement can have the same height as the old block and authorize a
different bridge. Until the reader can verify its saved position, preserve the database and withhold new work that
depends on it. Restarting a service cannot establish which branch produced a payment.

## Which blocks count

The main node, external node and verifier process blocks through the settled block, the highest one with enough blocks
above it. On most networks `block_confirmations` sets how many. A setting of 12 puts 12 more blocks above the last
eligible block. Testnet4 ignores the setting and requires two blocks with real work. Its minimum-difficulty blocks cost
almost nothing to mine, so they do not count, except the first block of a difficulty period. See [ADR
0030](../adr/0030-count-only-real-work-above-a-block.md). A few hours without a new settled block are normal on
testnet4. Payment history reads through the tip. A one-block reorganization can therefore affect history.

The reader saves a block's height and hash in the same transaction as the effects of the scan. A proposal mined after
its approval matters even though the reader rejects it. For example, an approval in block 43 can be rejected because the
proposal was mined in 44. If only 44 disappears, that decision loses its evidence. The reader keeps the furthest such
dependency until its scan position reaches it. This dependency can be at the tip even for a reader that waits for
confirmations. This applies to bridge changes and, on the main node and verifier, protocol upgrades. A later proposal
needs a new approval. If the proposal is unavailable or unmined, the reader waits for evidence and retries.

## What happens after a fork

- The running reader retries from its saved position if Bitcoin RPC is unavailable, if the tip falls during verification
  or if a scan cannot establish a single chain. A confirmed replacement of saved work takes precedence.
- A fork above the settled block usually touches nothing the node has read. It needs no recovery and leaves no marker.
  The exception is a saved later proposal, which can be as high as the tip. Replacing it stops the reader.
- If a fork replaces a saved block or a saved dependency, the reader keeps a recovery marker in `via_l1_reorg` and
  stops. Only an operator can remove it. The reader writes it, and so does the same check at startup. The signer, the
  proof verifier and the senders wait when Bitcoin disagrees with the saved position. The running main node can still
  execute deposits already in its queue. Reconcile those deposits along with work that was signed, sent or executed.
- The [payment history reader](../../via_indexer/README.md#when-bitcoin-replaces-a-block) replaces its own records in
  one transaction and keeps no marker. The old records remain visible until it commits. It refuses a fork of more than
  100 saved blocks or a history that differs from its ledger, writes nothing and repeats the reason in its log.
- If the main server or a default external node finds a marker or a replacement of saved work on startup, the process
  exits. Its API stays unavailable, as does the main server's sequencer. This includes starting the state keeper on its
  own. If a running reader cannot write the marker, it tries again first on its next poll, even without Bitcoin. After a
  restart a lasting replacement is found again. If Bitcoin has returned to the saved block by then, the saved work is
  valid and the node goes on.
- If a store has only a height, startup cannot establish its branch. Do not copy the current block hash into a legacy
  row. Stop all previous writers before migration and arrange a separately reviewed upgrade.

The [default external-node entrypoint](../../docker/via-external-node/entrypoint.sh) runs database migrations before
starting the reader. Starting the new image against an older store can therefore change the schema and then fail on the
missing scan hash. The new constraint rejects inserts and updates that leave the hash `NULL`. Once a row has a hash, an
old writer can advance its height and leave the previous hash in place. Keep old writers stopped. Switching back to an
old image cannot restore the database. Rehearse the upgrade and a full restore on a copy before starting the new image
on an existing store.

The main and external node migration builds two indexes on `transactions`. Allow time for two table scans while writes
are blocked. The indexes speed up deposit replay and the check for executed deposits below.

Each database uses a transaction lock to coordinate the reader with initialization and recovery. These transactions
require `READ COMMITTED` so a reader that waited for the lock sees the previous owner's writes. A slow Bitcoin RPC can
delay other work under that lock. The lock cannot prevent the Bitcoin chain from changing.

The external node checks every deposit before queuing the L2 block. When sealing it, the node checks again under the
reader lock and keeps the lock through commit. If the evidence has changed, the block rolls back. Reconcile the reader
before restarting sync. Older writers could leave an execution without a sealed block.

## Updating from 28.3 or older

Update every node of a network in one stop, because versions act at different depths. Before starting the new version:

- `via_l1_reorg` is empty on every node. The new version does not clear markers that older detectors left.
- No inscription is unconfirmed, and no unconfirmed request has more than one saved attempt.
- Each saved position is at or below the block that the new version calls settled. A higher position loses nothing, but
  the node waits until Bitcoin gets there.

## A vote is waiting for Bitcoin

The main and external nodes check whether this node sent the proof. The verifier checks whether it recorded the proof
for voting. If a reader knows the proof and Bitcoin gives no usable answer about it or its batch, the reader leaves the
whole scan uncommitted and tries again on the next poll. Later deposits can wait behind that vote. Check the transaction
ID in the error, Bitcoin RPC availability and the transaction index on the reader's Bitcoin node.

An unknown proof or a transaction of the wrong kind still gets skipped. So does a vote for a different batch than the
one recorded locally. If one request has several saved attempts, only votes for the confirmed one count. A vote counts
if its proof is mined in the same Bitcoin block or an earlier one. A vote mined before its proof is skipped. On the main
node that includes a proof that Bitcoin no longer has at all, because the sender can publish it again only after the
reader moves on. When the sender records its own confirmation makes no difference.

Check outstanding proof inscriptions before retiring a sequencer. A sender with the retired address still records
confirmations, but it cannot publish again an inscription that Bitcoin dropped.

## An inscription is overdue

The [batch and vote senders](../adr/0029-save-inscriptions-before-broadcast.md) save one signed commit and reveal before
dispatch. Check both Bitcoin transaction IDs, the sender wallet, the reader position and any recovery marker. The saved
height records admission. The node may have crashed before sending either transaction. If a pair cannot confirm, later
work can wait indefinitely. Preserve the history even when neither transaction is visible to the local Bitcoin node. An
earlier submission may still confirm.

The verifier checks the proof again after sending the commit. If a replacement removed the vote, the verifier withholds
the reveal. Its signed bytes and funding inputs stay reserved. A new vote needs other funds. Before upgrading, reconcile
any sends the previous version may have broadcast without recording, and investigate multiple attempts for a single
unconfirmed request. Never delete an attempt to force a new signature.

## Read-only checks

On each main, external or verifier database, inspect the scan position and any recovery marker. A marker means that
Bitcoin replaced saved work. This version always writes batch number zero, which does not say which batch is affected.
The gauges `via_server_btc_watch_stopped_at` and `via_verifier_btc_watch_stopped_at` show the replaced height while the
process runs, or zero. A process that finds a marker at startup exits, so watch the service as well. `settled_block`
with the same prefixes shows the last settled height.

```sql
SELECT module, last_indexer_l1_block, last_indexer_l1_hash, required_l1_block, required_l1_hash, updated_at
FROM via_indexer_metadata
WHERE module IN ('via_btc_watch', 'via_btc_withdrawals');

SELECT l1_block_number, l1_batch_number FROM via_l1_reorg ORDER BY l1_block_number;
```

On the main or external node, check for executed priority transactions beyond the scan position or without a known
Bitcoin height. A missing batch number can mean the miniblock has already been saved. A row here needs reconciliation
before any repair.

```sql
SELECT l1_block_number, miniblock_number, l1_batch_number, priority_op_id
FROM transactions
WHERE is_priority
  AND (miniblock_number IS NOT NULL OR l1_batch_number IS NOT NULL)
  AND (l1_block_number > (SELECT last_indexer_l1_block FROM via_indexer_metadata WHERE module = 'via_btc_watch')
       OR (priority_op_id IS NOT NULL AND COALESCE(l1_block_number, 0) <= 0))
ORDER BY l1_block_number, miniblock_number
LIMIT 20;
```

For the history database, use the [history checks](../../via_indexer/README.md#if-payment-history-stops-updating).
Compare each saved block and dependency with Bitcoin Core on the correct network. For each hash, `getblockheader` should
report the saved height and positive confirmations. If confirmations are `-1`, check `getblockhash` at that height. A
different hash confirms replacement. An out-of-range height can mean the node is still catching up. If a lookup fails or
the original hash is active again, check synchronization and retry only if there is no recovery marker. A successful
reply can already have established a replacement, even if a later request failed. Preserve any existing marker. The
history database has no marker and always retries.

A running reader retries an inconclusive check. During startup the same check can cause the service to exit before its
metrics start. Check the supervisor's restart limit and confirm the service resumes once Bitcoin Core has caught up.

Pick a height at or below the lowest verified scan position. Confirm the readers agree on the block hash there. Run this
query on each database with the same height in place of 43. The result gives the opening wallets for the next block.
Check all four roles. The result alone cannot establish that the saved chain is correct.

```sql
SELECT DISTINCT ON (role) role, address, l1_block_number, tx_hash
FROM via_wallets
WHERE l1_block_number <= 43
ORDER BY role, l1_block_number DESC, id DESC;
```

Keep the results and service logs for the operator handling recovery. Preserve payments, approvals, votes, withdrawal
holds and signed transactions. Never clear a marker, change a scan position, release a wallet binding or run an L2
rollback to force Bitcoin progress. A pending Bitcoin reorg blocks the main node's L2 reverter.

## Verifier

A saved bridge change does not transfer withdrawal authority. The verifier checks the configured wallet and the existing
withdrawal binding before reconciliation. A mismatch pauses processing even with signing disabled. Follow the
[withdrawal cutover guide](../../via_verifier/README.md#withdrawal-processing-and-coordinated-cutover).

### Verifier progress and proof-gap pause

If a sequencer proof has a missing parent, the verifier keeps `via_btc_watch` at the last complete scan. Proofs, votes,
deposits and protocol upgrades wait there. After checking the Bitcoin branch, the reader can still save wallet changes,
payment observations and holds. The temporary `via_btc_withdrawals` row records how far those checks got. While it
exists, the verifier pauses voting, signing, submission and payment reconciliation. A wallet mismatch or unavailable
Bitcoin evidence can also stop observation.

Alert on `via_verifier_btc_watch_proof_continuity_blocked == 1`. The gauge stays set while proofs catch up, even after
the missing proof is restored. Check the two rows above even if HTTP health is green. Preserve both positions, their
required blocks, payment evidence and signing history. Keep Bitcoin block bodies available from the earlier position. A
shorter local chain pauses recovery. A confirmed replacement affecting either position or its dependencies requires
reconciliation.

Find out which proof is missing and why. A restart retries proof history in groups of up to 50 blocks, using the wallets
at the start of each group. A persistent gap leaves the payment position intact and observation can continue. When both
scans reach the same block, one transaction removes the temporary row and retains the furthest required block.
Reconciliation can resume on the next poll. Never advance a position, delete the temporary row or mark a batch final by
hand. Repairs to the stored prefix need separate approval and a rehearsal on a copy. See [ADR
0010](../adr/0010-commit-each-scan-group-with-its-position.md#interim-verifier-behavior).

If the verifier reports that it cannot locate an executed protocol upgrade, a replacement would remove verified batches
and an older execution has no recorded batch. Keep the database and batch data intact. Check the first upgrade log
against the registered transaction hash and the accepted proof history. Arrange a reviewed repair before resuming. Do
not clear the execution flag or guess a batch number. [ADR
0026](../adr/0026-pause-new-patches-of-registered-protocol-versions.md) describes which execution records the verifier
can safely rewind.

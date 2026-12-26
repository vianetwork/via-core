# Via Bitcoin history indexer

The indexer records deposits and withdrawal outputs from Bitcoin. It computes the corresponding Via transaction hash for
each deposit. For withdrawals, the Bitcoin transaction ID and output number identify each payment. Several outputs can
carry the same withdrawal reference.

History follows the Bitcoin tip. A deposit can appear before Via credits the account. A withdrawal output can appear as
soon as the reader sees its Bitcoin block. Neither observation guarantees the block will stay on the active chain.

## Checkpoints and wallet changes

The scan position records the height and hash of the last Bitcoin block the indexer finished. A scan starts with the
wallets in effect after that block. If block 43 changes the bridge, the old wallet still covers every payment in 43. The
indexer saves payments, wallets and the scan position together. Block 44 uses the new wallet. Two eligible changes to
the same role in one block cancel each other, even when they name the same address.

Use a Bitcoin node that serves historical transactions and full blocks. With Bitcoin Core, enable `txindex=1` and let
the transaction index finish syncing. On restart, the indexer looks up the configured bootstrap transaction by its
Bitcoin ID. It checks the block, wallets, and normalized transaction ID against the saved history. Input scripts can
make these two IDs differ. If Bitcoin cannot supply the transaction, restore access before restarting. A different
configured transaction prevents startup. Correct the configuration. If the same verified bootstrap no longer matches its
saved block, the indexer records a stop even if the original branch returns.

If a funding transaction is missing, the reader retries from its saved scan position. Unreadable withdrawal metadata on
a bridge spend can also stall deposits. The reader skips an ineligible wallet instruction. In particular, a bridge
proposal needs a nonempty set of distinct
[eligible verifiers](../docs/adr/0023-check-bridge-proposals-at-the-approval-block.md). An invalid proposal cannot
cancel a valid one in the same block.

### Scan stalls with `Cannot verify bridge proposal`

An approval in 43 can use a proposal mined through the end of 43. If the proposal first appears in 44, the indexer keeps
the old bridge and moves past 43. It saves the hash of 44 as evidence until it scans that block. Governance can issue a
new approval.

An unconfirmed proposal, a missing block or inconsistent evidence stalls the scan. The reader retries, so deposits and
withdrawals can fall behind. Check the proposal ID and approval height in the log against Bitcoin Core's active chain.
Check the transaction index and block availability. If the proposal never confirms, escalate to the indexer maintainer.
Upgrading cannot recover payments missed by an older reader.

## Upgrading the history indexer

Stop all previous writers before migrating. Preserve a consistent backup of the entire database, including the
`via_history_rebuild` schema, sequences and archives. Test the restore on a separate copy. After history starts
recording blocks or repairs, the migration refuses a downgrade. Starting an older image can lose the evidence needed to
recover.

When rehearsing a restore, compare the schema as well as the rows. On PostgreSQL 18, a copied `NOT NULL` constraint can
take the original name during restore. The history migrations give colliding copies distinct names so the restored
catalog matches the backup. Apply all pending history migrations before taking the new backup.

- **New store.** An empty history starts at the configured bootstrap block.
- **Store from before `history_blocks` with a saved hash and dated wallets.** The first start rebuilds from the
  configured bootstrap and compares the saved history. If Bitcoin has already replaced the saved block or its
  dependency, the reader stops first. Without the old ledger it cannot prove the fork point. Preserve the store and
  reconcile separately. Allow time for Bitcoin reads and space for a second copy, indexes and transaction logs. Keep the
  same bootstrap configuration during a repair.
- **Missing or older checksums.** Earlier builds omitted the link from an approval to a later proposal. A ledger with
  such a dependency needs reconciliation if its checksum omits the link, even when no payment changed. Preserve both
  copies. Never fill missing evidence from restored rows. A repair without a matching identifier also stays paused.
- **Missing hash, missing progress or undated wallets.** Preserve the database and arrange separate reconciliation. A
  hash read from Bitcoin today cannot establish which branch an earlier reader processed. A prior stop without matching
  repair records also requires investigation. If only completed repairs and archives remain, restore the missing active
  history from the same backup. The reader cannot treat that database as empty.

The migration owner needs permission to create a schema. Rehearse startup and publication with the intended writer role.
Use `READ COMMITTED` so a writer waiting for the lock sees the previous writer's commit. The reader refuses other
isolation levels. Check `USAGE` on both schemas and their sequences, and `SELECT` on both `history_effects` views.

| Tables                                                       | Writer privileges                      |
| ------------------------------------------------------------ | -------------------------------------- |
| `history_blocks` and `indexer_metadata` in both schemas      | `SELECT`, `INSERT`, `UPDATE`, `DELETE` |
| `deposits`, `withdrawals`, and `via_wallets` in both schemas | `SELECT`, `INSERT`, `DELETE`           |
| `public.history_repairs`                                     | `SELECT`, `INSERT`, `UPDATE`           |
| The four public archive tables                               | `SELECT`, `INSERT`                     |

Even the first block insert needs `UPDATE` because the same statement can fill in a previously verified block. The
writer never needs `TRUNCATE`. Ordinary API queries continue to read the original tables.

### What changes during a repair

A payment can appear as soon as Bitcoin mines it. If Bitcoin replaces the block, the reader records a stop and looks for
the last shared block. It can repair up to **100 replaced blocks**, counting from the last block it relied on. New
blocks above that height do not count. This limit does not delay a payment by 100 confirmations.

A wallet decision can make the replay longer. If an approval in 43 depended on a proposal mined in 44, replacing only 44
requires rechecking 43. The reader replays the affected blocks in batches and verifies the new branch before publishing.
A second fork can change where replay must start.

If the saved position is 41 and the database contains a payment from 43, startup pauses ordinary scans and starts an
independent rebuild. Startup and publication can read every history row. The reader checks counts and
[checksums](../docs/adr/0027-check-payment-history-before-resuming-a-repair.md) so a changed amount or transaction can
be detected even when the number of payments stays the same. Restore both schemas from one consistent snapshot. The
checks cannot prove the origin of a backup or detect an omission by the original reader.

The rebuild must agree on every payment, wallet and block through 41, including later evidence for a wallet decision.
Wallet changes for the same role and height must agree in order. If the copies agree, the reader archives the rows after
41 and publishes the replayed rows. A missing deposit from 39 keeps both copies for comparison. So does a restore adding
payments, wallets or processed blocks beyond the planned replay. A header saved for a later proposal can extend past
that target without counting as a processed block. An operator must resolve any disagreement.

During replay, users can still see the previous history. Successful publication switches the affected rows, wallets and
checkpoint together. It changes no balance, vote, signature or Bitcoin payout.

## If payment history stops updating

Existing records can remain visible while new payments are missing. Before rollout, name a responder and a backup.
Verify that a person receives both a failed-start alert and a stalled-reader alert without watching a dashboard.

1. Check service exits and logs. Startup can fail before metrics or health endpoints start. If a slow `history_owner`
   query is the last message, check whether another reader holds the database lock.
2. Run the read-only query below. Compare the saved height and hash with an independent Bitcoin node on the same
   network. History follows the tip. Investigate a scan position ahead of the tip, one that stays behind as new blocks
   arrive, or a different hash at the same height. A quiet period without payments is normal.
3. If the checkpoint check fails, the reader reports `NaN` for `via_verifier_btc_watch_current_block_number`. Its last
   indexed height still comes from the store. Check RPC connectivity, transaction indexing and synchronization.
4. Use the second query to check replay progress. If it stalls, a conflict appears or the process exits, preserve both
   schemas and escalate to the indexer maintainer.
5. Confirm the saved hash matches and the reader follows new blocks before clearing the alert.

```sql
SELECT last_indexer_l1_block, last_indexer_l1_hash, required_l1_block, required_l1_hash, stopped, updated_at
FROM indexer_metadata
WHERE module = 'l1_indexer';
```

### Is a repair in progress?

Run this read-only query on the history database after migrating. A pending repair keeps `stopped = true`. The visible
scan position stays fixed while the replay height advances toward its target. Before the reader prepares a replay,
`replay_height` and `replay_matches` are null. If either check returns false, a conflict appears or a stop has no
pending repair, preserve both schemas and the logs for investigation. These checks compare the saved positions and
identifiers. Only the reader checks the payments, wallets and Bitcoin branch.

```sql
SELECT p.id, p.rebuild, p.last_indexer_l1_block AS original_height, p.replay_from,
       r.last_indexer_l1_block AS replay_height, p.target, p.conflict, p.started_at,
       (m.stopped AND NOT p.stopped AND (p.rebuild OR p.target = p.last_indexer_l1_block)
        AND p.repair_token = m.repair_token AND p.updated_at = m.updated_at
        AND (p.last_indexer_l1_block, p.last_indexer_l1_hash, p.required_l1_block, p.required_l1_hash)
            IS NOT DISTINCT FROM
            (m.last_indexer_l1_block, m.last_indexer_l1_hash, m.required_l1_block, m.required_l1_hash)
       ) IS TRUE AS stop_matches,
       CASE WHEN p.replay_from IS NOT NULL OR r.module IS NOT NULL THEN
           (NOT r.stopped AND p.repair_token = r.repair_token AND p.replay_from = r.replay_from
            AND p.replay_from BETWEEN 1 AND p.target
            AND r.last_indexer_l1_block BETWEEN p.replay_from - 1 AND p.target
            AND (NOT p.rebuild OR r.last_indexer_l1_block >= p.replay_from)) IS TRUE
       END AS replay_matches
FROM history_repairs p
LEFT JOIN indexer_metadata m USING (module)
LEFT JOIN via_history_rebuild.indexer_metadata r USING (module)
WHERE p.module = 'l1_indexer' AND p.published_at IS NULL;
```

### Startup or scanning reports `Bitcoin history stop unconfirmed`

Hold automatic restarts. After a confirmed replacement, the reader retries a failed stop with the original checkpoint
even if Bitcoin switches back. Let that write finish. The reader exits after the retry succeeds. If the process stops
earlier, a lost commit reply can leave either a committed repair or no stop at all. Preserve the logs, check the saved
position and repair together, and reconcile before restarting.

### A saved block was replaced

A one-block reorganization can affect history. A later proposal can also disappear while the last scanned block remains
active. Check both saved hashes when present. If Bitcoin Core reports `confirmations: -1`, check the active hash at that
height. The node may still be catching up. A different active hash confirms a replacement. A restart can resume a
verified replay. The original branch returning alone cannot clear the stop. If the bootstrap relied on a replaced block,
there are no earlier wallets to start from. Preserve the original setup for reconciliation even if the same transaction
is mined again. Gaps in the stored path, an unavailable common block or more than 100 displaced blocks also prevent
automatic publication. Keep the saved work and logs for [read-only investigation](../docs/via_guides/reorg.md). Never
clear a stop by hand or guess a hash.

### Startup stops with `Missing or zero history checkpoint` or `Invalid history checkpoint`

The indexer found existing rows without a usable scan position. Check `indexer_metadata.last_indexer_l1_block` and
verify that both schemas came from the same backup. Preserve the entire database for recovery. Guessing a height can
skip payments.

### Startup stops with `Undated wallet in via_wallets`

An older reader could save the wallet approved in block 43 while its checkpoint still said 41. Resuming with that wallet
would miss payments to the old wallet in blocks 42 and 43. One undated row prevents a normal restart, even if newer rows
have heights or the checkpoint is missing. Payments and wallets stay intact. If Bitcoin has replaced a saved block, the
reader records the stop before checking the wallets.

Run this read-only query on the history database.

```sql
SELECT role, count(*) AS undated_wallets
FROM via_wallets
WHERE l1_block_number <= 0
GROUP BY role;
```

Preserve the database and review recovery separately. Retrying cannot supply the missing heights. Do not assign a height
from insertion order or enable `restart_indexing` just to clear the error.

## Reindexing

**Setting `restart_indexing=true` deletes the active history, block records and wallets, including undated rows.** Leave
it off during ordinary restarts. A pending repair blocks this reset. A reset preserves earlier archives, restores the
bootstrap wallets and scans from the next block. It ignores `start_l1_block_number` because a partial replay could start
with the wrong wallets.

Stop other history readers before a reset. Updated readers take the same database lock for scans and startup, but older
readers can still overwrite the reset checkpoint. If any bootstrap role has no addresses, the reset fails and the
previous history stays intact.

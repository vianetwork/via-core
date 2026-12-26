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

Use a Bitcoin node with full blocks and a synced transaction index (`txindex=1`). On restart the indexer fetches the
configured bootstrap by Bitcoin transaction ID and checks its block, wallets and normalized ID against history. Input
scripts can make the IDs differ. Restore access or correct a changed configuration before restarting. If the verified
bootstrap no longer matches the saved block, the reader records a stop even if the original branch returns.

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

Stop previous writers and back up the entire database, including `via_history_rebuild`, sequences and archives. Rehearse
a restore on a separate copy. Compare rows and schema. On PostgreSQL 18 the migrations give copied `NOT NULL`
constraints distinct names so they survive a restore. Apply all migrations before the next backup. Once blocks or
repairs exist, downgrade is blocked. An older image can lose evidence.

- An empty store starts at the configured bootstrap. Keep that configuration throughout recovery.
- A store that predates `history_blocks` needs dated wallets and a saved hash for comparison from bootstrap. Allow time
  for Bitcoin reads and space for a second copy, indexes and transaction logs. If Bitcoin already replaced the saved
  block or a dependency, the reader stops. Without a ledger it cannot prove the fork point.
- If progress, a hash, a wallet height or a checksum is missing, preserve the store for reconciliation. The same applies
  to mismatched repair identifiers and old checksums that omit a later proposal, even on blocks without payments. Never
  infer evidence from restored rows or today's chain. If only archives and completed repairs remain, restore active
  history from the same backup.

The migration owner needs permission to create a schema. Rehearse startup and publication as the writer. It needs
`READ COMMITTED` to see the last writer's commit after waiting for the lock, `USAGE` on both schemas and their
sequences, and `SELECT` on both `history_effects` views. Startup now uses the same Bitcoin RPC endpoint as the reader.
Verify that endpoint can read historical transactions and blocks. Check `statement_timeout` against a full audit and
`idle_in_transaction_session_timeout` against the time spent waiting for Bitcoin during a scan.

| Tables                                                       | Writer privileges                      |
| ------------------------------------------------------------ | -------------------------------------- |
| `history_blocks` and `indexer_metadata` in both schemas      | `SELECT`, `INSERT`, `UPDATE`, `DELETE` |
| `deposits`, `withdrawals`, and `via_wallets` in both schemas | `SELECT`, `INSERT`, `DELETE`           |
| `public.history_repairs`                                     | `SELECT`, `INSERT`, `UPDATE`           |
| The four public archive tables                               | `SELECT`, `INSERT`                     |

Even the first block insert needs `UPDATE` because the same statement can fill in a previously verified block. The
writer never needs `TRUNCATE`. Ordinary API queries continue to read the original tables.

### What changes during a repair

**Bitcoin fork.** The reader stops and searches back up to **100 displaced blocks** from the last block it relied on.
Newer blocks do not count. Replay can reach further back. If an approval in 43 depended on a proposal in 44, replacing
44 requires rechecking 43. A second fork can change where replay starts.

**Mixed restore.** A payment at 43 above a checkpoint at 41 triggers an independent rebuild. The copies must agree
through 41 on payments, wallet order, blocks and later dependencies. A missing deposit at 39 or new work beyond the
replay target keeps both copies for reconciliation. A later proposal header alone does not count as processed work.
Startup and publication can read every row.
[Checksums](../docs/adr/0027-check-payment-history-before-resuming-a-repair.md) detect changed amounts even when counts
agree. They cannot authenticate a backup or find an original omission.

Users see the old history while the reader replays in batches. After verifying the branch, it archives the affected rows
and switches payments, wallets and checkpoint together. No balance, vote, signature or Bitcoin payout changes.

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
FROM public.indexer_metadata
WHERE module = 'l1_indexer';
```

### Is a repair in progress?

After migration, run this read-only query. During repair, `stopped` stays true and the visible position stays fixed.
`replay_height` and `replay_matches` are null until replay starts. Expect the replay height to approach the target.
Preserve both schemas and logs on a false check, a conflict or a stop without a plan. A null conflict does not prove the
copy is complete. Startup can reject a missing payment before the running reader compares the copies and records a
conflict. Check the logs as well as the positions and identifiers below.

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
FROM public.history_repairs p
LEFT JOIN public.indexer_metadata m USING (module)
LEFT JOIN via_history_rebuild.indexer_metadata r USING (module)
WHERE p.module = 'l1_indexer' AND p.published_at IS NULL;
```

### Startup or scanning reports `Bitcoin history stop unconfirmed`

Hold automatic restarts. The reader retries a failed stop with the same checkpoint and reason, even if Bitcoin switches
back. This includes a bootstrap disagreement found during startup. The reader waits for the database and exits after
the retry succeeds. If the process stops earlier, a lost commit reply can leave either a committed repair or no stop at
all. Preserve the logs, check the saved position and repair together, and reconcile before restarting.

### A saved block was replaced

Check both saved hashes. A proposal can disappear while the scanned block stays active. If Bitcoin Core reports
`confirmations: -1`, verify the active hash at that height. A lagging node can lack the block. Only a different active
hash confirms replacement.

A restart can resume replay. A returning branch alone cannot clear a stop. A gap, missing common block, fork beyond the
limit or displaced bootstrap dependency prevents publication. There are no earlier wallets to recover a bootstrap even
if the transaction is mined again. Preserve the store and logs for
[read-only investigation](../docs/via_guides/reorg.md). Never clear a stop by hand or guess a hash.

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
FROM public.via_wallets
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

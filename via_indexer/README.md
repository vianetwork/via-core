# Via Bitcoin history indexer

The indexer records deposits and withdrawal outputs from Bitcoin. It computes the corresponding Via transaction hash for
each deposit. For withdrawals, the Bitcoin transaction ID and output number identify each payment. Several outputs can
carry the same withdrawal reference.

## Checkpoints and wallet changes

The scan position records the height and hash of the last Bitcoin block the indexer finished. A scan starts with the
wallets in effect after that block. If block 43 changes the bridge, the old wallet still covers every payment in 43. The
indexer saves payments, wallets and the scan position together. Block 44 uses the new wallet. Two eligible changes to
the same role in one block cancel each other, even when they name the same address.

Use a Bitcoin node that serves historical transactions and full blocks. With Bitcoin Core, enable `txindex=1` and let
the transaction index finish syncing. If a funding transaction is missing, the reader retries from its saved scan
position. Unreadable withdrawal metadata on a bridge spend can also stall deposits. A parsed change to a new bridge with
an empty verifier list stops the scan. Retrying identical bytes cannot repair malformed data.

### Scan stalls with `Cannot verify bridge proposal`

An approval in 43 can use a proposal mined through the end of 43. If the proposal first appears in 44, the indexer keeps
the old bridge and moves past 43. It saves the hash of 44 as evidence until it scans that block. Governance can issue a
new approval.

An unconfirmed proposal, a missing block or inconsistent evidence stalls the scan. The reader retries, so deposits and
withdrawals can fall behind. Check the proposal ID and approval height in the log against Bitcoin Core's active chain.
Check the transaction index and block availability. If the proposal never confirms, escalate to the indexer maintainer.
Upgrading cannot recover payments missed by an older reader.

## Upgrading the history indexer

Stop all old writers before applying the migrations. Keep them stopped. Automatic bootstrap requires all four tables to
be empty. These are `indexer_metadata`, `via_wallets`, `deposits` and `withdrawals`. An ordinary restart needs dated
wallets and a scan position with a hash. Older wallets get height zero. Older stores retain the saved height without a
hash. Even a healthy installation with either kind of row needs separate reconciliation before it can resume.

A hash read from Bitcoin today cannot prove which branch produced old payments. Preserve the four tables together. Do
not fill in missing values or enable `restart_indexing` to clear an error.

## If payment history stops updating

Existing records can remain visible while new payments are missing. Before rollout, name a responder and a backup.
Verify that a person receives both a failed-start alert and a stalled-reader alert without watching a dashboard.

1. Check service exits and logs. Startup can fail before metrics or health endpoints start. If a slow `history_owner`
   query is the last message, check whether another reader holds the database lock.
2. Run the read-only query below. Compare the saved height and hash with an independent Bitcoin node on the same
   network. History follows the tip. Investigate a scan position ahead of the tip, one that stays behind as new blocks
   arrive, or a different hash at the same height. A quiet period without payments is normal.
3. For an RPC outage, check connectivity and transaction indexing. A running reader retries. For missing data or a
   replaced block, preserve the four tables and escalate to the indexer maintainer.
4. Confirm the saved hash matches and the reader follows new blocks before clearing the alert.

```sql
SELECT last_indexer_l1_block, last_indexer_l1_hash, required_l1_block, required_l1_hash, stopped, updated_at
FROM indexer_metadata
WHERE module = 'l1_indexer';
```

### A saved block was replaced

A one-block reorganization can affect history. A later proposal can also disappear while the last scanned block remains
active. Check both saved hashes when present. If Bitcoin Core reports `confirmations: -1`, check the active hash at that
height. The node may still be catching up. A different active hash confirms a replacement. The reader then records
`stopped = true` and exits. A restart preserves that stop. Keep the saved work and the logs for
[read-only investigation](../docs/via_guides/reorg.md). Older stores with a missing block hash cannot start.

### Startup stops with `Missing or zero history checkpoint` or `Invalid history checkpoint`

The indexer found existing rows without a usable scan position. Check `indexer_metadata.last_indexer_l1_block` and
verify that the metadata, wallets, deposits and withdrawals came from the same backup. Preserve all four tables for
recovery. Guessing a height can skip payments.

### Startup stops with `Undated wallet in via_wallets`

An older reader could save the wallet approved in block 43 while its checkpoint still said 41. Resuming with that wallet
would miss payments to the old wallet in blocks 42 and 43. One undated row stops startup before any writes, even if
newer rows have heights or the checkpoint is missing. All history, wallet rows and metadata stay intact.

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

**Setting `restart_indexing=true` deletes all indexed history and wallet rows on each start, including undated rows.**
Leave the flag off during ordinary restarts. A reset restores the bootstrap wallets and scans from the block after
bootstrap. It ignores `start_l1_block_number` because a partial replay could start with the wrong wallets.

Stop other history readers before a reset. Updated readers take the same database lock for scans and startup, but older
readers can still overwrite the reset checkpoint. If any bootstrap role has no addresses, the reset fails and the
previous history stays intact.

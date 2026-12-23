# Via Bitcoin history indexer

The indexer records deposits and withdrawal outputs from Bitcoin. It computes the corresponding Via transaction hash for
each deposit. For withdrawals, the Bitcoin transaction ID and output number identify each payment. Several outputs can
carry the same withdrawal reference.

## Checkpoints and wallet changes

The checkpoint is the last Bitcoin block the indexer finished. A scan starts with the wallets in effect after that
block. If block 43 changes the bridge wallet, the old wallet still applies to every payment in 43. The indexer saves the
payments, wallet changes and checkpoint together. Its next scan starts at 44 with the new wallet.

The Bitcoin node must serve historical transactions. With Bitcoin Core, enable `txindex=1` and let the index finish
syncing. If a funding transaction cannot be read, the scan retries from the saved checkpoint. A bridge spend with
unreadable withdrawal metadata can also stall deposits. A change to a new bridge with no readable verifier addresses
stops the scan at the same checkpoint. Retrying the same bytes will not repair either problem.

### Scan stalls with `Cannot verify bridge proposal`

An approval in block 43 can use a proposal mined through the end of 43. If the proposal first appears in block 44,
the indexer keeps the old bridge and moves on. The late proposal needs a new approval.

An unconfirmed proposal, a missing block or a change of chain leaves the checkpoint in place. The scan retries,
so both deposits and withdrawals can fall behind. Check the proposal ID and approval height in the log against
Bitcoin Core's active chain. Check that the transaction index is synced and the node can still serve the block.
If the proposal never confirms, investigate the approval before attempting recovery. Older checkpoints may already
have passed an unverified approval. Upgrading does not repair that history.

## Upgrading the history indexer

Stop the old history indexer before applying the wallet migrations. Run only the updated reader against the migrated
database. Older versions omit the block height when writing a wallet, so those writes will fail. A default of zero would
let an old reader save a new wallet that the next scan would overlook.

Automatic bootstrap requires all four tables to be empty. An ordinary restart needs a valid checkpoint and a known block
height for every wallet. The migration assigns height zero to older wallets because it cannot reconstruct when each one
took effect. Even an otherwise healthy legacy database needs a recovery plan before upgrading.

## If payment history stops updating

The history reader can stop while other services still answer requests. Existing records remain available in the
database, but recent payments can be missing from the view. Before rollout, verify that an operator receives alerts for
both a failed start and a running reader that has fallen behind.

1. Check the service state and logs. Startup can fail before the health and metrics endpoints start.
2. Read the checkpoint below. Compare it with an independent Bitcoin tip for the same network. Check again after new
   blocks arrive. A quiet period without payments is normal. A checkpoint that stays behind needs investigation.
3. If Bitcoin RPC is unavailable, check the connection and transaction index. The running reader retries. If the
   checkpoint or wallets are missing, preserve all four tables and escalate to the indexer maintainer.
4. Confirm the saved height advances and catches up before clearing the alert. A successful restart alone is
   insufficient.

```sql
SELECT last_indexer_l1_block, updated_at
FROM indexer_metadata
WHERE module = 'l1_indexer';
```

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

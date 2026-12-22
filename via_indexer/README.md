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

An ordinary restart resumes from a nonzero checkpoint only if every wallet has a known block height. A new installation
starts from bootstrap. The migration assigns height zero to every older wallet because it cannot reconstruct when each
one took effect. Even an otherwise healthy legacy database will need a recovery plan before upgrading.

### Startup stops with `Undated wallet in via_wallets`

An older reader could save the wallet approved in block 43 while its checkpoint still said 41. Resuming with that wallet
would miss payments to the old wallet in blocks 42 and 43. One undated row stops startup before any writes, even if
newer rows have heights or the checkpoint is missing. All history, wallet rows and metadata stay intact.

Check the service logs for `Undated wallet in via_wallets`. The process exits before serving health checks or metrics,
so monitor service failure independently of block lag. Run this read-only query on the history database.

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
With this flag off, a missing or zero checkpoint triggers a reset only if there are no undated wallets. The indexer
restores the bootstrap wallets and scans from the block after bootstrap. It ignores `start_l1_block_number` because a
partial replay could start with the wrong wallets.

Stop other history readers before a reset. An older reader could otherwise write its checkpoint after the reset and skip
part of the replay. If any bootstrap role has no addresses, the reset fails and the previous history stays intact.

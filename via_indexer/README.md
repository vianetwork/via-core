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

A bridge approval also names a proposal. If that separate lookup fails, the indexer can still advance past the approval
with the old wallet. A saved checkpoint alone cannot rule out a missed wallet change.

## Upgrading the history indexer

Stop the old history indexer before applying the wallet migrations. Run only the updated reader against the migrated
database. Older versions omit the block height when writing a wallet, so those writes will fail. A default of zero would
let an old reader save a new wallet that the next scan would overlook.

An ordinary restart resumes from a nonzero checkpoint. Wallet rows written before the height migration have height zero.
The migration cannot reconstruct when those wallets changed.

## Reindexing

**Setting `restart_indexing=true` deletes all indexed history and wallet rows on each start.** A missing or zero
checkpoint also triggers this reset. The indexer restores the bootstrap wallets and scans from the block after
bootstrap. It ignores `start_l1_block_number` because a partial replay could start with the wrong wallets.

Stop other history readers before a reset. An older reader could otherwise write its checkpoint after the reset and skip
part of the replay. If any bootstrap role has no addresses, the reset fails and the previous history stays intact.

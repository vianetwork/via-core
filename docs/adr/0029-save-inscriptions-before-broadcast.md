---
status: accepted
date: 2026-12-26
---

# Save the signed inscription before sending it to Bitcoin

The batch and vote senders used to broadcast a commit and a reveal before recording the pair. A lost reply or a failed
database write could leave the request looking new. Signing it again could spend a second fee. A second proof could also
replace the first proof and invalidate work that relied on it.

## Decision

Both senders select a saved attempt before preparing a new one. Under the Bitcoin reader lock, the sender checks the
current wallet, chain position and request again. The verifier also requires the link to the proof it voted on. The
first admission saves both signed transactions, their IDs, fees and the Bitcoin tip in the existing history table. Only
after the transaction commits can the sender dispatch either transaction. The saved height now records admission. A
history row alone cannot establish that the node sent anything.

Wait while the reveal is in the mempool or has too few confirmations. Confirmation requires an active Bitcoin block even
at a configured depth of zero. If the lookup fails, repeat admission before any retry. Check the stored pair against its
transaction IDs, wallet and message. A retry may be the first publication. Never reprice or replace a pair
automatically.

The commit funds the inscription. Only the reveal publishes the message. Let the reader advance while Bitcoin handles
the commit. Even if that reply is lost, check the wallet, position, request and saved attempt again before the reveal. A
proof replacement during the commit can therefore withhold the vote. The sender holds the reader lock through the reveal
request so a local change cannot overtake publication. A slow reply can delay scanning. A later change cannot recall a
transaction already handed to Bitcoin.

The sender spends all available inputs. A positive `max_txs_in_flight` permits one unresolved request at a time. Zero
disables dispatch. If a replacement proof removes the vote link, retain the signed pair and withhold it. Exclude its
original funding inputs and the commit change that its reveal can spend when funding a new vote. A previously published
vote may still be mined.

## Upgrade and recovery

Stop all writers before the upgrade. Existing rows use the same signed bytes and transaction ID encodings. An
unconfirmed request with multiple saved attempts needs reconciliation. Check for broadcasts lost before the old writer
could save them. A new reader cannot reconstruct missing rows. A low fee or missing evidence can hold a sender
indefinitely. Preserve its history and investigate before any intervention.

[Bitcoin Core](https://github.com/bitcoin/bitcoin/blob/8261ea557ccd135beec6848c048f302988c37a60/src/wallet/wallet.cpp#L2126-L2171)
records a wallet transaction before submitting it.
[Fedimint](https://github.com/fedimint/fedimint/blob/2e882da5eb14a1b3b7bfdf49ea30896efed7223c/modules/fedimint-wallet-server/src/lib.rs#L2070-L2124)
retries stored transactions. Via needs admission for both members of one pair and a live vote link on every retry. The
[shared sender](../../core/lib/via_btc_client/src/inscriber/manager.rs) implements those checks in the existing polling
loop.

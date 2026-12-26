---
status: accepted
date: 2026-12-26
---

# Recheck withdrawal sources before sharing signatures

A signer saves its signature shares before sending them. A crash can leave the same record whether the coordinator
received the shares or never saw them. In the meantime the signer may learn that the batch authorizing a payment is no
longer valid.

Before each first send or retry, load every request from the current withdrawal sources and compare the complete
requests with the ones admitted for that round. If a source is missing, unreadable, ambiguous, conflicting or
invalidated, or any request differs, withhold the shares. Resume only with the same saved shares after all checks pass.
When restoring an unfinished signed round, the coordinator restores the public nonces and waits for the local signer to
submit its shares through this check.

An observation of a competing payment also blocks submission. Observing the exact transaction for this round does not
make it a competitor. Check the original request references, including older holds, before sending stored shares.

Keep local invalidation and submission in order by holding the existing admission locks through the bounded nonce
request, share request or exact Bitcoin broadcast. Release the locks before recording the result of a broadcast. This
can delay recovery while the request is in flight. A timeout cannot rule out delivery. A later invalidation cannot
recall a share already sent or prevent a peer from completing the payment.

Preserve all reservations and signed evidence across a pause. Never generate a replacement or release inputs based on
silence. This leaves
[finalized transaction recovery](../design/withdrawal-lifecycle.md#admit-and-retry-without-repeating-a-secret-operation)
unchanged. Upgrade all signers and coordinators before relying on the check. Older versions can still expose saved
shares without checking the source again.

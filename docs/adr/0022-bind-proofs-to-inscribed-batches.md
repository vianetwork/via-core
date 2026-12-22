---
status: accepted
---

# Bind each proof to the batch inscribed on Bitcoin

A proof can verify against two commitments supplied by its producer without establishing which Bitcoin batch it
describes. [ADR 0016](0016-record-only-completed-proof-verdicts.md) sets the verdict policy. This record preserves
the [binding decision from #397](https://github.com/vianetwork/via-core/blob/caa3000e57a5e8ccafe5a9741bb774204063d4ce/docs/adr/0008-bind-proofs-by-chaining-verified-commitments.md#L13-L105).
The design still needs offline validation before implementation or historical use.

## Decision

The verifier constructs the statement for batch N. It takes the parent commitment from its accepted result for
N−1 and rebuilds the current commitment using the state root inscribed for N. The Bitcoin inscription stays
unchanged.

An opening supplies the missing inputs needed to check that the inscribed root belongs to the commitment.
For the supported Era formats, the verifier hashes the leaf index, the inscribed root and the zeroed second
shard to form the pass-through hash. It combines that hash with the metadata hash and the auxiliary output
hash to reconstruct the commitment. The public input is `keccak(C[N−1] || C[N]) >> 32`. The
[commitment layout](../research/proof-statement-binding.md#commitment-structure) gives the encoding.
This check assumes the hash and proof system are sound and the verification key matches the circuit.

### Authorized metadata

The verifier must authenticate the protocol version and check the whole metadata encoding against the rules
in force for that batch. Check the bootloader, default account and, where present, EVM emulator hashes against
authorized code. Apply the version's emulator fallback and require `zkporter_is_available` to be false for the
supported scheduler. Copying the previous batch's code hashes would exclude valid upgrades.

The [settlement contract](https://github.com/matter-labs/era-contracts/blob/df2c3baabd8bf1ea7b82fb6aafa5ae550c0f9b80/l1-contracts/contracts/state-transition/chain-deps/facets/Executor.sol#L601-L611)
reads the hashes from storage. The [scheduler](https://github.com/matter-labs/zksync-protocol/blob/33d3aa0a1dd9a73175a105b09a3fd54ef3191921/crates/zkevm_circuits/src/scheduler/mod.rs#L148-L183)
receives metadata as a witness and [constrains the porter flag to false](https://github.com/matter-labs/zksync-protocol/blob/33d3aa0a1dd9a73175a105b09a3fd54ef3191921/crates/zkevm_circuits/src/scheduler/mod.rs#L152-L160).
In [Via’s serializer](https://github.com/vianetwork/via-core/blob/269b81cf056b2bb13294a042b93720b4f5500efe/core/lib/types/src/commitment/mod.rs#L547-L573),
the version determines whether to include the emulator hash. The default account hash supplies its fallback.
The version itself adds no bytes.

### Evidence for each batch

A matching root alone establishes neither batch identity nor the contents of a deposit, upgrade or withdrawal.
Check canonical sources and sequential attribution even if two batches share the same root. Open every item of
published data used for those operations against the same commitment.

Retain the batch number, root, commitment and source transactions as evidence of identity. The database schema
remains open. Persist the verdict, commitment and effects atomically for the intended proof and batch. On
restart or chain replacement, restore or rewind them together. A development approval cannot supply a parent.
Historical rows need independent evidence of verification.

## Considered options

Checking the package against itself was rejected because internal consistency alone cannot identify the batch.
Full recomputation from published data was rejected because Via omits inputs such as the event queue and
bootloader heap preimages. Publishing a commitment alongside the root remains deferred. It would change the
Bitcoin format, leave past inscriptions uncovered and still require openings.

## Consequences

Before relying on this design, demonstrate the [outstanding checks](../research/proof-statement-binding.md#open-questions-and-obligations)
with genuine v27 and v28 proofs, the corresponding keys and supported commitment modes. In particular, show how
the proof relates to the retained parent root, how consumed messages are authenticated and how the evidence
survives restart and reorgs.

A failed opening yields no verdict under ADR 0016. It cannot invalidate descendants. Whether a failed proof of a
bound statement can justify rejection remains open. A verified genesis commitment or an explicitly approved
checkpoint is needed to start the chain. This record selects neither an anchor nor a historical range and gives
no clearance to activate withdrawals.

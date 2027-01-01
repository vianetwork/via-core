package fees

import (
	"slices"
	"testing"
)

// The commit pays 1,256 sat. Its two outputs fund the reveal, including
// the 314 sat already shifted out of the original 1,570 sat estimate.
func round() evidence {
	e := sample()
	e.last = 17
	for h := e.first; h <= e.last; h++ {
		e.chain[h] = blockID(h + 100)
	}
	for i, tx := range []struct {
		wallet    role
		purpose   kind
		revealFee sat
	}{
		{sequencer, publication, 2813},
		{sequencer, proof, 2708},
		{verifier, voting, 2487},
		{verifier, voting, 2487},
	} {
		base := txID(100 * (i + 1))
		e.addPair(base, tx.wallet, tx.purpose)
		e.transactions[base+2].outputs[0] = 100000 - 1256 - tx.revealFee
		e.records[i].fee = known(1570 + tx.revealFee)
		for j := range 2 {
			h := uint32(10 + 2*i + j)
			e.observations[2*i+j].position = position{h, 1, e.chain[h]}
		}
	}
	return e
}

func TestRoundAcrossRestartAndFork(t *testing.T) {
	e := round()
	original := check(t, e)
	if !original.comparisonComplete() || original.verified != (total{15519, 8, 0}) ||
		original.byRole[sequencer].verified.sats != 8033 || original.byRole[verifier].verified.sats != 7486 ||
		original.recorded.sats != 16775 {
		t.Fatal(original)
	}
	// A new reader replays the same observations in reverse order with overlap.
	replay := round()
	slices.Reverse(replay.observations)
	replay.observations = append(replay.observations, e.observations...)
	if got := check(t, replay); got != original {
		t.Fatal("reading the same evidence twice changed the comparison", got)
	}
	// Replace the chain from the proof reveal onwards. The proof commit
	// still cost money even though the round no longer has a complete price.
	for h := uint32(13); h <= replay.last; h++ {
		replay.chain[h] += 100
	}
	orphaned := check(t, replay)
	if orphaned.comparisonComplete() || orphaned.miner != (total{5325, 3, 0}) ||
		orphaned.unallocated.sats != 1256 || orphaned.detached.sats != 10194 {
		t.Fatal(orphaned)
	}
	// Re-include each displaced transaction on the replacement branch.
	for _, obs := range e.observations[3:] {
		obs.block = replay.chain[obs.height]
		replay.observations = append(replay.observations, obs)
	}
	restored := check(t, replay)
	if !restored.comparisonComplete() || restored.verified != original.verified ||
		restored.miner != original.miner || restored.detached != orphaned.detached {
		t.Fatal(restored)
	}
}

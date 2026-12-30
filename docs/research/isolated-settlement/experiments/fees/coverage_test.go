package fees

import (
	"errors"
	"math/big"
	"testing"
)

const unitsPerSat int64 = 10_000_000_000

// Synthetic transactions are final L2 execution records. Principal never contributes to fees.
type execution struct {
	block                        uint64
	complete                     bool
	index                        uint32
	limit, refunded, price       uint64
	principal                    uint64
	deposit, reverted, sponsored bool
}
type closeTransfer struct {
	block      uint64
	account    string
	bootloader bool
	value      *big.Int
}
type batch struct {
	id, hash, block, maxGas uint64
	account                 string
	expected                int
	txs                     []execution
	transfers               []closeTransfer
}
type credit struct {
	units, gas, sponsored, reverted big.Int
	withDeposit                     bool
}

func (b batch) reconcileCredit() (credit, bool) {
	var c credit
	if b.id == 0 || b.hash == 0 || b.block == 0 || b.account == "" || b.maxGas == 0 || b.expected != len(b.txs) {
		return c, false
	}
	// An observed zero closing transfer is distinct from absence, including batches with no user hash.
	var paid *big.Int
	for _, m := range b.transfers {
		if m.block != b.block || !m.bootloader || m.account != b.account {
			continue
		}
		if paid != nil || m.value == nil || m.value.Sign() < 0 {
			return credit{}, false
		}
		paid = m.value
	}
	if paid == nil {
		return credit{}, false
	}
	type slot struct {
		block uint64
		index uint32
	}
	seen := map[slot]bool{}
	for _, x := range b.txs {
		key := slot{x.block, x.index}
		if !x.complete || x.block == 0 || x.block > b.block || seen[key] || x.refunded > x.limit {
			return credit{}, false
		}
		seen[key] = true
		c.withDeposit = c.withDeposit || x.deposit
		g := new(big.Int).SetUint64(x.limit - x.refunded)
		c.gas.Add(&c.gas, g)
		fee := new(big.Int).Mul(g, new(big.Int).SetUint64(x.price))
		c.units.Add(&c.units, fee)
		if x.sponsored {
			c.sponsored.Add(&c.sponsored, fee)
		}
		if x.reverted {
			c.reverted.Add(&c.reverted, fee)
		}
	}
	if c.units.Cmp(paid) != 0 {
		return credit{}, false
	}
	return c, true
}

type assignment struct {
	pair
	batch, hash uint64
}
type spendGroup struct {
	counts                   [roleCount][kindCount]int
	seq, votes               big.Int
	unknownSeq, unknownVotes bool
}
type cohort struct {
	matched, excluded, missingCredit, zeroCost, covered, transactions int
	units, cost, excludedUnits, gas, capacity                         big.Int
}

func (g *cohort) include(b batch, c credit, valid, priced bool, cost *big.Int) {
	if !valid || !priced {
		g.excluded++
		if valid {
			g.excludedUnits.Add(&g.excludedUnits, &c.units)
		} else {
			g.missingCredit++
		}
		return
	}
	g.matched++
	g.transactions += len(b.txs)
	g.units.Add(&g.units, &c.units)
	g.gas.Add(&g.gas, &c.gas)
	g.capacity.Add(&g.capacity, new(big.Int).SetUint64(b.maxGas))
	g.cost.Add(&g.cost, cost)
	if cost.Sign() == 0 {
		g.zeroCost++
	} else if c.units.Cmp(new(big.Int).Mul(cost, big.NewInt(unitsPerSat))) >= 0 {
		g.covered++
	}
}
func (g *cohort) ratio() *big.Rat {
	if g.cost.Sign() == 0 {
		return nil
	}
	return new(big.Rat).SetFrac(&g.units, new(big.Int).Mul(&g.cost, big.NewInt(unitsPerSat)))
}

type rollup struct {
	publicationOnly, withVotes, depositBatches, otherBatches cohort
	attributed, unallocated, excludedAssignments             big.Int
	missingFees, missingBlocks                               int
	partial                                                  bool
}

// This model requires one publication and one proof per batch, and one vote per designated sender.
// A second attempt still costs money even if it prevents a unique allocation to the expected set.
func coverage(e evidence, batches []batch, links []assignment) (rollup, error) {
	var u rollup
	r, live, err := e.comparison()
	if err != nil {
		return u, err
	}
	u.missingFees = r.verified.missing
	u.missingBlocks = int(r.missingBlocks)
	u.partial = !r.comparisonComplete()
	groups := map[uint64]*spendGroup{}
	hashes := map[uint64]uint64{}
	for _, b := range batches {
		if b.id == 0 || groups[b.id] != nil {
			return u, errors.New("invalid or duplicate batch")
		}
		groups[b.id] = &spendGroup{}
		hashes[b.id] = b.hash
	}
	assigned := map[pair]uint64{}
	for _, a := range links {
		g := groups[a.batch]
		if g == nil || a.hash == 0 || hashes[a.batch] != a.hash {
			return u, errors.New("unknown or replaced batch")
		}
		if prior, ok := assigned[a.pair]; ok {
			if prior != a.batch {
				return u, errors.New("conflicting cost assignment")
			}
			continue
		}
		assigned[a.pair] = a.batch
		x, y := live[a.commit], live[a.reveal]
		w, k := e.transactions[a.commit].wallet, x.purpose
		if !x.linkedPair || !y.linkedPair || !x.allocated || !y.allocated || !e.spendsPair(a.commit, a.reveal) || x.purpose != y.purpose {
			// A missing vote leaves the sequencer-only comparison usable only if the
			// two decoded transactions independently agree on the voting wallet.
			if (w == coordinator || w == verifier) && e.transactions[a.reveal].wallet == w {
				g.unknownVotes = true
			} else {
				g.unknownSeq = true
			}
			continue
		}
		sum := new(big.Int).Add(big.NewInt(int64(x.fee.value)), big.NewInt(int64(y.fee.value)))
		switch {
		case w == sequencer && (k == publication || k == proof):
			g.seq.Add(&g.seq, sum)
		case (w == coordinator || w == verifier) && k == voting:
			g.votes.Add(&g.votes, sum)
		default:
			g.unknownSeq = true
			continue
		}
		g.counts[w][k]++
		u.attributed.Add(&u.attributed, sum)
	}

	for _, b := range batches {
		c, valid := b.reconcileCredit()
		g := groups[b.id]
		priced := !g.unknownSeq && g.counts[sequencer][publication] == 1 && g.counts[sequencer][proof] == 1 && !r.incompleteHistory && !r.incompleteScan && r.missingBlocks == 0
		voted := priced && !g.unknownVotes && g.counts[coordinator][voting] == 1 && g.counts[verifier][voting] == 1
		if !priced || !voted || !valid {
			u.partial = true
		}
		u.publicationOnly.include(b, c, valid, priced, &g.seq)
		u.withVotes.include(b, c, valid, voted, new(big.Int).Add(&g.seq, &g.votes))
		if c.withDeposit {
			u.depositBatches.include(b, c, valid, priced, &g.seq)
		} else if valid {
			u.otherBatches.include(b, c, true, priced, &g.seq)
		}
		if !valid || !voted {
			u.excludedAssignments.Add(&u.excludedAssignments, &g.seq)
			u.excludedAssignments.Add(&u.excludedAssignments, &g.votes)
		}
	}
	u.unallocated.Sub(big.NewInt(int64(r.verified.sats)), &u.attributed)
	if u.unallocated.Sign() < 0 {
		return u, errors.New("over-allocated costs")
	}
	if u.unallocated.Sign() > 0 {
		u.partial = true
	}
	if new(big.Int).Add(&u.withVotes.cost, &u.excludedAssignments).Cmp(&u.attributed) != 0 {
		return u, errors.New("costs not conserved")
	}
	return u, nil
}

func (c *credit) formatted() string {
	return new(big.Rat).SetFrac(&c.units, big.NewInt(unitsPerSat)).FloatString(10)
}

func l2(id uint64, gasUsed uint64) batch {
	// One intentionally invented gas price, with 10 gas refunded.
	price := uint64(10_000_000)
	tx := execution{block: id + 39, complete: true, index: 1, limit: gasUsed + 10, refunded: 10, price: price}
	close := closeTransfer{id + 40, "historic", true, new(big.Int).Mul(new(big.Int).SetUint64(gasUsed), new(big.Int).SetUint64(price))}
	return batch{id: id, hash: id + 9000, block: id + 40, maxGas: 200_000_000, account: "historic", expected: 1, txs: []execution{tx}, transfers: []closeTransfer{close}}
}

func attach(e *evidence, b uint64) []assignment {
	var links []assignment
	for i, s := range []struct {
		w role
		k kind
	}{{sequencer, publication}, {sequencer, proof}, {coordinator, voting}, {verifier, voting}} {
		base := txID(1000*b + uint64(i)*100)
		e.addPair(base, s.w, s.k)
		links = append(links, assignment{pair{base + 1, base + 2}, b, b + 9000})
	}
	return links
}

func TestClosingTransfer(t *testing.T) {
	b := l2(1, 100_000)
	b.txs[0].sponsored = true
	b.txs[0].reverted = true
	b.txs = append(b.txs, execution{block: 40, complete: true, index: 2, limit: 300000, refunded: 149999, price: 120000000, principal: 100000, deposit: true})
	b.expected++
	b.transfers[0].value = big.NewInt(19000120000000)
	b.transfers = append(b.transfers, closeTransfer{b.block, "current", true, big.NewInt(1)}, closeTransfer{b.block, "historic", false, big.NewInt(3)})
	c, ok := b.reconcileCredit()
	if !ok || c.formatted() != "1900.0120000000" || c.reverted.Int64() != 1000000000000 || c.sponsored.Cmp(&c.reverted) != 0 || !c.withDeposit {
		t.Fatal("mixed credit")
	}
	b.txs[1].principal++
	if _, ok = b.reconcileCredit(); !ok {
		t.Fatal("principal counted")
	}
	for _, edit := range []func(*batch){
		func(z *batch) { z.transfers = nil },
		func(z *batch) { z.transfers = append(z.transfers, z.transfers[0]) },
		func(z *batch) { z.account = "current" },
		func(z *batch) { z.transfers[0].value = big.NewInt(19000120000001) },
		func(z *batch) { z.txs[1].index = 1 },
		func(z *batch) { z.txs[0].refunded = z.txs[0].limit + 1 },
		func(z *batch) { z.expected++ },
	} {
		z := b
		z.txs = append([]execution(nil), b.txs...)
		z.transfers = append([]closeTransfer(nil), b.transfers...)
		edit(&z)
		if _, ok := z.reconcileCredit(); ok {
			t.Fatal("unreconciled payment accepted")
		}
	}
	zero := l2(2, 0)
	if c, ok := zero.reconcileCredit(); !ok || c.units.Sign() != 0 {
		t.Fatal("observed zero lost")
	}
}

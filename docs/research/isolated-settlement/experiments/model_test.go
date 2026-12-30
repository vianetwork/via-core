// Package settlement replays synthetic traffic through pricing and sealing policies.
// Simulate uses integer amounts and reports overflow.
// Nothing here reads a chain, a wallet or a deployment.
package settlement

import (
	"errors"
	"fmt"
	"math/bits"
	"slices"
)

// WeiPerSat converts between 8-decimal satoshis and 18-decimal L2 base units.
const WeiPerSat = 10_000_000_000

var errInvalid = errors.New("invalid policy or non-advancing block schedule")
var ErrOverflow = errors.New("uint64 overflow")

// Checked accumulates the first arithmetic failure, so call sites stay readable.
type Checked struct{ Err error }

func (c *Checked) Mul(a, b uint64) uint64 {
	hi, lo := bits.Mul64(a, b)
	if hi != 0 {
		c.Err = ErrOverflow
	}
	return lo
}

func (c *Checked) Add(a, b uint64) uint64 {
	sum, carry := bits.Add64(a, b, 0)
	if carry != 0 {
		c.Err = ErrOverflow
	}
	return sum
}

func ceilDiv(a, b uint64) uint64 {
	q := a / b
	if a%b != 0 {
		q++
	}
	return q
}

// Ratio keeps the numerator and denominator, so a report can show coverage before rounding.
type Ratio struct{ Num, Den uint64 }

func (r Ratio) AtLeastOne() bool { return r.Den > 0 && r.Num >= r.Den }

func (r Ratio) String() string {
	if r.Den == 0 {
		return "undefined"
	}
	hi, lo := bits.Mul64(r.Num, 1000)
	if hi >= r.Den {
		return "overflow"
	}
	tenths, _ := bits.Div64(hi, lo, r.Den)
	return fmt.Sprintf("%d.%d%%", tenths/10, tenths%10)
}

// PairSat models the combined miner fee with one wallet input and a constant rate.
// Moving 20% of the commit fee to the reveal changes neither the pair total nor its count.
func PairSat(c *Checked, scriptBytes, rate, pending uint64) uint64 {
	const commitVB, revealBaseVB = 157, 176
	commit := c.Mul(commitVB, rate)
	moved := commit / 5
	reveal := c.Mul(revealBaseVB+scriptBytes/4, rate)
	reveal = c.Add(reveal, c.Mul(reveal, c.Add(5, c.Mul(5, pending)))/100)
	return c.Add(commit-moved, c.Add(reveal, moved))
}

func push(n int) uint64 {
	if n > 75 {
		return uint64(n) + 2
	}
	return uint64(n) + 1
}

// Script sizes follow the message fields, with a 40-byte blob identifier written as hex.
var (
	envelope          = push(32) + 3 + push(len("via_inscription_protocol")) + 1
	PublicationScript = envelope + push(len("L1BatchDAReferenceMessage")) + push(32) + push(4) + push(len("celestia")) + push(80) + push(32)
	ProofScript       = envelope + push(len("ProofDAReferenceMessage")) + push(32) + push(len("celestia")) + push(80)
	VoteScript        = envelope + push(len("ValidatorAttestationMessage")) + push(32) + 1
)

type Tx struct {
	ArriveMs, Gas uint64
	CapWei        uint64 // Zero means the sender accepts any price.
	Deposit       bool   // The deposit fixture pays a fixed price and skips the filter.
}

type Env struct {
	RateSatVB  uint64 // The same rate prices L2 gas and pays miners, so rate error is excluded.
	EstimateVB uint64
	FloorWei   uint64
	DepositWei uint64
	Slots      int
	Verifiers  uint64
	SendMs     uint64 // Two polling loops pass before a request is broadcast.
	ProofMs    uint64
	NextBlock  func(prevMs uint64) uint64
}

// Policy varies only operator choices. Traffic, rate and costs stay in Env.
type Policy struct {
	Name     string
	PriceGas uint64 // Divisor that spreads the estimated batch cost.
	SoftMs   uint64 // Earliest time-based seal once the batch pays for itself.
	CapMs    uint64 // Latest time-based seal, paid for or not.
	InFlight int
	// CarryGas spreads any accumulated deficit over this much future gas.
	CarryGas    uint64
	CarryCapWei uint64
}

type Batch struct {
	OpenMs, SealMs, PriceWei       uint64
	coveredMs                      uint64
	covered                        bool
	Txs                            int
	L2Wei, DepositWei              uint64
	SeqSat, VoteSat                uint64
	PublishedMs, ProvenMs, FinalMs uint64
	first, last                    int
}

type Delay struct{ P50, Max uint64 }

type Result struct {
	Batches                []Batch
	Included, Deferred     int
	L2Wei, DepositWei      uint64
	SeqSat, VoteSat        uint64
	EstimateSat            uint64
	MinPrice, MaxPrice     uint64
	MaxOpenTxs             int
	Seal, Published, Final Delay
	DrainMs                uint64
}

func (r Result) coverage(costSat uint64) (Ratio, error) {
	var c Checked
	ratio := Ratio{c.Add(r.L2Wei, r.DepositWei), c.Mul(costSat, WeiPerSat)}
	return ratio, c.Err
}

// PriceWei is the L2 gas price for one estimated batch cost and one gas divisor.
func PriceWei(c *Checked, e Env, divisor uint64) uint64 {
	if divisor == 0 {
		c.Err = errInvalid
		return 0
	}
	cost := c.Mul(c.Mul(e.EstimateVB, e.RateSatVB), WeiPerSat)
	return c.Add(cost/divisor, e.FloorWei)
}

// BreakEvenGas is the least gas that covers a cost at one price.
func BreakEvenGas(c *Checked, costSat, priceWei uint64) uint64 {
	if priceWei == 0 {
		c.Err = errInvalid
		return 0
	}
	return ceilDiv(c.Mul(costSat, WeiPerSat), priceWei)
}

// Simulate requires txs sorted by arrival.
func Simulate(e Env, p Policy, txs []Tx) (Result, error) {
	var c Checked
	var r Result
	if p.InFlight < 1 || p.PriceGas == 0 || p.SoftMs > p.CapMs || e.Slots < 1 || e.NextBlock == nil {
		return r, errInvalid
	}
	var arrivals []uint64
	base := PriceWei(&c, e, p.PriceGas)
	pairs := c.Add(PairSat(&c, PublicationScript, e.RateSatVB, 0), PairSat(&c, ProofScript, e.RateSatVB, 0))
	costWei := c.Mul(pairs, WeiPerSat)
	var deficit uint64 // Costs not yet recovered, in wei. A surplus is not returned to users.
	var open *Batch

	seal := func(at uint64) {
		open.SealMs, open.last = at, len(arrivals)
		credit := c.Add(open.L2Wei, open.DepositWei)
		owed := c.Add(deficit, costWei)
		deficit = owed - min(owed, credit)
		r.MaxOpenTxs = max(r.MaxOpenTxs, open.Txs)
		r.Batches = append(r.Batches, *open)
		open = nil
	}
	due := func() uint64 {
		if open.covered {
			return max(c.Add(open.OpenMs, p.SoftMs), open.coveredMs)
		}
		return c.Add(open.OpenMs, p.CapMs)
	}
	for i, tx := range txs {
		if i > 0 && tx.ArriveMs < txs[i-1].ArriveMs {
			return r, errors.New("transactions are not sorted by arrival")
		}
		if open != nil && tx.ArriveMs > due() {
			seal(due())
		}
		// The deficit changes only at a seal, so the price stays fixed while a batch is open.
		price := base
		if p.CarryGas > 0 {
			price = c.Add(base, min(ceilDiv(deficit, p.CarryGas), p.CarryCapWei))
		}
		if !tx.Deposit && tx.CapWei != 0 && tx.CapWei < price {
			r.Deferred++
			continue
		}
		if open == nil {
			open = &Batch{OpenMs: tx.ArriveMs, PriceWei: price, first: len(arrivals)}
		}
		arrivals = append(arrivals, tx.ArriveMs)
		open.Txs++
		if tx.Deposit {
			open.DepositWei = c.Add(open.DepositWei, c.Mul(tx.Gas, e.DepositWei))
		} else {
			open.L2Wei = c.Add(open.L2Wei, c.Mul(tx.Gas, price))
		}
		if !open.covered && c.Add(open.L2Wei, open.DepositWei) >= costWei {
			open.covered, open.coveredMs = true, tx.ArriveMs
		}
		if open.Txs >= e.Slots {
			seal(tx.ArriveMs)
		}
	}
	if open != nil {
		seal(due())
	}
	if c.Err != nil {
		return Result{}, c.Err
	}
	settle(&c, e, p, r.Batches)
	if c.Err != nil {
		return Result{}, c.Err
	}

	r.Included = len(arrivals)
	r.MinPrice = ^uint64(0)
	for _, b := range r.Batches {
		r.L2Wei, r.DepositWei = c.Add(r.L2Wei, b.L2Wei), c.Add(r.DepositWei, b.DepositWei)
		r.SeqSat, r.VoteSat = c.Add(r.SeqSat, b.SeqSat), c.Add(r.VoteSat, b.VoteSat)
		r.MinPrice, r.MaxPrice = min(r.MinPrice, b.PriceWei), max(r.MaxPrice, b.PriceWei)
	}
	r.EstimateSat = c.Mul(uint64(len(r.Batches)), c.Mul(e.EstimateVB, e.RateSatVB))
	r.Seal = delays(r.Batches, arrivals, func(b Batch) uint64 { return b.SealMs })
	r.Published = delays(r.Batches, arrivals, func(b Batch) uint64 { return b.PublishedMs })
	r.Final = delays(r.Batches, arrivals, func(b Batch) uint64 { return b.FinalMs })
	if n := len(r.Batches); n > 0 {
		end, last := r.Batches[n-1].FinalMs, txs[len(txs)-1].ArriveMs
		r.DrainMs = end - min(end, last)
	} else {
		r.MinPrice = 0
	}
	return r, c.Err
}

type request struct {
	batch     int
	createdMs uint64
}

// settle sends requests in creation order, with a limit on unconfirmed pairs.
// A proof request exists only after its publication confirms, so it queues behind later publications.
// Verifiers vote on one batch at a time, so votes finish at most one batch per Bitcoin block.
func settle(c *Checked, e Env, p Policy, batches []Batch) {
	proofs := make([]request, 0, len(batches))
	votes := c.Mul(e.Verifiers, PairSat(c, VoteScript, e.RateSatVB, 0))
	published, proven := 0, 0
	for block := uint64(0); proven < len(batches); {
		next := e.NextBlock(block)
		if next <= block {
			c.Err = errInvalid
			return
		}
		block = next
		ready := func(createdMs uint64) bool { return c.Add(createdMs, e.SendMs) <= block }
		confirmed := len(proofs)
		for sent := uint64(0); sent < uint64(p.InFlight); sent++ {
			hasProof := proven < confirmed && ready(proofs[proven].createdMs)
			hasPub := published < len(batches) && ready(batches[published].SealMs)
			if hasProof && (!hasPub || proofs[proven].createdMs <= batches[published].SealMs) {
				b := &batches[proofs[proven].batch]
				b.ProvenMs = block
				b.SeqSat = c.Add(b.SeqSat, PairSat(c, ProofScript, e.RateSatVB, sent))
				proven++
			} else if hasPub {
				b := &batches[published]
				b.PublishedMs = block
				b.SeqSat = c.Add(b.SeqSat, PairSat(c, PublicationScript, e.RateSatVB, sent))
				proofs = append(proofs, request{published, max(block, c.Add(b.SealMs, e.ProofMs))})
				published++
			} else {
				break
			}
		}
		if c.Err != nil {
			return
		}
	}
	var last uint64
	for i := range batches {
		start := max(last, batches[i].ProvenMs)
		last = e.NextBlock(start)
		if last <= start {
			c.Err = errInvalid
			return
		}
		batches[i].FinalMs, batches[i].VoteSat = last, votes
	}
}

func delays(batches []Batch, arrivals []uint64, end func(Batch) uint64) Delay {
	if len(arrivals) == 0 {
		return Delay{}
	}
	all := make([]uint64, 0, len(arrivals))
	for _, b := range batches {
		for _, at := range arrivals[b.first:b.last] {
			all = append(all, end(b)-at)
		}
	}
	slices.Sort(all)
	return Delay{all[(len(all)-1)/2], all[len(all)-1]}
}

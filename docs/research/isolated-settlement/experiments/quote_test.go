package settlement

import (
	"fmt"
	"math/big"
	"testing"
)

// A rate in wei per charged gas. A run covers a single payer and comparable batch mix.
// The quoted ceiling and the operator's funding decision are independent.
func settlementRate(costSat, gas uint64) uint64 {
	if gas == 0 {
		panic("zero denominator")
	}
	z := new(big.Int).SetUint64(costSat)
	z.Mul(z, big.NewInt(10000000000))
	z.Add(z, new(big.Int).SetUint64(gas-1))
	z.Quo(z, new(big.Int).SetUint64(gas))
	if !z.IsUint64() {
		panic("outside fixture range")
	}
	return z.Uint64()
}

type window struct {
	last, gas, paidSat uint64
	complete, fresh    bool
}
type tariff struct {
	base, prior, seen uint64
}

func (p tariff) next(w window) tariff {
	if w.last <= p.seen || !w.complete || !w.fresh || w.gas == 0 {
		return p
	}
	// Complete non-overlapping windows are consumed once. No running deficit is passed forward.
	target := min(2*p.base, max(p.base, settlementRate(w.paidSat, w.gas)))
	p.prior = min(11*p.prior/10, max((9*p.prior+9)/10, target))
	p.seen = w.last
	return p
}
func TestPriceOnlyForward(t *testing.T) {
	for _, k := range []uint64{8033, 15519, 5980} {
		start := settlementRate(k, 25000000)
		p := tariff{start, start, 0}
		initial := p
		for _, w := range []window{{1, 0, k, true, true}, {1, 100000, k, false, true}, {1, 100000, k, true, false}} {
			if p.next(w) != p {
				t.Fatal("invalid update", w)
			}
		}
		for i := range 16 {
			n := uint64(1)
			if i >= 8 {
				n = 250
			}
			w := window{uint64(i + 1), 8 * n * 100000, 8 * k, true, true}
			next := p.next(w)
			if next.prior > 2*start || next.prior < start || next.prior*10 > 11*p.prior || next.prior*10 < 9*p.prior || next.next(w) != next {
				t.Fatal(i, p, next)
			}
			if i == 0 || i == 7 || i == 8 || i == 15 {
				fmt.Printf("quote cost=%d count=%d epoch=%d initialWeiGas=%d nextWeiGas=%d totalSatAt100k=%.5f\n", k, n, i+1, start, next.prior, 100+float64(next.prior)/100000)
			}
			if i == 7 && next.prior != 2*start {
				t.Fatal("did not hit cap")
			}
			p = next
		}
		if p.prior != start || initial.prior != start {
			t.Fatal(p)
		}
	}
}
func TestLowActivityAndDemandCaps(t *testing.T) {
	const k = 15519
	floor := uint64(10000000)
	base := settlementRate(k, 25000000)
	// New offers must respect user caps even if the historical-average model expects full participation.
	for _, q := range []uint64{12500000, floor + base, floor + 2*base} {
		admitted := 0
		for i := range 250 {
			cap := uint64(25000000)
			if i < 100 {
				cap = 12500000
			} else if i < 180 {
				cap = 17500000
			}
			if q <= cap {
				admitted++
			}
		}
		// Aggregate for the fixed 100,000 gas transfers before display conversion to sat.
		credit := uint64(admitted) * q
		fmt.Printf("caps quoteWeiGas=%d admitted=%d deferred=%d fixedBitcoin=%d feeCreditSat=%.5f\n", q, admitted, 250-admitted, k, float64(credit)/100000)
		if q == floor+2*base && admitted != 70 || q == floor+base && admitted != 150 || q == 12500000 && admitted != 250 {
			t.Fatal(q, admitted)
		}
	}
	if settlementRate(15519, 25000000) != 6207600 || settlementRate(8033, 25000000) != 3213200 || settlementRate(5980, 25000000) != 2392000 {
		t.Fatal("rate mismatch")
	}
}
func TestLongSilenceAndServiceCaps(t *testing.T) {
	// This is an upper bound on the number of discretionary offers, never a release of existing holds.
	for _, k := range []int{15519, 5980} {
		for _, d := range []int{4 * hour, 2 * day, 3 * day, 7 * day} {
			xs := regular(90, day, d)
			ds, _ := group(xs, 250, 0, false)
			const gross = 500000
			count := min(gross/k, len(ds))
			served := 0
			if count > 0 {
				served = ds[count-1].end
			}
			fmt.Printf("cash budget=%d cost=%d deadline_h=%d offered=90 couldReserve=%d wouldDefer=%d allInCost=%d\n", gross, k, d/hour, served, 90-served, len(ds)*k)
			if count*k > gross || served < 90 && (count+1)*k <= gross {
				t.Fatal(count, served)
			}
		}
	}
}

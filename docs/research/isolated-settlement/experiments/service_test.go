package settlement

import (
	"fmt"
	"math"
	"math/rand/v2"
	"slices"
	"testing"
)

// Only the deadline and capacity vary within a given sender scenario.
// Censoring undrained work at the end of the arrival period would hide the backlog.
func runQueue(t *testing.T, n, step, age, depth, proof, slots int) Result {
	t.Helper()
	stride := uint64(10 * minute * 1000 * depth)
	next := func(prev uint64) uint64 { return (prev/stride + 1) * stride }
	env := Env{RateSatVB: 10, EstimateVB: 5000, FloorWei: 10_000_000, DepositWei: 120_000_000, Slots: slots, Verifiers: 2, SendMs: 10000, ProofMs: uint64(proof) * 1000, NextBlock: next}
	// Simulate admits a transaction at its exact upper bound.
	// Subtract 1 ms to reproduce a dispatch-first tie on integer-second arrivals.
	limit := uint64(age)*1000 - 1
	p := Policy{PriceGas: 200_000_000, SoftMs: limit, CapMs: limit, InFlight: 1}
	xs := make([]Tx, n)
	for i := range xs {
		xs[i] = Tx{ArriveMs: uint64(i*step) * 1000, Gas: 100000}
	}
	r, err := Simulate(env, p, xs)
	if err != nil || r.Included != n || r.Deferred != 0 || r.SeqSat != uint64(len(r.Batches))*8033 || r.VoteSat != uint64(len(r.Batches))*7486 {
		t.Fatalf("invalid result %v n=%d", err, n)
	}
	return r
}

func TestServiceCliffs(t *testing.T) {
	for _, d := range []int{1, 6, 100} {
		for _, age := range []int{5, 5 * minute, 15 * minute, 20 * minute, 30 * minute, 2 * hour, 4 * hour, 6 * hour, day} {
			r := runQueue(t, 1440, 60, age, d, 0, 250)
			ds, _ := group(regular(1440, 60, age), 250, 0, false)
			if len(ds) != len(r.Batches) {
				t.Fatalf("count differs %d %d", d, age)
			}
			done, older := 0, 0
			for _, b := range r.Batches {
				if b.FinalMs <= day*1000 {
					done++
				}
				if b.ProvenMs-b.SealMs >= 169*hour*1000 {
					older++
				}
			}
			fmt.Printf("queue permin d=%3d age=%5d batches=%4d past_day=%4d proof_after_169h=%4d final50_h=%.2f finalMax_h=%.2f drain_h=%.2f\n", d, age, len(ds), len(ds)-done, older, float64(r.Final.P50)/(hour*1000), float64(r.Final.Max)/(hour*1000), float64(r.DrainMs)/(hour*1000))
		}
	}
}

func TestLongRunCapacity(t *testing.T) {
	for _, d := range []int{1, 6, 100} {
		// For the single-slot idealization each completed batch needs two sequential stages.
		daily := float64(day) / (2 * float64(d) * 10 * minute)
		if d == 1 && daily != 72 || d == 6 && daily != 12 || d == 100 && daily != 0.72 {
			t.Fatal(daily)
		}
		if daily*250 >= 86400 {
			t.Fatal("one per second should overload")
		}
		for _, slots := range []int{250, 1000, 2000} {
			r := runQueue(t, 86400, 1, 6*hour, d, 0, slots)
			fmt.Printf("capacity persecdaily d=%d slots=%d batches=%d capacityTxDay=%.2f drain_h=%.2f\n", d, slots, len(r.Batches), daily*float64(slots), float64(r.DrainMs)/(hour*1000))
		}
	}
}

func TestNoGasVolumeDoesNotMeanNoDemand(t *testing.T) {
	// Cross-check backlog and DA age using a four-per-second burst from the pricing replay.
	env := Env{RateSatVB: 10, EstimateVB: 5000, FloorWei: 10000000, Slots: 250, Verifiers: 2, SendMs: 10000, NextBlock: func(prev uint64) uint64 {
		if prev < 300000 {
			return 300000
		}
		return prev + 600000 - (prev-300000)%600000
	}}
	xs := make([]Tx, 14400)
	for i := range xs {
		xs[i] = Tx{ArriveMs: uint64(i) * 250, Gas: 100000}
	}
	for _, age := range []int{5, 60, 300} {
		ms := uint64(age) * 1000
		r, err := Simulate(env, Policy{PriceGas: 200000000, SoftMs: ms, CapMs: ms, InFlight: 1}, xs)
		if err != nil {
			t.Fatal(err)
		}
		oldPub, oldProof, oldVote := 0, 0, 0
		for _, b := range r.Batches {
			if b.PublishedMs-b.SealMs >= 169*hour*1000 {
				oldPub++
			}
			if b.ProvenMs-b.SealMs >= 169*hour*1000 {
				oldProof++
			}
			if b.FinalMs-b.SealMs >= 169*hour*1000 {
				oldVote++
			}
		}
		if age == 5 && len(r.Batches) != 686 || age == 60 && len(r.Batches) != 60 || age == 300 && len(r.Batches) != 58 {
			t.Fatal(age, len(r.Batches))
		}
		fmt.Printf("burst4ps inclusiveAge=%ds batches=%d past169hPub=%d past169hProof=%d past169hVote=%d\n", age, len(r.Batches), oldPub, oldProof, oldVote)
	}
}

func TestDeadlineCliffAndSplitOrders(t *testing.T) {
	for _, h := range []int{4 * hour, 6 * hour, 12 * hour, day, 2 * day, 3 * day, 7 * day} {
		rng := rand.New(rand.NewPCG(1234, 5678))
		counts := make([]int, 2000)
		waits := make([]int, 0, 200000)
		mixed, maximum, total := 0, 0, 0
		for j := range counts {
			xs := make([]order, 90)
			// Conditional on exactly 90 arrivals in a 90-day horizon, with independent uniform arrival times.
			for i := range xs {
				at := rng.IntN(90 * day)
				xs[i] = order{at, at + h, 1}
			}
			slices.SortFunc(xs, func(a, b order) int { return a.at - b.at })
			ds, _ := group(xs, 250, 0, false)
			check(t, xs, ds, 250)
			counts[j] = len(ds)
			total += len(ds)
			for _, g := range ds {
				for _, x := range xs[g.first:g.end] {
					w := g.at - x.at
					waits = append(waits, w)
					maximum = max(maximum, w)
				}
			}
			for i := range xs {
				if rng.IntN(10) == 0 {
					xs[i].due = xs[i].at
				}
			}
			urgent, _ := group(xs, 250, 0, false)
			check(t, xs, urgent, 250)
			if len(urgent) < len(ds) {
				t.Fatal("earlier deadlines gave fewer batches")
			}
			mixed += len(urgent)
		}
		slices.Sort(waits)
		slices.Sort(counts)
		m := float64(total) / float64(len(counts))
		// Check the fixed-count approximation against the renewal limit for a Poisson input.
		approx := 90 / (1 + float64(h)/day)
		if math.Abs(m-approx) > 1.5 || maximum > h {
			t.Fatal(m, approx)
		}
		fmt.Printf("random90 hours=%3d meanBatches=%.2f p05=%d p95=%d meanWith10pctImmediate=%.2f userMedianHours=%.2f p95Hours=%.2f\n", h/hour, m, counts[99], counts[1899], float64(mixed)/float64(len(counts)), float64(waits[len(waits)/2])/hour, float64(waits[95*len(waits)/100-1])/hour)
	}
}

func TestFeeStep(t *testing.T) {
	// Holding the number of messages fixed, isolation makes even perfect packing powerless against rate risk.
	ten, _ := cost(10, 0)
	_, v := cost(10, 2)
	twenty, v2 := cost(20, 2)
	now, later := ten+v, twenty+v2
	if later != 31040 || now != 15519 || later <= 2*now {
		t.Fail()
	}
	// A rate predictor can lose in either direction. A split is never cheaper at a flat price.
	if later-now != 15521 || 2*now != 31038 {
		t.Fatal(now, later)
	}
}

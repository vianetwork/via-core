package settlement

import (
	"fmt"
	"math/rand/v2"
	"slices"
	"testing"
)

// Retrospective comparison of candidate time bounds. The user must choose before any promise.
// A real offer requires funding now, irrespective of how a past trace grouped.
func feasible(xs []order, allowed []int, cap, satPerGroup, budget int) (int, int) {
	trial := slices.Clone(xs)
	for _, window := range allowed {
		for i, x := range xs {
			trial[i].due = min(x.due, x.at+window)
		}
		ds, _ := group(trial, cap, 0, false)
		if len(ds)*satPerGroup <= budget {
			return window, len(ds)
		}
	}
	return -1, 0
}

func TestShortestAffordableBound(t *testing.T) {
	ages := []int{5, 30 * minute, 2 * hour, 4 * hour, 6 * hour, 12 * hour, day, 2 * day, 3 * day, 7 * day}
	for _, r := range []struct{ cost, step, limit, age int }{
		{15519, day, 7 * day, 3 * day}, {5980, day, 7 * day, 2 * day}, {15519, day, 4 * hour, -1},
		{15519, day - 1, 7 * day, 2 * day}, {31040, day, 7 * day, 7 * day}, {77599, day, 7 * day, -1},
	} {
		got, count := feasible(regular(90, r.step, r.limit), ages, 250, r.cost, 500000)
		if got != r.age {
			t.Fatal(r, got)
		}
		fmt.Printf("offer cost=%d spacing=%d maxWait_s=%d budget=500000 chosen_s=%d closesIfFeasible=%d\n", r.cost, r.step, r.limit, got, count)
	}
}

func TestRandomFundingRisk(t *testing.T) {
	// Reserve tests use independent seeds from the timing comparison.
	const runs = 4000
	for _, profile := range []struct{ cost, delay int }{{15519, 48}, {15519, 72}, {5980, 4}, {5980, 24}} {
		rng := rand.New(rand.NewPCG(49100, 49200))
		overs := 0
		observations := make([]int, runs)
		for j := range runs {
			xs := make([]order, 90)
			for i := range xs {
				a := rng.IntN(90 * day)
				xs[i] = order{a, a + profile.delay*hour, 1}
			}
			slices.SortFunc(xs, func(a, b order) int { return a.at - b.at })
			ds, _ := group(xs, 250, 0, false)
			observations[j] = len(ds) * profile.cost
			if observations[j] > 500000 {
				overs++
			}
		}
		slices.Sort(observations)
		fmt.Printf("stress offerCost=%d delay_h=%d budget=500000 p50=%d p95=%d p99=%d exceed=%d/%d\n", profile.cost, profile.delay, observations[1999], observations[3799], observations[3959], overs, runs)
		if profile.cost == 15519 && profile.delay == 48 && (overs == 0 || overs == runs) {
			t.Fatal(overs)
		}
	}
}

func TestMandatoryWorkCannotWait(t *testing.T) {
	for _, advance := range []bool{false, true} {
		var xs []order
		for i := range 90 {
			a, b := i*day, i*day+hour
			if advance {
				xs = append(xs, order{a, a + 4*hour, 1}, order{b, b, 1})
			} else {
				xs = append(xs, order{a, a, 1}, order{b, b + 4*hour, 1})
			}
		}
		gs, _ := group(xs, 250, 0, false)
		check(t, xs, gs, 250)
		if advance && len(gs) != 90 || !advance && len(gs) != 180 {
			t.Fatal(advance, len(gs))
		}
	}
}

func TestNoDemandIsNotFreeSettlement(t *testing.T) {
	const year = 365
	for _, k := range []int{15519, 5980} {
		for _, d := range []int{4 * hour, 48 * hour, 72 * hour, 168 * hour} {
			ds, _ := group(regular(year, day, d), 250, 0, false)
			if len(ds)*k <= year*125 {
				t.Fatal("must still show sponsorship")
			}
			fmt.Printf("annual daily cap_h=%d perClose=%d batches=%d expense=%d netGap=%d\n", d/hour, k, len(ds), k*len(ds), k*len(ds)-year*125)
		}
	}
	if ds, _ := group(nil, 250, 0, false); len(ds) != 0 {
		t.Fatal("idle created spend")
	}
}

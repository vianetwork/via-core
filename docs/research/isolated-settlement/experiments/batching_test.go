package settlement

import (
	"fmt"
	"math/rand/v2"
	"slices"
	"testing"
)

const (
	minute = 60
	hour   = 60 * minute
	day    = 24 * hour
)

type order struct {
	at, due int
	slots   int
}
type dispatch struct {
	first, end, at int
}

// Seconds are relative to the beginning of a synthetic trace.
// A deadline takes precedence over an arrival at the same instant.
func group(xs []order, capacity, trigger int, strict bool) ([]dispatch, int) {
	var out []dispatch
	start, bound, used := 0, 0, 0
	closeAt := func(at int, end int) {
		out = append(out, dispatch{start, end, at})
		start, used = end, 0
	}
	for i, x := range xs {
		if x.slots < 1 || x.slots > capacity || x.due < x.at || i > 0 && xs[i-1].at > x.at {
			panic("invalid synthetic request")
		}
		if used > 0 && !strict && x.at >= bound {
			closeAt(bound, i)
		}
		if used+x.slots > capacity {
			if strict {
				return out, len(xs) - start
			}
			closeAt(x.at, i)
		}
		if used == 0 {
			bound = x.due
		}
		bound = min(bound, x.due)
		used += x.slots
		if trigger > 0 && i-start+1 >= trigger || !strict && (used == capacity || bound == x.at) {
			closeAt(x.at, i+1)
		}
	}
	if start < len(xs) && !strict {
		closeAt(bound, len(xs))
	}
	return out, len(xs) - start
}

func regular(n, step, horizon int) []order {
	xs := make([]order, n)
	for i := range xs {
		xs[i] = order{i * step, i*step + horizon, 1}
	}
	return xs
}

func cost(rate, votes uint64) (uint64, uint64) {
	var c Checked
	seq := c.Add(PairSat(&c, PublicationScript, rate, 0), PairSat(&c, ProofScript, rate, 0))
	v := c.Mul(votes, PairSat(&c, VoteScript, rate, 0))
	if c.Err != nil {
		panic(c.Err)
	}
	return seq, v
}

func TestPinnedArithmetic(t *testing.T) {
	for _, r := range []struct{ rate, seq, votes uint64 }{{1, 802, 748}, {2, 1605, 1496}, {11, 8835, 8234}, {10, 8033, 7486}, {20, 16066, 14974}} {
		s, v := cost(r.rate, 2)
		if s != r.seq || v != r.votes {
			t.Errorf("rate %d seq %d votes %d", r.rate, s, v)
		}
	}
	for _, r := range []uint64{1, 2, 3, 10, 11, 19, 20, 30, 50, 100} {
		s, v := cost(r, 2)
		t.Logf("paid rate=%d seq=%d votes=%d all=%d needed at 1.00/1.20/1.25, frozen 125 = %d/%d/%d same-rate 1.25 = %d",
			r, s, v, s+v, (s+v+124)/125, ((s+v)*120+12499)/12500, ((s+v)*125+12499)/12500,
			((s+v)*250+100*(200+5*r)-1)/(100*(200+5*r)))
	}
}

func TestThresholdResidual(t *testing.T) {
	for _, r := range []struct{ n, until, bounded, left int }{
		{0, 0, 0, 0}, {1, 0, 1, 1}, {3, 0, 1, 3}, {155, 0, 1, 155}, {156, 1, 1, 0}, {157, 1, 2, 1}, {250, 1, 2, 94}, {312, 2, 2, 0},
	} {
		xs := regular(r.n, 1, 4*hour)
		strict, l := group(xs, 250, 156, true)
		bounded, b := group(xs, 250, 156, false)
		cheapest, missing := group(xs, 250, 0, false)
		if len(strict) != r.until || len(bounded) != r.bounded || l != r.left || b != 0 || missing != 0 || len(cheapest) != (r.n+249)/250 {
			t.Fatal(r)
		}
	}
	_, l := group(regular(251, 1, hour), 250, 311, true)
	if l != 251 {
		t.Fatal("unattainable threshold swallowed demand")
	}
}

func check(t *testing.T, xs []order, ds []dispatch, cap int) {
	t.Helper()
	n := 0
	for _, d := range ds {
		if d.first != n || d.end <= n {
			t.Fatal("loss, duplicate or empty")
		}
		slots := 0
		for _, x := range xs[n:d.end] {
			slots += x.slots
			if x.at > d.at || d.at > x.due {
				t.Fatal("dispatch outside promise")
			}
		}
		if slots > cap {
			t.Fatal("overfilled")
		}
		n = d.end
	}
	if n != len(xs) {
		t.Fatal("unserved")
	}
}

// Find a lower bound with hindsight over every feasible partition of the same FIFO stream.
func optimal(xs []order, cap int) int {
	dp := make([]int, len(xs)+1)
	for j := 1; j <= len(xs); j++ {
		dp[j] = j
		used := 0
		for i := j - 1; i >= 0; i-- {
			used += xs[i].slots
			if used > cap || xs[i].due <= xs[j-1].at && i < j-1 {
				break
			}
			dp[j] = min(dp[j], dp[i]+1)
			if xs[i].due == xs[j-1].at {
				break
			}
		}
	}
	return dp[len(xs)]
}

func TestDeadlineVersusAllPartitions(t *testing.T) {
	rng := rand.New(rand.NewPCG(491, 492))
	for run := 0; run < 10000; run++ {
		cap := 1 + rng.IntN(10)
		xs := make([]order, rng.IntN(34))
		at := 0
		for i := range xs {
			at += 1 + rng.IntN(4)
			xs[i] = order{at, at + 1 + rng.IntN(22), 1 + rng.IntN(cap)}
		}
		result, _ := group(xs, cap, 0, false)
		check(t, xs, result, cap)
		if len(result) != optimal(xs, cap) {
			t.Fatal(run, xs, result)
		}
	}
}

func TestFairDeadline(t *testing.T) {
	xs := regular(90, day, 72*hour)
	xs[1].due = day + minute
	groups, _ := group(xs, 250, 0, false)
	check(t, xs, groups, 250)
	if groups[0] != (dispatch{0, 2, day + minute}) || len(groups) != 31 {
		t.Fatal(groups)
	}
	// A later order cannot move the absolute deadline after a restart.
	reloaded := slices.Clone(xs)
	again, _ := group(reloaded, 250, 0, false)
	if !slices.Equal(groups, again) {
		t.Fatal("clock changed")
	}
}

func TestDailyAndBursts(t *testing.T) {
	s, v := cost(10, 2)
	for _, src := range []struct {
		name    string
		n, step int
	}{{"empty90", 0, day}, {"daily90", 90, day}, {"three", 3, hour}, {"permin", 1440, minute}, {"burst", 157, 0}, {"persec", 86400, 1}} {
		for _, d := range []int{5, 5 * minute, 15 * minute, 20 * minute, 30 * minute, 2 * hour, 4 * hour, 6 * hour, 12 * hour, day, 3 * day, 7 * day} {
			xs := regular(src.n, src.step, d)
			groups, _ := group(xs, 250, 0, false)
			check(t, xs, groups, 250)
			n := uint64(len(groups))
			var tail int
			for _, g := range groups {
				tail = max(tail, g.at-xs[g.first].at)
			}
			fmt.Printf("window %-9s bound=%6ds batches=%5d seq=%10d votes=%10d expense=%10d credit=%9d maxwait=%6ds\n", src.name, d, n, s*n, v*n, (s+v)*n, len(xs)*125, tail)
		}
	}
}

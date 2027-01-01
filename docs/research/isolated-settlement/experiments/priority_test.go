package settlement

import (
	"fmt"
	"math/rand/v2"
	"slices"
	"testing"
)

// Use common synthetic blocks for both policies so the result only reflects queue order.
// Blocks measure maturity of an individual request, never wall-clock intervals from epoch zero.
type sample struct {
	first, end, worst, age, publication float64
	risk                                int
}

func schedule(releases, blocks []float64, depth int, expedite bool, proofSeconds float64) sample {
	var result sample
	if len(releases) == 0 {
		return result
	}
	next := func(t float64) float64 {
		idx, _ := slices.BinarySearch(blocks, t+10)
		return blocks[idx+depth-1]
	}
	var publish, verify int
	ready := make([]float64, 0, len(releases))
	var free, priorVote float64
	for verify < len(releases) {
		canProve := verify < len(ready)
		takeProof := canProve && (publish == len(releases) || ready[verify] <= releases[publish] || expedite && ready[verify] <= free)
		if !takeProof {
			publication := next(max(free, releases[publish]))
			ready = append(ready, max(publication, releases[publish]+proofSeconds))
			if publish == 0 {
				result.publication = publication
			}
			publish++
			free = publication
			continue
		}
		free = next(max(free, ready[verify]))
		priorVote = next(max(free, priorVote))
		if verify == 0 {
			result.first = priorVote
		}
		result.worst = max(result.worst, priorVote-releases[verify])
		result.age = max(result.age, free-releases[verify])
		if free-releases[verify] >= 169*hour {
			result.risk++
		}
		verify++
	}
	result.end = priorVote
	return result
}

func TestPriorityDuringBurst(t *testing.T) {
	type line struct {
		slots      int
		prioritize bool
		proof      int
	}
	for _, cfg := range []line{{250, false, 0}, {250, true, 0}, {2000, true, 0}, {250, true, 30 * minute}, {2000, true, 30 * minute}} {
		rng := rand.New(rand.NewPCG(7839, 7980))
		const n = 43200
		releases := []float64{}
		for i := 0; i < n; i += cfg.slots {
			at := float64(min(i+cfg.slots, n)-1) / 4
			if i+cfg.slots > n {
				at = float64(i)/4 + 4*hour
			}
			releases = append(releases, at)
		}
		const replicates = 1000
		var first, end, worst, late []float64
		for k := 0; k < replicates; k++ {
			var at float64
			blocks := make([]float64, 2600)
			for i := range blocks {
				at += 600 * rng.ExpFloat64()
				blocks[i] = at
			}
			a := schedule(releases, blocks, 6, cfg.prioritize, float64(cfg.proof))
			if a.first < a.publication || a.worst < a.first-releases[0] || a.end < releases[len(releases)-1] {
				t.Fatal(a)
			}
			first = append(first, (a.first-releases[0])/hour)
			end = append(end, (a.end-3*hour)/hour)
			worst = append(worst, a.worst/hour)
			late = append(late, float64(a.risk))
		}
		for _, v := range [][]float64{first, end, worst, late} {
			slices.Sort(v)
		}
		fmt.Printf("priority slots=%4d oldestProof=%t proof_s=%4d batches=%3d expense=%d firstSealToVote50/95_h=%.2f/%.2f drain50/95_h=%.2f/%.2f worstSealToVote95_h=%.2f proofAtRisk50/95=%.0f/%.0f\n", cfg.slots, cfg.prioritize, cfg.proof, len(releases), len(releases)*15519, first[499], first[949], end[499], end[949], worst[949], late[499], late[949])
		if cfg.slots == 250 && (!cfg.prioritize && first[949] < 50 || cfg.prioritize && first[949] > 7) {
			t.Fatal(first[949])
		}
	}
}

func TestNoFreeThroughput(t *testing.T) {
	blocks := make([]float64, 1000)
	for i := range blocks {
		blocks[i] = float64((i + 1) * 600)
	}
	releases := make([]float64, 80)
	for _, depth := range []int{1, 6} {
		fifo := schedule(releases, blocks, depth, false, 0)
		next := schedule(releases, blocks, depth, true, 0)
		if fifo.end != next.end || next.first != float64(depth*3*600) || fifo.first <= next.first || fifo.end != float64(depth*(2*len(releases)+1)*600) {
			t.Fatalf("d=%d %v %v", depth, fifo, next)
		}
	}
}

func TestAdverseBurstTiming(t *testing.T) {
	// One day apart is a decision boundary and cannot be treated as a measured savings rate.
	for _, delta := range []int{-1, 0, 1} {
		xs := regular(90, day+delta, day)
		ds, _ := group(xs, 250, 0, false)
		if delta < 0 && len(ds) != 45 || delta >= 0 && len(ds) != 90 {
			t.Fatal(delta, len(ds))
		}
	}
	// Two hundred and fifty-one requests can force two funded closes in the first minute.
	xs := regular(251, 0, 48*hour)
	ds, _ := group(xs, 250, 0, false)
	if len(ds) != 2 {
		t.Fatal(ds)
	}
}

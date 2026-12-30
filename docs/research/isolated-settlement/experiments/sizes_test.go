package settlement

import (
	"fmt"
	"testing"
)

// All figures are byte counts. No transaction is constructed.
// The marker and flag are part of the total size only.
func vbytes(base, witness int) int { return (base*4 + 2 + witness + 3) / 4 }
func sat(kvb, vb int) int          { return (kvb*vb + 999) / 1000 }

func TestMessageEconomics(t *testing.T) {
	// For payloads of 40 or 154 bytes the carrier script needs two or three push/op bytes respectively.
	for _, wallet := range []int{107, 108, 109} {
		commit := vbytes(10+41+31+43, wallet)
		reveal := func(n int) int { return vbytes(10+82+31, wallet+102+n) }
		// The frame is 1 item count + three length bytes + 65 and 33 fixed bytes.
		publication, proof, vote := reveal(250), reveal(210), reveal(124)
		old := 4*commit + publication + proof + 2*vote
		anchor := vbytes(10+41+31+9+3+154, wallet)
		approval := vbytes(10+41+31+9+2+40, wallet)
		short := anchor + 2*approval
		if old < 1494 || old > 1496 || short != 598 || anchor != 276 || approval != 161 {
			t.Fatal(old, short)
		}
		fmt.Printf("bytes wallet_witness=%d commit=%d reveals=%d,%d,%d old=%d compact=%d\n", wallet, commit, publication, proof, vote, old, short)
		if wallet != 108 {
			continue
		}
		for _, kvb := range []int{210, 300, 1000, 2000, 10000, 20000} {
			r := (kvb + 1000) / 1000
			seq, v := cost(uint64(r), 2)
			perTx := 4*sat(kvb, commit) + sat(kvb, publication) + sat(kvb, proof) + 2*sat(kvb, vote)
			three := sat(kvb, anchor) + 2*sat(kvb, approval)
			fmt.Printf("rate estimate_sat_kvb=%d buffered_rate=%d pair_model=%d same_layout_ideal=%d compact_ideal=%d\n", kvb, r, seq+v, perTx, three)
			if kvb == 10000 && (perTx != 14940 || three != 5980 || seq+v != 17069) {
				t.Fatal(kvb)
			}
			if perTx < sat(kvb, old) || three < sat(kvb, short) {
				t.Fatal("truncated")
			}
		}
	}
}

func TestRateAndSelection(t *testing.T) {
	if sat(1630, 272) != 444 || sat(5000, 272) != 1360 {
		t.Fatal("round up each fee")
	}
	if sat(1000, 203) != 203 {
		t.Fatal("fan-out")
	}
	// At the same rate an extra input already required for payment yields no avoidable consolidation credit.
	for _, n := range []int{1, 2, 5, 20} {
		spendNow := (n - 1) * 69 * 10
		saveLater := (n - 1) * 69 * 2
		if spendNow-saveLater < 0 || n == 1 && spendNow != 0 {
			t.Fatal(n)
		}
	}
}

func shares(n int) int {
	if n <= 0 {
		panic("invalid synthetic blob")
	}
	return 1 + (max(0, n-478)+481)/482
}
func gas(tx, blobs, numShares int) int { return tx*75000 + blobs*700 + numShares*4096 }

func TestDASeparateReadyBlobs(t *testing.T) {
	for b, s := range map[int]int{1: 1, 478: 1, 479: 2, 960: 2, 961: 3, 1000: 3, 13786: 29} {
		if shares(b) != s {
			t.Fatal(b, s)
		}
	}
	count := 10 * (shares(1000) + shares(13786))
	separateGas := gas(20, 20, count)
	joint := gas(1, 20, count)
	packed := gas(1, 1, shares(10*(1000+13786)))
	if separateGas-joint != 19*75000 || count != 320 || packed >= joint {
		t.Fatal(separateGas, joint, packed)
	}
	fmt.Printf("data estimateGas separate=%d together=%d packed=%d delta=%d\n", separateGas, joint, packed, separateGas-joint)
	// For this simplifying rate, a removed submission saves 300 micro-TIA in estimated gas.
	// Delayed work can only recover this saving if the inputs really become available together.
	if (separateGas-joint)*4/1000 != 5700 {
		t.Fail()
	}
}

func TestFundedEarlyFlush(t *testing.T) {
	// This evaluates four bursts of 60, either 20 s or 35 min apart, each clearing the compact 1.25x target.
	// One unresolved batch disables any further early close until its settlement completes.
	for _, gap := range []int{20, 2100} {
		xs := regular(240, 0, 2*hour)
		for i := range xs {
			xs[i].at = i / 60 * gap
			xs[i].due = xs[i].at + 2*hour
		}
		plain, _ := group(xs, 250, 0, false)
		if len(plain) != 1 {
			t.Fatal("baseline no longer fits")
		}
		for _, blockEarly := range []bool{false, true} {
			batches, ready, pending := 0, 0, 0
			for i := range 4 {
				at := gap*i + 15
				pending += 60
				if pending*125 >= 7475 && (!blockEarly || at >= ready) {
					batches++
					pending = 0
					ready = at + 1800
				}
			}
			if pending != 0 {
				batches++
			}
			want := 4
			if blockEarly && gap == 20 {
				want = 2
			}
			if batches != want {
				t.Fatal(gap, blockEarly, batches)
			}
			fmt.Printf("early microgap_s=%d guarded=%t batches=%d cost=%d vs %d\n", gap, blockEarly, batches, batches*5980, 5980)
		}
	}
}

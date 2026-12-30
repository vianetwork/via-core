package settlement

import "testing"

// The sender already has an L2 balance. An eventual withdrawal consumes its
// own round on both paths, with no second customer to share either cost.
func TestOneTransferThenSilence(t *testing.T) {
	e := env()
	e.Verifiers = 2
	idle := run(t, e, baseline, nil)
	equal(t, "idle batches", len(idle.Batches), 0)
	equal(t, "idle miner fees", idle.SeqSat+idle.VoteSat, 0)
	equal(t, "idle credit", idle.L2Wei, 0)

	transfer := Tx{Gas: 100_000}
	one := run(t, e, baseline, []Tx{transfer})
	later := baseline
	later.SoftMs, later.CapMs = 4*hourMs, 4*hourMs
	wait := run(t, e, later, []Tx{transfer})
	for _, r := range []Result{one, wait} {
		if len(r.Batches) != 1 || r.Included != 1 || r.Deferred != 0 {
			t.Fatal("expected one isolated transfer")
		}
		equal(t, "opened at arrival", r.Batches[0].OpenMs, transfer.ArriveMs)
		equal(t, "ordinary fee credit", r.L2Wei, 125*WeiPerSat)
		equal(t, "sequencer", r.SeqSat, 8033)
		equal(t, "two votes", r.VoteSat, 7486)
	}
	a, b := one.Batches[0], wait.Batches[0]
	equal(t, "seal", a.SealMs, 5*secondMs)
	equal(t, "publication", a.PublishedMs, 5*minuteMs)
	equal(t, "proof", a.ProvenMs, 15*minuteMs)
	equal(t, "final vote", a.FinalMs, 25*minuteMs)
	equal(t, "extra seal wait", b.SealMs-a.SealMs, 14_395*secondMs)
	equal(t, "extra wait to final vote", b.FinalMs-a.FinalMs, 240*minuteMs)
	t.Logf("one transfer, both clocks: 125 sat-equivalent credit, %d sat publisher, %d sat votes, final at %d or %d min",
		one.SeqSat, one.VoteSat, a.FinalMs/minuteMs, b.FinalMs/minuteMs)

	// The second transaction stands in for the withdrawal's settlement work.
	// Its gas cost and the recipient's ability to claim are outside this model.
	const days = 3 * 365
	exit := Tx{ArriveMs: days * 24 * hourMs}
	both := run(t, e, baseline, []Tx{transfer, exit})
	if len(both.Batches) != 2 || both.Batches[1].OpenMs != exit.ArriveMs {
		t.Fatal("an idle interval must create no intervening batches")
	}
	equal(t, "first batch independent of later demand", both.Batches[0], a)
	last := both.Batches[1]
	exitBill := bill{int64(last.SeqSat), int64(last.VoteSat)}
	equal(t, "withdrawal round", exitBill, bill{8033, 7486})
	payout := fee(254, 10_000)
	const standby = days * 1_000 // Illustrative daily charge to the publisher alone.
	for _, tc := range []struct {
		name               string
		first, combined    bill
		total, withStandby int64
	}{
		{"separate", bill{int64(a.SeqSat), int64(a.VoteSat)}, bill{16066, 14972}, 33578, 1128578},
		{"compact", compact(10_000, 10_000), bill{10793, 10706}, 24039, 1119039},
	} {
		rounds := bill{tc.first.publisher + exitBill.publisher, tc.first.votes + exitBill.votes}
		equal(t, tc.name+" by payer", rounds, tc.combined)
		equal(t, tc.name+" Bitcoin including payout", rounds.total()+payout, tc.total)
		equal(t, tc.name+" with illustrative standby", rounds.total()+payout+standby, tc.withStandby)
		t.Logf("%s: first round %d sat, with withdrawal %d publisher + %d votes + %d payout = %d sat, with standby %d sat",
			tc.name, tc.first.total(), rounds.publisher, rounds.votes, payout, tc.total, tc.withStandby)
	}
}

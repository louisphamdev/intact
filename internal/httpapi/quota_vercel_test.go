package httpapi

import (
	"encoding/json"
	"testing"
)

func TestVercelQuotaShowsTheTokenPassAndTheBalance(t *testing.T) {
	read := func(body string) AccountQuota {
		var d vercelCredits
		if err := json.Unmarshal([]byte(body), &d); err != nil {
			t.Fatal(err)
		}
		return vercelQuota(d)
	}
	q := read(`{"balance":"2.5","token_pass":{"granted":"5","remaining":"4","resets_at":"2027-01-29T08:00:00.000Z",
		"window":{"limit":"1","used":"0.25","resets_at":null}}}`)
	want := []QuotaWindow{
		{Name: "5h", UsedPct: 25, Used: "$0.25", Limit: "$1.00"},
		{Name: "monthly", UsedPct: 20, Used: "$1.00", Limit: "$5.00", ResetAt: "2027-01-29T08:00:00.000Z"},
		{Name: "balance", UsedPct: -1, Limit: "$2.50"},
	}
	if q.Plan != "Token Pass" || len(q.Windows) != len(want) {
		t.Fatalf("got %+v", q)
	}
	for i, w := range want {
		if q.Windows[i] != w {
			t.Errorf("window %d: got %+v, want %+v", i, q.Windows[i], w)
		}
	}
	if q := read(`{"balance":"0"}`); q.Plan != "" || len(q.Windows) != 0 {
		t.Errorf("no pass: got %+v", q)
	}
}

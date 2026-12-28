//go:build parity || parity_store

package main

// A call of the group store is a script: operations that run in turn on a fresh database in memory. The result is one
// text for each operation. rust/parity/src/store.rs does the same, step for step.

import (
	"cmp"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"math/rand"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/louisphamdev/intact/internal/provider"
	"github.com/louisphamdev/intact/internal/store"
)

// storeEnv is the state of one script: the store and the random values that have a name, as "@c0".
type storeEnv struct {
	st    *store.Store
	names map[string]string // name → value
	order []string          // names in the order of their values
	count map[string]int
}

func (e *storeEnv) learn(kind, value string) {
	for _, n := range e.order {
		if e.names[n] == value {
			return
		}
	}
	name := "@" + kind + strconv.Itoa(e.count[kind])
	e.count[kind]++
	e.names[name] = value
	e.order = append(e.order, name)
}

func (e *storeEnv) resolve(v any) any {
	switch x := v.(type) {
	case string:
		if real, ok := e.names[x]; ok {
			return real
		}
	case []any:
		for i := range x {
			x[i] = e.resolve(x[i])
		}
	case map[string]any:
		for k := range x {
			x[k] = e.resolve(x[k])
		}
	}
	return v
}

var (
	storeTime   = regexp.MustCompile(`20\d\d-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z`)
	storeMillis = regexp.MustCompile(`\d{13,}`)
	storeCode   = regexp.MustCompile(` \(\d+\)`)
)

// clean replaces the random values and the times of this run.
func (e *storeEnv) clean(text string) string {
	for _, n := range e.order {
		text = strings.ReplaceAll(text, e.names[n], n)
	}
	now := time.Now()
	text = storeTime.ReplaceAllStringFunc(text, func(s string) string {
		if t, err := time.Parse(time.RFC3339, s); err == nil && now.Sub(t).Abs() < 24*time.Hour {
			return "NOW"
		}
		return s
	})
	return storeMillis.ReplaceAllStringFunc(text, func(s string) string {
		if n, err := strconv.ParseInt(s, 10, 64); err == nil && n > now.UnixMilli()-86_400_000 && n < now.UnixMilli()+86_400_000 {
			return "0"
		}
		return s
	})
}

// settle gives the times that the last operation wrote a value that does not depend on the clock.
func (e *storeEnv) settle(seq int) {
	now := time.Now()
	low, high := now.Add(-24*time.Hour).UTC().Format(time.RFC3339), now.Add(24*time.Hour).UTC().Format(time.RFC3339)
	text := fmt.Sprintf("2001-01-01T00:%02d:%02dZ", seq/60, seq%60)
	for _, c := range []string{"connections.created_at", "connections.updated_at", "api_keys.created_at", "api_keys.last_used",
		"profiles.created_at", "profiles.updated_at", "filters.created_at", "notify_channels.created", "notify_channels.last_at",
		"provider_models.first_seen", "provider_models.last_seen", "provider_models.test_at", "shape_changes.at", "shape_changes.verdict_at"} {
		table, column, _ := strings.Cut(c, ".")
		must(e.st.DB.Exec("UPDATE "+table+" SET "+column+" = ? WHERE "+column+" BETWEEN ? AND ?", text, low, high))
	}
	ms := int64(1_600_000_000_000 + seq*1000)
	for _, c := range []string{"contract_findings.created_at", "contract_findings.updated_at", "contract_findings.reviewed_at",
		"contract_finding_history.at", "contract_shapes.created_at", "contract_learned.first_seen", "contract_learned.last_seen",
		"contract_signatures.judged_at"} {
		table, column, _ := strings.Cut(c, ".")
		must(e.st.DB.Exec("UPDATE "+table+" SET "+column+" = ? WHERE "+column+" BETWEEN ? AND ?", ms,
			now.UnixMilli()-86_400_000, now.UnixMilli()+86_400_000))
	}
}

func must(_ sql.Result, err error) {
	if err != nil {
		panic(err)
	}
}

// storeArgs are the arguments that are not a type of the store.
type storeArgs struct {
	ID, Provider, Label, Secret, BaseURL, Token, RefreshToken, ExpiresAt, Name, Model, Day, Since, From, To, Msg, Conn string
	Key, Value, Class, Signature, Body, Error, State, Cause, By, Note, At, Status, Direction, Path, Type, Format       string
	Old, New, Who, FixedIn, ToolVersion, SwitcherVersion, In, Out, Record, Half, Request, Response, Kind, Subject      string
	Verdict, VerdictState, Action, Now, TraceID                                                                        string
	On, Live, OK, Ack, Resolved, TrustedOnly                                                                           bool
	KV                                                                                                                 map[string]string
	Models, IDs, Off, Members                                                                                          []string
	Keys                                                                                                               map[string]int64
	Fields                                                                                                             []store.ShapeField
	Numbers                                                                                                            []int64
	Input, Output, Cached, RPM, Ms, N, Limit, Days, Max, Version, Time                                                 int64
	Left, Conf                                                                                                         float64
}

func done(err error) (any, error) { return "ok", err }

// noRows is Ok(None) of the port.
func noRows[T any](v T, err error) (any, error) {
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	return v, err
}

func both[T any](v T, err error) (any, error) { return v, err }

func (e *storeEnv) run(name string, a storeArgs, raw []byte) (any, error) {
	s := e.st
	switch name {
	case "CreateConnection":
		c, err := s.CreateConnection(a.Provider, a.Label, a.Secret)
		e.learn("c", c.ID)
		return c, err
	case "ListConnections":
		return both(s.ListConnections())
	case "Secret":
		return both(s.Secret(a.ID))
	case "DeleteConnection":
		return done(s.DeleteConnection(a.ID))
	case "SetLabel":
		return done(s.SetLabel(a.ID, a.Label))
	case "SetProvider":
		return done(s.SetProvider(a.ID, a.Provider))
	case "SetMeta":
		return done(s.SetMeta(a.ID, a.KV))
	case "SetBaseURL":
		return done(s.SetBaseURL(a.ID, a.BaseURL))
	case "SetActive":
		return done(s.SetActive(a.ID, a.On))
	case "SetStandby":
		return done(s.SetStandby(a.ID, a.On))
	case "OAuth":
		c, err := s.OAuth(a.ID)
		return []string{c.RefreshToken, c.TokenURL, c.ClientID, c.ClientSecret, c.ExpiresAt}, err
	case "SetOAuth":
		return done(s.SetOAuth(a.ID, store.OAuthCreds{RefreshToken: a.RefreshToken, TokenURL: a.BaseURL, ClientID: a.Name,
			ClientSecret: a.Secret, ExpiresAt: a.ExpiresAt}))
	case "UpdateAccessToken":
		return done(s.UpdateAccessToken(a.ID, a.Token, a.ExpiresAt))
	case "UpdateAfterRefresh":
		return done(s.UpdateAfterRefresh(a.ID, a.Token, a.RefreshToken, a.ExpiresAt))
	case "CreateAPIKey":
		k, err := s.CreateAPIKey(a.Name, a.Models)
		e.learn("k", k.ID)
		e.learn("t", k.Key)
		e.learn("tail", "••••••••"+k.Key[len(k.Key)-4:])
		return k, err
	case "ListAPIKeys":
		return both(s.ListAPIKeys())
	case "RevealAPIKey":
		return both(s.RevealAPIKey(a.ID))
	case "SetAPIKeyEnabled":
		return done(s.SetAPIKeyEnabled(a.ID, a.On))
	case "SetAPIKeyModels":
		return done(s.SetAPIKeyModels(a.ID, a.Models))
	case "DeleteAPIKey":
		return done(s.DeleteAPIKey(a.ID))
	case "ValidAPIKey":
		return s.ValidAPIKey(a.Token), nil
	case "SetAPIKeyTrusted":
		return done(s.SetAPIKeyTrusted(a.ID, a.On))
	case "IsKeyTrusted":
		return s.IsKeyTrusted(a.ID), nil
	case "APIKeyInfoByToken":
		id, n, trusted, ok := s.APIKeyInfoByToken(a.Token)
		if !ok {
			return nil, nil
		}
		return []any{id, n, trusted}, nil
	case "APIKeyByToken":
		k, ok := s.APIKeyByToken(a.Token)
		if !ok {
			return nil, nil
		}
		return k, nil
	case "SetAPIKeyLimits":
		return done(s.SetAPIKeyLimits(a.ID, a.ExpiresAt, int(a.RPM)))
	case "Expired":
		now, err := time.Parse(time.RFC3339, a.Now)
		if err != nil {
			panic(err)
		}
		return store.APIKey{ExpiresAt: a.ExpiresAt}.Expired(now), nil
	case "AddKeyUsage":
		return done(s.AddKeyUsage(a.Day, a.ID, a.Model, a.Input, a.Output, a.Cached))
	case "KeyUsage":
		return both(s.KeyUsage(a.ID, a.Since))
	case "AddUsage":
		return done(s.AddUsage(a.Day, a.ID, a.Model, a.Input, a.Output, a.Cached))
	case "Usage":
		// The rows are ordered by the connection id, which is random: order them by its name.
		rows, err := s.Usage()
		name := func(id string) string {
			for _, n := range e.order {
				if e.names[n] == id {
					return n
				}
			}
			return id
		}
		slices.SortStableFunc(rows, func(a, b store.UsageRow) int {
			return cmp.Or(cmp.Compare(b.Day, a.Day), cmp.Compare(name(a.ConnectionID), name(b.ConnectionID)), cmp.Compare(a.Model, b.Model))
		})
		return rows, err
	case "SyncModels":
		var startOn func(string) bool
		if a.Off != nil {
			startOn = func(m string) bool { return !slices.Contains(a.Off, m) }
		}
		return both(s.SyncModels(a.Provider, a.IDs, a.Live, startOn))
	case "ListModels":
		return both(s.ListModels(a.Provider))
	case "InactiveModels":
		return s.InactiveModels(a.Provider), nil
	case "CopyModels":
		return done(s.CopyModels(a.From, a.To))
	case "SetModelsActive":
		return both(s.SetModelsActive(a.Provider, a.Models, a.On))
	case "DeleteModels":
		return both(s.DeleteModels(a.Provider, a.Models))
	case "RecordModelTest":
		return done(s.RecordModelTest(a.Provider, a.Model, a.OK, a.Ms, a.Msg, a.Conn))
	case "AddUpstreamError":
		return both(s.AddUpstreamError(arg[store.UpstreamError](raw)))
	case "SetErrorQuota":
		return done(s.SetErrorQuota(a.N, a.Left, a.Class))
	case "ListUpstreamErrors":
		return both(s.ListUpstreamErrors(arg[store.ErrorFilter](raw)))
	case "GetUpstreamError":
		return noRows(s.GetUpstreamError(a.N))
	case "PruneUpstreamErrors":
		return done(s.PruneUpstreamErrors(int(a.Days), int(a.Max)))
	case "SaveErrorBody":
		return done(s.SaveErrorBody(a.Provider, a.Signature, a.N, a.Body))
	case "ErrorBody":
		return both(s.ErrorBody(a.Provider, a.Signature))
	case "CountUpstreamErrorsSince":
		return s.CountUpstreamErrorsSince(a.Provider, a.Since), nil
	case "AddErrorVerdict":
		return both(s.AddErrorVerdict(arg[store.ErrorVerdict](raw)))
	case "ErrorVerdicts":
		return both(s.ErrorVerdicts())
	case "ListErrorVerdicts":
		return both(s.ListErrorVerdicts(int(a.Limit)))
	case "GetSetting":
		return both(s.GetSetting(a.Key))
	case "SetSetting":
		return done(s.SetSetting(a.Key, a.Value))
	case "ListFilters":
		return both(s.ListFilters())
	case "SaveFilter":
		f, err := s.SaveFilter(arg[store.Filter](raw))
		if err == nil {
			e.learn("f", f.ID)
		}
		return f, err
	case "DeleteFilter":
		return done(s.DeleteFilter(a.ID))
	case "ListNotifyChannels":
		return both(s.ListNotifyChannels())
	case "SaveNotifyChannel":
		c, err := s.SaveNotifyChannel(arg[store.NotifyChannel](raw))
		e.learn("n", c.ID)
		return c, err
	case "DeleteNotifyChannel":
		return done(s.DeleteNotifyChannel(a.ID))
	case "NoteNotifySent":
		s.NoteNotifySent(a.ID, a.Error)
		return "ok", nil
	case "PutPendingLogin":
		return done(s.PutPendingLogin(store.PendingLogin{State: a.State, Provider: a.Provider, Verifier: a.Secret, Label: a.Label}))
	case "TakePendingLogin":
		p, ok := s.TakePendingLogin(a.State)
		if !ok {
			return nil, nil
		}
		return []string{p.State, p.Provider, p.Verifier, p.Label, p.Created.UTC().Format(time.RFC3339)}, nil
	case "CreateProfile":
		p, err := s.CreateProfile(a.Provider, a.Name, a.Members, a.Models)
		if err == nil {
			e.learn("p", p.ID)
		}
		return p, err
	case "ListProfiles":
		return both(s.ListProfiles())
	case "UpdateProfile":
		var u struct {
			Name            *string
			Members, Models *[]string
		}
		if err := json.Unmarshal(raw, &u); err != nil {
			panic(err)
		}
		return both(s.UpdateProfile(a.ID, store.ProfileUpdate{Name: u.Name, Members: u.Members, Models: u.Models}))
	case "Profile":
		return both(s.Profile(a.ID))
	case "DeleteProfile":
		return done(s.DeleteProfile(a.ID))
	case "ProviderDefs":
		return both(s.ProviderDefs())
	case "PutProviderDef":
		return done(s.PutProviderDef(arg[provider.Def](raw)))
	case "DeleteProviderDef":
		return done(s.DeleteProviderDef(a.ID))

	case "UnreviewedShapeChanges":
		return both(s.UnreviewedShapeChanges(int(a.Limit)))
	case "SetShapeVerdict":
		return done(s.SetShapeVerdict(a.N, store.Verdict{Cause: a.Cause, Conf: a.Conf, By: a.By, Note: a.Note, Ack: a.Ack, Resolved: a.Resolved}))
	case "UnresolvedShapeChanges":
		return both(s.UnresolvedShapeChanges(int(a.Limit)))
	case "ShapeChangesSince":
		return both(s.ShapeChangesSince(a.At))
	case "LoadShapes":
		keys, fields, err := s.LoadShapes()
		return []any{keys, fields}, err
	case "SaveShapes":
		return done(s.SaveShapes(a.Keys, a.Fields))
	case "AddShapeChange":
		return done(s.AddShapeChange(arg[store.ShapeChange](raw)))
	case "ListShapeChanges":
		return both(s.ListShapeChanges(arg[store.ShapeChangeFilter](raw)))
	case "AckShapeChanges":
		return both(s.AckShapeChanges(a.Numbers))
	case "CountUnackedShapeChanges":
		return s.CountUnackedShapeChanges(), nil

	case "GetContractKey":
		k, err := s.GetContractKey()
		e.learn("h", fmt.Sprintf("%x", k))
		return fmt.Sprintf("%x", k), err
	case "InsertContractTrace":
		return done(s.InsertContractTrace(arg[store.ContractTrace](raw)))
	case "GetContractTrace":
		return noRows(s.GetContractTrace(a.ID))
	case "UpdateContractTraceStatusCAS":
		return both(s.UpdateContractTraceStatusCAS(a.ID, a.Old, a.New))
	case "UpdateContractTraceStatus":
		return done(s.UpdateContractTraceStatus(a.ID, a.New))
	case "UpdateContractTraceTrusted":
		return done(s.UpdateContractTraceTrusted(a.ID, a.On))
	case "ResetStartupTraces":
		return done(s.ResetStartupTraces())
	case "CommitIntactShapesAndSeal":
		return both(s.CommitIntactShapesAndSeal(a.ID, a.New, a.Request, a.Response, a.Time))
	case "UpdateContractTraceVersions":
		return done(s.UpdateContractTraceVersions(a.ID, a.ToolVersion, a.SwitcherVersion, a.In, a.Out))
	case "InsertContractShape":
		return done(s.InsertContractShape(a.ID, a.Half, a.Direction, a.Record, a.Time))
	case "BulkShapes":
		for i := int64(0); i < a.N; i++ {
			id := fmt.Sprintf("bulk-%s-%d", a.Model, i)
			if err := s.InsertContractTrace(store.ContractTrace{ID: id, Model: a.Model, Trusted: true, Created: a.Time + i, Status: "done"}); err != nil {
				return nil, err
			}
			if err := s.InsertContractShape(id, "intact", a.Direction, "{}", a.Time+i); err != nil {
				return nil, err
			}
			f := store.ContractFinding{ID: id, Model: a.Model, Path: id, Class: "lost", ExemptTrace: id, UpdatedAt: a.Time + i%7}
			if i < 25 {
				if err := s.UpsertContractFinding(f); err != nil {
					return nil, err
				}
			}
		}
		return "ok", nil
	case "GetContractShape":
		return both(s.GetContractShape(a.ID, a.Half, a.Direction))
	case "ListContractShapesForTrace":
		return both(s.ListContractShapesForTrace(a.ID))
	case "CountContractShapes":
		return both(s.CountContractShapes(a.Model, a.Direction))
	case "UpsertContractFinding":
		return done(s.UpsertContractFinding(arg[store.ContractFinding](raw)))
	case "GetContractFinding":
		return noRows(s.GetContractFinding(a.ID))
	case "GetContractFindingByPath":
		return noRows(s.GetContractFindingByPath(a.Model, a.Format, a.Direction, a.Path))
	case "ListContractFindings":
		return both(s.ListContractFindings(a.Status, a.Time, a.TrustedOnly))
	case "UnreviewedContractFindings":
		return both(s.UnreviewedContractFindings(int(a.Limit)))
	case "UnresolvedContractFindings":
		return both(s.UnresolvedContractFindings(int(a.Limit)))
	case "SetContractFindingReview":
		return done(s.SetContractFindingReview(a.ID, store.Verdict{Cause: a.Cause, Conf: a.Conf, By: a.By, Note: a.Note, Resolved: a.Resolved}))
	case "UpdateContractFindingStatus":
		return both(s.UpdateContractFindingStatus(a.ID, a.Old, a.New, a.Who, a.Note, a.FixedIn))
	case "UpsertContractLearned":
		return done(s.UpsertContractLearned(arg[store.ContractLearned](raw)))
	case "ListContractLearned":
		return both(s.ListContractLearned(a.Kind, a.Subject))
	case "ResetContract":
		return done(s.ResetContract(a.ID, int(a.Version)))
	case "PruneContracts":
		return done(s.PruneContracts(time.UnixMilli(a.Time), int(a.Version)))
	case "MigrateContract":
		// It runs the ALTER statements while the rows of table_info are open, which needs a second connection.
		s.DB.SetMaxOpenConns(2)
		defer s.DB.SetMaxOpenConns(1)
		return done(s.MigrateContract())
	case "GetContractSignature":
		return noRows(s.GetContractSignature(a.Model, a.Format, a.Direction, a.Path, a.Type))
	case "InsertContractSignature":
		return done(s.InsertContractSignature(arg[store.ContractSignature](raw)))
	case "LeaseContractSignature":
		return both(s.LeaseContractSignature(a.Model, a.Format, a.Direction, a.Path, a.Type, a.Time))
	case "IncrementSignatureError":
		return done(s.IncrementSignatureError(a.Model, a.Format, a.Direction, a.Path, a.Type))
	case "UpdateSignatureVerdict":
		return done(s.UpdateSignatureVerdict(a.Model, a.Format, a.Direction, a.Path, a.Type, a.Verdict, a.VerdictState, a.Time))
	case "ListContractSignatures":
		return both(s.ListContractSignatures(a.State))
	case "IncrementFindingCleanTraces":
		return done(s.IncrementFindingCleanTraces(a.ID))
	case "ListTrustedSwitcherVersions":
		return both(s.ListTrustedSwitcherVersions(a.Model))
	case "GetLastFindingHistory":
		return noRows(s.GetLastFindingHistory(a.ID))
	case "IncrementContractCounter":
		return done(s.IncrementContractCounter(a.Name, a.N))
	case "GetContractCounter":
		return both(s.GetContractCounter(a.Name))
	case "ListFindingHistory":
		return both(s.ListFindingHistory(a.ID))
	case "ListRecentTraces":
		return both(s.ListRecentTraces(int(a.Limit)))
	case "ReviewSignatureVerdict":
		return both(s.ReviewSignatureVerdict(a.Model, a.Format, a.Direction, a.Path, a.Type, a.Action))
	}
	panic("no operation " + name)
}

func storeScript(args []json.RawMessage) any {
	// store.Open(":memory:") fails: its second connection is another, empty database.
	dir, err := os.MkdirTemp("", "parity-store")
	if err != nil {
		panic(err)
	}
	defer os.RemoveAll(dir)
	st, err := store.Open(filepath.Join(dir, "db"))
	if err != nil {
		panic(err)
	}
	defer st.Close()
	// One connection, so that total_changes tells whether an operation wrote.
	st.DB.SetMaxOpenConns(1)
	// Only for speed: each operation writes in a transaction of its own.
	must(st.DB.Exec(`PRAGMA synchronous = OFF`))
	changes := func() (n int64) {
		if err := st.DB.QueryRow(`SELECT total_changes()`).Scan(&n); err != nil {
			panic(err)
		}
		return n
	}
	e := &storeEnv{st: st, names: map[string]string{}, count: map[string]int{}}
	must(st.DB.Exec(`UPDATE filters SET created_at = printf('2001-01-01T00:00:00.%06dZ', rowid)`))
	filters, err := st.ListFilters()
	if err != nil {
		panic(err)
	}
	for _, f := range filters {
		e.learn("f", f.ID)
	}
	out := []string{}
	for seq, op := range arg[[]map[string]any](args[0]) {
		e.resolve(op)
		raw, _ := json.Marshal(op)
		name := op["op"].(string)
		before := changes()
		// A field of another type in one of the operations stays zero.
		var a storeArgs
		_ = json.Unmarshal(raw, &a)
		v, err := e.run(name, a, raw)
		var text string
		if err != nil {
			text = "error: " + storeCode.ReplaceAllString(strings.ReplaceAll(err.Error(), "constraint failed: UNIQUE", "UNIQUE"), "")
		} else {
			b, err := json.Marshal(v)
			if err != nil {
				panic(err)
			}
			text = string(b)
		}
		// The port cuts a long text at a character, Go at a byte.
		text = strings.ReplaceAll(text, `\ufffd`, "")
		if !utf8.ValidString(text) {
			panic("broken text from " + name)
		}
		out = append(out, name+" "+e.clean(text))
		if changes() != before {
			e.settle(seq)
		}
	}
	return out
}

// ---------- the generator ----------

type gen struct{ *rand.Rand }

func (g gen) pick(all ...any) any      { return all[g.Intn(len(all))] }
func (g gen) str(all ...string) string { return all[g.Intn(len(all))] }
func (g gen) flag() bool               { return g.Intn(2) == 0 }
func (g gen) strs(all ...string) []string {
	out := []string{}
	for i := g.Intn(4); i > 0; i-- {
		out = append(out, g.str(all...))
	}
	return out
}

func (g gen) ref(kind, missing string) string {
	if g.Intn(12) == 0 {
		return missing
	}
	return "@" + kind + strconv.Itoa(g.Intn(3))
}

func (g gen) text() string {
	switch g.Intn(14) {
	case 0:
		return ""
	case 1:
		return "  Ünïcode 🙂 <a&b> \u2028 "
	case 2:
		return `it's "quoted" \ ? {*} %`
	case 3:
		return strings.Repeat("x", 299) + g.str("é", "ab", "🙂") + "tail"
	case 4:
		return strings.Repeat("y", 497) + g.str("é", "abcd", "🙂") + "tail"
	case 5:
		return "tab\tnew\nline"
	}
	return g.str("a", "b", "work", "home", "x y", "null", "0")
}

const base = int64(1_600_000_000_000)

func (g gen) ms() int64 {
	return base + int64(g.pick(0, 1, 2, 29, 31, 89, 91, 400).(int))*86_400_000 + int64(g.Intn(3))
}

func (g gen) when() string {
	switch g.Intn(6) {
	case 0:
		return ""
	case 1:
		return "2001-01-01T00:00:10Z"
	case 2:
		return "2099-05-01T10:00:00+07:00"
	case 3:
		return g.str("2030-01-02 03:04:05Z", "2030-01-02t03:04:05Z", "2030-01-02T3:04:05Z", "2030-01-02T03:04:05.123Z",
			"2030-01-02T03:04:05,5Z", "2030-01-02T03:04:05z", "2030-13-02T03:04:05Z", "2030-02-30T03:04:05Z", "2030-01-02T24:00:00Z",
			"2030-01-02T03:04:60Z", "2030-01-02T03:04:05+0700", "2030-01-02T03:04:05", "2030-01-02", "tomorrow",
			"2030-01-02T03:04:05.Z", "2030-01-02T03:04:05-00:30")
	}
	return g.str("2000-02-29T23:59:59Z", "2001-01-01T00:00:00Z", "2031-07-08T09:10:11Z")
}

type obj = map[string]any

// one makes an operation of one area of the store.
func (g gen) one(area int) obj {
	provider := func() string { return g.str("openai", "anthropic", "antigravity", "*", "") }
	model := func() string { return g.str("gpt", "claude", "m-1", "m-2", "a/b", "Ünï") }
	id := func() string { return g.str("t1", "t2", "t3", "f1", "f2", "") }
	dir := func() string { return g.str("request", "response") }
	format := func() string { return g.str("openai", "anthropic") }
	path := func() string { return g.str("a.b", "c[].d", "x", "{*}") }
	status := func() string {
		return g.str("capturing", "open", "reducing", "done", "queued", "fixed", "expired", "lost", "")
	}
	sig := func(o obj) obj {
		o["model"], o["format"], o["direction"], o["path"], o["type"] = g.str("m1", "m2"), format(), dir(), g.str("a", "b"), g.str("string", "number")
		o["clientFormat"] = o["format"]
		return o
	}
	switch area {
	case 0: // connections and oauth
		c := g.ref("c", "nope")
		return g.pick(
			obj{"op": "CreateConnection", "provider": provider(), "label": g.text(), "secret": g.text()},
			obj{"op": "CreateConnection", "provider": provider(), "label": g.text(), "secret": "s"},
			obj{"op": "ListConnections"},
			obj{"op": "Secret", "id": c},
			obj{"op": "DeleteConnection", "id": c},
			obj{"op": "SetLabel", "id": c, "label": g.text()},
			obj{"op": "SetProvider", "id": c, "provider": provider()},
			obj{"op": "SetMeta", "id": c, "kv": g.pick(obj{}, obj{"project": g.text()}, obj{"b": "1", "a": g.text()}, obj{"a": ""})},
			obj{"op": "SetBaseURL", "id": c, "baseUrl": g.text()},
			obj{"op": "SetActive", "id": c, "on": g.flag()},
			obj{"op": "SetStandby", "id": c, "on": g.flag()},
			obj{"op": "OAuth", "id": c},
			obj{"op": "SetOAuth", "id": c, "refreshToken": g.text(), "baseUrl": g.text(), "name": g.text(), "secret": g.text(), "expiresAt": g.when()},
			obj{"op": "UpdateAccessToken", "id": c, "token": g.text(), "expiresAt": g.when()},
			obj{"op": "UpdateAfterRefresh", "id": c, "token": g.text(), "refreshToken": g.str("", "r2"), "expiresAt": g.when()},
		).(obj)
	case 1: // api keys and usage
		k, tok := g.ref("k", "nope"), g.ref("t", g.str("", "sk-intact-none"))
		models := func() any {
			return g.pick(nil, []string{}, g.strs("openai/gpt", " a/b ", "", "openai/gpt", "<&>"), g.strs("x", "y"))
		}
		day := func() string { return g.str("2026-01-01", "2026-01-02", "2026-02-01") }
		n := func() int { return g.pick(0, 1, 7, 100000).(int) }
		return g.pick(
			obj{"op": "CreateAPIKey", "name": g.text(), "models": models()},
			obj{"op": "CreateAPIKey", "name": "k", "models": models()},
			obj{"op": "ListAPIKeys"},
			obj{"op": "RevealAPIKey", "id": k},
			obj{"op": "SetAPIKeyEnabled", "id": k, "on": g.flag()},
			obj{"op": "SetAPIKeyModels", "id": k, "models": models()},
			obj{"op": "DeleteAPIKey", "id": k},
			obj{"op": "ValidAPIKey", "token": tok},
			obj{"op": "SetAPIKeyTrusted", "id": k, "on": g.flag()},
			obj{"op": "IsKeyTrusted", "id": k},
			obj{"op": "APIKeyInfoByToken", "token": tok},
			obj{"op": "APIKeyByToken", "token": tok},
			obj{"op": "SetAPIKeyLimits", "id": k, "expiresAt": g.when(), "rpm": g.pick(0, 5, -1)},
			obj{"op": "Expired", "expiresAt": g.when(), "now": g.str("2030-01-02T03:04:05Z", "2001-01-01T00:00:00Z", "2099-05-01T03:00:00Z")},
			obj{"op": "AddKeyUsage", "day": day(), "id": k, "model": model(), "input": n(), "output": n(), "cached": n()},
			obj{"op": "KeyUsage", "id": k, "since": g.str("", "2026-01-02", "2027")},
			obj{"op": "AddUsage", "day": day(), "id": g.ref("c", "nope"), "model": model(), "input": n(), "output": n(), "cached": n()},
			obj{"op": "Usage"},
		).(obj)
	case 2: // models
		p := func() string { return g.str("p1", "p2") }
		models := func() []string { return g.strs("m1", "m2", "m3", "Ü") }
		return g.pick(
			obj{"op": "SyncModels", "provider": p(), "ids": models(), "live": g.flag(), "off": g.pick(nil, []string{}, models())},
			obj{"op": "SyncModels", "provider": p(), "ids": models(), "live": g.flag()},
			obj{"op": "ListModels", "provider": p()},
			obj{"op": "InactiveModels", "provider": p()},
			obj{"op": "CopyModels", "from": p(), "to": g.str("p1", "p2", "p3")},
			obj{"op": "ListModels", "provider": "p3"},
			obj{"op": "SetModelsActive", "provider": p(), "models": models(), "on": g.flag()},
			obj{"op": "DeleteModels", "provider": p(), "models": models()},
			obj{"op": "RecordModelTest", "provider": p(), "model": g.str("m1", "m2"), "ok": g.flag(), "ms": g.pick(0, 12), "msg": g.text(), "conn": g.str("", "c")},
		).(obj)
	case 3: // errors and verdicts
		at := func() string {
			return g.str("", "2001-01-01T00:00:00Z", "2026-01-01T00:00:00Z", "2099-01-01T00:00:00Z")
		}
		sigs := func() string { return g.str("", "s1", "s2") }
		return g.pick(
			obj{"op": "AddUpstreamError", "at": at(), "provider": provider(), "connectionId": g.ref("c", ""), "model": model(), "client": g.text(),
				"clientKeyId": g.str("", "k1"), "endpoint": g.str("", "/v1"), "status": g.pick(0, 429, 500), "latencyMs": g.pick(0, 90),
				"class": g.str("", "rate", "auth"), "signature": sigs(), "message": g.text(), "quotaLeft": g.pick(-1, 0, 0.25, 1, 1e-7),
				"headers": g.str("", "h: 1"), "respBody": g.text(), "reqBody": g.text()},
			obj{"op": "SetErrorQuota", "n": g.Intn(5), "left": g.pick(-1, 0.5, 1), "class": g.str("", "quota")},
			obj{"op": "ListUpstreamErrors", "provider": g.str("", "openai", "*"), "class": g.str("", "", "rate"), "signature": g.str("", "", "s1"),
				"since": g.str("", "2002", "2099-01-01T00:00:00Z"), "status": g.pick(0, 0, 429), "limit": g.pick(0, 1, 3, -1, 6000), "full": g.flag()},
			obj{"op": "GetUpstreamError", "n": g.Intn(5)},
			obj{"op": "PruneUpstreamErrors", "days": g.pick(0, 1, 400, -1), "max": g.pick(0, 1, 3, 100)},
			obj{"op": "SaveErrorBody", "provider": provider(), "signature": sigs(), "n": g.Intn(5), "body": g.text()},
			obj{"op": "ErrorBody", "provider": provider(), "signature": sigs()},
			obj{"op": "CountUpstreamErrorsSince", "provider": provider(), "since": g.str("", "2002", "2100")},
			obj{"op": "AddErrorVerdict", "at": at(), "provider": g.str("p1", "p2"), "signature": sigs(), "action": g.str("ignore", "blacklist"),
				"applied": g.flag(), "verified": g.flag(), "detail": g.text(), "cause": g.text(), "reason": g.text(), "note": g.text(), "by": g.str("", "m"),
				"errors": g.Intn(9), "lastError": at(), "replayed": g.flag()},
			obj{"op": "ErrorVerdicts"},
			obj{"op": "ListErrorVerdicts", "limit": g.pick(0, 1, 2, 2000)},
		).(obj)
	case 4: // settings, filters, notify, pending logins
		f, n := g.ref("f", "nope"), g.ref("n", "nope")
		return g.pick(
			obj{"op": "GetSetting", "key": g.str("a", "filters_seeded", "")},
			obj{"op": "SetSetting", "key": g.str("a", "b"), "value": g.text()},
			obj{"op": "ListFilters"},
			obj{"op": "SaveFilter", "id": g.str("", "", f), "provider": g.str("", "*", "openai"), "kind": g.str("schema", "system"), "pattern": g.text(), "note": g.text(), "enabled": g.flag()},
			obj{"op": "DeleteFilter", "id": f},
			obj{"op": "ListNotifyChannels"},
			obj{"op": "SaveNotifyChannel", "id": g.str("", "", n), "name": g.text(), "type": g.str("telegram", "webhook"), "enabled": g.flag(),
				"events": g.pick(nil, []string{}, g.strs("error", "drift", "<x>")), "config": g.pick(nil, obj{}, obj{"token": g.text(), "chat": "1"}),
				"created": g.str("", "2000-01-01T00:00:00Z"), "lastAt": g.str("", "x"), "lastError": g.str("", "y")},
			obj{"op": "DeleteNotifyChannel", "id": n},
			obj{"op": "NoteNotifySent", "id": n, "error": g.text()},
			obj{"op": "PutPendingLogin", "state": g.str("s1", "s2"), "provider": provider(), "secret": g.text(), "label": g.text()},
			obj{"op": "TakePendingLogin", "state": g.str("s1", "s2", "s3")},
		).(obj)
	case 5: // profiles and provider defs
		p := g.ref("p", "nope")
		name := func() string { return g.str("work", "home", "", "a<b") }
		list := func() any { return g.pick(nil, []string{}, g.strs("a", "b", "c")) }
		update := obj{"op": "UpdateProfile", "id": p}
		for _, field := range []string{"name", "members", "models"} {
			if g.flag() {
				if field == "name" {
					update[field] = name()
				} else {
					update[field] = g.strs("a", "b")
				}
			}
		}
		def := obj{"op": "PutProviderDef", "id": g.str("", "d1", "d2"), "kind": g.str("apikey", "oauth"), "api": g.str("openai", "anthropic"), "baseUrl": g.text()}
		if g.flag() {
			def["name"], def["headers"], def["models"] = g.text(), obj{"b": "2", "a": g.text()}, g.strs("x", "y")
		}
		if g.flag() {
			def["replayReasoning"], def["streamOnly"], def["testSystem"], def["icon"] = g.flag(), g.flag(), g.text(), "https://x/?a=1&b=<2>"
		}
		return g.pick(
			obj{"op": "CreateProfile", "provider": g.str("p1", "p2"), "name": name(), "members": list(), "models": list()},
			obj{"op": "ListProfiles"}, update, obj{"op": "Profile", "id": p}, obj{"op": "DeleteProfile", "id": p},
			def, obj{"op": "ProviderDefs"}, obj{"op": "DeleteProviderDef", "id": g.str("d1", "d2", "d3")},
		).(obj)
	case 6: // drift
		field := func() obj {
			return obj{"key": g.str("k1", "k2"), "path": path(), "type": g.str("string", "number"), "seen": g.Intn(9), "firstObs": g.Intn(9),
				"lastObs": g.Intn(9), "gone": g.flag(), "lastAt": g.when(), "legacy": g.flag()}
		}
		fields := []obj{}
		for i := g.Intn(4); i > 0; i-- {
			fields = append(fields, field())
		}
		return g.pick(
			obj{"op": "AddShapeChange", "at": g.str("", "2001-01-01T00:00:00Z", "2099-01-01T00:00:00Z"), "direction": dir(), "provider": provider(),
				"endpoint": "/v1", "event": g.str("", "delta"), "path": path(), "kind": g.str("added", "removed"), "oldType": g.str("", "string"),
				"newType": g.str("", "number"), "sample": g.text(), "client": g.str("", "env"), "clientKeyId": g.str("", "k1")},
			obj{"op": "UnreviewedShapeChanges", "limit": g.pick(0, 1, 10)},
			obj{"op": "SetShapeVerdict", "n": g.Intn(5), "cause": g.str("", "client", "provider"), "conf": g.pick(0, 0.5, 1), "by": g.str("", "jev"),
				"note": g.text(), "ack": g.flag(), "resolved": g.flag()},
			obj{"op": "UnresolvedShapeChanges", "limit": g.pick(1, 10)},
			obj{"op": "ShapeChangesSince", "at": g.str("", "2001", "2098")},
			obj{"op": "LoadShapes"},
			obj{"op": "SaveShapes", "keys": g.pick(obj{}, obj{"k1": g.Intn(9)}, obj{"k2": 1, "k1": 1 << 40}), "fields": fields},
			obj{"op": "ListShapeChanges", "provider": g.str("", "openai"), "direction": g.str("", "request"), "unacked": g.flag(),
				"sinceId": g.pick(0, 1, 3), "limit": g.pick(0, 1, 2000, -5)},
			obj{"op": "AckShapeChanges", "numbers": g.pick(nil, []int{}, []int{1, 2}, []int{2, 2, 99})},
			obj{"op": "CountUnackedShapeChanges"},
		).(obj)
	case 7: // traces and shapes
		return g.pick(
			obj{"op": "GetContractKey"},
			obj{"op": "InsertContractTrace", "id": id(), "keyId": g.str("", "@k0"), "trusted": g.flag(), "created": g.ms(), "provider": provider(),
				"model": g.str("", "m1", "m2"), "clientFormat": format(), "upstreamFormat": format(), "tool": g.str("", "cc"), "toolVersion": "1",
				"switcherVersion": g.str("", "2.0"), "status": status(), "reducerVersion": g.Intn(3), "direction": g.str("", "request")},
			obj{"op": "GetContractTrace", "id": id()},
			obj{"op": "UpdateContractTraceStatusCAS", "id": id(), "old": status(), "new": status()},
			obj{"op": "UpdateContractTraceStatus", "id": id(), "new": status()},
			obj{"op": "UpdateContractTraceTrusted", "id": id(), "on": g.flag()},
			obj{"op": "ResetStartupTraces"},
			obj{"op": "CommitIntactShapesAndSeal", "id": id(), "new": status(), "request": g.str("", `{"a":1}`), "response": g.str("", `[2]`), "time": g.pick(0, g.ms())},
			obj{"op": "UpdateContractTraceVersions", "id": id(), "toolVersion": g.str("", "3"), "switcherVersion": g.str("", "4"), "in": g.str("", "openai"), "out": g.str("", "anthropic")},
			obj{"op": "InsertContractShape", "id": id(), "half": g.str("intact", "switcher"), "direction": dir(), "record": g.text(), "time": g.pick(0, g.ms())},
			obj{"op": "GetContractShape", "id": id(), "half": g.str("intact", "switcher"), "direction": dir()},
			obj{"op": "ListContractShapesForTrace", "id": id()},
			obj{"op": "CountContractShapes", "model": g.str("", "m1", "m2"), "direction": dir()},
			obj{"op": "ListTrustedSwitcherVersions", "model": g.str("", "m1", "m2")},
			obj{"op": "ListRecentTraces", "limit": g.pick(0, 1, 3, 600)},
			obj{"op": "PruneContracts", "time": g.ms(), "version": g.Intn(3)},
		).(obj)
	case 8: // findings, learned paths, counters
		fid := g.str("f1", "f2", "f3")
		return g.pick(
			obj{"op": "UpsertContractFinding", "id": fid, "model": g.str("m1", "m2"), "clientFormat": format(), "direction": dir(), "path": g.str("a", "b"),
				"reducerVersion": g.Intn(3), "tool": g.str("", "cc"), "class": g.str("lost", "renamed"), "mapping": g.str("", "x"), "confidence": g.pick(0, 0.5, 1),
				"firstTrace": id(), "first_trace_trusted": g.flag(), "lastTrace": id(), "exemptTrace": id(), "count": g.Intn(3),
				"status": g.str("", "open", "fixed", "wontfix"), "fixedIn": g.str("", "1.0"), "cleanTraces": g.Intn(3),
				"createdAt": g.pick(0, g.ms()), "updatedAt": g.pick(0, g.ms())},
			obj{"op": "GetContractFinding", "id": fid},
			obj{"op": "GetContractFindingByPath", "model": g.str("m1", "m2"), "format": format(), "direction": dir(), "path": g.str("a", "b")},
			obj{"op": "ListContractFindings", "status": g.str("", "open", "fixed", "expired"), "time": g.pick(0, g.ms()), "trustedOnly": g.flag()},
			obj{"op": "UnreviewedContractFindings", "limit": g.pick(0, 1, 9)},
			obj{"op": "UnresolvedContractFindings", "limit": g.pick(1, 9)},
			obj{"op": "SetContractFindingReview", "id": fid, "cause": g.str("", "bug"), "conf": g.pick(0, 0.75), "by": "jev", "note": g.text(), "resolved": g.flag()},
			obj{"op": "UpdateContractFindingStatus", "id": fid, "old": g.str("open", "fixed", "wontfix"), "new": g.str("open", "fixed"),
				"who": g.str("master", "session"), "note": g.text(), "fixedIn": g.str("", "2.0")},
			obj{"op": "IncrementFindingCleanTraces", "id": fid},
			obj{"op": "GetLastFindingHistory", "id": fid},
			obj{"op": "ListFindingHistory", "id": fid},
			obj{"op": "UpsertContractLearned", "kind": g.str("model", "endpoint"), "subject": g.str("m1", "m2"), "direction": dir(), "half": "intact",
				"format": format(), "event": g.str("", "delta"), "path": g.str("a", "b"), "type": g.str("string", "number"), "seen": g.Intn(4),
				"firstSeen": g.pick(0, g.ms()), "lastSeen": g.pick(0, g.ms()), "gone": g.Intn(2), "reducerVersion": g.Intn(3), "keyId": g.str("", "k1"), "firstTraceId": id()},
			obj{"op": "ListContractLearned", "kind": g.str("model", "endpoint"), "subject": g.str("m1", "m2")},
			obj{"op": "ResetContract", "id": g.str("", "k1"), "version": g.pick(0, 1, 2, -1)},
			obj{"op": "IncrementContractCounter", "name": g.str("a", "b"), "n": g.pick(0, 1, -3)},
			obj{"op": "GetContractCounter", "name": g.str("a", "b", "c")},
			obj{"op": "MigrateContract"},
			obj{"op": "PruneContracts", "time": g.ms(), "version": g.Intn(3)},
		).(obj)
	}
	// signatures
	return g.pick(
		sig(obj{"op": "InsertContractSignature", "verdict": g.str("", "lost", "mapped"), "verdictState": g.str("", "pending", "approved", "proposed"),
			"errorCount": g.Intn(3), "judgedAt": g.pick(0, g.ms()), "leaseUntil": g.pick(0, g.ms(), int64(4_000_000_000_000)), "keyId": g.str("", "k1"),
			"firstTraceId": id(), "reducerVersion": g.Intn(3)}),
		sig(obj{"op": "GetContractSignature"}),
		sig(obj{"op": "LeaseContractSignature", "time": g.pick(0, g.ms(), int64(4_000_000_000_000))}),
		sig(obj{"op": "IncrementSignatureError"}),
		sig(obj{"op": "UpdateSignatureVerdict", "verdict": g.str("lost", "mapped"), "verdictState": g.str("approved", "proposed", "pending"), "time": g.ms()}),
		obj{"op": "ListContractSignatures", "state": g.str("", "pending", "approved", "error")},
		sig(obj{"op": "ReviewSignatureVerdict", "action": g.str("approve", "reject", "other")}),
		obj{"op": "ResetContract", "id": g.str("", "k1"), "version": g.pick(0, 1, 2)},
	).(obj)
}

func init() {
	functions["store.script"] = storeScript
	generators = append(generators, func(r *rand.Rand) (string, []any) {
		g := gen{r}
		// A script stays in one to three areas, so that its operations meet the same rows.
		areas := []int{g.Intn(10), g.Intn(10), g.Intn(10)}[:1+g.Intn(3)]
		ops := []obj{}
		for n := 10 + g.Intn(31); len(ops) < n; {
			ops = append(ops, g.one(areas[g.Intn(len(areas))]))
		}
		if g.Intn(150) == 0 {
			model, direction := g.str("m1", "m2"), g.str("request", "response")
			ops = append(ops, obj{"op": "BulkShapes", "model": model, "direction": direction, "n": 198 + g.Intn(8), "time": g.ms()},
				obj{"op": "PruneContracts", "time": g.ms(), "version": 1}, obj{"op": "CountContractShapes", "model": model, "direction": direction},
				obj{"op": "ListContractFindings", "status": "expired"})
		}
		return "store.script", []any{ops}
	})
}

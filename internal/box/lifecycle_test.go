package box

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"testing"
	"time"
)

type fakeCore struct {
	machines     []Machine
	terminals    map[string]Terminal
	doc          []byte
	version      uint64
	runs         int
	failViewer   bool
	hideServices bool
	getErr       error
	afterSet     func(*fakeCore)
	machineReads int
	machineHook  func(*fakeCore)
}

func (f *fakeCore) Machines(context.Context) ([]Machine, error) {
	f.machineReads++
	if f.machineHook != nil {
		f.machineHook(f)
	}
	return f.machines, nil
}
func (f *fakeCore) Register(_ context.Context, n, t string) (Machine, error) {
	m := Machine{ID: "id-" + n, Name: n, Target: t}
	f.machines = append(f.machines, m)
	return m, nil
}
func (f *fakeCore) Run(_ context.Context, r RunSpec) (Terminal, error) {
	if r.On == "" && f.failViewer {
		return Terminal{}, fmt.Errorf("viewer unavailable")
	}
	f.runs++
	on := r.On
	if on == "" {
		on = "local"
	}
	t := Terminal{Address: fmt.Sprintf("%s/t%d", on, f.runs), State: "live", Labels: r.Labels, Argv: r.Argv}
	f.terminals[t.Address] = t
	return t, nil
}
func (f *fakeCore) Terminals(_ context.Context, l map[string]string) ([]Terminal, error) {
	out := []Terminal{}
	for _, t := range f.terminals {
		if f.hideServices && t.Labels[labelPrefix+"role"] == "service" {
			continue
		}
		if live(t) && matches(t, l) {
			out = append(out, t)
		}
	}
	return out, nil
}
func (f *fakeCore) Get(_ context.Context, a string) (Terminal, error) {
	if f.getErr != nil {
		return Terminal{}, f.getErr
	}
	return f.terminals[a], nil
}
func (f *fakeCore) Kill(_ context.Context, a string) error {
	t := f.terminals[a]
	t.State = "finished"
	f.terminals[a] = t
	return nil
}
func (f *fakeCore) DocGet(_ context.Context, _ string, v any) (uint64, error) {
	if len(f.doc) > 0 {
		return f.version, json.Unmarshal(f.doc, v)
	}
	return 0, nil
}
func (f *fakeCore) DocSet(_ context.Context, _ string, v uint64, d any) error {
	if v != f.version {
		return fmt.Errorf("version conflict")
	}
	b, e := json.Marshal(d)
	if e == nil {
		f.doc = b
		f.version++
		if f.afterSet != nil {
			fn := f.afterSet
			f.afterSet = nil
			fn(f)
		}
	}
	return e
}
func (*fakeCore) Exec(context.Context, string, []string) ([]byte, error) {
	return []byte("Linux x86_64"), nil
}
func (*fakeCore) Write(context.Context, string, string, []byte) error { return nil }
func fixture() (*fakeCore, Runtime, Config) {
	f := &fakeCore{terminals: map[string]Terminal{}}
	return f, Runtime{Core: f}, Config{Name: "demo", Nodes: map[string]Node{"b": {SSH: "u@b", Command: []string{"/b"}, Ports: []Port{{18082, 8081}}}, "a": {SSH: "u@a", Command: []string{"/a"}, Ports: []Port{{18081, 8081}}}}}
}
func TestLifecycleTwoNodes(t *testing.T) {
	ctx := context.Background()
	f, rt, c := fixture()
	var forwards []Forward
	rt.Publish = func(_ context.Context, _ string, v []Forward) error { forwards = v; return nil }
	first, e := rt.Up(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	if len(first) != 2 || first[0].Node != "a" || first[0].Slot != 1 || first[1].Slot != 2 || f.runs != 4 || len(forwards) != 2 {
		t.Fatalf("unexpected first: %#v runs=%d", first, f.runs)
	}
	second, e := rt.Up(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	if f.runs != 4 || second[0].Terminal != first[0].Terminal {
		t.Fatal("repeat duplicated process")
	}
	a := c.Nodes["a"]
	a.Ports = []Port{{19081, 8081}}
	c.Nodes["a"] = a
	if _, e = rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	if f.runs != 4 {
		t.Fatal("ports change restarted service")
	}
	a.Command = []string{"/a-v2"}
	c.Nodes["a"] = a
	changed, e := rt.Up(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	if changed[0].Terminal == first[0].Terminal || changed[0].Slot != 1 || changed[1].Terminal != first[1].Terminal || f.runs != 6 {
		t.Fatal("wrong replacement")
	}
	delete(c.Nodes, "b")
	if _, e = rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	if f.terminals[first[1].Terminal].State != "finished" {
		t.Fatal("removed node still running")
	}
	external := Terminal{Address: "a/external", State: "live", Labels: map[string]string{}}
	f.terminals[external.Address] = external
	if e = rt.Down(ctx, c); e != nil {
		t.Fatal(e)
	}
	if len(forwards) != 0 || !live(f.terminals[external.Address]) || len(f.machines) != 2 {
		t.Fatal("down ownership or forwarding error")
	}
	restored, e := rt.Up(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	if restored[0].Slot != 1 {
		t.Fatal("slot lost")
	}
	other := Config{Name: "second", Nodes: map[string]Node{"b": {Command: []string{"/other"}}}}
	third, e := rt.Up(ctx, other)
	if e != nil {
		t.Fatal(e)
	}
	if third[0].Slot != 3 {
		t.Fatal("slot not global")
	}
}
func TestLifecycleResumeViewerFailure(t *testing.T) {
	ctx := context.Background()
	f, rt, c := fixture()
	f.failViewer = true
	if _, e := rt.Up(ctx, c); e == nil {
		t.Fatal("wanted error")
	}
	if f.runs != 1 {
		t.Fatal("unexpected runs")
	}
	f.failViewer = false
	if _, e := rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	if f.runs != 4 {
		t.Fatalf("service duplicated on resume: %d", f.runs)
	}
}
func TestLifecycleConflictAndPortsOnly(t *testing.T) {
	ctx := context.Background()
	f, rt, c := fixture()
	f.machines = []Machine{{ID: "existing", Name: "a", Target: "other"}}
	if _, e := rt.Up(ctx, c); e == nil || f.runs != 0 {
		t.Fatal("target conflict not rejected")
	}
	f.machines = nil
	c.Nodes = map[string]Node{"external": {SSH: "host", Ports: []Port{{10001, 10002}}}, "node-only": {SSH: "host2"}}
	if _, e := rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	if f.runs != 0 || len(f.machines) != 2 {
		t.Fatal("external service spawned")
	}
}
func TestLifecycleReattachAndRestart(t *testing.T) {
	ctx := context.Background()
	f, rt, c := fixture()
	first, e := rt.Up(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	for a, term := range f.terminals {
		if term.Labels[labelPrefix+"role"] == "viewer" && term.Labels[labelPrefix+"node"] == "a" {
			term.Argv = []string{"/bin/sh"}
			f.terminals[a] = term
		}
	}
	if _, e = rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	if f.runs != 5 {
		t.Fatal("viewer shell not replaced independently")
	}
	term := f.terminals[first[0].Terminal]
	term.State = "finished"
	f.terminals[first[0].Terminal] = term
	next, e := rt.Up(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	if f.runs != 7 || next[0].Terminal == first[0].Terminal || next[0].Slot != 1 || next[1].Terminal != first[1].Terminal {
		t.Fatal("service restart damaged stable identity")
	}
}
func TestLifecycleInventoryAndExternalTransition(t *testing.T) {
	ctx := context.Background()
	_, rt, c := fixture()
	rt.Publish = func(context.Context, string, []Forward) error { t.Fatal("inventory published"); return nil }
	rt.Titles = func(context.Context, []View) error { t.Fatal("inventory titled"); return nil }
	c.Name = ""
	for k, n := range c.Nodes {
		n.Command = nil
		n.Ports = nil
		c.Nodes[k] = n
	}
	got, e := rt.Up(ctx, c)
	if e != nil || len(got) != 2 || got[0].State != "registered" {
		t.Fatalf("inventory: %v %#v", e, got)
	}
	if e = rt.Down(ctx, c); e != nil {
		t.Fatal(e)
	}
	_, rt, c = fixture()
	first, e := rt.Up(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	n := c.Nodes["a"]
	n.Command = nil
	c.Nodes["a"] = n
	next, e := rt.Up(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	if next[0].State != "external" || next[0].Slot != first[0].Slot || next[0].Terminal != "" {
		t.Fatalf("external transition: %#v", next[0])
	}
}
func TestLifecycleLaunchHashScope(t *testing.T) {
	ctx := context.Background()
	f, rt, c := fixture()
	if _, e := rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	c.Dir = "/moved"
	c.Artifacts = map[string]Artifact{"linux-arm64": {File: "elsewhere", SHA256: "different"}}
	if _, e := rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	if f.runs != 4 {
		t.Fatal("native command restarted for irrelevant package/directory")
	}
	f, rt, c = fixture()
	for name, n := range c.Nodes {
		n.Command = []string{"bin/service"}
		c.Nodes[name] = n
	}
	c.Artifacts = map[string]Artifact{"linux-amd64": {File: "first", SHA256: "abc"}, "linux-arm64": {SHA256: "other"}}
	rt.Stage = func(_ context.Context, _ Core, _ Config, n Node, _ string) ([]string, string, error) {
		return n.Command, "remote-dir", nil
	}
	if _, e := rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	c.Dir = "/moved"
	c.Artifacts["linux-amd64"] = Artifact{File: "second", SHA256: "abc"}
	c.Artifacts["linux-arm64"] = Artifact{SHA256: "changed"}
	if _, e := rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	if f.runs != 4 {
		t.Fatal("relative command restarted for unrelated package/path")
	}
	c.Artifacts["linux-amd64"] = Artifact{SHA256: "new"}
	if _, e := rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	if f.runs != 8 {
		t.Fatal("selected package change not applied")
	}
}
func TestLifecycleStageFailurePreservesService(t *testing.T) {
	ctx := context.Background()
	f, rt, c := fixture()
	first, e := rt.Up(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	n := c.Nodes["a"]
	n.Command = []string{"/new"}
	c.Nodes["a"] = n
	rt.Stage = func(context.Context, Core, Config, Node, string) ([]string, string, error) {
		return nil, "", fmt.Errorf("bad package")
	}
	if _, e = rt.Up(ctx, c); e == nil {
		t.Fatal("wanted stage failure")
	}
	if !live(f.terminals[first[0].Terminal]) || f.runs != 4 {
		t.Fatal("stage failure stopped working service")
	}
}
func TestLifecycleDisconnectedAndIncompleteInventory(t *testing.T) {
	ctx := context.Background()
	f, rt, c := fixture()
	first, e := rt.Up(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	f.hideServices = true
	f.getErr = fmt.Errorf("disconnected")
	if _, e = rt.Up(ctx, c); e == nil {
		t.Fatal("disconnection hidden by empty list")
	}
	if f.runs != 4 || !live(f.terminals[first[0].Terminal]) {
		t.Fatal("disconnected service replaced")
	}
	f.getErr = nil
	if _, e = rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	if f.runs != 4 {
		t.Fatal("recorded service omitted by list duplicated")
	}
	f.machines[0].State = "offline"
	if _, e = rt.Up(ctx, c); e == nil {
		t.Fatal("offline inventory treated as stopped")
	}
}
func TestLifecycleCASDoesNotAdoptForeignRevision(t *testing.T) {
	ctx := context.Background()
	f, rt, c := fixture()
	f.afterSet = func(f *fakeCore) {
		var d registry
		if e := json.Unmarshal(f.doc, &d); e != nil {
			t.Fatal(e)
		}
		d.Instances["foreign"] = &record{Project: "foreign", Node: "x", Slot: 99}
		f.doc, _ = json.Marshal(d)
		f.version++
	}
	if _, e := rt.Up(ctx, c); e == nil {
		t.Fatal("expected CAS conflict")
	}
	var d registry
	json.Unmarshal(f.doc, &d)
	if d.Instances["foreign"] == nil {
		t.Fatal("foreign update overwritten")
	}
}
func TestLifecycleTitleCancellationIsScoped(t *testing.T) {
	ctx := context.Background()
	_, rt, c := fixture()
	var views []View
	rt.Titles = func(_ context.Context, v []View) error { views = v; return nil }
	if _, e := rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	deleted := views[1].TabID
	delete(c.Nodes, "b")
	if _, e := rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	found := false
	for _, v := range views {
		if v.TabID == deleted && v.Title == "" {
			found = true
		}
	}
	if !found {
		t.Fatal("removed tab title not canceled")
	}
	if e := rt.Down(ctx, c); e != nil {
		t.Fatal(e)
	}
	for _, v := range views {
		if v.Title != "" {
			t.Fatal("down title not canceled")
		}
	}
}
func TestLifecycleWaitReconnect(t *testing.T) {
	ctx := context.Background()
	f, rt, c := fixture()
	first, e := rt.Up(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	f.machines[0].State = "reconnecting"
	initialReads := f.machineReads
	f.machineHook = func(f *fakeCore) {
		if f.machineReads > initialReads+1 {
			f.machines[0].State = "connected"
		}
	}
	next, e := rt.Up(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	if f.runs != 4 || next[0].Terminal != first[0].Terminal {
		t.Fatal("recovering connection restarted service")
	}
}
func TestLifecycleWaitBoundedAndAuthFailure(t *testing.T) {
	ctx := context.Background()
	f, rt, _ := fixture()
	m := Machine{ID: "a", Name: "a", State: "connecting"}
	f.machines = []Machine{m}
	if _, e := rt.waitMachineReady(ctx, m, 5*time.Millisecond, time.Millisecond); !errors.Is(e, context.DeadlineExceeded) {
		t.Fatalf("expected timeout, got %v", e)
	}
	cancelCtx, cancel := context.WithCancel(ctx)
	cancel()
	if _, e := rt.waitMachineReady(cancelCtx, m, time.Second, time.Millisecond); !errors.Is(e, context.Canceled) {
		t.Fatalf("expected cancellation, got %v", e)
	}
	m.State = "needs_login"
	before := f.machineReads
	if _, e := rt.waitMachineReady(ctx, m, time.Second, time.Millisecond); e == nil || f.machineReads != before {
		t.Fatal("authentication failure waited")
	}
	m.State = "connecting"
	f.machines[0] = Machine{ID: "replacement", Name: "a", State: "connected"}
	if _, e := rt.waitMachineReady(ctx, m, time.Second, time.Millisecond); e == nil {
		t.Fatal("changed machine identity accepted")
	}
}
func TestLifecycleIgnoresOtherProjectConnectingNode(t *testing.T) {
	ctx := context.Background()
	f, rt, c := fixture()
	first, e := rt.Up(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	other := Config{Name: "other", Nodes: map[string]Node{"c": {Command: []string{"/c"}}}}
	if _, e = rt.Up(ctx, other); e != nil {
		t.Fatal(e)
	}
	for i, m := range f.machines {
		if m.Name == "c" {
			f.machines[i].State = "connecting"
		}
	}
	delete(c.Nodes, "b")
	if _, e = rt.Up(ctx, c); e != nil {
		t.Fatal(e)
	}
	if !live(f.terminals[first[0].Terminal]) || live(f.terminals[first[1].Terminal]) {
		t.Fatal("cleanup affected wrong project records")
	}
	for _, term := range f.terminals {
		if term.Labels[labelPrefix+"project"] == "other" && !live(term) {
			t.Fatal("other project was stopped")
		}
	}
}

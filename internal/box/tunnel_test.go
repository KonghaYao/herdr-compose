package box

import (
	"context"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func mockForwardOwner(t *testing.T) *forwardOwner {
	t.Helper()
	dir := t.TempDir()
	script := `#!/bin/sh
case "$*" in *"-O exit"*) exit 0;; esac
while [ "$#" -gt 0 ]; do
 if [ "$1" = "-L" ]; then shift; port=$(printf '%s' "$1" | cut -d: -f2); fi
 case "$1" in LocalCommand=*) localcmd=${1#LocalCommand=};; esac
 shift
done
echo "debug1: Local forwarding listening on 127.0.0.1 port $port." >&2
eval "$localcmd"
exec sleep 60
`
	if err := os.WriteFile(filepath.Join(dir, "ssh"), []byte(script), 0700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
	o := &forwardOwner{dir: dir, projects: map[string]map[int]*forwardProcess{}}
	t.Cleanup(o.close)
	return o
}
func freeForwardPort(t *testing.T) int {
	t.Helper()
	l, e := net.Listen("tcp", "127.0.0.1:0")
	if e != nil {
		t.Skip(e)
	}
	defer l.Close()
	return l.Addr().(*net.TCPAddr).Port
}
func TestForwardOwnershipAndReattach(t *testing.T) {
	o := mockForwardOwner(t)
	ctx := context.Background()
	a := Forward{Node: "a", Host: "box-a", Local: freeForwardPort(t), Remote: 8081}
	if e := o.reconcile(ctx, "first", []Forward{a}); e != nil {
		t.Fatal(e)
	}
	original := o.projects["first"][a.Local]
	if e := o.reconcile(ctx, "first", []Forward{a}); e != nil {
		t.Fatal(e)
	}
	if original != o.projects["first"][a.Local] {
		t.Fatal("unchanged forwarding restarted")
	}
	if e := o.reconcile(ctx, "second", []Forward{a}); e == nil || !strings.Contains(e.Error(), "first") {
		t.Fatalf("missing owner conflict: %v", e)
	}
	if !original.alive() {
		t.Fatal("conflict disturbed existing owner")
	}
	if e := o.reconcile(ctx, "second", nil); e != nil {
		t.Fatal(e)
	}
	if !original.alive() {
		t.Fatal("down disturbed another project")
	}
	original.cmd.Process.Kill()
	<-original.done
	if e := o.reconcile(ctx, "first", []Forward{a}); e != nil {
		t.Fatal(e)
	}
	if original == o.projects["first"][a.Local] {
		t.Fatal("dead SSH was not recreated")
	}
	if e := o.reconcile(ctx, "first", nil); e != nil {
		t.Fatal(e)
	}
	if len(o.projects) != 0 {
		t.Fatal("project remained after down")
	}
}
func TestForwardPortConflict(t *testing.T) {
	o := mockForwardOwner(t)
	l, e := net.Listen("tcp", "127.0.0.1:0")
	if e != nil {
		t.Skip(e)
	}
	defer l.Close()
	f := Forward{Node: "a", Host: "box-a", Local: l.Addr().(*net.TCPAddr).Port, Remote: 8081}
	if e = o.reconcile(context.Background(), "p", []Forward{f}); e == nil || !strings.Contains(e.Error(), "unavailable") {
		t.Fatalf("expected bind conflict, got %v", e)
	}
}
func TestForwardValidation(t *testing.T) {
	f := Forward{Host: "box-a", Local: 10001, Remote: 8081}
	for _, tc := range []struct {
		project string
		fs      []Forward
	}{{"", nil}, {"p", []Forward{f, f}}, {"p", []Forward{{Host: "-oops", Local: 1, Remote: 2}}}, {"p", []Forward{{Host: "a", Local: 0, Remote: 2}}}} {
		if e := validateForwards(tc.project, tc.fs); e == nil {
			t.Fatalf("invalid request accepted: %#v", tc)
		}
	}
}
func TestSupervisorTransport(t *testing.T) {
	t.Setenv("HERDR_BOX_STATE_DIR", t.TempDir())
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() { done <- RunSupervisor(ctx) }()
	dir, _ := forwardingStateDir()
	deadline := time.Now().Add(3 * time.Second)
	for {
		c, _, e := dialSupervisor(ctx, dir)
		if e == nil {
			c.Close()
			break
		}
		if time.Now().After(deadline) {
			t.Fatal(e)
		}
		time.Sleep(10 * time.Millisecond)
	}
	if e := ReconcileForwards(ctx, "empty", nil); e != nil {
		t.Fatal(e)
	}
	if e := RunSupervisor(ctx); e == nil {
		t.Fatal("second supervisor acquired singleton lock")
	}
	cancel()
	select {
	case e := <-done:
		if e != nil {
			t.Fatal(e)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("supervisor shutdown hung")
	}
}

func TestForwardRejectsListeningWithoutSetupNonce(t *testing.T) {
	o := mockForwardOwner(t)
	script := `#!/bin/sh
while [ "$#" -gt 0 ]; do
 if [ "$1" = "-L" ]; then shift; port=$(printf '%s' "$1" | cut -d: -f2); fi
 shift
done
echo "debug1: Local forwarding listening on 127.0.0.1 port $port." >&2
exec sleep 60
`
	if e := os.WriteFile(filepath.Join(o.dir, "ssh"), []byte(script), 0700); e != nil {
		t.Fatal(e)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
	defer cancel()
	f := Forward{Node: "a", Host: "box-a", Local: freeForwardPort(t), Remote: 8081}
	if e := o.reconcile(ctx, "project", []Forward{f}); e == nil {
		t.Fatal("listener log without authenticated setup nonce accepted")
	}
}

func TestPersistedOwnerProtectsAndCleansOnlyItsFlow(t *testing.T) {
	o := mockForwardOwner(t)
	f := Forward{Node: "old", Host: "original-host", Local: freeForwardPort(t), Remote: 8081}
	done := make(chan struct{})
	close(done)
	control := forwardControlPath(o.dir, "first", f)
	o.projects["first"] = map[int]*forwardProcess{f.Local: {spec: f, done: done, control: control}}
	if e := o.persist(); e != nil {
		t.Fatal(e)
	}
	if e := os.WriteFile(control, nil, 0600); e != nil {
		t.Fatal(e)
	}
	log := filepath.Join(o.dir, "cleanup.log")
	t.Setenv("SSH_CLEANUP_LOG", log)
	script := `#!/bin/sh
printf '%s\n' "$*" >> "$SSH_CLEANUP_LOG"
exit 0
`
	if e := os.WriteFile(filepath.Join(o.dir, "ssh"), []byte(script), 0700); e != nil {
		t.Fatal(e)
	}
	recovered, e := loadForwardOwner(o.dir)
	if e != nil {
		t.Fatal(e)
	}
	changed := f
	changed.Host = "unrelated-host"
	if e = recovered.reconcile(context.Background(), "second", []Forward{changed}); e == nil {
		t.Fatal("persisted owner did not prevent project collision")
	}
	if _, e = os.Stat(log); !os.IsNotExist(e) {
		t.Fatal("collision invoked SSH cleanup")
	}
	if e = recovered.reconcile(context.Background(), "first", nil); e != nil {
		t.Fatal(e)
	}
	data, e := os.ReadFile(log)
	if e != nil {
		t.Fatal(e)
	}
	if !strings.Contains(string(data), "original-host") || strings.Contains(string(data), "unrelated-host") {
		t.Fatalf("cleanup used unowned endpoint: %s", data)
	}
	recovered, e = loadForwardOwner(o.dir)
	if e != nil {
		t.Fatal(e)
	}
	if len(recovered.projects) != 0 {
		t.Fatal("down did not clear persisted ownership")
	}
}

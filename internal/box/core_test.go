package box

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

// TestHCProcess is a real child-process stdio fixture, not an RPC method mock.
func TestHCProcess(t *testing.T) {
	mode := os.Getenv("HERDR_BOX_CORE_FIXTURE")
	if mode == "" {
		return
	}
	if mode == "register" {
		for _, arg := range os.Args {
			if arg == "machine" {
				if e := os.WriteFile(os.Getenv("HERDR_BOX_CORE_FIXTURE_STATE"), []byte("0"), 0600); e != nil {
					os.Exit(8)
				}
				os.Exit(0)
			}
		}
	}
	dec := json.NewDecoder(os.Stdin)
	enc := json.NewEncoder(os.Stdout)
	for {
		var r struct {
			ID     int
			Method string
			Params map[string]any
		}
		if dec.Decode(&r) != nil {
			os.Exit(0)
		}
		reply := map[string]any{"jsonrpc": "2.0", "id": r.ID}
		var value any
		if r.Method == "hello" {
			g := 1
			if mode == "generation" {
				g = 2
			}
			value = map[string]any{"generation": g}
		} else {
			switch r.Method {
			case "machine.list":
				statePath := os.Getenv("HERDR_BOX_CORE_FIXTURE_STATE")
				if b, e := os.ReadFile(statePath); e == nil {
					state := "connected"
					if string(b) == "0" {
						state = "connecting"
						os.WriteFile(statePath, []byte("1"), 0600)
					}
					value = map[string]any{"machines": []map[string]any{{"id": "machine-a", "name": "node-a", "target": "node-a", "state": state}}}
				} else {
					value = map[string]any{"machines": []any{}}
				}

			case "terminal.run":
				if r.Params["wait"] != false || r.Params["no_parent"] != true || r.Params["keep"] != false {
					os.Exit(9)
				}
				value = map[string]any{"address": "a/t1", "state": "live", "argv": r.Params["argv"], "labels": r.Params["labels"]}
			case "terminal.get":
				if mode == "blocked" {
					time.Sleep(time.Hour)
				}
				if mode == "missing" || mode == "unavailable" {
					kind := "not_found"
					if mode == "unavailable" {
						kind = mode
					}
					reply["error"] = map[string]any{"code": -32000, "message": kind, "data": map[string]any{"kind": kind}}
				} else {
					value = map[string]any{"address": r.Params["terminal"], "state": "finished"}
				}
			case "doc.get":
				value = map[string]any{"version": 3, "value": map[string]any{"slot": 8}}
			case "doc.set":
				if r.Params["version"] != float64(3) {
					os.Exit(9)
				}
				value = map[string]any{"version": 4}
			case "machine.exec":
				code := 0
				if mode == "exit" {
					code = 7
				}
				value = map[string]any{"code": code, "stdout": "b2s=", "stderr": "", "timed_out": false, "truncated": false}
			default:
				value = map[string]any{}
			}
		}
		if _, ok := reply["error"]; !ok {
			reply["result"] = value
		}
		if enc.Encode(reply) != nil {
			os.Exit(0)
		}
	}
}
func fixtureCore(t *testing.T, mode string) Core {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("POSIX fixture launcher")
	}
	exe, e := os.Executable()
	if e != nil {
		t.Fatal(e)
	}
	p := filepath.Join(t.TempDir(), "hc")
	script := "#!/bin/sh\nexec '" + strings.ReplaceAll(exe, "'", "'\\''") + "' -test.run='^TestHCProcess$' -- \"$@\"\n"
	if e = os.WriteFile(p, []byte(script), 0700); e != nil {
		t.Fatal(e)
	}
	t.Setenv("HERDR_BOX_CORE_FIXTURE", mode)
	return NewCore(p)
}
func TestCoreRunAndDocuments(t *testing.T) {
	c := fixtureCore(t, "normal")
	ctx := context.Background()
	terminal, e := c.Run(ctx, RunSpec{On: "a", Argv: []string{"/opt/app", "one two"}, Labels: map[string]string{"role": "service"}})
	if e != nil || terminal.Address != "a/t1" || terminal.Argv[1] != "one two" {
		t.Fatalf("run: %+v %v", terminal, e)
	}
	var doc struct{ Slot int }
	v, e := c.DocGet(ctx, "herdr-box", &doc)
	if e != nil || v != 3 || doc.Slot != 8 {
		t.Fatalf("doc: %d %+v %v", v, doc, e)
	}
	if e = c.DocSet(ctx, "herdr-box", v, doc); e != nil {
		t.Fatal(e)
	}
	out, e := c.Exec(ctx, "a", []string{"uname"})
	if e != nil || string(out) != "ok" {
		t.Fatalf("exec: %q %v", out, e)
	}
	term, e := c.Get(ctx, "a/t1")
	if e != nil || term.State != "finished" {
		t.Fatalf("finished: %+v %v", term, e)
	}
}
func TestCoreErrorClassification(t *testing.T) {
	for _, mode := range []string{"missing", "unavailable", "generation", "exit"} {
		t.Run(mode, func(t *testing.T) {
			c := fixtureCore(t, mode)
			var e error
			if mode == "exit" {
				_, e = c.Exec(context.Background(), "a", []string{"false"})
			} else {
				_, e = c.Get(context.Background(), "a/t1")
			}
			if e == nil {
				t.Fatal("expected error")
			}
			if IsMissingTerminal(e) != (mode == "missing") {
				t.Fatalf("wrong missing classification: %v", e)
			}
		})
	}
}
func TestCoreCancellation(t *testing.T) {
	c := fixtureCore(t, "blocked")
	ctx, cancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
	defer cancel()
	start := time.Now()
	_, e := c.Get(ctx, "a/t1")
	if e == nil || time.Since(start) > 3*time.Second {
		t.Fatalf("cancellation: %v", e)
	}
}
func TestResolveHCOverride(t *testing.T) {
	p := filepath.Join(t.TempDir(), "hc")
	if runtime.GOOS == "windows" {
		t.Skip("POSIX executable")
	}
	if e := os.WriteFile(p, []byte("#!/bin/sh\n"), 0700); e != nil {
		t.Fatal(e)
	}
	t.Setenv("HERDR_BOX_HC", p)
	got, e := ResolveHC()
	if e != nil || got != p {
		t.Fatal(got, e)
	}
	t.Setenv("HERDR_BOX_HC", p+"-missing")
	if _, e = ResolveHC(); e == nil {
		t.Fatal(fmt.Errorf("invalid explicit override must not fall back"))
	}
}

func TestCoreRegisterWaitsForLine(t *testing.T) {
	c := fixtureCore(t, "register")
	t.Setenv("HERDR_BOX_CORE_FIXTURE_STATE", filepath.Join(t.TempDir(), "line-state"))
	start := time.Now()
	m, e := c.Register(context.Background(), "node-a", "node-a")
	if e != nil || m.State != "connected" || m.ID != "machine-a" {
		t.Fatalf("register: %+v %v", m, e)
	}
	if time.Since(start) < 100*time.Millisecond {
		t.Fatal("did not wait for connecting line")
	}
}

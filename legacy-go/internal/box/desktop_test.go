package box

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestHeadlessTitlesPersist(t *testing.T) {
	t.Setenv("HERDR_BOX_STATE_DIR", t.TempDir())
	t.Setenv("PATH", "")
	v := []View{{SpaceID: "s", TabID: "t", Title: "01 node"}}
	if e := QueueTitles(context.Background(), v); e != nil {
		t.Fatal(e)
	}
	if e := RetryTitles(context.Background()); e != nil {
		t.Fatal(e)
	}
	b, e := os.ReadFile(titleFile())
	if e != nil {
		t.Fatal(e)
	}
	var got []View
	if e = json.Unmarshal(b, &got); e != nil || len(got) != 1 || got[0] != v[0] {
		t.Fatalf("%s %v", b, e)
	}
}
func TestTitlesApplyOnlyListedTab(t *testing.T) {
	dir := t.TempDir()
	t.Setenv("HERDR_BOX_STATE_DIR", dir)
	bin := t.TempDir()
	log := filepath.Join(dir, "argv")
	t.Setenv("APP_LOG", log)
	script := `#!/bin/sh
if [ "$1" = ls ]; then printf '%s' '{"spaces":[{"id":"s","tabs":[{"id":"t"}]}]}'; exit; fi
printf '%s\n' "$@" >> "$APP_LOG"
`
	if e := os.WriteFile(filepath.Join(bin, "herdr-app"), []byte(script), 0700); e != nil {
		t.Fatal(e)
	}
	t.Setenv("PATH", bin)
	if e := QueueTitles(context.Background(), []View{{SpaceID: "s", TabID: "t", Title: "01 node"}, {SpaceID: "s", TabID: "missing", Title: "02 node"}}); e != nil {
		t.Fatal(e)
	}
	if e := RetryTitles(context.Background()); e != nil {
		t.Fatal(e)
	}
	b, e := os.ReadFile(log)
	if e != nil {
		t.Fatal(e)
	}
	if !strings.Contains(string(b), "space.rename") || !strings.Contains(string(b), `{"id":"t","name":"01 node"}`) {
		t.Fatalf("%s", b)
	}
	b, _ = os.ReadFile(titleFile())
	var pending []View
	json.Unmarshal(b, &pending)
	if len(pending) != 1 || pending[0].TabID != "missing" {
		t.Fatalf("%s", b)
	}
	if e = QueueTitles(context.Background(), []View{{TabID: "missing"}}); e != nil {
		t.Fatal(e)
	}
	b, _ = os.ReadFile(titleFile())
	json.Unmarshal(b, &pending)
	if len(pending) != 0 {
		t.Fatalf("%s", b)
	}
}

func TestFindDesktopAppMacBundle(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("PATH", "")
	want := filepath.Join(home, "Applications", "Herdr.app", "Contents", "MacOS", "herdr-app")
	if e := os.MkdirAll(filepath.Dir(want), 0700); e != nil {
		t.Fatal(e)
	}
	if e := os.WriteFile(want, []byte("#!/bin/sh\nexit 0\n"), 0700); e != nil {
		t.Fatal(e)
	}
	got, e := findDesktopApp()
	if e != nil || got != want {
		t.Fatalf("%q %v", got, e)
	}
}

func TestApplyTitlesWhenSpaceAlreadyNamed(t *testing.T) {
	state := t.TempDir()
	bin := t.TempDir()
	t.Setenv("HERDR_BOX_STATE_DIR", state)
	t.Setenv("PATH", bin)
	log := filepath.Join(state, "calls")
	t.Setenv("APP_LOG", log)
	script := `#!/bin/sh
case "$1:$2" in
 ls:) printf '%s' '{"spaces":[{"id":"s","name":"herdr-box","tabs":[{"id":"t","name":"1"}]}]}' ;;
 do:space.rename) exit 1 ;;
 do:tab.rename) printf '%s' "$3" >> "$APP_LOG" ;;
esac
`
	if err := os.WriteFile(filepath.Join(bin, "herdr-app"), []byte(script), 0700); err != nil {
		t.Fatal(err)
	}
	if err := QueueTitles(context.Background(), []View{{SpaceID: "s", TabID: "t", Title: "01 node"}}); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(log); !os.IsNotExist(err) {
		t.Fatalf("queue unexpectedly contacted the desktop: %v", err)
	}
	if err := RetryTitles(context.Background()); err != nil {
		t.Fatal(err)
	}
	used, _ := os.ReadFile(log)
	if !strings.Contains(string(used), "01 node") {
		t.Fatalf("expected a tab rename, got %q", used)
	}
	pending, err := os.ReadFile(titleFile())
	if err != nil || string(pending) != "[]" {
		t.Fatalf("%q %v", pending, err)
	}
}

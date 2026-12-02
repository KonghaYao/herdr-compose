package box

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"sync"
	"syscall"
	"time"
)

var titleMu sync.Mutex

func titleFile() string {
	d := os.Getenv("HERDR_BOX_STATE_DIR")
	if d == "" {
		base := os.Getenv("XDG_STATE_HOME")
		if base == "" {
			h, _ := os.UserHomeDir()
			base = filepath.Join(h, ".local", "state")
		}
		d = filepath.Join(base, "herdr-box")
	}
	return filepath.Join(d, "pending-titles.json")
}

// findDesktopApp uses installed CLI entrypoints without starting the GUI.
func findDesktopApp() (string, error) {
	if exe, e := exec.LookPath("herdr-app"); e == nil {
		return exe, nil
	}
	home, e := os.UserHomeDir()
	if e != nil {
		return "", e
	}
	candidates := []string{filepath.Join(home, ".local", "bin", "herdr-app"), filepath.Join(home, "Applications", "Herdr.app", "Contents", "MacOS", "herdr-app"), "/Applications/Herdr.app/Contents/MacOS/herdr-app"}
	for _, p := range candidates {
		if st, e := os.Stat(p); e == nil && !st.IsDir() && st.Mode()&0111 != 0 {
			return p, nil
		}
	}
	return "", os.ErrNotExist
}
func saveTitles(p string, v []View) error {
	b, e := json.Marshal(v)
	if e != nil {
		return e
	}
	f, e := os.CreateTemp(filepath.Dir(p), ".titles-*")
	if e != nil {
		return e
	}
	defer os.Remove(f.Name())
	if e = f.Chmod(0600); e == nil {
		_, e = f.Write(b)
	}
	if ce := f.Close(); e == nil {
		e = ce
	}
	if e != nil {
		return e
	}
	return os.Rename(f.Name(), p)
}

// changeTitleQueue holds the lock only while editing local state. An app IPC call
// may take seconds, so it must happen outside this lock.
func changeTitleQueue(update func(map[string]View) bool) (map[string]View, error) {
	titleMu.Lock()
	defer titleMu.Unlock()
	p := titleFile()
	if err := os.MkdirAll(filepath.Dir(p), 0700); err != nil {
		return nil, err
	}
	lock, err := os.OpenFile(p+".lock", os.O_CREATE|os.O_RDWR, 0600)
	if err != nil {
		return nil, err
	}
	defer lock.Close()
	if err = syscall.Flock(int(lock.Fd()), syscall.LOCK_EX); err != nil {
		return nil, err
	}
	var old []View
	data, err := os.ReadFile(p)
	if err == nil {
		if err = json.Unmarshal(data, &old); err != nil {
			return nil, err
		}
	} else if !errors.Is(err, os.ErrNotExist) {
		return nil, err
	}
	entries := make(map[string]View, len(old))
	for _, v := range old {
		entries[v.TabID] = v
	}
	if update != nil && update(entries) {
		if err = saveTitles(p, orderedTitles(entries)); err != nil {
			return nil, err
		}
	}
	return entries, nil
}

func orderedTitles(m map[string]View) []View {
	out := make([]View, 0, len(m))
	for _, v := range m {
		out = append(out, v)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Title < out[j].Title })
	return out
}

// QueueTitles changes only the desired desktop names. The supervisor applies them
// when a window is available. An empty title cancels an outstanding rename.
func QueueTitles(ctx context.Context, views []View) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if len(views) == 0 {
		return nil
	}
	_, err := changeTitleQueue(func(m map[string]View) bool {
		changed := false
		for _, v := range views {
			previous, present := m[v.TabID]
			if v.Title == "" {
				if present {
					delete(m, v.TabID)
					changed = true
				}
			} else if !present || previous != v {
				m[v.TabID] = v
				changed = true
			}
		}
		return changed
	})
	return err
}

// Each command has its own deadline. Desktop latency on one tab never consumes
// the time budget for its siblings.
func appCall(ctx context.Context, exe string, args ...string) ([]byte, error) {
	callCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	return exec.CommandContext(callCtx, exe, args...).Output()
}

func RetryTitles(ctx context.Context) error {
	info, err := os.Stat(titleFile())
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	if err != nil {
		return err
	}
	if info.Size() <= 2 {
		return nil
	}
	snapshot, err := changeTitleQueue(nil)
	if err != nil || len(snapshot) == 0 {
		return err
	}
	exe, err := findDesktopApp()
	if err != nil {
		return nil
	}
	data, err := appCall(ctx, exe, "ls")
	if err != nil {
		return nil
	}
	var listing struct {
		Spaces []struct {
			ID, Name string
			Tabs     []struct{ ID, Name string }
		}
	}
	if json.Unmarshal(data, &listing) != nil {
		return nil
	}
	type tab struct{ space, title string }
	spaces := map[string]string{}
	tabs := map[string]tab{}
	for _, s := range listing.Spaces {
		spaces[s.ID] = s.Name
		for _, t := range s.Tabs {
			tabs[t.ID] = tab{s.ID, t.Name}
		}
	}
	rename := func(command, id, name string) bool {
		payload, _ := json.Marshal(map[string]string{"id": id, "name": name})
		_, err := appCall(ctx, exe, "do", command, string(payload))
		return err == nil
	}
	finished := make([]View, 0, len(snapshot))
	triedSpace := map[string]bool{}
	for _, v := range orderedTitles(snapshot) {
		if ctx.Err() != nil {
			break
		}
		t, ok := tabs[v.TabID]
		if !ok || t.space != v.SpaceID {
			continue
		}
		if spaces[t.space] != "herdr-box" && !triedSpace[t.space] {
			triedSpace[t.space] = true
			if rename("space.rename", t.space, "herdr-box") {
				spaces[t.space] = "herdr-box"
			}
		}
		tabOK := t.title == v.Title || rename("tab.rename", v.TabID, v.Title)
		if tabOK && spaces[t.space] == "herdr-box" {
			finished = append(finished, v)
		}
	}
	if len(finished) == 0 {
		return nil
	}
	_, err = changeTitleQueue(func(current map[string]View) bool {
		changed := false
		for _, v := range finished {
			if existing, ok := current[v.TabID]; ok && existing == v {
				delete(current, v.TabID)
				changed = true
			}
		}
		return changed
	})
	return err
}

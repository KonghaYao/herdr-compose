package box

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"
)

const owner = "herdr-box"
const labelPrefix = "herdr-box."

type registry struct {
	Version   int                `json:"version"`
	NextSlot  int                `json:"next_slot"`
	Instances map[string]*record `json:"instances"`
}
type record struct {
	Project string `json:"project"`
	Node    string `json:"node"`
	Slot    int    `json:"slot"`
	Machine string `json:"machine"`
	Target  string `json:"target"`
	Hash    string `json:"hash"`
	Service string `json:"service"`
	Viewer  string `json:"viewer"`
	Ports   []Port `json:"ports"`
}

func load(ctx context.Context, c Core) (registry, uint64, error) {
	r := registry{}
	v, e := c.DocGet(ctx, owner, &r)
	if e != nil {
		return r, v, e
	}
	if r.Version != 0 && r.Version != 1 {
		return r, v, fmt.Errorf("unsupported herdr-box registry version %d", r.Version)
	}
	r.Version = 1
	if r.NextSlot < 1 {
		r.NextSlot = 1
	}
	if r.Instances == nil {
		r.Instances = map[string]*record{}
	}
	for _, x := range r.Instances {
		if x.Slot >= r.NextSlot {
			r.NextSlot = x.Slot + 1
		}
	}
	return r, v, nil
}
func key(project, node string) string { return project + "\x00" + node }
func labels(r *record, role string) map[string]string {
	return map[string]string{labelPrefix + "owner": owner, labelPrefix + "project": r.Project, labelPrefix + "node": r.Node, labelPrefix + "slot": strconv.Itoa(r.Slot), labelPrefix + "role": role}
}
func hash(v any) string {
	b, _ := json.Marshal(v)
	s := sha256.Sum256(b)
	return hex.EncodeToString(s[:])
}
func uuid(s string) string {
	h := hash(s)
	return h[:8] + "-" + h[8:12] + "-4" + h[13:16] + "-8" + h[17:20] + "-" + h[20:32]
}
func layout(r *record) View {
	return View{SpaceID: uuid(owner), TabID: uuid(key(r.Project, r.Node)), Title: fmt.Sprintf("%02d %s", r.Slot, r.Node)}
}
func live(t Terminal) bool {
	return t.Address != "" && (t.State == "live" || t.State == "running" || t.State == "busy" || t.State == "idle" || t.State == "active")
}
func matches(t Terminal, want map[string]string) bool {
	for k, v := range want {
		if t.Labels[k] != v {
			return false
		}
	}
	return true
}
func (rt Runtime) owned(ctx context.Context, r *record, role string) ([]Terminal, error) {
	ts, e := rt.Core.Terminals(ctx, labels(r, role))
	if e != nil {
		return nil, e
	}
	out := []Terminal{}
	expected := r.Service
	if role == "viewer" {
		expected = r.Viewer
	}
	seen := false
	for _, t := range ts {
		if t.Address == expected {
			seen = true
		}
		if matches(t, labels(r, role)) {
			out = append(out, t)
		}
	}
	if expected != "" && !seen {
		t, e := rt.Core.Get(ctx, expected)
		if e != nil && !IsMissingTerminal(e) {
			return nil, e
		}
		if e == nil && live(t) && matches(t, labels(r, role)) {
			out = append(out, t)
		}
	}
	return out, nil
}
func (rt Runtime) stop(ctx context.Context, r *record, role string) error {
	ts, e := rt.owned(ctx, r, role)
	if e != nil {
		return e
	}
	for _, t := range ts {
		if e = rt.Core.Kill(ctx, t.Address); e != nil {
			return e
		}
	}
	if role == "service" {
		r.Service = ""
		r.Hash = ""
	} else {
		r.Viewer = ""
	}
	return nil
}
func (rt Runtime) Up(ctx context.Context, cfg Config) ([]Instance, error) {
	if rt.Core == nil {
		return nil, fmt.Errorf("Core is required")
	}
	if cfg.Name == "" {
		for name, n := range cfg.Nodes {
			if len(n.Command) > 0 || len(n.Ports) > 0 {
				return nil, fmt.Errorf("node %s: project name required for workloads", name)
			}
		}
	}
	doc, ver, e := load(ctx, rt.Core)
	if e != nil {
		return nil, e
	}
	save := func() error {
		if e := rt.Core.DocSet(ctx, owner, ver, doc); e != nil {
			return e
		}
		ver++
		return nil
	}
	machines, e := rt.Core.Machines(ctx)
	if e != nil {
		return nil, e
	}
	names := make([]string, 0, len(cfg.Nodes))
	for n := range cfg.Nodes {
		names = append(names, n)
	}
	sort.Strings(names)
	// Validate all explicit collisions before onboarding or changing workloads.
	for _, n := range names {
		node := cfg.Nodes[n]
		for _, m := range machines {
			if m.Name == n && node.SSH != "" && m.Target != "" && !m.Via && m.Target != node.SSH {
				same, err := SSHTargetEquivalent(ctx, node.SSH, m.Target)
				if err != nil {
					return nil, fmt.Errorf("node %s: compare SSH targets: %w", n, err)
				}
				if !same {
					return nil, fmt.Errorf("node %s: SSH target %q conflicts with registered %q", n, node.SSH, m.Target)
				}
			}
		}
	}
	views := []View{}
	// Wait only for machines this reconciliation will operate on. Other
	// projects and inventory-only entries cannot delay or abort this project.
	for i, m := range machines {
		n, declared := cfg.Nodes[m.Name]
		managed := declared && (len(n.Command) > 0 || len(n.Ports) > 0)
		for _, r := range doc.Instances {
			if r.Project == cfg.Name && r.Machine == m.ID && r.Service != "" {
				managed = true
			}
		}
		if managed {
			machines[i], e = rt.waitMachineReady(ctx, m, 30*time.Second, 100*time.Millisecond)
			if e != nil {
				return nil, e
			}
		}
	}

	for _, r := range doc.Instances {
		if r.Project != cfg.Name {
			continue
		}
		n, ok := cfg.Nodes[r.Node]
		if !ok || len(n.Command) == 0 {
			if _, e = rt.owned(ctx, r, "service"); e != nil {
				return nil, e
			}
			v := layout(r)
			v.Title = ""
			views = append(views, v)
			if e = rt.stop(ctx, r, "viewer"); e != nil {
				return nil, e
			}
			if e = rt.stop(ctx, r, "service"); e != nil {
				return nil, e
			}
			r.Ports = nil
			if e = save(); e != nil {
				return nil, e
			}
		}
	}
	forwards := []Forward{}
	for _, name := range names {
		node := cfg.Nodes[name]
		var machine Machine
		for _, m := range machines {
			if m.Name == name {
				machine = m
				break
			}
		}
		target := node.SSH
		if target == "" {
			target = name
		}
		if machine.ID == "" {
			if rt.PrepareSSH != nil {
				target, e = rt.PrepareSSH(ctx, name, target)
				if e != nil {
					return nil, fmt.Errorf("node %s: %w", name, e)
				}
			}
			machine, e = rt.Core.Register(ctx, name, target)
			if e != nil {
				return nil, e
			}
			machines = append(machines, machine)
			if machine.ID == "" || machine.Name != name {
				return nil, fmt.Errorf("node %s: invalid registered machine identity", name)
			}
			switch machine.State {
			case "offline", "disconnected", "unreachable", "connecting", "reconnecting", "needs_login", "auth_failed", "error":
				if len(node.Command) > 0 || len(node.Ports) > 0 {
					return nil, fmt.Errorf("node %s: machine is %s", name, machine.State)
				}
			}
		} else if machine.Target != "" && !machine.Via {
			target = machine.Target
		}
		for _, p := range node.Ports {
			if machine.Via && node.SSH == "" {
				return nil, fmt.Errorf("node %s: explicit ssh required to forward a via machine", name)
			}
			forwards = append(forwards, Forward{Node: name, Host: target, Local: p.Local, Remote: p.Remote})
		}
		if len(node.Command) == 0 {
			r := doc.Instances[key(cfg.Name, name)]
			if r == nil && len(node.Ports) > 0 {
				r = &record{Project: cfg.Name, Node: name}
				doc.Instances[key(cfg.Name, name)] = r
			}
			if r != nil {
				r.Ports = node.Ports
				r.Target = target
				r.Machine = machine.ID
				if e = save(); e != nil {
					return nil, e
				}
			}
			continue
		}
		k := key(cfg.Name, name)
		r := doc.Instances[k]
		if r == nil {
			r = &record{Project: cfg.Name, Node: name, Slot: doc.NextSlot}
			doc.NextSlot++
			doc.Instances[k] = r
			if e = save(); e != nil {
				return nil, e
			}
		}
		if r.Slot == 0 {
			r.Slot = doc.NextSlot
			doc.NextSlot++
			if e = save(); e != nil {
				return nil, e
			}
		}
		packageID := ""
		if !filepath.IsAbs(node.Command[0]) {
			packageID, e = rt.packageIdentity(ctx, cfg, machine.Name)
			if e != nil {
				return nil, e
			}
		}
		desired := hash(struct {
			Command          []string
			Env              map[string]string
			Machine, Package string
		}{node.Command, node.Env, machine.ID, packageID})
		services, e := rt.owned(ctx, r, "service")
		if e != nil {
			return nil, e
		}
		var service Terminal
		for _, t := range services {
			if live(t) && t.Labels[labelPrefix+"hash"] == desired && (strings.HasPrefix(t.Address, machine.Name+"/") || strings.HasPrefix(t.Address, machine.ID+"/")) {
				if service.Address == "" {
					service = t
				}
			}
		}
		serviceReused := service.Address != ""
		if service.Address == "" {
			argv := node.Command
			cwd := ""
			if rt.Stage != nil {
				argv, cwd, e = rt.Stage(ctx, rt.Core, cfg, node, machine.Name)
				if e != nil {
					return nil, e
				}
			}
			if e = rt.stop(ctx, r, "viewer"); e != nil {
				return nil, e
			}
			if e = rt.stop(ctx, r, "service"); e != nil {
				return nil, e
			}
			ls := labels(r, "service")
			ls[labelPrefix+"hash"] = desired
			service, e = rt.Core.Run(ctx, RunSpec{On: machine.Name, Argv: argv, Env: node.Env, Cwd: cwd, Labels: ls})
			if e != nil {
				return nil, e
			}
		}
		for _, extra := range services {
			if serviceReused && extra.Address != service.Address {
				if e = rt.Core.Kill(ctx, extra.Address); e != nil {
					return nil, e
				}
			}
		}
		r.Service = service.Address
		r.Hash = desired
		r.Machine = machine.ID
		r.Target = target
		r.Ports = node.Ports
		if e = save(); e != nil {
			return nil, e
		}
		viewers, e := rt.owned(ctx, r, "viewer")
		if e != nil {
			return nil, e
		}
		view := layout(r)
		hc := rt.HCPath
		if hc == "" {
			hc = "hc"
		}
		var viewer Terminal
		for _, t := range viewers {
			if live(t) && t.Labels[labelPrefix+"target"] == service.Address && t.Labels["herdr.space"] == view.SpaceID && t.Labels["herdr.tab"] == view.TabID && len(t.Argv) == 3 && t.Argv[0] == hc && t.Argv[1] == "attach" && t.Argv[2] == service.Address {
				viewer = t
				break
			}
		}
		viewerReused := viewer.Address != ""
		if viewer.Address == "" {
			if e = rt.stop(ctx, r, "viewer"); e != nil {
				return nil, e
			}
			ls := labels(r, "viewer")
			ls[labelPrefix+"target"] = service.Address
			ls["herdr.space"] = view.SpaceID
			ls["herdr.tab"] = view.TabID
			viewer, e = rt.Core.Run(ctx, RunSpec{Argv: []string{hc, "attach", service.Address}, Labels: ls})
			if e != nil {
				return nil, e
			}
		}
		for _, extra := range viewers {
			if viewerReused && extra.Address != viewer.Address {
				if e = rt.Core.Kill(ctx, extra.Address); e != nil {
					return nil, e
				}
			}
		}
		r.Viewer = viewer.Address
		views = append(views, view)
		if e = save(); e != nil {
			return nil, e
		}
	}
	if rt.Publish != nil && cfg.Name != "" {
		if e = rt.Publish(ctx, cfg.Name, forwards); e != nil {
			return nil, e
		}
	}
	if rt.Titles != nil && cfg.Name != "" {
		if e = rt.Titles(ctx, views); e != nil {
			return nil, e
		}
	}
	return rt.List(ctx, cfg)
}
func (rt Runtime) Down(ctx context.Context, cfg Config) error {
	if cfg.Name == "" {
		return nil
	}
	if rt.Core == nil {
		return fmt.Errorf("Core is required")
	}
	doc, v, e := load(ctx, rt.Core)
	if e != nil {
		return e
	}
	views := []View{}
	for _, r := range doc.Instances {
		if r.Project == cfg.Name {
			if _, e = rt.owned(ctx, r, "service"); e != nil {
				return e
			}
			view := layout(r)
			view.Title = ""
			views = append(views, view)
			if e = rt.stop(ctx, r, "viewer"); e != nil {
				return e
			}
			if e = rt.stop(ctx, r, "service"); e != nil {
				return e
			}
			r.Ports = nil
		}
	}
	if e = rt.Core.DocSet(ctx, owner, v, doc); e != nil {
		return e
	}
	if rt.Publish != nil && cfg.Name != "" {
		if e = rt.Publish(ctx, cfg.Name, nil); e != nil {
			return e
		}
	}
	if rt.Titles != nil {
		return rt.Titles(ctx, views)
	}
	return nil
}
func (rt Runtime) List(ctx context.Context, cfg Config) ([]Instance, error) {
	if rt.Core == nil {
		return nil, fmt.Errorf("Core is required")
	}
	if cfg.Name == "" {
		machines, e := rt.Core.Machines(ctx)
		if e != nil {
			return nil, e
		}
		out := []Instance{}
		for name := range cfg.Nodes {
			state := "unregistered"
			for _, m := range machines {
				if m.Name == name {
					state = m.State
					if state == "" {
						state = "registered"
					}
				}
			}
			out = append(out, Instance{Node: name, State: state})
		}
		sort.Slice(out, func(i, j int) bool { return out[i].Node < out[j].Node })
		return out, nil
	}
	doc, _, e := load(ctx, rt.Core)
	if e != nil {
		return nil, e
	}
	out := []Instance{}
	for _, r := range doc.Instances {
		if r.Project != cfg.Name {
			continue
		}
		state := "stopped"
		if len(r.Ports) > 0 && r.Service == "" {
			state = "external"
		}
		if r.Service != "" {
			ts, e := rt.owned(ctx, r, "service")
			if e != nil {
				return nil, e
			}
			for _, t := range ts {
				if t.Address == r.Service {
					state = t.State
				}
			}
		}
		out = append(out, Instance{Slot: r.Slot, Node: r.Node, Terminal: r.Service, State: state, Ports: r.Ports})
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].Slot == out[j].Slot {
			return out[i].Node < out[j].Node
		}
		return out[i].Slot < out[j].Slot
	})
	return out, nil
}

// packageIdentity includes only the package selected for this machine. Local paths
// and unrelated platform packages cannot change the remote launch contract.
func (rt Runtime) packageIdentity(ctx context.Context, cfg Config, machine string) (string, error) {
	b, e := rt.Core.Exec(ctx, machine, []string{"uname", "-sm"})
	if e != nil {
		return "", e
	}
	f := strings.Fields(string(b))
	if len(f) != 2 {
		return "", fmt.Errorf("node %s: invalid platform", machine)
	}
	arch := map[string]string{"x86_64": "amd64", "aarch64": "arm64", "arm64": "arm64"}[f[1]]
	platform := strings.ToLower(f[0]) + "-" + arch
	a, ok := cfg.Artifacts[platform]
	if !ok {
		return "", fmt.Errorf("node %s: artifact platform %s unavailable", machine, platform)
	}
	return platform + ":" + strings.ToLower(a.SHA256), nil
}

// waitMachineReady distinguishes a recovering connection from a stopped service.
// It never adopts a replacement registration under the same name.
func (rt Runtime) waitMachineReady(ctx context.Context, m Machine, limit, poll time.Duration) (Machine, error) {
	waitCtx, cancel := context.WithTimeout(ctx, limit)
	defer cancel()
	tick := time.NewTicker(poll)
	defer tick.Stop()
	for {
		if e := waitCtx.Err(); e != nil {
			return Machine{}, fmt.Errorf("wait for machine %s: %w", m.Name, e)
		}
		switch m.State {
		case "connected", "":
			return m, nil
		case "connecting", "reconnecting":
		default:
			return Machine{}, fmt.Errorf("node %s: machine is %s", m.Name, m.State)
		}
		select {
		case <-waitCtx.Done():
			return Machine{}, fmt.Errorf("wait for machine %s: %w", m.Name, waitCtx.Err())
		case <-tick.C:
		}
		machines, e := rt.Core.Machines(waitCtx)
		if e != nil {
			return Machine{}, e
		}
		found := false
		for _, next := range machines {
			if next.Name == m.Name {
				if next.ID != m.ID {
					return Machine{}, fmt.Errorf("node %s: machine registration changed while connecting", m.Name)
				}
				m = next
				found = true
				break
			}
		}
		if !found {
			return Machine{}, fmt.Errorf("node %s: machine registration disappeared while connecting", m.Name)
		}
	}
}

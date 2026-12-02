package box

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"time"
)

// RPCError preserves Core's structured error so an unreachable machine cannot
// accidentally be interpreted as an absent terminal.
type RPCError struct {
	Code    int    `json:"code"`
	Message string `json:"message"`
	Data    struct {
		Kind string `json:"kind"`
	} `json:"data"`
}

func (e *RPCError) Error() string {
	return fmt.Sprintf("Core RPC %s (%d): %s", e.Data.Kind, e.Code, e.Message)
}

// IsMissingTerminal reports only the explicit not_found result. A disconnected
// remote machine is not evidence that its service has stopped.
func IsMissingTerminal(err error) bool {
	var e *RPCError
	return errors.As(err, &e) && e.Data.Kind == "not_found"
}

// IsConflict reports a concurrent document write, which requires re-reading it.
func IsConflict(err error) bool {
	var e *RPCError
	return errors.As(err, &e) && e.Data.Kind == "conflict"
}

// ResolveHC finds an explicit override, a bundled sibling, then the system hc.
func ResolveHC() (string, error) {
	if p := os.Getenv("HERDR_BOX_HC"); p != "" {
		q, e := exec.LookPath(p)
		if e != nil {
			return "", fmt.Errorf("HERDR_BOX_HC: %w", e)
		}
		return filepath.Abs(q)
	}
	name := "hc"
	if runtime.GOOS == "windows" {
		name += ".exe"
	}
	if exe, e := os.Executable(); e == nil {
		resolved, err := filepath.EvalSymlinks(exe)
		if err == nil {
			exe = resolved
		}
		p := filepath.Join(filepath.Dir(exe), name)
		if q, e := exec.LookPath(p); e == nil {
			return q, nil
		}
	}
	p, e := exec.LookPath(name)
	if e != nil {
		return "", fmt.Errorf("hc not found; install Herdr Core or set HERDR_BOX_HC: %w", e)
	}
	return filepath.Abs(p)
}

type hcCore struct{ path string }

// NewCore uses hc's public stdio bridge, retaining upstream session selection,
// socket discovery, platform support and automatic local Core startup.
func NewCore(hcPath string) Core { return &hcCore{path: hcPath} }

// Each operation has its own bridge. No ambiguous mutation is ever retried.
func (c *hcCore) call(ctx context.Context, method string, params any, out any) error {
	ctx, cancel := context.WithTimeout(ctx, 2*time.Minute)
	defer cancel()
	cmd := exec.CommandContext(ctx, c.path, "connect")
	in, e := cmd.StdinPipe()
	if e != nil {
		return e
	}
	stdout, e := cmd.StdoutPipe()
	if e != nil {
		return e
	}
	// A bounded stderr buffer prevents a noisy child from consuming unbounded RAM.
	var stderr limitedBuffer
	cmd.Stderr = &stderr
	if e = cmd.Start(); e != nil {
		return fmt.Errorf("start hc connect: %w", e)
	}
	defer func() { in.Close(); cmd.Process.Kill(); cmd.Wait() }()
	enc := json.NewEncoder(in)
	dec := json.NewDecoder(stdout)
	exchange := func(id int, m string, p any, dst any) error {
		if e := enc.Encode(map[string]any{"jsonrpc": "2.0", "id": id, "method": m, "params": p}); e != nil {
			return e
		}
		for {
			var r struct {
				JSONRPC string          `json:"jsonrpc"`
				ID      *int            `json:"id"`
				Result  json.RawMessage `json:"result"`
				Error   *RPCError       `json:"error"`
			}
			if e := dec.Decode(&r); e != nil {
				if ctx.Err() != nil {
					return ctx.Err()
				}
				return fmt.Errorf("%s reply: %w (%s)", m, e, stderr.String())
			}
			if r.ID == nil {
				continue
			} // Ignore asynchronous notifications.
			if *r.ID != id || r.JSONRPC != "2.0" {
				return fmt.Errorf("%s: invalid JSON-RPC response", m)
			}
			if r.Error != nil {
				return r.Error
			}
			if len(r.Result) == 0 {
				return fmt.Errorf("%s: missing result", m)
			}
			if dst != nil {
				return json.Unmarshal(r.Result, dst)
			}
			return nil
		}
	}
	var hello struct {
		Generation int `json:"generation"`
	}
	if e = exchange(1, "hello", map[string]any{"generation": 1}, &hello); e != nil {
		return fmt.Errorf("Core hello: %w", e)
	}
	if hello.Generation != 1 {
		return fmt.Errorf("unsupported Core protocol generation %d (need 1)", hello.Generation)
	}
	// Discover the public contract before submitting work, as required by the
	// generation-1 integration handshake. Ignore the document body here; wire
	// shapes below follow the published v0.1.22 schema.
	if e = exchange(2, "rpc.discover", map[string]any{}, nil); e != nil {
		return fmt.Errorf("Core discovery: %w", e)
	}
	return exchange(3, method, params, out)
}

type limitedBuffer struct {
	mu     sync.Mutex
	buffer bytes.Buffer
}

func (b *limitedBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	n := len(p)
	if b.buffer.Len() < 32768 {
		k := 32768 - b.buffer.Len()
		if k > n {
			k = n
		}
		b.buffer.Write(p[:k])
	}
	return n, nil
}
func (b *limitedBuffer) String() string { b.mu.Lock(); defer b.mu.Unlock(); return b.buffer.String() }
func (c *hcCore) Machines(ctx context.Context) ([]Machine, error) {
	var r struct {
		Machines []Machine `json:"machines"`
	}
	e := c.call(ctx, "machine.list", map[string]any{}, &r)
	return r.Machines, e
}
func (c *hcCore) Register(ctx context.Context, name, target string) (Machine, error) {
	// Verify the protocol before invoking upstream's install/bootstrap workflow.
	if _, e := c.Machines(ctx); e != nil {
		return Machine{}, e
	}
	cmd := exec.CommandContext(ctx, c.path, "--json", "machine", "add", target, "--name", name, "--install")
	var out, stderr limitedBuffer
	cmd.Stdout = &out
	cmd.Stderr = &stderr
	if e := cmd.Run(); e != nil {
		return Machine{}, fmt.Errorf("register %s: %w: %s %s", name, e, out.String(), stderr.String())
	}
	// machine.add persists the profile before its background line is ready.
	// Wait for that line before returning success to the first up invocation.
	waitCtx, cancel := context.WithTimeout(ctx, 30*time.Second)
	defer cancel()
	tick := time.NewTicker(100 * time.Millisecond)
	defer tick.Stop()
	for {
		machines, e := c.Machines(waitCtx)
		if e != nil {
			return Machine{}, e
		}
		for _, m := range machines {
			if m.Name == name {
				switch m.State {
				case "connected":
					return m, nil
				case "needs_login", "unreachable":
					return Machine{}, fmt.Errorf("registered machine %s is %s", name, m.State)
				}
			}
		}
		select {
		case <-waitCtx.Done():
			return Machine{}, fmt.Errorf("wait for registered machine %s: %w", name, waitCtx.Err())
		case <-tick.C:
		}
	}

}
func (c *hcCore) Run(ctx context.Context, s RunSpec) (Terminal, error) {
	p := map[string]any{"argv": s.Argv, "wait": false, "no_parent": true, "keep": false}
	if s.On != "" {
		p["on"] = s.On
	}
	if s.Env != nil {
		p["env"] = s.Env
	}
	if s.Labels != nil {
		p["labels"] = s.Labels
	}
	if s.Cwd != "" {
		p["cwd"] = s.Cwd
	}
	if s.Name != "" {
		p["name"] = s.Name
	}
	var t Terminal
	e := c.call(ctx, "terminal.run", p, &t)
	return t, e
}
func (c *hcCore) Terminals(ctx context.Context, labels map[string]string) ([]Terminal, error) {
	p := map[string]any{"all": false}
	if labels != nil {
		p["labels"] = labels
	}
	var r struct {
		Terminals []Terminal `json:"terminals"`
	}
	e := c.call(ctx, "terminal.list", p, &r)
	return r.Terminals, e
}
func (c *hcCore) Get(ctx context.Context, address string) (Terminal, error) {
	var t Terminal
	e := c.call(ctx, "terminal.get", map[string]any{"terminal": address}, &t)
	return t, e
}
func (c *hcCore) Kill(ctx context.Context, address string) error {
	return c.call(ctx, "terminal.kill", map[string]any{"terminal": address}, nil)
}
func (c *hcCore) DocGet(ctx context.Context, name string, out any) (uint64, error) {
	var r struct {
		Version uint64          `json:"version"`
		Value   json.RawMessage `json:"value"`
	}
	e := c.call(ctx, "doc.get", map[string]any{"name": name}, &r)
	if e != nil {
		return 0, e
	}
	if out != nil && len(r.Value) > 0 && string(r.Value) != "null" {
		e = json.Unmarshal(r.Value, out)
	}
	return r.Version, e
}
func (c *hcCore) DocSet(ctx context.Context, name string, version uint64, value any) error {
	return c.call(ctx, "doc.set", map[string]any{"name": name, "version": version, "value": value}, nil)
}
func (c *hcCore) Exec(ctx context.Context, on string, argv []string) ([]byte, error) {
	var r struct {
		Code           *int `json:"code"`
		Signal         *int `json:"signal"`
		Stdout, Stderr string
		TimedOut       bool `json:"timed_out"`
		Truncated      bool `json:"truncated"`
	}
	p := map[string]any{"argv": argv}
	if on != "" {
		p["on"] = on
	}
	if e := c.call(ctx, "machine.exec", p, &r); e != nil {
		return nil, e
	}
	out, e := base64.StdEncoding.DecodeString(r.Stdout)
	if e != nil {
		return nil, fmt.Errorf("decode machine.exec stdout: %w", e)
	}
	stderr, e := base64.StdEncoding.DecodeString(r.Stderr)
	if e != nil {
		return nil, e
	}
	if r.TimedOut || r.Truncated || r.Signal != nil || r.Code == nil || *r.Code != 0 {
		reason := "no exit code"
		switch {
		case r.TimedOut:
			reason = "timed out"
		case r.Truncated:
			reason = "output truncated"
		case r.Signal != nil:
			reason = fmt.Sprintf("signal %d", *r.Signal)
		case r.Code != nil:
			reason = fmt.Sprintf("exit %d", *r.Code)
		}
		return nil, fmt.Errorf("machine.exec %s: %s", reason, strings.TrimSpace(string(stderr)))
	}
	return out, nil
}
func (c *hcCore) Write(ctx context.Context, on, path string, data []byte) error {
	if len(data) > 8*1024*1024 {
		return fmt.Errorf("file.write exceeds Core's 8 MiB limit")
	}
	p := map[string]any{"path": path, "data": base64.StdEncoding.EncodeToString(data)}
	if on != "" {
		p["on"] = on
	}
	return c.call(ctx, "file.write", p, nil)
}

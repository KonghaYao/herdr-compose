package box

import (
	"bufio"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"
)

// ReconcileForwards submits the complete desired forwarding set for one project.
// A daemon is started only when at least one forwarding is requested.
func ReconcileForwards(ctx context.Context, project string, desired []Forward) error {
	if err := validateForwards(project, desired); err != nil {
		return err
	}
	return requestSupervisor(ctx, project, desired, false)
}

// EnsureSupervisor starts an idle owner when background desktop work is pending.
func EnsureSupervisor(ctx context.Context) error { return requestSupervisor(ctx, "", nil, true) }
func requestSupervisor(ctx context.Context, project string, desired []Forward, ping bool) error {
	dir, err := forwardingStateDir()
	if err != nil {
		return err
	}
	conn, token, err := dialSupervisor(ctx, dir)
	if err != nil {
		if len(desired) == 0 && !ping {
			recovered, loadErr := loadForwardOwner(dir)
			if loadErr != nil {
				return loadErr
			}
			if len(recovered.projects[project]) == 0 {
				return nil
			}
		}
		exe, e := os.Executable()
		if e != nil {
			return e
		}
		log, e := os.OpenFile(filepath.Join(dir, "supervisor.log"), os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0600)
		if e != nil {
			return e
		}
		cmd := exec.Command(exe, "_serve")
		cmd.Stdout = log
		cmd.Stderr = log
		cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
		e = cmd.Start()
		log.Close()
		if e != nil {
			return fmt.Errorf("start Box supervisor: %w", e)
		}
		go cmd.Wait()
		deadline := time.NewTimer(8 * time.Second)
		defer deadline.Stop()
		tick := time.NewTicker(40 * time.Millisecond)
		defer tick.Stop()
		for conn == nil {
			select {
			case <-ctx.Done():
				return ctx.Err()
			case <-deadline.C:
				return fmt.Errorf("Box supervisor did not become ready; see %s", filepath.Join(dir, "supervisor.log"))
			case <-tick.C:
				conn, token, _ = dialSupervisor(ctx, dir)
			}
		}
	}
	defer conn.Close()
	if d, ok := ctx.Deadline(); ok {
		conn.SetDeadline(d)
	}
	done := make(chan struct{})
	defer close(done)
	go func() {
		select {
		case <-ctx.Done():
			conn.Close()
		case <-done:
		}
	}()
	if err = json.NewEncoder(conn).Encode(forwardRequest{Project: project, Desired: desired, Token: token, Ping: ping}); err != nil {
		return err
	}
	var response forwardResponse
	if err = json.NewDecoder(conn).Decode(&response); err != nil {
		return err
	}
	if response.Error != "" {
		return errors.New(response.Error)
	}
	return nil
}

func forwardingStateDir() (string, error) {
	dir := os.Getenv("HERDR_BOX_STATE_DIR")
	if dir == "" {
		base := os.Getenv("XDG_STATE_HOME")
		if base == "" {
			home, e := os.UserHomeDir()
			if e != nil {
				return "", e
			}
			base = filepath.Join(home, ".local", "state")
		}
		dir = filepath.Join(base, "herdr-box")
	}
	if err := os.MkdirAll(dir, 0700); err != nil {
		return "", err
	}
	info, err := os.Lstat(dir)
	if err != nil {
		return "", err
	}
	if !info.IsDir() || info.Mode()&os.ModeSymlink != 0 {
		return "", fmt.Errorf("Box state path is not a directory: %s", dir)
	}
	if err = os.Chmod(dir, 0700); err != nil {
		return "", err
	}
	return dir, nil
}

type supervisorInfo struct {
	PID     int    `json:"pid"`
	Address string `json:"address"`
	Token   string `json:"token"`
}

func dialSupervisor(ctx context.Context, dir string) (net.Conn, string, error) {
	b, e := os.ReadFile(filepath.Join(dir, "supervisor.json"))
	if e != nil {
		return nil, "", e
	}
	var info supervisorInfo
	if e = json.Unmarshal(b, &info); e != nil {
		return nil, "", e
	}
	host, _, e := net.SplitHostPort(info.Address)
	if e != nil || host != "127.0.0.1" || len(info.Token) != 64 {
		return nil, "", errors.New("invalid Box supervisor state")
	}
	c, e := (&net.Dialer{Timeout: time.Second}).DialContext(ctx, "tcp", info.Address)
	return c, info.Token, e
}

// SupervisorTick is an optional periodic callback for pending desktop title work.
// Configure it before calling RunSupervisor.
var SupervisorTick func(context.Context)

type forwardRequest struct {
	Project string
	Desired []Forward
	Token   string
	Ping    bool
}
type forwardResponse struct {
	Error string `json:"error,omitempty"`
}
type forwardProcess struct {
	spec    Forward
	cmd     *exec.Cmd
	done    chan struct{}
	control string
}
type forwardOwner struct {
	mu       sync.Mutex
	dir      string
	projects map[string]map[int]*forwardProcess
}

// RunSupervisor runs the single machine-local forwarding owner in the foreground.
// The command-line entry points "start" and "_serve" should both call this function.
func RunSupervisor(ctx context.Context) error {
	dir, err := forwardingStateDir()
	if err != nil {
		return err
	}
	lock, err := os.OpenFile(filepath.Join(dir, "box.lock"), os.O_CREATE|os.O_RDWR, 0600)
	if err != nil {
		return err
	}
	defer lock.Close()
	if err = syscall.Flock(int(lock.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); err != nil {
		return fmt.Errorf("Box supervisor is already running: %w", err)
	}
	defer syscall.Flock(int(lock.Fd()), syscall.LOCK_UN)
	path := filepath.Join(dir, "supervisor.json")
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return err
	}
	defer listener.Close()
	defer os.Remove(path)
	secret := make([]byte, 32)
	if _, err = rand.Read(secret); err != nil {
		return err
	}
	token := hex.EncodeToString(secret)
	data, _ := json.Marshal(supervisorInfo{PID: os.Getpid(), Address: listener.Addr().String(), Token: token})
	temp, err := os.CreateTemp(dir, ".supervisor-*")
	if err != nil {
		return err
	}
	defer os.Remove(temp.Name())
	if err = temp.Chmod(0600); err == nil {
		_, err = temp.Write(data)
	}
	closeErr := temp.Close()
	if err != nil {
		return err
	}
	if closeErr != nil {
		return closeErr
	}
	if err = os.Rename(temp.Name(), path); err != nil {
		return err
	}
	owner, err := loadForwardOwner(dir)
	if err != nil {
		return err
	}
	defer owner.close()
	finished := make(chan struct{})
	defer close(finished)
	go func() {
		select {
		case <-ctx.Done():
			listener.Close()
		case <-finished:
		}
	}()
	if SupervisorTick != nil {
		go func() {
			tick := time.NewTicker(2 * time.Second)
			defer tick.Stop()
			for {
				select {
				case <-ctx.Done():
					return
				case <-finished:
					return
				case <-tick.C:
					SupervisorTick(ctx)
				}
			}
		}()
	}
	var clients sync.WaitGroup
	defer clients.Wait()
	for {
		conn, e := listener.Accept()
		if e != nil {
			if ctx.Err() != nil {
				return nil
			}
			return e
		}
		clients.Add(1)
		go func() {
			defer clients.Done()
			defer conn.Close()
			clientDone := make(chan struct{})
			defer close(clientDone)
			go func() {
				select {
				case <-ctx.Done():
					conn.Close()
				case <-clientDone:
				}
			}()
			conn.SetDeadline(time.Now().Add(60 * time.Second))
			var req forwardRequest
			e := json.NewDecoder(io.LimitReader(conn, 1<<20)).Decode(&req)
			if e == nil && subtle.ConstantTimeCompare([]byte(req.Token), []byte(token)) != 1 {
				e = errors.New("Box supervisor authentication failed")
			}
			if e == nil && !req.Ping {
				e = owner.reconcile(ctx, req.Project, req.Desired)
			}
			response := forwardResponse{}
			if e != nil {
				response.Error = e.Error()
			}
			json.NewEncoder(conn).Encode(response)
		}()
	}
}

func validateForwards(project string, desired []Forward) error {
	if strings.TrimSpace(project) == "" {
		return errors.New("forward project must not be empty")
	}
	seen := map[int]bool{}
	for _, f := range desired {
		if f.Local < 1 || f.Local > 65535 || f.Remote < 1 || f.Remote > 65535 {
			return fmt.Errorf("node %s: forwarding ports must be between 1 and 65535", f.Node)
		}
		if f.Host == "" || strings.HasPrefix(f.Host, "-") || strings.ContainsAny(f.Host, "\x00\r\n") {
			return fmt.Errorf("node %s: invalid SSH forwarding destination", f.Node)
		}
		if seen[f.Local] {
			return fmt.Errorf("project %s requests local port %d more than once", project, f.Local)
		}
		seen[f.Local] = true
	}
	return nil
}

func (o *forwardOwner) reconcile(ctx context.Context, project string, desired []Forward) (result error) {
	if err := validateForwards(project, desired); err != nil {
		return err
	}
	o.mu.Lock()
	defer o.mu.Unlock()
	defer func() {
		if err := o.persist(); result == nil {
			result = err
		}
	}()
	for _, f := range desired {
		for name, ports := range o.projects {
			if name != project && ports[f.Local] != nil {
				return fmt.Errorf("local port %d is owned by project %s", f.Local, name)
			}
		}
	}
	current := o.projects[project]
	if current == nil {
		current = map[int]*forwardProcess{}
		o.projects[project] = current
	}
	wanted := map[int]Forward{}
	for _, f := range desired {
		wanted[f.Local] = f
	}
	// Validate the entire request before changing any existing forwarding.
	for port, p := range current {
		f, ok := wanted[port]
		if !ok || f != p.spec || !p.alive() {
			if err := p.stop(); err != nil {
				return err
			}
			delete(current, port)
		}
	}
	for _, f := range desired {
		if current[f.Local] != nil {
			continue
		}
		p, err := o.start(ctx, project, f)
		if err != nil {
			return err
		}
		current[f.Local] = p
	}
	if len(current) == 0 {
		delete(o.projects, project)
	}
	return nil
}
func (p *forwardProcess) alive() bool {
	select {
	case <-p.done:
		return false
	default:
		return true
	}
}
func (p *forwardProcess) stop() error {
	if p.cmd == nil {
		if _, err := os.Lstat(p.control); err == nil {
			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
			defer cancel()
			ssh, err := exec.LookPath("ssh")
			if err != nil {
				return err
			}
			if err = exec.CommandContext(ctx, ssh, "-S", p.control, "-O", "exit", p.spec.Host).Run(); err != nil {
				return fmt.Errorf("clean owned SSH forwarding for %s: %w", p.spec.Node, err)
			}
		}
	} else if p.alive() {
		p.cmd.Process.Kill()
		<-p.done
	}
	os.Remove(p.control)
	return nil
}
func forwardControlPath(dir, project string, f Forward) string {
	hash := sha256.Sum256([]byte(fmt.Sprintf("%s:%s:%s:%d:%d", project, f.Node, f.Host, f.Local, f.Remote)))
	return filepath.Join(dir, "ssh-"+hex.EncodeToString(hash[:8]))
}
func loadForwardOwner(dir string) (*forwardOwner, error) {
	o := &forwardOwner{dir: dir, projects: map[string]map[int]*forwardProcess{}}
	data, err := os.ReadFile(filepath.Join(dir, "forwards.json"))
	if os.IsNotExist(err) {
		return o, nil
	}
	if err != nil {
		return nil, err
	}
	var registry map[string][]Forward
	if err = json.Unmarshal(data, &registry); err != nil {
		return nil, fmt.Errorf("read owned forward registry: %w", err)
	}
	for project, forwards := range registry {
		if err = validateForwards(project, forwards); err != nil {
			return nil, err
		}
		o.projects[project] = map[int]*forwardProcess{}
		for _, f := range forwards {
			done := make(chan struct{})
			close(done)
			o.projects[project][f.Local] = &forwardProcess{spec: f, done: done, control: forwardControlPath(dir, project, f)}
		}
	}
	return o, nil
}
func (o *forwardOwner) persist() error {
	registry := map[string][]Forward{}
	for project, ports := range o.projects {
		for _, p := range ports {
			registry[project] = append(registry[project], p.spec)
		}
	}
	data, err := json.Marshal(registry)
	if err != nil {
		return err
	}
	temp, err := os.CreateTemp(o.dir, ".forwards-*")
	if err != nil {
		return err
	}
	defer os.Remove(temp.Name())
	if _, err = temp.Write(data); err != nil {
		temp.Close()
		return err
	}
	if err = temp.Close(); err != nil {
		return err
	}
	return os.Rename(temp.Name(), filepath.Join(o.dir, "forwards.json"))
}
func (o *forwardOwner) close() {
	o.mu.Lock()
	defer o.mu.Unlock()
	for _, ports := range o.projects {
		for _, p := range ports {
			p.stop()
		}
	}
}

func (o *forwardOwner) start(ctx context.Context, project string, f Forward) (*forwardProcess, error) {
	ssh, err := exec.LookPath("ssh")
	if err != nil {
		return nil, fmt.Errorf("OpenSSH is required to publish ports: %w", err)
	}
	control := forwardControlPath(o.dir, project, f)
	// Only persisted owned flows are reclaimed, using their original exact endpoint.
	address := net.JoinHostPort("127.0.0.1", strconv.Itoa(f.Local))
	probe, err := net.Listen("tcp", address)
	if err != nil {
		return nil, fmt.Errorf("node %s: local port %d is unavailable: %w", f.Node, f.Local, err)
	}
	probe.Close()
	nonceBytes := make([]byte, 24)
	if _, err = rand.Read(nonceBytes); err != nil {
		return nil, err
	}
	nonce := "herdr-box-ready-" + hex.EncodeToString(nonceBytes)
	args := []string{"-n", "-o", "ForkAfterAuthentication=no", "-o", "PermitLocalCommand=yes", "-o", "LocalCommand=printf " + nonce, "-v", "-N", "-M", "-S", control, "-o", "ControlPersist=no", "-o", "ExitOnForwardFailure=yes", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3", "-L", fmt.Sprintf("127.0.0.1:%d:127.0.0.1:%d", f.Local, f.Remote), f.Host}
	cmd := exec.Command(ssh, args...)
	stderr, err := cmd.StderrPipe()
	if err != nil {
		return nil, err
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return nil, err
	}
	if err = cmd.Start(); err != nil {
		return nil, err
	}
	p := &forwardProcess{spec: f, cmd: cmd, done: make(chan struct{}), control: control}
	ready := make(chan struct{}, 1)
	scanned := make(chan struct{})
	var output strings.Builder
	localReady := make(chan struct{})
	stdoutDone := make(chan struct{})
	go func() {
		defer close(stdoutDone)
		b := make([]byte, len(nonce))
		if _, err := io.ReadFull(stdout, b); err == nil && string(b) == nonce {
			close(localReady)
		}
		io.Copy(io.Discard, stdout)
	}()
	go func() {
		defer close(scanned)
		scanner := bufio.NewScanner(stderr)
		for scanner.Scan() {
			line := scanner.Text()
			if output.Len() < 16384 {
				output.WriteString(line)
				output.WriteByte('\n')
			}
			if strings.Contains(line, fmt.Sprintf("Local forwarding listening on 127.0.0.1 port %d.", f.Local)) {
				select {
				case ready <- struct{}{}:
				default:
				}
			}
		}
	}()
	go func() { cmd.Wait(); <-scanned; <-stdoutDone; close(p.done) }()
	timer := time.NewTimer(15 * time.Second)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		p.stop()
		return nil, ctx.Err()
	case <-timer.C:
		p.stop()
		return nil, fmt.Errorf("node %s: SSH forwarding readiness timed out: %s", f.Node, output.String())
	case <-p.done:
		return nil, fmt.Errorf("node %s: SSH forwarding exited: %s", f.Node, output.String())
	case <-ready:
		select {
		case <-localReady:
		case <-ctx.Done():
			p.stop()
			return nil, ctx.Err()
		case <-timer.C:
			p.stop()
			return nil, fmt.Errorf("node %s: SSH authentication/setup readiness timed out: %s", f.Node, output.String())
		case <-p.done:
			return nil, fmt.Errorf("node %s: SSH forwarding exited before setup confirmation: %s", f.Node, output.String())
		}
		// The ssh process itself confirms that it bound the requested loopback port;
		// a successful TCP dial alone could belong to an unrelated local listener.
		select {
		case <-p.done:
			return nil, fmt.Errorf("node %s: SSH forwarding exited: %s", f.Node, output.String())
		default:
			return p, nil
		}
	}
}

package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/signal"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"text/tabwriter"

	"herdr-box/internal/box"
)

const version = "0.1.0"
const help = `herdr-box — manage native services across Herdr machines

  herdr-box up                     Read ./service.yaml and start or reattach
  herdr-box down                   Stop the current project's services and forwards
  herdr-box ps [--json]            Show the project's service terminals and local ports
  herdr-box ssh user@host --alias box-a [-p PORT] [-k KEY]
                                   Set up ordinary SSH login independently
  herdr-box node list [--json]      Show machines registered with Herdr
  herdr-box start                  Run the local Box supervisor in the foreground
  herdr-box version                Print version

"service start", "service stop" and "service list" also work.
`

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := run(ctx, os.Args[1:], os.Stdout); err != nil {
		fmt.Fprintln(os.Stderr, "herdr-box:", err)
		os.Exit(1)
	}
}

func run(ctx context.Context, args []string, out io.Writer) error {
	if len(args) == 0 {
		args = []string{"start"}
	}
	cmd, rest := args[0], args[1:]
	switch cmd {
	case "help", "-h", "--help":
		_, err := fmt.Fprint(out, help)
		return err
	case "version", "--version", "-v":
		_, err := fmt.Fprintln(out, "herdr-box", version)
		return err
	case "ssh":
		return sshCommand(ctx, rest, out)
	case "start", "_serve":
		if len(rest) > 0 {
			return fmt.Errorf("%s takes no arguments", cmd)
		}
		box.SupervisorTick = func(c context.Context) { _ = box.RetryTitles(c) }
		return box.RunSupervisor(ctx)
	case "service":
		if len(rest) == 0 {
			return errors.New("use service start, stop or list")
		}
		var ok bool
		cmd, ok = map[string]string{"start": "up", "stop": "down", "list": "ps"}[rest[0]]
		if !ok {
			return fmt.Errorf("unknown service command %q", rest[0])
		}
		rest = rest[1:]
	case "node":
		if len(rest) == 0 || rest[0] != "list" {
			return errors.New("use node list to inspect the machines declared in service.yaml")
		}
		cmd, rest = "machines", rest[1:]
	case "up", "down", "ps":
	default:
		return fmt.Errorf("unknown command %q (see herdr-box --help)", cmd)
	}
	asJSON := (cmd == "ps" || cmd == "machines") && len(rest) == 1 && rest[0] == "--json"
	if len(rest) > 0 && !asJSON {
		return fmt.Errorf("unexpected arguments: %s", strings.Join(rest, " "))
	}
	var cfg box.Config
	var err error
	if cmd != "machines" {
		cfg, err = box.ReadConfig("service.yaml")
		if err != nil {
			return err
		}
	}
	hc, err := box.ResolveHC()
	if err != nil {
		return err
	}
	core := box.NewCore(hc)
	if cmd == "machines" {
		hosts, err := core.Machines(ctx)
		if err != nil {
			return err
		}
		sort.Slice(hosts, func(i, j int) bool { return hosts[i].Name < hosts[j].Name })
		if asJSON {
			return json.NewEncoder(out).Encode(hosts)
		}
		t := tabwriter.NewWriter(out, 0, 4, 2, ' ', 0)
		fmt.Fprintln(t, "NODE\tSTATE\tSSH")
		for _, h := range hosts {
			fmt.Fprintf(t, "%s\t%s\t%s\n", h.Name, h.State, h.Target)
		}
		return t.Flush()
	}
	rt := box.Runtime{Core: core, HCPath: hc, PrepareSSH: box.PrepareNodeSSH, Stage: box.StageArtifact, Publish: box.ReconcileForwards,
		Titles: func(c context.Context, views []box.View) error {
			if err := box.QueueTitles(c, views); err != nil {
				return err
			}
			for _, v := range views {
				if v.Title != "" {
					return box.EnsureSupervisor(c)
				}
			}
			return nil
		}}
	if cmd == "up" || cmd == "down" {
		unlock, err := box.LockMutations(ctx)
		if err != nil {
			return err
		}
		defer unlock()
	}
	var rows []box.Instance
	switch cmd {
	case "up":
		rows, err = rt.Up(ctx, cfg)
	case "ps":
		rows, err = rt.List(ctx, cfg)
	case "down":
		if err := rt.Down(ctx, cfg); err != nil {
			return err
		}
		if cfg.Name == "" {
			_, err = fmt.Fprintln(out, "Machine registrations retained.")
		} else {
			_, err = fmt.Fprintln(out, "Stopped", cfg.Name)
		}
		return err
	}
	if err != nil {
		return err
	}
	if asJSON {
		if rows == nil {
			rows = []box.Instance{}
		}
		return json.NewEncoder(out).Encode(rows)
	}
	if len(rows) == 0 && cmd == "up" {
		_, err = fmt.Fprintf(out, "%d machine(s) registered.\n", len(cfg.Nodes))
		return err
	}
	t := tabwriter.NewWriter(out, 0, 4, 2, ' ', 0)
	fmt.Fprintln(t, "TAB\tNODE\tSTATE\tTERMINAL\tLOCAL -> REMOTE")
	for _, r := range rows {
		slot := "-"
		if r.Slot > 0 {
			slot = fmt.Sprintf("%02d", r.Slot)
		}
		ports := make([]string, 0, len(r.Ports))
		for _, p := range r.Ports {
			ports = append(ports, fmt.Sprintf("127.0.0.1:%d -> :%d", p.Local, p.Remote))
		}
		fmt.Fprintf(t, "%s\t%s\t%s\t%s\t%s\n", slot, r.Node, r.State, r.Terminal, strings.Join(ports, ", "))
	}
	return t.Flush()
}

func sshCommand(ctx context.Context, args []string, out io.Writer) error {
	var target, alias, key string
	port := 0
	for i := 0; i < len(args); i++ {
		a := args[i]
		if a == "-h" || a == "--help" {
			_, err := fmt.Fprintln(out, "herdr-box ssh user@host [--alias name] [-p port] [-k path]")
			return err
		}
		if !strings.HasPrefix(a, "-") {
			if target != "" {
				return errors.New("SSH setup accepts one target")
			}
			target = a
			continue
		}
		flag, value, ok := strings.Cut(a, "=")
		switch flag {
		case "-a", "--alias", "-p", "--port", "-k", "--key":
		default:
			return fmt.Errorf("unknown SSH option %s", flag)
		}
		if !ok {
			i++
			if i == len(args) {
				return fmt.Errorf("missing value for %s", flag)
			}
			value = args[i]
		}
		switch flag {
		case "-a", "--alias":
			alias = value
		case "-k", "--key":
			key = value
		case "-p", "--port":
			n, err := strconv.Atoi(value)
			if err != nil || n <= 0 || n > 65535 {
				return fmt.Errorf("invalid SSH port %q", value)
			}
			port = n
		}
	}
	if target == "" {
		return errors.New("supply an SSH target, for example herdr-box ssh kk@node-a.example --alias box-a")
	}
	if err := box.SetupSSH(ctx, target, alias, key, port); err != nil {
		return err
	}
	if alias != "" {
		_, err := fmt.Fprintf(out, "SSH ready: ssh %s\n", alias)
		return err
	}
	_, err := fmt.Fprintln(out, "SSH alias ready.")
	return err
}

package box

import (
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"

	"gopkg.in/yaml.v3"
)

var (
	machineName       = regexp.MustCompile(`^[a-z0-9][a-z0-9._-]{0,31}$`)
	machineTerminalID = regexp.MustCompile(`^t[1-9][0123456789bcdfghjkmnpqrstvwxyz]*$`)
	envName           = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*$`)
	sha256Text        = regexp.MustCompile(`^[[:xdigit:]]{64}$`)
)

type yamlNode struct {
	SSH     string            `yaml:"ssh"`
	Command []string          `yaml:"command"`
	Env     map[string]string `yaml:"env"`
	Ports   []string          `yaml:"ports"`
}

type yamlConfig struct {
	Version   int                 `yaml:"version"`
	Name      string              `yaml:"name"`
	Nodes     map[string]yamlNode `yaml:"nodes"`
	Artifacts map[string]Artifact `yaml:"artifacts"`
}

// ReadConfig validates the whole project before any SSH connection or Core mutation.
func ReadConfig(file string) (Config, error) {
	f, err := os.Open(file)
	if err != nil {
		return Config{}, fmt.Errorf("open %s: %w", file, err)
	}
	defer f.Close()
	decoder := yaml.NewDecoder(f)
	decoder.KnownFields(true)
	var raw yamlConfig
	if err = decoder.Decode(&raw); err != nil {
		return Config{}, fmt.Errorf("%s: %w", file, err)
	}
	var extra yaml.Node
	if err = decoder.Decode(&extra); !errors.Is(err, io.EOF) {
		if err != nil {
			return Config{}, fmt.Errorf("%s: %w", file, err)
		}
		return Config{}, fmt.Errorf("%s: expected one YAML document", file)
	}
	if raw.Version != 1 {
		return Config{}, fmt.Errorf("%s: set version: 1", file)
	}
	if raw.Nodes == nil {
		return Config{}, fmt.Errorf("%s: nodes must be a mapping of machine names", file)
	}
	if strings.TrimSpace(raw.Name) != raw.Name || strings.ContainsAny(raw.Name, "\x00\r\n\t") {
		return Config{}, fmt.Errorf("%s: invalid project name", file)
	}
	dir, err := filepath.Abs(filepath.Dir(file))
	if err != nil {
		return Config{}, err
	}
	config := Config{Name: raw.Name, Dir: dir, Artifacts: raw.Artifacts, Nodes: make(map[string]Node, len(raw.Nodes))}
	for platform, a := range raw.Artifacts {
		if strings.TrimSpace(platform) == "" || strings.TrimSpace(a.File) == "" || !sha256Text.MatchString(a.SHA256) {
			return Config{}, fmt.Errorf("artifacts.%s: give the file and its 64-character SHA-256", platform)
		}
	}
	names := make([]string, 0, len(raw.Nodes))
	for name := range raw.Nodes {
		names = append(names, name)
	}
	sort.Strings(names)
	used := map[int]string{}
	for _, name := range names {
		in := raw.Nodes[name]
		if !machineName.MatchString(name) || machineTerminalID.MatchString(name) {
			return Config{}, fmt.Errorf("nodes.%s: use a Herdr machine name of 1–32 lowercase letters, digits, dots, hyphens or underscores, distinct from a terminal ID", name)
		}
		if in.SSH != "" {
			if err := ValidateSSHTarget(in.SSH); err != nil {
				return Config{}, fmt.Errorf("nodes.%s.ssh: %w", name, err)
			}
		}
		if in.Command != nil && (len(in.Command) == 0 || strings.TrimSpace(in.Command[0]) == "") {
			return Config{}, fmt.Errorf("nodes.%s.command: expected a nonempty executable and its arguments", name)
		}
		for _, arg := range in.Command {
			if strings.ContainsRune(arg, 0) {
				return Config{}, fmt.Errorf("nodes.%s.command: argument contains NUL", name)
			}
		}
		if len(in.Command) > 0 && !path.IsAbs(in.Command[0]) {
			entry := path.Clean(in.Command[0])
			if len(raw.Artifacts) == 0 || entry == "." || entry == ".." || strings.HasPrefix(entry, "../") {
				return Config{}, fmt.Errorf("nodes.%s.command: use an absolute remote path or an executable inside a declared artifact", name)
			}
		}
		for k, v := range in.Env {
			if !envName.MatchString(k) || strings.ContainsRune(v, 0) {
				return Config{}, fmt.Errorf("nodes.%s.env: invalid environment entry %q", name, k)
			}
		}
		n := Node{SSH: in.SSH, Env: in.Env, Command: in.Command}
		for _, spec := range in.Ports {
			left, right, ok := strings.Cut(spec, ":")
			local, e1 := strconv.ParseUint(left, 10, 16)
			remote, e2 := strconv.ParseUint(right, 10, 16)
			if !ok || e1 != nil || e2 != nil || local == 0 || remote == 0 {
				return Config{}, fmt.Errorf("nodes.%s.ports: expected a local:remote TCP port pair, got %q", name, spec)
			}
			if prev := used[int(local)]; prev != "" {
				return Config{}, fmt.Errorf("local port %d requested twice (%s, %s)", local, prev, name)
			}
			used[int(local)] = name
			n.Ports = append(n.Ports, Port{Local: int(local), Remote: int(remote)})
		}
		if (len(n.Command) > 0 || len(n.Ports) > 0) && raw.Name == "" {
			return Config{}, errors.New("set a project name when declaring commands or ports")
		}
		config.Nodes[name] = n
	}
	return config, nil
}

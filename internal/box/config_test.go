package box

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestProjectManifest(t *testing.T) {
	cfg, err := ReadConfig("../../service.yaml")
	if err != nil {
		t.Fatal(err)
	}
	if cfg.Name != "peri-sandbox" || len(cfg.Nodes) != 2 {
		t.Fatalf("unexpected manifest: %+v", cfg)
	}
	for _, n := range []string{"box-a", "box-b"} {
		node := cfg.Nodes[n]
		if node.SSH == "" || len(node.Command) != 1 || len(node.Ports) != 1 || node.Ports[0].Remote != 8081 {
			t.Fatalf("%s: %+v", n, node)
		}
	}
}
func TestRejectManifestBeforeConnecting(t *testing.T) {
	tests := map[string]string{
		"reserved terminal address":     "version: 1\nnodes: {t7: {}}\n",
		"top-level command":             "version: 1\ncommand: [/bin/server]\nnodes: {}\n",
		"missing project":               "version: 1\nnodes: {box-a: {ports: ['1001:80']}}\n",
		"repeated local port":           "version: 1\nname: demo\nnodes: {a: {ports: ['1001:80']}, b: {ports: ['1001:81']}}\n",
		"invalid remote port":           "version: 1\nname: demo\nnodes: {a: {ports: ['1001:65536']}}\n",
		"two documents":                 "version: 1\nnodes: {}\n---\nversion: 1\nnodes: {}\n",
		"repeated node":                 "version: 1\nnodes: {a: {}, a: {}}\n",
		"empty command":                 "version: 1\nname: x\nnodes: {a: {command: []}}\n",
		"relative unbundled executable": "version: 1\nname: demo\nnodes: {a: {command: [bin/server]}}\n",
		"invalid credential":            "version: 1\nnodes: {a: {ssh: 'ssh://user:password@example.invalid'}}\n",
	}
	for name, raw := range tests {
		t.Run(name, func(t *testing.T) {
			p := filepath.Join(t.TempDir(), "service.yaml")
			if err := os.WriteFile(p, []byte(raw), 0600); err != nil {
				t.Fatal(err)
			}
			if _, err := ReadConfig(p); err == nil {
				t.Fatal("expected invalid manifest")
			}
		})
	}
}
func TestMachineOnlyYAML(t *testing.T) {
	p := filepath.Join(t.TempDir(), "service.yaml")
	body := "version: 1\nnodes:\n  box-a:\n    ssh: kk@example.invalid\n  box-b: {}\n"
	if err := os.WriteFile(p, []byte(body), 0600); err != nil {
		t.Fatal(err)
	}
	cfg, err := ReadConfig(p)
	if err != nil || cfg.Name != "" || len(cfg.Nodes) != 2 || !strings.HasSuffix(cfg.Dir, filepath.Base(filepath.Dir(p))) {
		t.Fatalf("%+v %v", cfg, err)
	}
}

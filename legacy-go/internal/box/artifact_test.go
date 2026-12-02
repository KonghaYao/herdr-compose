package box

import (
	"archive/tar"
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

func TestPreinstalledArtifactNeedsNoCore(t *testing.T) {
	want := []string{"/opt/service", "--flag"}
	got, cwd, e := StageArtifact(context.Background(), nil, Config{}, Node{Command: want}, "node")
	if e != nil || cwd != "" || !reflect.DeepEqual(got, want) {
		t.Fatalf("%v %q %v", got, cwd, e)
	}
}
func TestSafeMember(t *testing.T) {
	for _, p := range []string{"/etc/passwd", "../x", "a/../../x", "a\\b"} {
		if safeMember(p) {
			t.Errorf("accepted %q", p)
		}
	}
	if !safeMember("bin/service") {
		t.Fatal("safe path rejected")
	}
}

type stagingCore struct {
	Core
	home   string
	writes int
}

func (c *stagingCore) Exec(ctx context.Context, _ string, argv []string) ([]byte, error) {
	cmd := exec.CommandContext(ctx, argv[0], argv[1:]...)
	cmd.Env = append(os.Environ(), "HOME="+c.home)
	return cmd.Output()
}
func (c *stagingCore) Write(_ context.Context, _ string, p string, b []byte) error {
	if len(b) > 1<<20 {
		return fmt.Errorf("oversized chunk")
	}
	c.writes++
	return os.WriteFile(p, b, 0600)
}
func TestStageVerifiedExecutableAndReuse(t *testing.T) {
	dir := t.TempDir()
	var b bytes.Buffer
	tw := tar.NewWriter(&b)
	body := []byte("#!/bin/sh\nprintf staged\n")
	if e := tw.WriteHeader(&tar.Header{Name: "bin/service", Mode: 0755, Size: int64(len(body))}); e != nil {
		t.Fatal(e)
	}
	tw.Write(body)
	tw.Close()
	sum := sha256.Sum256(b.Bytes())
	os.WriteFile(filepath.Join(dir, "a.tar"), b.Bytes(), 0600)
	c := &stagingCore{home: dir}
	out, e := c.Exec(context.Background(), "", []string{"uname", "-sm"})
	if e != nil {
		t.Fatal(e)
	}
	f := strings.Fields(string(out))
	arch := map[string]string{"x86_64": "amd64", "aarch64": "arm64", "arm64": "arm64"}[f[1]]
	cfg := Config{Dir: dir, Artifacts: map[string]Artifact{strings.ToLower(f[0]) + "-" + arch: {File: "a.tar", SHA256: hex.EncodeToString(sum[:])}}}
	node := Node{Command: []string{"bin/service"}}
	argv, cwd, e := StageArtifact(context.Background(), c, cfg, node, "local")
	if e != nil {
		t.Fatal(e)
	}
	cmd := exec.Command(argv[0])
	cmd.Dir = cwd
	got, e := cmd.Output()
	if e != nil || string(got) != "staged" {
		t.Fatalf("%s %v", got, e)
	}
	writes := c.writes
	if _, _, e = StageArtifact(context.Background(), c, cfg, node, "local"); e != nil || c.writes != writes {
		t.Fatalf("reuse %v", e)
	}
	a := cfg.Artifacts[strings.ToLower(f[0])+"-"+arch]
	a.SHA256 = strings.Repeat("0", 64)
	cfg.Artifacts[strings.ToLower(f[0])+"-"+arch] = a
	if _, _, e = StageArtifact(context.Background(), c, cfg, node, "local"); e == nil {
		t.Fatal("bad SHA accepted")
	}
}

func TestStageRejectsInvalidContentsBeforeRemoteUpload(t *testing.T) {
	for _, name := range []string{"../service", ".complete", "service"} {
		t.Run(name, func(t *testing.T) {
			dir := t.TempDir()
			var archive bytes.Buffer
			tw := tar.NewWriter(&archive)
			tw.WriteHeader(&tar.Header{Name: name, Mode: 0644, Size: 1})
			tw.Write([]byte("x"))
			tw.Close()
			os.WriteFile(filepath.Join(dir, "artifact.tar"), archive.Bytes(), 0600)
			sum := sha256.Sum256(archive.Bytes())
			c := &stagingCore{home: dir}
			out, e := c.Exec(context.Background(), "", []string{"uname", "-sm"})
			if e != nil {
				t.Fatal(e)
			}
			f := strings.Fields(string(out))
			arch := map[string]string{"x86_64": "amd64", "aarch64": "arm64", "arm64": "arm64"}[f[1]]
			cfg := Config{Dir: dir, Artifacts: map[string]Artifact{strings.ToLower(f[0]) + "-" + arch: {File: "artifact.tar", SHA256: hex.EncodeToString(sum[:])}}}
			if _, _, e = StageArtifact(context.Background(), c, cfg, Node{Command: []string{"service"}}, "local"); e == nil {
				t.Fatal("invalid archive accepted")
			}
			if c.writes != 0 {
				t.Fatal("invalid archive uploaded")
			}
		})
	}
}

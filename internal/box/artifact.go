package box

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"os"
	"path"
	"path/filepath"
	"strings"
)

func safeMember(s string) bool {
	return s != "" && !path.IsAbs(s) && path.Clean(s) != ".." && !strings.HasPrefix(path.Clean(s), "../") && !strings.Contains(s, "\\")
}
func StageArtifact(ctx context.Context, api Core, cfg Config, node Node, machine string) ([]string, string, error) {
	argv := append([]string(nil), node.Command...)
	if len(argv) == 0 || filepath.IsAbs(argv[0]) {
		return argv, "", nil
	}
	if !safeMember(argv[0]) {
		return nil, "", fmt.Errorf("unsafe executable")
	}
	out, e := api.Exec(ctx, machine, []string{"uname", "-sm"})
	if e != nil {
		return nil, "", e
	}
	f := strings.Fields(string(out))
	if len(f) != 2 {
		return nil, "", fmt.Errorf("invalid platform")
	}
	arch := map[string]string{"x86_64": "amd64", "aarch64": "arm64", "arm64": "arm64"}[f[1]]
	a, ok := cfg.Artifacts[strings.ToLower(f[0])+"-"+arch]
	if !ok {
		return nil, "", fmt.Errorf("artifact platform unavailable")
	}
	file := a.File
	if !filepath.IsAbs(file) {
		file = filepath.Join(cfg.Dir, file)
	}
	data, e := os.ReadFile(file)
	if e != nil {
		return nil, "", e
	}
	s := sha256.Sum256(data)
	digest := hex.EncodeToString(s[:])
	if !strings.EqualFold(digest, a.SHA256) {
		return nil, "", fmt.Errorf("artifact SHA256 mismatch")
	}
	var r io.Reader = bytes.NewReader(data)
	if len(data) > 2 && data[0] == 31 && data[1] == 139 {
		g, e := gzip.NewReader(r)
		if e != nil {
			return nil, "", e
		}
		defer g.Close()
		r = g
	}
	// Expand locally so archive links cannot influence remote extraction.
	tr := tar.NewReader(r)
	type member struct {
		name string
		file string
		hash string
		size int64
		mode int64
	}
	spool, e := os.MkdirTemp("", "herdr-box-artifact-")
	if e != nil {
		return nil, "", e
	}
	defer os.RemoveAll(spool)
	var files []member
	seen := map[string]bool{}
	executable := false
	for {
		h, e := tr.Next()
		if e == io.EOF {
			break
		}
		if e != nil {
			return nil, "", e
		}
		if !safeMember(h.Name) {
			return nil, "", fmt.Errorf("unsafe member")
		}
		name := path.Clean(h.Name)
		if name == ".complete" || strings.HasPrefix(name, ".complete/") || seen[name] {
			return nil, "", fmt.Errorf("reserved or duplicate archive path %q", name)
		}
		seen[name] = true
		switch h.Typeflag {
		case tar.TypeDir:
			continue
		case tar.TypeReg, tar.TypeRegA:
		default:
			return nil, "", fmt.Errorf("archive links and special files unsupported")
		}
		local, e := os.CreateTemp(spool, "member-")
		if e != nil {
			return nil, "", e
		}
		hash := sha256.New()
		n, e := io.Copy(io.MultiWriter(local, hash), tr)
		ce := local.Close()
		if e != nil {
			return nil, "", e
		}
		if ce != nil {
			return nil, "", ce
		}
		files = append(files, member{name: name, file: local.Name(), hash: hex.EncodeToString(hash.Sum(nil)), size: n, mode: h.Mode})
		if name == path.Clean(argv[0]) && h.Mode&0111 != 0 {
			executable = true
		}
	}
	if !executable {
		return nil, "", fmt.Errorf("artifact executable missing or not executable: %s", argv[0])
	}
	homeOut, e := api.Exec(ctx, machine, []string{"sh", "-c", `printf '%s' "$HOME"`})
	if e != nil {
		return nil, "", e
	}
	home := string(homeOut)
	if !path.IsAbs(home) || strings.ContainsAny(home, "\n\r") {
		return nil, "", fmt.Errorf("invalid remote HOME")
	}
	base := path.Join(home, ".herdr-box/artifacts", digest)
	if _, e = api.Exec(ctx, machine, []string{"sh", "-c", `test -f "$1/.complete" && test -x "$1/$2"`, "herdr-box", base, argv[0]}); e == nil {
		argv[0] = "./" + argv[0]
		return argv, base, nil
	}
	if _, e = api.Exec(ctx, machine, []string{"mkdir", "-p", path.Dir(base)}); e != nil {
		return nil, "", e
	}
	tmp, e := api.Exec(ctx, machine, []string{"mktemp", "-d", base + ".tmp-XXXXXXXXXX"})
	if e != nil {
		return nil, "", e
	}
	stage := strings.TrimSpace(string(tmp))
	if !strings.HasPrefix(stage, base+".tmp-") || strings.ContainsAny(stage, "\n\r") {
		return nil, "", fmt.Errorf("invalid staging directory")
	}
	defer api.Exec(context.WithoutCancel(ctx), machine, []string{"rm", "-rf", stage})
	for _, m := range files {
		p := stage + "/content/" + m.name
		if _, e = api.Exec(ctx, machine, []string{"mkdir", "-p", path.Dir(p)}); e != nil {
			return nil, "", e
		}
		var chunks []string
		local, e := os.Open(m.file)
		if e != nil {
			return nil, "", e
		}
		for start := int64(0); start < m.size || start == 0; start += 1 << 20 {
			b := make([]byte, 1<<20)
			n, readErr := local.Read(b)
			if readErr != nil && readErr != io.EOF {
				local.Close()
				return nil, "", readErr
			}
			cp := fmt.Sprintf("%s/chunk-%d", stage, len(chunks))
			if e = api.Write(ctx, machine, cp, b[:n]); e != nil {
				return nil, "", e
			}
			chunks = append(chunks, cp)
		}
		local.Close()
		script := "set -eu; dest=$1; hash=$2; mode=$3; shift 3; cat \"$@\" > \"$dest\"; actual=$( (sha256sum \"$dest\" 2>/dev/null || shasum -a 256 \"$dest\") | cut -d ' ' -f 1); [ \"$actual\" = \"$hash\" ]; chmod \"$mode\" \"$dest\""
		args := append([]string{"sh", "-c", script, "herdr-box", p, m.hash, fmt.Sprintf("%o", m.mode&0777)}, chunks...)
		if _, e = api.Exec(ctx, machine, args); e != nil {
			return nil, "", e
		}
	}
	_, e = api.Exec(ctx, machine, []string{"sh", "-c", "set -eu; mkdir -p \"$(dirname \"$2\")\"; touch \"$1/content/.complete\"; if [ ! -d \"$2\" ]; then mv \"$1/content\" \"$2\"; fi", "herdr-box", stage, base})
	if e != nil {
		return nil, "", e
	}
	argv[0] = "./" + argv[0]
	return argv, base, nil
}

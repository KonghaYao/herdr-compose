package box

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestSSHTargetValidation(t *testing.T) {
	for _, s := range []string{"alice@host", "box-a", "ssh://alice@[::1]:2222", "alice@2001:db8::1"} {
		if e := ValidateSSHTarget(s); e != nil {
			t.Errorf("%s: %v", s, e)
		}
	}
	for _, s := range []string{"", "-oProxyCommand=bad", "user@host\nHost evil", "ssh://user:password@host", "ssh://a@host:0", "ssh://a@host/path", "@host", "ssh://@host", "user:password@host", "user@host:22", "user@host:", "ssh://user@host:", "user@*.example", "../host", "user@host/path", "user@host;echo", "user@host\x00", "user@host\x1b", "-user@host", "user@[host]", "user@[::1", "user@::1]", "ssh://user%0Aevil@host"} {
		if ValidateSSHTarget(s) == nil {
			t.Errorf("accepted %q", s)
		}
	}
}
func TestStripSSHBlock(t *testing.T) {
	s := "# herdr-box begin a\nHost a\nHost *\n# herdr-box end a\nInclude custom/*\n"
	got, e := stripSSHBlock(s, "# herdr-box begin a\n", "# herdr-box end a\n")
	if e != nil || got != "Include custom/*\n" {
		t.Fatalf("%q %v", got, e)
	}
}

// Fixture exercises the actual OpenSSH parser; network authentication is stubbed.
func sshFixture(t *testing.T) (string, string) {
	t.Helper()
	real, e := exec.LookPath("ssh")
	if e != nil {
		t.Skip("OpenSSH unavailable")
	}
	home := t.TempDir()
	dir := filepath.Join(home, ".ssh")
	if e = os.MkdirAll(dir, 0700); e != nil {
		t.Fatal(e)
	}
	if e = os.WriteFile(filepath.Join(dir, "config"), nil, 0600); e != nil {
		t.Fatal(e)
	}
	bin := t.TempDir()
	script := "#!/bin/sh\nfor arg do if [ \"$arg\" = '-G' ]; then has_f=0; for a do [ \"$a\" = '-F' ] && has_f=1; done; if [ \"$has_f\" = 0 ]; then set -- -F " + shellSSHQuote(filepath.Join(dir, "config")) + " \"$@\"; fi; exec " + shellSSHQuote(real) + " \"$@\"; fi; done\nexit 0\n"
	if e = os.WriteFile(filepath.Join(bin, "ssh"), []byte(script), 0700); e != nil {
		t.Fatal(e)
	}
	t.Setenv("HOME", home)
	t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))
	return home, dir
}
func TestSetupSSHAliasIdempotence(t *testing.T) {
	_, dir := sshFixture(t)
	key := filepath.Join(dir, "fixture-key")
	c := exec.Command("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", key)
	if out, e := c.CombinedOutput(); e != nil {
		t.Fatalf("key: %s %v", out, e)
	}
	// ssh resolves its real home via passwd, so use a wrapper adding the fixture config.
	config := filepath.Join(dir, "config")
	if e := os.WriteFile(config, []byte("Include "+filepath.Join(dir, "included")+"\n"), 0600); e != nil {
		t.Fatal(e)
	}
	os.WriteFile(filepath.Join(dir, "included"), []byte("Host retained\n HostName retained.example\n"), 0600)
	if e := SetupSSH(context.Background(), "alice@fixture.invalid", "fixture", key, 2222); e != nil {
		t.Fatal(e)
	}
	first, _ := os.ReadFile(config)
	ca := filepath.Join(dir, "fixture-ca")
	if out, e := exec.Command("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", ca).CombinedOutput(); e != nil {
		t.Fatalf("CA: %s %v", out, e)
	}
	if out, e := exec.Command("ssh-keygen", "-q", "-s", ca, "-I", "fixture", "-n", "alice", key+".pub").CombinedOutput(); e != nil {
		t.Fatalf("certificate: %s %v", out, e)
	}
	if e := SetupSSH(context.Background(), "alice@fixture.invalid", "fixture", key, 2222); e != nil {
		t.Fatal(e)
	}
	second, _ := os.ReadFile(config)
	if string(first) != string(second) {
		t.Fatalf("config changed on repeat:\n%s\n%s", first, second)
	}
	if !strings.Contains(string(second), "Include ") {
		t.Fatal("lost include")
	}
	if e := os.WriteFile(filepath.Join(dir, "included"), []byte("Host owned-alias\n IdentityFile /tmp/existing-user-key\n"), 0600); e != nil {
		t.Fatal(e)
	}
	if e := SetupSSH(context.Background(), "alice@fixture.invalid", "owned-alias", key, 2222); e == nil {
		t.Fatal("shadowed identity-only existing alias")
	}
	if e := SetupSSH(context.Background(), "bob@other.invalid", "fixture", key, 2222); e == nil {
		t.Fatal("accepted conflicting alias")
	}
}

func TestSelectedSSHConfigParsesAndExcludesOtherIdentities(t *testing.T) {
	_, dir := sshFixture(t)
	effective, e := sshEffective(context.Background(), "alice@fixture.invalid", "-F", os.DevNull)
	if e != nil {
		t.Fatal(e)
	}
	effective["identityfile"] = "/unrelated/private-key"
	effective["certificatefile"] = "/unrelated/cert"
	path, e := selectedSSHConfig(dir, effective, filepath.Join(dir, "selected"))
	if e != nil {
		t.Fatal(e)
	}
	defer os.Remove(path)
	got, e := sshEffective(context.Background(), "fixture.invalid", "-F", path)
	if e != nil {
		t.Fatal(e)
	}
	if strings.Contains(got["identityfile"], "unrelated") {
		t.Fatal("inherited unrelated identity")
	}
}

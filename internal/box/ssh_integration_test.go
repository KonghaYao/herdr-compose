package box

import (
	"context"
	"fmt"
	"net"
	"os"
	"os/exec"
	"os/user"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestSSHLoopbackIntegration(t *testing.T) {
	if os.Getenv("HERDR_BOX_SSH_INTEGRATION") != "1" {
		t.Skip("set HERDR_BOX_SSH_INTEGRATION=1 to run owned local sshd")
	}
	sshd, e := exec.LookPath("sshd")
	if e != nil {
		t.Fatal(e)
	}
	ssh, e := exec.LookPath("ssh")
	if e != nil {
		t.Fatal(e)
	}
	dir := t.TempDir()
	home := filepath.Join(dir, "home")
	sshdir := filepath.Join(home, ".ssh")
	if e = os.MkdirAll(sshdir, 0700); e != nil {
		t.Fatal(e)
	}
	generate := func(name string) string {
		path := filepath.Join(dir, name)
		if b, e := exec.Command("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", path).CombinedOutput(); e != nil {
			t.Fatalf("keygen: %s %v", b, e)
		}
		return path
	}
	host := generate("host")
	ca := generate("ca")
	key := generate("client")
	pub, _ := os.ReadFile(key + ".pub")
	auth := filepath.Join(dir, "authorized_keys")
	os.WriteFile(auth, pub, 0600)
	l, e := net.Listen("tcp", "127.0.0.1:0")
	if e != nil {
		t.Fatal(e)
	}
	port := l.Addr().(*net.TCPAddr).Port
	l.Close()
	cfg := filepath.Join(dir, "sshd_config")
	os.WriteFile(cfg, []byte(fmt.Sprintf("Port %d\nListenAddress 127.0.0.1\nHostKey %s\nPidFile %s\nAuthorizedKeysFile %s\nStrictModes no\nUsePAM no\nTrustedUserCAKeys %s\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n", port, host, filepath.Join(dir, "sshd.pid"), auth, ca+".pub")), 0600)
	log, e := os.Create(filepath.Join(dir, "sshd.log"))
	if e != nil {
		t.Fatal(e)
	}
	defer log.Close()
	server := exec.Command(sshd, "-D", "-e", "-f", cfg)
	server.Stdout = log
	server.Stderr = log
	if e = server.Start(); e != nil {
		t.Fatal(e)
	}
	defer func() { server.Process.Kill(); server.Wait() }()
	for i := 0; i < 100; i++ {
		c, er := net.DialTimeout("tcp", fmt.Sprintf("127.0.0.1:%d", port), time.Millisecond*100)
		if er == nil {
			c.Close()
			break
		}
		time.Sleep(time.Millisecond * 10)
	}
	hostPub, _ := os.ReadFile(host + ".pub")
	known := filepath.Join(dir, "known_hosts")
	os.WriteFile(known, []byte(fmt.Sprintf("[127.0.0.1]:%d %s", port, hostPub)), 0600)
	config := filepath.Join(sshdir, "config")
	os.WriteFile(config, []byte(fmt.Sprintf("Host *\n IdentityFile %s\n UserKnownHostsFile %s\n StrictHostKeyChecking yes\n ConnectTimeout 2\n", key, known)), 0600)
	bin := filepath.Join(dir, "bin")
	os.Mkdir(bin, 0700)
	script := "#!/bin/sh\nhas_f=0; for a do [ \"$a\" = '-F' ] && has_f=1; done\nif [ \"$has_f\" = 0 ]; then set -- -F " + shellSSHQuote(config) + " \"$@\"; fi\nexec " + shellSSHQuote(ssh) + " \"$@\"\n"
	os.WriteFile(filepath.Join(bin, "ssh"), []byte(script), 0700)
	t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("HOME", home)
	current, e := user.Current()
	if e != nil {
		t.Fatal(e)
	}
	target := fmt.Sprintf("ssh://%s@127.0.0.1:%d", current.Username, port)
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	if e = SetupSSH(ctx, target, "local-fixture", key, 0); e != nil {
		b, _ := os.ReadFile(log.Name())
		t.Fatalf("setup: %v\n%s", e, b)
	}
	for _, dest := range []string{target, "local-fixture"} {
		got, e := PrepareNodeSSH(ctx, "local-fixture", dest)
		if e != nil || got != dest {
			t.Fatalf("prepare %s: %s %v", dest, got, e)
		}
	}
	first, _ := os.ReadFile(config)
	if out, e := exec.Command("ssh-keygen", "-q", "-s", ca, "-I", "owned-loopback", "-n", current.Username, key+".pub").CombinedOutput(); e != nil {
		t.Fatalf("sign: %s %v", out, e)
	}
	if e = os.WriteFile(auth, nil, 0600); e != nil {
		t.Fatal(e)
	}

	if e = SetupSSH(ctx, target, "local-fixture", key, 0); e != nil {
		t.Fatal(e)
	}
	second, _ := os.ReadFile(config)
	if string(first) != string(second) {
		t.Fatal("changed on repeat")
	}
	if !strings.Contains(string(second), "Host local-fixture") {
		t.Fatal("missing alias")
	}
}

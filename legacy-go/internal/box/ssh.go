package box

import (
	"context"
	"fmt"
	"net"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
)

var sshName = regexp.MustCompile(`^[A-Za-z0-9_][A-Za-z0-9_.-]*$`)

func ValidateSSHTarget(target string) error { _, _, _, err := parseSSHTarget(target); return err }
func parseSSHTarget(target string) (string, string, int, error) {
	if target == "" || strings.ContainsAny(target, "\r\n\t ") || strings.HasPrefix(target, "-") {
		return "", "", 0, fmt.Errorf("invalid SSH target %q", target)
	}
	user, host, port := "", target, 0
	if strings.HasPrefix(target, "ssh://") {
		u, e := url.Parse(target)
		if e != nil || u.Hostname() == "" || u.Path != "" || u.RawQuery != "" || u.Fragment != "" {
			return "", "", 0, fmt.Errorf("invalid SSH URL")
		}
		if u.User != nil {
			if _, ok := u.User.Password(); ok {
				return "", "", 0, fmt.Errorf("passwords are not accepted in SSH URLs")
			}
			user = u.User.Username()
			if user == "" {
				return "", "", 0, fmt.Errorf("empty SSH user")
			}
		}
		host = u.Hostname()
		if strings.HasSuffix(u.Host, ":") {
			return "", "", 0, fmt.Errorf("empty SSH port")
		}
		if u.Port() != "" {
			port, e = strconv.Atoi(u.Port())
			if e != nil || port < 1 || port > 65535 {
				return "", "", 0, fmt.Errorf("invalid SSH port")
			}
		}
	} else if i := strings.LastIndex(target, "@"); i >= 0 {
		user, host = target[:i], target[i+1:]
		if user == "" {
			return "", "", 0, fmt.Errorf("empty SSH user")
		}
	}
	if strings.HasPrefix(host, "[") || strings.HasSuffix(host, "]") {
		if !strings.HasPrefix(host, "[") || !strings.HasSuffix(host, "]") {
			return "", "", 0, fmt.Errorf("invalid IPv6 brackets")
		}
		host = host[1 : len(host)-1]
		if net.ParseIP(host) == nil {
			return "", "", 0, fmt.Errorf("invalid IPv6 address")
		}
	}
	if user != "" && !sshName.MatchString(user) {
		return "", "", 0, fmt.Errorf("invalid SSH user")
	}
	if host == "" || (net.ParseIP(host) == nil && !sshName.MatchString(host)) {
		return "", "", 0, fmt.Errorf("invalid SSH host")
	}
	return user, host, port, nil
}
func sshEffective(ctx context.Context, target string, extra ...string) (map[string]string, error) {
	args := append([]string{"-G"}, extra...)
	args = append(args, "--", target)
	out, e := exec.CommandContext(ctx, "ssh", args...).Output()
	if e != nil {
		return nil, fmt.Errorf("resolve SSH target %s: %w", target, e)
	}
	m := map[string]string{}
	for _, line := range strings.Split(string(out), "\n") {
		f := strings.Fields(line)
		if len(f) > 1 {
			if _, ok := m[f[0]]; !ok {
				m[f[0]] = strings.Join(f[1:], " ")
			}
		}
	}
	return m, nil
}
func sameSSH(a, b map[string]string) bool {
	return strings.EqualFold(a["hostname"], b["hostname"]) && a["user"] == b["user"] && a["port"] == b["port"]
}
func SSHTargetEquivalent(ctx context.Context, a, b string) (bool, error) {
	if e := ValidateSSHTarget(a); e != nil {
		return false, e
	}
	if e := ValidateSSHTarget(b); e != nil {
		return false, e
	}
	x, e := sshEffective(ctx, a)
	if e != nil {
		return false, e
	}
	y, e := sshEffective(ctx, b)
	return sameSSH(x, y), e
}
func sshRun(ctx context.Context, args []string) error {
	c := exec.CommandContext(ctx, "ssh", args...)
	c.Stdin = os.Stdin
	c.Stdout = os.Stdout
	c.Stderr = os.Stderr
	return c.Run()
}
func publicArgs(key string) []string {
	return []string{"-o", "BatchMode=yes", "-o", "PreferredAuthentications=publickey", "-o", "PasswordAuthentication=no", "-o", "KbdInteractiveAuthentication=no", "-o", "ControlMaster=no", "-o", "ControlPath=none", "-o", "IdentitiesOnly=yes", "-i", key}
}
func shellSSHQuote(s string) string { return "'" + strings.ReplaceAll(s, "'", "'\"'\"'") + "'" }

// SetupSSH installs only a public key, then commits a verified standard OpenSSH alias.
func SetupSSH(ctx context.Context, target, alias, key string, port int) error {
	_, _, urlPort, e := parseSSHTarget(target)
	if e != nil {
		return e
	}
	if port < 0 || port > 65535 {
		return fmt.Errorf("invalid SSH port")
	}
	if port == 0 {
		port = urlPort
	}
	opts := []string{}
	if port != 0 {
		opts = append(opts, "-p", strconv.Itoa(port))
	}
	effective, e := sshEffective(ctx, target, opts...)
	if e != nil {
		return e
	}
	if alias == "" {
		alias = effective["user"]
	}
	if !sshName.MatchString(alias) {
		return fmt.Errorf("invalid SSH alias %q", alias)
	}
	existing, e := sshEffective(ctx, alias)
	if e != nil {
		return e
	}
	baseline, e := sshEffective(ctx, alias, "-F", os.DevNull)
	if e != nil {
		return e
	}
	configuredAlias := !sameSSH(existing, baseline)
	if !configuredAlias && !sameSSH(existing, effective) {
		configuredAlias, e = sshExplicitAlias(ctx, alias)
		if e != nil {
			return e
		}
	}
	if configuredAlias && !sameSSH(existing, effective) {
		return fmt.Errorf("SSH alias %s already points to another destination; choose a new alias", alias)
	}
	home, e := os.UserHomeDir()
	if e != nil {
		return e
	}
	dir := filepath.Join(home, ".ssh")
	if e = os.MkdirAll(dir, 0700); e != nil {
		return e
	}
	config := filepath.Join(dir, "config")
	old, e := os.ReadFile(config)
	if e != nil && !os.IsNotExist(e) {
		return e
	}
	if key == "" {
		key = "id_ed25519_" + alias
	}
	if strings.HasPrefix(key, "~/") {
		key = filepath.Join(home, key[2:])
	}
	if !filepath.IsAbs(key) {
		key = filepath.Join(dir, key)
	}
	if strings.ContainsAny(key, "\r\n\"%") {
		return fmt.Errorf("unsupported key path")
	}
	if _, e = os.Stat(key); os.IsNotExist(e) {
		c := exec.CommandContext(ctx, "ssh-keygen", "-t", "ed25519", "-f", key, "-N", "", "-C", alias)
		c.Stdin = os.Stdin
		c.Stdout = os.Stdout
		c.Stderr = os.Stderr
		if e = c.Run(); e != nil {
			return e
		}
	} else if e != nil {
		return e
	}
	verifyFile, e := selectedSSHConfig(dir, effective, key)
	if e != nil {
		return e
	}
	defer os.Remove(verifyFile)
	direct := append(publicArgs(key), "-F", verifyFile)
	direct = append(direct, opts...)
	direct = append(direct, "--", target, "true")
	if e = sshRun(ctx, direct); e != nil {
		// Derive from the private key rather than trusting a possibly stale .pub file.
		c := exec.CommandContext(ctx, "ssh-keygen", "-y", "-f", key)
		c.Stdin = os.Stdin
		c.Stderr = os.Stderr
		pub, e := c.Output()
		if e != nil {
			return fmt.Errorf("read selected public key: %w", e)
		}
		fields := strings.Fields(string(pub))
		if len(fields) < 2 {
			return fmt.Errorf("invalid public key")
		}
		pubkey := fields[0] + " " + fields[1]

		// SSH itself owns terminal password/agent interaction and host-key checking.
		install := `umask 077; mkdir -p "$HOME/.ssh" && touch "$HOME/.ssh/authorized_keys" && chmod 700 "$HOME/.ssh" && chmod 600 "$HOME/.ssh/authorized_keys" && if ! awk -v t=` + shellSSHQuote(fields[0]) + ` -v b=` + shellSSHQuote(fields[1]) + ` 'function tokens(s,a, i,c,q,esc,n,w) { n=0; w=""; q=0; esc=0; for(i=1;i<=length(s);i++){ c=substr(s,i,1); if(esc){w=w c;esc=0;continue} if(c=="\\"){w=w c;esc=1;continue} if(c=="\""){q=!q;w=w c;continue} if(c ~ /[ \t]/ && !q){if(w!=""){a[++n]=w;w=""}}else{w=w c} } if(w!="")a[++n]=w; return n } {n=tokens($0,a);for(i=1;i<n;i++)if(a[i]==t && a[i+1]==b)found=1} END {exit !found}' "$HOME/.ssh/authorized_keys"; then printf '\n%s\n' ` + shellSSHQuote(pubkey) + ` >> "$HOME/.ssh/authorized_keys"; fi`
		args := append([]string{"-o", "ControlMaster=no", "-o", "ControlPath=none", "-i", key}, opts...)
		args = append(args, "--", target, install)
		if e = sshRun(ctx, args); e != nil {
			return fmt.Errorf("install SSH public key: %w", e)
		}
		if e = sshRun(ctx, direct); e != nil {
			return fmt.Errorf("selected public key authentication failed: %w", e)
		}
	}
	begin := "# herdr-box begin " + alias + "\n"
	end := "# herdr-box end " + alias + "\n"
	rest, e := stripSSHBlock(string(old), begin, end)
	if e != nil {
		return e
	}
	block := begin + "Host " + alias + "\n    HostName " + effective["hostname"] + "\n    User " + effective["user"] + "\n    Port " + effective["port"] + "\n    IdentityFile \"" + key + "\"\n    IdentitiesOnly yes\n" + "Host *\n" + end
	next := []byte(block + rest)
	f, e := os.CreateTemp(dir, ".herdr-box-*")
	if e != nil {
		return e
	}
	tmp := f.Name()
	defer os.Remove(tmp)
	if e = f.Chmod(0600); e == nil {
		_, e = f.Write(next)
	}
	closeErr := f.Close()
	if e != nil {
		return e
	}
	if closeErr != nil {
		return closeErr
	}
	check, e := sshEffective(ctx, alias, "-F", tmp)
	if e != nil {
		return e
	}
	if !sameSSH(check, effective) {
		return fmt.Errorf("candidate SSH alias resolves to a different destination")
	}
	test := append(publicArgs(key), "-F", tmp, "--", alias, "true")
	if e = sshRun(ctx, test); e != nil {
		return fmt.Errorf("verify SSH alias: %w", e)
	}
	// Refuse to overwrite a concurrent edit.
	current, readErr := os.ReadFile(config)
	if readErr != nil && !os.IsNotExist(readErr) {
		return readErr
	}
	if string(current) != string(old) {
		return fmt.Errorf("SSH config changed during setup; retry")
	}
	if e = os.Rename(tmp, config); e != nil {
		return e
	}
	final := append(publicArgs(key), "--", alias, "true")
	if e = sshRun(ctx, final); e != nil {
		now, _ := os.ReadFile(config)
		if string(now) == string(next) {
			_ = atomicSSHConfig(config, old)
		}
		return fmt.Errorf("verify committed SSH alias: %w", e)
	}
	return nil
}
func stripSSHBlock(s, begin, end string) (string, error) {
	i := strings.Index(s, begin)
	if i < 0 {
		return s, nil
	}
	j := strings.Index(s[i+len(begin):], end)
	if j < 0 {
		return "", fmt.Errorf("incomplete managed SSH configuration")
	}
	return s[:i] + s[i+len(begin)+j+len(end):], nil
}
func atomicSSHConfig(path string, data []byte) error {
	f, e := os.CreateTemp(filepath.Dir(path), ".herdr-box-rollback-*")
	if e != nil {
		return e
	}
	defer os.Remove(f.Name())
	if _, e = f.Write(data); e != nil {
		f.Close()
		return e
	}
	if e = f.Close(); e != nil {
		return e
	}
	return os.Rename(f.Name(), path)
}
func PrepareNodeSSH(ctx context.Context, alias, target string) (string, error) {
	if target == "" {
		target = alias
	}
	if e := ValidateSSHTarget(target); e != nil {
		return "", e
	}
	args := []string{"-o", "BatchMode=yes", "-o", "PreferredAuthentications=publickey", "-o", "ControlMaster=no", "-o", "ControlPath=none", "--", target, "true"}
	if sshRun(ctx, args) == nil {
		return target, nil
	}
	if e := SetupSSH(ctx, target, alias, "", 0); e != nil {
		return "", e
	}
	return alias, nil
}

// An explicit snapshot prevents IdentityFile entries in Includes from making a
// selected-key verification accidentally succeed with a different configured key.
func selectedSSHConfig(dir string, effective map[string]string, key string) (string, error) {
	f, e := os.CreateTemp(dir, ".herdr-box-key-check-*")
	if e != nil {
		return "", e
	}
	ok := false
	defer func() {
		f.Close()
		if !ok {
			os.Remove(f.Name())
		}
	}()
	keys := make([]string, 0, len(effective))
	for k := range effective {
		if k != "host" && k != "identityfile" && k != "certificatefile" {
			keys = append(keys, k)
		}
	}
	sort.Strings(keys)
	for _, k := range keys {
		if _, e = fmt.Fprintf(f, "%s %s\n", k, effective[k]); e != nil {
			return "", e
		}
	}
	// OpenSSH automatically loads the certificate corresponding to this key.
	if _, e = fmt.Fprintf(f, "IdentityFile \"%s\"\n", key); e != nil {
		return "", e
	}
	if e = f.Close(); e != nil {
		return "", e
	}
	ok = true
	return f.Name(), nil
}

// OpenSSH reports the actual matching Host token after processing Includes. An
// explicit identity-only Host entry still owns its DNS destination and must not
// silently be repurposed merely because HostName/User/Port equal defaults.
func sshExplicitAlias(ctx context.Context, alias string) (bool, error) {
	out, e := exec.CommandContext(ctx, "ssh", "-G", "-v", "--", alias).CombinedOutput()
	if e != nil {
		return false, fmt.Errorf("inspect SSH alias: %w", e)
	}
	for _, line := range strings.Split(string(out), "\n") {
		if strings.HasSuffix(strings.TrimSpace(line), "Applying options for "+alias) {
			return true, nil
		}
	}
	return false, nil
}

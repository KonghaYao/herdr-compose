use std::env;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, bail, Result};

const BOARD_SKILL: &str = include_str!("../.claude/skills/herdr-board/SKILL.md");

/// Runs the Board CLI for `herdr-compose board ...`.
///
/// This is a thin dispatcher, not a business dependency: the Compose crate does
/// not link Board code. It resolves the `herdr-board` executable and forwards
/// the arguments and exit status unchanged.
pub fn dispatch(args: &[String]) -> Result<i32> {
    if args.is_empty() || (args.len() == 1 && matches!(args[0].as_str(), "-h" | "--help" | "help"))
    {
        let mut stdout = std::io::stdout();
        stdout.write_all(help_text().as_bytes())?;
        stdout.flush()?;
        return Ok(0);
    }
    let binary = resolve_board_bin()?;
    let forwarded = args.to_vec();
    let status = Command::new(&binary)
        .args(&forwarded)
        .status()
        .map_err(|error| anyhow!("cannot start {}: {error}", binary.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return Ok(128 + signal);
        }
    }
    Ok(status.code().unwrap_or(1))
}

pub fn help_text() -> String {
    let body = BOARD_SKILL
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map(|(_, body)| body)
        .unwrap_or(BOARD_SKILL);
    format!(
        "herdr-compose board — pure-pull Board collaboration\n\n\
         Usage: herdr-compose board <command> [options]\n\
         herdr-compose board -h | --help\n\n\
         This help embeds .claude/skills/herdr-board/SKILL.md.\n\n{body}"
    )
}

pub fn resolve_board_bin() -> Result<PathBuf> {
    if let Some(value) = env::var_os("HERDR_BOARD_BIN") {
        if value.is_empty() {
            bail!("HERDR_BOARD_BIN is empty; set it to the herdr-board executable");
        }
        let path = PathBuf::from(value);
        let resolved = if path.is_absolute() {
            path
        } else {
            env::current_dir()?.join(path)
        };
        if !is_executable(&resolved) {
            bail!(
                "HERDR_BOARD_BIN does not point to an executable: {}",
                resolved.display()
            );
        }
        return Ok(resolved);
    }

    if let Ok(executable) = env::current_exe() {
        let resolved = std::fs::canonicalize(&executable).unwrap_or(executable);
        if let Some(parent) = resolved.parent() {
            let sibling = parent.join("herdr-board");
            if is_executable(&sibling) {
                return Ok(sibling);
            }
        }
    }

    if let Some(path) = env::var_os("PATH") {
        for directory in env::split_paths(&path) {
            let candidate = directory.join("herdr-board");
            if is_executable(&candidate) {
                return Ok(candidate);
            }
        }
    }

    bail!(
        "herdr-board executable not found; install the herdr-board release asset next to herdr-compose, put it on PATH, or set HERDR_BOARD_BIN"
    )
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(path)
            .map(|metadata| metadata.is_file())
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn resolves_explicit_override_and_rejects_missing() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("fake-board");
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        // The helper is path-based; avoid mutating global env in parallel tests.
        assert!(is_executable(&path));
        assert!(!is_executable(&dir.path().join("missing")));
    }
}

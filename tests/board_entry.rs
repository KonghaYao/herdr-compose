use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

fn fake_board(dir: &tempfile::TempDir, status: i32) -> PathBuf {
    let path = dir.path().join("herdr-board");
    std::fs::write(
        &path,
        format!("#!/bin/sh\nprintf 'BOARD:%s\\n' \"$*\"\nexit {status}\n"),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[test]
fn board_subcommand_forwards_arguments_and_exit_status() {
    let dir = tempfile::TempDir::new().unwrap();
    let board = fake_board(&dir, 7);
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-compose"))
        .args([
            "board",
            "next",
            "--json",
            "-f",
            "/abs/herdr-board.yml",
            "--agent",
            "scout",
        ])
        .env("HERDR_BOARD_BIN", &board)
        .env_remove("HERDR_COMPOSE_FILE")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "BOARD:next --json -f /abs/herdr-board.yml --agent scout\n"
    );
}

#[test]
fn bare_board_shows_embedded_skill_help_without_a_board_binary() {
    for args in [vec!["board"], vec!["board", "-h"], vec!["board", "--help"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_herdr-compose"))
            .args(&args)
            .env("HERDR_BOARD_BIN", "/nonexistent/herdr-board")
            .env_remove("HERDR_COMPOSE_FILE")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("herdr-compose board"), "{stdout}");
        assert!(stdout.contains("Hard rule"), "{stdout}");
        assert!(stdout.contains("SKILL.md"), "{stdout}");
    }
}

#[test]
fn missing_board_binary_is_actionable() {
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-compose"))
        .args(["board", "next"])
        .env("HERDR_BOARD_BIN", "/nonexistent/herdr-board")
        .env_remove("HERDR_COMPOSE_FILE")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("HERDR_BOARD_BIN"), "{stderr}");
}

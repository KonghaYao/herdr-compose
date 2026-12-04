use std::process::Command;

#[test]
fn board_help_shows_embedded_skill() {
    for args in [vec!["board"], vec!["board", "-h"], vec!["board", "--help"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_herdr-compose"))
            .args(&args)
            .env_remove("HERDR_COMPOSE_FILE")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("herdr-compose board"), "{stdout}");
        assert!(
            stdout.contains("Board is linked into herdr-compose"),
            "{stdout}"
        );
        assert!(stdout.contains("Hard rule"), "{stdout}");
        assert!(stdout.contains("SKILL.md"), "{stdout}");
    }
}

#[test]
fn board_version_uses_merged_program_name() {
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-compose"))
        .args(["board", "version"])
        .env_remove("HERDR_COMPOSE_FILE")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        format!("herdr-compose board {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn board_subcommand_help_is_forwarded_in_process() {
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-compose"))
        .args(["board", "next", "--help"])
        .env_remove("HERDR_COMPOSE_FILE")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("herdr-compose board next"), "{stdout}");
    assert!(stdout.contains("--wait"), "{stdout}");
}

#[test]
fn board_flags_after_board_are_board_flags() {
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-compose"))
        .args([
            "board",
            "-f",
            "/nonexistent/herdr-board.yml",
            "--agent",
            "scout",
            "whoami",
            "--json",
        ])
        .env_remove("HERDR_COMPOSE_FILE")
        .env_remove("HERDR_BOARD_FILE")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("\"ok\":false"), "{stdout}");
    assert!(stdout.contains("config_error"), "{stdout}");
}

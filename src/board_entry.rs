use std::ffi::OsString;
use std::io::{self, Write};

const BOARD_SKILL: &str = include_str!("../.claude/skills/herdr-board/SKILL.md");

/// Runs the Board CLI for `herdr-compose board ...`.
///
/// Board is linked as a library here; this is the authoritative one-way
/// dependency Compose -> Board. Board never depends on Compose.
pub fn run(args: &[String]) -> u8 {
    if args.is_empty() || (args.len() == 1 && matches!(args[0].as_str(), "-h" | "--help" | "help"))
    {
        let mut stdout = io::stdout();
        if stdout.write_all(help_text().as_bytes()).is_err() || stdout.flush().is_err() {
            return 1;
        }
        return 0;
    }
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(OsString::from("herdr-compose board"));
    argv.extend(args.iter().map(OsString::from));
    herdr_board::cli::run_from_as(
        "herdr-compose board",
        argv,
        &mut io::stdout(),
        &mut io::stderr(),
    )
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
         Board is linked into herdr-compose. This help embeds\n\
         .claude/skills/herdr-board/SKILL.md.\n\n{body}"
    )
}

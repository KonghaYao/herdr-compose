use std::env;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Result};
use herdr_compose::artifact::ArtifactStager;
use herdr_compose::config::read_config;
use herdr_compose::core::{resolve_hc, HcCore};
use herdr_compose::desktop::TitleQueue;
use herdr_compose::lock::lock_mutations;
use herdr_compose::ssh::{self, NodeSsh};
use herdr_compose::tunnel::{self, ForwardPublisher};
use herdr_compose::types::{Config, Core, Instance, Runtime};
use herdr_compose::VERSION;

const HELP: &str = "herdr-compose — manage native services across Herdr machines

  herdr-compose up                     Read ./herdr-compose.yml and start or reattach
  herdr-compose down                   Stop the current project's services and forwards
  herdr-compose ps [--json]            Show the project's service terminals and local ports
  herdr-compose ssh user@host --alias box-a [-p PORT] [-k KEY]
                                   Set up ordinary SSH login independently
  herdr-compose node list [--json]      Show machines registered with Herdr
  herdr-compose start                  Run the local Compose supervisor in the foreground
  herdr-compose board <command>        Run herdr-board (next, claim, run, accept, ...)
                                       (HERDR_BOARD_BIN selects the executable)
  herdr-compose version                Print version

  -f, --file FILE                      Use FILE instead of ./herdr-compose.yml
                                       (HERDR_COMPOSE_FILE also sets the default)

\"service start\", \"service stop\" and \"service list\" also work.
";

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("board") {
        match herdr_compose::board_entry::dispatch(&args[1..]) {
            Ok(code) => std::process::exit(code),
            Err(error) => {
                let _ = writeln!(io::stderr(), "herdr-compose board: {error}");
                std::process::exit(1);
            }
        }
    }
    let mut stdout = io::stdout();
    if let Err(error) = run(args, &mut stdout).await {
        let _ = writeln!(io::stderr(), "herdr-compose: {error}");
        std::process::exit(1);
    }
}

async fn run(args: Vec<String>, out: &mut dyn Write) -> Result<()> {
    let (manifest, mut args) = extract_file_arg(args)?;
    if args.is_empty() {
        args.push("start".to_string());
    }
    let original = args[0].clone();
    let mut command = original.clone();
    let mut rest = args[1..].to_vec();
    match original.as_str() {
        "help" | "-h" | "--help" => {
            out.write_all(HELP.as_bytes())?;
            return Ok(());
        }
        "version" | "--version" | "-v" => {
            writeln!(out, "herdr-compose {VERSION}")?;
            return Ok(());
        }
        "ssh" => {
            ssh_command(&rest, out).await?;
            return Ok(());
        }
        "start" | "_serve" => {
            if !rest.is_empty() {
                bail!("{original} takes no arguments");
            }
            return tunnel::run_supervisor().await;
        }
        "service" => {
            if rest.is_empty() {
                bail!("use service start, stop or list");
            }
            command = match rest[0].as_str() {
                "start" => "up".to_string(),
                "stop" => "down".to_string(),
                "list" => "ps".to_string(),
                other => bail!("unknown service command {other:?}"),
            };
            rest = rest[1..].to_vec();
        }
        "node" => {
            if rest.first().map(String::as_str) != Some("list") {
                bail!("use node list to inspect the machines declared in herdr-compose.yml");
            }
            command = "machines".to_string();
            rest = rest[1..].to_vec();
        }
        "up" | "down" | "ps" => {}
        other => bail!("unknown command {other:?} (see herdr-compose --help)"),
    }

    let as_json =
        matches!(command.as_str(), "ps" | "machines") && rest.len() == 1 && rest[0] == "--json";
    if !rest.is_empty() && !as_json {
        bail!("unexpected arguments: {}", rest.join(" "));
    }

    let cfg = if command == "machines" {
        Config::default()
    } else {
        read_config(Path::new(&manifest))?
    };
    let hc = resolve_hc()?;
    let core = Arc::new(HcCore::new(hc.clone()));
    if command == "machines" {
        let mut machines = core.machines().await?;
        machines.sort_by(|left, right| left.name.cmp(&right.name));
        if as_json {
            writeln!(out, "{}", serde_json::to_string(&machines)?)?;
            return Ok(());
        }
        let rows: Vec<Vec<String>> = machines
            .iter()
            .map(|machine| {
                vec![
                    machine.name.clone(),
                    machine.state.clone(),
                    machine.target.clone(),
                ]
            })
            .collect();
        out.write_all(render_table(&["NODE", "STATE", "SSH"], &rows).as_bytes())?;
        return Ok(());
    }

    let runtime = Runtime {
        core,
        hc_path: hc,
        prepare_ssh: Some(Arc::new(NodeSsh)),
        stage: Some(Arc::new(ArtifactStager)),
        publish: Some(Arc::new(ForwardPublisher)),
        titles: Some(Arc::new(TitleQueue)),
    };
    let _lock = if matches!(command.as_str(), "up" | "down") {
        Some(lock_mutations().await?)
    } else {
        None
    };
    let rows = match command.as_str() {
        "up" => runtime.up(&cfg).await?,
        "ps" => runtime.list(&cfg).await?,
        "down" => {
            runtime.down(&cfg).await?;
            if cfg.name.is_empty() {
                writeln!(out, "Machine registrations retained.")?;
            } else {
                writeln!(out, "Stopped {}", cfg.name)?;
            }
            return Ok(());
        }
        _ => unreachable!("command validated"),
    };

    if as_json {
        writeln!(out, "{}", serde_json::to_string(&rows)?)?;
        return Ok(());
    }
    if rows.is_empty() && command == "up" {
        writeln!(out, "{} machine(s) registered.", cfg.nodes.len())?;
        return Ok(());
    }
    let table = render_instances(&rows);
    out.write_all(table.as_bytes())?;
    Ok(())
}

async fn ssh_command(args: &[String], out: &mut dyn Write) -> Result<()> {
    let mut target = String::new();
    let mut alias = String::new();
    let mut key = String::new();
    let mut port = 0i32;
    let mut index = 0usize;
    while index < args.len() {
        let argument = &args[index];
        if argument == "-h" || argument == "--help" {
            writeln!(
                out,
                "herdr-compose ssh user@host [--alias name] [-p port] [-k path]"
            )?;
            return Ok(());
        }
        if !argument.starts_with('-') {
            if !target.is_empty() {
                bail!("SSH setup accepts one target");
            }
            target = argument.clone();
            index += 1;
            continue;
        }
        let (flag, explicit) = match argument.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_string())),
            None => (argument.as_str(), None),
        };
        match flag {
            "-a" | "--alias" | "-p" | "--port" | "-k" | "--key" => {}
            _ => bail!("unknown SSH option {flag}"),
        }
        let value = match explicit {
            Some(value) => value,
            None => {
                index += 1;
                if index == args.len() {
                    bail!("missing value for {flag}");
                }
                args[index].clone()
            }
        };
        match flag {
            "-a" | "--alias" => alias = value,
            "-k" | "--key" => key = value,
            "-p" | "--port" => {
                let parsed = value
                    .parse::<i32>()
                    .map_err(|_| anyhow::anyhow!("invalid SSH port {value:?}"))?;
                if !(1..=65535).contains(&parsed) {
                    bail!("invalid SSH port {value:?}");
                }
                port = parsed;
            }
            _ => unreachable!("validated option"),
        }
        index += 1;
    }
    if target.is_empty() {
        bail!(
            "supply an SSH target, for example herdr-compose ssh kk@node-a.example --alias box-a"
        );
    }
    ssh::setup_ssh(&target, &alias, &key, port).await?;
    if alias.is_empty() {
        writeln!(out, "SSH alias ready.")?;
    } else {
        writeln!(out, "SSH ready: ssh {alias}")?;
    }
    Ok(())
}

/// Pull the global manifest option out of the argument list so it can appear
/// before or after the command, like `docker compose -f`.
fn extract_file_arg(args: Vec<String>) -> Result<(String, Vec<String>)> {
    let mut manifest =
        env::var("HERDR_COMPOSE_FILE").unwrap_or_else(|_| "herdr-compose.yml".to_string());
    let mut rest = Vec::with_capacity(args.len());
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "-f" || arg == "--file" {
            index += 1;
            if index >= args.len() {
                bail!("missing value for {arg}");
            }
            manifest = args[index].clone();
        } else if let Some(value) = arg.strip_prefix("--file=") {
            if value.is_empty() {
                bail!("missing value for --file");
            }
            manifest = value.to_string();
        } else if let Some(value) = arg.strip_prefix("-f=") {
            if value.is_empty() {
                bail!("missing value for -f");
            }
            manifest = value.to_string();
        } else {
            rest.push(arg.clone());
        }
        index += 1;
    }
    Ok((manifest, rest))
}

fn render_instances(rows: &[Instance]) -> String {
    let table_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            let slot = if row.slot > 0 {
                format!("{:02}", row.slot)
            } else {
                "-".to_string()
            };
            let ports = row
                .ports
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(|port| format!("127.0.0.1:{} -> :{}", port.local, port.remote))
                .collect::<Vec<_>>()
                .join(", ");
            vec![
                slot,
                row.node.clone(),
                row.state.clone(),
                row.terminal.clone(),
                ports,
            ]
        })
        .collect();
    render_table(
        &["TAB", "NODE", "STATE", "TERMINAL", "LOCAL -> REMOTE"],
        &table_rows,
    )
}

/// Replicates tabwriter.NewWriter(..., minwidth=0, tabwidth=4, padding=2).
fn render_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|header| header.chars().count())
        .collect();
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            if index < widths.len() {
                widths[index] = widths[index].max(cell.chars().count());
            }
        }
    }
    let mut output = String::new();
    let render = |cells: &[String], output: &mut String| {
        for (index, cell) in cells.iter().enumerate() {
            if index + 1 == cells.len() {
                output.push_str(cell);
            } else {
                let width = widths.get(index).copied().unwrap_or(0) + 2;
                output.push_str(cell);
                for _ in cell.chars().count()..width {
                    output.push(' ');
                }
            }
        }
        output.push('\n');
    };
    let header_cells: Vec<String> = headers.iter().map(|header| header.to_string()).collect();
    render(&header_cells, &mut output);
    for row in rows {
        render(row, &mut output);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use herdr_compose::types::Machine;

    #[test]
    fn manifest_flag_is_global() {
        assert_eq!(
            extract_file_arg(vec![
                "up".to_string(),
                "-f".to_string(),
                "/tmp/demo.yml".to_string(),
            ])
            .unwrap(),
            ("/tmp/demo.yml".to_string(), vec!["up".to_string()])
        );
        assert_eq!(
            extract_file_arg(vec!["--file=/tmp/demo.yml".to_string(), "ps".to_string(),]).unwrap(),
            ("/tmp/demo.yml".to_string(), vec!["ps".to_string()])
        );
        assert!(extract_file_arg(vec!["-f".to_string()]).is_err());
    }

    #[test]
    fn table_matches_go_tabwriter() {
        let rows = vec![
            Instance {
                slot: 1,
                node: "box-a".to_string(),
                state: "live".to_string(),
                terminal: "box-a/t1".to_string(),
                ports: Some(vec![herdr_compose::types::Port::new(18081, 8081)]),
            },
            Instance {
                slot: 2,
                node: "box-b".to_string(),
                state: "live".to_string(),
                terminal: "box-b/t3".to_string(),
                ports: Some(vec![herdr_compose::types::Port::new(18082, 8081)]),
            },
        ];
        assert_eq!(
            render_instances(&rows),
            "TAB  NODE   STATE  TERMINAL  LOCAL -> REMOTE\n\
             01   box-a  live   box-a/t1  127.0.0.1:18081 -> :8081\n\
             02   box-b  live   box-b/t3  127.0.0.1:18082 -> :8081\n"
        );
    }

    #[test]
    fn machine_table_matches_go_tabwriter() {
        let machines = [
            Machine {
                name: "box-a".to_string(),
                state: "connected".to_string(),
                target: "fixture@box-a".to_string(),
                ..Machine::default()
            },
            Machine {
                name: "box-b".to_string(),
                state: "connected".to_string(),
                target: "fixture@box-b".to_string(),
                ..Machine::default()
            },
        ];
        let rows: Vec<Vec<String>> = machines
            .iter()
            .map(|machine| {
                vec![
                    machine.name.clone(),
                    machine.state.clone(),
                    machine.target.clone(),
                ]
            })
            .collect();
        assert_eq!(
            render_table(&["NODE", "STATE", "SSH"], &rows),
            "NODE   STATE      SSH\n\
             box-a  connected  fixture@box-a\n\
             box-b  connected  fixture@box-b\n"
        );
    }

    #[tokio::test]
    async fn ssh_help_is_local() {
        let mut output = Vec::new();
        run(vec!["ssh".to_string(), "--help".to_string()], &mut output)
            .await
            .unwrap();
        assert_eq!(
            output,
            b"herdr-compose ssh user@host [--alias name] [-p port] [-k path]\n"
        );
    }

    #[tokio::test]
    async fn version_help_and_errors() {
        let mut output = Vec::new();
        run(vec!["version".to_string()], &mut output).await.unwrap();
        assert_eq!(output, format!("herdr-compose {VERSION}\n").into_bytes());

        let mut output = Vec::new();
        run(vec!["--help".to_string()], &mut output).await.unwrap();
        assert!(String::from_utf8(output)
            .unwrap()
            .starts_with("herdr-compose — manage native services"));

        for (args, expected) in [
            (vec!["bogus"], "unknown command \"bogus\""),
            (vec!["start", "extra"], "start takes no arguments"),
            (vec!["_serve", "extra"], "_serve takes no arguments"),
            (vec!["service"], "use service start, stop or list"),
            (
                vec!["service", "bogus"],
                "unknown service command \"bogus\"",
            ),
            (vec!["node"], "use node list"),
            (vec!["ps", "extra"], "unexpected arguments: extra"),
            (vec!["ssh"], "supply an SSH target"),
            (vec!["ssh", "one", "two"], "SSH setup accepts one target"),
            (vec!["ssh", "-x", "host"], "unknown SSH option -x"),
            (vec!["ssh", "-p"], "missing value for -p"),
            (vec!["ssh", "-p", "nope", "host"], "invalid SSH port"),
        ] {
            let mut output = Vec::new();
            let error = run(
                args.iter().map(|arg| arg.to_string()).collect(),
                &mut output,
            )
            .await
            .unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "{error} does not contain {expected}"
            );
        }
    }
}

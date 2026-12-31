// SPDX-License-Identifier: GPL-3.0-or-later
mod backend;
mod cli;
mod commands;
mod confine;
#[cfg(test)]
mod fake;
mod mcp;
mod ops;
mod view;

use borealis_core::Error;
use clap::Parser;
use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().collect();
    let cli = match cli::Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(e) => return ExitCode::from(usage(&e, wants_json(&args))),
    };
    let backend = backend::RealBackend::new(borealis_native::Options {
        device: cli.global.device,
        locale: cli.global.locale,
        extra_locales: cli.global.extra_locales,
        cache_dir: cli.global.cache_dir.or_else(default_cache_dir),
    });
    ExitCode::from(match cli.command {
        cli::Command::Mcp {
            download_dir,
            allow_adb,
            allow_install,
        } => {
            let config = mcp::Config {
                download_dir,
                allow_adb,
                allow_install,
                ..mcp::Config::default()
            };
            let _ = writeln!(
                io::stderr(),
                "borealis {}: MCP server on stdio, downloads go to {}, adb tools {}, installs {}",
                env!("CARGO_PKG_VERSION"),
                config.download_dir.display(),
                if allow_adb { "on" } else { "off" },
                if allow_install { "on" } else { "off" },
            );
            match mcp::serve(
                io::stdin().lock(),
                Box::new(io::stdout()),
                Arc::new(backend),
                config,
            ) {
                Ok(()) => commands::OK,
                Err(e) => commands::fail(&Error::Io(e), false, &mut io::sink(), &mut io::stderr()),
            }
        }
        command => {
            let tty = io::stderr().is_terminal();
            commands::run(
                &command,
                cli.global.json,
                &backend,
                &mut commands::Console {
                    out: &mut io::stdout().lock(),
                    err: &mut io::stderr(),
                    input: &mut io::stdin().lock(),
                    interactive: tty && io::stdin().is_terminal(),
                    live: tty,
                },
            )
        }
    })
}

/// `--help` and `--version` land here too and go to stdout with exit code 0.
fn usage(e: &clap::Error, as_json: bool) -> u8 {
    if !e.use_stderr() {
        let _ = e.print();
        return commands::OK;
    }
    if as_json {
        let text = e.render().to_string();
        let message = text
            .split("\n\n")
            .next()
            .unwrap_or_default()
            .trim_start_matches("error: ");
        let e = Error::InvalidInput(message.trim().to_owned());
        return commands::fail(&e, true, &mut io::stdout(), &mut io::stderr());
    }
    let _ = e.print();
    commands::USAGE
}

/// Parsing failed, so look for the flag by hand.
fn wants_json(args: &[OsString]) -> bool {
    args.iter()
        .skip(1)
        .take_while(|a| *a != "--")
        .any(|a| a == "--json")
        || std::env::var("BOREALIS_JSON").is_ok_and(|v| {
            !matches!(
                v.to_ascii_lowercase().as_str(),
                "" | "0" | "false" | "no" | "off" | "n" | "f"
            )
        })
}

fn default_cache_dir() -> Option<PathBuf> {
    let dir = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    dir("XDG_CACHE_HOME")
        .or_else(|| dir("HOME").map(|h| h.join(".cache")))
        .map(|d| d.join("borealis"))
}

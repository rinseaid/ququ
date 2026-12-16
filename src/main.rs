mod config;
mod forge;
mod git;
mod http;
mod janitor;
mod say;
mod service;
mod state;
mod train;
mod util;
mod web;

use config::Service;
use serde_json::json;
use std::process::ExitCode;
use train::Tick;
use util::{other, Result};

const USAGE: &str = "usage: ququ [--config FILE] [serve | once [NAME] | status [NAME] | janitor [NAME] | --version]";

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// The trains a one-shot command acts on: all of them, or the one named.
fn chosen(service: Service, name: Option<&str>) -> Result<Vec<config::Train>> {
    let trains: Vec<_> = service.trains.into_iter().filter(|t| name.is_none_or(|n| t.name == n)).collect();
    if trains.is_empty() {
        return Err(other(format!("no repository named {}", name.unwrap_or(""))));
    }
    Ok(trains)
}

fn run(mut args: Vec<String>) -> Result<ExitCode> {
    let mut file = env("QUQU_CONFIG");
    if args.first().is_some_and(|a| a == "--config") && args.len() > 1 {
        file = Some(args.remove(1));
        args.remove(0);
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (command, name) = match args[..] {
        [] | ["serve"] => ("serve", None),
        ["--version"] => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            return Ok(ExitCode::SUCCESS);
        }
        [c @ ("once" | "status" | "janitor")] => (c, None),
        [c @ ("once" | "status" | "janitor"), n] => (c, Some(n)),
        _ => return Err(other(USAGE)),
    };
    let service = match &file {
        Some(path) => config::from_toml(&std::fs::read_to_string(path)?)?,
        None => {
            // The single-repository form stays off until told otherwise.
            if env("TRAIN_ENABLED").is_none_or(|v| !v.eq_ignore_ascii_case("true")) && command != "janitor" {
                if command == "serve" {
                    service::idle_disabled(
                        &env("TRAIN_REPO").or_else(|| env("TRAIN_PROJECT_PATH")).unwrap_or_default(),
                    )?;
                } else {
                    println!("ququ: TRAIN_ENABLED is not true; doing nothing");
                }
                return Ok(ExitCode::SUCCESS);
            }
            config::from_env(&env)?
        }
    };
    for tool in ["git", "curl"] {
        std::process::Command::new(tool)
            .arg("--version")
            .output()
            .map_err(|e| other(format!("{tool} is required: {e}")))?;
    }
    let tag = file.is_some();
    let mut failed = false;
    match command {
        "serve" => service::run(service, tag)?,
        "status" => {
            for train in chosen(service, name)? {
                let c = service::controller(&train, Box::new(service::emit))?;
                let mut status = c.status()?;
                if tag {
                    status["repo"] = train.name.into();
                }
                println!("{}", serde_json::to_string_pretty(&status)?);
            }
        }
        // Exits non-zero when a pass halted or failed, so a caller can trust the exit code.
        "once" => {
            for train in chosen(service, name)? {
                let mut c = service::controller(&train, Box::new(service::emit))?;
                let result = service::step(&mut c);
                if let Some(result) = result {
                    service::log_tick(&c, result, 1);
                }
                failed |= matches!(result, None | Some(Tick::Halted));
            }
        }
        _ => {
            let days = env("LOOKBACK_DAYS").and_then(|v| v.parse().ok()).unwrap_or(14);
            for train in chosen(service, name)? {
                if let Err(error) = janitor::sweep(&train, days, env("DRY_RUN").as_deref() == Some("1")) {
                    service::emit("error", json!({"error": error.to_string(), "repo": train.name}));
                    failed = true;
                }
            }
        }
    }
    Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

fn main() -> ExitCode {
    run(std::env::args().skip(1).collect()).unwrap_or_else(|error| {
        eprintln!("ququ: {error}");
        ExitCode::FAILURE
    })
}

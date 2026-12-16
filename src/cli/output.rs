use crate::PackageChange;
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::Path,
};

pub(super) fn print_package_changes(changes: &[PackageChange]) {
    let mut out = io::stdout().lock();
    let _ = write_package_changes(&mut out, changes);
}

pub(super) fn write_package_changes(
    out: &mut impl Write,
    changes: &[PackageChange],
) -> io::Result<()> {
    for package in changes {
        let name = package.publisher.as_ref().map_or_else(
            || package.name.clone(),
            |publisher| format!("cps://{publisher}/{}", package.name),
        );
        match (&package.from, &package.to) {
            (Some(old), Some(new)) => writeln!(out, "Update {name} {old} → {new}")?,
            (None, Some(new)) => writeln!(out, "Install {name} {new}")?,
            (Some(old), None) => writeln!(out, "Remove {name} {old}")?,
            (None, None) => {}
        }
    }
    Ok(())
}

pub(super) fn print_json(value: &impl Serialize) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

pub(super) fn write_json_output(value: &impl Serialize, output: Option<&Path>) -> Result<()> {
    match output {
        Some(path) => {
            let mut bytes = serde_json::to_vec_pretty(value)?;
            bytes.push(b'\n');
            fs::write(path, bytes)
                .with_context(|| format!("writing JSON output to {}", path.display()))
        }
        None => print_json(value),
    }
}

pub(super) fn print_lines(lines: Vec<String>, json: bool) -> Result<()> {
    if json {
        return print_json(&lines);
    }
    let mut out = io::stdout().lock();
    for line in lines {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// Ask on the terminal unless `yes` already confirmed.
pub(super) fn confirm(yes: bool, question: &str) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    ensure!(
        io::stdin().is_terminal(),
        "use --yes to confirm in a non-interactive session"
    );
    eprint!("{question} [y/N] ");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

use super::{Exit, output::print_json};
use crate::{TreeMerge, merge_etc_trees};
use anyhow::Result;
use clap::Subcommand;
use std::{
    io::{self, Write},
    path::PathBuf,
};

#[derive(Subcommand)]
pub(super) enum EtcCommand {
    /// Merge local changes to one /etc tree into a newer one
    ///
    /// Each argument is an /etc tree itself, such as /usr/share/factory/etc. The merge compares
    /// OURS and THEIRS with BASE, as a boot trial's merge does, and needs no image. Conflicts
    /// are listed and leave OUT untouched.
    Merge {
        /// The factory /etc that the local tree started from
        #[arg(long, value_name = "DIR")]
        base: PathBuf,
        /// The new factory /etc
        #[arg(long, value_name = "DIR")]
        theirs: PathBuf,
        /// The local /etc
        #[arg(long, value_name = "DIR")]
        ours: PathBuf,
        /// Where to write the merged /etc; it replaces a directory there, which can be OURS
        #[arg(long, value_name = "OUT")]
        into: PathBuf,
        #[arg(long)]
        json: bool,
    },
}

pub(super) fn run(command: EtcCommand) -> Result<Exit> {
    let EtcCommand::Merge {
        base,
        theirs,
        ours,
        into,
        json,
    } = command;
    let merge = merge_etc_trees(&base, &theirs, &ours, &into)?;
    if json {
        print_json(&merge)?;
    } else {
        print_merge(&merge)?;
    }
    Ok(if merge.conflicts.is_empty() {
        Exit::Ok
    } else {
        Exit::Found
    })
}

fn print_merge(merge: &TreeMerge) -> Result<()> {
    let mut out = io::stdout().lock();
    if merge.conflicts.is_empty() {
        writeln!(
            out,
            "Merged /etc: {} applied, {} merged",
            merge.applied.len(),
            merge.merged.len()
        )?;
        return Ok(());
    }
    writeln!(out, "Conflicts, nothing written:")?;
    for conflict in &merge.conflicts {
        writeln!(out, "  {}: {}", conflict.path, conflict.describe())?;
    }
    Ok(())
}

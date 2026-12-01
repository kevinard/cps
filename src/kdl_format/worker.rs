use std::{
    fs::File,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use kdl::{KdlDocument, KdlNode};

use crate::{
    build::{BuildWorker, cgroup::CgroupLimits},
    model::validate_name,
    repo::read_limited,
};

use super::{Fields, document, one, schema};

/// Read worker resource limits, and the default toolchain environment, from a
/// KDL configuration.
pub(crate) fn read_worker_config(path: &Path) -> Result<BuildWorker> {
    let bytes = read_limited(File::open(path)?, 64 * 1024)?;
    parse(std::str::from_utf8(&bytes)?)
        .with_context(|| format!("parsing build worker configuration {}", path.display()))
}

fn parse(text: &str) -> Result<BuildWorker> {
    let doc = document(text)?;
    schema(&doc, super::Kind::BuildWorker)?;
    ensure!(
        doc.nodes().len() == 2,
        "expected schema-version and worker nodes"
    );
    let node = one(&doc, "worker")?;
    let fields = Fields::read(
        node,
        0,
        &[
            "timeout-seconds",
            "scratch-bytes",
            "file-bytes",
            "output-bytes",
            "log-bytes",
            "jobs",
        ],
        true,
    )?;
    let mut cgroup = None;
    let mut environment = None;
    for child in node.children().into_iter().flat_map(KdlDocument::nodes) {
        match child.name().value() {
            "cgroup" => {
                ensure!(
                    cgroup.replace(cgroup_limits(child)?).is_none(),
                    "duplicate cgroup node in the worker block"
                );
            }
            "environment" => {
                let name = Fields::read(child, 1, &[], false)?.string_arg(0)?;
                validate_name(&name).context("invalid worker environment package")?;
                ensure!(
                    environment.replace(name).is_none(),
                    "duplicate environment node in the worker block"
                );
            }
            name => bail!("unexpected worker node {name}"),
        }
    }
    let defaults = BuildWorker::default();
    let worker = BuildWorker {
        timeout_secs: fields
            .integer("timeout-seconds")?
            .unwrap_or(defaults.timeout_secs),
        scratch_bytes: fields
            .integer("scratch-bytes")?
            .unwrap_or(defaults.scratch_bytes),
        file_bytes: fields.integer("file-bytes")?.unwrap_or(defaults.file_bytes),
        output_bytes: fields
            .integer("output-bytes")?
            .unwrap_or(defaults.output_bytes),
        log_bytes: fields.integer("log-bytes")?.unwrap_or(defaults.log_bytes),
        jobs: fields.integer("jobs")?,
        cgroup,
        environment,
    };
    ensure!(
        worker.jobs.is_none_or(|jobs| (1..=1024).contains(&jobs)),
        "jobs must be between 1 and 1024"
    );
    ensure!(
        (1..=7 * 24 * 60 * 60).contains(&worker.timeout_secs),
        "timeout-seconds must be between one second and seven days"
    );
    for (name, bytes, minimum) in [
        ("scratch-bytes", worker.scratch_bytes, 4096),
        ("file-bytes", worker.file_bytes, 1),
        ("output-bytes", worker.output_bytes, 1),
        ("log-bytes", worker.log_bytes, 1),
    ] {
        ensure!(
            (minimum..=i64::MAX as u64).contains(&bytes),
            "{name} is out of range"
        );
    }
    Ok(worker)
}

fn cgroup_limits(node: &KdlNode) -> Result<CgroupLimits> {
    let fields = Fields::read(node, 1, &["cpu-percent", "memory-bytes", "tasks"], false)?;
    let root = PathBuf::from(fields.string_arg(0)?);
    ensure!(root.is_absolute(), "cgroup root must be an absolute path");
    let cpu_percent = fields
        .integer("cpu-percent")?
        .context("missing cgroup cpu-percent")?;
    let memory_bytes = fields
        .integer("memory-bytes")?
        .context("missing cgroup memory-bytes")?;
    let tasks = fields.integer("tasks")?.context("missing cgroup tasks")?;
    ensure!(
        (1..=100_000).contains(&cpu_percent),
        "cgroup cpu-percent is out of range"
    );
    ensure!(
        (1..=i64::MAX as u64).contains(&memory_bytes),
        "cgroup memory-bytes is out of range"
    );
    ensure!(tasks > 0, "cgroup tasks must be positive");
    Ok(CgroupLimits {
        root,
        cpu_percent,
        memory_bytes,
        tasks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_names_a_default_environment() -> Result<()> {
        let worker = |block: &str| {
            parse(&format!(
                "schema-version 1 kind=\"build-worker\"\nworker timeout-seconds=60 {{\n{block}\n}}\n"
            ))
        };
        assert_eq!(worker("")?.environment, None);
        let parsed = worker(
            "environment \"build/sandbox\"\ncgroup \"/sys/fs/cgroup/cps\" cpu-percent=100 memory-bytes=1024 tasks=8",
        )?;
        assert_eq!(parsed.environment.as_deref(), Some("build/sandbox"));
        assert!(parsed.cgroup.is_some());
        for invalid in [
            "environment \"build/a\"\nenvironment \"build/b\"",
            "environment \"cps://canopa/build/sandbox\"",
            "environment",
            "packages \"build/sandbox\"",
        ] {
            assert!(worker(invalid).is_err(), "accepted {invalid}");
        }
        Ok(())
    }
}

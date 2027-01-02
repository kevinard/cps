use std::{fs::File, path::Path};

use anyhow::{Context, Result, bail, ensure};
use kdl::KdlDocument;

use crate::{build::BuildWorker, model::validate_name, repo::read_limited};

use super::{Fields, document, one, schema};

/// Read the worker's job count and default toolchain environment from a KDL
/// configuration. Resource limits are the host's, not CPS's.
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
    let fields = Fields::read(node, 0, &["jobs"], true)?;
    let mut environment = None;
    for child in node.children().into_iter().flat_map(KdlDocument::nodes) {
        match child.name().value() {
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
    let worker = BuildWorker {
        jobs: fields.integer("jobs")?,
        environment,
        toolchain_cache: None,
    };
    ensure!(
        worker.jobs.is_none_or(|jobs| (1..=1024).contains(&jobs)),
        "jobs must be between 1 and 1024"
    );
    Ok(worker)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_names_a_default_environment() -> Result<()> {
        let worker = |block: &str| {
            parse(&format!(
                "schema-version 1 kind=\"build-worker\"\nworker jobs=2 {{\n{block}\n}}\n"
            ))
        };
        assert_eq!(worker("")?.environment, None);
        let parsed = worker("environment \"build/sandbox\"")?;
        assert_eq!(parsed.environment.as_deref(), Some("build/sandbox"));
        assert_eq!(parsed.jobs, Some(2));
        for invalid in [
            "environment \"build/a\"\nenvironment \"build/b\"",
            "environment \"cps://canopa/build/sandbox\"",
            "environment",
            "packages \"build/sandbox\"",
            "cgroup \"/sys/fs/cgroup/cps\" cpu-percent=100 memory-bytes=1024 tasks=8",
        ] {
            assert!(worker(invalid).is_err(), "accepted {invalid}");
        }
        Ok(())
    }
}

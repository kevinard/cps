use super::{Exit, args::Image, output::print_json, output::print_lines};
use crate::query::{
    ManifestSource, PackageInfo, PackageRow, Scope, direct_dependencies, explain_package,
    list_package_intent, list_packages, package_contents, package_info, path_owners,
    reverse_dependencies, search_files,
};
use crate::{list_freezes, verify, verify_pristine};
use anyhow::{Result, ensure};
use clap::Subcommand;
use std::io::Write;

#[derive(Subcommand)]
pub(super) enum QueryCommand {
    /// List installed packages, available versions, local intent, or freezes
    List {
        #[command(flatten)]
        image: Image,
        /// List the packages in the configured signed catalogs
        #[arg(long)]
        available: bool,
        /// With --available, list every version instead of the newest
        #[arg(long, requires = "available")]
        all_versions: bool,
        /// Show local requests and roles in the installed release profile
        #[arg(long, conflicts_with_all = ["available", "frozen"])]
        intent: bool,
        /// List persistent package version freezes
        #[arg(long, conflicts_with = "available")]
        frozen: bool,
        #[arg(long)]
        json: bool,
        /// Only list packages whose name, or its last component, matches one of these
        /// patterns; * and ? are wildcards
        #[arg(value_name = "PATTERN")]
        patterns: Vec<String>,
    },
    /// Search for packages by name, summary, or a file they ship
    Search {
        #[command(flatten)]
        image: Image,
        /// Search installed packages instead of the signed catalogs
        #[arg(long)]
        installed: bool,
        /// Match an exact path or basename in the signed catalogs
        #[arg(long, conflicts_with = "installed")]
        file: bool,
        #[arg(long)]
        json: bool,
        term: String,
    },
    /// Describe an installed package, or the newest available version of another
    Info {
        #[command(flatten)]
        image: Image,
        /// Describe the newest version in the signed catalogs even when the package is installed
        #[arg(long)]
        available: bool,
        /// Print the whole verified manifest in KDL
        #[arg(long, conflicts_with = "json")]
        manifest: bool,
        #[arg(long)]
        json: bool,
        #[arg(value_name = "NAME[@VERSION]")]
        package: String,
    },
    /// Show package candidates, publisher order, and image constraints
    Policy {
        #[command(flatten)]
        image: Image,
        #[arg(long)]
        json: bool,
        /// Try planning an install of this selector without changing the image
        #[arg(long)]
        probe: bool,
        package: String,
    },
    /// Show installed package IDs that own an exact image path
    Owner {
        #[command(flatten)]
        image: Image,
        #[arg(long)]
        json: bool,
        /// Absolute or root-relative path within the image
        path: String,
    },
    /// List the paths owned by an installed package
    Contents {
        #[command(flatten)]
        image: Image,
        #[arg(long)]
        json: bool,
        #[arg(value_name = "PACKAGE")]
        package: String,
    },
    /// List the installed packages that satisfy a package's direct requirements
    Deps {
        #[command(flatten)]
        image: Image,
        #[arg(long)]
        json: bool,
        #[arg(value_name = "PACKAGE")]
        package: String,
    },
    /// List the installed packages that directly depend on a package
    Rdeps {
        #[command(flatten)]
        image: Image,
        #[arg(long)]
        json: bool,
        #[arg(value_name = "PACKAGE")]
        package: String,
    },
    /// Explain why a package is installed
    Why {
        #[command(flatten)]
        image: Image,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
        #[arg(value_name = "PACKAGE")]
        package: String,
    },
    /// Check an image against its installed manifests, offline
    Verify {
        #[command(flatten)]
        image: Image,
        /// Require an inactive root with pristine package paths and no unmanaged entries
        #[arg(long, conflicts_with_all = ["packages", "paths"])]
        pristine: bool,
        /// Limit file verification to these installed packages
        #[arg(value_name = "PACKAGE")]
        packages: Vec<String>,
        /// Limit file verification to this managed path
        #[arg(long = "path", value_name = "PATH")]
        paths: Vec<String>,
        /// Trust recorded file fingerprints that still match instead of hashing every file
        #[arg(long, conflicts_with = "pristine")]
        quick: bool,
        /// Audit the installed managed ELF interpreter and shared-library closure
        #[arg(long, conflicts_with_all = ["packages", "paths"])]
        runtime: bool,
        /// Extra library directory for --runtime
        #[arg(long = "library-dir", requires = "runtime", value_name = "PATH")]
        library_dirs: Vec<String>,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
}

pub(super) fn run(command: QueryCommand) -> Result<Exit> {
    match command {
        QueryCommand::List {
            image,
            available,
            all_versions,
            intent,
            frozen,
            json,
            patterns,
        } => {
            let root = image.root;
            let wanted = |name: &str| {
                patterns.is_empty() || patterns.iter().any(|pattern| name_matches(pattern, name))
            };
            let matched;
            if frozen {
                let mut freezes = list_freezes(&root)?;
                freezes.retain(|name, _| wanted(name));
                matched = !freezes.is_empty();
                if json {
                    print_json(&freezes)?;
                } else {
                    let mut out = std::io::stdout().lock();
                    writeln!(out, "PACKAGE\tVERSION\tREASON")?;
                    for (name, freeze) in freezes {
                        writeln!(
                            out,
                            "{name}\t{}\t{}",
                            freeze.version,
                            freeze.reason.as_deref().unwrap_or("-")
                        )?;
                    }
                }
            } else if intent {
                let mut rows = list_package_intent(&root)?;
                rows.retain(|row| wanted(&row.name));
                matched = !rows.is_empty();
                if json {
                    print_json(&rows)?;
                } else {
                    let mut out = std::io::stdout().lock();
                    writeln!(out, "PACKAGE\tLOCAL REQUEST\tPROFILE")?;
                    for row in rows {
                        let request = if row.requested { "yes" } else { "-" };
                        writeln!(out, "{}\t{request}\t{}", row.id, row.profile)?;
                    }
                }
            } else {
                let scope = match (available, all_versions) {
                    (true, true) => Scope::AllAvailableVersions,
                    (true, false) => Scope::Available,
                    _ => Scope::Installed,
                };
                let mut rows = list_packages(&root, scope)?;
                rows.retain(|row| wanted(&row.name));
                matched = !rows.is_empty();
                if json {
                    print_json(&rows)?;
                } else {
                    print_packages(rows, false)?;
                }
            }
            ensure!(
                matched || patterns.is_empty(),
                "no package matches {}",
                patterns.join(", ")
            );
        }
        QueryCommand::Search {
            image,
            file: true,
            json,
            term,
            ..
        } => {
            let matches = search_files(&image.root, &term)?;
            let found = !matches.is_empty();
            if !found {
                eprintln!("cps: no available package ships {term:?}");
            }
            if json {
                print_json(&matches)?;
            } else {
                let mut out = std::io::stdout().lock();
                for matched in matches {
                    writeln!(out, "{}\t{}", matched.package, matched.path)?;
                }
            }
            if !found {
                return Ok(Exit::Found);
            }
        }
        QueryCommand::Search {
            image,
            installed,
            file: false,
            json,
            term,
        } => {
            let term = term.trim().to_lowercase();
            ensure!(
                !term.is_empty(),
                "search requires a package name or summary fragment"
            );
            let scope = if installed {
                Scope::Installed
            } else {
                Scope::Available
            };
            let rows: Vec<_> = list_packages(&image.root, scope)?
                .into_iter()
                .filter(|row| {
                    row.name.contains(&term)
                        || row
                            .summary
                            .as_ref()
                            .is_some_and(|summary| summary.to_lowercase().contains(&term))
                })
                .collect();
            let found = !rows.is_empty();
            if !found {
                eprintln!("cps: no package matches {term:?}");
            }
            if json {
                print_json(&rows)?;
            } else {
                print_packages(rows, true)?;
            }
            if !found {
                return Ok(Exit::Found);
            }
        }
        QueryCommand::Policy {
            image,
            json,
            probe,
            package,
        } => {
            let policy = crate::query::package_policy(&image.root, &package, probe)?;
            if json {
                print_json(&policy)?;
            } else {
                let mut out = std::io::stdout().lock();
                writeln!(out, "Package {}", policy.package)?;
                if let Some(installed) = &policy.installed {
                    writeln!(out, "Installed {installed}")?;
                }
                if let Some(publisher) = &policy.preferred_publisher {
                    writeln!(out, "Preferred publisher {publisher}")?;
                }
                if let Some(freeze) = &policy.freeze {
                    writeln!(
                        out,
                        "Frozen at {} {}",
                        freeze.version,
                        freeze.reason.as_deref().unwrap_or("")
                    )?;
                }
                if let Some(profile) = &policy.profile {
                    writeln!(out, "Release profile {profile}")?;
                    if let Some(manifest) = &policy.applied_manifest {
                        writeln!(out, "Applied profile manifest {manifest}")?;
                    }
                    if let Some(manifest) = &policy.target_manifest {
                        writeln!(out, "Target profile manifest {manifest}")?;
                    }
                }
                for publisher in policy.publishers {
                    writeln!(
                        out,
                        "Publisher {} catalog {}",
                        publisher.name, publisher.catalog
                    )?;
                    if publisher.requires_build_trust {
                        writeln!(out, "  Requires build trust")?;
                    }
                    if let Some(cutoff) = publisher.obsoleted_through {
                        writeln!(out, "  Obsoleted through {cutoff}")?;
                    }
                    for candidate in publisher.candidates {
                        writeln!(out, "  {} {}", candidate.id, candidate.manifest)?;
                    }
                }
                if let Some(probe) = policy.install_probe {
                    match probe {
                        crate::query::InstallProbe::Solved { plan } => {
                            writeln!(out, "Install probe solved\n{plan}")?;
                        }
                        crate::query::InstallProbe::Blocked { reason } => {
                            writeln!(out, "Install probe blocked\n{reason}")?;
                        }
                    }
                }
            }
        }
        QueryCommand::Info {
            image,
            available,
            manifest,
            json,
            package,
        } => {
            let source = if available {
                ManifestSource::Catalog
            } else {
                ManifestSource::InstalledOrCatalog
            };
            if manifest {
                let text = crate::query::manifest_from(&image.root, &package, source)?;
                std::io::stdout().lock().write_all(text.as_bytes())?;
            } else {
                let info = package_info(&image.root, &package, source)?;
                if json {
                    print_json(&info)?;
                } else {
                    print_package_info(&info)?;
                }
            }
        }
        QueryCommand::Owner { image, json, path } => {
            let owners = path_owners(&image.root, &path)?;
            let found = !owners.is_empty();
            if !found {
                eprintln!("cps: no installed package owns {path:?}");
            }
            print_lines(owners, json)?;
            if !found {
                return Ok(Exit::Found);
            }
        }
        QueryCommand::Contents {
            image,
            json,
            package,
        } => print_lines(package_contents(&image.root, &package)?, json)?,
        QueryCommand::Deps {
            image,
            json,
            package,
        } => print_lines(direct_dependencies(&image.root, &package)?, json)?,
        QueryCommand::Rdeps {
            image,
            json,
            package,
        } => print_lines(reverse_dependencies(&image.root, &package)?, json)?,
        QueryCommand::Why {
            image,
            json,
            package,
        } => {
            let explanation = explain_package(&image.root, &package)?;
            if json {
                print_json(&explanation)?;
            } else {
                print_why(explanation)?;
            }
        }
        QueryCommand::Verify {
            image,
            pristine,
            packages,
            paths,
            quick,
            runtime,
            library_dirs,
            json,
        } => {
            let root = image.root;
            let findings = if pristine {
                verify_pristine(&root)?
            } else if !packages.is_empty() || !paths.is_empty() {
                crate::verify_selected(&root, &packages, &paths, quick)?
            } else if quick {
                crate::verify_quick(&root)?
            } else {
                verify(&root)?
            };
            let found = findings.iter().any(|finding| finding.is_error);
            if json {
                if runtime && !found {
                    crate::verify_elf_runtime(&root, &library_dirs)?;
                }
                print_json(&findings)?;
                return Ok(if found { Exit::Found } else { Exit::Ok });
            }
            let mut out = std::io::stdout().lock();
            for finding in &findings {
                if finding.is_error {
                    eprintln!("error: {}", finding.message);
                } else {
                    writeln!(out, "note: {}", finding.message)?;
                }
            }
            if found {
                return Ok(Exit::Found);
            }
            if runtime {
                crate::verify_elf_runtime(&root, &library_dirs)?;
                writeln!(out, "Managed ELF runtime verified")?;
            }
            if packages.is_empty() && paths.is_empty() {
                writeln!(out, "Image verified")?;
            } else {
                writeln!(out, "Selected paths verified")?;
            }
        }
    }
    Ok(Exit::Ok)
}

fn print_packages(rows: impl IntoIterator<Item = PackageRow>, show_summary: bool) -> Result<()> {
    let mut out = std::io::stdout().lock();
    if show_summary {
        writeln!(out, "PACKAGE\tSTATE\tSUMMARY")?;
        for row in rows {
            writeln!(
                out,
                "{}\t{}\t{}",
                row.id,
                row.status,
                row.summary.as_deref().unwrap_or("")
            )?;
        }
    } else {
        writeln!(out, "PACKAGE\tSTATE")?;
        for row in rows {
            writeln!(out, "{}\t{}", row.id, row.status)?;
        }
    }
    Ok(())
}

/// Whether a package name, or its last component, matches a `*`/`?` pattern.
pub(super) fn name_matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<_> = pattern.chars().collect();
    let glob = |text: &str| {
        let text: Vec<_> = text.chars().collect();
        crate::build::pattern::wildcard(
            &pattern,
            &text,
            |&ch| ch == '*',
            |&p, &t| p == '?' || p == t,
        )
    };
    let last = name.rsplit('/').next().unwrap_or(name);
    glob(name) || glob(last)
}

fn print_package_info(info: &PackageInfo) -> Result<()> {
    let version = match (&info.installed_version, info.installed) {
        (_, true) => format!("{} (installed)", info.version),
        (Some(installed), false) => format!("{} (available; {installed} installed)", info.version),
        (None, false) => format!("{} (available)", info.version),
    };
    let rows = [
        ("Name", Some(info.name.as_str())),
        ("Publisher", Some(info.publisher.as_str())),
        ("Version", Some(version.as_str())),
        ("Upstream", info.upstream_version.as_deref()),
        ("Summary", info.summary.as_deref()),
        ("License", info.license.as_deref()),
        ("Homepage", info.homepage.as_deref()),
        ("Source", info.source_repo.as_deref()),
        ("Package ID", Some(info.id.as_str())),
    ];
    let mut out = std::io::stdout().lock();
    for (label, value) in rows {
        if let Some(value) = value {
            writeln!(out, "{:<11}{value}", format!("{label}:"))?;
        }
    }
    Ok(())
}

fn print_why(explanation: crate::query::PackageExplanation) -> Result<()> {
    let intent = explanation.intent;
    let mut out = std::io::stdout().lock();
    writeln!(out, "{}", intent.id)?;
    let request = if intent.requested { "yes" } else { "no" };
    writeln!(out, "  Explicit local request\t{request}")?;
    match explanation.profile_name {
        Some(name) => writeln!(out, "  Signed profile\t{name} ({})", intent.profile)?,
        None => writeln!(out, "  Signed profile\t(none)")?,
    }
    writeln!(out, "  Direct dependents")?;
    if explanation.dependents.is_empty() {
        writeln!(out, "    (none)")?;
    }
    for dependent in explanation.dependents {
        writeln!(out, "    {dependent}")?;
    }
    if let Some(path) = explanation.path {
        let origin = match (path.root.requested, path.root.profile) {
            (true, crate::query::ProfileRole::Root) => "local request and signed profile root",
            (true, _) => "local request",
            (false, _) => "signed profile root",
        };
        writeln!(out, "  Dependency path from {origin}")?;
        writeln!(out, "    {}", path.root.id)?;
        for step in path.steps {
            write!(out, "    → {} ({})", step.provider, step.requirement)?;
            if step.matching_providers > 1 {
                write!(out, " [{} matching providers]", step.matching_providers)?;
            }
            writeln!(out)?;
        }
    }
    if !explanation.recommenders.is_empty() {
        writeln!(out, "  Recommended by")?;
        for recommender in explanation.recommenders {
            writeln!(out, "    {recommender}")?;
        }
    }
    Ok(())
}

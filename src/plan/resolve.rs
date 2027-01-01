mod sat;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};

use super::freeze::{self, FrozenPackage};
use crate::{
    image::Installed,
    model::{Dependency, DependencyTarget, PackageSpec, Version, VersionConstraint},
    repo::{PackageInfo, Published},
};

pub(crate) struct Candidates<'a, P> {
    pub packages: P,
    pub obsoletions: &'a BTreeMap<String, Version>,
    pub freezes: &'a BTreeMap<String, FrozenPackage>,
    pub profile_packages: &'a BTreeMap<String, String>,
}

pub(crate) enum Retention<'a> {
    All,
    None,
    Names(&'a BTreeSet<String>),
}

impl Retention<'_> {
    fn contains(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::None => false,
            Self::Names(names) => names.contains(name),
        }
    }
}

pub(crate) type Package<'a> = &'a dyn PackageInfo;

pub(crate) fn resolve<'a, T, P: PackageInfo + 'a>(
    installed: &'a BTreeMap<String, Installed>,
    available: Candidates<'_, impl IntoIterator<Item = &'a P>>,
    requested: &BTreeMap<&str, PackageSpec<'_>>,
    update: bool,
    retention: Retention<'_>,
    install_recommends: bool,
    compose: impl Fn(&BTreeMap<String, Installed>) -> Result<T>,
) -> Result<(BTreeMap<String, Installed>, T)> {
    for (name, spec) in requested {
        if let Some(frozen) = available.freezes.get(*name) {
            ensure!(
                spec.accepts(&frozen.version),
                "{name} is frozen at {}{}; use cps unfreeze before changing its version",
                frozen.version,
                freeze::reason_suffix(frozen)
            );
        }
    }
    let mut candidates = BTreeMap::<_, Vec<Package<'a>>>::new();
    let obsolete = |package: Package<'_>| {
        available
            .obsoletions
            .get(package.name())
            .is_some_and(|cutoff| package.version().semantic() <= cutoff.semantic())
    };
    let offered = available
        .packages
        .into_iter()
        .map(|package| package as Package<'a>);
    for package in offered.chain(installed.values().map(|pkg| &pkg.published as Package<'a>)) {
        if obsolete(package) {
            continue;
        }
        let (name, version) = (package.name(), package.version());
        if available
            .freezes
            .get(name)
            .is_some_and(|freeze| &freeze.version != version)
        {
            continue;
        }
        let spec = requested.get(name);
        let pinned = spec.and_then(|spec| spec.version.as_ref());
        // Only a request that names a new publisher moves a package to it, in
        // either version direction. The spec check below holds it to that one.
        let switched = |previous: &&Installed| {
            previous.published.manifest.publisher != package.publisher()
                && spec.is_some_and(|spec| spec.publisher == Some(package.publisher()))
        };
        let previous = installed.get(name).filter(|previous| !switched(previous));
        if let Some(previous) = previous {
            let old = &previous.published.manifest;
            // A respelling of the installed release is a different package with
            // the same meaning. It replaces the installed one only when a pin or
            // a freeze names its spelling.
            let named = pinned == Some(version)
                || available
                    .freezes
                    .get(name)
                    .is_some_and(|freeze| &freeze.version == version);
            let respelled = old.version.semantic() == version.semantic() && &old.version != version;
            if old.publisher != package.publisher()
                || (old.version.semantic() > version.semantic()
                    && !pinned.is_some_and(|pinned| pinned.semantic() == version.semantic()))
                || (respelled && !named)
            {
                continue;
            }
            ensure!(
                &old.version != version || package.sha256() == previous.published.sha256,
                "conflicting digests for {}",
                package.id()
            );
        }
        if spec.is_some_and(|spec| {
            spec.publisher
                .is_some_and(|publisher| publisher != package.publisher())
                || !spec.accepts(version)
        }) {
            continue;
        }
        candidates.entry(name).or_default().push(package);
    }
    for (name, versions) in &mut candidates {
        let prefer_current = !update && !requested.contains_key(*name);
        let current = installed
            .get(*name)
            .map(|pkg| pkg.published.sha256.as_str());
        // Prefer the spelling a pin names, then the newest release, then the
        // spelling that sorts last.
        let pinned = requested.get(*name).and_then(|spec| spec.version.as_ref());
        versions.sort_by(|a, b| {
            let (a_current, b_current) = (current == Some(a.sha256()), current == Some(b.sha256()));
            (prefer_current && a_current)
                .cmp(&(prefer_current && b_current))
                .then_with(|| (pinned == Some(a.version())).cmp(&(pinned == Some(b.version()))))
                .then_with(|| a.version().semantic().cmp(&b.version().semantic()))
                .then_with(|| a.version().cmp(b.version()))
        });
        versions.reverse();
        versions.dedup_by(|a, b| a.sha256() == b.sha256());
    }
    for spec in requested.values() {
        if let Some(cutoff) = available.obsoletions.get(spec.name) {
            ensure!(
                spec.version.as_ref().map_or_else(
                    || candidates.contains_key(spec.name),
                    |version| version.semantic() > cutoff.semantic()
                ),
                "{} is obsolete through {cutoff}",
                spec.name
            );
        }
        if let Some(version) = &spec.version {
            ensure!(
                candidates.contains_key(spec.name),
                "no eligible version for {}@{version}",
                spec.name
            );
        }
    }

    let displaced = displaced(installed, requested, &candidates)?;
    let wanted: BTreeSet<_> = installed
        .iter()
        .filter(|(name, package)| {
            retention.contains(name)
                && !displaced.contains(name.as_str())
                && (!obsolete(&package.published) || candidates.contains_key(name.as_str()))
        })
        .map(|(name, _)| name.as_str())
        .chain(requested.keys().copied())
        .collect();
    // Only names reachable from the request can be selected, so the solver
    // never sees the rest of a large catalog.
    let candidates = reachable(candidates, &wanted);
    let materialize = |selected: BTreeMap<&str, Package<'a>>| {
        for name in &wanted {
            ensure!(
                selected.contains_key(name),
                "resolver omitted required package {name}"
            );
        }
        // Full manifests load only for the selection, once per candidate, in parallel.
        let selected_list: Vec<(&str, Package<'a>)> = selected.into_iter().collect();
        let loaded = crate::parallel::map_on(8, &selected_list, |&(name, pkg)| {
            let explicit = requested.contains_key(name)
                || (retention.contains(name)
                    && installed.get(name).is_some_and(|old| old.explicit));
            Ok((
                name.to_owned(),
                Installed {
                    published: pkg.load()?,
                    explicit,
                },
            ))
        })?;
        let installed: BTreeMap<String, Installed> = loaded.into_iter().collect();
        check(&installed).context("validating the resolved package set")?;
        freeze::check(available.freezes, &installed)?;
        let composed = compose(&installed)?;
        Ok((installed, composed))
    };
    let result = sat::solve(
        &candidates,
        &wanted,
        installed,
        install_recommends.then_some(available.profile_packages),
        materialize,
    );
    if available.freezes.is_empty() {
        result
    } else {
        result.with_context(|| {
            format!("resolving package selection with freezes: {}; use cps unfreeze to lift a constraint", available.freezes.iter().map(|(name, frozen)| format!("{name}@{}{}", frozen.version, freeze::reason_suffix(frozen))).collect::<Vec<_>>().join(", "))
        })
    }
}

/// The automatic packages that a request replaces: those that exclude, or
/// that are excluded by, the preferred candidate of a requested name. They
/// are no longer kept, so installing one `require-any` alternative replaces
/// the installed one it conflicts with. The plan lists their removal.
/// Explicitly requested packages stay, so a conflict with one, such as a
/// policy package's `exclude`, still fails the request.
fn displaced<'a>(
    installed: &'a BTreeMap<String, Installed>,
    requested: &BTreeMap<&str, PackageSpec<'_>>,
    candidates: &BTreeMap<&str, Vec<Package<'_>>>,
) -> Result<BTreeSet<&'a str>> {
    let preferred: Vec<_> = requested
        .keys()
        .filter_map(|name| candidates.get(name)?.first().copied())
        .collect();
    let mut displaced = BTreeSet::new();
    for (name, package) in installed {
        if package.explicit || requested.contains_key(name.as_str()) {
            continue;
        }
        let package = &package.published as Package<'_>;
        for &wanted in &preferred {
            if excludes(wanted, package)? || excludes(package, wanted)? {
                displaced.insert(name.as_str());
                break;
            }
        }
    }
    Ok(displaced)
}

/// Whether `package` declares an `exclude` that matches `other`.
fn excludes(package: Package<'_>, other: Package<'_>) -> Result<bool> {
    for dependency in package.dependencies() {
        if let Dependency::Exclude(target) = dependency
            && target.package == other.name()
            && target.matches(other.version())?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Keep the candidates of names that a requirement chain from `wanted` can
/// reach: requirements, alternatives, conditional targets, capability
/// providers, and recommendations. Constraints never add a package.
fn reachable<'n, 'a>(
    mut candidates: BTreeMap<&'n str, Vec<Package<'a>>>,
    wanted: &BTreeSet<&str>,
) -> BTreeMap<&'n str, Vec<Package<'a>>> {
    let mut providers = BTreeMap::<&str, BTreeSet<&str>>::new();
    for (&name, versions) in &candidates {
        for package in versions {
            for capability in package.provides().keys() {
                providers.entry(capability).or_default().insert(name);
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut pending: Vec<&str> = wanted.iter().copied().collect();
    while let Some(name) = pending.pop() {
        if !seen.insert(name) {
            continue;
        }
        let Some(versions) = candidates.get(name) else {
            continue;
        };
        for package in versions {
            for dependency in package.dependencies() {
                match dependency {
                    Dependency::Require(target) | Dependency::Recommend(target) => {
                        pending.push(&target.package);
                    }
                    Dependency::Conditional { target, .. } => pending.push(&target.package),
                    Dependency::RequireAny { alternatives } => {
                        pending.extend(alternatives.iter().map(|target| target.package.as_str()));
                    }
                    Dependency::RequireCapability(target) => pending.extend(
                        providers
                            .get(target.package.as_str())
                            .into_iter()
                            .flatten()
                            .copied(),
                    ),
                    Dependency::Incorporate(_) | Dependency::Exclude(_) => {}
                }
            }
        }
    }
    let seen: BTreeSet<String> = seen.into_iter().map(str::to_owned).collect();
    candidates.retain(|name, _| seen.contains(*name));
    candidates
}

fn check_selected(selected: &BTreeMap<&str, &Published>) -> Result<()> {
    for package in selected.values() {
        for dependency in &package.manifest.dependency {
            let (target, exclude) = match dependency {
                Dependency::Require(target) | Dependency::Incorporate(target) => (target, false),
                Dependency::Exclude(target) => (target, true),
                Dependency::RequireCapability(_)
                | Dependency::Recommend(_)
                | Dependency::RequireAny { .. }
                | Dependency::Conditional { .. } => continue,
            };
            if let Some(selected_target) = selected.get(target.package.as_str()) {
                let verb = if exclude { "excludes" } else { "requires" };
                ensure!(
                    target.matches(&selected_target.manifest.version)? != exclude,
                    "{} {verb} {target}, but selected {}",
                    package.manifest.id(),
                    selected_target.manifest.id()
                );
            }
        }
    }
    Ok(())
}

fn selected_matches(
    selected: &BTreeMap<&str, &Published>,
    target: &DependencyTarget,
) -> Result<bool> {
    match selected.get(target.package.as_str()) {
        Some(package) => target.matches(&package.manifest.version),
        None => Ok(false),
    }
}

pub(crate) fn check(installed: &BTreeMap<String, Installed>) -> Result<()> {
    let selected: BTreeMap<_, _> = installed
        .iter()
        .map(|(name, pkg)| (name.as_str(), &pkg.published))
        .collect();
    check_selected(&selected)?;
    let mut capabilities = BTreeMap::<_, Vec<_>>::new();
    for package in selected.values() {
        for (name, version) in &package.manifest.provides {
            capabilities.entry(name.as_str()).or_default().push(version);
        }
    }
    for package in selected.values() {
        for dependency in &package.manifest.dependency {
            match dependency {
                Dependency::Require(target) => ensure!(
                    selected.contains_key(target.package.as_str()),
                    "{} is missing required package {}",
                    package.manifest.id(),
                    target.package,
                ),
                Dependency::RequireCapability(target) => {
                    let constraint = VersionConstraint::parse(target.version.as_deref())?;
                    ensure!(
                        capabilities
                            .get(target.package.as_str())
                            .is_some_and(|versions| versions
                                .iter()
                                .any(|version| constraint.matches_provided(version.as_ref()))),
                        "{} is missing a provider for capability {target}",
                        package.manifest.id(),
                    );
                }
                Dependency::RequireAny { alternatives } => {
                    let mut satisfied = false;
                    for target in alternatives {
                        if selected_matches(&selected, target)? {
                            satisfied = true;
                            break;
                        }
                    }
                    ensure!(
                        satisfied,
                        "{} requires one of: {}",
                        package.manifest.id(),
                        alternatives
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                Dependency::Conditional { target, predicate } => ensure!(
                    !selected_matches(&selected, predicate)?
                        || selected_matches(&selected, target)?,
                    "{} requires {target} when {predicate} is installed",
                    package.manifest.id(),
                ),
                _ => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{kdl_format::parse_manifest, model::digest, test_support::Mutator};

    fn published(name: &str, version: &str, body: &str) -> Result<Published> {
        let document = format!(
            "schema-version 1 kind=\"package-manifest\"\npackage \"{name}\" publisher=\"canopa\" version=\"{version}\" {{\n{body}}}\n"
        );
        Ok(serde_json::from_value(serde_json::json!({
            "sha256": digest(document.as_bytes()),
            "manifest": parse_manifest(&document)?,
            "document": document,
        }))?)
    }

    fn installed(packages: &[&Published]) -> BTreeMap<String, Installed> {
        packages
            .iter()
            .map(|package| {
                (
                    package.manifest.name.clone(),
                    Installed {
                        published: (*package).clone(),
                        explicit: true,
                    },
                )
            })
            .collect()
    }

    /// What a request against `available` selects, as name and version.
    fn select(
        before: &BTreeMap<String, Installed>,
        available: &[Published],
        requested: &[&str],
        freezes: &BTreeMap<String, FrozenPackage>,
        update: bool,
    ) -> Result<BTreeMap<String, String>> {
        let requested = requested
            .iter()
            .map(|selector| {
                let spec = PackageSpec::parse(selector)?;
                Ok((spec.name, spec))
            })
            .collect::<Result<_>>()?;
        let (selected, ()) = resolve(
            before,
            Candidates {
                packages: available,
                obsoletions: &BTreeMap::new(),
                freezes,
                profile_packages: &BTreeMap::new(),
            },
            &requested,
            update,
            Retention::All,
            false,
            |_| Ok(()),
        )?;
        Ok(selected
            .into_iter()
            .map(|(name, package)| (name, package.published.manifest.version.to_string()))
            .collect())
    }

    #[test]
    fn unsatisfiable_requests_explain_the_conflict() -> Result<()> {
        let (none, no_freezes) = (BTreeMap::new(), BTreeMap::new());
        let explain = |available: &[Published], requested: &[&str]| {
            format!(
                "{:#}",
                select(&none, available, requested, &no_freezes, false).unwrap_err()
            )
        };
        let available = [
            published(
                "desktop/app",
                "1.0.0-0",
                "    require \"library/lib\" version=\">=2.0.0-0\"\n",
            )?,
            published("library/lib", "1.0.0-0", "")?,
        ];
        let error = explain(&available, &["desktop/app"]);
        assert!(
            error.contains("desktop/app 1.0.0-0 would require")
                && error.contains("library/lib >=2.0.0-0, for which no candidates were found"),
            "{error}"
        );
        let available = [
            published("desktop/app", "1.0.0-0", "    exclude \"desktop/other\"\n")?,
            published("desktop/other", "1.0.0-0", "")?,
        ];
        let error = explain(&available, &["desktop/app", "desktop/other"]);
        assert!(
            error.contains("desktop/app 1.0.0-0 would constrain")
                && error.contains("desktop/other outside any version"),
            "{error}"
        );
        let error = explain(&available, &["desktop/missing"]);
        assert!(
            error.contains("No candidates were found for desktop/missing"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn freezes_keep_withdrawn_releases_and_name_the_upgrades_they_block() -> Result<()> {
        let library = published("library/lib", "1.0.0-0", "")?;
        let app = published("desktop/app", "1.0.0-0", "    require \"library/lib\"\n")?;
        let before = installed(&[&library, &app]);
        // The catalog withdrew the installed library and offers a newer one
        // with an app that needs it.
        let available = [
            published("library/lib", "2.0.0-0", "")?,
            published(
                "desktop/app",
                "2.0.0-0",
                "    require \"library/lib\" version=\">=2.0.0-0\"\n",
            )?,
        ];
        let freezes = BTreeMap::from([(
            "library/lib".to_owned(),
            FrozenPackage {
                version: library.manifest.version.clone(),
                reason: Some("ABI audit".into()),
            },
        )]);
        let versions = |lib: &str, app: &str| {
            BTreeMap::from([
                ("desktop/app".to_owned(), app.to_owned()),
                ("library/lib".to_owned(), lib.to_owned()),
            ])
        };
        assert_eq!(
            select(&before, &available, &[], &BTreeMap::new(), true)?,
            versions("2.0.0-0", "2.0.0-0")
        );
        // The frozen release stays though no catalog offers it, and so does
        // the app that cannot move without it.
        assert_eq!(
            select(&before, &available, &[], &freezes, true)?,
            versions("1.0.0-0", "1.0.0-0")
        );
        let error = select(
            &before,
            &available,
            &["desktop/app@2.0.0-0"],
            &freezes,
            true,
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("freezes: library/lib@1.0.0-0 (\"ABI audit\")"),
            "{error:#}"
        );
        let error = select(
            &before,
            &available,
            &["library/lib@2.0.0-0"],
            &freezes,
            true,
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("library/lib is frozen at 1.0.0-0"),
            "{error:#}"
        );
        Ok(())
    }

    /// Whether some choice of at most one release per name includes every
    /// `wanted` name and satisfies every dependency of the chosen releases.
    fn consistent_selection_exists(available: &[Published], wanted: &[&str]) -> bool {
        let mut by_name = BTreeMap::<&str, Vec<&Published>>::new();
        for package in available {
            by_name
                .entry(package.manifest.name.as_str())
                .or_default()
                .push(package);
        }
        let names: Vec<_> = by_name.keys().copied().collect();
        // choice[i] is 0 for "not selected", or one more than the index of
        // the selected release of names[i].
        let mut choice = vec![0; names.len()];
        loop {
            let selected: BTreeMap<_, _> = names
                .iter()
                .zip(&choice)
                .filter(|(_, chosen)| **chosen > 0)
                .map(|(name, chosen)| {
                    (
                        (*name).to_owned(),
                        Installed {
                            published: by_name[name][chosen - 1].clone(),
                            explicit: false,
                        },
                    )
                })
                .collect();
            if wanted.iter().all(|name| selected.contains_key(*name)) && check(&selected).is_ok() {
                return true;
            }
            let mut index = 0;
            loop {
                let Some(name) = names.get(index) else {
                    return false;
                };
                choice[index] += 1;
                if choice[index] <= by_name[name].len() {
                    break;
                }
                choice[index] = 0;
                index += 1;
            }
        }
    }

    #[test]
    fn random_universes_resolve_exactly_when_a_consistent_selection_exists() -> Result<()> {
        const NAMES: [&str; 5] = ["test/a", "test/b", "test/c", "test/d", "test/e"];
        const VERSIONS: [&str; 2] = ["1.0.0-0", "2.0.0-0"];
        const CONSTRAINTS: [&str; 3] = ["", " version=\"=1.0.0-0\"", " version=\">=2.0.0-0\""];
        let (none, no_freezes) = (BTreeMap::new(), BTreeMap::new());
        let mut mutator = Mutator::new(0x5a7);
        let (mut solved, mut unsatisfiable) = (0, 0);
        for case in 0..250 {
            let mut available = Vec::new();
            for name in NAMES {
                for version in VERSIONS {
                    if mutator.below(4) == 0 {
                        continue;
                    }
                    let mut body = String::new();
                    for _ in 0..mutator.below(3) {
                        let target = NAMES[mutator.below(NAMES.len())];
                        if target != name {
                            let kind = if mutator.below(4) == 0 {
                                "exclude"
                            } else {
                                "require"
                            };
                            let constraint = CONSTRAINTS[mutator.below(CONSTRAINTS.len())];
                            body.push_str(&format!("    {kind} \"{target}\"{constraint}\n"));
                        }
                    }
                    available.push(published(name, version, &body)?);
                }
            }
            let wanted: Vec<_> = NAMES
                .into_iter()
                .filter(|_| mutator.below(3) == 0)
                .collect();
            if wanted.is_empty() {
                continue;
            }
            let result = select(&none, &available, &wanted, &no_freezes, false);
            match (&result, consistent_selection_exists(&available, &wanted)) {
                // The resolver checks every selection it returns.
                (Ok(selected), true) => {
                    assert!(wanted.iter().all(|name| selected.contains_key(*name)));
                    solved += 1;
                }
                (Err(_), false) => unsatisfiable += 1,
                (result, exists) => panic!(
                    "case {case}: resolver returned {result:?}, but a consistent selection \
                     exists: {exists}\nwanted {wanted:?} from {:#?}",
                    available
                        .iter()
                        .map(|package| (package.manifest.id(), &package.manifest.dependency))
                        .collect::<Vec<_>>()
                ),
            }
            // The order in which the catalog lists candidates does not matter.
            available.reverse();
            assert_eq!(
                result.ok(),
                select(&none, &available, &wanted, &no_freezes, false).ok(),
                "case {case}"
            );
        }
        // Both outcomes occur, so the comparison means something.
        assert!(
            solved > 50 && unsatisfiable > 20,
            "{solved} solved, {unsatisfiable} unsatisfiable"
        );
        Ok(())
    }
}

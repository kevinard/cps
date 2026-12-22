use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::ErrorKind,
    iter,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{RenameFlags, renameat_with, syncfs};

use super::{Image, Publisher, Publishers, Settings, State, builds, catalogs};
use crate::{
    attestation::BuildTrust,
    boot::is_registered_btrfs,
    git_install::GitSource,
    kdl_format::read_build_trust,
    model::{Selection, Track, validate_publisher},
    repo::{
        BuildAudit, BuildReceipt, Catalog, CatalogCheckpoint, CatalogPin, Published,
        ReleaseProfile, audit_installed_builds, canonical_repo, catalog_index, current_end_of_life,
        read_current_catalog, read_selected_catalog,
        release::{image_config_dir, sync_url_publisher},
        release_profile,
    },
};

pub(crate) fn register_git_publisher(
    image: &mut Image,
    source: GitSource,
    repo: &Path,
    key: &Path,
    registered: bool,
) -> Result<()> {
    image.require_clean()?;
    let configured = image.publishers()?;
    let name = source.publisher();
    let mut publisher = Publisher::from_config(&name, repo, key)?;
    publisher.git = Some(source);
    if let Some(existing) = configured.get(&name) {
        // The image's pin may have advanced past the Git store's version 1.
        let same_key = crate::repo::same_trust_root(&existing.key, &publisher.key)?;
        publisher.key.clone_from(&existing.key);
        ensure!(
            same_key && existing == &publisher,
            "Git publisher {name} is configured differently"
        );
        return Ok(());
    }
    check_new_publisher(image, &configured, &name)?;
    catalog_index(&publisher.repo, &name, &publisher.key, None)?;
    let mut publishers = configured.as_slice().to_vec();
    publishers.push(publisher);
    save(
        image,
        configured.with_publishers(publishers)?,
        &[],
        registered,
    )
}

#[derive(serde::Serialize)]
pub(crate) struct PublisherInfo {
    pub name: String,
    pub repository: PathBuf,
    pub track: String,
}

/// A publisher whose followed track has reached its end of life.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub(crate) struct EndedTrack {
    pub publisher: String,
    pub track: String,
    /// The track the publisher names as its replacement.
    pub successor: String,
}

impl std::fmt::Display for EndedTrack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Track {} of {} has reached its end of life; move to track {} with cps publisher set-track.",
            self.track, self.publisher, self.successor
        )
    }
}

/// The configured publishers whose current catalog marks their track as
/// ended, read offline from their repositories or mirror caches.
pub(crate) fn ended_tracks(root: &Path) -> Result<Vec<EndedTrack>> {
    let image = Image::open_query(root)?;
    let mut ended = Vec::new();
    for publisher in image.publishers()?.as_slice() {
        if publisher.git.is_some() {
            continue;
        }
        if let Some(successor) =
            current_end_of_life(&publisher.repo, &publisher.name, &publisher.key)
                .with_context(|| format!("reading the catalog of {}", publisher.name))?
        {
            ended.push(EndedTrack {
                publisher: publisher.name.clone(),
                track: publisher.track.to_string(),
                successor: successor.to_string(),
            });
        }
    }
    Ok(ended)
}

pub(crate) struct SelectedProfile {
    primary: CatalogPin,
    pub record: ReleaseProfile,
    /// The primary catalog that signs the profile.
    checkpoint: CatalogCheckpoint,
}

impl SelectedProfile {
    pub(crate) fn pin(&self, publisher: &str) -> Option<&CatalogPin> {
        iter::once(&self.primary)
            .chain(&self.record.companions)
            .find(|pin| pin.publisher == publisher)
    }

    /// The identity of the profile named `name`.
    pub(crate) fn release(&self, name: &str) -> Result<super::ReleaseIdentity> {
        super::ReleaseIdentity::new(
            &self.primary.publisher,
            name,
            &self.checkpoint,
            &self.record,
        )
    }
}

impl Image {
    pub(crate) fn select_profile(
        &self,
        publishers: &Publishers,
        settings: &Settings,
        primary_pin: Option<&str>,
    ) -> Result<Option<SelectedProfile>> {
        let primary = &publishers.as_slice()[0];
        let checkpoint = settings.catalog_checkpoints.get(&primary.name);
        let selected = publishers.select_profile(
            settings.selection(),
            settings.bootstrap_catalog.as_deref().or(primary_pin),
            checkpoint,
        )?;
        if let Some(selected) = &selected {
            self.check_catalog_transition(settings, primary, &selected.checkpoint)?;
        }
        Ok(selected)
    }

    pub(crate) fn release_pins(
        &self,
        publishers: &Publishers,
        settings: &Settings,
    ) -> Result<BTreeMap<String, CatalogPin>> {
        let Some(selected) = self.select_profile(publishers, settings, None)? else {
            return Ok(BTreeMap::new());
        };
        Ok(iter::once(selected.primary)
            .chain(selected.record.companions)
            .map(|pin| (pin.publisher.clone(), pin))
            .collect())
    }
}

/// The catalogs a local request reads while it keeps the applied profile:
/// each signed publisher's archived checkpoint, less what the target
/// publication's catalog withdraws. By publisher, the target catalogs that
/// differ from the checkpoint, with their SHA-256.
pub(crate) struct KeptCatalogs(BTreeMap<String, (String, Catalog)>);

impl KeptCatalogs {
    /// The catalog the kept profile offers for the signed `publisher`, with
    /// the SHA-256 of its checkpoint.
    pub(crate) fn read<'a>(
        &self,
        image: &Image,
        settings: &'a Settings,
        publisher: &Publisher,
    ) -> Result<(Catalog, &'a str)> {
        let point = settings
            .catalog_checkpoints
            .get(&publisher.name)
            .with_context(|| format!("missing catalog checkpoint for {}", publisher.name))?;
        let mut catalog = catalogs::read_checkpoint(&image.db, publisher, point)?;
        if let Some((_, target)) = self.0.get(&publisher.name) {
            catalog.apply_withdrawals(target);
        }
        Ok((catalog, &point.catalog))
    }

    /// The target catalog whose withdrawals apply to `publisher`, which a
    /// plan pins so that applying it reads the same withdrawals.
    pub(crate) fn pin(&self, publisher: &str) -> Option<&str> {
        self.0.get(publisher).map(|(hash, _)| hash.as_str())
    }
}

impl Image {
    /// The signed profile a request other than an upgrade selects from. Its
    /// target is the primary catalog `saved` that a saved plan pins, else the
    /// newest. The request reads the target only if it keeps the applied
    /// release and every installed package of the primary stays active in it,
    /// so the catalog checkpoint moves only to a catalog in which the image's
    /// composition is valid. Otherwise the request keeps the applied profile,
    /// read from the image's archived catalogs, as a freeze keeps a build,
    /// and only the target's withdrawals apply ([`KeptCatalogs`]).
    pub(crate) fn local_profile(
        &self,
        state: &State,
        saved: Option<&str>,
    ) -> Result<(Option<SelectedProfile>, Option<KeptCatalogs>)> {
        let (publishers, settings) = (&state.publishers, &state.settings);
        let primary = &publishers.as_slice()[0];
        let applied = settings
            .catalog_checkpoints
            .get(&primary.name)
            .filter(|_| !settings.profile_packages.is_empty());
        let (Some(name), Some(applied)) = (publishers.release_profile(), applied) else {
            return Ok((self.select_profile(publishers, settings, saved)?, None));
        };
        let mut kept = BTreeMap::new();
        if saved != Some(applied.catalog.as_str()) {
            let target = self
                .select_profile(publishers, settings, saved)?
                .context("missing signed release profile")?;
            if target.checkpoint.catalog != applied.catalog {
                let pin = target.pin(&primary.name);
                let (catalog, hash) =
                    read_selected_catalog(&primary.repo, &primary.name, &primary.key, pin)?;
                // Images that applied their profile before CPS recorded the
                // release keep it.
                let keeps_release = match &settings.release {
                    Some(release) => target.release(name)?.identity == release.identity,
                    None => false,
                };
                if keeps_release
                    && state
                        .installed
                        .values()
                        .map(|package| &package.published.manifest)
                        .filter(|manifest| manifest.publisher == primary.name)
                        .all(|manifest| catalog.is_active(&manifest.id()))
                {
                    return Ok((Some(target), None));
                }
                ensure!(
                    applied.track == primary.track,
                    "{} now follows track {}; apply its signed profile with cps upgrade first",
                    primary.name,
                    primary.track
                );
                kept.insert(primary.name.clone(), (hash, catalog));
                for companion in &publishers.signed_publishers()[1..] {
                    let pin = target
                        .pin(&companion.name)
                        .context("missing signed profile pin")?;
                    if settings
                        .catalog_checkpoints
                        .get(&companion.name)
                        .is_none_or(|point| point.catalog != pin.sha256)
                    {
                        let (catalog, hash) = read_selected_catalog(
                            &companion.repo,
                            &companion.name,
                            &companion.key,
                            Some(pin),
                        )?;
                        kept.insert(companion.name.clone(), (hash, catalog));
                    }
                }
            }
        }
        let mut catalog = catalogs::read_checkpoint(&self.db, primary, applied)?;
        let record = catalogs::profile(&mut catalog, &applied.catalog, name, publishers, settings)?;
        let selected = SelectedProfile {
            primary: CatalogPin::primary(primary.name.clone(), applied.catalog.clone()),
            record,
            checkpoint: applied.clone(),
        };
        Ok((Some(selected), Some(KeptCatalogs(kept))))
    }
}

impl Publishers {
    pub(crate) fn select_profile(
        &self,
        selection: Selection<'_>,
        primary_pin: Option<&str>,
        previous: Option<&CatalogCheckpoint>,
    ) -> Result<Option<SelectedProfile>> {
        let Some(name) = self.release_profile() else {
            return Ok(None);
        };
        let (primary, companions) = self
            .signed_publishers()
            .split_first()
            .context("missing primary publisher")?;
        let (checkpoint, profile) = release_profile(
            &primary.repo,
            &primary.name,
            &primary.key,
            primary_pin,
            name,
        )?;
        checkpoint
            .check_follows(previous, &primary.track)
            .with_context(|| {
                format!("checking installed catalog checkpoint for {}", primary.name)
            })?;
        profile.check_image(
            name,
            selection,
            companions.iter().map(|publisher| publisher.name.as_str()),
        )?;
        Ok(Some(SelectedProfile {
            primary: CatalogPin::primary(primary.name.clone(), checkpoint.catalog.clone()),
            record: profile,
            checkpoint,
        }))
    }
}

/// The image a publisher edit applies to. A path names an offline image; the
/// running system is edited through [`crate::system::RunningImage`].
pub(crate) trait PublisherTarget {
    /// The image root, whose `etc/cps` holds mirror configuration.
    fn root(&self) -> &Path;

    /// Run `edit` with the image locked and clean. Its flag is true for a
    /// registered boot environment, whose revision each edit advances so that
    /// snapshots taken before it fail the boot parent check.
    fn edit(&self, edit: &mut dyn FnMut(&mut Image, bool) -> Result<()>) -> Result<()>;
}

impl PublisherTarget for Path {
    fn root(&self) -> &Path {
        self
    }

    /// A boot environment changes its publishers only while it runs, under
    /// the environments lock. A root that no boot environment holds yet, such
    /// as a running system before its first capture, is edited directly.
    fn edit(&self, edit: &mut dyn FnMut(&mut Image, bool) -> Result<()>) -> Result<()> {
        let mut image = Image::open(self, true)?;
        if is_registered_btrfs(&image.root)? {
            bail!(if image.root.offline_path().is_ok() {
                "boot this environment to change its publishers"
            } else {
                "omit --root to change the publishers of the running system"
            });
        }
        image.require_clean()?;
        edit(&mut image, false)
    }
}

impl PublisherTarget for PathBuf {
    fn root(&self) -> &Path {
        self
    }

    fn edit(&self, edit: &mut dyn FnMut(&mut Image, bool) -> Result<()>) -> Result<()> {
        self.as_path().edit(edit)
    }
}

pub(crate) fn list_publishers(root: &Path) -> Result<Vec<PublisherInfo>> {
    let image = Image::open_query(root)?;
    image.require_clean()?;
    Ok(image
        .publishers()?
        .as_slice()
        .iter()
        .map(|publisher| PublisherInfo {
            name: publisher.name.clone(),
            repository: publisher.repo.clone(),
            track: publisher.track.to_string(),
        })
        .collect())
}

#[cfg(test)]
pub(crate) fn add_publisher(
    target: &(impl PublisherTarget + ?Sized),
    name: &str,
    repo: &Path,
    key: &Path,
) -> Result<()> {
    add_publisher_with_build_trust(target, name, repo, key, &Track::default(), None)
}

/// Verify a URL mirror before admitting its publisher to the image.
/// A TUF mirror of a publisher and the local cache it synchronizes into.
pub(crate) struct MirrorSource<'a> {
    pub url: &'a str,
    /// The trusted TUF root metadata of the mirror.
    pub tuf_root: &'a Path,
    pub cache: &'a Path,
    pub auth: Option<&'a crate::transport::MirrorAuth>,
}

pub(crate) fn add_publisher_from_url(
    target: &(impl PublisherTarget + ?Sized),
    name: &str,
    mirror: &MirrorSource<'_>,
    key: &Path,
    track: &Track,
    policy: Option<&Path>,
) -> Result<PathBuf> {
    validate_publisher(name)?;
    let image = Image::open_query(target.root())?;
    image.require_clean()?;
    let configured = image.publishers()?;
    check_new_publisher(&image, &configured, name)?;
    drop(image);
    let cache = sync_mirror_cache(
        target.root(),
        &configured,
        name,
        mirror.url,
        mirror.tuf_root,
        key,
        mirror.cache,
        mirror.auth,
    )?;
    add_publisher_with_build_trust(target, name, &cache, key, track, policy)?;
    Ok(cache)
}

/// Make `switch.name` follow `switch.track` from a TUF mirror, synchronized
/// into the cache `switch.repo`. See [`set_publisher_track`].
pub(crate) fn set_publisher_track_from_url(
    target: &(impl PublisherTarget + ?Sized),
    switch: &TrackSwitch<'_>,
    url: &str,
    trusted_root: &Path,
) -> Result<(PathBuf, Vec<TrackDowngrade>)> {
    let image = Image::open_query(target.root())?;
    image.require_clean()?;
    let configured = image.publishers()?;
    let current_publisher = configured
        .get(switch.name)
        .with_context(|| format!("publisher {} is not configured", switch.name))?;
    let pinned = tempfile::NamedTempFile::new()?;
    fs::write(pinned.path(), &current_publisher.key)?;
    let inherited_auth =
        crate::repo::release::MirrorSources::cached_auth_for_origin(&current_publisher.repo, url)?;
    drop(image);
    let cache = sync_mirror_cache(
        target.root(),
        &configured,
        switch.name,
        url,
        trusted_root,
        pinned.path(),
        switch.repo,
        inherited_auth.as_ref(),
    )?;
    let downgrades = set_publisher_track(
        target,
        &TrackSwitch {
            repo: &cache,
            ..*switch
        },
    )?;
    Ok((cache, downgrades))
}

/// Synchronize the mirror cache `cache` of publisher `name` from `url`,
/// creating it atomically when it does not exist yet. It may not overlap
/// the repository of another publisher in `configured`.
#[allow(clippy::too_many_arguments)]
fn sync_mirror_cache(
    root: &Path,
    configured: &Publishers,
    name: &str,
    url: &str,
    trusted_root: &Path,
    key: &Path,
    cache: &Path,
    auth: Option<&crate::transport::MirrorAuth>,
) -> Result<PathBuf> {
    let leaf = cache
        .file_name()
        .context("expected a mirror cache directory")?;
    let parent = cache
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let parent = fs::canonicalize(parent)?;
    let cache = parent.join(leaf);
    for publisher in configured
        .as_slice()
        .iter()
        .filter(|publisher| publisher.name != name)
    {
        ensure!(
            !cache.starts_with(&publisher.repo) && !publisher.repo.starts_with(&cache),
            "mirror cache overlaps the configured repository for {}",
            publisher.name
        );
    }
    let config_dir = image_config_dir(root);

    match cache.symlink_metadata() {
        Ok(metadata) => {
            ensure!(
                metadata.is_dir() && cache.join("current").is_file(),
                "use a new directory or an already synchronized mirror cache"
            );
            sync_url_publisher(&cache, url, &config_dir, trusted_root, name, key, auth)?;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let scratch = tempfile::Builder::new()
                .prefix(".cps-mirror-")
                .tempdir_in(&parent)?;
            sync_url_publisher(
                scratch.path(),
                url,
                &config_dir,
                trusted_root,
                name,
                key,
                auth,
            )?;
            let directory = File::open(&parent)?;
            renameat_with(
                &directory,
                scratch
                    .path()
                    .file_name()
                    .context("missing temporary cache name")?,
                &directory,
                leaf,
                RenameFlags::NOREPLACE,
            )
            .context("publishing the verified mirror cache")?;
            syncfs(&directory)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(cache)
}

pub(crate) fn add_publisher_with_build_trust(
    target: &(impl PublisherTarget + ?Sized),
    name: &str,
    repo: &Path,
    key: &Path,
    track: &Track,
    policy: Option<&Path>,
) -> Result<()> {
    target.edit(&mut |image, registered| {
        let configured = image.publishers()?;
        check_new_publisher(image, &configured, name)?;
        let mut publisher = Publisher::from_config(name, repo, key)?;
        publisher.track = track.clone();
        catalog_index(&publisher.repo, name, &publisher.key, None)
            .and_then(|index| index.checkpoint.check_follows(None, track))
            .with_context(|| format!("verifying signed catalog for {name}"))?;
        if let Some(path) = policy {
            let trust = read_build_trust(path)?.load(&publisher.key)?;
            audit_installed_builds(
                &publisher.repo,
                name,
                &publisher.key,
                None,
                |_| Ok(()),
                &trust,
                [],
            )?;
            publisher.build_trust = Some(trust);
        }
        let mut publishers = configured.as_slice().to_vec();
        publishers.push(publisher);
        save(
            image,
            configured.with_publishers(publishers)?,
            &[],
            registered,
        )
    })
}

fn check_new_publisher(image: &Image, configured: &Publishers, name: &str) -> Result<()> {
    ensure!(
        configured.get(name).is_none(),
        "publisher {name} is already configured"
    );
    if configured.release_profile().is_some() {
        let state = image.state()?;
        ensure!(
            !state.settings.profile_packages.is_empty(),
            "install the signed profile composition before adding a local publisher"
        );
        image.verify_catalog_archives(&state)?;
    }
    Ok(())
}

/// Move one or more configured publishers to authenticated replacement caches.
pub(crate) fn set_publisher_repositories(
    target: &(impl PublisherTarget + ?Sized),
    replacements: &[(String, PathBuf)],
) -> Result<()> {
    ensure!(
        !replacements.is_empty(),
        "specify at least one repository to change"
    );
    target.edit(&mut |image, registered| replace_repositories(image, replacements, registered))
}

/// An installed package that the target track offers only in an older
/// version, or not at all.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub(crate) struct TrackDowngrade {
    pub name: String,
    pub installed: String,
    /// The newest version the target track offers.
    pub available: Option<String>,
}

impl std::fmt::Display for TrackDowngrade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.available {
            Some(available) => write!(f, "{} {} -> {available}", self.name, self.installed),
            None => write!(f, "{} {} -> (not offered)", self.name, self.installed),
        }
    }
}

/// A request to make a publisher follow another track.
pub(crate) struct TrackSwitch<'a> {
    pub name: &'a str,
    pub track: &'a Track,
    /// A repository or synchronized mirror cache of the track.
    pub repo: &'a Path,
    pub allow_downgrade: bool,
    /// Report the downgrades without changing the image.
    pub dry_run: bool,
}

/// Make a publisher follow another track from a repository or mirror cache
/// of it, and report the installed packages the new track would move to an
/// older version or drop. A downgrade usually means the target track lacks
/// a fix the current one has, so it is refused without `allow_downgrade`.
///
/// Installed packages stay as they are until the next upgrade moves them to
/// the new track. Until then the image keeps its archived catalog of the old
/// track, so verification and repair keep working.
pub(crate) fn set_publisher_track(
    target: &(impl PublisherTarget + ?Sized),
    switch: &TrackSwitch<'_>,
) -> Result<Vec<TrackDowngrade>> {
    let mut report = Vec::new();
    target.edit(&mut |image, registered| {
        let state = image.state()?;
        let mut publishers = state.publishers.as_slice().to_vec();
        let index = position(&publishers, switch.name)?;
        ensure!(
            index == 0 || index >= state.publishers.signed_publishers().len(),
            "{} is a signed companion of the release profile, which pins its catalog",
            switch.name
        );
        let publisher = &mut publishers[index];
        ensure!(
            publisher.git.is_none(),
            "{} is a Git publisher, which has no tracks",
            switch.name
        );
        publisher.repo = canonical_repo(switch.repo)?;
        publisher.track = switch.track.clone();
        let publisher = &publishers[index];
        let (catalog, hash) =
            read_current_catalog(&publisher.repo, &publisher.name, &publisher.key)
                .with_context(|| format!("reading the catalog of track {}", switch.track))?;
        catalog
            .checkpoint(hash)
            .check_follows(
                state.settings.catalog_checkpoints.get(switch.name),
                &publisher.track,
            )
            .with_context(|| format!("checking the catalog of track {}", switch.track))?;
        if let Some(trust) = &publisher.build_trust {
            for key in catalog.publisher_keys() {
                trust.check_publisher_key(&key)?;
            }
        }
        let publishers = state.publishers.with_publishers(publishers)?;
        // The new track must sign the profile the image follows, and its
        // composition decides the versions of the packages it protects.
        let profile = if index == 0 {
            publishers.select_profile(state.settings.selection(), None, None)?
        } else {
            None
        };
        report = track_downgrades(
            &catalog,
            profile.as_ref().map(|profile| &profile.record),
            &state,
            switch.name,
        )?;
        if !report.is_empty() && !switch.allow_downgrade && !switch.dry_run {
            let list = report.iter().map(ToString::to_string).collect::<Vec<_>>();
            bail!(
                "track {} offers older versions of {} installed package(s), which usually means it lacks their fixes; pass --allow-downgrade to switch anyway:\n  {}",
                switch.track,
                report.len(),
                list.join("\n  ")
            );
        }
        if switch.dry_run {
            return Ok(());
        }
        save(image, publishers, &[], registered)
    })?;
    Ok(report)
}

/// The installed packages of `publisher` that `catalog`, under its signed
/// `profile` if the image follows one, offers only in an older version or
/// not at all. A package ID both tracks offer must be the same package in
/// both.
fn track_downgrades(
    catalog: &Catalog,
    profile: Option<&ReleaseProfile>,
    state: &State,
    publisher: &str,
) -> Result<Vec<TrackDowngrade>> {
    let offered = catalog.offered_versions(profile)?;
    let mut downgrades = Vec::new();
    for (name, installed) in &state.installed {
        let package = &installed.published;
        if package.manifest.publisher != publisher {
            continue;
        }
        ensure!(
            !catalog.has_record(&package.manifest.id()) || catalog.check_installed(package).is_ok(),
            "{} differs from the installed package of the same ID",
            package.manifest.id()
        );
        let version = &package.manifest.version;
        let available = offered.get(name.as_str());
        if available.is_none_or(|available| available.semantic() < version.semantic()) {
            downgrades.push(TrackDowngrade {
                name: name.clone(),
                installed: version.to_string(),
                available: available.map(ToString::to_string),
            });
        }
    }
    Ok(downgrades)
}

fn replace_repositories(
    image: &mut Image,
    replacements: &[(String, PathBuf)],
    registered: bool,
) -> Result<()> {
    let state = image.state()?;
    let mut publishers = state.publishers.as_slice().to_vec();
    let mut specified = BTreeSet::new();
    let mut changed = BTreeSet::new();
    for (name, repo) in replacements {
        ensure!(
            specified.insert(name),
            "duplicate repository for publisher {name}"
        );
        let index = position(&publishers, name)?;
        let publisher = &mut publishers[index];
        let repo = canonical_repo(repo)?;
        if publisher.repo != repo {
            publisher.repo = repo;
            changed.insert(name);
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    let publishers = state.publishers.with_publishers(publishers)?;
    let profile = publishers.select_profile(
        state.settings.selection(),
        state.settings.bootstrap_catalog.as_deref(),
        None,
    )?;
    for publisher in publishers.as_slice() {
        if profile.is_none() && !changed.contains(&publisher.name) {
            continue;
        }
        let pin = profile
            .as_ref()
            .and_then(|profile| profile.pin(&publisher.name));
        let check = || {
            let (catalog, hash) =
                read_selected_catalog(&publisher.repo, &publisher.name, &publisher.key, pin)?;
            image.check_repository_candidate(
                &state,
                publisher,
                &catalog,
                &catalog.checkpoint(hash),
            )?;
            let policies = publisher
                .build_trust
                .iter()
                .chain(pin.and_then(|pin| pin.build_trust.as_ref()));
            for trust in policies {
                for key in catalog.publisher_keys() {
                    trust.check_publisher_key(&key)?;
                }
            }
            for (name, package) in &state.installed {
                if package.published.manifest.publisher == publisher.name {
                    package.verify(name, &publishers)?;
                    catalog
                        .check_installed(&package.published)
                        .with_context(|| format!("checking installed package {name}"))?;
                }
            }
            Ok::<(), anyhow::Error>(())
        };
        check().with_context(|| format!("checking replacement catalog for {}", publisher.name))?;
    }
    save(image, publishers, &[], registered)
}

/// Replace the locally provisioned builder policy. Audit installed packages
/// first unless the administrator explicitly scopes the change to future plans.
pub(crate) fn set_publisher_build_trust(
    target: &(impl PublisherTarget + ?Sized),
    name: &str,
    policy: &Path,
    future_only: bool,
) -> Result<()> {
    target.edit(&mut |image, registered| {
        replace_build_trust(image, name, policy, future_only, registered)
    })
}

fn replace_build_trust(
    image: &mut Image,
    name: &str,
    policy: &Path,
    future_only: bool,
    registered: bool,
) -> Result<()> {
    let state = image.state()?;
    let mut publishers = state.publishers.as_slice().to_vec();
    let publisher = &mut publishers[position(state.publishers.as_slice(), name)?];
    let trust = read_build_trust(policy)?.load(&publisher.key)?;
    let receipts = if future_only {
        Vec::new()
    } else {
        let profile = catalogs::read_profile(&image.db, &state)?;
        let audit = audit(image, &state, publisher, profile.as_ref(), &trust, true)?;
        ensure!(
            audit.failures.is_empty(),
            "installed build audit failed for {name}\n{}",
            audit.failures.join("\n")
        );
        audit.receipts
    };
    if publisher.build_trust.as_ref() != Some(&trust) {
        publisher.build_trust = Some(trust);
        save(
            image,
            state.publishers.with_publishers(publishers)?,
            &receipts,
            registered,
        )?;
    } else if !receipts.is_empty() {
        let tx = image.db.transaction()?;
        builds::save_audit(&tx, &state.publishers, &state.settings, &receipts)?;
        tx.commit()?;
    }
    Ok(())
}

pub(crate) fn audit_publisher_builds(root: &Path, name: &str) -> Result<BuildAudit> {
    let image = Image::open_query(root)?;
    image.require_clean()?;
    let state = image.state()?;
    let publisher = state
        .publishers
        .get(name)
        .with_context(|| format!("publisher {name} is not configured"))?;
    let profile = catalogs::read_profile(&image.db, &state)?;
    if let Some(signed) = profile
        .as_ref()
        .and_then(|profile| profile.companions.iter().find(|pin| pin.publisher == name))
        .and_then(|pin| pin.build_trust.as_ref())
    {
        let mut policies = vec![signed];
        if let Some(local) = publisher
            .build_trust
            .as_ref()
            .filter(|local| *local != signed)
        {
            policies.push(local);
        }
        let (mut audit, missing) =
            audit_archived(&image, &state, publisher, profile.as_ref(), &policies)?;
        audit.failures.extend(missing.into_iter().map(|package| {
            format!(
                "missing archived build evidence for {}",
                package.manifest.id()
            )
        }));
        return Ok(audit);
    }
    let trust = publisher.build_trust.as_ref().with_context(|| {
        format!("publisher {name} has no local or archived signed build trust policy")
    })?;
    audit(&image, &state, publisher, profile.as_ref(), trust, false)
}

fn audit(
    image: &Image,
    state: &State,
    publisher: &Publisher,
    profile: Option<&ReleaseProfile>,
    trust: &BuildTrust,
    check_current: bool,
) -> Result<BuildAudit> {
    let (mut audit, missing) = audit_archived(image, state, publisher, profile, &[trust])?;
    if check_current || !missing.is_empty() {
        let repository_audit = || {
            let pins = image.release_pins(&state.publishers, &state.settings)?;
            audit_installed_builds(
                &publisher.repo,
                &publisher.name,
                &publisher.key,
                pins.get(&publisher.name),
                |next| image.check_catalog(&state.publishers, &state.settings, publisher, next),
                trust,
                missing.iter().copied(),
            )
        };
        match repository_audit() {
            Ok(found) => {
                audit.verified += found.verified;
                audit.failures.extend(found.failures);
                audit.receipts = found.receipts;
            }
            Err(error) if check_current => return Err(error),
            Err(error) => audit.failures.extend(missing.iter().map(|package| {
                format!(
                    "checking repository build evidence for {}: {error:#}",
                    package.manifest.id()
                )
            })),
        }
    }
    Ok(audit)
}

fn audit_archived<'a>(
    image: &Image,
    state: &'a State,
    publisher: &Publisher,
    profile: Option<&ReleaseProfile>,
    policies: &[&BuildTrust],
) -> Result<(BuildAudit, Vec<&'a Published>)> {
    let mut audit = BuildAudit::default();
    let mut installed = state
        .installed
        .values()
        .map(|package| &package.published)
        .filter(|package| package.manifest.publisher == publisher.name)
        .peekable();
    let mut missing = Vec::new();
    if installed.peek().is_none() {
        return Ok((audit, missing));
    }
    let (applied, applied_hash) = catalogs::read_applied(&image.db, state, publisher, profile)?
        .with_context(|| {
            format!(
                "missing catalog checkpoint for installed publisher {}",
                publisher.name
            )
        })?;
    let archive = builds::exists(&image.db)?;
    let mut supplemental = None;
    for package in installed {
        if !archive {
            missing.push(package);
            continue;
        }
        let result = match builds::read(&image.db, &package.sha256) {
            Ok(None) => {
                missing.push(package);
                continue;
            }
            Ok(Some((receipt, bytes))) => (|| {
                let (catalog, expected) = if let Some(hash) = applied.check_installed(package)? {
                    (&applied, hash)
                } else {
                    if supplemental.is_none() {
                        let found = builds::admission_catalog(&image.db, publisher)?;
                        if let Some((catalog, hash)) = &found
                            && hash != applied_hash
                        {
                            applied.check_successor(catalog).context(
                                "checking archived build admission against the applied catalog",
                            )?;
                        }
                        supplemental = Some(found);
                    }
                    let Some((catalog, _)) = supplemental.as_ref().and_then(Option::as_ref) else {
                        return Ok(false);
                    };
                    let hash = catalog
                        .check_installed(package)?
                        .context("no signed catalog admission for archived build attestation")?;
                    (catalog, hash)
                };
                receipt.check_attestation(expected)?;
                let publisher_keys = catalog.publisher_keys();
                policies.iter().try_for_each(|trust| {
                    for key in &publisher_keys {
                        trust.check_publisher_key(key)?;
                    }
                    receipt.verify(&bytes, package, &publisher.key, trust)
                })?;
                Ok(true)
            })(),
            Err(error) => Err(error),
        };
        match result {
            Ok(true) => audit.verified += 1,
            Ok(false) => missing.push(package),
            Err(error) => audit.failures.push(format!(
                "checking archived build evidence for {}: {error:#}",
                package.manifest.id()
            )),
        }
    }
    Ok((audit, missing))
}

pub(crate) fn prefer_publisher(target: &(impl PublisherTarget + ?Sized), name: &str) -> Result<()> {
    target.edit(&mut |image, registered| {
        let configured = image.publishers()?;
        let mut publishers = configured.as_slice().to_vec();
        let position = position(&publishers, name)?;
        let first = configured.signed_publishers().len();
        ensure!(
            position >= first,
            "the signed release profile fixes this image's publishers and their order"
        );
        if position == first {
            return Ok(());
        }
        publishers[first..=position].rotate_right(1);
        save(
            image,
            configured.with_publishers(publishers)?,
            &[],
            registered,
        )
    })
}

pub(crate) fn remove_publisher(target: &(impl PublisherTarget + ?Sized), name: &str) -> Result<()> {
    target.edit(&mut |image, registered| remove(image, name, registered))
}

/// Remove a publisher that no installed package comes from.
fn remove(image: &mut Image, name: &str, registered: bool) -> Result<()> {
    let configured = image.publishers()?;
    let mut publishers = configured.as_slice().to_vec();
    let position = position(&publishers, name)?;
    ensure!(
        position >= configured.signed_publishers().len(),
        "the signed release profile fixes this image's publishers and their order"
    );
    ensure!(
        publishers.len() > 1,
        "cannot remove the image's last publisher"
    );
    for (package_name, package) in image.installed()? {
        package.verify(&package_name, &configured)?;
        ensure!(
            package.published.manifest.publisher != name,
            "cannot remove publisher {name} while {package_name} is installed"
        );
    }
    publishers.remove(position);
    save(
        image,
        configured.with_publishers(publishers)?,
        &[],
        registered,
    )
}

fn position(publishers: &[Publisher], name: &str) -> Result<usize> {
    validate_publisher(name)?;
    publishers
        .iter()
        .position(|publisher| publisher.name == name)
        .with_context(|| format!("publisher {name} is not configured"))
}

fn save(
    image: &mut Image,
    publishers: Publishers,
    receipts: &[BuildReceipt],
    registered: bool,
) -> Result<()> {
    let mut settings = image.settings()?;
    if registered {
        // A snapshot taken before this edit must fail the boot parent revision check.
        settings.boot_revision = Some(settings.boot_revision());
        settings.revision = settings.next_revision()?;
    }
    settings
        .catalog_checkpoints
        .retain(|name, _| publishers.get(name).is_some());
    settings
        .dormant_configs
        .retain(|_, config| publishers.get(&config.publisher).is_some());
    settings.publisher_generation = settings
        .publisher_generation
        .checked_add(1)
        .context("publisher generation exhausted")?;
    let tx = image.db.transaction()?;
    builds::save_audit(&tx, &publishers, &settings, receipts)?;
    builds::retain_admission(&tx, &publishers)?;
    catalogs::retain(&tx, &settings)?;
    tx.execute(
        "UPDATE publishers SET data=?1 WHERE id=1",
        [serde_json::to_string(&publishers)?],
    )?;
    tx.execute(
        "UPDATE image SET data=?1 WHERE id=1",
        [serde_json::to_string(&settings)?],
    )?;
    tx.commit()?;
    Ok(())
}

mod elf;

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fs::{self, File},
    io::Seek,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{
    boot::usr_index,
    image::{
        Image, Managed, Publisher, Settings, State, StateDelta, accounts,
        root::{self, DirSyncs, Fingerprint, ReplacementSource, Root},
    },
    model::{Node, Recorded, copy_payload, digest_reader, validate_digest},
    parallel,
    plan::{Plan, Write, build, config_update_prefix, hardlink_groups, pending_repairs},
    repo::{
        BuildReceipt, Published,
        release::{ArchiveCache, DeltaBase, fetch_payloads},
    },
    systemd::{self, Action as SystemdAction},
    triggers,
    verify::{Checked, Contents, check_transaction_state, manifest_paths_since},
};

const JOURNAL_FORMAT: u32 = 1;

/// What a pending transaction does, written once when it starts. Its
/// progress is kept apart, so that each step rewrites only a small record.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    format: u32,
    /// The SHA-256 of the recorded plan text, which names the transaction.
    id: String,
    plan: Recorded<Plan>,
    /// The next state as changes to the committed revision it replaces.
    next: Recorded<StateDelta>,
    /// The SHA-256 of the recorded `next` text.
    state_sha256: String,
}

impl Journal {
    /// The plan, once the journal's format and digests check out.
    fn recorded_plan(&self) -> Result<&Plan> {
        ensure!(
            self.format == JOURNAL_FORMAT,
            "unsupported transaction journal format {}",
            self.format
        );
        ensure!(
            self.plan.sha256() == self.id,
            "journaled plan digest mismatch"
        );
        ensure!(
            self.next.sha256() == self.state_sha256,
            "journaled image state digest mismatch"
        );
        Ok(&self.plan)
    }
}

/// How far a pending transaction has come, rewritten after every step.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Progress {
    forward: Steps,
    /// Progress of an abort. Once recorded, the transaction only goes back:
    /// resume and abort both finish returning to the committed revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    abort: Option<Steps>,
}

impl Progress {
    /// The steps of the direction the transaction now runs in.
    fn current(&mut self) -> &mut Steps {
        self.abort.as_mut().unwrap_or(&mut self.forward)
    }
}

/// The steps that a transaction, or its abort, has completed.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Steps {
    /// Every journaled path is in its new state, or for an abort, back in
    /// its state before the transaction.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    files_ready: bool,
    /// Live service jobs that run around the writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live_jobs: Option<systemd::LiveJobs>,
    /// How many of the plan's triggers have run and published their outputs.
    #[serde(default, skip_serializing_if = "is_zero")]
    triggers_done: usize,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// The journal under the mode its transaction runs in.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum JournalRecord {
    Live(Box<Journal>),
    Journaled(Box<Journal>),
}

impl JournalRecord {
    fn journal(&self) -> &Journal {
        match self {
            Self::Journaled(journal) | Self::Live(journal) => journal,
        }
    }
}

struct PendingRecord {
    record: JournalRecord,
    progress: Progress,
}

struct PendingWork<'a> {
    id: &'a str,
    writes: &'a [Write],
    next: &'a StateDelta,
    systemd: &'a [SystemdAction],
    files_ready: bool,
}

impl PendingRecord {
    fn is_live(&self) -> bool {
        matches!(self.record, JournalRecord::Live(_))
    }

    fn journal(&self) -> &Journal {
        self.record.journal()
    }

    fn aborting(&self) -> bool {
        self.progress.abort.is_some()
    }

    fn work(&self) -> PendingWork<'_> {
        let journal = self.journal();
        PendingWork {
            id: &journal.id,
            writes: &journal.plan.writes,
            next: &journal.next,
            systemd: &journal.plan.systemd,
            files_ready: self.progress.forward.files_ready,
        }
    }

    fn recorded_plan(&self) -> Result<&Plan> {
        self.journal().recorded_plan()
    }
}

/// The pending record that a transaction from `base` to `next` keeps, with
/// every optional progress field set, for the record shape tests.
#[cfg(test)]
pub(crate) fn sample_pending_record(
    plan: Plan,
    base: &State,
    next: &State,
) -> Result<serde_json::Value> {
    let plan = Recorded::new(plan)?;
    let next = Recorded::new(StateDelta::between(base, next))?;
    let journal = Journal {
        format: JOURNAL_FORMAT,
        id: plan.sha256(),
        state_sha256: next.sha256(),
        plan,
        next,
    };
    let steps = Steps {
        files_ready: true,
        live_jobs: None,
        triggers_done: 1,
    };
    let progress = Progress {
        forward: steps.clone(),
        abort: Some(steps),
    };
    Ok(serde_json::json!({
        "data": JournalRecord::Journaled(Box::new(journal)),
        "progress": progress,
    }))
}

/// The pending transaction of an image, if any.
///
/// The journal's format is checked before the rest is decoded, so a journal
/// that another CPS version wrote is reported as such, with its plan ID,
/// rather than as a decoding error.
fn pending_record(image: &Image) -> Result<Option<PendingRecord>> {
    let Some((record, progress)) = image.pending::<serde_json::Value, serde_json::Value>()? else {
        return Ok(None);
    };
    let journal = record
        .as_object()
        .filter(|record| record.len() == 1)
        .and_then(|record| record.values().next())
        .context("unrecognized pending transaction record")?;
    let format = journal.get("format").and_then(serde_json::Value::as_u64);
    let id = journal
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    if format != Some(u64::from(JOURNAL_FORMAT)) {
        anyhow::bail!(
            "pending transaction {id} was journaled in format {} and this cps reads format \
             {JOURNAL_FORMAT}; finish or abort it with the cps that started it",
            format.map_or_else(|| "unknown".to_owned(), |format| format.to_string())
        );
    }
    let decode = || -> Result<_> {
        Ok(PendingRecord {
            record: serde_json::from_value(record)?,
            progress: serde_json::from_value(progress)?,
        })
    };
    decode()
        .map(Some)
        .with_context(|| format!("reading pending transaction {id}"))
}

#[derive(Debug, Serialize)]
pub(crate) struct TransactionStatus {
    pub revision: u64,
    /// Preserved configuration files with a vendor copy to review.
    pub config_updates: Vec<String>,
    pub pending: Option<PendingTransaction>,
    /// The signed release whose composition the image protects.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<crate::image::ReleaseIdentity>,
}

#[derive(Debug, Serialize)]
pub(crate) struct PendingTransaction {
    pub plan_id: String,
    pub target_revision: u64,
    pub files_ready: bool,
    pub plan_summary: String,
    pub live: bool,
    /// An abort has started and must be finished.
    pub aborting: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TransactionPhase {
    Planned,
    PayloadValidated,
    Blocked,
    Applying,
    Aborting,
    Applied,
    Superseded,
    PreparedForBoot,
    StagedForBoot,
    TrialBoot,
    BootedKnownGood,
    InactiveBootEnvironment,
}

#[derive(Debug, Serialize)]
pub(crate) struct TransactionProgress {
    pub plan_id: String,
    pub phase: TransactionPhase,
    /// Committed revision, or the recorded transaction revision if already applied.
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_environment: Option<String>,
}

pub(crate) fn transaction_status(path: &Path) -> Result<TransactionStatus> {
    let image = Image::open_query(path)?;
    let settings = image.settings()?;
    let pending = pending_record(&image)?
        .map(|pending| -> Result<_> {
            let plan_summary = pending.recorded_plan()?.summary();
            let work = pending.work();
            validate_digest(work.id)?;
            ensure!(
                settings.id == work.next.settings.id,
                "pending transaction targets a different image"
            );
            Ok(PendingTransaction {
                plan_id: work.id.to_owned(),
                target_revision: work.next.settings.revision,
                files_ready: work.files_ready,
                plan_summary,
                live: pending.is_live(),
                aborting: pending.aborting(),
            })
        })
        .transpose()?;
    Ok(TransactionStatus {
        revision: settings.revision,
        config_updates: settings.config_updates.into_keys().collect(),
        pending,
        release: settings.release,
    })
}

/// Report progress for the exact saved plan, optionally checking cached payloads now.
pub(crate) fn transaction_progress(
    path: &Path,
    plan: &Plan,
    validate: bool,
) -> Result<TransactionProgress> {
    let image = Image::open_query(path)?;
    let settings = image.settings()?;
    let plan_id = plan.id()?;
    let (phase, revision) = if let Some(revision) = image.applied(&plan_id)? {
        (TransactionPhase::Applied, revision)
    } else {
        ensure!(settings.id == plan.image, "plan targets a different image");
        let status = match pending_record(&image)? {
            Some(pending) => {
                pending.recorded_plan()?;
                let work = pending.work();
                validate_digest(work.id)?;
                ensure!(
                    settings.id == work.next.settings.id,
                    "pending transaction targets a different image"
                );
                if work.id == plan_id && pending.aborting() {
                    TransactionPhase::Aborting
                } else if work.id == plan_id {
                    TransactionPhase::Applying
                } else {
                    TransactionPhase::Blocked
                }
            }
            None if check_plan_revision(&settings, plan).is_err() => TransactionPhase::Superseded,
            None if validate => {
                validate_in_image(&image, plan)?;
                TransactionPhase::PayloadValidated
            }
            None => TransactionPhase::Planned,
        };
        (status, settings.revision)
    };
    Ok(TransactionProgress {
        plan_id,
        phase,
        revision,
        boot_environment: None,
    })
}

struct OwnedPayload<'a> {
    node: &'a Node,
    package: &'a Published,
    base: Option<DeltaBase<'a>>,
}

type PublisherPayloads<'a> = (&'a Publisher, BTreeMap<&'a str, OwnedPayload<'a>>);

pub(crate) fn apply(path: &Path, plan: &Plan) -> Result<u64> {
    apply_inactive(path, plan, triggers::Sandbox::default())
}

pub(crate) fn apply_inactive(path: &Path, plan: &Plan, sandbox: triggers::Sandbox) -> Result<u64> {
    apply_to_image(open_inactive(path, sandbox)?, plan, None, |_| {})
}

fn open_inactive(path: &Path, sandbox: triggers::Sandbox) -> Result<Image> {
    let mut image = Image::open_for_apply(path)?;
    image.trigger_sandbox = sandbox;
    Ok(image)
}

#[derive(Debug)]
pub(crate) struct PublisherFetchError(pub(crate) String);

impl std::fmt::Display for PublisherFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "preparing payloads from {}", self.0)
    }
}

impl std::error::Error for PublisherFetchError {}

pub(crate) fn fetch_plan(path: &Path, plan: &Plan) -> Result<usize> {
    fetch_plan_with_archives(path, plan, &[])
}

/// Fetch verified plan payloads and recover exact historical pins from provisioned archives.
pub(crate) fn fetch_plan_with_archives(
    path: &Path,
    plan: &Plan,
    archive_caches: &[(String, PathBuf)],
) -> Result<usize> {
    let image = Image::open_query(path)?;
    image.require_clean()?;
    ensure!(
        plan.image == image.settings()?.id,
        "plan targets a different image"
    );
    if image.applied(&plan.id()?)?.is_some() {
        return Ok(0);
    }
    let state = image.state()?;
    check_plan_revision(&state.settings, plan)?;
    let mut archives = BTreeMap::<_, Vec<_>>::new();
    for (name, path) in archive_caches {
        let publisher = state
            .publishers
            .get(name)
            .with_context(|| format!("archive publisher {name} is not configured"))?;
        archives.entry(name.as_str()).or_default().push(
            ArchiveCache::open(path, publisher)
                .with_context(|| format!("opening archive cache {}", path.display()))?,
        );
    }
    for publisher in state.publishers.as_slice() {
        let pin = plan.catalogs.get(&publisher.name).map(String::as_str);
        if let Some(archive) = archives
            .get(publisher.name.as_str())
            .into_iter()
            .flatten()
            .find(|archive| Some(archive.pin()) == pin)
        {
            archive.restore_metadata(publisher).with_context(|| {
                format!("restoring pinned catalog metadata for {}", publisher.name)
            })?;
        }
    }
    let (checked, next, _) = check_plan(&image, state, plan)?;
    if checked.config_update_revision.is_some() {
        return Ok(0);
    }
    let mut count = 0;
    for (publisher, mut blobs) in payload_sources(&checked.writes, &next)? {
        count += blobs.len();
        for archive in archives.get(publisher.name.as_str()).into_iter().flatten() {
            let mut matches = BTreeMap::new();
            let mut packages = BTreeMap::new();
            for (&hash, payload) in &blobs {
                let covered = match packages.entry(payload.package.manifest.name.as_str()) {
                    Entry::Occupied(entry) => *entry.get(),
                    Entry::Vacant(entry) => *entry.insert(archive.covers(payload.package)?),
                };
                if covered {
                    matches.insert(hash, payload.node);
                }
            }
            for hash in matches.keys() {
                blobs.remove(hash);
            }
            archive.restore(publisher, matches)?;
        }
        let blobs = blobs.into_iter().map(|(hash, payload)| {
            let Node::File { size, .. } = payload.node else {
                unreachable!("payloads contain only files");
            };
            (hash, *size, payload.base)
        });
        fetch_payloads(publisher, &image.root, blobs)
            .with_context(|| PublisherFetchError(publisher.name.clone()))?;
    }
    Ok(count)
}

fn check_plan(
    image: &Image,
    state: State,
    plan: &Plan,
) -> Result<(Plan, State, Vec<BuildReceipt>)> {
    check_plan_revision(&state.settings, plan)?;
    let (checked, next, receipts) = build(
        image,
        state,
        plan.request.clone(),
        Some(plan),
        plan.install_recommends,
    )?;
    ensure!(
        &checked == plan,
        "saved plan differs from the verified plan; generate a new plan"
    );
    Ok((checked, next, receipts))
}

fn check_plan_revision(settings: &Settings, plan: &Plan) -> Result<()> {
    ensure!(
        plan.base_revision == settings.revision,
        "stale plan for revision {}; image is at revision {}",
        plan.base_revision,
        settings.revision
    );
    plan.check_publisher_generation(settings)
}

/// Check a saved plan against cached payloads using disposable image-local staging.
pub(crate) fn validate_plan(path: &Path, plan: &Plan) -> Result<()> {
    let image = Image::open_query(path)?;
    validate_in_image(&image, plan)
}

fn validate_in_image(image: &Image, plan: &Plan) -> Result<()> {
    image.require_clean()?;
    let state = image.state()?;
    ensure!(
        plan.image == state.settings.id,
        "plan targets a different image"
    );
    let check_elf = elf::applies(plan, &state);
    let base = state.clone();
    let (checked, next, _) = check_plan(image, state, plan)?;
    let records = image.file_records(None)?;
    let drift = check_drift(image, &checked, &next, &base, &records)?;
    let parent = image.stage()?;
    let scratch = tempfile::tempdir_in(Root::fd_path(parent.as_file()))?;
    let stage = Root::open(scratch.path())?;
    prepare(&image.root, &stage, &checked, &next)?;
    if check_elf {
        let known = elf::Known::new(&records, &drift, &checked);
        elf::check(
            &image.root,
            stage.as_file(),
            &checked,
            &base.paths,
            &next,
            &known,
        )?;
    }
    Ok(())
}

/// Cache readiness for the file payloads a plan requires.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PayloadCacheStatus {
    pub payloads_cached: bool,
    pub download_bytes: u64,
}

/// Report whether every file payload needed by `plan` is already present and
/// verified in its local publisher cache, and the total byte count remaining
/// to download.
pub(crate) fn payload_cache_status(plan: &Plan, state: &State) -> Result<PayloadCacheStatus> {
    if plan.config_update_revision.is_some() {
        return Ok(PayloadCacheStatus {
            payloads_cached: true,
            download_bytes: 0,
        });
    }
    let mut payloads_cached = true;
    let mut download_bytes: u64 = 0;
    for (publisher, blobs) in payload_sources(&plan.writes, state)? {
        let items: Vec<(&str, u64)> = blobs
            .iter()
            .map(|(&hash, payload)| {
                let Node::File { size, .. } = payload.node else {
                    unreachable!("payloads contain only files");
                };
                (hash, *size)
            })
            .collect();
        if !publisher.repo.try_exists()? {
            payloads_cached = false;
            for &(_, size) in &items {
                download_bytes = download_bytes.saturating_add(size);
            }
            continue;
        }
        let store = crate::repo::release::pack_cache::PayloadStore::open(&publisher.repo)?;
        for ((_, size), present) in items.iter().zip(store.check_blobs(&items)?) {
            if !present {
                payloads_cached = false;
                download_bytes = download_bytes.saturating_add(*size);
            }
        }
    }
    Ok(PayloadCacheStatus {
        payloads_cached,
        download_bytes,
    })
}

pub(crate) fn validate_cached_payloads(plan: &Plan, state: &State) -> Result<()> {
    let mut unavailable = Vec::new();
    for (publisher, blobs) in payload_sources(&plan.writes, state)? {
        let items: Vec<(&str, u64)> = blobs
            .iter()
            .map(|(&hash, payload)| {
                let Node::File { size, .. } = payload.node else {
                    unreachable!("payloads contain only files");
                };
                (hash, *size)
            })
            .collect();
        if !publisher.repo.try_exists()? {
            for (hash, _) in items {
                unavailable.push(format!("{} {hash}", publisher.name));
            }
            continue;
        }
        let store = crate::repo::release::pack_cache::PayloadStore::open(&publisher.repo)?;
        for ((hash, _), present) in items.iter().zip(store.check_blobs(&items)?) {
            if !present {
                unavailable.push(format!("{} {hash}", publisher.name));
            }
        }
    }
    ensure!(
        unavailable.is_empty(),
        "missing or damaged bundle payloads:\n{}",
        unavailable.join("\n")
    );
    Ok(())
}

#[cfg(test)]
pub(crate) fn apply_with(path: &Path, plan: &Plan, after_write: impl FnMut(&Write)) -> Result<u64> {
    apply_to_image(Image::open_for_apply(path)?, plan, None, after_write)
}

pub(crate) fn apply_live(
    image: Image,
    plan: &Plan,
    stage_packages: &BTreeSet<String>,
) -> Result<u64> {
    apply_to_image(image, plan, Some(stage_packages), |_| {})
}

pub(crate) fn apply_to_image(
    mut image: Image,
    plan: &Plan,
    live: Option<&BTreeSet<String>>,
    after_write: impl FnMut(&Write),
) -> Result<u64> {
    let id = plan.id()?;
    ensure!(
        plan.image == image.settings()?.id,
        "plan targets a different image"
    );
    if let Some(pending) = pending_record(&image)? {
        ensure!(
            pending.work().id == id,
            "a different plan is pending; use cps status to identify it"
        );
        ensure!(
            !pending.aborting(),
            "this plan is being aborted; finish with cps abort, then apply it again"
        );
        let state = image.state()?;
        return resume_pending(
            &mut image,
            &state,
            pending,
            live.is_some(),
            None,
            after_write,
        );
    }
    if let Some(revision) = image.applied(&id)? {
        discard_stage(&image);
        return Ok(revision);
    }
    let state = image.state()?;
    let check_elf = elf::applies(plan, &state);
    let base = state.clone();
    let (checked, mut next, receipts) = check_plan(&image, state, plan)?;
    let records = image.file_records(None)?;
    let drift = check_drift(&image, &checked, &next, &base, &records)?;
    let stage = image.stage()?;
    let after = if let Some(stage_packages) = live {
        check_live_plan(&image.root, &checked, stage_packages)?;
        next.settings.boot_revision = base.settings.boot_revision_after(next.settings.revision);
        AfterFiles::Live(systemd::LiveServices::plan(&checked, &base, &next).active_jobs()?)
    } else {
        AfterFiles::offline(&image, &checked)?
    };
    if triggers::needs_sandbox(&checked.triggers, &next)? {
        triggers::check_sandbox(image.trigger_sandbox, &image.root)?;
    }
    let staged = prepare(&image.root, &stage, &checked, &next)?;
    let mut learned = Vec::new();
    if check_elf {
        let known = elf::Known::new(&records, &drift, &checked);
        learned = elf::check(
            &image.root,
            stage.as_file(),
            &checked,
            &base.paths,
            &next,
            &known,
        )?;
    }
    let repo_backed = !checked.catalogs.is_empty();
    let next_record = Recorded::new(StateDelta::between(&base, &next))?;
    let plan_record = Recorded::new(checked)?;
    ensure!(
        plan_record.sha256() == id,
        "verified plan does not serialize to its ID"
    );
    let journal = Box::new(Journal {
        format: JOURNAL_FORMAT,
        id,
        plan: plan_record,
        state_sha256: next_record.sha256(),
        next: next_record,
    });
    let pending = PendingRecord {
        record: if live.is_some() {
            JournalRecord::Live(journal)
        } else {
            JournalRecord::Journaled(journal)
        },
        progress: Progress {
            forward: Steps {
                live_jobs: match &after {
                    AfterFiles::Live(jobs) => Some(jobs.clone()),
                    _ => None,
                },
                ..Steps::default()
            },
            abort: None,
        },
    };
    // Fingerprints and ELF metadata learned above join the pending record's
    // SQLite transaction rather than costing syncs of their own.
    let files = crate::image::FileUpdates {
        observed: Some(&drift.observed),
        stale: Some(&drift.stale),
        elf: learned,
    };
    image.record_pending(
        &pending.record,
        &pending.progress,
        &next,
        &receipts,
        repo_backed,
        &files,
    )?;
    let transaction = Transaction {
        base: &base,
        next: &next,
        staged: Some(&staged),
    };
    finish(
        &mut image,
        &stage,
        pending,
        transaction,
        after,
        None,
        after_write,
    )
}

/// Check that paths the plan leaves unchanged still match their manifests.
///
/// Files whose recorded fingerprint still matches are trusted; the rest are
/// hashed. The result carries new fingerprints to record.
fn check_drift(
    image: &Image,
    plan: &Plan,
    next: &State,
    base: &State,
    records: &crate::image::FileRecords,
) -> Result<Checked> {
    if !plan.request.checks_drift() {
        return Ok(Checked {
            findings: Vec::new(),
            observed: BTreeMap::new(),
            stale: BTreeSet::new(),
        });
    }
    let changed = changed_paths(plan);
    let mounts = image.trigger_sandbox.mounts();
    let checked = check_transaction_state(
        &image.root,
        next,
        Contents::Fingerprints(records),
        &base.installed,
        |path| !changed.contains(path) && !mounts.contains(&path),
    )?;
    if let Some(finding) = checked.errors().next() {
        anyhow::bail!(
            "pre-existing drift at {}; repair the image before applying the transaction",
            finding.message
        );
    }
    Ok(checked)
}

fn changed_paths(plan: &Plan) -> BTreeSet<&str> {
    plan.writes
        .iter()
        .filter(|write| write.before != write.after || write.detach)
        .map(|write| write.path.as_str())
        .collect()
}

#[cfg(test)]
pub(crate) fn resume_transaction(path: &Path) -> Result<Option<u64>> {
    resume_inactive(path, false, triggers::Sandbox::default())
}

#[cfg(test)]
pub(crate) fn repair_pending_transaction(path: &Path) -> Result<Option<u64>> {
    resume_inactive(path, true, triggers::Sandbox::default())
}

/// Finish the pending transaction of an inactive image. With `repair`,
/// damaged managed paths are first restored from verified local payloads.
pub(crate) fn resume_inactive(
    path: &Path,
    repair: bool,
    sandbox: triggers::Sandbox,
) -> Result<Option<u64>> {
    resume_image(
        open_inactive(path, sandbox)?,
        false,
        repair.then(BTreeSet::new).as_ref(),
    )
}

pub(crate) fn resume_live(image: Image) -> Result<Option<u64>> {
    resume_image(image, true, None)
}

pub(crate) fn repair_pending_live(
    image: Image,
    stage_packages: &BTreeSet<String>,
) -> Result<Option<u64>> {
    resume_image(image, true, Some(stage_packages))
}

fn resume_image(
    mut image: Image,
    live: bool,
    repair: Option<&BTreeSet<String>>,
) -> Result<Option<u64>> {
    let state = image.state()?;
    let Some(pending) = pending_record(&image)? else {
        discard_stage(&image);
        return Ok(None);
    };
    if pending.aborting() {
        // An abort that started is the only way out of this transaction.
        return abort_pending(&mut image, &state, pending, live, false, |_| {}).map(Some);
    }
    resume_pending(&mut image, &state, pending, live, repair, |_| {}).map(Some)
}

fn check_live_plan(root: &Root, plan: &Plan, stage_packages: &BTreeSet<String>) -> Result<()> {
    ensure!(
        plan.request.applies_live(),
        "this request cannot be applied live"
    );
    if let Some(reason) = plan.boot_reason(stage_packages) {
        anyhow::bail!("staging required because {reason}");
    }
    // A plan made before this boot does not know that /usr is verified.
    if let Some(reason) = plan.usr_reason()
        && usr_index::is_running(root)?
    {
        anyhow::bail!("staging required because {reason}");
    }
    Ok(())
}

fn resume_pending(
    image: &mut Image,
    state: &State,
    mut pending: PendingRecord,
    live: bool,
    repair: Option<&BTreeSet<String>>,
    after_write: impl FnMut(&Write),
) -> Result<u64> {
    ensure!(
        pending.is_live() == live,
        "resume the transaction in its original mode"
    );
    let plan = pending.recorded_plan()?;
    let work = pending.work();
    validate_digest(work.id)?;
    let next = work
        .next
        .apply(state)
        .context("rebuilding the pending state from the committed revision")?;
    plan.check_recovery_state(state, &next)?;
    let expected_boot_revision = if live {
        state.settings.boot_revision_after(next.settings.revision)
    } else {
        state.settings.boot_revision
    };
    ensure!(
        next.settings.boot_revision == expected_boot_revision,
        "pending state has a different boot revision"
    );
    ensure!(
        manifest_paths_since(&next, Some(&state.installed))? == next.paths,
        "pending ownership index differs from its installed manifests"
    );
    image
        .verify_catalog_archives(&next)
        .context("verifying catalog archives for the pending transaction")?;
    let after = if live {
        check_live_plan(&image.root, plan, repair.unwrap_or(&BTreeSet::new()))?;
        let services = systemd::LiveServices::plan(plan, state, &next);
        if let Some(jobs) = &pending.progress.forward.live_jobs {
            services.check_jobs(jobs)?;
            AfterFiles::Live(jobs.clone())
        } else {
            AfterFiles::Live(services.active_jobs()?)
        }
    } else {
        AfterFiles::offline(image, plan)?
    };
    ensure!(
        !work.files_ready || !matches!(after, AfterFiles::None),
        "pending transaction has an invalid final phase"
    );
    let stage = image.stage()?;
    remove_built(&stage)?;
    if let AfterFiles::Live(jobs) = &after
        && pending.progress.forward.live_jobs.is_none()
    {
        pending.progress.forward.live_jobs = Some(jobs.clone());
        image.update_pending(&pending.progress)?;
    }
    triggers::recover(&image.root, &stage)?;
    keep_interrupted_replacement(&stage, &pending.recorded_plan()?.writes)?;
    let transaction = Transaction {
        base: state,
        next: &next,
        staged: None,
    };
    finish(
        image,
        &stage,
        pending,
        transaction,
        after,
        repair,
        after_write,
    )
}

/// Abort the pending transaction of an inactive image.
///
/// Every journaled write runs backwards, so the image returns to the
/// committed revision, which the abort leaves unchanged. Returns that
/// revision, or `None` without a pending transaction. With `fetch`, missing
/// package payloads are downloaded from each publisher's mirror first.
pub(crate) fn abort_inactive(
    path: &Path,
    fetch: bool,
    sandbox: triggers::Sandbox,
) -> Result<Option<u64>> {
    abort_image(open_inactive(path, sandbox)?, false, fetch, |_| {})
}

#[cfg(test)]
pub(crate) fn abort_transaction(path: &Path, fetch: bool) -> Result<Option<u64>> {
    abort_inactive(path, fetch, triggers::Sandbox::default())
}

pub(crate) fn abort_live(image: Image, fetch: bool) -> Result<Option<u64>> {
    abort_image(image, true, fetch, |_| {})
}

#[cfg(test)]
pub(crate) fn abort_with(path: &Path, after_write: impl FnMut(&Write)) -> Result<Option<u64>> {
    abort_image(Image::open_for_apply(path)?, false, false, after_write)
}

fn abort_image(
    mut image: Image,
    live: bool,
    fetch: bool,
    after_write: impl FnMut(&Write),
) -> Result<Option<u64>> {
    let state = image.state()?;
    let Some(pending) = pending_record(&image)? else {
        discard_stage(&image);
        return Ok(None);
    };
    abort_pending(&mut image, &state, pending, live, fetch, after_write).map(Some)
}

/// Return every journaled path to its committed state and drop the pending record.
///
/// The abort is recorded in the pending record before it changes anything,
/// and from then on both resume and abort finish it. Its writes are the
/// plan's writes reversed, checked like any other: each path must be in its
/// state after the transaction, before it, or for a transition in one of
/// the recognized intermediate states, so an interrupted abort resumes.
fn abort_pending(
    image: &mut Image,
    base: &State,
    mut pending: PendingRecord,
    live: bool,
    fetch: bool,
    mut after_write: impl FnMut(&Write),
) -> Result<u64> {
    ensure!(
        pending.is_live() == live,
        if pending.is_live() {
            "the pending transaction changed the running system; abort it with cps abort without --root"
        } else {
            "the pending transaction belongs to an inactive image; abort it with cps abort --root"
        }
    );
    // The journal never changes, so the plan borrows it while progress advances.
    let plan = pending.record.journal().recorded_plan()?;
    let work = pending.work();
    validate_digest(work.id)?;
    let next = work
        .next
        .apply(base)
        .context("rebuilding the pending state from the committed revision")?;
    let inverse = plan.inverse(base, &next)?;
    let stage = image.stage()?;
    triggers::recover(&image.root, &stage)?;
    remove_built(&stage)?;
    keep_interrupted_replacement(&stage, &plan.writes)?;
    keep_displaced_by(&stage, &plan.writes)?;
    let mut payloads = abort_payloads(&image.root, &stage, &inverse, base)?;
    if fetch && !payloads.missing.is_empty() {
        fetch_abort_payloads(&image.root, &payloads.missing)?;
        payloads = abort_payloads(&image.root, &stage, &inverse, base)?;
    }
    payloads.check()?;
    if triggers::needs_sandbox(&inverse.triggers, base)? {
        triggers::check_sandbox(image.trigger_sandbox, &image.root)?;
    }
    let services = live.then(|| systemd::LiveServices::plan(&inverse, &next, base));
    match (&services, &pending.progress.abort) {
        (_, None) => {
            // Services that the transaction stopped because it removed
            // their units start again once the abort restores those units.
            // They are journaled with the abort before anything changes.
            let live_jobs = services
                .as_ref()
                .map(|services| -> Result<_> {
                    let mut jobs = services.active_jobs()?;
                    if let Some(forward) = &pending.progress.forward.live_jobs {
                        jobs.start_stopped_by(forward);
                    }
                    Ok(jobs)
                })
                .transpose()?;
            pending.progress.abort = Some(Steps {
                files_ready: false,
                live_jobs,
                triggers_done: 0,
            });
            image.update_pending(&pending.progress)?;
        }
        (Some(services), Some(progress)) => services.check_jobs(
            progress
                .live_jobs
                .as_ref()
                .context("live abort has no service jobs")?,
        )?,
        (None, Some(_)) => {}
    }
    payloads.stage(&image.root, &stage)?;
    let progress = pending.progress.current();
    let mut jobs = progress.live_jobs.clone();
    let files_ready = progress.files_ready;
    // ExecStop can need the very files that the abort will remove.
    if let Some(jobs) = &mut jobs
        && jobs.stop_removed_units()?
    {
        progress.live_jobs = Some(jobs.clone());
        image.update_pending(&pending.progress)?;
    }
    if !files_ready {
        let generated = triggers::outputs_of(&next, base);
        write_files(
            &image.root,
            &stage,
            &inverse.writes,
            Target {
                paths: &base.paths,
                generated: &generated,
            },
            false,
            None,
            &mut after_write,
        )?;
    }
    systemd::clean_enablement(&image.root, &inverse.writes, &base.paths)?;
    relabel_after(&image.root, &inverse.writes, &base.paths)?;
    let actions = live
        || !inverse.systemd.is_empty()
        || !inverse.triggers.is_empty()
        || !inverse.retired_triggers.is_empty()
        || inverse.kernel_install.is_some();
    if actions && !files_ready {
        pending.progress.current().files_ready = true;
        image.update_pending(&pending.progress)?;
    }
    let mut observed = BTreeMap::new();
    if actions {
        let path = if live {
            PathBuf::from("/")
        } else {
            crate::mountinfo::offline_path(&image.root, image.trigger_sandbox.mounts())?
        };
        // Generated outputs follow the restored files, exactly as after
        // applying a plan from `next` to `base`.
        run_actions(
            image,
            &stage,
            &mut pending.progress,
            &inverse,
            (&next, base),
            &path,
            live,
        )?;
        // Each journaled path is back in its state before the transaction.
        // That state differs from the committed manifest where the path
        // had drifted before the transaction replaced it, or where a
        // recovery plan was repairing it, and the abort keeps that drift
        // for verify to report rather than rejecting its own result.
        let mut restored = BTreeSet::new();
        for write in &inverse.writes {
            if base.paths.get(&write.path).map(|managed| &managed.node) != write.after.as_ref()
                && image.root.inspect(&write.path)? == write.after
            {
                restored.insert(write.path.as_str());
            }
        }
        let records = image.file_records(None)?;
        let mounts = image.trigger_sandbox.mounts();
        let checked = check_transaction_state(
            &image.root,
            base,
            Contents::Fingerprints(&records),
            &base.installed,
            |path| !restored.contains(path) && !mounts.contains(&path),
        )?;
        if let Some(finding) = checked.errors().next() {
            anyhow::bail!(
                "aborting left an inconsistent image: {}; correct it and abort again",
                finding.message
            );
        }
        observed = checked.observed;
        if let Some(jobs) = &jobs {
            jobs.run()?;
        }
    }
    let written = plan
        .writes
        .iter()
        .map(|write| write.path.as_str())
        .collect();
    image.abort_pending(&written, &observed, base)?;
    discard_stage(image);
    Ok(base.settings.revision)
}

/// Where the contents that an abort restores come from.
enum AbortSource<'a> {
    /// Already staged and verified.
    Staged,
    /// A path that the abort already restored, so its contents are verified.
    Image(&'a str),
    /// A publisher's payload cache or repository.
    Cache(&'a Publisher),
}

struct MissingPayload<'a> {
    path: &'a str,
    node: &'a Node,
    /// The committed package that declares these contents, if any.
    owner: Option<(&'a Publisher, String)>,
}

/// The staging entries of the transition at `path`: where its new object is
/// built, which holds the old object once exchanged, and where the fallback
/// without RENAME_EXCHANGE moves the old object.
fn transition_names(path: &str) -> [String; 2] {
    let id = &crate::model::digest(path.as_bytes())[..32];
    [format!("swap-{id}"), format!("old-{id}")]
}

/// How [`keep_displaced`] keeps a displaced file under its digest.
#[derive(Clone, Copy)]
enum Keep {
    /// Move it, once the transition is complete and the object goes anyway.
    Move,
    /// Copy it, leaving the object intact for an unfinished transition,
    /// which can still publish it.
    Copy,
}

/// If the staging entry `name` holds the object that the transition `write`
/// displaced, keep the files it holds staged under their digests, so an
/// abort restores them without a repository, even local edits. Returns
/// whether it held that object.
fn keep_displaced(
    stage: &Root,
    write: &Write,
    children: &[&Write],
    name: &str,
    how: Keep,
) -> Result<bool> {
    let Some(before) = &write.before else {
        return Ok(false);
    };
    if stage.inspect(name)?.as_ref() != Some(before) {
        return Ok(false);
    }
    match before {
        Node::File { .. } => keep_file(stage, name, before, stage, how)?,
        Node::Dir { .. } => {
            let tree = stage.subdir(name)?;
            for child in children {
                let relative = &child.path[write.path.len() + 1..];
                if let Some(node @ Node::File { .. }) = &child.before
                    && tree.inspect(relative)?.as_ref() == Some(node)
                {
                    keep_file(&tree, relative, node, stage, how)?;
                }
            }
        }
        _ => {}
    }
    Ok(true)
}

/// Keep the file `node` at `path` beneath `from` as the staging entry named
/// by its digest.
fn keep_file(from: &Root, path: &str, node: &Node, stage: &Root, how: Keep) -> Result<()> {
    let Node::File { sha256, size, .. } = node else {
        unreachable!("only files are kept");
    };
    match how {
        Keep::Move => from.keep_in(path, stage, sha256, *size),
        Keep::Copy => {
            if stage.matches_file(sha256, sha256, *size)? {
                return Ok(());
            }
            let dir = Root::fd_path(stage.as_file());
            let source = from.file(path)?;
            let mut file = NamedTempFile::new_in(&dir)?;
            // A reflink shares the displaced file's blocks, so keeping a
            // large tree on Btrfs takes no space. Either copy is checked.
            if rustix::fs::ioctl_ficlone(file.as_file(), &source).is_ok() {
                ensure!(
                    file.as_file().metadata()?.len() == *size
                        && digest_reader(file.as_file_mut())? == *sha256,
                    "the displaced contents of {path} changed"
                );
            } else {
                copy_payload(&source, node, file.as_file_mut())
                    .with_context(|| format!("keeping the displaced contents of {path}"))?;
            }
            file.as_file().sync_all()?;
            file.persist(dir.join(sha256))?;
            Ok(())
        }
    }
}

/// Keep the files of objects that interrupted transitions displaced, which
/// sit under the transitions' staging names until they finish.
fn keep_displaced_by(stage: &Root, writes: &[Write]) -> Result<()> {
    let mut kept = false;
    for write in writes.iter().filter(|write| write.transition().is_some()) {
        let children: Vec<&Write> = writes
            .iter()
            .filter(|child| child.beneath(&write.path))
            .collect();
        for name in transition_names(&write.path) {
            kept |= keep_displaced(stage, write, &children, &name, Keep::Copy)?;
        }
    }
    if kept {
        stage.as_file().sync_all()?;
    }
    Ok(())
}

/// Keep a file that an interrupted write left under a staging name under
/// its digest instead, if it holds contents that a write of `writes`
/// replaced. Between exchanging a path and keeping what it replaced, the
/// only copy of a replaced local edit is there, and the next write would
/// reuse the name. Anything else there, such as a partly built new object,
/// is left for that write to replace. Recovery runs this before any write.
fn keep_interrupted_replacement(stage: &Root, writes: &[Write]) -> Result<()> {
    for name in [root::WRITING, root::RETIRED] {
        if let Some(Node::File { sha256, size, .. }) = stage.inspect(name)?
            && writes.iter().any(|write| {
                matches!(&write.before, Some(Node::File { sha256: replaced, .. }) if *replaced == sha256)
            })
        {
            stage.keep_staged(name, Some((&sha256, size)))?;
        }
    }
    Ok(())
}

struct AbortPayloads<'a> {
    found: BTreeMap<&'a str, (&'a Node, AbortSource<'a>)>,
    missing: Vec<MissingPayload<'a>>,
}

fn abort_payloads<'a>(
    root: &Root,
    stage: &Root,
    inverse: &'a Plan,
    base: &'a State,
) -> Result<AbortPayloads<'a>> {
    let mut needed = BTreeMap::<&str, (&Node, Vec<&str>)>::new();
    for write in inverse.writes.iter().filter(|write| write.needs_blob()) {
        let Some(node @ Node::File { sha256, .. }) = &write.after else {
            unreachable!("only file replacements require a payload");
        };
        needed
            .entry(sha256.as_str())
            .or_insert((node, Vec::new()))
            .1
            .push(write.path.as_str());
    }
    let mut payloads = AbortPayloads {
        found: BTreeMap::new(),
        missing: Vec::new(),
    };
    let mut stores: BTreeMap<&str, Option<crate::repo::release::pack_cache::PayloadStore>> =
        BTreeMap::new();
    'payloads: for (hash, (node, paths)) in needed {
        let Node::File { size, .. } = node else {
            unreachable!("payloads contain only files");
        };
        if checked_payload(stage, node).is_ok() {
            payloads.found.insert(hash, (node, AbortSource::Staged));
            continue;
        }
        for &path in &paths {
            if root.inspect(path)?.as_ref() == Some(node) {
                payloads
                    .found
                    .insert(hash, (node, AbortSource::Image(path)));
                continue 'payloads;
            }
        }
        let owner = paths.iter().find_map(|path| {
            let managed = base
                .paths
                .get(*path)
                .filter(|managed| managed.node == *node)?;
            let package = &base
                .installed
                .get(managed.owners.first()?)?
                .published
                .manifest;
            Some((base.publishers.get(&package.publisher)?, package.id()))
        });
        let candidates = owner
            .iter()
            .map(|(publisher, _)| *publisher)
            .chain(base.publishers.as_slice());
        for publisher in candidates {
            let store = match stores.entry(publisher.name.as_str()) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let opened = if publisher.repo.try_exists()? {
                        Some(crate::repo::release::pack_cache::PayloadStore::open(
                            &publisher.repo,
                        )?)
                    } else {
                        None
                    };
                    entry.insert(opened)
                }
            };
            if let Some(store) = store
                && store.contains_blob(hash, *size)?
            {
                payloads
                    .found
                    .insert(hash, (node, AbortSource::Cache(publisher)));
                continue 'payloads;
            }
        }
        payloads.missing.push(MissingPayload {
            path: paths[0],
            node,
            owner,
        });
    }
    Ok(payloads)
}

impl AbortPayloads<'_> {
    /// Refuse to start, or continue, an abort that cannot restore every path.
    fn check(&self) -> Result<()> {
        if self.missing.is_empty() {
            return Ok(());
        }
        let mut lines = vec![
            "cannot abort the pending transaction; the contents that restore these paths are unavailable:"
                .to_owned(),
        ];
        for missing in &self.missing {
            let Node::File { sha256, size, .. } = missing.node else {
                unreachable!("payloads contain only files");
            };
            lines.push(match &missing.owner {
                Some((_, package)) => format!(
                    "  {}: payload sha256 {sha256}, {size} bytes, from {package}",
                    missing.path
                ),
                None => format!(
                    "  {}: local contents sha256 {sha256} that the transaction replaced",
                    missing.path
                ),
            });
        }
        if self.missing.iter().any(|missing| missing.owner.is_some()) {
            lines.push(
                "Abort again with --fetch to download the package payloads from each publisher's mirror; \
                 the committed manifests pin their digests and sizes."
                    .to_owned(),
            );
        }
        if self.missing.iter().any(|missing| missing.owner.is_none()) {
            lines.push(
                "No package payload holds local contents. Restore those paths from a backup and abort \
                 again, or finish the transaction with resume."
                    .to_owned(),
            );
        }
        anyhow::bail!(lines.join("\n"))
    }

    fn stage(&self, root: &Root, stage: &Root) -> Result<()> {
        let dir = Root::fd_path(stage.as_file());
        type PublisherBlobs<'a> = (&'a Publisher, Vec<(&'a str, &'a Node)>);
        let mut by_publisher: BTreeMap<&str, PublisherBlobs<'_>> = BTreeMap::new();
        for (&hash, &(node, ref source)) in &self.found {
            match source {
                AbortSource::Staged => continue,
                AbortSource::Image(path) => {
                    let mut file = NamedTempFile::new_in(&dir)?;
                    copy_payload(&root.file(path)?, node, file.as_file_mut())
                        .with_context(|| format!("staging the restored contents of {path}"))?;
                    file.persist(dir.join(hash))?;
                }
                AbortSource::Cache(publisher) => {
                    by_publisher
                        .entry(publisher.name.as_str())
                        .or_insert_with(|| (*publisher, Vec::new()))
                        .1
                        .push((hash, node));
                }
            }
        }
        for (publisher, items) in by_publisher.into_values() {
            let store = crate::repo::release::pack_cache::PayloadStore::open(&publisher.repo)?;
            store
                .stage_blobs(&items, &dir, |file, hash| {
                    file.persist(dir.join(hash))?;
                    Ok(())
                })
                .with_context(|| format!("staging restored payloads from {}", publisher.name))?;
        }
        stage.sync()
    }
}

fn fetch_abort_payloads(root: &Root, missing: &[MissingPayload<'_>]) -> Result<()> {
    let mut by_publisher = BTreeMap::<&str, (&Publisher, Vec<_>)>::new();
    for missing in missing {
        let (Some((publisher, _)), Node::File { sha256, size, .. }) =
            (&missing.owner, missing.node)
        else {
            continue;
        };
        by_publisher
            .entry(publisher.name.as_str())
            .or_insert((publisher, Vec::new()))
            .1
            .push((sha256.as_str(), *size, None));
    }
    for (publisher, blobs) in by_publisher.into_values() {
        fetch_payloads(publisher, root, blobs)
            .with_context(|| PublisherFetchError(publisher.name.clone()))?;
    }
    Ok(())
}

/// The committed and next states of a transaction being finished.
struct Transaction<'a> {
    base: &'a State,
    next: &'a State,
    /// Payloads staged and verified by this process, if any.
    staged: Option<&'a StagedPayloads>,
}

enum AfterFiles {
    None,
    Offline(PathBuf),
    Live(systemd::LiveJobs),
}

impl AfterFiles {
    fn offline(image: &Image, plan: &Plan) -> Result<Self> {
        if plan.systemd.is_empty()
            && plan.triggers.is_empty()
            && plan.retired_triggers.is_empty()
            && plan.kernel_install.is_none()
        {
            Ok(Self::None)
        } else {
            Ok(Self::Offline(crate::mountinfo::offline_path(
                &image.root,
                image.trigger_sandbox.mounts(),
            )?))
        }
    }
}

fn finish(
    image: &mut Image,
    stage: &Root,
    mut pending: PendingRecord,
    transaction: Transaction<'_>,
    mut after: AfterFiles,
    repair: Option<&BTreeSet<String>>,
    mut after_write: impl FnMut(&Write),
) -> Result<u64> {
    let Transaction { base, next, staged } = transaction;
    // `check_live_plan` keeps a live transaction away from a verified /usr,
    // and the next boot needs its index.
    if !usr_index::is_running(&image.root)? {
        usr_index::invalidate(&image.root)?;
    }
    // ExecStop can need the very files that this transaction will remove.
    if let AfterFiles::Live(jobs) = &mut after
        && jobs.stop_removed_units()?
    {
        pending.progress.forward.live_jobs = Some(jobs.clone());
        image.update_pending(&pending.progress)?;
    }
    let work = pending.work();
    let mut written: BTreeSet<String> =
        work.writes.iter().map(|write| write.path.clone()).collect();
    if !work.files_ready {
        let staged = if repair.is_some() {
            restore_pending_payloads(stage, work.writes, next)?;
            None
        } else {
            staged
        };
        create_accounts(
            &image.root,
            stage,
            &after,
            work.systemd,
            work.writes,
            pending.is_live(),
        )?;
        let generated = triggers::outputs_of(base, next);
        write_files(
            &image.root,
            stage,
            work.writes,
            Target {
                paths: &next.paths,
                generated: &generated,
            },
            repair.is_some(),
            staged,
            &mut after_write,
        )?;
    }
    systemd::clean_enablement(&image.root, work.writes, &next.paths)?;
    relabel_after(&image.root, work.writes, &next.paths)?;
    if !work.files_ready && !matches!(after, AfterFiles::None) {
        pending.progress.forward.files_ready = true;
        image.update_pending(&pending.progress)?;
    }
    if let Some(stage_packages) = repair {
        written.extend(restore_pending_paths(
            &image.root,
            stage,
            next,
            pending.is_live(),
            stage_packages,
        )?);
    }
    let mut observed = BTreeMap::new();
    if !matches!(after, AfterFiles::None) {
        let path = match &after {
            AfterFiles::Offline(path) => path.as_path(),
            AfterFiles::Live(_) => Path::new("/"),
            AfterFiles::None => unreachable!(),
        };
        let live = pending.is_live();
        run_actions(
            image,
            stage,
            &mut pending.progress,
            &pending.record.journal().plan,
            (base, next),
            path,
            live,
        )?;
        let work = pending.work();
        let phase = if pending.is_live() { "live" } else { "offline" };
        let repaired = (pending.is_live() && pending.journal().plan.is_recovery()).then(|| {
            work.writes
                .iter()
                .map(|write| write.path.as_str())
                .collect::<BTreeSet<_>>()
        });
        // Actions can touch any path, for example through tmpfiles rules,
        // and every change to a file sets a new ctime. Trusting matching
        // fingerprints still checks every managed path: directories, links,
        // and ownership exactly, and every file that the transaction wrote
        // or that changed since CPS last hashed it.
        let records = image.file_records(None)?;
        let mounts = image.trigger_sandbox.mounts();
        let checked = check_transaction_state(
            &image.root,
            next,
            Contents::Fingerprints(&records),
            &base.installed,
            |path| {
                repaired.as_ref().is_none_or(|paths| paths.contains(path))
                    && !mounts.contains(&path)
            },
        )?;
        if let Some(finding) = checked.errors().next() {
            anyhow::bail!(
                "{phase} actions left an inconsistent image: {}; try resuming with --repair",
                finding.message
            );
        }
        written.extend(checked.stale);
        observed = checked.observed;
        if let AfterFiles::Live(services) = after {
            services.run()?;
        }
    }
    let revision = next.settings.revision;
    let journal = pending.journal();
    let written = written.iter().map(String::as_str).collect();
    image.commit(
        &journal.id,
        &journal.next,
        next,
        &written,
        &observed,
        &journal.plan.transaction_details(),
    )?;
    discard_stage(image);
    Ok(revision)
}

/// Relabel every managed path when `writes` changed the SELinux policy,
/// since the files written before it carry the old policy's labels. It is
/// idempotent, so a resumed transaction runs it again.
fn relabel_after(root: &Root, writes: &[Write], paths: &BTreeMap<String, Managed>) -> Result<()> {
    if writes
        .iter()
        .any(|write| write.path == "etc/selinux" || write.beneath("etc/selinux"))
    {
        root.relabel(paths)?;
    }
    Ok(())
}

/// Run what follows the files of `plan`, which takes the image from the
/// first state to the second: its systemd actions, its trigger retirements
/// and runs, the pruning of generated outputs, and its kernel installation.
/// A transaction and its abort share this. Retiring and pruning are
/// idempotent, and each completed trigger is journaled in the current
/// steps, so a resumed run does only the rest.
fn run_actions(
    image: &mut Image,
    stage: &Root,
    progress: &mut Progress,
    plan: &Plan,
    (from, to): (&State, &State),
    path: &Path,
    live: bool,
) -> Result<()> {
    let abort = progress.abort.is_some();
    if !plan.systemd.is_empty() {
        systemd::run(&image.root, path, &plan.systemd, to, live)?;
    }
    if !plan.triggers.is_empty() || !plan.retired_triggers.is_empty() {
        triggers::retire(&image.root, &plan.retired_triggers, from, to)?;
        if abort {
            root::test_point("abort-retired");
        }
        let done = progress.current().triggers_done;
        for (index, run) in plan.triggers.iter().enumerate().skip(done) {
            if abort {
                root::test_point(&format!("abort-trigger-{index}"));
            }
            triggers::run(&image.root, stage, path, run, to, image.trigger_sandbox)?;
            progress.current().triggers_done = index + 1;
            image.update_pending(progress)?;
        }
        triggers::prune(&image.root, &plan.writes, to)?;
        root::test_point(if abort { "abort-pruned" } else { "triggers" });
    }
    if let Some(kernel) = &plan.kernel_install {
        kernel.prepare(image, path, &to.settings)?;
    }
    Ok(())
}

fn discard_stage(image: &Image) {
    let result = (|| -> Result<()> {
        let stage = image.stage()?;
        clear_stage(&stage)?;
        Ok(stage.as_file().sync_all()?)
    })();
    if let Err(error) = result {
        eprintln!("Warning: could not clear transaction staging files: {error:#}");
    }
}

fn restore_pending_paths(
    root: &Root,
    stage: &Root,
    next: &State,
    live: bool,
    stage_packages: &BTreeSet<String>,
) -> Result<Vec<String>> {
    let writes = pending_repairs(root, next)?;
    if live {
        let verified_usr = usr_index::is_running(root)?;
        for write in &writes {
            ensure!(
                !write.boot_sensitive()
                    && !(verified_usr && write.changes_usr())
                    && next.paths[&write.path].owners.is_disjoint(stage_packages),
                "repair of {} requires a staged recovery root",
                write.path
            );
        }
    }
    restore_pending_payloads(stage, &writes, next)?;
    let generated = triggers::active_outputs(&next.installed, &next.paths);
    let target = Target {
        paths: &next.paths,
        generated: &generated,
    };
    write_files(root, stage, &writes, target, false, None, &mut |_| {})?;
    Ok(writes.into_iter().map(|write| write.path).collect())
}

fn restore_pending_payloads(stage: &Root, writes: &[Write], next: &State) -> Result<()> {
    let dir = Root::fd_path(stage.as_file());
    for (publisher, blobs) in payload_sources(writes, next)? {
        let missing: Vec<(&str, &Node)> = blobs
            .into_iter()
            .filter(|(_, payload)| checked_payload(stage, payload.node).is_err())
            .map(|(hash, payload)| (hash, payload.node))
            .collect();
        if missing.is_empty() {
            continue;
        }
        let store = crate::repo::release::pack_cache::PayloadStore::open(&publisher.repo)?;
        store
            .stage_blobs(&missing, &dir, |file, hash| {
                file.persist(dir.join(hash))?;
                Ok(())
            })
            .with_context(|| format!("restoring pending payloads from {}", publisher.name))?;
    }
    stage.sync()
}

/// Fingerprints of payloads that this process staged and hashed.
type StagedPayloads = BTreeMap<String, Fingerprint>;

/// The state that a transaction's writes lead to.
#[derive(Clone, Copy)]
struct Target<'a> {
    paths: &'a BTreeMap<String, Managed>,
    /// Output patterns of the triggers active before or after the writes.
    /// Generated paths inside a directory that a transition replaces
    /// leave with the old tree, and the triggers' next run regenerates
    /// whatever they still declare.
    generated: &'a [&'a str],
}

const ACCOUNT_DATABASES: [&str; 4] = ["etc/passwd", "etc/group", "etc/shadow", "etc/gshadow"];

/// Resolve the owner and group names of every path before writing any.
///
/// A package can name an account that its own sysusers.d file creates. That
/// account does not exist before the transaction, so the sysusers.d files
/// that the transaction writes run first, from their verified payloads.
fn create_accounts(
    root: &Root,
    stage: &Root,
    after: &AfterFiles,
    systemd: &[systemd::Action],
    writes: &[Write],
    live: bool,
) -> Result<()> {
    let unresolved = || {
        writes.iter().find_map(|write| {
            let (owner, group) = write.after.as_ref()?.ownership()?;
            let error = root.accounts().ids(owner, group).err()?;
            Some(error.context(format!("resolving the owner of {}", write.path)))
        })
    };
    if unresolved().is_none() {
        return Ok(());
    }
    // systemd-sysusers would create these files before the writes that the
    // plan checked against their absence.
    if let Some(write) = writes
        .iter()
        .find(|write| ACCOUNT_DATABASES.contains(&write.path.as_str()) && write.after.is_some())
    {
        return Err(unresolved().expect("an unresolved owner")).with_context(|| {
            format!(
                "the transaction writes /{} itself, so accounts that its packages \
                 name must come from sysusers.d",
                write.path
            )
        });
    }
    let path = match after {
        AfterFiles::Offline(path) => Some(path.as_path()),
        AfterFiles::Live(_) => Some(Path::new("/")),
        AfterFiles::None => None,
    };
    for action in systemd {
        let (Some(path), systemd::Action::Sysusers(_)) = (path, action) else {
            continue;
        };
        let fragment = action.path();
        let Some(write) = writes.iter().find(|write| write.path == fragment) else {
            continue;
        };
        let Some(node @ Node::File { .. }) = &write.after else {
            continue;
        };
        let contents = if write.needs_blob() {
            checked_payload(stage, node)?
        } else {
            root.file(&fragment)?
        };
        systemd::create_accounts(path, action, contents, live)
            .with_context(|| format!("creating the accounts of {fragment}"))?;
    }
    unresolved().map_or(Ok(()), Err)
}

fn write_files(
    root: &Root,
    stage: &Root,
    writes: &[Write],
    target: Target<'_>,
    repair: bool,
    staged: Option<&StagedPayloads>,
    after_write: &mut impl FnMut(&Write),
) -> Result<()> {
    // Check every payload before touching the image. A payload this process
    // just staged was hashed while it was copied into the private staging
    // directory, so only its fingerprint is checked. Payloads left by an
    // interrupted run are hashed once here.
    let mut payloads = BTreeMap::new();
    for node in crate::plan::payloads(writes).into_values() {
        let Node::File { sha256, .. } = node else {
            unreachable!("payloads contain only files");
        };
        let fingerprint = match staged.and_then(|staged| staged.get(sha256)) {
            Some(fingerprint) => {
                stage.file_matching(sha256, fingerprint)?;
                *fingerprint
            }
            None => Fingerprint::of(&rustix::fs::fstat(checked_payload(stage, node)?)?),
        };
        payloads.insert(sha256.as_str(), fingerprint);
    }
    let Target { paths, generated } = target;
    let mut writer = Writer {
        root,
        stage,
        paths,
        generated,
        repair,
        // Only a transaction that is being resumed or undone finds payloads
        // that another process staged.
        interrupted: staged.is_none(),
        payloads,
        syncs: DirSyncs::default(),
        built: BTreeMap::new(),
        published: BTreeSet::new(),
        copied_from: BTreeSet::new(),
        checked_target: None,
        groups: if writes.iter().any(|write| write.detach) {
            hardlink_groups(paths)
        } else {
            BTreeMap::new()
        },
        after_write,
    };
    let transitions: Vec<&str> = writes
        .iter()
        .filter(|write| write.transition().is_some())
        .map(|write| write.path.as_str())
        .collect();
    // A transition carries every write beneath its path.
    let writes_alone =
        |write: &&Write| !transitions.iter().any(|directory| write.beneath(directory));
    let mut rest = writes;
    while !rest.is_empty() {
        let (batch, later) = rest.split_at(batch_length(rest));
        rest = later;
        writer.build(batch.iter().filter(writes_alone))?;
        for write in batch.iter().filter(writes_alone) {
            if write.transition().is_some() {
                let children = writes
                    .iter()
                    .filter(|child| child.beneath(&write.path))
                    .collect();
                writer.transition(write, children)?;
            } else {
                writer.write(write)?;
            }
        }
    }
    // Every directory entry must be durable before the journal records the
    // files as ready or commits the transaction.
    writer.sync()
}

/// Up to this many files or directories are flushed one by one. For more, one
/// sync of the whole filesystem is faster, although it also waits for what
/// other programs wrote.
const FEW: usize = 32;

/// The most writes to build together, and the most contents, which take
/// extra space until they are published where files cannot share blocks.
const BATCH_WRITES: usize = 4096;
const BATCH_BYTES: u64 = 512 << 20;

/// The prefix of the staging entries of objects built in a batch.
const BUILT: &str = "built-";

/// Remove the objects that an interrupted transaction built but did not
/// publish. Do this before recovery stages anything, because they can take
/// up the space it needs.
fn remove_built(stage: &Root) -> Result<()> {
    for entry in fs::read_dir(Root::fd_path(stage.as_file()))? {
        if let Ok(name) = entry?.file_name().into_string()
            && name.starts_with(BUILT)
        {
            stage.remove_staged(&name)?;
        }
    }
    Ok(())
}

/// How many of `writes`, at least one, to build before publishing any. A new
/// account database ends the batch, because it can change the IDs of the
/// owners of every later write.
fn batch_length(writes: &[Write]) -> usize {
    let mut bytes = 0u64;
    let accounts = writes
        .iter()
        .position(|write| ACCOUNT_DATABASES.contains(&write.path.as_str()));
    writes
        .iter()
        .take(accounts.map_or(BATCH_WRITES, |index| BATCH_WRITES.min(index + 1)))
        .take_while(|write| {
            if let Some(Node::File { size, .. }) = &write.after {
                bytes = bytes.saturating_add(*size);
            }
            bytes <= BATCH_BYTES
        })
        .count()
        .max(1)
}

/// Executes a transaction's writes against the image root.
struct Writer<'a, F> {
    root: &'a Root,
    stage: &'a Root,
    paths: &'a BTreeMap<String, Managed>,
    generated: &'a [&'a str],
    repair: bool,
    /// Whether some writes may be done already.
    interrupted: bool,
    payloads: BTreeMap<&'a str, Fingerprint>,
    syncs: DirSyncs,
    /// Staging entries that hold the finished, durable objects of the
    /// current batch, by the path each one is for.
    built: BTreeMap<&'a str, String>,
    /// Files whose new directory entries may not be durable yet.
    published: BTreeSet<&'a str>,
    // Local configuration copied to a new path must be durable before its
    // source path changes, or a crash could lose it.
    copied_from: BTreeSet<&'a str>,
    checked_target: Option<(&'a str, File)>,
    groups: BTreeMap<&'a str, Vec<&'a str>>,
    after_write: &'a mut F,
}

impl<'a, F: FnMut(&Write)> Writer<'a, F> {
    /// Build the new files and directories of a batch of writes in staging
    /// in parallel and make them durable with one sync, instead of one for each.
    fn build(&mut self, batch: impl Iterator<Item = &'a Write>) -> Result<()> {
        self.built.clear();
        let batch: Vec<_> = batch
            .filter(|write| write.transition().is_none())
            .filter_map(|write| match &write.after {
                Some(node @ Node::File { .. }) if write.needs_blob() => Some((write, node)),
                Some(node @ Node::Dir { .. }) if write.before.is_none() => Some((write, node)),
                _ => None,
            })
            .collect();
        if batch.len() <= FEW {
            return Ok(());
        }
        let work: Vec<(usize, &Write, &Node)> = batch
            .into_iter()
            .enumerate()
            .map(|(idx, (write, node))| (idx, write, node))
            .collect();
        let root = self.root;
        let stage = self.stage;
        let interrupted = self.interrupted;
        let payloads = &self.payloads;
        let built = parallel::map_on(4, &work, |&(idx, write, node)| {
            // Skip what is done already. A path that cannot be read may lie
            // below a directory that an earlier write of the batch repairs.
            if interrupted
                && root
                    .inspect(&write.path)
                    .map_or(true, |observed| observed == write.after)
            {
                return Ok(None);
            }
            let payload = match node {
                Node::File { sha256, .. } => Some(match write.local_config_source() {
                    Some((path, before)) => ReplacementSource::LocalConfig { path, before },
                    None => {
                        let fingerprint = payloads
                            .get(sha256.as_str())
                            .with_context(|| format!("missing staged blob {sha256}"))?;
                        ReplacementSource::Staged(stage.file_matching(sha256, fingerprint)?)
                    }
                }),
                _ => None,
            };
            let name = format!("{BUILT}{idx}");
            root.build_object(stage.as_file(), &name, &write.path, node, payload)?;
            Ok(Some((write.path.as_str(), name)))
        })?;
        for entry in built.into_iter().flatten() {
            self.built.insert(entry.0, entry.1);
        }
        self.sync_all()
    }

    /// Make every directory entry written so far durable.
    fn sync(&mut self) -> Result<()> {
        if self.syncs.len() > FEW {
            return self.sync_all();
        }
        self.root
            .sync_dirs(&mut self.syncs, Some(self.stage.as_file()))?;
        self.published.clear();
        Ok(())
    }

    /// Make everything written so far durable. The image and its staging
    /// directory are on one filesystem.
    fn sync_all(&mut self) -> Result<()> {
        self.root.sync()?;
        self.syncs.clear();
        self.published.clear();
        Ok(())
    }

    fn staged_payload(&self, node: &Node) -> Result<File> {
        let Node::File { sha256, .. } = node else {
            anyhow::bail!("expected a file payload");
        };
        let fingerprint = self
            .payloads
            .get(sha256.as_str())
            .with_context(|| format!("missing staged blob {sha256}"))?;
        self.stage.file_matching(sha256, fingerprint)
    }

    /// Open a verified hard link target. A target inside a directory tree
    /// that is still being assembled in staging is opened there.
    fn hardlink_source(&mut self, target: &'a str, tree: Option<(&Root, &str)>) -> Result<File> {
        let managed = self
            .paths
            .get(target)
            .with_context(|| format!("missing hard link target {target}"))?;
        if let Some((tree, directory)) = tree
            && let Some(relative) = target
                .strip_prefix(directory)
                .and_then(|rest| rest.strip_prefix('/'))
        {
            return tree.checked_hardlink_target(relative, &managed.node);
        }
        if self
            .checked_target
            .as_ref()
            .is_none_or(|(name, _)| *name != target)
        {
            self.checked_target = Some((
                target,
                self.root.checked_hardlink_target(target, &managed.node)?,
            ));
        }
        let (_, file) = self.checked_target.as_ref().expect("checked target");
        Ok(file.try_clone()?)
    }

    fn source(
        &mut self,
        write: &'a Write,
        tree: Option<(&Root, &str)>,
    ) -> Result<Option<ReplacementSource<'a>>> {
        if let Some(name) = self.built.remove(write.path.as_str()) {
            return Ok(Some(ReplacementSource::Built(name)));
        }
        Ok(match &write.after {
            Some(node @ Node::File { .. }) => Some(match write.local_config_source() {
                Some((path, before)) => ReplacementSource::LocalConfig { path, before },
                None => ReplacementSource::Staged(self.staged_payload(node)?),
            }),
            Some(Node::Hardlink { target }) => Some(ReplacementSource::Staged(
                self.hardlink_source(target, tree)?,
            )),
            _ => None,
        })
    }

    fn write(&mut self, write: &'a Write) -> Result<()> {
        let root = self.root;
        // A hard link publishes the target's new inode, so the target's
        // rename must be durable first.
        if write
            .hardlink_target()
            .is_some_and(|target| self.published.contains(target))
            || self.copied_from.contains(write.path.as_str())
        {
            self.sync()?;
        }
        if let Some((source, _)) = write.local_config_source()
            && source != write.path
        {
            self.copied_from.insert(source);
        }
        let link_source = match write.hardlink_target() {
            Some(target) => Some(self.hardlink_source(target, None)?),
            None => None,
        };
        if let Some(source) = &link_source
            && root.shares_inode(&write.path, source)?
        {
            self.syncs.parent_of(&write.path);
            self.syncs.mark_staging();
            return Ok(());
        }
        // Taken in one parent lookup + stat, so a write before replacement shows.
        let (identity, observed) = root.inspect_with_identity(&write.path)?;
        // Only restore immutable paths still owned by the pending composition.
        // Removals and edits to preserved or locally moved config remain strict.
        let before = if self.repair
            && observed != write.after
            && let Some(managed) = self.paths.get(&write.path)
            && !managed.preserve
            && write.after.as_ref() == Some(&managed.node)
            && observed.as_ref().is_none_or(|node| {
                node.is_dir() == managed.node.is_dir() && !matches!(node, Node::Special)
            }) {
            &observed
        } else {
            &write.before
        };
        if let (Some(before @ Node::Dir { .. }), Some(after @ Node::Dir { .. })) =
            (before, &write.after)
            && before != after
        {
            if root.repair_directory(&write.path, before, after)? {
                (self.after_write)(write);
            }
            return Ok(());
        }
        let detach = write.detach
            && observed == write.after
            && root.has_other_links(
                &write.path,
                self.groups
                    .get(write.path.as_str())
                    .map_or(&[], Vec::as_slice),
            )?;
        if observed == write.after && !detach {
            if write.before != write.after || write.detach {
                // An interrupted run may have published this path without
                // syncing its directory.
                self.syncs.parent_of(&write.path);
                self.syncs.mark_staging();
                self.published.insert(&write.path);
            }
            return Ok(());
        }
        // A path holding exactly the contents and metadata of its hard link
        // target can be linked to it without losing anything. An abort finds
        // aliases still linked to the target's old inode in this state once
        // it has restored the target.
        let same_as_target = write
            .hardlink_target()
            .and_then(|target| self.paths.get(target))
            .is_some_and(|target| observed.as_ref() == Some(&target.node));
        ensure!(
            &observed == before || same_as_target,
            "unexpected state at {}; pending transaction retained",
            write.path
        );
        if write.removes_directory() {
            if root.remove_empty_dir(&write.path, &mut self.syncs)? {
                (self.after_write)(write);
            }
            return Ok(());
        }
        match &write.after {
            Some(node) => {
                let payload = match (node, link_source) {
                    (Node::Hardlink { .. }, Some(source)) => {
                        Some(ReplacementSource::Staged(source))
                    }
                    (Node::Hardlink { .. }, None) => anyhow::bail!("missing hard link target"),
                    _ => self.source(write, None)?,
                };
                root.replace(
                    &write.path,
                    node,
                    payload,
                    self.stage.as_file(),
                    identity,
                    &mut self.syncs,
                )?;
                self.published.insert(&write.path);
            }
            None => root.remove_checked(
                &write.path,
                self.stage.as_file(),
                identity.with_context(|| format!("{} disappeared", write.path))?,
                &mut self.syncs,
            )?,
        }
        // The replaced contents stay staged under their digest, so an abort
        // restores them without a repository, even when they were local edits.
        let keep = match &observed {
            Some(Node::File { sha256, size, .. }) => Some((sha256.as_str(), *size)),
            _ => None,
        };
        self.stage.keep_staged(root::RETIRED, keep)?;
        (self.after_write)(write);
        Ok(())
    }

    /// Replace a directory with a file or symlink, or the reverse, together
    /// with every write beneath the path.
    ///
    /// The new object, including a complete new directory tree, is built
    /// under a private staging name and exchanged with the old object, so
    /// the path never goes missing on a filesystem that supports
    /// RENAME_EXCHANGE. Resume and abort recognize every intermediate state:
    ///
    /// - The path is in its old state: anything under the staging names is
    ///   an incomplete replacement, which is rebuilt.
    /// - The path is in its new state: the staging names hold the old
    ///   object. The files in it are kept under their digests until the
    ///   transaction commits, and the rest is removed.
    /// - The path is absent after the fallback for filesystems without
    ///   RENAME_EXCHANGE moved the old object aside: whichever object the
    ///   write wants is renamed into place.
    fn transition(&mut self, write: &'a Write, children: Vec<&'a Write>) -> Result<()> {
        let (root, stage) = (self.root, self.stage);
        let path = write.path.as_str();
        let into_directory = write.transition() == Some(true);
        let [swap, old] = transition_names(path);
        let observed = root.inspect(path)?;
        let mut changed = true;
        if observed == write.after {
            changed = false;
        } else if observed == write.before {
            if !into_directory {
                check_replaced_tree(root, write, &children, self.generated)?;
            }
            // Configuration copied out of the old tree and link targets of
            // the new one must be durable before the old object goes.
            self.sync()?;
            self.stage_replacement(write, &children, &swap)?;
            root::test_point("staged");
            root.exchange(path, stage.as_file(), &swap, &old)?;
        } else if observed.is_none() {
            let displaced = stage.inspect(&old)?;
            ensure!(
                displaced.is_some(),
                "unexpected state at {path}; pending transaction retained"
            );
            if displaced == write.before {
                self.stage_replacement(write, &children, &swap)?;
                root.publish_staged(path, stage.as_file(), &swap)?;
            } else if displaced == write.after {
                root.publish_staged(path, stage.as_file(), &old)?;
            } else {
                anyhow::bail!("unexpected state at {path}; pending transaction retained");
            }
        } else {
            anyhow::bail!("unexpected state at {path}; pending transaction retained");
        }
        for name in [&swap, &old] {
            let kept = keep_displaced(stage, write, &children, name, Keep::Move)?;
            if stage.remove_staged(name)? || kept {
                self.syncs.mark_staging();
            }
        }
        if changed {
            (self.after_write)(write);
        }
        if into_directory {
            // The new tree is in place, so each write beneath it now
            // finds its new state, or an earlier one if the tree was
            // published before an interruption completed it.
            for child in children {
                self.write(child)?;
            }
        }
        Ok(())
    }

    /// Build the replacement object for a transition as the staging entry `name`.
    fn stage_replacement(
        &mut self,
        write: &'a Write,
        children: &[&'a Write],
        name: &str,
    ) -> Result<()> {
        let (root, stage) = (self.root, self.stage);
        let path = write.path.as_str();
        let node = write
            .after
            .as_ref()
            .context("transition has no new object")?;
        if write.transition() == Some(false) {
            let payload = self.source(write, None)?;
            root.stage_object(stage.as_file(), name, path, node, payload)?;
            return Ok(stage.as_file().sync_all()?);
        }
        root.stage_object(stage.as_file(), name, path, node, None)?;
        let tree = stage.subdir(name)?;
        let mut built: Vec<&Write> = Vec::new();
        for &child in children {
            ensure!(
                child.before.is_none(),
                "unexpected journaled state beneath {path}"
            );
            if child.after.is_some() {
                built.push(child);
            }
        }
        // Parents before their entries, and link targets before links.
        built.sort_by_cached_key(|child| {
            (
                child.hardlink_target().is_some(),
                child.path.bytes().filter(|b| *b == b'/').count(),
                child.path.clone(),
            )
        });
        let mut syncs = DirSyncs::default();
        for child in built {
            let payload = self.source(child, Some((&tree, path)))?;
            let node = child.after.as_ref().expect("built children have contents");
            root.replace_beneath(
                (&tree, path),
                &child.path,
                node,
                payload,
                stage.as_file(),
                &mut syncs,
            )?;
        }
        tree.sync_dirs(&mut syncs, None)?;
        tree.as_file().sync_all()?;
        Ok(stage.as_file().sync_all()?)
    }
}

/// Check that a directory about to be replaced holds only the journaled
/// paths beneath it, each still in its state before the transaction, and
/// generated trigger outputs, which leave with the old tree.
fn check_replaced_tree(
    root: &Root,
    write: &Write,
    children: &[&Write],
    generated: &[&str],
) -> Result<()> {
    let expected: BTreeMap<&str, &Write> = children
        .iter()
        .map(|child| (child.path.as_str(), *child))
        .collect();
    root.walk_beneath(&write.path, |path, _| {
        if !expected.contains_key(path) && triggers::generated(generated, path) {
            return Ok(false);
        }
        let child = expected.get(path).with_context(|| {
            format!(
                "unexpected path {path} beneath {}; pending transaction retained",
                write.path
            )
        })?;
        ensure!(
            child.after.is_none() && root.inspect(path)? == child.before,
            "unexpected state at {path}; pending transaction retained"
        );
        Ok(true)
    })
}

fn clear_stage(stage: &Root) -> Result<()> {
    for entry in fs::read_dir(Root::fd_path(stage.as_file()))? {
        let name = entry?.file_name();
        let name = name
            .to_str()
            .with_context(|| format!("non-UTF-8 staging entry {name:?}"))?;
        stage.remove_staged(name)?;
    }
    Ok(())
}

/// A probe checks what the filesystem supports before any payload is staged.
/// Accounts that a package creates may not exist until its sysusers.d runs,
/// so probes belong to root.
fn probe_node(node: &Node) -> Node {
    node.with_ownership(accounts::ROOT, accounts::ROOT)
}

fn prepare(root: &Root, stage: &Root, plan: &Plan, state: &State) -> Result<StagedPayloads> {
    let writes = &plan.writes;
    let dir = Root::fd_path(stage.as_file());
    clear_stage(stage)?;
    for write in writes.iter().filter(|write| write.replaces_file()) {
        if let Some(node) = &write.after
            && (node.capabilities().is_some()
                || matches!(node, Node::File { mode, .. } if mode & 0o6000 != 0))
        {
            let probe = NamedTempFile::new_in(&dir)?;
            stage
                .set_file_metadata(probe.as_file(), &probe_node(node))
                .with_context(|| format!("checking file metadata support for {}", write.path))?;
        }
    }
    for write in writes {
        if let Some(node @ Node::Dir { mode, .. }) = &write.after
            && mode & 0o2000 != 0
        {
            let probe = tempfile::tempdir_in(&dir)?;
            stage
                .set_directory_metadata(&File::open(probe.path())?, &probe_node(node))
                .with_context(|| {
                    format!("checking directory metadata support for {}", write.path)
                })?;
        }
    }
    // copy_payload hashes each staged copy after writing it, so the staged
    // files are verified here and only fingerprinted afterwards.
    let sources = match plan.config_payload() {
        Some(_) => Vec::new(),
        None => payload_sources(writes, state)?,
    };
    let few = sources.iter().map(|(_, blobs)| blobs.len()).sum::<usize>() <= FEW;
    let persist = |file: NamedTempFile, hash: &str| -> Result<_> {
        if few {
            file.as_file().sync_all()?;
        }
        let file = file.persist_noclobber(dir.join(hash))?;
        Ok((hash.to_owned(), Fingerprint::of(&rustix::fs::fstat(&file)?)))
    };
    let mut staged = StagedPayloads::new();
    if let Some((path, node @ Node::File { sha256, .. })) = plan.config_payload() {
        let mut file = NamedTempFile::new_in(&dir)?;
        copy_payload(&root.file(&path)?, node, file.as_file_mut())
            .with_context(|| format!("staging vendor configuration {path}"))?;
        staged.extend([persist(file, sha256)?]);
    }
    for (publisher, blobs) in sources {
        let store = crate::repo::release::pack_cache::PayloadStore::open(&publisher.repo)?;
        let items: Vec<(&str, &Node)> = blobs
            .into_iter()
            .map(|(hash, payload)| (hash, payload.node))
            .collect();
        staged.extend(store.stage_blobs(&items, &dir, persist)?);
    }
    // The journal is about to rely on every staged payload.
    if few {
        stage.as_file().sync_all()?;
    } else {
        stage.sync()?;
    }
    Ok(staged)
}

fn payload_sources<'a>(
    writes: &'a [Write],
    state: &'a State,
) -> Result<Vec<PublisherPayloads<'a>>> {
    let mut seen = std::collections::BTreeSet::new();
    let mut by_publisher = BTreeMap::<_, BTreeMap<_, _>>::new();
    let config_updates = config_update_prefix(state.settings.revision);
    for write in writes.iter().filter(|write| write.needs_blob()) {
        let Some(node @ Node::File { sha256, .. }) = &write.after else {
            unreachable!("only file replacements require a payload");
        };
        if !seen.insert(sha256) {
            continue;
        }
        let path = write
            .path
            .strip_prefix(&config_updates)
            .unwrap_or(&write.path);
        let name = state
            .paths
            .get(path)
            .and_then(|managed| managed.owners.first())
            .with_context(|| format!("file has no owning package: {}", write.path))?;
        let owner = state
            .installed
            .get(name)
            .context("file's owning package is absent")?;
        let publisher = owner.published.manifest.publisher.as_str();
        by_publisher.entry(publisher).or_default().insert(
            sha256.as_str(),
            OwnedPayload {
                node,
                package: &owner.published,
                base: match &write.before {
                    Some(Node::File { sha256, size, .. }) if path == write.path => {
                        Some(DeltaBase {
                            path,
                            hash: sha256,
                            length: *size,
                        })
                    }
                    _ => None,
                },
            },
        );
    }
    by_publisher
        .into_iter()
        .map(|(name, blobs)| {
            let publisher = state
                .publishers
                .get(name)
                .with_context(|| format!("publisher {name} is not configured"))?;
            Ok((publisher, blobs))
        })
        .collect()
}

fn checked_payload(stage: &Root, node: &Node) -> Result<File> {
    let Node::File { sha256, size, .. } = node else {
        anyhow::bail!("expected a file payload");
    };
    let mut file = stage
        .file(sha256)
        .with_context(|| format!("opening staged blob {sha256}"))?;
    ensure!(
        file.metadata()?.len() == *size && digest_reader(&mut file)? == *sha256,
        "staged blob {sha256} is corrupt"
    );
    file.rewind()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_account_database_ends_a_batch() {
        let writes = ["etc/a", "etc/group", "etc/passwd", "usr/a", "usr/b"].map(|path| Write {
            path: path.into(),
            before: None,
            after: None,
            detach: false,
            local_config: false,
            config_move: None,
        });
        assert_eq!(batch_length(&writes), 2);
        assert_eq!(batch_length(&writes[2..]), 1);
        assert_eq!(batch_length(&writes[3..]), 2);
    }
}

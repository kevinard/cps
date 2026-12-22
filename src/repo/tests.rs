use super::keys::trust::Freshness;
use super::*;
use crate::model::digest_reader;
use std::io::Seek;

pub(crate) fn sign_profile_with_missing_dependency(
    repo: &Path,
    publisher: &str,
    key: &Path,
    profile: &str,
    dependency: &str,
) -> Result<String> {
    let signer = Publication::open(repo, key)?;
    let current = read_current(repo)?;
    let mut catalog = publication_catalog(repo, publisher, &signer, Some(&current))?;
    let composition = &mut catalog
        .release_profiles
        .get_mut(profile)
        .unwrap()
        .composition;
    *composition.get_mut(dependency).unwrap() = digest(b"missing signed profile dependency");
    write_catalog(repo, catalog, &signer)
}

/// A fresh repository with a 1-of-1 trust root, its publication signer,
/// and the pinned trust root.
fn test_publication(repo: &Path, publisher: &str) -> Result<(Publication, Vec<u8>)> {
    let key = repo.join("signing-key.der");
    fs::create_dir_all(repo)?;
    fs::write(
        &key,
        Ed25519KeyPair::generate_pkcs8(&aws_lc_rs::rand::SystemRandom::new()).unwrap(),
    )?;
    let path = init_trust(repo, publisher, &key, None)?;
    Ok((Publication::open(repo, &key)?, read_trust_root(&path)?))
}

#[test]
fn publications_recheck_the_trust_root_under_the_repository_lock() -> Result<()> {
    let keys = trust::tests::Keys::new(2)?;
    let work = tempfile::tempdir()?;
    let repo = work.path().join("repo");
    init_trust(&repo, "canopa", &keys.private(0), None)?;
    // A publication loads its keys before it takes the repository lock.
    let stale = Publication::open(&repo, &keys.private(0))?;
    rotate_trust(
        &repo,
        &TrustDraft {
            catalog_keys: &[keys.public(1)],
            ..TrustDraft::default()
        },
        &keys.private(0),
    )?;
    let error = write_catalog(&repo, Catalog::empty("canopa"), &stale).unwrap_err();
    assert!(
        format!("{error:#}").contains("not a catalog key of trust root version 2"),
        "{error:#}"
    );
    assert!(!repo.join("current").exists());
    let hash = write_catalog(
        &repo,
        Catalog::empty("canopa"),
        &Publication::open(&repo, &keys.private(1))?,
    )?;
    let pinned = fs::read(trust_root_path(&repo, 1))?;
    let catalog = read_catalog(&repo, &hash, "canopa", &pinned)?;
    assert_eq!(catalog.trust.versions().len(), 2);
    Ok(())
}

#[test]
fn catalogs_need_the_threshold_and_revoked_keys_only_verify_held_history() -> Result<()> {
    let keys = trust::tests::Keys::new(4)?;
    let work = tempfile::tempdir()?;
    let repo = work.path().join("repo");
    // Version 1 through the detached flow: root key 0, catalog keys 1 to 3.
    let draft = work.path().join("1.draft");
    fs::write(
        &draft,
        draft_trust(
            &repo,
            &TrustDraft {
                publisher: Some("canopa"),
                root_keys: &[keys.public(0)],
                catalog_keys: &[keys.public(1), keys.public(2), keys.public(3)],
                catalog_threshold: Some(2),
                ..TrustDraft::default()
            },
        )?,
    )?;
    let signature = work.path().join("root.sig");
    fs::write(&signature, sign_trust(&draft, &keys.private(0))?)?;
    let v1 = commit_trust(&repo, &draft, &[signature], &[])?;
    assert!(show_trust(&repo)?.contains("Catalog keys (2 of 3 required):"));
    let pinned_v1 = read_trust_root(&v1)?;
    let specs = |indexes: &[usize]| -> Vec<PathBuf> {
        indexes.iter().map(|index| keys.private(*index)).collect()
    };
    for wrong in [&[1][..], &[1, 2, 3], &[0, 1]] {
        assert!(
            Publication::open(&repo, &specs(wrong)).is_err(),
            "{wrong:?}"
        );
    }
    let first = write_catalog(
        &repo,
        Catalog::empty("canopa"),
        &Publication::open(&repo, &specs(&[1, 2]))?,
    )?;
    read_catalog(&repo, &first, "canopa", &pinned_v1)?;

    // Revoke catalog key 1, then carry version 2 in a re-signed catalog.
    rotate_trust(
        &repo,
        &TrustDraft {
            catalog_keys: &[keys.public(2), keys.public(3)],
            ..TrustDraft::default()
        },
        &keys.private(0),
    )?;
    assert!(resign_catalog(&repo, "canopa", &specs(&[1, 2]), &first).is_err());
    let second = resign_catalog(&repo, "canopa", &specs(&[2, 3]), &first)?;
    let pinned_v2 = fs::read(trust_root_path(&repo, 2))?;
    let current = read_catalog(&repo, &second, "canopa", &pinned_v1)?;
    assert_eq!(current.trust.versions().len(), 2);

    // A holder of the revoked key signs under the old history.
    let stash = work.path().join("2.json");
    fs::rename(trust_root_path(&repo, 2), &stash)?;
    let mut base = read_root(&repo, &first, "canopa", &pinned_v1, Freshness::Pinned)?;
    base.sequence = 2;
    let forged_hash = write_catalog(&repo, base, &Publication::open(&repo, &specs(&[1, 2]))?)?;
    fs::rename(&stash, trust_root_path(&repo, 2))?;
    // The old history still verifies as an exact pin ...
    let forged = read_catalog(&repo, &forged_hash, "canopa", &pinned_v1)?;
    assert_eq!(forged.sequence, 3);
    // ... but cannot follow a catalog signed under the newer version,
    let error = current.check_successor(&forged).unwrap_err();
    assert!(format!("{error:#}").contains("publisher trust root history"));
    // ... and a client pinned to version 2 rejects it outright.
    for hash in [&first, &forged_hash] {
        let error = read_catalog(&repo, hash, "canopa", &pinned_v2).unwrap_err();
        assert!(format!("{error:#}").contains("older than the pinned version 2"));
    }
    read_catalog(&repo, &second, "canopa", &pinned_v2)?;
    // A client that applied the second catalog advanced its pin from
    // version 1, so no cache can serve it the forged catalog as current.
    let advanced = trust::advance(&pinned_v1, &current.trust)?;
    assert_eq!(trust::pinned_root(&advanced)?.version, 2);
    let error = read_fresh_catalog(&repo, &forged_hash, "canopa", &advanced).unwrap_err();
    assert!(format!("{error:#}").contains("older than the pinned version 2"));
    read_fresh_catalog(&repo, &second, "canopa", &advanced)?;
    read_catalog(&repo, &first, "canopa", &advanced)?;
    Ok(())
}

#[test]
fn expired_trust_roots_stop_new_current_catalogs_until_renewed() -> Result<()> {
    let work = tempfile::tempdir()?;
    let key = work.path().join("key.der");
    fs::write(
        &key,
        Ed25519KeyPair::generate_pkcs8(&aws_lc_rs::rand::SystemRandom::new()).unwrap(),
    )?;
    let repo = work.path().join("repo");
    let expires = crate::clock::now()
        .checked_add(jiff::Span::new().hours(1))?
        .round(jiff::Unit::Second)?;
    let pin = read_trust_root(&init_trust(
        &repo,
        "canopa",
        &key,
        Some(&expires.to_string()),
    )?)?;
    let publication = Publication::open(&repo, &key)?;
    let first = write_catalog(&repo, Catalog::empty("canopa"), &publication)?;
    read_current_catalog(&repo, "canopa", &pin)?;
    crate::clock::advance(jiff::SignedDuration::from_hours(2));
    let error = read_current_catalog(&repo, "canopa", &pin).unwrap_err();
    assert!(format!("{error:#}").contains("expired"), "{error:#}");
    // An exact pin is still readable.
    read_catalog(&repo, &first, "canopa", &pin)?;
    let error = resign_catalog(&repo, "canopa", &key, &first).unwrap_err();
    assert!(format!("{error:#}").contains("expired"), "{error:#}");
    assert!(renew_trust(&repo, &key, 30)?);
    assert!(!renew_trust(&repo, &key, 30)?);
    resign_catalog(&repo, "canopa", &key, &first)?;
    let (catalog, _) = read_current_catalog(&repo, "canopa", &pin)?;
    assert_eq!(catalog.sequence, 2);
    Ok(())
}

#[test]
fn companion_lineage_guards_primary_successors_and_matches_the_companion() -> Result<()> {
    let repo = tempfile::tempdir()?;
    prepare_objects(repo.path())?;
    let (signer, anchor) = test_publication(repo.path(), "seed")?;
    let anchor = anchor.as_slice();
    let sha256 = write_catalog(repo.path(), Catalog::empty("seed"), &signer)?;
    let lineage = CatalogLineage::new(&read_catalog(repo.path(), &sha256, "seed", anchor)?);
    assert_eq!(lineage.sequence, 1);
    let pin = CatalogPin {
        publisher: "seed".to_owned(),
        sha256,
        build_trust: None,
        lineage: Some(lineage),
    };
    pin.read(repo.path(), "seed", anchor)?;

    let mut previous = Catalog::empty("canopa");
    previous.profiles_required = true;
    previous.sequence = 1;
    previous.release_profiles.insert(
        "desktop".to_owned(),
        ReleaseProfile {
            architecture: "x86_64".to_owned(),
            facets: BTreeMap::new(),
            variants: BTreeMap::new(),
            facet_overrides: BTreeSet::new(),
            companions: vec![pin.clone()],
            roots: BTreeMap::new(),
            composition: BTreeMap::new(),
            elf_library_dirs: vec![],
            elf_symbol_versions: false,
            elf_require_declarations: false,
            rollout_percentage: None,
            advisories: Vec::new(),
        },
    );
    let mut next = previous.clone();
    next.sequence = 2;
    previous.check_successor(&next)?;
    let changed_pin = |update: CatalogPin, expected: &str| {
        let mut successor = next.clone();
        successor
            .release_profiles
            .get_mut("desktop")
            .unwrap()
            .companions = vec![update];
        let error = previous.check_successor(&successor).unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
    };
    let mut update = pin.clone();
    update.lineage = None;
    changed_pin(update, "release drops companion lineage");
    let mut update = pin.clone();
    update.sha256 = digest(b"companion catalog at the same sequence");
    changed_pin(update, "companion catalog rollback or fork");
    let mut update = pin.clone();
    update.lineage.as_mut().unwrap().trust_root_sha256 = digest(b"another trust root");
    changed_pin(update, "release changes companion trust anchor");
    let mut update = pin;
    update.lineage.as_mut().unwrap().sequence = 2;
    let error = update.read(repo.path(), "seed", anchor).unwrap_err();
    assert!(format!("{error:#}").contains("signed companion lineage differs"));
    changed_pin(update, "companion catalog rollback or fork");
    Ok(())
}

#[test]
fn catalog_identity_is_the_digest_of_the_exact_signed_root() -> Result<()> {
    let repo = tempfile::tempdir()?;
    prepare_objects(repo.path())?;
    let (key, anchor) = test_publication(repo.path(), "canopa")?;
    let signer = SigningKey::open(&repo.path().join("signing-key.der"))?;
    let read = |hash: &str| read_catalog(repo.path(), hash, "canopa", &anchor);

    // The previous monolithic signed catalog format is not accepted.
    let legacy = r#"{"format":1,"publisher":"canopa","entries":{},"sequence":1}"#;
    let mut message = b"cps signed catalog v1\n".to_vec();
    message.extend_from_slice(legacy.as_bytes());
    let signed = format!(
        r#"{{"catalog":{legacy},"signature":"{}"}}"#,
        hex::encode(signer.sign(Purpose::Catalog, &message)?)
    );
    let hash = store(repo.path(), "catalogs", signed.as_bytes())?;
    assert!(read(&hash).is_err());

    let current = write_catalog(repo.path(), Catalog::empty("canopa"), &key)?;
    assert_eq!(read(&current)?.sequence, 1);
    let bytes = read_object(repo.path(), "catalogs", &current, CATALOG_ROOT_LIMIT)?;
    let payload = shards::open(&bytes)?.payload;
    // A signed payload in any other spelling is refused too, so a second
    // parser cannot read a different root from the same signed bytes.
    let spaced = [b"{ ".as_slice(), &payload[1..]].concat();
    let error = shards::Root::decode(&spaced).unwrap_err();
    assert!(format!("{error:#}").contains("not canonical"), "{error:#}");
    // Any other spelling of the same root is a different, unsigned object.
    let mut envelope: serde_json::Value = serde_json::from_slice(&bytes)?;
    for respelled in [
        serde_json::to_vec_pretty(&envelope)?,
        [bytes.as_slice(), b"\n"].concat(),
    ] {
        let hash = store(repo.path(), "catalogs", &respelled)?;
        assert!(read(&hash).is_err());
    }
    let sig = envelope["signatures"][0]["sig"]
        .as_str()
        .unwrap()
        .to_uppercase();
    envelope["signatures"][0]["sig"] = sig.into();
    let hash = store(repo.path(), "catalogs", &serde_json::to_vec(&envelope)?)?;
    assert!(read(&hash).is_err());
    // Re-encoding the payload is not what was signed.
    let reencoded: serde_json::Value = serde_json::from_slice(&payload)?;
    let reencoded = serde_json::to_vec_pretty(&reencoded)?;
    envelope["signed"] =
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, reencoded).into();
    let hash = store(repo.path(), "catalogs", &serde_json::to_vec(&envelope)?)?;
    let error = read(&hash).unwrap_err();
    assert!(
        format!("{error:#}").contains("catalog envelope")
            || format!("{error:#}").contains("invalid signature"),
        "{error:#}"
    );
    Ok(())
}

#[test]
fn signed_dependency_summaries_must_match_their_manifests() -> Result<()> {
    let manifest = |body: &str| {
        parse_manifest(&format!(
            "schema-version 1 kind=\"package-manifest\"\npackage \"apps/tool\" publisher=\"canopa\" version=\"1.0.0-0\" {{\n{body}}}\n"
        ))
    };
    let signed = manifest("    require \"library/one\"\n    provides \"cap/tool\"\n")?;
    let entry = CatalogEntry::new(digest(b"manifest"), &signed);
    entry.check_manifest(&signed)?;
    for changed in [
        "    require \"library/two\"\n    provides \"cap/tool\"\n",
        "    require \"library/one\"\n",
        "    provides \"cap/tool\"\n    require \"library/one\"\n    recommends \"x/y\"\n",
    ] {
        let error = entry.check_manifest(&manifest(changed)?).unwrap_err();
        assert!(format!("{error:#}").contains("dependency summary differs"));
    }
    // The summary round-trips through the shard encoding unchanged.
    let encoded = serde_json::to_vec(&entry)?;
    assert_eq!(serde_json::from_slice::<CatalogEntry>(&encoded)?, entry);
    Ok(())
}

/// A kept catalog withdraws what a newer one retires, but keeps the build
/// evidence that verifies installed copies.
#[test]
fn applied_withdrawals_keep_build_evidence() -> Result<()> {
    let id = "cps://canopa/apps/old@1.0.0-0";
    let mut kept = Catalog::empty("canopa");
    kept.entries.insert(
        id.to_owned(),
        CatalogEntry::digest_only(digest(id.as_bytes())),
    );
    kept.attestations
        .insert(id.to_owned(), digest(b"build evidence"));
    kept.sequence = 1;
    let mut newer = kept.clone();
    newer.withdraw(id)?;
    newer.sequence = 3;
    newer.prune_withdrawals(2)?;
    assert!(newer.retired.contains_key(id));

    kept.apply_withdrawals(&newer);
    assert!(kept.is_withdrawn(id) && !kept.is_active(id));
    assert_eq!(kept.attestations[id], digest(b"build evidence"));
    Ok(())
}

#[test]
fn successors_drop_withdrawals_only_through_the_signed_pruning_cutoff() -> Result<()> {
    let id = "cps://canopa/apps/old@1.0.0-0";
    let keep = "cps://canopa/apps/kept@1.0.0-0";
    let mut previous = Catalog::empty("canopa");
    for id in [id, keep] {
        previous.entries.insert(
            id.to_owned(),
            CatalogEntry::digest_only(digest(id.as_bytes())),
        );
    }
    previous.sequence = 1;
    previous.withdraw(id)?;
    previous.withdraw(keep)?;
    previous.sequence = 2;
    previous.release_profiles.insert(
        "desktop".to_owned(),
        ReleaseProfile {
            architecture: "x86_64".to_owned(),
            facets: BTreeMap::new(),
            companions: Vec::new(),
            roots: BTreeMap::new(),
            variants: BTreeMap::new(),
            facet_overrides: BTreeSet::new(),
            composition: BTreeMap::from([("apps/kept".to_owned(), digest(keep.as_bytes()))]),
            elf_library_dirs: Vec::new(),
            elf_symbol_versions: false,
            elf_require_declarations: false,
            rollout_percentage: None,
            advisories: Vec::new(),
        },
    );

    // Dropping a withdrawal without a cutoff, or rewriting it, is a fork.
    let mut next = previous.clone();
    next.sequence = 3;
    next.withdrawals.remove(id);
    let error = previous.check_successor(&next).unwrap_err();
    assert!(format!("{error:#}").contains("drops or changes the withdrawal"));
    next.retired.insert(
        id.to_owned(),
        Retired {
            manifest: digest(id.as_bytes()),
            withdrawn: 2,
        },
    );
    let error = previous.check_successor(&next).unwrap_err();
    assert!(format!("{error:#}").contains("drops or changes the withdrawal"));
    next.pruned_through = 2;
    previous.check_successor(&next)?;
    next.retired.get_mut(id).unwrap().manifest = digest(b"another manifest");
    assert!(previous.check_successor(&next).is_err());

    // Pruning keeps records that a signed composition names.
    let mut pruned = previous.clone();
    assert_eq!(pruned.prune_withdrawals(2)?, 1);
    assert!(pruned.withdrawals.contains_key(keep) && pruned.retired.contains_key(id));
    assert!(pruned.is_withdrawn(id) && !pruned.is_active(id));
    pruned.sequence = 3;
    previous.check_successor(&pruned)?;
    let error = pruned.clone().prune_withdrawals(1).unwrap_err();
    assert!(format!("{error:#}").contains("must not move back"));
    assert!(pruned.clone().prune_withdrawals(4).is_err());

    // Tombstones are kept forever and the cutoff never moves back.
    let mut later = pruned.clone();
    later.sequence = 4;
    later.retired.clear();
    assert!(pruned.check_successor(&later).is_err());
    let mut later = pruned.clone();
    later.sequence = 4;
    later.pruned_through = 1;
    assert!(pruned.check_successor(&later).is_err());
    // An active package may be withdrawn and pruned between two catalogs.
    let mut skipped = Catalog::empty("canopa");
    skipped.sequence = 1;
    skipped.entries.insert(
        keep.to_owned(),
        CatalogEntry::digest_only(digest(keep.as_bytes())),
    );
    let mut later = skipped.clone();
    later.sequence = 5;
    later.entries.clear();
    later.pruned_through = 3;
    later.retired.insert(
        keep.to_owned(),
        Retired {
            manifest: digest(keep.as_bytes()),
            withdrawn: 2,
        },
    );
    skipped.check_successor(&later)?;
    later.retired.get_mut(keep).unwrap().withdrawn = 1;
    assert!(skipped.check_successor(&later).is_err());
    Ok(())
}

#[test]
fn shards_partition_records_by_name_hash() -> Result<()> {
    let repo = tempfile::tempdir()?;
    prepare_objects(repo.path())?;
    let (key, anchor) = test_publication(repo.path(), "canopa")?;
    let mut catalog = Catalog::empty("canopa");
    for number in 0..64 {
        let id = format!("cps://canopa/bulk/pkg-{number}@1.0.0-0");
        let entry = CatalogEntry::digest_only(digest(id.as_bytes()));
        catalog.entries.insert(id, entry);
    }
    let hash = write_catalog(repo.path(), catalog, &key)?;
    let read = read_catalog(repo.path(), &hash, "canopa", &anchor)?;
    assert_eq!(read.entries.len(), 64);
    for (prefix, shard) in &read.layout.loaded {
        assert!(
            shard
                .entries
                .keys()
                .all(|id| shard_of_id(id).unwrap() == *prefix)
        );
    }
    // A shard holding a record of another prefix is rejected.
    let (prefix, shard) = read.layout.loaded.iter().next().unwrap();
    let mut forged = (**shard).clone();
    let foreign = (0..)
        .map(|number| format!("cps://canopa/other/pkg-{number}@1.0.0-0"))
        .find(|id| shard_of_id(id).unwrap() != *prefix)
        .unwrap();
    forged
        .entries
        .insert(foreign, CatalogEntry::digest_only(digest(b"foreign")));
    let bytes = forged.encode()?;
    assert!(shards::decode_shard(&bytes, &digest(&bytes)).is_err());

    // The self-contained archive round-trips and checks every shard.
    let archive = catalog_bytes(repo.path(), &hash)?;
    assert_eq!(archived_catalog_hash(&archive)?, hash);
    let decoded = decode_archived_catalog(&archive, &hash, "canopa", &anchor)?;
    assert_eq!(decoded.entries, read.entries);
    assert!(decode_archived_catalog(&archive, &digest(b"x"), "canopa", &anchor).is_err());
    Ok(())
}

#[test]
fn catalog_successors_preserve_signed_renames() -> Result<()> {
    let mut previous = Catalog::empty("canopa");
    let old = "cps://canopa/apps/old@1.0.0-0";
    let new = "cps://canopa/apps/new@1.0.0-0";
    for id in [old, new] {
        previous.entries.insert(
            id.to_owned(),
            CatalogEntry::digest_only(digest(id.as_bytes())),
        );
    }
    previous.rename("cps://canopa/apps/old@2.0.0-0", "apps/new".into())?;
    previous.sequence = 1;
    let mut next = previous.clone();
    next.sequence = 2;
    next.withdraw(new)?;
    assert_eq!(next.rename_targets()?["apps/old"], "apps/new");
    previous.check_successor(&next)?;
    next.renames.clear();
    let error = previous.check_successor(&next).unwrap_err();
    assert!(format!("{error:#}").contains("drops or changes the signed rename"));
    next.renames.insert("apps/old".into(), "apps/other".into());
    assert!(previous.check_successor(&next).is_err());
    Ok(())
}

#[test]
fn catalog_successors_preserve_signed_publication_records() -> Result<()> {
    let active = "cps://canopa/desktop@2.0.0-0".to_owned();
    let withdrawn = "cps://canopa/desktop@1.0.0-0".to_owned();
    let manifest = CatalogEntry::digest_only(digest(b"active manifest"));
    let attestation = digest(b"build evidence");
    let previous = Catalog {
        publisher: "canopa".to_owned(),
        track: Track::default(),
        end_of_life: None,
        entries: BTreeMap::from([(active.clone(), manifest.clone())]),
        file_index: false,
        attestations: BTreeMap::from([(active.clone(), attestation.clone())]),
        attestations_required: true,
        toolchains_verified: true,
        build_inputs: BTreeMap::from([(
            active.clone(),
            serde_json::from_value(serde_json::json!({
                "recipe": digest(b"reviewed recipe"),
                "templates": [digest(b"reviewed manifest")],
            }))?,
        )]),
        reproducibility: BTreeMap::new(),
        source_archives_required: false,
        withdrawals: BTreeMap::from([(
            withdrawn.clone(),
            Withdrawal {
                manifest: CatalogEntry::digest_only(digest(b"withdrawn manifest")),
                attestation: Some(digest(b"withdrawn build evidence")),
                sequence: 1,
            },
        )]),
        retired: BTreeMap::new(),
        pruned_through: 0,
        sequence: 1,
        profiles_required: true,
        obsoletions: BTreeMap::from([("desktop/retired".to_owned(), "2.0.0-0".parse()?)]),
        renames: BTreeMap::new(),
        trust: TrustChain::default(),
        trust_keys: BTreeSet::new(),
        trust_genesis: String::new(),
        release_profiles: BTreeMap::from([(
            "desktop".to_owned(),
            ReleaseProfile {
                architecture: "x86_64".to_owned(),
                facets: BTreeMap::new(),
                variants: BTreeMap::new(),
                facet_overrides: BTreeSet::new(),
                companions: Vec::new(),
                roots: BTreeMap::new(),
                composition: BTreeMap::new(),
                elf_library_dirs: vec!["/usr/lib".to_owned()],
                elf_symbol_versions: true,
                elf_require_declarations: false,
                rollout_percentage: None,
                advisories: Vec::new(),
            },
        )]),
        layout: Layout::default(),
    };
    let mut next = previous.clone();
    next.sequence = 3;
    previous.check_successor(&next)?;

    let inputs = next.build_inputs.remove(&active).unwrap();
    let error = previous.check_successor(&next).unwrap_err();
    assert!(format!("{error:#}").contains("drops or changes the rebuild inputs"));
    next.build_inputs.insert(active.clone(), inputs);
    let mut with_sources = previous.clone();
    with_sources
        .build_inputs
        .get_mut(&active)
        .unwrap()
        .sources_archived = true;
    let error = with_sources.check_successor(&next).unwrap_err();
    assert!(format!("{error:#}").contains("drops or changes the rebuild inputs"));
    next.build_inputs.get_mut(&active).unwrap().sources_archived = true;
    previous.check_successor(&next)?;

    // Reproducibility status transitions: unverified -> non-reproducible -> reproducible
    // are allowed, while dropping or downgrading a verified reproducible build is rejected.
    let mut non_repro = previous.clone();
    non_repro.reproducibility.insert(
        active.clone(),
        rebuild::ReproducibilityRecord::non_reproducible(Some("embeds timestamp".into()))?,
    );
    let mut repro = previous.clone();
    repro.sequence = 2;
    repro.reproducibility.insert(
        active.clone(),
        rebuild::ReproducibilityRecord::reproducible(None),
    );
    non_repro.check_successor(&repro)?;
    let error = repro.check_successor(&next).unwrap_err();
    assert!(format!("{error:#}").contains("drops or downgrades the reproducibility status"));
    let mut downgraded = next.clone();
    downgraded.reproducibility.insert(
        active.clone(),
        rebuild::ReproducibilityRecord::non_reproducible(None)?,
    );
    let error = repro.check_successor(&downgraded).unwrap_err();
    assert!(format!("{error:#}").contains("drops or downgrades the reproducibility status"));
    let witness = digest(b"witness builder");
    let mut witnessed = next.clone();
    witnessed.reproducibility.insert(
        active.clone(),
        rebuild::ReproducibilityRecord::reproducible(Some(witness)),
    );
    repro.check_successor(&witnessed)?;
    let mut dropped_witness = next.clone();
    dropped_witness.sequence = 4;
    dropped_witness.reproducibility.insert(
        active.clone(),
        rebuild::ReproducibilityRecord::reproducible(None),
    );
    let error = witnessed.check_successor(&dropped_witness).unwrap_err();
    assert!(format!("{error:#}").contains("drops or downgrades the reproducibility status"));

    with_sources.source_archives_required = true;
    let error = with_sources.check_source_archives().unwrap_err();
    assert!(format!("{error:#}").contains(&withdrawn));
    let error = with_sources.check_successor(&next).unwrap_err();
    assert!(format!("{error:#}").contains("disables the publisher's source archive requirement"));
    let added = "cps://canopa/new@1.0.0-0";
    next.entries.insert(added.to_owned(), manifest.clone());
    let error = previous.check_successor(&next).unwrap_err();
    assert!(format!("{error:#}").contains("omits rebuild inputs for new package"));
    next.entries.remove(added);

    next.attestations_required = false;
    assert!(previous.check_successor(&next).is_err());
    next.attestations_required = true;
    next.toolchains_verified = false;
    let error = previous.check_successor(&next).unwrap_err();
    assert!(format!("{error:#}").contains("disables the publisher's toolchain verification"));
    let mut unchecked = previous.clone();
    unchecked.toolchains_verified = false;
    next.toolchains_verified = true;
    let error = unchecked.check_successor(&next).unwrap_err();
    assert!(
        format!("{error:#}")
            .contains("claims toolchain verification after packages were published")
    );

    next.track = "2027".parse()?;
    let error = previous.check_successor(&next).unwrap_err();
    assert!(format!("{error:#}").contains("from track rolling to track 2027"));
    next.track = Track::default();
    let mut ended = previous.clone();
    ended.end_of_life = Some("2029".parse()?);
    let error = ended.check_successor(&next).unwrap_err();
    assert!(format!("{error:#}").contains("revokes or changes the end of life"));
    next.end_of_life = Some("2030".parse()?);
    assert!(ended.check_successor(&next).is_err());
    next.end_of_life = Some("2029".parse()?);
    ended.check_successor(&next)?;
    next.end_of_life = None;

    next.profiles_required = false;
    assert!(previous.check_successor(&next).is_err());
    next.profiles_required = true;
    next.release_profiles
        .get_mut("desktop")
        .unwrap()
        .elf_symbol_versions = false;
    assert!(
        previous
            .check_successor(&next)
            .unwrap_err()
            .to_string()
            .contains("ELF symbol version checking")
    );
    next.release_profiles
        .get_mut("desktop")
        .unwrap()
        .elf_symbol_versions = true;
    next.obsoletions.clear();
    assert!(previous.check_successor(&next).is_err());
    next.obsoletions
        .insert("desktop/retired".to_owned(), "1.0.0-0".parse()?);
    assert!(previous.check_successor(&next).is_err());
    next.obsoletions
        .insert("desktop/retired".to_owned(), "3.0.0-0".parse()?);
    previous.check_successor(&next)?;

    next.attestations.remove(&active);
    assert!(previous.check_successor(&next).is_err());
    next.entries.remove(&active);
    assert!(previous.check_successor(&next).is_err());
    next.withdrawals.insert(
        active,
        Withdrawal {
            manifest,
            attestation: Some(attestation),
            sequence: 2,
        },
    );
    previous.check_successor(&next)?;

    next.withdrawals.remove(&withdrawn);
    assert!(previous.check_successor(&next).is_err());
    Ok(())
}

#[test]
fn metadata_and_payload_reads_are_bounded() -> Result<()> {
    let repo = tempfile::tempdir()?;
    let path = repo.path();
    fs::create_dir(path.join("catalogs"))?;
    fs::create_dir(path.join("blobs"))?;
    let hash = digest(b"abc");
    File::create(path.join("catalogs").join(&hash))?.set_len(CATALOG_LIMIT + 1)?;
    let error = read_object(path, "catalogs", &hash, CATALOG_LIMIT).unwrap_err();
    assert!(format!("{error:#}").contains("exceeds"));
    fs::write(path.join("current"), vec![b'a'; 66])?;
    assert!(read_current(path).is_err());

    let blob = path.join("blobs").join(&hash);
    let node = Node::File {
        sha256: hash,
        size: 3,
        mode: 0o644,
        owner: "root".into(),
        group: "root".into(),
        capabilities: None,
    };
    fs::write(&blob, b"abcd")?;
    let mut destination = tempfile::tempfile()?;
    assert!(
        stage_blob(path, &node, &mut destination)
            .unwrap_err()
            .to_string()
            .contains("length mismatch")
    );
    assert_eq!(destination.metadata()?.len(), 0);
    fs::write(&blob, b"xyz")?;
    assert!(
        stage_blob(path, &node, &mut destination)
            .unwrap_err()
            .to_string()
            .contains("digest mismatch")
    );
    destination.set_len(0)?;
    destination.rewind()?;
    fs::write(&blob, b"abc")?;
    stage_blob(path, &node, &mut destination)?;
    destination.rewind()?;
    assert_eq!(digest_reader(destination)?, digest(b"abc"));
    Ok(())
}

#[test]
fn rejects_old_json_manifests() -> Result<()> {
    let repo = tempfile::tempdir()?;
    fs::create_dir(repo.path().join("manifests"))?;
    let bytes = br#"{"format":1,"publisher":"canopa","name":"test/legacy","version":"1.0.0-0","dependency":[{"kind":"require","package":"library/one","version":null},{"kind":"incorporate","package":"library/two","version":"=1.0.0-0"}],"action":[]}"#;
    let hash = store(repo.path(), "manifests", bytes)?;
    assert!(load_manifest(repo.path(), hash.clone()).is_err());
    let old_record = serde_json::json!({
        "sha256": hash,
        "manifest": serde_json::from_slice::<Manifest>(bytes)?,
    });
    assert!(serde_json::from_value::<Published>(old_record).is_err());
    Ok(())
}

#[test]
fn ed25519_to_ml_dsa_65_cutover_reuses_objects_and_rejects_retired_keys() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    let proto = dir.path().join("proto");
    fs::create_dir_all(proto.join("usr/bin"))?;
    fs::write(proto.join("usr/bin/hello"), b"hello")?;
    let manifest_path = dir.path().join("hello.kdl");
    fs::write(
        &manifest_path,
        "schema-version 1 kind=\"package-manifest\"\npackage \"apps/hello\" publisher=\"canopa\" version=\"1.0.0-1\" {\n    file \"usr/bin/hello\" mode=\"0755\"\n}\n",
    )?;

    // Start with an Ed25519 trust root and catalog.
    let old_priv = dir.path().join("old.der");
    fs::write(&old_priv, generate_ed25519_signing_key()?)?;
    let v1_path = init_trust(&repo, "canopa", &old_priv, None)?;
    let pinned_v1 = read_trust_root(&v1_path)?;
    publish(&repo, &proto, &manifest_path, &old_priv)?;
    let old_catalog = read_current(&repo)?;
    let old_shards = catalog_shards(&repo, &old_catalog)?;
    assert!(!old_shards.is_empty());

    // Rotate to ML-DSA-65 root and catalog keys and re-sign without republishing packages.
    let new_priv = dir.path().join("new.der");
    let new_doc = generate_signing_key()?;
    fs::write(&new_priv, &new_doc)?;
    let new_pub = dir.path().join("new-pub.der");
    fs::write(
        &new_pub,
        parse_signing_key(&new_doc)?.public_key().spki_der(),
    )?;
    let v2_path = rotate_trust(
        &repo,
        &TrustDraft {
            root_keys: std::slice::from_ref(&new_pub),
            catalog_keys: std::slice::from_ref(&new_pub),
            ..TrustDraft::default()
        },
        &[old_priv.clone(), new_priv.clone()],
    )?;
    let pinned_v2 = read_trust_root(&v2_path)?;
    let new_catalog = resign_catalog(&repo, "canopa", &new_priv, &old_catalog)?;
    assert_ne!(new_catalog, old_catalog);
    // Shards are reused untouched.
    assert_eq!(catalog_shards(&repo, &new_catalog)?, old_shards);

    // Both v1 (upgrading) and v2 (fresh) pins accept the ML-DSA-65 catalog.
    let (loaded, hash) = read_current_catalog(&repo, "canopa", &pinned_v1)?;
    assert_eq!(hash, new_catalog);
    assert!(loaded.is_active("cps://canopa/apps/hello@1.0.0-1"));
    read_current_catalog(&repo, "canopa", &pinned_v2)?;

    // The rotated v2 trust root rejects the retired Ed25519 catalog, and
    // publishing with the retired Ed25519 key fails.
    assert!(read_fresh_catalog(&repo, &old_catalog, "canopa", &pinned_v2).is_err());
    assert!(read_catalog(&repo, &old_catalog, "canopa", &pinned_v2).is_err());
    assert!(publish(&repo, &proto, &manifest_path, &old_priv).is_err());
    Ok(())
}

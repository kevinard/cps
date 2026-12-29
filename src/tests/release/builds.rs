//! Build attestations, toolchain closures, rebuild inputs, and
//! reproducibility.

use super::*;

#[test]
fn publisher_independently_checks_the_signed_toolchain_closure() -> Result<()> {
    use crate::kdl_format::build::PublisherPin;

    let f = Fixture::new()?;
    let seed = Fixture::new()?;
    let tools = Fixture::new()?;
    let builder = Fixture::new()?;
    let library = "build/library";
    let compiler = "build/compiler";
    seed.package_as("seed", library, "1.0.0-0", String::new())?;
    seed.package_as("seed", library, "2.0.0-0", String::new())?;
    tools.package_as(
        "tools",
        compiler,
        "1.0.0-0",
        format!("    require {library:?}\n"),
    )?;
    let sources = [("seed", &seed), ("tools", &tools)]
        .into_iter()
        .map(|(name, source)| -> Result<_> {
            let key = read_trust_root(&source.trust)?;
            let release = snapshot(&source.repo, name, &key, None)?;
            Ok((
                PublisherPin {
                    name: name.to_owned(),
                    catalog_sha256: crate::repo::read_current(&source.repo)?,
                    key_sha256: digest(&key),
                },
                release.packages,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let package = |name: &str, version: &str| {
        let published = sources
            .iter()
            .flat_map(|(_, packages)| packages)
            .find(|pkg| pkg.manifest.name == name && pkg.manifest.version.to_string() == version)
            .unwrap();
        PinnedPackage {
            publisher: published.manifest.publisher.clone(),
            version: published.manifest.version.clone(),
            sha256: published.sha256.clone(),
        }
    };
    let config = f.dir.path().join("toolchain.kdl");
    fs::write(
        &config,
        format!(
            r#"schema-version 1 kind="toolchain-config"
publisher "seed" {{ repository {:?}; trust-root {:?}; }}
publisher "tools" {{ repository {:?}; trust-root {:?}; }}
"#,
            seed.repo, seed.trust, tools.repo, tools.trust
        ),
    )?;
    let bundle = f.dir.path().join("bundle");
    fs::create_dir_all(bundle.join("proto"))?;
    let manifest =
        b"schema-version 1 kind=\"package-manifest\"\npackage \"test/compiled\" publisher=\"canopa\" version=\"1.0.0-0\"\n";
    crate::build::write_explicit_outputs(&bundle, &[("manifest.kdl", manifest)])?;
    let mut recipe =
        "schema-version 1 kind=\"build-recipe\"\nbuild architecture=\"x86_64\" epoch=1700000000 {\n    toolchain solver=\"sat-v2\" {\n"
            .to_owned();
    for (pin, _) in &sources {
        recipe.push_str(&format!(
            "        publisher {:?} catalog-sha256={:?} key-sha256={:?}\n",
            pin.name, pin.catalog_sha256, pin.key_sha256
        ));
    }
    recipe.push_str(&format!(
        "        package \"cps://tools/{compiler}@1.0.0-0\"\n    }}\n    manifest \"manifest.kdl\" sha256={:?}\n    script \"true\"\n}}\n",
        digest(manifest),
    ));
    let reviewed = digest(recipe.as_bytes());
    fs::write(bundle.join("build.kdl"), &recipe)?;
    let sign = |library_version: Option<&str>| -> Result<()> {
        let mut package_manifests =
            BTreeMap::from([(compiler.to_owned(), package(compiler, "1.0.0-0"))]);
        if let Some(version) = library_version {
            package_manifests.insert(library.to_owned(), package(library, version));
        }
        let envelope = attestation::sign(
            &crate::repo::SigningKey::open(&builder.private)?,
            attestation::BuildStatement {
                manifests: &[parse_manifest(std::str::from_utf8(manifest)?)?],
                recipe: &build::parse(&recipe)?,
                recipe_bytes: recipe.as_bytes(),
                toolchain: Toolchain {
                    publishers: sources.iter().map(|(pin, _)| pin.clone()).collect(),
                    absent_bootstrap_packages: Default::default(),
                    package_manifests,
                },
                artifacts: &BTreeMap::new(),
                proto: &crate::image::root::Root::open(&bundle.join("proto"))?,
                runs: attestation::BuildRuns::Reproducible,
            },
        )?;
        fs::write(bundle.join("attestation.json"), envelope)?;
        Ok(())
    };
    // A higher version on the current pointer cannot change a reviewed pin.
    seed.package_as("seed", library, "3.0.0-0", String::new())?;
    fs::create_dir_all(&f.repo)?;
    let policy = f.repo.join("publish-policy.kdl");
    let write_policy = |strict: bool| {
        let setting = if strict { "#true" } else { "#false" };
        fs::write(
            &policy,
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" verify-toolchains={setting} {{
    builder-key {:?}
    approve "test/compiled" version="1.0.0-0" sha256="{reviewed}" toolchain-config="../toolchain.kdl"
}}
"#,
                builder.public
            ),
        )
    };
    write_policy(true)?;
    let publish = || publish_bundle(&f.repo, &bundle, &f.private, &builder.public, &reviewed);
    let release = f.dir.path().join("release.kdl");
    fs::copy(&builder.public, f.dir.path().join("builder.der"))?;
    fs::write(
        &release,
        format!(
            r#"schema-version 1 kind="publish-release"
release "canopa" base-sha256="empty" {{
    bundle "cps://canopa/test/compiled@1.0.0-0" path="bundle" builder-key="builder.der" recipe-sha256="{reviewed}"
}}
"#
        ),
    )?;
    for version in [None, Some("1.0.0-0")] {
        sign(version)?;
        for error in [
            publish().unwrap_err(),
            publish_release(&f.repo, &f.private, &release).unwrap_err(),
        ] {
            assert!(
                format!("{error:#}").contains(
                    "attested toolchain differs from the independently resolved toolchain"
                )
            );
        }
        assert!(!f.repo.join("current").exists());
    }
    sign(Some("2.0.0-0"))?;
    let current = publish_release(&f.repo, &f.private, &release)?;
    publish()?;
    write_policy(false)?;
    let error = publish().unwrap_err();
    assert!(format!("{error:#}").contains("protected repository requires toolchain verification"));
    assert_eq!(fs::read_to_string(f.repo.join("current"))?.trim(), current);
    Ok(())
}

#[test]
fn bundle_cannot_claim_a_different_architecture_than_its_build() -> Result<()> {
    let f = Fixture::new()?;
    let action = f.file(COMPOSITOR, "different target", "0755", "")?;
    fs::write(
        &f.recipe,
        format!(
            "schema-version 1 kind=\"package-manifest\"\npackage \"desktop/compositor\" publisher=\"canopa\" version=\"1.0.0-0\" architecture=\"aarch64\" {{\n{action}}}\n"
        ),
    )?;
    publish(&f.repo, &f.proto, &f.recipe, &f.private)?;
    let catalog = fs::read_to_string(f.repo.join("current"))?;
    let builder = Fixture::new()?;
    let error = attach_evidence(&f, catalog.trim(), &builder).unwrap_err();
    assert!(format!("{error:#}").contains("targets architecture aarch64, expected x86_64"));
    assert_eq!(fs::read_to_string(f.repo.join("current"))?, catalog);
    let release = snapshot(
        &f.repo,
        "canopa",
        &read_trust_root(&f.trust)?,
        Some(catalog.trim()),
    )?;
    let package = &release.packages[0];
    let published = FileDigest {
        sha256: package.sha256.clone(),
        size: fs::metadata(f.repo.join("manifests").join(&package.sha256))?.len(),
    };
    let trust = attestation::BuildTrust::load(1, std::slice::from_ref(&builder.public))?;
    let envelope = fs::read(f.dir.path().join("bundle/attestation.json"))?;
    let error = trust
        .verify(&envelope, &package.manifest, published)
        .unwrap_err();
    assert!(format!("{error:#}").contains("targets architecture aarch64, expected x86_64"));
    Ok(())
}

#[test]
fn one_build_publishes_several_packages_under_one_attestation() -> Result<()> {
    use crate::{build::expand, kdl_format::manifest_text};

    let f = Fixture::new()?;
    let builder = Fixture::new()?;
    let work = f.dir.path();
    let compiler_template = br#"schema-version 1 kind="package-manifest"
package "devel/compiler" publisher="canopa" license="GPL-3.0-or-later WITH GCC-exception-3.1" homepage="https://gcc.gnu.org/" {
    require "runtime/libcc" version="={version}"
    collect "usr/bin/*"
    collect "usr/include/**"
}
"#;
    let runtime_template = br#"schema-version 1 kind="package-manifest"
package "runtime/libcc" publisher="canopa" {
    file "usr/lib/libcc.so.1" mode="0755"
}
"#;
    let catalog = digest(b"pinned toolchain");
    let key_hash = digest(&read_trust_root(&f.trust)?);
    let recipe = format!(
        "schema-version 1 kind=\"build-recipe\"\nbuild architecture=\"x86_64\" epoch=1700000000 {{\n    toolchain solver=\"sat-v2\" {{ publisher \"seed\" catalog-sha256=\"{catalog}\" key-sha256=\"{key_hash}\"; package \"build/tool\"; }}\n    version \"2.1.0-1\" upstream-version=\"2.1\"\n    manifest \"compiler.kdl\" sha256=\"{}\"\n    manifest \"runtime.kdl\" sha256=\"{}\"\n    discard \"usr/share/info/**\"\n    script \"true\"\n}}\n",
        digest(compiler_template),
        digest(runtime_template),
    );
    let reviewed = digest(recipe.as_bytes());
    let parsed = build::parse(&recipe)?;
    let templates = [compiler_template.as_slice(), runtime_template]
        .into_iter()
        .map(|text| build::parse_template(std::str::from_utf8(text).unwrap(), &parsed))
        .collect::<Result<Vec<_>>>()?;
    let file = |inode, executable| expand::Entry::File {
        executable,
        inode: (1, inode),
    };
    let tree = expand::Tree::from([
        ("usr/bin/cc".into(), file(1, true)),
        ("usr/bin/c++".into(), file(1, true)),
        ("usr/include/cc.h".into(), file(2, false)),
        ("usr/lib/libcc.so.1".into(), file(3, true)),
        ("usr/share/info/cc.info".into(), file(4, false)),
    ]);
    let manifests = expand::expand(&templates, &parsed.discard, &tree)?;
    let payloads: [(&str, &[u8]); 3] = [
        ("usr/bin/c++", b"compiler"),
        ("usr/include/cc.h", b"header"),
        ("usr/lib/libcc.so.1", b"runtime"),
    ];
    let bundle = work.join("bundle");
    let mut artifacts = BTreeMap::new();
    for (path, bytes) in payloads {
        let target = bundle.join("proto").join(path);
        fs::create_dir_all(target.parent().unwrap())?;
        fs::write(target, bytes)?;
        artifacts.insert(
            path.to_owned(),
            FileDigest {
                sha256: digest(bytes),
                size: bytes.len() as u64,
            },
        );
    }
    fs::write(bundle.join("build.kdl"), &recipe)?;
    fs::create_dir_all(bundle.join("templates"))?;
    fs::write(bundle.join("templates/compiler.kdl"), compiler_template)?;
    fs::write(bundle.join("templates/runtime.kdl"), runtime_template)?;
    for manifest in &manifests {
        let path = bundle.join(crate::build::expanded_manifest_path(&manifest.name));
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, manifest_text(manifest))?;
    }
    let envelope = attestation::sign(
        &crate::repo::SigningKey::open(&builder.private)?,
        attestation::BuildStatement {
            manifests: &manifests,
            recipe: &parsed,
            recipe_bytes: recipe.as_bytes(),
            toolchain: Toolchain {
                publishers: parsed.toolchain.clone(),
                absent_bootstrap_packages: Default::default(),
                package_manifests: BTreeMap::from([(
                    "build/tool".into(),
                    PinnedPackage {
                        publisher: "seed".into(),
                        version: "1.0.0-0".parse()?,
                        sha256: digest(b"tool"),
                    },
                )]),
            },
            artifacts: &artifacts,
            proto: &crate::image::root::Root::open(&bundle.join("proto"))?,
            runs: attestation::BuildRuns::Reproducible,
        },
    )?;
    fs::write(bundle.join("attestation.json"), &envelope)?;
    let compiler = "cps://canopa/devel/compiler@2.1.0-1";
    let runtime = "cps://canopa/runtime/libcc@2.1.0-1";

    // An expanded manifest must be what its pinned template can produce.
    let tampered = work.join("tampered");
    copy_tree(&bundle, &tampered)?;
    let mut changed = manifests[0].clone();
    changed.dependency.clear();
    fs::write(
        tampered.join("manifests/devel/compiler.kdl"),
        manifest_text(&changed),
    )?;
    let error =
        publish_bundle(&f.repo, &tampered, &f.private, &builder.public, &reviewed).unwrap_err();
    assert!(
        format!("{error:#}").contains("differs from its template"),
        "{error:#}"
    );

    fs::create_dir_all(&f.repo)?;
    let policy = |approved: &[&str]| {
        let approvals: String = approved
            .iter()
            .map(|name| {
                format!("    approve \"{name}\" version=\"2.1.0-1\" sha256=\"{reviewed}\"\n")
            })
            .collect();
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                "schema-version 1 kind=\"publish-policy\"\npublisher \"canopa\" archive-build-inputs=#true {{\n    builder-key {:?}\n{approvals}}}\n",
                builder.public
            ),
        )
    };
    policy(&["devel/compiler"])?;
    let error =
        publish_bundle(&f.repo, &bundle, &f.private, &builder.public, &reviewed).unwrap_err();
    assert!(format!("{error:#}").contains("not approved for cps://canopa/runtime/libcc"));
    assert!(!f.repo.join("current").exists());
    policy(&["devel/compiler", "runtime/libcc"])?;
    let ids = publish_bundle(&f.repo, &bundle, &f.private, &builder.public, &reviewed)?;
    assert_eq!(ids, [compiler, runtime]);
    assert_eq!(
        read_attestation(&f.repo, "canopa", &f.trust, compiler)?,
        read_attestation(&f.repo, "canopa", &f.trust, runtime)?
    );

    // Clients verify each package against the shared statement.
    let release = snapshot(&f.repo, "canopa", &read_trust_root(&f.trust)?, None)?;
    let trust = attestation::BuildTrust::load(1, std::slice::from_ref(&builder.public))?;
    for package in &release.packages {
        release.builds.verify(&f.repo, [&trust], package)?;
    }
    let installed = release
        .packages
        .iter()
        .find(|package| package.manifest.name == "devel/compiler")
        .unwrap();
    assert_eq!(
        installed.manifest.license.as_deref(),
        Some("GPL-3.0-or-later WITH GCC-exception-3.1")
    );
    assert_eq!(installed.manifest.upstream_version.as_deref(), Some("2.1"));
    assert!(installed.manifest.action.iter().any(|action| matches!(
        action,
        crate::model::Action::Hardlink { path, target, .. } if path == "usr/bin/cc" && target == "usr/bin/c++"
    )));

    // A rebuild of either package proves both came from the admitted build.
    for id in [compiler, runtime] {
        assert_eq!(
            crate::verify_rebuild(&f.repo, "canopa", &f.trust, id, None, &bundle, None)?,
            3
        );
    }
    // CPS now records the architecture, which this admitted build predates.
    let rebuilt = work.join("rebuilt");
    copy_tree(&bundle, &rebuilt)?;
    let mut recorded = manifests[1].clone();
    recorded.architecture = Some("x86_64".into());
    fs::write(
        rebuilt.join("manifests/runtime/libcc.kdl"),
        manifest_text(&recorded),
    )?;
    crate::verify_rebuild(&f.repo, "canopa", &f.trust, runtime, None, &rebuilt, None)?;
    let error = crate::verify_rebuild(&f.repo, "canopa", &f.trust, runtime, None, &tampered, None)
        .unwrap_err();
    assert!(format!("{error:#}").contains("differs from its template"));
    let partial = work.join("partial");
    copy_tree(&bundle, &partial)?;
    fs::remove_file(partial.join("proto/usr/lib/libcc.so.1"))?;
    assert!(
        crate::verify_rebuild(&f.repo, "canopa", &f.trust, compiler, None, &partial, None).is_err()
    );

    let inputs = work.join("inputs");
    let path = crate::export_rebuild_inputs(&f.repo, "canopa", &f.trust, runtime, None, &inputs)?;
    assert_eq!(fs::read(path)?, recipe.as_bytes());
    assert_eq!(
        fs::read(inputs.join("source/compiler.kdl"))?,
        compiler_template
    );
    assert_eq!(
        fs::read(inputs.join("source/runtime.kdl"))?,
        runtime_template
    );
    Ok(())
}

#[test]
fn rebuild_inputs_survive_withdrawal_and_are_verified_in_fresh_mirror_caches() -> Result<()> {
    let f = Fixture::new()?;
    let builder = Fixture::new()?;
    let work = f.dir.path();
    let id = "cps://canopa/test/rebuild@1.0.0-0";
    let output = "usr/share/cps/reference";
    let bytes = b"deterministic build output";
    let source_bytes = b"pinned source bytes";
    let source_hash = digest(source_bytes);
    let manifest = br#"schema-version 1 kind="package-manifest"
// Reviewed bytes and layout
package "test/rebuild" publisher="canopa" version="1.0.0-0" {
    file "usr/share/cps/reference" mode="0644"
}
"#;
    let catalog = digest(b"pinned toolchain");
    let key_hash = digest(&read_trust_root(&f.trust)?);
    let recipe = format!(
        "schema-version 1 kind=\"build-recipe\"\nbuild architecture=\"x86_64\" epoch=1700000000 {{\n    toolchain solver=\"sat-v2\" {{ publisher \"seed\" catalog-sha256=\"{catalog}\" key-sha256=\"{key_hash}\"; package \"build/tool\"; }}\n    manifest \"build.kdl/nested/manifest.kdl\" sha256=\"{}\"\n    source \"input\" sha256=\"{source_hash}\" size={}\n    script \"true\"\n}}\n",
        digest(manifest),
        source_bytes.len(),
    );
    let reviewed = digest(recipe.as_bytes());
    let bundle = work.join("bundle");
    fs::create_dir_all(bundle.join("proto/usr/share/cps"))?;
    fs::write(bundle.join("proto").join(output), bytes)?;
    fs::write(bundle.join("build.kdl"), &recipe)?;
    crate::build::write_explicit_outputs(&bundle, &[("build.kdl/nested/manifest.kdl", manifest)])?;
    let envelope = attestation::sign(
        &crate::repo::SigningKey::open(&builder.private)?,
        attestation::BuildStatement {
            manifests: &[parse_manifest(std::str::from_utf8(manifest)?)?],
            recipe: &build::parse(&recipe)?,
            recipe_bytes: recipe.as_bytes(),
            toolchain: Toolchain {
                publishers: build::parse(&recipe)?.toolchain,
                absent_bootstrap_packages: Default::default(),
                package_manifests: BTreeMap::from([(
                    "build/tool".into(),
                    PinnedPackage {
                        publisher: "seed".into(),
                        version: "1.0.0-0".parse()?,
                        sha256: digest(b"tool"),
                    },
                )]),
            },
            artifacts: &BTreeMap::from([(
                output.into(),
                FileDigest {
                    sha256: digest(bytes),
                    size: bytes.len() as u64,
                },
            )]),
            proto: &crate::image::root::Root::open(&bundle.join("proto"))?,
            runs: attestation::BuildRuns::Reproducible,
        },
    )?;
    fs::write(bundle.join("attestation.json"), &envelope)?;
    let policy = |archive: &str| {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" archive-build-inputs={archive} {{
    builder-key {:?}
    approve "test/rebuild" version="1.0.0-0" sha256="{reviewed}"
}}
"#,
                builder.public
            ),
        )
    };
    let publish = || publish_bundle(&f.repo, &bundle, &f.private, &builder.public, &reviewed);
    let extract = |repo: &Path, catalog, output: &Path| {
        crate::export_rebuild_inputs(repo, "canopa", &f.trust, id, catalog, output)
    };
    let compare = |repo: &Path, catalog| {
        crate::verify_rebuild(repo, "canopa", &f.trust, id, catalog, &bundle, None)
    };
    policy("#false")?;
    publish()?;
    let no_archive = work.join("no-archive");
    let error = extract(&f.repo, None, &no_archive).unwrap_err();
    assert!(format!("{error:#}").contains("no archived rebuild inputs"));
    assert!(!no_archive.exists());
    assert_eq!(compare(&f.repo, None)?, 1);
    policy("#true")?;
    publish()?;
    let archived = fs::read_to_string(f.repo.join("current"))?;
    publish()?;
    assert_eq!(fs::read_to_string(f.repo.join("current"))?, archived);
    policy("#false")?;
    let error = publish().unwrap_err();
    assert!(
        format!("{error:#}").contains("protected repository requires archiving rebuild inputs")
    );
    policy("#true")?;
    let check = |repo: &Path, catalog, output: &Path| -> Result<()> {
        let path = extract(repo, catalog, output)?;
        assert_eq!(path, output.join("source/rebuild.kdl"));
        assert_eq!(fs::read(path)?, recipe.as_bytes());
        assert_eq!(
            fs::read(output.join("source/build.kdl/nested/manifest.kdl"))?,
            manifest
        );
        assert_eq!(fs::read(output.join("attestation.json"))?, envelope);
        assert!(extract(repo, catalog, output).is_err());
        Ok(())
    };
    check(&f.repo, None, &work.join("local"))?;

    withdraw_package(&f.repo, &f.private, id)?;
    let source_cache = work.join("publisher-sources");
    fs::create_dir_all(source_cache.join("sha256"))?;
    let input = source_cache.join("sha256").join(&source_hash);
    let current = fs::read_to_string(f.repo.join("current"))?;
    fs::write(&input, vec![b'x'; source_bytes.len()])?;
    let archive_sources = || crate::archive_build_sources(&f.repo, &f.private, &source_cache, id);
    let error = archive_sources().unwrap_err();
    assert!(format!("{error:#}").contains("source digest or length mismatch"));
    assert_eq!(fs::read_to_string(f.repo.join("current"))?, current);
    fs::write(&input, source_bytes)?;
    let (with_sources, count) = archive_sources()?;
    assert_eq!(count, 1);
    assert_ne!(with_sources, current.trim());
    assert_eq!(archive_sources()?.0, with_sources);
    // `repo verify` reaches the rebuild inputs and archived sources.
    let verify = || mirror_release::verify_objects(&f.repo, "canopa", &f.trust, None);
    let checked = verify()?;
    assert_eq!(checked.catalog, with_sources);
    assert_eq!(checked.rebuild_inputs, 1);
    for (object, damage, message) in [
        (
            format!("source-archives/{source_hash}"),
            None,
            "missing object source-archives",
        ),
        (
            format!("build-inputs/{reviewed}"),
            Some(b"x".as_slice()),
            "checking the archived rebuild inputs",
        ),
    ] {
        let path = f.repo.join(&object);
        let saved = fs::read(&path)?;
        fs::remove_file(&path)?;
        if let Some(bytes) = damage {
            fs::write(&path, bytes)?;
        }
        let error = verify().unwrap_err();
        assert!(format!("{error:#}").contains(message), "{error:#}");
        if damage.is_some() {
            fs::remove_file(&path)?;
        }
        fs::write(&path, saved)?;
    }
    verify()?;
    fs::remove_file(input)?;
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf.der");
    sign_root(&anchor, &tuf_key, None)?;
    let mirror = work.join("mirror");
    fs::create_dir(&mirror)?;
    let export = mirror.join("export");
    mirror_release::export_with_retained(
        &f.repo,
        "canopa",
        &f.trust,
        &export,
        &[archived.trim().into()],
    )?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    sign_export(&export, &mirror, 1, fresh, &anchor, &tuf_key)?;
    let metadata = Url::from_directory_path(mirror.join("metadata")).unwrap();
    let targets = Url::from_directory_path(mirror.join("targets")).unwrap();
    let cache = work.join("cache");
    let sync = || {
        mirror_release::sync_index(
            &cache,
            &anchor,
            metadata.as_str(),
            targets.as_str(),
            "canopa",
            &f.trust,
        )
    };
    assert_eq!(sync()?, fs::read_to_string(f.repo.join("current"))?.trim());
    let corrupted = cache.join("build-inputs").join(&reviewed);
    fs::write(&corrupted, vec![b'x'; recipe.len()])?;
    let corrupt = work.join("corrupt");
    let error = extract(&cache, None, &corrupt).unwrap_err();
    assert!(format!("{error:#}").contains("digest mismatch for repository object build-inputs"));
    assert!(!corrupt.exists());
    sync()?;
    let current_only = work.join("current-only");
    f.sign_release(&current_only, 1, fresh, &anchor, &tuf_key)?;
    let withdrawn_cache = work.join("withdrawn-cache");
    let metadata = Url::from_directory_path(current_only.join("metadata")).unwrap();
    let targets = Url::from_directory_path(current_only.join("targets")).unwrap();
    mirror_release::sync_index(
        &withdrawn_cache,
        &anchor,
        metadata.as_str(),
        targets.as_str(),
        "canopa",
        &f.trust,
    )?;
    let rebuild_cache = work.join("rebuild-cache");
    let fetch = |repo: &Path, pin| {
        crate::fetch_build_sources(repo, "canopa", &f.trust, id, pin, &rebuild_cache)
    };
    let error = fetch(&withdrawn_cache, None).unwrap_err();
    assert!(format!("{error:#}").contains("checking archived source"));
    let sync_sources = |mirror: &Path, version, corrupted: bool| -> Result<()> {
        fs::create_dir(mirror)?;
        let export = mirror.join("export");
        mirror_release::export_with_sources(&f.repo, "canopa", &f.trust, &export, &[])?;
        let target_name = format!("source-archives-{source_hash}");
        let target = export.join(&target_name);
        assert_eq!(fs::read(&target)?, source_bytes);
        if corrupted {
            tamper_export_standalone(&export, &target_name, &vec![b'x'; source_bytes.len()])?;
        }
        sign_export(&export, mirror, version, fresh, &anchor, &tuf_key)?;
        let metadata = Url::from_directory_path(mirror.join("metadata")).unwrap();
        let targets = Url::from_directory_path(mirror.join("targets")).unwrap();
        mirror_release::sync_index(
            &withdrawn_cache,
            &anchor,
            metadata.as_str(),
            targets.as_str(),
            "canopa",
            &f.trust,
        )?;
        Ok(())
    };
    let error = sync_sources(&work.join("wrong-sources"), 2, true).unwrap_err();
    assert!(
        format!("{error:#}").contains("stored and object metadata disagree"),
        "{error:#}"
    );
    assert!(!rebuild_cache.join("sha256").join(&source_hash).exists());
    let source_mirror = work.join("source-mirror");
    sync_sources(&source_mirror, 3, false)?;
    let target = source_mirror
        .join("targets")
        .join(format!("{source_hash}.source-archives-{source_hash}"));
    fs::write(&target, vec![b'x'; source_bytes.len()])?;
    let error = fetch(&withdrawn_cache, None).unwrap_err();
    assert!(format!("{error:#}").contains("Hash mismatch"));
    assert!(!rebuild_cache.join("sha256").join(&source_hash).exists());
    fs::write(&target, source_bytes)?;
    assert_eq!(fetch(&withdrawn_cache, Some(&with_sources))?, 1);
    assert_eq!(
        fs::read(rebuild_cache.join("sha256").join(&source_hash))?,
        source_bytes
    );
    assert!(!withdrawn_cache.join("source-archives").exists());
    fs::rename(&source_mirror, work.join("offline-source-mirror"))?;
    assert_eq!(fetch(&withdrawn_cache, None)?, 1);

    let protected = work.join("protected-repo");
    fs::create_dir_all(protected.join("trust"))?;
    fs::copy(f.repo.join("trust/1.json"), protected.join("trust/1.json"))?;
    let policy_path = protected.join("publish-policy.kdl");
    let policy = fs::read_to_string(f.repo.join("publish-policy.kdl"))?;
    fs::write(
        &policy_path,
        policy.replace(
            "archive-build-inputs=#true",
            "archive-build-inputs=#true require-source-archives=#true",
        ),
    )?;
    let release = work.join("protected-release.kdl");
    fs::write(
        &release,
        format!(
            "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256=\"empty\" {{\n\
         bundle {id:?} path=\"bundle\" builder-key=\"builder.der\" recipe-sha256={reviewed:?}\n}}\n"
        ),
    )?;
    fs::copy(&builder.public, work.join("builder.der"))?;
    let publish = |cache| {
        crate::repo::publish_release(crate::repo::PublishRequest {
            repo: &protected,
            keys: &f.private,
            input: crate::repo::ReleaseInput {
                document: &release,
                source_cache: cache,
                mode: crate::ReleaseMode::Publish,
            },
        })
    };
    let error = publish(None).unwrap_err();
    assert!(format!("{error:#}").contains("provide --source-cache to archive source"));
    assert!(!protected.join("current").exists());
    let admitted = publish(Some(&rebuild_cache))?;
    assert_eq!(fetch(&protected, Some(&admitted))?, 1);
    fs::write(&policy_path, policy)?;
    let error =
        publish_bundle(&protected, &bundle, &f.private, &builder.public, &reviewed).unwrap_err();
    assert!(format!("{error:#}").contains("protected repository requires source archives"));
    withdraw_package(&protected, &f.private, id)?;

    let complete_export = work.join("protected-export");
    let expected = mirror_release::export(&protected, "canopa", &f.trust, &complete_export)?;
    let source_target = complete_export.join(format!("source-archives-{source_hash}"));
    assert_eq!(fs::read(&source_target)?, source_bytes);
    let protected_cache = work.join("protected-cache");
    let sync_protected = |mirror: &Path| {
        mirror_release::sync_index(
            &protected_cache,
            &anchor,
            Url::from_directory_path(mirror.join("metadata"))
                .unwrap()
                .as_str(),
            Url::from_directory_path(mirror.join("targets"))
                .unwrap()
                .as_str(),
            "canopa",
            &f.trust,
        )
    };
    let source_target_name = format!("source-archives-{source_hash}");
    let saved_index = fs::read(complete_export.join(mirror_release::INDEX_TARGET))?;
    remove_export_standalone(&complete_export, &source_target_name)?;
    let incomplete = work.join("incomplete-protected-mirror");
    sign_export(&complete_export, &incomplete, 1, fresh, &anchor, &tuf_key)?;
    let error = sync_protected(&incomplete).unwrap_err();
    assert!(format!("{error:#}").contains("checking required archived source"));
    assert!(!protected_cache.join("current").exists());
    fs::write(
        complete_export.join(mirror_release::INDEX_TARGET),
        &saved_index,
    )?;
    tamper_export_standalone(
        &complete_export,
        &source_target_name,
        &vec![b'x'; source_bytes.len()],
    )?;
    let wrong = work.join("wrong-protected-mirror");
    sign_export(&complete_export, &wrong, 2, fresh, &anchor, &tuf_key)?;
    let error = sync_protected(&wrong).unwrap_err();
    assert!(
        format!("{error:#}").contains("stored and object metadata disagree"),
        "{error:#}"
    );
    assert!(!protected_cache.join("current").exists());
    fs::write(
        complete_export.join(mirror_release::INDEX_TARGET),
        &saved_index,
    )?;
    fs::write(&source_target, source_bytes)?;
    let complete = work.join("protected-mirror");
    sign_export(&complete_export, &complete, 3, fresh, &anchor, &tuf_key)?;
    assert_eq!(sync_protected(&complete)?, expected);
    let new_source_cache = work.join("new-source-cache");
    assert_eq!(
        crate::fetch_build_sources(
            &protected_cache,
            "canopa",
            &f.trust,
            id,
            None,
            &new_source_cache
        )?,
        1
    );
    assert_eq!(
        fs::read(new_source_cache.join("sha256").join(&source_hash))?,
        source_bytes
    );

    let archive_targets = work.join("protected-archive-targets");
    mirror_release::export_archive(
        &protected,
        "canopa",
        &f.trust,
        &archive_targets,
        &admitted,
        false,
    )?;
    let archive = work.join("protected-archive-mirror");
    sign_export(&archive_targets, &archive, 1, fresh, &anchor, &tuf_key)?;
    let archive_cache = work.join("protected-archive-cache");
    assert_eq!(
        mirror_release::sync_release(mirror_release::SyncRequest {
            repo: &archive_cache,
            trusted_root: &anchor,
            sources: mirror_release::MirrorSources::explicit(mirror_release::Mirror::new(
                Url::from_directory_path(archive.join("metadata"))
                    .unwrap()
                    .as_str(),
                Url::from_directory_path(archive.join("targets"))
                    .unwrap()
                    .as_str()
            )?),
            publisher: "canopa",
            trust_key: &f.trust,
            index_only: true,
            target: mirror_release::SyncTarget::Archive(&admitted),
        })?,
        admitted
    );
    check(
        &archive_cache,
        Some(&admitted),
        &work.join("archive-inputs"),
    )?;
    let archive_sources = work.join("archive-sources");
    assert_eq!(
        crate::fetch_build_sources(
            &archive_cache,
            "canopa",
            &f.trust,
            id,
            Some(&admitted),
            &archive_sources
        )?,
        1
    );
    assert_eq!(
        fs::read(archive_sources.join("sha256").join(&source_hash))?,
        source_bytes
    );
    fs::remove_file(protected_cache.join("build-inputs").join(&reviewed))?;
    let publisher = crate::image::Publisher {
        name: "canopa".into(),
        repo: protected_cache.clone(),
        key: read_trust_root(&f.trust)?,
        track: Default::default(),
        build_trust: None,
    };
    mirror_release::ArchiveCache::open(&archive_cache, &publisher)?.restore_metadata(&publisher)?;
    check(
        &protected_cache,
        Some(&admitted),
        &work.join("restored-archive-inputs"),
    )?;
    assert_eq!(
        fs::read_to_string(protected_cache.join("current"))?.trim(),
        expected
    );

    fs::rename(&f.repo, work.join("offline-repo"))?;
    fs::rename(&mirror, work.join("offline-mirror"))?;
    fs::rename(&current_only, work.join("offline-current-only"))?;
    check(&withdrawn_cache, None, &work.join("withdrawn"))?;
    check(&cache, Some(archived.trim()), &work.join("historical"))?;
    fs::remove_file(bundle.join("attestation.json"))?;
    assert_eq!(fs::read_dir(withdrawn_cache.join("blobs"))?.count(), 0);
    assert_eq!(compare(&withdrawn_cache, None)?, 1);
    assert_eq!(compare(&cache, Some(archived.trim()))?, 1);
    Ok(())
}

#[test]
fn fetch_toolchain_uses_retained_catalogs_and_only_fetches_selected_payloads() -> Result<()> {
    let primary = Fixture::new()?;
    let tools = Fixture::new()?;
    let shell = "pinned shell";
    let compiler = "pinned compiler";
    let latest = "current compiler";
    let unused = "unused tool";
    primary.package(
        "build/shell",
        "1.0.0-0",
        primary.file("usr/bin/sh", shell, "0755", "")?,
    )?;
    primary.package(
        "build/unused",
        "1.0.0-0",
        primary.file("usr/bin/unused", unused, "0755", "")?,
    )?;
    let compiler_actions = |bytes| -> Result<String> {
        Ok(tools.file("usr/bin/cc", bytes, "0755", "")?
            + &dependency("require", "build/shell", "1.0.0-0"))
    };
    tools.package_as(
        "tools",
        "build/compiler",
        "1.0.0-0",
        compiler_actions(compiler)?,
    )?;
    let current = |repo: &Path| -> Result<String> {
        Ok(fs::read_to_string(repo.join("current"))?.trim().to_owned())
    };
    let primary_pin = current(&primary.repo)?;
    let tools_pin = current(&tools.repo)?;
    tools.package_as(
        "tools",
        "build/compiler",
        "2.0.0-0",
        compiler_actions(latest)?,
    )?;
    withdraw_package(
        &tools.repo,
        &tools.private,
        "cps://tools/build/compiler@1.0.0-0",
    )?;

    let work = primary.dir.path();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    let primary_cache = work.join("canopa-cache");
    let tools_cache = work.join("tools-cache");
    let sync = |fixture: &Fixture, cache: &Path, publisher, mirror: &Path, pin: &str| {
        mirror_release::sync_release(mirror_release::SyncRequest {
            repo: cache,
            trusted_root: &anchor,
            sources: mirror_release::MirrorSources::explicit(mirror_release::Mirror::new(
                Url::from_directory_path(mirror.join("metadata"))
                    .unwrap()
                    .as_str(),
                Url::from_directory_path(mirror.join("targets"))
                    .unwrap()
                    .as_str(),
            )?),
            publisher,
            trust_key: &fixture.trust,
            index_only: true,
            target: mirror_release::SyncTarget::Current {
                image: None,
                required: &[pin.to_owned()],
            },
        })
    };
    let primary_mirror = work.join("canopa-mirror");
    primary.sign_release(&primary_mirror, 1, fresh, &anchor, &tuf_key)?;
    assert_eq!(
        sync(
            &primary,
            &primary_cache,
            "canopa",
            &primary_mirror,
            &primary_pin
        )?,
        primary_pin
    );

    let unretained = work.join("without-retained");
    tools.sign_publisher_release(&unretained, 1, fresh, &anchor, &tuf_key, "tools")?;
    let error = sync(&tools, &tools_cache, "tools", &unretained, &tools_pin).unwrap_err();
    assert!(
        format!("{error:#}").contains(&format!("does not advertise required catalog {tools_pin}"))
    );
    assert!(!tools_cache.join("current").exists());

    let export = work.join("tools-export");
    let latest_catalog = mirror_release::export_with_retained(
        &tools.repo,
        "tools",
        &tools.trust,
        &export,
        std::slice::from_ref(&tools_pin),
    )?;
    let tools_mirror = work.join("tools-mirror");
    sign_export(&export, &tools_mirror, 2, fresh, &anchor, &tuf_key)?;
    assert_eq!(
        sync(&tools, &tools_cache, "tools", &tools_mirror, &tools_pin)?,
        latest_catalog
    );

    let recipe = work.join("build.kdl");
    fs::write(
        &recipe,
        format!(
            "schema-version 1 kind=\"build-recipe\"\nbuild architecture=\"x86_64\" epoch=1700000000 {{\n\
         toolchain solver=\"sat-v2\" {{\n\
         publisher \"canopa\" catalog-sha256={primary_pin:?} key-sha256={:?}\n\
         publisher \"tools\" catalog-sha256={tools_pin:?} key-sha256={:?}\n\
         package \"cps://tools/build/compiler@1.0.0-0\"\n }}\n\
         manifest \"manifest.kdl\" sha256={:?}\n script \"exit 1\"\n}}\n",
            digest(&read_trust_root(&primary.trust)?),
            digest(&read_trust_root(&tools.trust)?),
            digest(b"reviewed manifest"),
        ),
    )?;
    let config = work.join("toolchain.kdl");
    let write_config = |policy: &str| {
        fs::write(
            &config,
            format!(
                "schema-version 1 kind=\"toolchain-config\"\n\
             publisher \"canopa\" {{ repository {primary_cache:?}; trust-root {:?}; }}\n\
             publisher \"tools\" {{ repository {tools_cache:?}; trust-root {:?}; {policy} }}\n",
                primary.trust, tools.trust,
            ),
        )
    };
    let shell_blob = primary_cache.join("blobs").join(digest(shell.as_bytes()));
    let compiler_blob = tools_cache.join("blobs").join(digest(compiler.as_bytes()));
    write_config(&format!(
        "build-trust {{ builder-key {:?}; }};",
        primary.public
    ))?;
    let error = fetch_toolchain(&recipe, &config, &Default::default()).unwrap_err();
    assert!(
        format!("{error:#}").contains("build attestation"),
        "{error:#}"
    );
    assert!(!shell_blob.exists());
    assert!(!compiler_blob.exists());

    write_config("")?;
    assert_eq!(fetch_toolchain(&recipe, &config, &Default::default())?, 2);
    assert_eq!(fs::read_to_string(&shell_blob)?, shell);
    assert_eq!(fs::read_to_string(&compiler_blob)?, compiler);
    assert!(
        !primary_cache
            .join("blobs")
            .join(digest(unused.as_bytes()))
            .exists()
    );
    assert!(
        !tools_cache
            .join("blobs")
            .join(digest(latest.as_bytes()))
            .exists()
    );
    assert_eq!(current(&primary_cache)?, primary_pin);
    assert_eq!(current(&tools_cache)?, latest_catalog);

    fs::write(&compiler_blob, "corrupt bytes!!")?;
    assert_eq!(fetch_toolchain(&recipe, &config, &Default::default())?, 2);
    assert_eq!(fs::read_to_string(&compiler_blob)?, compiler);
    fs::rename(&primary_mirror, work.join("offline-canopa"))?;
    fs::rename(&tools_mirror, work.join("offline-tools"))?;
    assert_eq!(fetch_toolchain(&recipe, &config, &Default::default())?, 2);
    Ok(())
}

#[test]
fn archive_mirror_provisions_a_withdrawn_toolchain_without_a_live_pointer() -> Result<()> {
    let fixture = Fixture::new()?;
    let payload = "pinned compiler\n".repeat(4096);
    let path = "usr/bin/cc";
    fixture.package(
        "build/compiler",
        "1.0.0-0",
        fixture.file(path, &payload, "0755", "")?,
    )?;
    let pointer = fixture.repo.join("current");
    let pin = fs::read_to_string(&pointer)?.trim().to_owned();
    fixture.package(
        "build/compiler",
        "2.0.0-0",
        fixture.file(path, "new compiler", "0755", "")?,
    )?;
    withdraw_package(
        &fixture.repo,
        &fixture.private,
        "cps://canopa/build/compiler@1.0.0-0",
    )?;
    let live_pin = fs::read_to_string(&pointer)?.trim().to_owned();
    let work = fixture.dir.path();
    fs::write(&pointer, format!("{pin}\n"))?;
    fixture.package("build/unrelated", "1.0.0-0", String::new())?;
    let fork = fs::read_to_string(&pointer)?.trim().to_owned();
    fs::write(&pointer, format!("{live_pin}\n"))?;
    let rejected = work.join("fork-export");
    let error = mirror_release::export_archive(
        &fixture.repo,
        "canopa",
        &fixture.trust,
        &rejected,
        &fork,
        false,
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("release drops or changes the published manifest"));
    assert!(!rejected.exists());

    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    let live = work.join("live");
    fixture.sign_release(&live, 2, fresh, &anchor, &tuf_key)?;
    let targets = work.join("archive-targets");
    assert_eq!(
        mirror_release::export_archive(
            &fixture.repo,
            "canopa",
            &fixture.trust,
            &targets,
            &pin,
            false
        )?,
        pin
    );
    assert_eq!(fs::read_to_string(targets.join("archive"))?.trim(), pin);
    assert!(
        targets
            .join(format!("blobs-{}.zst", digest(payload.as_bytes())))
            .is_file()
    );
    assert!(!targets.join("current").exists());
    assert!(!targets.join(format!("catalogs-{live_pin}")).exists());
    assert!(
        !targets
            .join(format!("blobs-{}", digest(b"new compiler")))
            .exists()
    );
    assert_eq!(fs::read_to_string(&pointer)?.trim(), live_pin);
    let archive = work.join("archive");
    sign_export(&targets, &archive, 1, fresh, &anchor, &tuf_key)?;

    let endpoint = |mirror: &Path, role| Url::from_directory_path(mirror.join(role)).unwrap();
    let sync_live = |cache: &Path, mirror: &Path| {
        mirror_release::sync_index(
            cache,
            &anchor,
            endpoint(mirror, "metadata").as_str(),
            endpoint(mirror, "targets").as_str(),
            "canopa",
            &fixture.trust,
        )
    };
    let sync_archive = |cache: &Path, mirror: &Path, catalog: &str| {
        mirror_release::sync_release(mirror_release::SyncRequest {
            repo: cache,
            trusted_root: &anchor,
            sources: mirror_release::MirrorSources::explicit(mirror_release::Mirror::new(
                endpoint(mirror, "metadata").as_str(),
                endpoint(mirror, "targets").as_str(),
            )?),
            publisher: "canopa",
            trust_key: &fixture.trust,
            index_only: true,
            target: mirror_release::SyncTarget::Archive(catalog),
        })
    };
    let live_cache = work.join("live-cache");
    let archive_cache = work.join("archive-cache");
    let error = sync_live(&live_cache, &archive).unwrap_err();
    assert!(format!("{error:#}").contains("archive mirror requires repo sync --archive-catalog"));
    assert!(!live_cache.join(".tuf/trusted").exists());
    assert_eq!(sync_live(&live_cache, &live)?, live_pin);
    let error = sync_archive(&live_cache, &archive, &pin).unwrap_err();
    assert!(format!("{error:#}").contains("archive sync requires a dedicated cache"));
    let error = sync_archive(&archive_cache, &live, &pin).unwrap_err();
    assert!(format!("{error:#}").contains("archive mirror advertises a live catalog"));
    assert!(!archive_cache.join(".tuf/trusted").exists());
    let error = sync_archive(&work.join("wrong-pin"), &archive, &live_pin).unwrap_err();
    assert!(format!("{error:#}").contains("checking the signed archive marker"));
    assert_eq!(sync_archive(&archive_cache, &archive, &pin)?, pin);
    assert!(!archive_cache.join("current").exists());
    assert!(!archive_cache.join(".tuf/catalog").exists());
    let error = sync_live(&archive_cache, &live).unwrap_err();
    assert!(format!("{error:#}").contains("archive cache requires repo sync --archive-catalog"));
    let error = sync_archive(&archive_cache, &archive, &live_pin).unwrap_err();
    assert!(format!("{error:#}").contains("archive cache is bound to a different catalog"));

    let recipe = work.join("build.kdl");
    fs::write(
        &recipe,
        format!(
            "schema-version 1 kind=\"build-recipe\"\nbuild architecture=\"x86_64\" epoch=1700000000 {{\n\
         toolchain solver=\"sat-v2\" {{ publisher \"canopa\" catalog-sha256={pin:?} key-sha256={:?}; package \"build/compiler\"; }}\n\
         manifest \"manifest.kdl\" sha256={:?}\n script \"exit 1\"\n}}\n",
            digest(&read_trust_root(&fixture.trust)?),
            digest(b"reviewed manifest"),
        ),
    )?;
    let config = work.join("toolchain.kdl");
    fs::write(
        &config,
        format!(
            "schema-version 1 kind=\"toolchain-config\"\npublisher \"canopa\" {{ repository {archive_cache:?}; trust-root {:?}; }}\n",
            fixture.trust,
        ),
    )?;
    let blob = archive_cache.join("blobs").join(digest(payload.as_bytes()));
    assert!(!blob.exists());
    let saved = work.join("offline-archive");
    fs::rename(&archive, &saved)?;
    fs::rename(&live, &archive)?;
    let error = fetch_toolchain(&recipe, &config, &Default::default()).unwrap_err();
    assert!(format!("{error:#}").contains("archive mirror advertises a live catalog"));
    assert!(!blob.exists());
    fs::rename(&archive, &live)?;
    fs::rename(&saved, &archive)?;
    assert_eq!(fetch_toolchain(&recipe, &config, &Default::default())?, 1);
    assert_eq!(fs::read_to_string(blob)?, payload);
    fs::rename(&archive, &saved)?;
    assert_eq!(fetch_toolchain(&recipe, &config, &Default::default())?, 1);
    assert_eq!(
        fs::read_to_string(live_cache.join("current"))?.trim(),
        live_pin
    );
    Ok(())
}

#[test]
fn offline_build_audit_requires_the_catalog_admitted_attestation() -> Result<()> {
    let f = Fixture::new()?;
    let builder = Fixture::new()?;
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "verified payload", "0755", "")?,
    )?;
    let pointer = f.repo.join("current");
    let initial = fs::read_to_string(&pointer)?;
    let recipe = fs::read(&f.recipe)?;
    f.create()?;
    let install = plan(
        &f.root,
        Request::Install {
            packages: vec!["desktop/compositor".into()],
        },
    )?;
    apply(&f.root, &install)?;

    f.package("test/extra", "1.0.0-0", String::new())?;
    let branch = fs::read_to_string(&pointer)?;
    fs::write(&f.recipe, recipe)?;
    let (_, envelope) = attach_evidence(&f, initial.trim(), &builder)?;
    let admitted = fs::read_to_string(&pointer)?;
    fs::write(&pointer, &branch)?;
    let (_, alternative) = attach_evidence(&f, branch.trim(), &builder)?;
    assert_ne!(envelope, alternative);
    fs::write(&pointer, &admitted)?;

    let policy = f.dir.path().join("policy.kdl");
    fs::write(
        &policy,
        format!(
            "schema-version 1 kind=\"build-trust\"\nbuild-trust {{ builder-key {:?}; }}\n",
            builder.public
        ),
    )?;
    crate::set_publisher_build_trust(&f.root, "canopa", &policy, false)?;
    let db = rusqlite::Connection::open(f.root.join(".cps/state.sqlite"))?;
    let supplemental: String = db.query_row(
        "SELECT hash FROM build_admission_catalogs WHERE publisher='canopa'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(supplemental, admitted.trim());
    let offline = f.repo.with_extension("offline");
    for advance in [false, true] {
        if advance {
            apply(&f.root, &plan(&f.root, Request::Update)?)?;
            db.execute("DELETE FROM build_admission_catalogs", [])?;
        }
        fs::rename(&f.repo, &offline)?;
        let audit = crate::audit_publisher_builds(&f.root, "canopa")?;
        assert_eq!(audit.verified, 1, "{:?}", audit.failures);
        db.execute(
            "UPDATE build_receipts SET receipt=json_set(receipt, '$.attestation', ?1), envelope=?2",
            (digest(&alternative), &alternative),
        )?;
        let audit = crate::audit_publisher_builds(&f.root, "canopa")?;
        assert_eq!(audit.verified, 0);
        assert_eq!(audit.failures.len(), 1);
        assert!(
            audit.failures[0]
                .contains("archived build attestation differs from the signed catalog")
        );
        db.execute(
            "UPDATE build_receipts SET receipt=json_set(receipt, '$.attestation', ?1), envelope=?2",
            (digest(&envelope), &envelope),
        )?;
        fs::rename(&offline, &f.repo)?;
    }
    Ok(())
}

#[test]
fn signed_build_trust_checks_retained_companion_packages() -> Result<()> {
    let f = Fixture::new()?;
    let seed = Fixture::new()?;
    let builder = Fixture::new()?;
    seed.package_as(
        "seed",
        "desktop/compositor",
        "1.0.0-0",
        seed.file(COMPOSITOR, "guarded", "0755", "")?,
    )?;
    let seed_pointer = seed.repo.join("current");
    let initial = fs::read_to_string(&seed_pointer)?;
    let (_, envelope) = attach_evidence(&seed, initial.trim(), &builder)?;
    let local = "library/local";
    seed.package_as("seed", local, "1.0.0-0", String::new())?;
    let pin = fs::read_to_string(seed_pointer)?;
    let pin = pin.trim();
    f.package(
        "desktop/session",
        "1.0.0-0",
        "    require \"desktop/compositor\"\n".to_owned(),
    )?;

    let publish_profile = |build_trust: &str| -> Result<String> {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "builder.der"
    profile "desktop" architecture="x86_64" {{
        package "desktop/session"
        publisher "seed" catalog-sha256="{pin}" {{
            repository {:?}
            trust-root {:?}
            {build_trust}
        }}
    }}
}}
"#,
                seed.repo, seed.trust,
            ),
        )?;
        let release = f.dir.path().join("refresh.kdl");
        let base = fs::read_to_string(f.repo.join("current"))?;
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
                base.trim(),
            ),
        )?;
        publish_release(&f.repo, &f.private, &release)
    };
    let first = publish_profile("")?;
    let config = f.dir.path().join("image.kdl");
    fs::write(
        &config,
        format!(
            r#"schema-version 1 kind="image-config"
architecture "x86_64"
release-profile "desktop"
publisher "canopa" {{
    repository {:?}
    trust-root {:?}
}}
publisher "seed" {{
    repository {:?}
    trust-root {:?}
}}
"#,
            f.repo, f.trust, seed.repo, seed.trust,
        ),
    )?;
    create_configured_image(&f.root, &config)?;
    apply(&f.root, &plan(&f.root, Request::InstallProfile)?)?;
    let install = plan(
        &f.root,
        Request::Install {
            packages: vec![local.to_owned()],
        },
    )?;
    apply(&f.root, &install)?;

    let second = publish_profile(&format!(
        "build-trust {{ builder-key {:?}; }}",
        builder.public
    ))?;
    assert_ne!(first, second);
    let error = plan(&f.root, Request::Update).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("checking retained cps://seed/library/local@1.0.0-0")
            && message.contains("no build attestation"),
        "{message}",
    );

    let remove = plan(
        &f.root,
        Request::Remove {
            packages: vec![local.to_owned()],
        },
    )?;
    apply(&f.root, &remove)?;
    let upgrade = plan(&f.root, Request::Update)?;
    assert_eq!(upgrade.catalogs["canopa"], second);
    fetch_plan(&f.root, &upgrade)?;
    let staged = f.dir.path().join("staged");
    crate::boot::stage_directory_copy(&f.root, &staged, &upgrade)?;
    assert!(crate::audit_publisher_builds(&f.root, "seed").is_err());
    apply(&f.root, &upgrade)?;

    let attestation = seed.repo.join("attestations").join(digest(&envelope));
    fs::remove_file(&attestation)?;
    let followup = plan(&f.root, Request::Update)?;
    fetch_plan(&f.root, &followup)?;
    apply(&f.root, &followup)?;

    {
        let db = rusqlite::Connection::open(f.root.join(".cps/state.sqlite"))?;
        // The same valid DSSE envelope with different bytes has a different
        // digest and must not stand in for the catalog's admitted object.
        let mut alternative = envelope.clone();
        alternative.push(b'\n');
        assert_eq!(
            db.execute(
                "UPDATE build_receipts SET receipt=json_set(receipt, '$.attestation', ?1), envelope=?2",
                (digest(&alternative), alternative),
            )?,
            1
        );
    }
    let error = plan(&f.root, Request::Update).unwrap_err();
    assert!(
        format!("{error:#}").contains("reading build attestation"),
        "{error:#}"
    );
    fs::write(&attestation, envelope)?;
    apply(&f.root, &plan(&f.root, Request::Update)?)?;
    let interrupted = f.dir.path().join("interrupted");
    create_configured_image(&interrupted, &config)?;
    let install = plan(&interrupted, Request::InstallProfile)?;
    interrupt_apply_at(
        &interrupted,
        &f.dir.path().join("pending-profile.json"),
        &install,
        COMPOSITOR,
    )?;

    fs::remove_file(&attestation)?;
    plan(&f.root, Request::Update)?;
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "guarded");

    let old_catalog = crate::repo::catalog_bytes(&f.repo, &first)?;
    fs::rename(&f.repo, f.repo.with_extension("offline"))?;
    fs::rename(&seed.repo, seed.repo.with_extension("offline"))?;
    apply(&interrupted, &install)?;
    for root in [&f.root, &staged, &interrupted] {
        let audit = crate::audit_publisher_builds(root, "seed")?;
        assert_eq!(audit.verified, 1);
        assert!(audit.failures.is_empty(), "{:?}", audit.failures);
    }
    let error = plan(
        &interrupted,
        Request::Remove {
            packages: vec![
                "desktop/session".to_owned(),
                "desktop/compositor".to_owned(),
            ],
        },
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("protected by the installed signed profile"));
    let audit = crate::audit_publisher_builds(&interrupted, "seed")?;
    assert_eq!(audit.verified, 1);
    assert!(audit.failures.is_empty(), "{:?}", audit.failures);

    let other_builder = Fixture::new()?;
    let local_policy = f.dir.path().join("local-trust.kdl");
    fs::write(
        &local_policy,
        format!(
            "schema-version 1 kind=\"build-trust\"\nbuild-trust {{ builder-key {:?}; }}\n",
            other_builder.public,
        ),
    )?;
    crate::set_publisher_build_trust(&staged, "seed", &local_policy, true)?;
    let audit = crate::audit_publisher_builds(&staged, "seed")?;
    assert_eq!(audit.verified, 0);
    assert_eq!(audit.failures.len(), 1);

    let db = rusqlite::Connection::open(f.root.join(".cps/state.sqlite"))?;
    assert_eq!(
        db.execute(
            "UPDATE catalog_archives SET catalog=?1 WHERE publisher='canopa'",
            [old_catalog],
        )?,
        1,
    );
    let Err(error) = crate::audit_publisher_builds(&f.root, "seed") else {
        panic!("audit accepted a different signed profile catalog");
    };
    assert!(format!("{error:#}").contains("archived catalog digest mismatch"));
    Ok(())
}

#[test]
fn absent_bootstrap_requests_are_left_out_of_the_toolchain() -> Result<()> {
    let f = Fixture::new()?;
    f.package(
        "build/shell",
        "1.0.0-0",
        f.file("usr/bin/sh", "shell", "0755", "")?,
    )?;
    let work = f.dir.path();
    let key_hash = digest(&read_trust_root(&f.trust)?);
    let recipe = work.join("build.kdl");
    let write_recipe = |request: &str| -> Result<()> {
        let pin = fs::read_to_string(f.repo.join("current"))?;
        fs::write(
            &recipe,
            format!(
                "schema-version 1 kind=\"build-recipe\"\nbuild architecture=\"x86_64\" epoch=1700000000 {{\n\
             toolchain solver=\"sat-v2\" {{\n\
             publisher \"canopa\" catalog-sha256={:?} key-sha256={key_hash:?}\n\
             package \"build/shell\"\n {request}\n }}\n\
             manifest \"manifest.kdl\" sha256={:?}\n script \"exit 1\"\n}}\n",
                pin.trim(),
                digest(b"reviewed manifest"),
            ),
        )?;
        Ok(())
    };
    let config = work.join("toolchain.kdl");
    fs::write(
        &config,
        format!(
            "schema-version 1 kind=\"toolchain-config\"\npublisher \"canopa\" {{ repository {:?}; trust-root {:?}; }}\n",
            f.repo, f.trust,
        ),
    )?;
    // No pinned catalog offers library/earlier: an ordinary request fails,
    // and a bootstrap request is left out.
    write_recipe("package \"library/earlier\"")?;
    let error = fetch_toolchain(&recipe, &config, &Default::default()).unwrap_err();
    assert!(
        format!("{error:#}").contains("library/earlier"),
        "{error:#}"
    );
    write_recipe("package \"library/earlier\" bootstrap=#true")?;
    assert_eq!(fetch_toolchain(&recipe, &config, &Default::default())?, 1);

    // Once a pinned catalog offers it, the bootstrap request resolves.
    f.package(
        "library/earlier",
        "1.0.0-0",
        f.file("usr/lib/libearlier.so.1", "earlier", "0755", "")?,
    )?;
    write_recipe("package \"library/earlier\" bootstrap=#true")?;
    assert_eq!(fetch_toolchain(&recipe, &config, &Default::default())?, 2);

    // An obsoleted build is not offered, so the request is left out again.
    let base = fs::read_to_string(f.repo.join("current"))?;
    let release = work.join("obsolete.kdl");
    fs::write(
        &release,
        format!(
            "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} {{\n    obsolete \"cps://canopa/library/earlier@1.0.0-1\"\n}}\n",
            base.trim()
        ),
    )?;
    publish_release(&f.repo, &f.private, &release)?;
    write_recipe("package \"library/earlier\" bootstrap=#true")?;
    assert_eq!(fetch_toolchain(&recipe, &config, &Default::default())?, 1);
    Ok(())
}

#[test]
fn verified_toolchains_reject_a_false_absent_bootstrap_claim() -> Result<()> {
    let f = Fixture::new()?;
    let tools = Fixture::new()?;
    let builder = Fixture::new()?;
    tools.package_as("tools", "build/compiler", "1.0.0-0", String::new())?;
    tools.package_as("tools", "build/earlier", "1.0.0-0", String::new())?;
    let key = read_trust_root(&tools.trust)?;
    let release = snapshot(&tools.repo, "tools", &key, None)?;
    let pinned = |name: &str| {
        let published = release
            .packages
            .iter()
            .find(|pkg| pkg.manifest.name == name)
            .unwrap();
        PinnedPackage {
            publisher: "tools".into(),
            version: published.manifest.version.clone(),
            sha256: published.sha256.clone(),
        }
    };
    let work = f.dir.path();
    fs::write(
        work.join("toolchain.kdl"),
        format!(
            "schema-version 1 kind=\"toolchain-config\"\npublisher \"tools\" {{ repository {:?}; trust-root {:?}; }}\n",
            tools.repo, tools.trust
        ),
    )?;
    let manifest =
        b"schema-version 1 kind=\"package-manifest\"\npackage \"test/compiled\" publisher=\"canopa\" version=\"1.0.0-0\"\n";
    let bundle = work.join("bundle");
    fs::create_dir_all(bundle.join("proto"))?;
    crate::build::write_explicit_outputs(&bundle, &[("manifest.kdl", manifest)])?;
    let recipe = format!(
        "schema-version 1 kind=\"build-recipe\"\nbuild architecture=\"x86_64\" epoch=1700000000 {{\n    toolchain solver=\"sat-v2\" {{\n        publisher \"tools\" catalog-sha256={:?} key-sha256={:?}\n        package \"build/compiler\"\n        package \"build/earlier\" bootstrap=#true\n        package \"build/missing\" bootstrap=#true\n    }}\n    manifest \"manifest.kdl\" sha256={:?}\n    script \"true\"\n}}\n",
        crate::repo::read_current(&tools.repo)?,
        digest(&key),
        digest(manifest),
    );
    let reviewed = digest(recipe.as_bytes());
    fs::write(bundle.join("build.kdl"), &recipe)?;
    fs::create_dir_all(&f.repo)?;
    fs::write(
        f.repo.join("publish-policy.kdl"),
        format!(
            "schema-version 1 kind=\"publish-policy\"\npublisher \"canopa\" verify-toolchains=#true {{\n    builder-key {:?}\n    approve \"test/compiled\" version=\"1.0.0-0\" sha256=\"{reviewed}\" toolchain-config=\"../toolchain.kdl\"\n}}\n",
            builder.public
        ),
    )?;
    let sign = |resolved: &[&str], absent: &[&str]| -> Result<()> {
        let envelope = attestation::sign(
            &crate::repo::SigningKey::open(&builder.private)?,
            attestation::BuildStatement {
                manifests: &[parse_manifest(std::str::from_utf8(manifest)?)?],
                recipe: &build::parse(&recipe)?,
                recipe_bytes: recipe.as_bytes(),
                toolchain: Toolchain {
                    publishers: build::parse(&recipe)?.toolchain,
                    package_manifests: resolved
                        .iter()
                        .map(|name| ((*name).to_owned(), pinned(name)))
                        .collect(),
                    absent_bootstrap_packages: absent
                        .iter()
                        .map(|name| (*name).to_owned())
                        .collect(),
                },
                artifacts: &BTreeMap::new(),
                proto: &crate::image::root::Root::open(&bundle.join("proto"))?,
                runs: attestation::BuildRuns::Reproducible,
            },
        )?;
        fs::write(bundle.join("attestation.json"), envelope)?;
        Ok(())
    };
    let publish = || publish_bundle(&f.repo, &bundle, &f.private, &builder.public, &reviewed);
    // The pinned catalog offers build/earlier, so a builder cannot claim it was absent.
    sign(&["build/compiler"], &["build/earlier", "build/missing"])?;
    let error = publish().unwrap_err();
    assert!(
        format!("{error:#}")
            .contains("attested toolchain differs from the independently resolved toolchain"),
        "{error:#}"
    );
    // Nor can it leave out a request that no catalog offers without saying so.
    sign(&["build/compiler", "build/earlier"], &[])?;
    assert!(publish().is_err());
    sign(&["build/compiler", "build/earlier"], &["build/missing"])?;
    publish()?;
    Ok(())
}

#[test]
fn single_run_build_publishes_and_updates_reproducibility_asynchronously() -> Result<()> {
    let f = Fixture::new()?;
    let builder = Fixture::new()?;
    let witness = Fixture::new()?;
    let work = f.dir.path().join("async-repro");
    let bundle = work.join("bundle");
    fs::create_dir_all(bundle.join("proto/usr/bin"))?;
    fs::create_dir_all(bundle.join("proto/usr/lib"))?;
    let bin_bytes = b"#!/bin/sh\necho hello\n";
    let lib_bytes = b"library payload\n";
    fs::write(bundle.join("proto/usr/bin/demo"), bin_bytes)?;
    fs::write(bundle.join("proto/usr/lib/libdemo.a"), lib_bytes)?;

    let app_manifest = concat!(
        "schema-version 1 kind=\"package-manifest\"\n",
        "package \"apps/demo\" publisher=\"canopa\" version=\"1.0.0-0\" {\n",
        "    file \"usr/bin/demo\" mode=\"0755\"\n",
        "}\n",
    );
    let lib_manifest = concat!(
        "schema-version 1 kind=\"package-manifest\"\n",
        "package \"library/demo\" publisher=\"canopa\" version=\"1.0.0-0\" {\n",
        "    file \"usr/lib/libdemo.a\" mode=\"0644\"\n",
        "}\n",
    );
    let recipe = format!(
        r#"schema-version 1 kind="build-recipe"
build architecture="x86_64" epoch=1700000000 {{
    toolchain solver="sat-v2" {{
        publisher "seed" catalog-sha256="{pin}" key-sha256="{pin}"
        package "build/tool"
    }}
    manifest "app.kdl" sha256="{app_sha}"
    manifest "lib.kdl" sha256="{lib_sha}"
    script "true"
}}
"#,
        pin = digest(b"seed"),
        app_sha = digest(app_manifest.as_bytes()),
        lib_sha = digest(lib_manifest.as_bytes()),
    );
    let reviewed = digest(recipe.as_bytes());
    fs::write(bundle.join("build.kdl"), &recipe)?;
    crate::build::write_explicit_outputs(
        &bundle,
        &[
            ("app.kdl", app_manifest.as_bytes()),
            ("lib.kdl", lib_manifest.as_bytes()),
        ],
    )?;

    let parsed = build::parse(&recipe)?;
    let manifests = vec![parse_manifest(app_manifest)?, parse_manifest(lib_manifest)?];
    let artifacts = BTreeMap::from([
        (
            "usr/bin/demo".to_owned(),
            FileDigest {
                sha256: digest(bin_bytes),
                size: bin_bytes.len() as u64,
            },
        ),
        (
            "usr/lib/libdemo.a".to_owned(),
            FileDigest {
                sha256: digest(lib_bytes),
                size: lib_bytes.len() as u64,
            },
        ),
    ]);
    let toolchain = || Toolchain {
        publishers: parsed.toolchain.clone(),
        absent_bootstrap_packages: Default::default(),
        package_manifests: BTreeMap::from([(
            "build/tool".into(),
            PinnedPackage {
                publisher: "seed".into(),
                version: "1.0.0-0".parse().unwrap(),
                sha256: digest(b"tool"),
            },
        )]),
    };
    let sign_single = |key: &Path, dir: &Path| -> Result<()> {
        let envelope = attestation::sign(
            &crate::repo::SigningKey::open(key)?,
            attestation::BuildStatement {
                manifests: &manifests,
                recipe: &parsed,
                recipe_bytes: recipe.as_bytes(),
                toolchain: toolchain(),
                artifacts: &artifacts,
                proto: &crate::image::root::Root::open(&dir.join("proto"))?,
                runs: attestation::BuildRuns::Single,
            },
        )?;
        fs::write(dir.join("attestation.json"), envelope)?;
        Ok(())
    };
    sign_single(&builder.private, &bundle)?;

    fs::create_dir_all(&f.repo)?;
    fs::write(
        f.repo.join("publish-policy.kdl"),
        format!(
            concat!(
                "schema-version 1 kind=\"publish-policy\"\n",
                "publisher \"canopa\" archive-build-inputs=#true {{\n",
                "    builder-key {:?}\n",
                "    approve \"apps/demo\" version=\"1.0.0-0\" sha256=\"{reviewed}\"\n",
                "    approve \"library/demo\" version=\"1.0.0-0\" sha256=\"{reviewed}\"\n",
                "}}\n",
            ),
            builder.public,
            reviewed = reviewed,
        ),
    )?;

    let ids = publish_bundle(&f.repo, &bundle, &f.private, &builder.public, &reviewed)?;
    let app = "cps://canopa/apps/demo@1.0.0-0";
    let lib = "cps://canopa/library/demo@1.0.0-0";
    assert_eq!(ids, vec![app, lib]);

    // Single-run builds publish with full provenance and start as unverified.
    let entries = crate::list_reproducibility(&f.repo, "canopa", &f.trust, None)?;
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .all(|entry| entry.status == crate::ReproducibilityState::Unverified)
    );

    // Client build-trust accepts single-run attestations by default and rejects
    // them when require-reproducible=#true is explicitly configured.
    let trust_bytes = read_trust_root(&f.trust)?;
    let release = snapshot(&f.repo, "canopa", &trust_bytes, None)?;
    let default_trust_path = work.join("trust-default.kdl");
    fs::write(
        &default_trust_path,
        format!(
            "schema-version 1 kind=\"build-trust\"\nbuild-trust {{\n    builder-key {:?}\n}}\n",
            builder.public
        ),
    )?;
    let strict_trust_path = work.join("trust-strict.kdl");
    fs::write(
        &strict_trust_path,
        format!(
            "schema-version 1 kind=\"build-trust\"\nbuild-trust require-reproducible=#true {{\n    builder-key {:?}\n}}\n",
            builder.public
        ),
    )?;
    let default_trust =
        crate::kdl_format::read_build_trust(&default_trust_path)?.load(&trust_bytes)?;
    let strict_trust =
        crate::kdl_format::read_build_trust(&strict_trust_path)?.load(&trust_bytes)?;
    for package in &release.packages {
        release.builds.verify(&f.repo, [&default_trust], package)?;
        let Err(error) = release.builds.verify(&f.repo, [&strict_trust], package) else {
            anyhow::bail!("strict build-trust accepted a single-run attestation");
        };
        assert!(
            format!("{error:#}").contains("requires a reproducible build attestation"),
            "{error:#}"
        );
    }

    // Mark the build non-reproducible; both sibling packages are updated together.
    let (_, marked) =
        crate::mark_non_reproducible(&f.repo, &f.private, app, Some("embeds build timestamp"))?;
    assert_eq!(marked, vec![app, lib]);
    let non_repro = crate::list_reproducibility(
        &f.repo,
        "canopa",
        &f.trust,
        Some(crate::ReproducibilityState::NonReproducible),
    )?;
    assert_eq!(non_repro.len(), 2);
    assert!(
        non_repro
            .iter()
            .all(|entry| entry.reason.as_deref() == Some("embeds build timestamp"))
    );

    // A tampered rebuild is rejected and leaves status unchanged.
    let tampered = work.join("tampered");
    copy_tree(&bundle, &tampered)?;
    fs::write(
        tampered.join("proto/usr/bin/demo"),
        b"#!/bin/sh\necho diff\n",
    )?;
    let error =
        crate::record_reproducible_rebuild(&f.repo, &f.private, app, &tampered, None).unwrap_err();
    assert!(
        format!("{error:#}").contains("rebuilt payload"),
        "{error:#}"
    );

    // A matching rebuild signed by a separate witness promotes both sibling
    // packages to reproducible and clears the non-reproducible reason.
    let rebuilt = work.join("rebuilt");
    copy_tree(&bundle, &rebuilt)?;
    sign_single(&witness.private, &rebuilt)?;
    let (_, payloads, verified_pkgs) = crate::record_reproducible_rebuild(
        &f.repo,
        &f.private,
        app,
        &rebuilt,
        Some(&witness.public),
    )?;
    assert_eq!(payloads, 2);
    assert_eq!(verified_pkgs, vec![app, lib]);
    let repro = crate::list_reproducibility(
        &f.repo,
        "canopa",
        &f.trust,
        Some(crate::ReproducibilityState::Reproducible),
    )?;
    assert_eq!(repro.len(), 2);
    let expected_witness = crate::repo::read_key(&witness.public)?.key_id();
    assert!(repro.iter().all(|entry| {
        entry.reason.is_none() && entry.witness_key.as_deref() == Some(expected_witness.as_str())
    }));

    // Once verified reproducible, a build cannot be downgraded back to non-reproducible.
    let error = crate::mark_non_reproducible(&f.repo, &f.private, lib, Some("nope")).unwrap_err();
    assert!(
        format!("{error:#}").contains("already verified reproducible"),
        "{error:#}"
    );
    Ok(())
}

#[test]
fn publish_policy_require_reproducible_gates_single_run_builds() -> Result<()> {
    let f = Fixture::new()?;
    let worker_a = Fixture::new()?;
    let worker_b = Fixture::new()?;
    let work = f.dir.path().join("policy-repro");
    let bundle = work.join("bundle");
    fs::create_dir_all(bundle.join("proto/usr/bin"))?;
    let bytes = b"payload\n";
    fs::write(bundle.join("proto/usr/bin/demo"), bytes)?;

    let manifest = concat!(
        "schema-version 1 kind=\"package-manifest\"\n",
        "package \"apps/demo\" publisher=\"canopa\" version=\"1.0.0-0\" {\n",
        "    file \"usr/bin/demo\" mode=\"0755\"\n",
        "}\n",
    );
    let recipe = format!(
        r#"schema-version 1 kind="build-recipe"
build architecture="x86_64" epoch=1700000000 {{
    toolchain solver="sat-v2" {{
        publisher "seed" catalog-sha256="{pin}" key-sha256="{pin}"
        package "build/tool"
    }}
    manifest "manifest.kdl" sha256="{sha}"
    script "true"
}}
"#,
        pin = digest(b"seed"),
        sha = digest(manifest.as_bytes()),
    );
    let reviewed = digest(recipe.as_bytes());
    fs::write(bundle.join("build.kdl"), &recipe)?;
    crate::build::write_explicit_outputs(&bundle, &[("manifest.kdl", manifest.as_bytes())])?;

    let parsed = build::parse(&recipe)?;
    let parsed_manifest = parse_manifest(manifest)?;
    let artifacts = BTreeMap::from([(
        "usr/bin/demo".to_owned(),
        FileDigest {
            sha256: digest(bytes),
            size: bytes.len() as u64,
        },
    )]);
    let sign = |key: &Path, runs: attestation::BuildRuns| -> Result<Vec<u8>> {
        attestation::sign(
            &crate::repo::SigningKey::open(key)?,
            attestation::BuildStatement {
                manifests: std::slice::from_ref(&parsed_manifest),
                recipe: &parsed,
                recipe_bytes: recipe.as_bytes(),
                toolchain: Toolchain {
                    publishers: parsed.toolchain.clone(),
                    absent_bootstrap_packages: Default::default(),
                    package_manifests: BTreeMap::from([(
                        "build/tool".into(),
                        PinnedPackage {
                            publisher: "seed".into(),
                            version: "1.0.0-0".parse().unwrap(),
                            sha256: digest(b"tool"),
                        },
                    )]),
                },
                artifacts: &artifacts,
                proto: &crate::image::root::Root::open(&bundle.join("proto"))?,
                runs,
            },
        )
    };

    fs::create_dir_all(&f.repo)?;
    fs::write(
        f.repo.join("publish-policy.kdl"),
        format!(
            concat!(
                "schema-version 1 kind=\"publish-policy\"\n",
                "publisher \"canopa\" require-reproducible=#true {{\n",
                "    builder-key {:?}\n",
                "    builder-key {:?}\n",
                "    approve \"apps/demo\" version=\"1.0.0-0\" sha256=\"{reviewed}\"\n",
                "}}\n",
            ),
            worker_a.public,
            worker_b.public,
            reviewed = reviewed,
        ),
    )?;

    // One builder with a single run is rejected under require-reproducible=#true.
    fs::write(
        bundle.join("attestation.json"),
        sign(&worker_a.private, attestation::BuildRuns::Single)?,
    )?;
    let error =
        publish_bundle(&f.repo, &bundle, &f.private, &worker_a.public, &reviewed).unwrap_err();
    assert!(
        format!("{error:#}").contains("publish policy requires a reproducible build"),
        "{error:#}"
    );

    // A second distinct builder witnessing the same single-run statement satisfies it.
    let witness_att = work.join("witness-attestation.json");
    fs::write(
        &witness_att,
        sign(&worker_b.private, attestation::BuildRuns::Single)?,
    )?;
    crate::repo::publish_packages(crate::repo::PublishRequest {
        repo: &f.repo,
        keys: &f.private,
        input: crate::repo::PackageInput::Bundle {
            bundle: &bundle,
            builder_key: &worker_a.public,
            reviewed_recipe: &reviewed,
            witnesses: &[crate::BuildWitness {
                key: worker_b.public.clone(),
                attestation: witness_att,
            }],
            source_cache: None,
        },
    })?;
    let entries = crate::list_reproducibility(&f.repo, "canopa", &f.trust, None)?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].status, crate::ReproducibilityState::Reproducible);
    Ok(())
}

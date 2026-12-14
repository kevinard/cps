use super::*;

const CONTEXTS: &str = "etc/selinux/test/contexts/files";

fn label(path: &Path) -> Result<Option<String>> {
    let mut value = [0_u8; 256];
    match rustix::fs::lgetxattr(path, crate::selinux::ATTRIBUTE, &mut value[..]) {
        Ok(len) => Ok(Some(
            String::from_utf8(value[..len].to_vec())?
                .trim_end_matches('\0')
                .to_owned(),
        )),
        Err(rustix::io::Errno::NODATA) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Whether the fixture's filesystem stores `user.` attributes, which test
/// builds label with.
fn user_xattrs(dir: &Path) -> Result<bool> {
    let probe = dir.join("xattr-probe");
    fs::write(&probe, "")?;
    let supported = match rustix::fs::lsetxattr(
        &probe,
        crate::selinux::ATTRIBUTE,
        b"probe",
        rustix::fs::XattrFlags::empty(),
    ) {
        Ok(()) => true,
        Err(rustix::io::Errno::NOTSUP | rustix::io::Errno::PERM) => false,
        Err(error) => return Err(error.into()),
    };
    fs::remove_file(probe)?;
    Ok(supported)
}

#[test]
fn transactions_label_paths_from_the_image_policy() -> Result<()> {
    let f = Fixture::new()?;
    if !user_xattrs(f.dir.path())? {
        eprintln!("Skipping: this filesystem has no user extended attributes");
        return Ok(());
    }
    f.package(
        "test/tool",
        "1.0.0-0",
        "    dir \"usr/share/tool\" mode=\"0755\"\n".to_owned()
            + &f.file("usr/bin/tool", "tool", "0755", "")?
            + "    symlink \"usr/bin/tool-link\" target=\"tool\"\n",
    )?;
    f.package(
        "test/local",
        "1.0.0-0",
        f.file(
            &format!("{CONTEXTS}/file_contexts.local"),
            "/usr/bin/tool -- system_u:object_r:tool_exec_t:s0\n",
            "0644",
            "",
        )?,
    )?;
    f.create()?;
    // The policy is local configuration here; a package would ship it.
    fs::create_dir_all(f.root.join(CONTEXTS))?;
    fs::write(
        f.root.join("etc/selinux/config"),
        "SELINUX=disabled\nSELINUXTYPE=test\n",
    )?;
    fs::write(
        f.root.join(CONTEXTS).join("file_contexts"),
        "/.*  system_u:object_r:default_t:s0\n\
         /usr(/.*)?  system_u:object_r:usr_t:s0\n\
         /usr/bin(/.*)?  system_u:object_r:bin_t:s0\n\
         /usr/bin/tool-link  -l  system_u:object_r:link_t:s0\n",
    )?;
    install(&f.root, "test/tool")?;
    let tool = f.root.join("usr/bin/tool");
    assert_eq!(label(&tool)?.as_deref(), Some("system_u:object_r:bin_t:s0"));
    assert_eq!(
        label(&f.root.join("usr/share/tool"))?.as_deref(),
        Some("system_u:object_r:usr_t:s0")
    );
    // Test builds cannot label symlinks; see Root::label.
    assert_eq!(label(&f.root.join("usr/bin/tool-link"))?, None);
    let findings = verify::verify_image(&crate::image::Image::open_query(&f.root)?)?;
    assert!(
        findings.iter().all(|finding| !finding.is_error),
        "{findings:?}"
    );

    // A transaction that changes the policy relabels what it manages.
    install(&f.root, "test/local")?;
    assert_eq!(
        label(&tool)?.as_deref(),
        Some("system_u:object_r:tool_exec_t:s0")
    );
    Ok(())
}

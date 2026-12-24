use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use object::{Object, ReadCache};
use rustix::fs::{CWD, FlockOperation, RenameFlags, flock, renameat_with};

use super::livepatch::{PACKAGE_DIR, module_name, validate_name};
use crate::{
    kdl_format::{manifest_text, parse_manifest},
    model::{Version, validate_name as validate_package_name, validate_publisher},
};

const SIGNER_PROTOCOL_VERSION: &str = "1";
/// Upper bound on a raw detached PKCS#7/CMS module signature returned by an external signer.
const EXTERNAL_SIG_LIMIT: usize = 64 * 1024;

#[derive(Args)]
pub(crate) struct Build {
    /// Clean, configured, in-tree Linux build used to reproduce the target
    #[arg(long)]
    kernel_tree: PathBuf,
    /// ELF vmlinux archived from the exact kernel release being patched
    #[arg(long)]
    vmlinux: PathBuf,
    /// Module name, using ASCII letters, digits and underscores
    #[arg(long)]
    module: String,
    /// Kernel-trusted module signing private key path (or file:PATH) outside the build tree, or a pkcs11: URI
    #[arg(long, required_unless_present = "signer", conflicts_with = "signer")]
    signing_key: Option<String>,
    /// External module signer program that reads the unsigned .ko on stdin and writes a raw PKCS#7 signature to stdout
    #[arg(
        long,
        required_unless_present = "signing_key",
        conflicts_with = "signing_key"
    )]
    signer: Option<PathBuf>,
    /// Certificate corresponding to the module signing key
    #[arg(long)]
    signing_cert: PathBuf,
    /// Name of the CPS publisher
    #[arg(long)]
    publisher: String,
    /// Name of the CPS package
    #[arg(long)]
    package: String,
    /// CPS package version
    #[arg(long)]
    version: String,
    /// New directory for manifest.kdl and the package prototype tree
    #[arg(short, long)]
    output: PathBuf,
    /// Number of parallel kernel build jobs
    #[arg(short, long, value_parser = clap::value_parser!(u32).range(1..))]
    jobs: Option<u32>,
    /// Reviewed cumulative kernel source patches, in application order
    #[arg(required = true, value_name = "PATCH")]
    patches: Vec<PathBuf>,
}

#[derive(Debug, Eq, PartialEq)]
enum ModuleSigner {
    KeyFile(PathBuf),
    Pkcs11Uri(String),
    External(PathBuf),
}

impl ModuleSigner {
    fn resolve(signing_key: Option<&str>, signer: Option<&Path>, tree: &Path) -> Result<Self> {
        match (signing_key, signer) {
            (Some(raw), None) => {
                if let Some(rest) = raw.strip_prefix("pkcs11:") {
                    ensure!(
                        !rest.is_empty() && !raw.bytes().any(|b| b < 0x20 || b == 0x7f),
                        "signing key PKCS#11 URI must be non-empty and contain no control characters"
                    );
                    Ok(Self::Pkcs11Uri(raw.to_owned()))
                } else {
                    let path = Path::new(raw.strip_prefix("file:").unwrap_or(raw));
                    let key = path.canonicalize().context("opening the signing key")?;
                    ensure!(
                        !key.starts_with(tree),
                        "keep the signing key outside the kernel build tree"
                    );
                    Ok(Self::KeyFile(key))
                }
            }
            (None, Some(program)) => {
                let program = program
                    .canonicalize()
                    .context("opening the external module signer")?;
                ensure!(
                    !program.starts_with(tree),
                    "keep the external module signer outside the kernel build tree"
                );
                Ok(Self::External(program))
            }
            _ => bail!("provide either --signing-key or --signer"),
        }
    }
}

impl Build {
    pub(super) fn run(self) -> Result<()> {
        validate_name(&self.module)?;
        validate_package_name(&self.package)?;
        validate_publisher(&self.publisher)?;
        let version: Version = self.version.parse()?;
        let tree = self
            .kernel_tree
            .canonicalize()
            .context("opening the kernel tree")?;
        let tree_lock = File::open(&tree)?;
        flock(&tree_lock, FlockOperation::NonBlockingLockExclusive)
            .context("locking the kernel tree for the livepatch build")?;
        let signer =
            ModuleSigner::resolve(self.signing_key.as_deref(), self.signer.as_deref(), &tree)?;
        let cert = self
            .signing_cert
            .canonicalize()
            .context("opening the signing certificate")?;
        let (build_id, arch) = kernel_identity(&self.vmlinux)?;
        ensure!(
            kernel_identity(&tree.join("vmlinux"))? == (build_id.clone(), arch),
            "the build tree's vmlinux differs from the deployed kernel build ID or architecture"
        );
        let digest = module_signature_digest(&tree)?;
        let release = fs::read_to_string(tree.join("include/config/kernel.release"))
            .context("reading the kernel build release")?;
        let patches = self
            .patches
            .iter()
            .map(|p| p.canonicalize())
            .collect::<std::io::Result<Vec<_>>>()?;
        let output_parent = self
            .output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let output = output_parent.canonicalize()?.join(
            self.output
                .file_name()
                .context("missing output directory name")?,
        );
        ensure!(
            !output.starts_with(&tree),
            "put the package output outside the kernel build tree"
        );
        ensure!(
            output
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
            "output already exists or is inaccessible"
        );
        let stage = tempfile::Builder::new()
            .prefix(".cps-livepatch-")
            .tempdir_in(output.parent().unwrap())?;
        let path = format!("{PACKAGE_DIR}/{build_id}/{}.ko", self.module);
        let module = stage.path().join("proto").join(&path);
        fs::create_dir_all(module.parent().unwrap())?;
        let mut build = Command::new(tree.join("scripts/livepatch/klp-build"));
        build.current_dir(&tree).arg("--output").arg(&module);
        if let Some(jobs) = self.jobs {
            build.arg("--jobs").arg(jobs.to_string());
        }
        run(
            build.args(patches),
            "building the cumulative Linux livepatch with klp-build",
        )?;
        ensure!(
            module_name(&mut File::open(&module)?, release.trim())? == self.module,
            "klp-build produced a module with a different name"
        );
        sign_module(&tree, &signer, &digest, &cert, &module, stage.path())?;
        let mut signed = File::open(&module)?;
        const SIGNATURE_MARKER: &[u8] = b"~Module signature appended~\n";
        let mut marker = [0; SIGNATURE_MARKER.len()];
        signed.seek(SeekFrom::End(-(marker.len() as i64)))?;
        signed.read_exact(&mut marker)?;
        ensure!(
            marker == SIGNATURE_MARKER,
            "scripts/sign-file did not append a Linux module signature"
        );
        let manifest = parse_manifest(&format!(
            "schema-version 1 kind=\"package-manifest\"\npackage {:?} publisher={:?} version={:?} architecture={arch:?} {{\n    file {path:?} mode=\"0644\"\n}}\n",
            self.package,
            self.publisher,
            version.to_string(),
        ))?;
        manifest.validate(false)?;
        fs::write(stage.path().join("manifest.kdl"), manifest_text(&manifest))?;
        renameat_with(CWD, stage.path(), CWD, &output, RenameFlags::NOREPLACE)
            .with_context(|| format!("installing package output at {}", output.display()))?;
        println!(
            "Prepared {} for kernel build {build_id} in {}",
            self.package,
            output.display()
        );
        Ok(())
    }
}

/// The digest the kernel tree is configured to sign its modules with
/// (`CONFIG_MODULE_SIG_HASH`), as `scripts/sign-file` names it.
fn module_signature_digest(tree: &Path) -> Result<String> {
    let config = tree.join(".config");
    fs::read_to_string(&config)
        .with_context(|| format!("reading {}", config.display()))?
        .lines()
        .find_map(|line| {
            line.strip_prefix("CONFIG_MODULE_SIG_HASH=\"")?
                .strip_suffix('"')
        })
        .filter(|digest| !digest.is_empty())
        .map(ToOwned::to_owned)
        .with_context(|| {
            format!(
                "{} sets no CONFIG_MODULE_SIG_HASH: the kernel does not check module signatures",
                config.display()
            )
        })
}

/// Sign the compiled `.ko` module using `scripts/sign-file`, either directly
/// with a key file / PKCS#11 URI or by obtaining a detached PKCS#7 signature
/// from an external signer program and attaching it via `scripts/sign-file -s`.
fn sign_module(
    tree: &Path,
    signer: &ModuleSigner,
    digest: &str,
    cert: &Path,
    module: &Path,
    stage: &Path,
) -> Result<()> {
    let sign_file = tree.join("scripts/sign-file");
    match signer {
        ModuleSigner::KeyFile(key) => run(
            Command::new(&sign_file)
                .current_dir(tree)
                .arg(digest)
                .arg(key)
                .arg(cert)
                .arg(module),
            "signing the livepatch module with scripts/sign-file",
        ),
        ModuleSigner::Pkcs11Uri(uri) => run(
            Command::new(&sign_file)
                .current_dir(tree)
                .arg(digest)
                .arg(uri)
                .arg(cert)
                .arg(module),
            "signing the livepatch module with scripts/sign-file",
        ),
        ModuleSigner::External(program) => {
            let signature = run_external_signer(program, digest, cert, module)?;
            let mut sig_file = tempfile::NamedTempFile::new_in(stage)
                .context("creating temporary file for detached module signature")?;
            sig_file
                .write_all(&signature)
                .context("writing detached module signature")?;
            sig_file.flush()?;
            run(
                Command::new(&sign_file)
                    .current_dir(tree)
                    .arg("-s")
                    .arg(sig_file.path())
                    .arg(digest)
                    .arg(cert)
                    .arg(module),
                "attaching detached livepatch signature with scripts/sign-file -s",
            )
            // `sig_file` is unlinked on drop so nothing extra remains in `stage`.
        }
    }
}

fn run_external_signer(
    program: &Path,
    digest: &str,
    cert: &Path,
    module: &Path,
) -> Result<Vec<u8>> {
    let payload = fs::read(module)
        .with_context(|| format!("reading unsigned module {}", module.display()))?;
    let mut child = Command::new(program)
        .env("CPS_SIGNER_PROTOCOL", SIGNER_PROTOCOL_VERSION)
        .env("CPS_SIGNER_CONTEXT", "kernel-module")
        .env("CPS_SIGNER_ALGORITHM", digest)
        .env("CPS_SIGNER_CERT", cert)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("running external module signer {}", program.display()))?;
    let mut stdin = child
        .stdin
        .take()
        .context("missing stdin pipe on external module signer")?;
    let writer = thread::spawn(move || -> std::io::Result<()> {
        stdin.write_all(&payload)?;
        stdin.flush()?;
        drop(stdin);
        Ok(())
    });
    let mut stdout = child
        .stdout
        .take()
        .context("missing stdout pipe on external module signer")?;
    let mut signature = Vec::new();
    stdout
        .by_ref()
        .take((EXTERNAL_SIG_LIMIT + 1) as u64)
        .read_to_end(&mut signature)
        .context("reading signature from external module signer")?;
    // Close stdout before waiting so a signer writing past the limit cannot
    // block forever on a full pipe buffer; kill it explicitly when over limit.
    drop(stdout);
    let oversized = signature.len() > EXTERNAL_SIG_LIMIT;
    if oversized {
        let _ = child.kill();
    }
    let status = child.wait().context("waiting for external module signer")?;
    let write_result = writer
        .join()
        .map_err(|_| anyhow::anyhow!("external module signer stdin writer panicked"))?;
    ensure!(
        !oversized,
        "external module signer {} returned more than {EXTERNAL_SIG_LIMIT} bytes",
        program.display()
    );
    ensure!(
        status.success(),
        "external module signer {} failed with {status}",
        program.display()
    );
    write_result.context("writing unsigned module to external module signer")?;
    ensure!(
        !signature.is_empty(),
        "external module signer {} returned an empty signature",
        program.display()
    );
    Ok(signature)
}

fn kernel_identity(path: &Path) -> Result<(String, &'static str)> {
    let cache =
        ReadCache::new(File::open(path).with_context(|| format!("opening {}", path.display()))?);
    let elf = object::File::parse(&cache).context("reading vmlinux ELF headers")?;
    ensure!(
        elf.format() == object::BinaryFormat::Elf && elf.kind() == object::ObjectKind::Executable,
        "expected an ELF vmlinux executable"
    );
    let arch = match elf.architecture() {
        object::Architecture::X86_64 => "x86_64",
        arch => anyhow::bail!("livepatch building does not support {arch:?}"),
    };
    let id = elf
        .build_id()?
        .filter(|id| !id.is_empty())
        .context("vmlinux has no GNU build ID")?;
    Ok((hex::encode(id), arch))
}

fn run(command: &mut Command, action: &str) -> Result<()> {
    let status = command.status().with_context(|| action.to_owned())?;
    ensure!(status.success(), "{action} failed with {status}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn write_script(path: &Path, body: &str) -> Result<()> {
        fs::write(path, body)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    #[test]
    fn resolve_accepts_pkcs11_uri_without_filesystem_lookup() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let tree = dir.path().join("linux");
        fs::create_dir(&tree)?;
        let tree = tree.canonicalize()?;

        let uri = "pkcs11:token=canopa-hsm;object=kernel-mod;type=private";
        let resolved = ModuleSigner::resolve(Some(uri), None, &tree)?;
        assert_eq!(resolved, ModuleSigner::Pkcs11Uri(uri.to_owned()));

        assert!(ModuleSigner::resolve(Some("pkcs11:"), None, &tree).is_err());
        assert!(ModuleSigner::resolve(Some("pkcs11:bad\nuri"), None, &tree).is_err());
        Ok(())
    }

    #[test]
    fn resolve_rejects_local_key_or_signer_inside_kernel_tree() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let tree = dir.path().join("linux");
        fs::create_dir(&tree)?;
        let tree = tree.canonicalize()?;

        let inside_key = tree.join("signing.pem");
        fs::write(&inside_key, b"key")?;
        assert!(ModuleSigner::resolve(Some(inside_key.to_str().unwrap()), None, &tree).is_err());

        let outside_key = dir.path().join("signing.pem");
        fs::write(&outside_key, b"key")?;
        let prefixed = format!("file:{}", outside_key.display());
        assert_eq!(
            ModuleSigner::resolve(Some(&prefixed), None, &tree)?,
            ModuleSigner::KeyFile(outside_key.canonicalize()?)
        );

        let inside_signer = tree.join("signer.sh");
        write_script(&inside_signer, "#!/bin/sh\n")?;
        assert!(ModuleSigner::resolve(None, Some(&inside_signer), &tree).is_err());
        Ok(())
    }

    #[test]
    fn module_signature_digest_comes_from_the_kernel_config() -> Result<()> {
        let tree = tempfile::tempdir()?;
        let config = tree.path().join(".config");
        fs::write(
            &config,
            "CONFIG_MODULE_SIG=y\nCONFIG_MODULE_SIG_SHA512=y\nCONFIG_MODULE_SIG_HASH=\"sha512\"\n",
        )?;
        assert_eq!(module_signature_digest(tree.path())?, "sha512");

        fs::write(&config, "# CONFIG_MODULE_SIG is not set\n")?;
        assert!(module_signature_digest(tree.path()).is_err());
        Ok(())
    }

    #[test]
    fn sign_module_passes_pkcs11_uri_directly_to_sign_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let tree = dir.path().join("linux");
        fs::create_dir_all(tree.join("scripts"))?;
        let args_log = dir.path().join("sign-file.args");
        write_script(
            &tree.join("scripts/sign-file"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '~Module signature appended~\\n' >> \"$4\"\n",
                args_log.display()
            ),
        )?;
        let cert = dir.path().join("cert.x509");
        fs::write(&cert, b"cert")?;
        let module = dir.path().join("patch.ko");
        fs::write(&module, b"ELF-stub")?;
        let stage = dir.path().join("stage");
        fs::create_dir(&stage)?;

        let uri = "pkcs11:token=canopa;object=kernel;type=private";
        let signer = ModuleSigner::resolve(Some(uri), None, &tree.canonicalize()?)?;
        sign_module(&tree, &signer, "sha512", &cert, &module, &stage)?;

        let recorded: Vec<String> = fs::read_to_string(&args_log)?
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(
            recorded,
            vec![
                "sha512".to_owned(),
                uri.to_owned(),
                cert.display().to_string(),
                module.display().to_string(),
            ]
        );
        assert!(fs::read(&module)?.ends_with(b"~Module signature appended~\n"));
        Ok(())
    }

    #[test]
    fn sign_module_attaches_external_signer_signature_via_dash_s() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let tree = dir.path().join("linux");
        fs::create_dir_all(tree.join("scripts"))?;
        let seen_env = dir.path().join("signer.env");
        let signer_bin = dir.path().join("ext-signer.sh");
        write_script(
            &signer_bin,
            &format!(
                "#!/bin/sh\nprintf '%s|%s|%s|%s' \"$CPS_SIGNER_PROTOCOL\" \"$CPS_SIGNER_CONTEXT\" \"$CPS_SIGNER_ALGORITHM\" \"$CPS_SIGNER_CERT\" > '{}'\ncat >/dev/null\nprintf 'FAKE-PKCS7-SIG'\n",
                seen_env.display()
            ),
        )?;
        let attached_sig = dir.path().join("attached.sig");
        write_script(
            &tree.join("scripts/sign-file"),
            &format!(
                "#!/bin/sh\n[ \"$1\" = '-s' ] || exit 2\ncp \"$2\" '{}'\n[ \"$3\" = 'sha512' ] || exit 3\nprintf '~Module signature appended~\\n' >> \"$5\"\n",
                attached_sig.display()
            ),
        )?;
        let cert = dir.path().join("cert.x509");
        fs::write(&cert, b"cert")?;
        let module = dir.path().join("patch.ko");
        fs::write(&module, b"ELF-stub-bytes")?;
        let stage = dir.path().join("stage");
        fs::create_dir(&stage)?;

        let signer = ModuleSigner::resolve(None, Some(&signer_bin), &tree.canonicalize()?)?;
        sign_module(&tree, &signer, "sha512", &cert, &module, &stage)?;

        assert_eq!(
            fs::read_to_string(&seen_env)?,
            format!("1|kernel-module|sha512|{}", cert.display())
        );
        assert_eq!(fs::read(&attached_sig)?, b"FAKE-PKCS7-SIG");
        assert!(fs::read(&module)?.ends_with(b"~Module signature appended~\n"));
        // Temporary detached signature must not remain in stage.
        assert!(fs::read_dir(&stage)?.next().is_none());
        Ok(())
    }

    #[test]
    fn external_signer_rejects_empty_and_oversized_signatures() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cert = dir.path().join("cert.x509");
        fs::write(&cert, b"cert")?;
        let module = dir.path().join("patch.ko");
        fs::write(&module, b"ELF")?;

        let empty_signer = dir.path().join("empty.sh");
        write_script(&empty_signer, "#!/bin/sh\ncat >/dev/null\n")?;
        assert!(run_external_signer(&empty_signer, "sha512", &cert, &module).is_err());

        // Write 512 KiB (far exceeding the 64 KiB Linux pipe buffer) to verify
        // we neither accept oversized signatures nor deadlock waiting on the child.
        let big_signer = dir.path().join("big.sh");
        write_script(
            &big_signer,
            "#!/bin/sh\ncat >/dev/null\ndd if=/dev/zero bs=1024 count=512 2>/dev/null\n",
        )?;
        let err = run_external_signer(&big_signer, "sha512", &cert, &module).unwrap_err();
        assert!(format!("{err:#}").contains("more than"));
        Ok(())
    }
}

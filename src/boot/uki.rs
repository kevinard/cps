use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, ensure};
use base64::Engine;
use object::{Object, ObjectSection, ReadCache, ReadRef};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{image::root::Root, model::digest_reader};

use super::{
    artifact_helper,
    scratch::{self, Scratch},
};

pub(super) const NAME: &str = "uki.efi";
pub(super) const HASH: &str = "# cps-uki-sha256 ";
pub(super) const CMDLINE: &str = "# cps-uki-cmdline ";

/// The UKI sections systemd-stub measures into PCR 11, in its order.
const MEASURED: [&str; 10] = [
    ".linux", ".osrel", ".cmdline", ".initrd", ".ucode", ".splash", ".dtb", ".uname", ".sbat",
    ".pcrpkey",
];
/// Sections systemd-stub measures in an order or number CPS does not predict.
const UNPREDICTED: [&str; 4] = [".profile", ".dtbauto", ".hwids", ".efifw"];
/// The words systemd-pcrphase extends PCR 11 with as boot reaches each phase.
/// CPS signs policies for every prefix: `enter-initrd`, `enter-initrd:leave-initrd`, ….
const PHASE_WORDS: [&str; 4] = ["enter-initrd", "leave-initrd", "sysinit", "ready"];
/// The largest `.pcrpkey` section or public key file CPS reads.
const PUBLIC_KEY_LIMIT: u64 = 16 * 1024;

/// A per-host key pair that signs a PCR 11 policy into every UKI CPS builds,
/// as `ukify --pcr-private-key` does. Keep it with the `sbctl` keys on a
/// persistent mount: a key inside a boot environment would be copied into
/// every snapshot. The public key is only compared: ukify derives `.pcrpkey`
/// from the private key, so a UKI signed by another key never matches.
#[derive(Clone, Debug)]
pub(crate) struct PcrKey {
    pub private: PathBuf,
    pub public: PathBuf,
}

impl PcrKey {
    /// Check the key for signing UKIs of `root` and read its public half.
    pub(super) fn signer(&self, root: &Root) -> Result<PcrSigner> {
        let private = File::open(&self.private)
            .with_context(|| format!("opening the PCR private key {}", self.private.display()))?
            .metadata()?;
        ensure!(
            private.is_file()
                && private.uid() == rustix::process::geteuid().as_raw()
                && private.mode() & 0o077 == 0,
            "the PCR private key {} must be a regular file owned by root and readable only by it",
            self.private.display()
        );
        let running = Root::open(Path::new("/"))?;
        let inside =
            |root: &Root| -> Result<bool> { Ok(root.as_file().metadata()?.dev() == private.dev()) };
        // Btrfs gives every subvolume its own device number.
        ensure!(
            !inside(root)? && !(super::is_registered_btrfs(&running)? && inside(&running)?),
            "keep the PCR private key {} outside boot environments, on a persistent mount",
            self.private.display()
        );
        let public = File::open(&self.public)
            .map_err(anyhow::Error::from)
            .and_then(|file| crate::repo::read_limited(file, PUBLIC_KEY_LIMIT))
            .and_then(|pem| public_key_der(&pem))
            .with_context(|| format!("reading the PCR public key {}", self.public.display()))?;
        Ok(PcrSigner {
            // ukify runs in a scratch directory.
            private: std::path::absolute(&self.private)?,
            public,
        })
    }
}

/// Decode a PEM file that holds exactly one public key, and nothing else, to DER.
fn public_key_der(pem: &[u8]) -> Result<Vec<u8>> {
    let body = std::str::from_utf8(pem)
        .ok()
        .and_then(|pem| {
            pem.trim()
                .strip_prefix("-----BEGIN PUBLIC KEY-----")?
                .strip_suffix("-----END PUBLIC KEY-----")
        })
        // Base64 has no `-`, so this rules out a second PEM block.
        .filter(|body| !body.contains('-'))
        .context("expected a PEM file with exactly one public key")?;
    let body: String = body.split_ascii_whitespace().collect();
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .context("decoding the PEM public key")
}

/// A PCR key checked for one activation.
pub(super) struct PcrSigner {
    /// The absolute path of the private key.
    private: PathBuf,
    /// The public key, in DER.
    public: Vec<u8>,
}

/// The PCR 11 value systemd measures at the end of one boot phase.
#[derive(Debug, Serialize)]
pub(crate) struct PhaseValue {
    pub phase: String,
    pub sha256: String,
}

/// What systemd-stub and systemd-pcrphase measure into PCR 11 for a UKI.
#[derive(Debug)]
pub(super) struct Measurement {
    pub linux_sha256: String,
    pub initrd_sha256: String,
    /// The embedded `.pcrpkey`, in PEM.
    pub pcr_public_key: Option<String>,
    /// Whether the UKI carries a signed PCR policy (`.pcrsig`).
    pub pcr_signed: bool,
    pub pcr11: Vec<PhaseValue>,
}

pub(super) fn prepare(
    esp: &Path,
    id: &str,
    cmdline: &str,
    kernel: (&mut File, &str),
    initrd: (&mut File, &str),
    registered_digest: Option<&str>,
    signer: Option<&PcrSigner>,
) -> Result<(File, String)> {
    let path = format!("EFI/cps/{id}/{NAME}");
    let mut file = match Root::open(esp)?.file(&path) {
        Ok(file) => file,
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => {
            ensure!(
                registered_digest.is_none(),
                "registered UKI is missing at {path}"
            );
            let scratch = Scratch::create(Path::new("/var/tmp"), ".cps-uki-", scratch::plain)?;
            let work = scratch.path();
            copy_input(kernel.0, &work.join("linux"), kernel.1)?;
            copy_input(initrd.0, &work.join("initrd"), initrd.1)?;
            let mut ukify = artifact_helper("ukify", work);
            ukify
                .env("TMPDIR", work)
                .stdin(Stdio::null())
                .args([
                    "build",
                    "--config=/dev/null",
                    "--linux=linux",
                    "--initrd=initrd",
                    "--no-sign-kernel",
                    // ukify would add a `.hwids` section from
                    // /usr/lib/systemd/boot/hwids/<arch>, which PCR 11 predictions refuse.
                    "--hwids=",
                    "--os-release=ID=canopa\nNAME=Canopa\n",
                    "--output=uki.efi",
                ])
                .arg(format!("--cmdline={cmdline}"));
            if let Some(signer) = signer {
                let phases: Vec<_> = (1..=PHASE_WORDS.len())
                    .map(|words| PHASE_WORDS[..words].join(":"))
                    .collect();
                // Without --pcr-public-key, ukify embeds the public half of the
                // private key, never the configured file.
                ukify
                    .arg("--pcr-private-key")
                    .arg(&signer.private)
                    .arg(format!("--phases={}", phases.join(" ")))
                    .arg("--pcr-banks=sha256");
            }
            let output = ukify
                .output()
                .context("running ukify (install systemd-ukify)")?;
            ensure!(
                output.status.success(),
                "ukify failed with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let output = artifact_helper("sbctl", work)
                .env("SYSTEMD_ESP_PATH", esp)
                .stdin(Stdio::null())
                .arg("sign")
                .arg(work.join(NAME))
                .output()
                .context("running sbctl to sign the UKI")?;
            ensure!(
                output.status.success(),
                "sbctl sign failed with {}: {}{}",
                output.status,
                String::from_utf8_lossy(&output.stderr),
                String::from_utf8_lossy(&output.stdout)
            );
            Root::open(work)?.file(NAME)?
        }
        Err(error) => return Err(error).context("opening existing UKI"),
    };
    let sha256 = digest_reader(&mut file)?;
    if let Some(expected) = registered_digest {
        ensure!(
            sha256 == expected,
            "boot artifact digest mismatch at {path}"
        );
    }
    verify_contents(&mut file, cmdline, Some((kernel.1, initrd.1)))?;
    // A registered UKI keeps the policy it was built with.
    if let Some(signer) = signer.filter(|_| registered_digest.is_none()) {
        let measurement = measure(&mut file)?;
        let embedded = measurement
            .pcr_public_key
            .and_then(|key| public_key_der(key.as_bytes()).ok());
        ensure!(
            measurement.pcr_signed && embedded.as_ref() == Some(&signer.public),
            "the UKI at {path} lacks a PCR 11 policy signed by the configured PCR key. Check \
             that pcr-private-key and pcr-public-key are one key pair, or remove a stale UKI \
             there, and activate again"
        );
    }
    file.rewind()?;
    Ok((file, sha256))
}

/// Predict PCR 11 for each signed boot phase from the UKI's sections, as
/// `systemd-measure calculate` does.
pub(super) fn measure(file: &mut File) -> Result<Measurement> {
    let (sections, pcr_signed) = {
        let cache = ReadCache::new(&mut *file);
        let image = object::File::parse(&cache).context("reading UKI PE headers")?;
        ensure!(
            matches!(image, object::File::Pe32(_) | object::File::Pe64(_)),
            "expected a PE executable for the UKI"
        );
        let mut sections = Vec::new();
        for section in image.sections() {
            let name = section.name()?;
            ensure!(
                !UNPREDICTED.contains(&name),
                "CPS cannot predict PCR 11 for a UKI with a {name} section"
            );
            // systemd-stub and systemd-measure skip empty sections.
            if section.size() == 0 {
                continue;
            }
            if let Some(order) = MEASURED.iter().position(|measured| *measured == name) {
                let (offset, size) = section.file_range().unwrap_or_default();
                // systemd-stub measures the virtual size, zero-filled past the file data.
                ensure!(
                    section.size() == size,
                    "UKI section {name} is larger than its file data"
                );
                sections.push((order, offset, size));
            }
        }
        sections.sort_unstable();
        ensure!(
            sections.windows(2).all(|pair| pair[0].0 != pair[1].0),
            "duplicate measured UKI section"
        );
        (sections, image.section_by_name(".pcrsig").is_some())
    };
    let mut pcr = [0; 32];
    let extend = |pcr: &mut [u8; 32], measurement: [u8; 32]| {
        *pcr = Sha256::new()
            .chain_update(*pcr)
            .chain_update(measurement)
            .finalize()
            .into();
    };
    let (mut linux, mut initrd, mut public_key) = (None, None, None);
    for (order, offset, size) in sections {
        let name = MEASURED[order];
        // The name is measured with its terminating NUL.
        extend(
            &mut pcr,
            Sha256::new()
                .chain_update(name)
                .chain_update([0])
                .finalize()
                .into(),
        );
        file.seek(SeekFrom::Start(offset))?;
        let mut section = (&mut *file).take(size);
        let digest: [u8; 32] = if name == ".pcrpkey" {
            ensure!(
                size <= PUBLIC_KEY_LIMIT,
                "UKI .pcrpkey section is too large"
            );
            let mut key = String::new();
            section
                .read_to_string(&mut key)
                .context("reading the UKI .pcrpkey section")?;
            let digest = Sha256::digest(&key).into();
            public_key = Some(key);
            digest
        } else {
            let mut hasher = Sha256::new();
            io::copy(&mut section, &mut hasher)?;
            hasher.finalize().into()
        };
        ensure!(section.limit() == 0, "truncated UKI section {name}");
        match name {
            ".linux" => linux = Some(hex::encode(digest)),
            ".initrd" => initrd = Some(hex::encode(digest)),
            _ => {}
        }
        extend(&mut pcr, digest);
    }
    let pcr11 = PHASE_WORDS
        .iter()
        .enumerate()
        .map(|(index, word)| {
            extend(&mut pcr, Sha256::digest(word).into());
            PhaseValue {
                phase: PHASE_WORDS[..=index].join(":"),
                sha256: hex::encode(pcr),
            }
        })
        .collect();
    Ok(Measurement {
        linux_sha256: linux.context("missing UKI section .linux")?,
        initrd_sha256: initrd.context("missing UKI section .initrd")?,
        pcr_public_key: public_key,
        pcr_signed,
        pcr11,
    })
}

fn copy_input(source: &mut File, path: &Path, expected: &str) -> Result<()> {
    let mut copy = File::create(path)?;
    io::copy(source, &mut copy)?;
    ensure!(
        digest_reader(File::open(path)?)? == expected,
        "UKI input changed while being copied"
    );
    Ok(())
}

pub(super) fn verify_signature(esp: &Path, path: &Path) -> Result<()> {
    #[derive(Deserialize)]
    struct Verification {
        is_signed: i8,
    }
    let output = artifact_helper("sbctl", Path::new("/"))
        .env("SYSTEMD_ESP_PATH", esp)
        .stdin(Stdio::null())
        .args(["--json", "verify"])
        .arg(path)
        .output()
        .context("running sbctl to verify the UKI")?;
    ensure!(
        output.status.success(),
        "sbctl verify failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let results: Option<Vec<Verification>> =
        serde_json::from_slice(&output.stdout).context("reading sbctl verification result")?;
    ensure!(
        matches!(results.as_deref(), Some([Verification { is_signed: 1 }])),
        "sbctl did not verify the UKI against the host's db key"
    );
    Ok(())
}

pub(super) fn verify_contents(
    file: &mut File,
    cmdline: &str,
    components: Option<(&str, &str)>,
) -> Result<()> {
    let [linux, initrd] = component_ranges(file, cmdline, false)?;
    if let Some((kernel, ramdisk)) = components {
        for ((offset, size), expected) in [(linux, kernel), (initrd, ramdisk)] {
            file.seek(SeekFrom::Start(offset))?;
            let mut section = (&mut *file).take(size);
            ensure!(
                digest_reader(&mut section)? == expected && section.limit() == 0,
                "UKI kernel or initramfs differs from the image"
            );
        }
    }
    Ok(())
}

/// Recover the inner kernel and initramfs from an already digest-checked UKI.
pub(super) fn handover_payloads(file: &mut File, cmdline: &str) -> Result<(File, File)> {
    let [linux, initrd] = component_ranges(file, cmdline, true)?;
    let mut extract = |(offset, size), label| {
        file.seek(SeekFrom::Start(offset))?;
        let mut input = (&mut *file).take(size);
        let payload = crate::kernel::sealed_payload(&mut input, label)?;
        ensure!(input.limit() == 0, "truncated {label}");
        Ok(payload)
    };
    Ok((
        extract(linux, "UKI kernel")?,
        extract(initrd, "UKI initramfs")?,
    ))
}

fn component_ranges(file: &mut File, cmdline: &str, for_handover: bool) -> Result<[(u64, u64); 2]> {
    let cache = ReadCache::new(&mut *file);
    let image = object::File::parse(&cache).context("reading UKI PE headers")?;
    ensure!(
        matches!(image, object::File::Pe32(_) | object::File::Pe64(_)),
        "expected a PE executable for the UKI"
    );
    ensure!(
        image.section_by_name(".profile").is_none(),
        "CPS UKIs require a single boot profile"
    );
    if for_handover {
        for name in [".ucode", ".dtb", ".dtbauto"] {
            ensure!(
                image.section_by_name(name).is_none(),
                "staged handover cannot load a separate UKI {name} section"
            );
        }
        ensure!(
            image.section_by_name(".pcrsig").is_none()
                && image.section_by_name(".pcrpkey").is_none(),
            "the staged trial's UKI carries a PCR 11 policy, and a staged kernel handover is \
             not measured: TPM-bound storage would not unlock. Reboot into the trial instead"
        );
    }
    let section = |name| -> Result<(u64, u64)> {
        let mut sections = image
            .sections()
            .filter(|section| section.name().ok() == Some(name));
        let range = sections
            .next()
            .and_then(|section| section.file_range())
            .with_context(|| format!("missing UKI section {name}"))?;
        ensure!(
            range.1 > 0 && sections.next().is_none(),
            "invalid UKI section {name}"
        );
        Ok(range)
    };
    let (offset, size) = section(".cmdline")?;
    ensure!(size <= 64 * 1024, "UKI command line exceeds 64 KiB");
    let embedded = (&cache)
        .read_bytes_at(offset, size)
        .map_err(|()| anyhow::anyhow!("truncated UKI command line"))?;
    let embedded = std::str::from_utf8(embedded)?.trim_end_matches('\0');
    ensure!(
        embedded == cmdline,
        "UKI command line differs from the boot entry"
    );
    Ok([section(".linux")?, section(".initrd")?])
}

#[cfg(test)]
pub(super) mod tests {
    use std::{fs, io::Write, os::unix::fs::PermissionsExt};

    use super::*;
    use crate::model::digest;

    const CMDLINE: &str =
        "root=UUID=ebcd29cb-f4ac-43ef-8f65-f7975a22d024 rootfstype=btrfs rootflags=subvolid=277 rw";

    /// Build a minimal PE32+ image with the given sections.
    pub(in crate::boot) fn pe(sections: &[(&str, &[u8])]) -> Vec<u8> {
        let headers = 64 + 4 + 20 + 240 + 40 * sections.len();
        let mut data_offset = headers.next_multiple_of(512);
        let mut image = vec![0u8; data_offset];
        image[..2].copy_from_slice(b"MZ");
        image[0x3c..0x40].copy_from_slice(&64u32.to_le_bytes());
        image[64..68].copy_from_slice(b"PE\0\0");
        let coff = 68;
        image[coff..coff + 2].copy_from_slice(&0x8664u16.to_le_bytes());
        image[coff + 2..coff + 4].copy_from_slice(&(sections.len() as u16).to_le_bytes());
        image[coff + 16..coff + 18].copy_from_slice(&240u16.to_le_bytes());
        image[coff + 18..coff + 20].copy_from_slice(&0x22u16.to_le_bytes());
        let optional = coff + 20;
        image[optional..optional + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        image[optional + 32..optional + 36].copy_from_slice(&4096u32.to_le_bytes());
        image[optional + 36..optional + 40].copy_from_slice(&512u32.to_le_bytes());
        image[optional + 60..optional + 64].copy_from_slice(&(headers as u32).to_le_bytes());
        image[optional + 108..optional + 112].copy_from_slice(&16u32.to_le_bytes());
        let mut table = optional + 240;
        let mut address = 0x1000u32;
        for (name, bytes) in sections {
            let mut header = [0u8; 40];
            header[..name.len()].copy_from_slice(name.as_bytes());
            let size = bytes.len() as u32;
            header[8..12].copy_from_slice(&size.to_le_bytes());
            header[12..16].copy_from_slice(&address.to_le_bytes());
            header[16..20].copy_from_slice(&size.to_le_bytes());
            header[20..24].copy_from_slice(&(data_offset as u32).to_le_bytes());
            header[36..40].copy_from_slice(&0x4000_0040u32.to_le_bytes());
            image[table..table + 40].copy_from_slice(&header);
            table += 40;
            image.extend_from_slice(bytes);
            image.resize(image.len().next_multiple_of(512), 0);
            data_offset = image.len();
            address += size.next_multiple_of(4096).max(4096);
        }
        image
    }

    fn file(bytes: &[u8]) -> Result<File> {
        let mut file = tempfile::tempfile()?;
        file.write_all(bytes)?;
        file.rewind()?;
        Ok(file)
    }

    pub(in crate::boot) fn valid() -> Vec<u8> {
        pe(&[
            (".linux", b"kernel image"),
            (".initrd", b"initramfs image"),
            (".cmdline", format!("{CMDLINE}\0\0").as_bytes()),
        ])
    }

    fn components() -> (String, String) {
        (digest(b"kernel image"), digest(b"initramfs image"))
    }

    #[test]
    fn uki_contents_bind_the_command_line_kernel_and_initramfs() -> Result<()> {
        let (linux, initrd) = components();
        verify_contents(&mut file(&valid())?, CMDLINE, Some((&linux, &initrd)))?;
        verify_contents(&mut file(&valid())?, CMDLINE, None)?;
        let error = |bytes: &[u8], cmdline: &str, components: Option<(&str, &str)>| {
            format!(
                "{:#}",
                verify_contents(&mut file(bytes).unwrap(), cmdline, components).unwrap_err()
            )
        };
        assert!(error(&valid(), "rw", None).contains("command line differs"));
        assert!(
            error(&valid(), CMDLINE, Some((&initrd, &linux))).contains("differs from the image")
        );
        let missing = pe(&[
            (".linux", b"kernel image"),
            (".cmdline", CMDLINE.as_bytes()),
        ]);
        assert!(error(&missing, CMDLINE, None).contains("missing UKI section .initrd"));
        let duplicate = pe(&[
            (".linux", b"kernel image"),
            (".linux", b"other kernel"),
            (".initrd", b"initramfs image"),
            (".cmdline", CMDLINE.as_bytes()),
        ]);
        assert!(error(&duplicate, CMDLINE, None).contains("invalid UKI section .linux"));
        let profiles = pe(&[
            (".linux", b"kernel image"),
            (".initrd", b"initramfs image"),
            (".cmdline", CMDLINE.as_bytes()),
            (".profile", b"ID=1"),
        ]);
        assert!(error(&profiles, CMDLINE, None).contains("single boot profile"));
        let long = "a".repeat(64 * 1024 + 1);
        let oversized = pe(&[
            (".linux", b"kernel image"),
            (".initrd", b"initramfs image"),
            (".cmdline", long.as_bytes()),
        ]);
        assert!(error(&oversized, &long, None).contains("exceeds 64 KiB"));
        assert!(verify_contents(&mut file(b"\x7fELF not a PE")?, CMDLINE, None).is_err());
        let message = format!(
            "{:#}",
            handover_payloads(&mut file(&signed())?, CMDLINE).unwrap_err()
        );
        assert!(message.contains("carries a PCR 11 policy"), "{message}");
        Ok(())
    }

    #[test]
    fn registered_uki_is_reused_only_with_its_recorded_digest() -> Result<()> {
        let esp = tempfile::tempdir()?;
        let id = "cps-a47593c2-e985-42d2-92b6-44c7057e1e96-2";
        let (linux, initrd) = components();
        let mut kernel = file(b"kernel image")?;
        let mut ramdisk = file(b"initramfs image")?;
        let mut run = |registered: Option<&str>| {
            prepare(
                esp.path(),
                id,
                CMDLINE,
                (&mut kernel, &linux),
                (&mut ramdisk, &initrd),
                registered,
                None,
            )
        };
        let missing = run(Some(&"a".repeat(64))).unwrap_err().to_string();
        assert!(missing.contains("registered UKI is missing"), "{missing}");
        let directory = esp.path().join("EFI/cps").join(id);
        std::fs::create_dir_all(&directory)?;
        std::fs::write(directory.join(NAME), valid())?;
        let (_, sha256) = run(Some(&digest(&valid())))?;
        assert_eq!(sha256, digest(&valid()));
        let (_, sha256) = run(None)?;
        assert_eq!(sha256, digest(&valid()));
        let changed = run(Some(&"b".repeat(64))).unwrap_err().to_string();
        assert!(changed.contains("digest mismatch"), "{changed}");
        Ok(())
    }

    const PUBLIC_KEY: &str = "-----BEGIN PUBLIC KEY-----\ntest\n-----END PUBLIC KEY-----\n";

    /// A UKI with every section CPS builds, in another order than systemd-stub measures them.
    fn signed() -> Vec<u8> {
        pe(&[
            (".text", b"stub code"),
            (".pcrpkey", PUBLIC_KEY.as_bytes()),
            (".sbat", b"sbat,1\n"),
            (".cmdline", CMDLINE.as_bytes()),
            (".linux", b"kernel image"),
            (".uname", b"6.12.0\n"),
            (".osrel", b"ID=canopa\nNAME=Canopa\n"),
            (".initrd", b"initramfs image"),
            (".pcrsig", b"{}"),
        ])
    }

    #[test]
    fn pcr11_predictions_match_systemd_measure() -> Result<()> {
        let measurement = measure(&mut file(&signed())?)?;
        let (linux, initrd) = components();
        assert_eq!(
            (measurement.linux_sha256, measurement.initrd_sha256),
            (linux, initrd)
        );
        assert_eq!(measurement.pcr_public_key.as_deref(), Some(PUBLIC_KEY));
        assert!(measurement.pcr_signed);
        // `systemd-measure calculate --bank=sha256` (systemd 262) with the same
        // section files and the four default phases.
        let expected = [
            (
                "enter-initrd",
                "37e3856882342042270bfdc05894e56a12fdd709d820c79575eade425a18f171",
            ),
            (
                "enter-initrd:leave-initrd",
                "ebd50002c694691451def1cc0001179313e9cfb7fec2b83c8b5a5920e610fba0",
            ),
            (
                "enter-initrd:leave-initrd:sysinit",
                "4a2a98e57af7d67b6e5fd1c4aab60b502dd7ee561e689e994ec9279c92019520",
            ),
            (
                "enter-initrd:leave-initrd:sysinit:ready",
                "07efa602763199f82e82ef789328325a70fe828d11dc0215efb8f18aa6fcb95d",
            ),
        ];
        let values: Vec<_> = measurement
            .pcr11
            .iter()
            .map(|value| (value.phase.as_str(), value.sha256.as_str()))
            .collect();
        assert_eq!(values, expected);

        let unsigned = measure(&mut file(&valid())?)?;
        assert!(unsigned.pcr_public_key.is_none() && !unsigned.pcr_signed);

        // systemd-stub and systemd-measure skip empty sections.
        let empty_splash = pe(&[
            (".splash", b""),
            (".linux", b"kernel image"),
            (".initrd", b"initramfs image"),
            (".cmdline", CMDLINE.as_bytes()),
        ]);
        let unsplashed = pe(&[
            (".linux", b"kernel image"),
            (".initrd", b"initramfs image"),
            (".cmdline", CMDLINE.as_bytes()),
        ]);
        let [empty_splash, unsplashed] =
            [empty_splash, unsplashed].map(|uki| measure(&mut file(&uki).unwrap()).unwrap());
        assert_eq!(
            empty_splash.pcr11.last().map(|value| &value.sha256),
            unsplashed.pcr11.last().map(|value| &value.sha256)
        );
        Ok(())
    }

    #[test]
    fn pcr11_predictions_reject_sections_they_cannot_order() -> Result<()> {
        let error = |sections: &[(&str, &[u8])]| {
            format!(
                "{:#}",
                measure(&mut file(&pe(sections)).unwrap()).unwrap_err()
            )
        };
        let base: [(&str, &[u8]); 2] = [(".linux", b"kernel image"), (".initrd", b"initramfs")];
        for name in UNPREDICTED {
            let message = error(&[base[0], base[1], (name, b"x")]);
            assert!(message.contains(&format!("{name} section")), "{message}");
        }
        let message = error(&[base[0], base[1], (".initrd", b"other")]);
        assert!(message.contains("duplicate measured"), "{message}");
        assert!(error(&[base[0]]).contains("missing UKI section .initrd"));
        Ok(())
    }

    #[test]
    fn new_ukis_must_carry_the_configured_pcr_policy() -> Result<()> {
        let esp = tempfile::tempdir()?;
        let id = "cps-a47593c2-e985-42d2-92b6-44c7057e1e96-2";
        let (linux, initrd) = components();
        let signer = PcrSigner {
            private: "/nonexistent/pcr-private.pem".into(),
            public: public_key_der(PUBLIC_KEY.as_bytes())?,
        };
        let directory = esp.path().join("EFI/cps").join(id);
        fs::create_dir_all(&directory)?;
        let run = |uki: &[u8], registered: Option<&str>| {
            fs::write(directory.join(NAME), uki)?;
            prepare(
                esp.path(),
                id,
                CMDLINE,
                (&mut file(b"kernel image")?, &linux),
                (&mut file(b"initramfs image")?, &initrd),
                registered,
                Some(&signer),
            )
        };
        let unsigned = run(&valid(), None).unwrap_err().to_string();
        assert!(unsigned.contains("lacks a PCR 11 policy"), "{unsigned}");
        // A registered UKI keeps the policy it was built with.
        run(&valid(), Some(&digest(&valid())))?;
        run(&signed(), None)?;
        let other_key = pe(&[
            (".linux", b"kernel image"),
            (".initrd", b"initramfs image"),
            (".cmdline", CMDLINE.as_bytes()),
            (
                ".pcrpkey",
                b"-----BEGIN PUBLIC KEY-----\nb3RoZXI=\n-----END PUBLIC KEY-----\n",
            ),
            (".pcrsig", b"{}"),
        ]);
        assert!(run(&other_key, None).is_err());
        Ok(())
    }

    #[test]
    fn pcr_private_keys_stay_private_and_outside_the_root() -> Result<()> {
        let keys = tempfile::tempdir()?;
        let key = PcrKey {
            private: keys.path().join("private.pem"),
            public: keys.path().join("public.pem"),
        };
        fs::write(&key.private, "private")?;
        fs::write(&key.public, PUBLIC_KEY)?;
        let elsewhere = Root::open(Path::new("/proc"))?;
        fs::set_permissions(&key.private, fs::Permissions::from_mode(0o640))?;
        let message = key.signer(&elsewhere).err().unwrap().to_string();
        assert!(message.contains("readable only by it"), "{message}");
        fs::set_permissions(&key.private, fs::Permissions::from_mode(0o600))?;
        let signer = key.signer(&elsewhere)?;
        assert_eq!(signer.public, b"\xb5\xeb\x2d");
        assert!(signer.private.is_absolute());
        let message = key
            .signer(&Root::open(keys.path())?)
            .err()
            .unwrap()
            .to_string();
        assert!(message.contains("outside boot environments"), "{message}");
        fs::write(&key.public, "not a key")?;
        assert!(key.signer(&elsewhere).is_err());
        // ukify would embed a whole --pcr-public-key file in the UKI.
        fs::write(
            &key.public,
            format!(
                "{PUBLIC_KEY}-----BEGIN PRIVATE KEY-----\nc2VjcmV0\n-----END PRIVATE KEY-----\n"
            ),
        )?;
        let message = format!("{:#}", key.signer(&elsewhere).err().unwrap());
        assert!(message.contains("exactly one public key"), "{message}");
        Ok(())
    }
}

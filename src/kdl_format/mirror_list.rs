//! Mirror lists: `schema-version 1 kind="mirror-list"`.
//!
//! A publisher signs a list of public mirrors as a TUF target. An
//! administrator may also keep a local list per publisher, which can add
//! preferred mirrors, exclude mirrors, prefer regions, or ignore the
//! publisher's list.
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use kdl::{KdlDocument, KdlNode};

use super::{Fields, document, schema};
use crate::transport::MirrorAuth;

pub(crate) const MIRROR_LIST_LIMIT: u64 = 64 * 1024;
const MAX_MIRRORS: usize = 64;
const MAX_REGIONS: usize = 16;

/// One mirror base URL, which holds `metadata/` and `targets/`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ListedMirror {
    pub url: String,
    pub region: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MirrorList {
    /// Mirrors in the order they appear. A local list's mirrors are tried
    /// before every other source, in this order.
    pub mirrors: Vec<ListedMirror>,
    /// Base URLs never to use. Local lists only.
    pub exclude: Vec<String>,
    /// Whether to use the publisher's signed list. Local lists only.
    pub signed_mirrors: bool,
    /// Preferred regions, most preferred first. Local lists only.
    pub regions: Vec<String>,
    /// Optional TLS / HTTP client authentication. Local lists only.
    pub auth: Option<MirrorAuth>,
}

/// Which mirror list a document is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MirrorListKind {
    /// Signed by the publisher: only `mirror` entries.
    Signed,
    /// Kept by an administrator for one publisher.
    Local,
}

pub(crate) fn parse_mirror_list(text: &str, kind: MirrorListKind) -> Result<MirrorList> {
    let doc = document(text)?;
    schema(&doc, super::Kind::MirrorList)?;
    let mut list = MirrorList {
        mirrors: Vec::new(),
        exclude: Vec::new(),
        signed_mirrors: true,
        regions: Vec::new(),
        auth: None,
    };
    let mut signed_setting = false;
    for node in doc.nodes() {
        let name = node.name().value();
        let local = kind == MirrorListKind::Local;
        match name {
            "schema-version" => {}
            "mirror" => {
                let fields = Fields::read(node, 1, &["region"], false)?;
                let region = fields.string("region")?;
                if let Some(region) = &region {
                    check_region(region)?;
                }
                list.mirrors.push(ListedMirror {
                    url: fields.string_arg(0)?,
                    region,
                });
            }
            "exclude" if local => list
                .exclude
                .push(Fields::read(node, 1, &[], false)?.string_arg(0)?),
            "region" if local => {
                let region = Fields::read(node, 1, &[], false)?.string_arg(0)?;
                check_region(&region)?;
                ensure!(!list.regions.contains(&region), "duplicate region {region}");
                list.regions.push(region);
            }
            "signed-mirrors" if local => {
                ensure!(!signed_setting, "duplicate signed-mirrors node");
                signed_setting = true;
                let fields = Fields::read(node, 1, &[], false)?;
                list.signed_mirrors = fields.args[0]
                    .as_bool()
                    .context("signed-mirrors must be #true or #false")?;
            }
            "auth" if local => {
                ensure!(list.auth.is_none(), "duplicate auth block in mirror list");
                list.auth = Some(parse_auth(node)?);
            }
            _ => anyhow::bail!("unknown mirror-list node {name}"),
        }
    }
    ensure!(
        list.mirrors.len() <= MAX_MIRRORS && list.exclude.len() <= MAX_MIRRORS,
        "a mirror list holds at most {MAX_MIRRORS} mirrors and {MAX_MIRRORS} exclusions"
    );
    ensure!(
        list.regions.len() <= MAX_REGIONS,
        "a mirror list prefers at most {MAX_REGIONS} regions"
    );
    ensure!(
        !list.signed_mirrors || !list.auth.as_ref().is_some_and(MirrorAuth::has_credentials),
        "mirror auth credentials require signed-mirrors #false so secrets are never sent to signed public mirrors"
    );
    Ok(list)
}

fn parse_auth(node: &KdlNode) -> Result<MirrorAuth> {
    Fields::read(node, 0, &[], true)?;
    let mut auth = MirrorAuth::default();
    let set_path = |slot: &mut Option<PathBuf>, child: &KdlNode, name: &str| -> Result<()> {
        ensure!(slot.is_none(), "duplicate mirror auth {name} setting");
        let raw = Fields::read(child, 1, &[], false)?.string_arg(0)?;
        let path = PathBuf::from(&raw);
        ensure!(
            path.is_absolute(),
            "mirror auth {name} path {raw:?} must be absolute"
        );
        *slot = Some(path);
        Ok(())
    };
    for child in node.children().into_iter().flat_map(KdlDocument::nodes) {
        match child.name().value() {
            "ca-cert" => set_path(&mut auth.ca_cert, child, "ca-cert")?,
            "client-cert" => set_path(&mut auth.client_cert, child, "client-cert")?,
            "client-key" => set_path(&mut auth.client_key, child, "client-key")?,
            "bearer-token-file" => {
                set_path(&mut auth.bearer_token_file, child, "bearer-token-file")?
            }
            other => bail!("unknown mirror auth setting {other}"),
        }
    }
    ensure!(
        !auth.is_empty(),
        "mirror auth block must specify at least one setting"
    );
    auth.validate()?;
    Ok(auth)
}

fn check_region(region: &str) -> Result<()> {
    ensure!(
        !region.is_empty()
            && region.len() <= 32
            && region
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
        "a region is 1 to 32 ASCII letters, digits, or hyphens"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_lists_accept_policy_and_signed_lists_only_mirrors() -> Result<()> {
        let local = parse_mirror_list(
            r#"schema-version 1 kind="mirror-list"
mirror "https://lan.example/canopa/"
exclude "https://slow.example/canopa/"
region "eu"
signed-mirrors #false
"#,
            MirrorListKind::Local,
        )?;
        assert_eq!(local.mirrors[0].url, "https://lan.example/canopa/");
        assert_eq!(local.exclude, ["https://slow.example/canopa/"]);
        assert_eq!(local.regions, ["eu"]);
        assert!(!local.signed_mirrors);

        let signed = parse_mirror_list(
            r#"schema-version 1 kind="mirror-list"
mirror "https://a.example/" region="eu"
mirror "https://b.example/"
"#,
            MirrorListKind::Signed,
        )?;
        assert_eq!(signed.mirrors[0].region.as_deref(), Some("eu"));
        assert!(signed.signed_mirrors);
        for node in [
            "exclude \"https://a.example/\"",
            "region \"eu\"",
            "signed-mirrors #false",
            "signed-mirrors #false\nauth { bearer-token-file \"/etc/cps/token\"; }",
        ] {
            let text = format!("schema-version 1 kind=\"mirror-list\"\n{node}\n");
            assert!(parse_mirror_list(&text, MirrorListKind::Signed).is_err());
            assert!(parse_mirror_list(&text, MirrorListKind::Local).is_ok());
        }

        // Credential auth without signed-mirrors #false is rejected, while CA-only
        // auth carries no secret and keeps signed failover available.
        assert!(
            parse_mirror_list(
                "schema-version 1 kind=\"mirror-list\"\nauth { bearer-token-file \"/etc/cps/token\"; }\n",
                MirrorListKind::Local,
            )
            .is_err()
        );
        let ca_only = parse_mirror_list(
            "schema-version 1 kind=\"mirror-list\"\nauth { ca-cert \"/etc/cps/ca.pem\"; }\n",
            MirrorListKind::Local,
        )?;
        assert!(ca_only.signed_mirrors);
        assert!(ca_only.auth.is_some());

        let authed = parse_mirror_list(
            r#"schema-version 1 kind="mirror-list"
mirror "https://private.example/canopa/"
signed-mirrors #false
auth {
    ca-cert "/etc/cps/pki/ca.pem"
    client-cert "/etc/cps/pki/client.crt"
    client-key "/etc/cps/pki/client.key"
    bearer-token-file "/etc/cps/pki/token"
}
"#,
            MirrorListKind::Local,
        )?;
        let auth = authed.auth.expect("parsed auth");
        assert_eq!(auth.ca_cert, Some(PathBuf::from("/etc/cps/pki/ca.pem")));
        assert_eq!(
            auth.client_cert,
            Some(PathBuf::from("/etc/cps/pki/client.crt"))
        );
        assert_eq!(
            auth.client_key,
            Some(PathBuf::from("/etc/cps/pki/client.key"))
        );
        assert_eq!(
            auth.bearer_token_file,
            Some(PathBuf::from("/etc/cps/pki/token"))
        );

        // Relative paths and unpaired client-cert/client-key are rejected.
        for bad in [
            "signed-mirrors #false\nauth { ca-cert \"relative.pem\"; }",
            "signed-mirrors #false\nauth { client-cert \"/etc/cps/c.pem\"; }",
            "signed-mirrors #false\nauth { }",
        ] {
            let text = format!("schema-version 1 kind=\"mirror-list\"\n{bad}\n");
            assert!(
                parse_mirror_list(&text, MirrorListKind::Local).is_err(),
                "{bad}"
            );
        }
        assert!(
            parse_mirror_list(
                "schema-version 1 kind=\"mirror-list\"\nmirror \"https://a/\" region=\"a b\"\n",
                MirrorListKind::Signed
            )
            .is_err()
        );
        Ok(())
    }
}

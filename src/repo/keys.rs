//! Signing keys, threshold-signed envelopes, and the publisher trust root.
//!
//! Catalog roots and trust roots share one envelope: canonical JSON holding a
//! base64 payload and signatures sorted by key ID. Each kind of document signs
//! under its own domain prefix, so a signature for one kind never verifies as
//! another. Build attestations use DSSE, the in-toto envelope, decoded just as
//! strictly. Every envelope checks its signatures with [`verify_signatures`].

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::signature::{
    ED25519, Ed25519KeyPair, KeyPair, ML_DSA_65, PqdsaKeyPair, UnparsedPublicKey,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::model::{digest, validate_digest};

pub(crate) mod signer;
pub(crate) mod trust;
use signer::{CommandSigner, KeySpec, SignRequest};

pub(crate) const ED25519_PUBLIC_KEY_LEN: usize = 32;
pub(crate) const ED25519_SIGNATURE_LEN: usize = 64;
pub(crate) const ML_DSA_65_PUBLIC_KEY_LEN: usize = 1952;
pub(crate) const ML_DSA_65_SIGNATURE_LEN: usize = 3309;

/// SubjectPublicKeyInfo DER prefix for Ed25519 (OID 1.3.101.112).
pub(crate) const ED25519_SPKI_PREFIX: &[u8] = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00";
/// SubjectPublicKeyInfo DER prefix for ML-DSA-65 (OID 2.16.840.1.101.3.4.3.18).
pub(crate) const ML_DSA_65_SPKI_PREFIX: &[u8] =
    b"\x30\x82\x07\xb2\x30\x0b\x06\x09\x60\x86\x48\x01\x65\x03\x04\x03\x12\x03\x82\x07\xa1\x00";

/// Signature algorithms supported for CPS trust roots, catalogs, and build
/// attestations.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Algorithm {
    Ed25519,
    MlDsa65,
}

impl Algorithm {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Ed25519 => "ed25519",
            Self::MlDsa65 => "ml-dsa-65",
        }
    }

    pub(crate) const fn signature_len(self) -> usize {
        match self {
            Self::Ed25519 => ED25519_SIGNATURE_LEN,
            Self::MlDsa65 => ML_DSA_65_SIGNATURE_LEN,
        }
    }
}

/// Whether `len` is the raw byte length of a supported CPS signature.
pub(crate) const fn is_valid_signature_len(len: usize) -> bool {
    matches!(len, ED25519_SIGNATURE_LEN | ML_DSA_65_SIGNATURE_LEN)
}

/// A CPS signing public key (Ed25519 or ML-DSA-65).
///
/// Serializes as lowercase hexadecimal of the raw public key bytes: 64 digits
/// for Ed25519 and 3904 digits for ML-DSA-65. Ordering compares the raw bytes
/// lexicographically, which matches lowercase hexadecimal string order.
#[derive(Clone, Eq, PartialEq)]
pub(crate) enum PublicKey {
    Ed25519([u8; ED25519_PUBLIC_KEY_LEN]),
    MlDsa65(Box<[u8; ML_DSA_65_PUBLIC_KEY_LEN]>),
}

impl PublicKey {
    pub(crate) fn from_raw(bytes: &[u8]) -> Result<Self> {
        match bytes.len() {
            ED25519_PUBLIC_KEY_LEN => Ok(Self::Ed25519(
                bytes.try_into().expect("Ed25519 public key length"),
            )),
            ML_DSA_65_PUBLIC_KEY_LEN => Ok(Self::MlDsa65(Box::new(
                bytes.try_into().expect("ML-DSA-65 public key length"),
            ))),
            _ => bail!("expected an Ed25519 (32-byte) or ML-DSA-65 (1952-byte) raw public key"),
        }
    }

    pub(crate) const fn algorithm(&self) -> Algorithm {
        match self {
            Self::Ed25519(_) => Algorithm::Ed25519,
            Self::MlDsa65(_) => Algorithm::MlDsa65,
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Ed25519(bytes) => bytes,
            Self::MlDsa65(bytes) => bytes.as_slice(),
        }
    }

    /// The key ID: the SHA-256 of the raw public key bytes.
    pub(crate) fn key_id(&self) -> String {
        digest(self.as_bytes())
    }

    /// SubjectPublicKeyInfo DER encoding for this public key.
    #[cfg(test)]
    pub(crate) fn spki_der(&self) -> Vec<u8> {
        let prefix = match self {
            Self::Ed25519(_) => ED25519_SPKI_PREFIX,
            Self::MlDsa65(_) => ML_DSA_65_SPKI_PREFIX,
        };
        [prefix, self.as_bytes()].concat()
    }

    pub(crate) fn verify(&self, message: &[u8], signature: &[u8]) -> Result<()> {
        let expected = self.algorithm().signature_len();
        ensure!(
            signature.len() == expected,
            "invalid {} signature length",
            self.algorithm().name()
        );
        match self {
            Self::Ed25519(bytes) => UnparsedPublicKey::new(&ED25519, bytes)
                .verify(message, signature)
                .map_err(|_| anyhow::anyhow!("signature verification failed")),
            Self::MlDsa65(bytes) => UnparsedPublicKey::new(&ML_DSA_65, bytes.as_slice())
                .verify(message, signature)
                .map_err(|_| anyhow::anyhow!("signature verification failed")),
        }
    }
}

impl Ord for PublicKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_bytes().cmp(other.as_bytes())
    }
}

impl PartialOrd for PublicKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PublicKey({}:{})",
            self.algorithm().name(),
            self.key_id()
        )
    }
}

impl Serialize for PublicKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hex::encode(self.as_bytes()))
    }
}

impl<'de> Deserialize<'de> for PublicKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text.bytes().any(|byte| byte.is_ascii_uppercase()) {
            return Err(serde::de::Error::custom("invalid public key encoding"));
        }
        match text.len() {
            len if len == 2 * ED25519_PUBLIC_KEY_LEN => {
                let mut key = [0; ED25519_PUBLIC_KEY_LEN];
                hex::decode_to_slice(&text, &mut key).map_err(serde::de::Error::custom)?;
                Ok(Self::Ed25519(key))
            }
            len if len == 2 * ML_DSA_65_PUBLIC_KEY_LEN => {
                let mut key = Box::new([0; ML_DSA_65_PUBLIC_KEY_LEN]);
                hex::decode_to_slice(&text, key.as_mut_slice())
                    .map_err(serde::de::Error::custom)?;
                Ok(Self::MlDsa65(key))
            }
            _ => Err(serde::de::Error::custom("invalid public key length")),
        }
    }
}

/// What a signature is for. External signers receive it as `CPS_SIGNER_CONTEXT`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Purpose {
    Catalog,
    TrustRoot,
    Attestation,
}

impl Purpose {
    fn context(self) -> &'static str {
        match self {
            Self::Catalog => "catalog",
            Self::TrustRoot => "trust-root",
            Self::Attestation => "attestation",
        }
    }
}

/// A CPS signing key (Ed25519 or ML-DSA-65), held in a local file or by an
/// external signer.
pub(crate) struct SigningKey {
    public: PublicKey,
    backend: Backend,
}

enum Backend {
    Ed25519(Ed25519KeyPair),
    MlDsa65(PqdsaKeyPair),
    Command(CommandSigner),
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningKey")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

impl From<Ed25519KeyPair> for SigningKey {
    fn from(key: Ed25519KeyPair) -> Self {
        let public = PublicKey::Ed25519(
            key.public_key()
                .as_ref()
                .try_into()
                .expect("Ed25519 public key length"),
        );
        Self {
            public,
            backend: Backend::Ed25519(key),
        }
    }
}

impl From<PqdsaKeyPair> for SigningKey {
    fn from(key: PqdsaKeyPair) -> Self {
        let public = PublicKey::MlDsa65(Box::new(
            key.public_key()
                .as_ref()
                .try_into()
                .expect("ML-DSA-65 public key length"),
        ));
        Self {
            public,
            backend: Backend::MlDsa65(key),
        }
    }
}

impl SigningKey {
    /// Load `PATH`, `file:PATH`, or `command:DESCRIPTOR`.
    pub(crate) fn open(spec: &Path) -> Result<Self> {
        match KeySpec::parse(spec) {
            KeySpec::File(path) => super::read_signing_key(&path),
            KeySpec::Command(descriptor) => {
                let signer = CommandSigner::open(&descriptor)?;
                let public = signer::cps_public_key(&signer.public_key()?).with_context(|| {
                    format!("reading the public key for {}", descriptor.display())
                })?;
                Ok(Self {
                    public,
                    backend: Backend::Command(signer),
                })
            }
        }
    }

    pub(crate) fn public_key(&self) -> &PublicKey {
        &self.public
    }

    /// The key ID: the SHA-256 of the raw public key bytes.
    pub(crate) fn key_id(&self) -> String {
        self.public.key_id()
    }

    /// Sign with the key. An external signature is checked before it is returned.
    pub(crate) fn sign(&self, purpose: Purpose, message: &[u8]) -> Result<Vec<u8>> {
        match &self.backend {
            Backend::Ed25519(key) => Ok(key.sign(message).as_ref().to_vec()),
            Backend::MlDsa65(key) => {
                let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
                let len = key
                    .sign(message, &mut signature)
                    .map_err(|_| anyhow::anyhow!("ML-DSA-65 signing failed"))?;
                ensure!(
                    len == ML_DSA_65_SIGNATURE_LEN,
                    "unexpected ML-DSA-65 signature length {len}"
                );
                Ok(signature)
            }
            Backend::Command(signer) => {
                let key_id = self.key_id();
                let algorithm = self.public.algorithm();
                let signature = signer.run(
                    &SignRequest {
                        context: purpose.context(),
                        key_id: &key_id,
                        algorithm: algorithm.name(),
                    },
                    message,
                )?;
                ensure!(
                    signature.len() == algorithm.signature_len(),
                    "external signer returned an invalid {} signature length",
                    algorithm.name()
                );
                self.public.verify(message, &signature).map_err(|_| {
                    anyhow::anyhow!(
                        "external signer returned a signature that does not verify with its declared public key"
                    )
                })?;
                Ok(signature)
            }
        }
    }
}

/// One or more signing key specifications: `PATH`, `file:PATH`, or
/// `command:DESCRIPTOR`.
pub(crate) trait KeySpecs {
    fn key_specs(&self) -> Vec<&Path>;
}

impl KeySpecs for Path {
    fn key_specs(&self) -> Vec<&Path> {
        vec![self]
    }
}

impl KeySpecs for PathBuf {
    fn key_specs(&self) -> Vec<&Path> {
        vec![self]
    }
}

impl KeySpecs for [PathBuf] {
    fn key_specs(&self) -> Vec<&Path> {
        self.iter().map(PathBuf::as_path).collect()
    }
}

impl KeySpecs for Vec<PathBuf> {
    fn key_specs(&self) -> Vec<&Path> {
        self.as_slice().key_specs()
    }
}

impl<const N: usize> KeySpecs for [PathBuf; N] {
    fn key_specs(&self) -> Vec<&Path> {
        self.as_slice().key_specs()
    }
}

/// Distinct signing keys that sign one document together.
#[derive(Debug)]
pub(crate) struct Signers(Vec<SigningKey>);

impl Signers {
    pub(crate) fn open(specs: &(impl KeySpecs + ?Sized)) -> Result<Self> {
        let specs = specs.key_specs();
        ensure!(!specs.is_empty(), "at least one signing key is required");
        ensure!(
            specs.len() <= 2 * MAX_SIGNATURES,
            "at most {} signing keys are supported",
            2 * MAX_SIGNATURES
        );
        let mut keys: Vec<SigningKey> = Vec::with_capacity(specs.len());
        for spec in specs {
            let key = SigningKey::open(spec)?;
            ensure!(
                keys.iter().all(|other| other.public != key.public),
                "signing key {} is given more than once",
                spec.display()
            );
            keys.push(key);
        }
        Ok(Self(keys))
    }

    pub(crate) fn public_keys(&self) -> BTreeSet<PublicKey> {
        self.0.iter().map(|key| key.public.clone()).collect()
    }

    /// Sign a payload with every key.
    pub(crate) fn sign(&self, domain: &Domain, payload: &[u8]) -> Result<Vec<EnvelopeSignature>> {
        let message = domain.message(payload);
        self.0
            .iter()
            .map(|key| {
                Ok(EnvelopeSignature::new(
                    key.public_key(),
                    &key.sign(domain.purpose, &message)?,
                ))
            })
            .collect()
    }
}

#[cfg(test)]
impl From<Vec<SigningKey>> for Signers {
    fn from(keys: Vec<SigningKey>) -> Self {
        Self(keys)
    }
}

/// The most signatures a catalog envelope may carry, and the most keys
/// in one trust root role.
pub(crate) const MAX_SIGNATURES: usize = 16;

/// What an envelope's signatures cover, and how many it may carry.
pub(crate) struct Domain {
    prefix: &'static [u8],
    pub(crate) what: &'static str,
    purpose: Purpose,
    max_signatures: usize,
}

pub(crate) const CATALOG: Domain = Domain {
    prefix: b"cps signed catalog root v1\n",
    what: "catalog",
    purpose: Purpose::Catalog,
    max_signatures: MAX_SIGNATURES,
};

/// A trust root rotation may carry the old and the new root keys' signatures.
pub(crate) const TRUST_ROOT: Domain = Domain {
    prefix: b"cps publisher trust root v1\n",
    what: "trust root",
    purpose: Purpose::TrustRoot,
    max_signatures: 2 * MAX_SIGNATURES,
};

impl Domain {
    pub(crate) fn message(&self, payload: &[u8]) -> Vec<u8> {
        let mut message = self.prefix.to_vec();
        message.extend_from_slice(payload);
        message
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Envelope {
    signed: String,
    signatures: Vec<EnvelopeSignature>,
}

/// One signature: the SHA-256 of the raw public key and the lowercase
/// hexadecimal signature.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EnvelopeSignature {
    keyid: String,
    sig: String,
}

impl EnvelopeSignature {
    fn new(key: &PublicKey, signature: &[u8]) -> Self {
        debug_assert_eq!(signature.len(), key.algorithm().signature_len());
        Self {
            keyid: key.key_id(),
            sig: hex::encode(signature),
        }
    }

    pub(crate) fn key_id(&self) -> &str {
        &self.keyid
    }

    fn validate(&self, domain: &Domain) -> Result<()> {
        validate_digest(&self.keyid)
            .with_context(|| format!("invalid {} signature key ID", domain.what))?;
        ensure!(
            self.sig.len().is_multiple_of(2)
                && is_valid_signature_len(self.sig.len() / 2)
                && self
                    .sig
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
            "invalid {} signature encoding",
            domain.what
        );
        Ok(())
    }

    fn bytes(&self) -> Result<Vec<u8>> {
        Ok(hex::decode(&self.sig)?)
    }

    /// Decode a detached signature file in its one accepted byte form.
    pub(crate) fn decode(domain: &Domain, bytes: &[u8]) -> Result<Self> {
        let signature: Self = serde_json::from_slice(bytes)
            .with_context(|| format!("invalid detached {} signature", domain.what))?;
        ensure!(
            serde_json::to_vec(&signature)? == bytes,
            "detached {} signature is not canonical",
            domain.what
        );
        signature.validate(domain)?;
        Ok(signature)
    }
}

impl Envelope {
    /// Assemble an envelope from a payload and its signatures.
    pub(crate) fn new(
        domain: &Domain,
        payload: &[u8],
        mut signatures: Vec<EnvelopeSignature>,
    ) -> Result<Self> {
        signatures.sort_by(|a, b| a.keyid.cmp(&b.keyid));
        let envelope = Self {
            signed: STANDARD.encode(payload),
            signatures,
        };
        envelope.validate(domain)?;
        Ok(envelope)
    }

    /// Decode an envelope in its only accepted byte form.
    pub(crate) fn decode(domain: &Domain, bytes: &[u8]) -> Result<Self> {
        let envelope: Self = serde_json::from_slice(bytes)
            .with_context(|| format!("invalid {} envelope", domain.what))?;
        // One document has one byte encoding, so its SHA-256 identity cannot
        // be changed without the signers: no whitespace, escapes, or hex case.
        ensure!(
            serde_json::to_vec(&envelope)? == bytes,
            "{} envelope is not canonical",
            domain.what
        );
        envelope.validate(domain)?;
        Ok(envelope)
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    /// Check the encoding and return the signed payload bytes.
    pub(crate) fn validate(&self, domain: &Domain) -> Result<Vec<u8>> {
        let payload = STANDARD
            .decode(&self.signed)
            .with_context(|| format!("invalid {} envelope payload", domain.what))?;
        ensure!(
            STANDARD.encode(&payload) == self.signed,
            "{} envelope payload is not canonical",
            domain.what
        );
        ensure!(
            (1..=domain.max_signatures).contains(&self.signatures.len()),
            "{} envelope requires 1 to {} signatures",
            domain.what,
            domain.max_signatures
        );
        for pair in self.signatures.windows(2) {
            ensure!(
                pair[0].keyid < pair[1].keyid,
                "{} envelope signatures must be sorted by unique key ID",
                domain.what
            );
        }
        for signature in &self.signatures {
            signature.validate(domain)?;
        }
        Ok(payload)
    }

    pub(crate) fn signatures(&self) -> &[EnvelopeSignature] {
        &self.signatures
    }

    /// Verify every signature with an authorized key and return the signers.
    /// A signature by any other key, or one that fails, rejects the envelope.
    pub(crate) fn verify(
        &self,
        domain: &Domain,
        authorized: &BTreeSet<PublicKey>,
    ) -> Result<BTreeSet<PublicKey>> {
        self.verify_with(domain, authorized, OtherSigners::Reject)
    }

    /// Verify the signatures by authorized keys and ignore any other key ID.
    pub(crate) fn verify_known(
        &self,
        domain: &Domain,
        authorized: &BTreeSet<PublicKey>,
    ) -> Result<BTreeSet<PublicKey>> {
        self.verify_with(domain, authorized, OtherSigners::Ignore)
    }

    fn verify_with(
        &self,
        domain: &Domain,
        authorized: &BTreeSet<PublicKey>,
        others: OtherSigners,
    ) -> Result<BTreeSet<PublicKey>> {
        let message = domain.message(&self.validate(domain)?);
        let signatures = self
            .signatures
            .iter()
            .map(|signature| Ok((signature.keyid.as_str(), signature.bytes()?)))
            .collect::<Result<Vec<_>>>()?;
        verify_signatures(
            domain.what,
            &message,
            signatures.iter().map(|(id, sig)| (*id, sig.as_slice())),
            authorized,
            others,
        )
    }
}

/// Which signatures [`verify_signatures`] accepts besides authorized ones.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum OtherSigners {
    /// A signature by any other key rejects the document.
    Reject,
    /// Signatures by other keys are skipped: a build attestation may carry
    /// witnesses that this image does not trust.
    Ignore,
}

/// Verify the signatures of `message` by authorized keys and return those
/// keys. Each signature names its key by the SHA-256 of the raw public key.
/// A signature by an authorized key that does not verify rejects the document,
/// whatever the threshold, so a document never carries a bad signature by a
/// trusted key.
pub(crate) fn verify_signatures<'a>(
    what: &str,
    message: &[u8],
    signatures: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    authorized: &BTreeSet<PublicKey>,
    others: OtherSigners,
) -> Result<BTreeSet<PublicKey>> {
    let by_id: BTreeMap<String, &PublicKey> =
        authorized.iter().map(|key| (key.key_id(), key)).collect();
    let mut signers = BTreeSet::new();
    for (key_id, signature) in signatures {
        let Some(key) = by_id.get(key_id) else {
            ensure!(
                others == OtherSigners::Ignore,
                "{what} is signed by unauthorized key {key_id}"
            );
            continue;
        };
        key.verify(message, signature)
            .map_err(|_| anyhow::anyhow!("invalid {what} signature by key {key_id}"))?;
        signers.insert((*key).clone());
    }
    Ok(signers)
}

/// Seal a payload with exactly the signers' signatures.
pub(crate) fn seal(domain: &Domain, payload: &[u8], signers: &Signers) -> Result<Envelope> {
    Envelope::new(domain, payload, signers.sign(domain, payload)?)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::ML_DSA_65_SIGNING;

    pub(crate) fn key() -> SigningKey {
        PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .expect("generate ML-DSA-65 key")
            .into()
    }

    pub(crate) fn ed25519_key() -> SigningKey {
        let document = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).expect("generate key");
        Ed25519KeyPair::from_pkcs8(document.as_ref())
            .expect("read generated key")
            .into()
    }

    /// The fixtures come from OpenSSL, not from the crypto library CPS links:
    /// both PKCS#8 versions of one key load, and the deterministic Ed25519
    /// signature of a catalog message is exactly OpenSSL's.
    #[test]
    fn ed25519_keys_and_signatures_match_the_golden_fixtures() -> Result<()> {
        let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
        let public = crate::repo::read_key(&golden.join("ed25519-public.der"))?;
        assert_eq!(public.algorithm(), Algorithm::Ed25519);
        let expected: [u8; 64] = hex::decode(
            std::fs::read_to_string(golden.join("ed25519-catalog-signature.hex"))?.trim(),
        )?
        .try_into()
        .expect("a 64-byte signature");
        let message = CATALOG.message(br#"{"golden":true}"#);
        for name in ["ed25519-pkcs8-v1.der", "ed25519-pkcs8-v2.der"] {
            let key = crate::repo::read_signing_key(&golden.join(name))
                .with_context(|| name.to_owned())?;
            assert_eq!(key.public_key(), &public, "{name}");
            assert_eq!(
                key.sign(Purpose::Catalog, &message)?.as_slice(),
                &expected,
                "{name}"
            );
        }
        // Trailing bytes, a public key that does not match the seed, and keys
        // generated by CPS itself.
        let v1 = std::fs::read(golden.join("ed25519-pkcs8-v1.der"))?;
        let mut v2 = std::fs::read(golden.join("ed25519-pkcs8-v2.der"))?;
        assert!(crate::repo::parse_signing_key(&[v1.as_slice(), &[0]].concat()).is_err());
        *v2.last_mut().expect("a key") ^= 1;
        assert!(crate::repo::parse_signing_key(&v2).is_err());
        assert_eq!(
            crate::repo::parse_signing_key(&crate::repo::generate_signing_key()?)?
                .public_key()
                .algorithm(),
            Algorithm::MlDsa65
        );
        assert_eq!(
            crate::repo::parse_signing_key(&crate::repo::generate_ed25519_signing_key()?)?
                .public_key()
                .algorithm(),
            Algorithm::Ed25519
        );

        let id = public.key_id();
        let signers = verify_signatures(
            "golden",
            &message,
            [(id.as_str(), expected.as_slice())],
            &BTreeSet::from([public.clone()]),
            OtherSigners::Reject,
        )?;
        assert_eq!(signers, BTreeSet::from([public.clone()]));
        let mut forged = expected;
        forged[0] ^= 1;
        assert!(
            verify_signatures(
                "golden",
                &message,
                [(id.as_str(), forged.as_slice())],
                &BTreeSet::from([public]),
                OtherSigners::Reject,
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn ml_dsa_65_keys_signatures_and_openssl_interoperate() -> Result<()> {
        let document = crate::repo::generate_signing_key()?;
        let key = crate::repo::parse_signing_key(&document)?;
        assert_eq!(key.public_key().algorithm(), Algorithm::MlDsa65);
        assert_eq!(key.public_key().as_bytes().len(), ML_DSA_65_PUBLIC_KEY_LEN);
        let spki = key.public_key().spki_der();
        assert_eq!(crate::repo::parse_public_key(&spki)?, *key.public_key());
        assert_eq!(signer::cps_public_key(&spki)?, *key.public_key());
        assert_eq!(
            signer::cps_public_key(hex::encode(key.public_key().as_bytes()).as_bytes())?,
            *key.public_key()
        );
        let pem = format!(
            "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
            STANDARD.encode(&spki)
        );
        assert_eq!(signer::cps_public_key(pem.as_bytes())?, *key.public_key());

        // Trailing bytes and wrong key sizes are rejected.
        assert!(crate::repo::parse_signing_key(&[document.as_slice(), &[0]].concat()).is_err());
        assert!(crate::repo::parse_public_key(&[spki.as_slice(), &[0]].concat()).is_err());
        assert!(PublicKey::from_raw(&[0; 33]).is_err());

        // Signing and verification round-trip, and cross-algorithm mismatches fail.
        let message = CATALOG.message(br#"{"pqc":true}"#);
        let signature = key.sign(Purpose::Catalog, &message)?;
        assert_eq!(signature.len(), ML_DSA_65_SIGNATURE_LEN);
        let id = key.key_id();
        let verified = verify_signatures(
            "pqc",
            &message,
            [(id.as_str(), signature.as_slice())],
            &BTreeSet::from([key.public_key().clone()]),
            OtherSigners::Reject,
        )?;
        assert_eq!(verified, BTreeSet::from([key.public_key().clone()]));
        let mut forged = signature.clone();
        forged[0] ^= 1;
        assert!(key.public_key().verify(&message, &forged).is_err());
        assert!(key.public_key().verify(&message, &[0; 64]).is_err());
        let ed = ed25519_key();
        assert!(ed.public_key().verify(&message, &signature).is_err());

        // When OpenSSL supports ML-DSA-65, check bidirectional key and signature
        // interoperability (OpenSSL's PKCS#8 "both" encoding + SPKI DER + pkeyutl).
        let supports_mldsa = std::process::Command::new("openssl")
            .args(["list", "-public-key-algorithms"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .is_some_and(|out| String::from_utf8_lossy(&out.stdout).contains("ML-DSA-65"));
        if !supports_mldsa {
            eprintln!("skipping OpenSSL ML-DSA-65 interop: OpenSSL lacks ML-DSA-65");
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let ossl_priv = dir.path().join("ossl.der");
        let ossl_pub = dir.path().join("ossl-pub.der");
        let msg_path = dir.path().join("msg");
        let ossl_sig = dir.path().join("ossl.sig");
        std::fs::write(&msg_path, &message)?;
        assert!(
            std::process::Command::new("openssl")
                .args([
                    "genpkey",
                    "-algorithm",
                    "ML-DSA-65",
                    "-outform",
                    "DER",
                    "-out"
                ])
                .arg(&ossl_priv)
                .status()?
                .success()
        );
        assert!(
            std::process::Command::new("openssl")
                .args(["pkey", "-inform", "DER", "-in"])
                .arg(&ossl_priv)
                .args(["-pubout", "-outform", "DER", "-out"])
                .arg(&ossl_pub)
                .status()?
                .success()
        );
        assert!(
            std::process::Command::new("openssl")
                .args(["pkeyutl", "-sign", "-rawin", "-inkey"])
                .arg(&ossl_priv)
                .args(["-keyform", "DER", "-in"])
                .arg(&msg_path)
                .args(["-out"])
                .arg(&ossl_sig)
                .status()?
                .success()
        );
        let loaded_priv = crate::repo::read_signing_key(&ossl_priv)?;
        let loaded_pub = crate::repo::read_key(&ossl_pub)?;
        assert_eq!(loaded_priv.public_key(), &loaded_pub);
        loaded_pub.verify(&message, &std::fs::read(&ossl_sig)?)?;

        // OpenSSL also verifies CPS's generated key and signature.
        let cps_pub = dir.path().join("cps-pub.der");
        let cps_sig = dir.path().join("cps.sig");
        std::fs::write(&cps_pub, &spki)?;
        std::fs::write(&cps_sig, &signature)?;
        assert!(
            std::process::Command::new("openssl")
                .args(["pkeyutl", "-verify", "-rawin", "-pubin", "-inkey"])
                .arg(&cps_pub)
                .args(["-keyform", "DER", "-in"])
                .arg(&msg_path)
                .args(["-sigfile"])
                .arg(&cps_sig)
                .status()?
                .success()
        );
        Ok(())
    }

    #[test]
    fn external_signers_learn_what_they_sign() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if std::process::Command::new("openssl")
            .arg("version")
            .output()
            .is_err()
        {
            eprintln!("skipping: openssl is unavailable");
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let document = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let private = dir.path().join("builder.der");
        std::fs::write(&private, document.as_ref())?;
        let local = SigningKey::from(Ed25519KeyPair::from_pkcs8(document.as_ref()).unwrap());
        std::fs::write(
            dir.path().join("builder.pub"),
            hex::encode(local.public.as_bytes()),
        )?;
        let script = dir.path().join("sign.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nset -eu\n[ \"$CPS_SIGNER_CONTEXT\" = attestation ] && [ \"$CPS_SIGNER_ALGORITHM\" = ed25519 ] && [ \"$CPS_SIGNER_KEY_ID\" = {} ] || exit 3\nmessage=$(mktemp)\ntrap 'rm -f \"$message\"' EXIT\ncat > \"$message\"\nopenssl pkeyutl -sign -rawin -inkey {} -keyform DER -in \"$message\"\n",
                local.key_id(),
                private.display()
            ),
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let descriptor = dir.path().join("builder.signer.kdl");
        std::fs::write(
            &descriptor,
            format!(
                "schema-version 1 kind=\"signer\"\ncommand \"{}\"\npublic-key \"builder.pub\"\ntimeout-seconds 5\n",
                script.display()
            ),
        )?;
        let external = SigningKey::open(Path::new(&format!("command:{}", descriptor.display())))?;
        assert_eq!(external.public_key(), local.public_key());
        assert_eq!(
            external.sign(Purpose::Attestation, b"statement")?,
            local.sign(Purpose::Attestation, b"statement")?
        );
        // The helper refuses other contexts, and the failure is reported.
        assert!(external.sign(Purpose::Catalog, b"statement").is_err());
        assert!(external.sign(Purpose::TrustRoot, b"statement").is_err());
        Ok(())
    }

    #[test]
    fn ml_dsa_65_external_signer_signs_and_verifies() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let supports_mldsa = std::process::Command::new("openssl")
            .args(["list", "-public-key-algorithms"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .is_some_and(|out| String::from_utf8_lossy(&out.stdout).contains("ML-DSA-65"));
        if !supports_mldsa {
            eprintln!("skipping: openssl lacks ML-DSA-65");
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let private = dir.path().join("pqc.der");
        let public = dir.path().join("pqc.pub");
        assert!(
            std::process::Command::new("openssl")
                .args([
                    "genpkey",
                    "-algorithm",
                    "ML-DSA-65",
                    "-outform",
                    "DER",
                    "-out"
                ])
                .arg(&private)
                .status()?
                .success()
        );
        assert!(
            std::process::Command::new("openssl")
                .args(["pkey", "-inform", "DER", "-in"])
                .arg(&private)
                .args(["-pubout", "-outform", "DER", "-out"])
                .arg(&public)
                .status()?
                .success()
        );
        let local = crate::repo::read_signing_key(&private)?;
        let script = dir.path().join("sign.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nset -eu\n[ \"$CPS_SIGNER_CONTEXT\" = catalog ] && [ \"$CPS_SIGNER_ALGORITHM\" = ml-dsa-65 ] && [ \"$CPS_SIGNER_KEY_ID\" = {} ] || exit 3\nmessage=$(mktemp)\ntrap 'rm -f \"$message\"' EXIT\ncat > \"$message\"\nopenssl pkeyutl -sign -rawin -inkey {} -keyform DER -in \"$message\"\n",
                local.key_id(),
                private.display()
            ),
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let descriptor = dir.path().join("pqc.signer.kdl");
        std::fs::write(
            &descriptor,
            format!(
                "schema-version 1 kind=\"signer\"\ncommand \"{}\"\npublic-key \"pqc.pub\"\ntimeout-seconds 5\n",
                script.display()
            ),
        )?;
        let external = SigningKey::open(Path::new(&format!("command:{}", descriptor.display())))?;
        assert_eq!(external.public_key(), local.public_key());
        let sig = external.sign(Purpose::Catalog, b"catalog root")?;
        assert_eq!(sig.len(), ML_DSA_65_SIGNATURE_LEN);
        local.public_key().verify(b"catalog root", &sig)?;
        Ok(())
    }

    #[test]
    fn envelopes_have_one_byte_form_and_accept_only_authorized_signatures() -> Result<()> {
        let first = key();
        let second = ed25519_key();
        let payload = br#"{"format":1}"#;
        let signers = Signers::from(vec![key(), ed25519_key()]);
        let sealed = seal(&CATALOG, payload, &signers)?.encode()?;
        let envelope = Envelope::decode(&CATALOG, &sealed)?;
        assert_eq!(envelope.validate(&CATALOG)?, payload);
        assert_eq!(
            envelope.verify(&CATALOG, &signers.public_keys())?,
            signers.public_keys()
        );
        // A signature by a key outside the authorized set rejects the envelope.
        let partial = BTreeSet::from([signers.0[0].public_key().clone()]);
        assert!(envelope.verify(&CATALOG, &partial).is_err());
        // Another domain's signature does not verify.
        let other = Envelope::new(&TRUST_ROOT, payload, envelope.signatures.clone())?;
        assert!(other.verify(&TRUST_ROOT, &signers.public_keys()).is_err());

        let text = String::from_utf8(sealed.clone())?;
        let sig = &envelope.signatures[0].sig;
        for variant in [
            text.replacen(':', ": ", 1),
            format!("{text}\n"),
            text.replace(sig.as_str(), &sig.to_uppercase()),
        ] {
            assert!(Envelope::decode(&CATALOG, variant.as_bytes()).is_err());
        }
        let mut unsorted = envelope.clone();
        unsorted.signatures.reverse();
        assert!(Envelope::decode(&CATALOG, &unsorted.encode()?).is_err());
        for signer in [&first, &second] {
            let detached = serde_json::to_vec(&EnvelopeSignature::new(
                signer.public_key(),
                &signer.sign(Purpose::Catalog, b"x")?,
            ))?;
            EnvelopeSignature::decode(&CATALOG, &detached)?;
        }
        assert!(Signers::open(&Vec::<PathBuf>::new()).is_err());
        Ok(())
    }
}

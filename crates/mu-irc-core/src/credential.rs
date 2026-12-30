//! A TLS client credential: a certificate chain and its private key, loaded
//! from two PEM files and checked to be a usable pair before anything presents
//! it.

use std::path::Path;

use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls;
use tokio_rustls::rustls::crypto::ring::sign::any_supported_type;
use tokio_rustls::rustls::sign::CertifiedKey;

/// A credential that cannot be used: which file (or pair of files) is at
/// fault, and why. The caller decides how to word it for its own
/// configuration surface.
#[derive(Debug, thiserror::Error)]
#[error("`{files}` {fault}")]
pub struct CredentialError {
    /// The file at fault, or "`<crt>` and `<key>`" when the fault is the pair's.
    pub files: String,
    pub fault: SlotCertFault,
}

/// Why a slot's credential cannot be used. Fixed phrases plus one io error,
/// for the same reason the transport's `CaFault` uses them: the PEM reader's own wording
/// names its internals ("section is missing its END marker"), which tells an
/// operator nothing about which file to go look at or what to put in it.
#[derive(Debug, thiserror::Error)]
pub enum SlotCertFault {
    #[error("is missing")]
    Missing,
    #[error("is not a file")]
    NotAFile,
    #[error("cannot be read: {0}")]
    Read(std::io::Error),
    #[error("is not usable PEM")]
    NotPem,
    #[error("holds no PEM certificate")]
    NoCert,
    #[error("holds no PEM private key")]
    NoKey,
    #[error("is PEM-wrapped but is not a certificate")]
    NotACertificate,
    #[error("is not a private key this build can sign with")]
    UnusableKey,
    #[error("are not a pair: their public keys differ")]
    Mismatch,
}

/// Build the credential a slot will actually present, check it holds together,
/// and return its leaf certificate in DER. Not a proxy for the real thing — it
/// IS the real thing: the same [`CertifiedKey`] the client side hands to
/// rustls. The leaf goes back to the caller so the pool can also refuse one
/// certificate filed under two accounts.
///
/// Four distinct faults, each otherwise a connect-time surprise:
///
///  - the file is missing, unreadable, or not PEM;
///  - the PEM armour is right but the DER inside is not an X.509 certificate
///    (`keys_match` parses the leaf, so base64 garbage under a `CERTIFICATE`
///    header does not get through — envelope-checking alone let it through);
///  - the key is not one this build can sign with (wrong algorithm, or
///    structurally intact but unusable);
///  - the certificate and the key are each fine but are not a PAIR, compared
///    by SubjectPublicKeyInfo.
///
/// The last one matters most: a cert and key crossed between two slots is the
/// mistake provisioning sixteen of these actually produces, both files parse,
/// and the only symptom is a refused login much later.
///
/// What is still not knowable here: whether the SERVER has this certificate's
/// fingerprint filed under this account. That is `NS CERT ADD`'s business and
/// shows up at connect as a failed login.
/// A slot's client credential, loaded and checked: the certificate chain and
/// the private key that goes with it, in the DER forms rustls' client builder
/// takes. Built once at config load (which is what refuses a pool that could
/// not authenticate) and again at connect, by the same function, so the thing
/// the operator was told is valid and the thing the handshake presents cannot
/// be two different readings of the same files.
///
/// The representation is PRIVATE and the loader is the only constructor.
/// That is what makes the transport's promise — nothing is presented that
/// the loader did not accept — a property of the type rather than a sentence
/// in a doc comment: a value of this type has a non-empty chain whose leaf
/// parsed as X.509 and a key that signs for it, because there is no other
/// way to have one. (A board caught the earlier `pub` fields, through which a
/// caller could construct an unchecked credential or empty a checked one and
/// panic [`leaf`](Self::leaf).)
#[derive(Debug)]
pub struct SlotCredential {
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}

impl Clone for SlotCredential {
    fn clone(&self) -> Self {
        SlotCredential {
            certs: self.certs.clone(),
            key: self.key.clone_key(),
        }
    }
}

impl SlotCredential {
    /// Load and check the credential at `crt`/`key`. The one constructor; see
    /// [`load_slot_credential`] for what "check" means.
    pub fn from_files(crt: &Path, key: &Path) -> Result<Self, CredentialError> {
        load_slot_credential(crt, key)
    }

    /// The certificate chain, leaf first. Non-empty by construction.
    pub fn certs(&self) -> &[CertificateDer<'static>] {
        &self.certs
    }

    /// The private key that signs for the leaf. Matched by construction.
    pub fn key(&self) -> &PrivateKeyDer<'static> {
        &self.key
    }

    /// The leaf certificate's DER — what a server fingerprints. Used by the
    /// loader to refuse one certificate filed under two slots. Cannot panic:
    /// the only constructor refuses an empty chain.
    pub fn leaf(&self) -> &[u8] {
        self.certs[0].as_ref()
    }
}

fn load_slot_credential(crt: &Path, key: &Path) -> Result<SlotCredential, CredentialError> {
    let bad = |p: &Path, fault: SlotCertFault| CredentialError {
        files: p.display().to_string(),
        fault,
    };
    let pair = |fault: SlotCertFault| CredentialError {
        files: format!("{} and {}", crt.display(), key.display()),
        fault,
    };
    // `is_file()` answers false for "absent", "is a directory" and "the
    // process may not search the directory it is in" alike, so using it here
    // would tell an operator whose credential is merely unreadable to go
    // generate a replacement for a file that is sitting right there. Only
    // NotFound is missing; every other io error is reported as itself, the way
    // the CA loader keeps its `CaFault::Read`.
    for p in [crt, key] {
        match std::fs::metadata(p) {
            Ok(m) if m.is_file() => {}
            Ok(_) => return Err(bad(p, SlotCertFault::NotAFile)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(bad(p, SlotCertFault::Missing))
            }
            Err(e) => return Err(bad(p, SlotCertFault::Read(e))),
        }
    }
    let certs = CertificateDer::pem_file_iter(crt)
        .map_err(|e| bad(crt, slot_pem_fault(e, false)))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| bad(crt, slot_pem_fault(e, false)))?;
    if certs.is_empty() {
        return Err(bad(crt, SlotCertFault::NoCert));
    }
    let key_der =
        PrivateKeyDer::from_pem_file(key).map_err(|e| bad(key, slot_pem_fault(e, true)))?;
    let signing = any_supported_type(&key_der).map_err(|_| bad(key, SlotCertFault::UnusableKey))?;
    // `keys_match` consumes a CertifiedKey; the credential handed back keeps
    // its own copy of the chain so the check and the presentation see the
    // same bytes.
    let presented = SlotCredential {
        certs: certs.clone(),
        key: key_der,
    };
    // `CertifiedKey::keys_match` (rustls 0.23) recovers the signing key's
    // SubjectPublicKeyInfo, parses the leaf with webpki, and compares the two.
    // Its error surface is small, and each variant names a DIFFERENT file to
    // go fix, so it is mapped exhaustively rather than through a catch-all
    // that would point the operator at the wrong one:
    //
    //   InvalidCertificate(_)          the leaf is not X.509       -> the cert
    //   InconsistentKeys(Unknown)      no public half to compare   -> the key
    //   InconsistentKeys(KeyMismatch)  both fine, not a pair       -> both
    //   NoCertificatesPresented        unreachable, checked above  -> the cert
    CertifiedKey::new(certs, signing)
        .keys_match()
        .map_err(|e| match e {
            rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented => {
                bad(crt, SlotCertFault::NotACertificate)
            }
            rustls::Error::InconsistentKeys(rustls::InconsistentKeys::Unknown) => {
                bad(key, SlotCertFault::UnusableKey)
            }
            // Includes InconsistentKeys(KeyMismatch). Anything else rustls
            // grows here is still a fault of the PAIR, so naming both files
            // stays correct even for a variant that does not exist yet.
            _ => pair(SlotCertFault::Mismatch),
        })
        .map(|()| presented)
}

/// Map the PEM reader's error onto a fixed phrase. `key` picks which "nothing
/// of the kind I wanted" phrase applies, because the reader reports an empty
/// file and a file holding only the OTHER half as the same
/// [`rustls_pki_types::pem::Error::NoItemsFound`].
fn slot_pem_fault(e: rustls_pki_types::pem::Error, key: bool) -> SlotCertFault {
    match e {
        rustls_pki_types::pem::Error::Io(e) => SlotCertFault::Read(e),
        rustls_pki_types::pem::Error::NoItemsFound if key => SlotCertFault::NoKey,
        rustls_pki_types::pem::Error::NoItemsFound => SlotCertFault::NoCert,
        _ => SlotCertFault::NotPem,
    }
}

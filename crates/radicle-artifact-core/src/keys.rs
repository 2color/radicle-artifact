//! The node's Endpoint Key and the endpoint id type.
//!
//! The node signs iroh traffic with its own Endpoint Key, stored in
//! `<home>/artifacts/iroh.key`. It is not the radicle DID key: on
//! Heartwood 2, `radicle-node` holds that key.
//!
//! [`EndpointId`] is the project's wire-form newtype around [`iroh_base::EndpointId`].
//! Its canonical text form — used by `Display`, `FromStr`, `Status.endpoint_id`
//! over IPC, node logs, and COB locations — is the `radiroh://<base32>` URL.
//! The host slot is RFC 4648 base32 (lowercase, no padding); the `radiroh://`
//! scheme disambiguates the encoding from iroh's own `Display`, which uses
//! a different alphabet and must never appear in user-facing output.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use multibase::Base;
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use url::Url;

use crate::Error;

/// Codec for the URL host slot: RFC 4648 base32, lowercase, no padding.
const HOST_BASE: Base = Base::Base32Lower;

/// Project endpoint identifier.
///
/// Newtype wrapper around [`iroh_base::EndpointId`] whose `Display` / `FromStr`
/// use the `radiroh://<base32>` URL form — the canonical text representation
/// across the codebase (IPC, logs, COB locations, CLI output). Convert to
/// the underlying iroh type only at the iroh-blobs API boundary via
/// [`EndpointId::into_inner`].
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EndpointId(iroh_base::EndpointId);

impl EndpointId {
    /// URL scheme of the canonical text form.
    pub const URL_SCHEME: &'static str = "radiroh";

    /// Legacy URL scheme retained only so `rad-artifact reconcile` can
    /// sweep pre-`radiroh://` locations out of COBs under our DID. Not
    /// accepted on read by [`EndpointId::from_url`].
    const LEGACY_URL_SCHEME: &'static str = "iroh";

    /// Borrow the underlying iroh endpoint id (for iroh-blobs APIs).
    pub fn as_inner(&self) -> &iroh_base::EndpointId {
        &self.0
    }

    /// Consume into the underlying iroh endpoint id.
    pub fn into_inner(self) -> iroh_base::EndpointId {
        self.0
    }

    /// Build the canonical `radiroh://<base32>` URL representation.
    pub fn to_url(&self) -> Url {
        // Infallible: scheme + base32 host always parses.
        Url::parse(&format!(
            "{}://{}",
            Self::URL_SCHEME,
            HOST_BASE.encode(self.0.as_bytes())
        ))
        .expect("radiroh:// URL with valid base32 host always parses")
    }

    /// Build the `pk:<z32>` URI that names this key in pkarr. Pkarr servers
    /// publish the endpoint's records under the z-base-32 form.
    pub fn to_pkarr_uri(&self) -> String {
        format!("pk:{}", self.0.to_z32())
    }

    /// Parse a `radiroh://<id>` URL into an endpoint id.
    ///
    /// Rejects a bare `radiroh://` (no host): the legacy form that
    /// resolved to the location author's DID is no longer read. Legacy
    /// `iroh://` URLs are rejected too — use
    /// [`EndpointId::is_legacy_endpoint_url`] to flag them for sweep.
    pub fn from_url(url: &Url) -> Result<Self, Error> {
        if url.scheme() != Self::URL_SCHEME {
            return Err(Error::Key(format!(
                "expected {}:// scheme, got '{}'",
                Self::URL_SCHEME,
                url.scheme()
            )));
        }
        match url.host_str() {
            Some(host) if !host.is_empty() => Self::from_base32(host),
            _ => Err(Error::Key(format!("URL '{url}' has no endpoint id host"))),
        }
    }

    /// `true` iff `url.scheme()` is the canonical endpoint URL scheme
    /// (`radiroh://`).
    pub fn is_endpoint_url(url: &Url) -> bool {
        url.scheme() == Self::URL_SCHEME
    }

    /// Whether `url` advertises this endpoint as a provider.
    ///
    /// `radiroh://<id>` matches only when `<id>` equals this endpoint.
    /// Other URLs (wrong scheme, bare, malformed host) never match.
    pub fn matches_url(&self, url: &Url) -> bool {
        Self::from_url(url).is_ok_and(|id| id == *self)
    }

    /// `true` iff `url.scheme()` is the pre-rename `iroh://` scheme.
    ///
    /// Used only by `rad-artifact reconcile` to sweep legacy locations
    /// out of COBs under our DID. Production read/write paths must use
    /// [`EndpointId::is_endpoint_url`].
    pub fn is_legacy_endpoint_url(url: &Url) -> bool {
        url.scheme() == Self::LEGACY_URL_SCHEME
    }

    /// Decode the base32 encoded endpoint ID.
    fn from_base32(host: &str) -> Result<Self, Error> {
        let bytes = HOST_BASE
            .decode(host)
            .map_err(|e| Error::Key(format!("invalid base32 endpoint id '{host}': {e}")))?;
        let arr: [u8; 32] = bytes.try_into().map_err(|v: Vec<u8>| {
            Error::Key(format!(
                "endpoint id must decode to 32 bytes, got {}",
                v.len()
            ))
        })?;
        let inner = iroh_base::EndpointId::from_bytes(&arr)
            .map_err(|e| Error::Key(format!("invalid endpoint id bytes: {e}")))?;
        Ok(Self(inner))
    }
}

impl From<iroh_base::EndpointId> for EndpointId {
    fn from(id: iroh_base::EndpointId) -> Self {
        Self(id)
    }
}

impl From<EndpointId> for iroh_base::EndpointId {
    fn from(id: EndpointId) -> Self {
        id.0
    }
}

impl fmt::Display for EndpointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}://{}",
            Self::URL_SCHEME,
            HOST_BASE.encode(self.0.as_bytes())
        )
    }
}

// Debug deliberately defers to Display so logs always see the URL form —
// never iroh's bare `Debug`, which renders the inner key differently.
impl fmt::Debug for EndpointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EndpointId({self})")
    }
}

impl FromStr for EndpointId {
    type Err = Error;

    /// Parse the canonical `radiroh://<base32>` URL form.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let url = Url::parse(s).map_err(|e| Error::Key(format!("invalid URL '{s}': {e}")))?;
        Self::from_url(&url)
    }
}

// Wire form is the canonical `radiroh://<base32>` URL string, matching
// `Display`/`FromStr`. Deserialization validates, so a malformed endpoint
// id fails at the protocol decode boundary rather than downstream.
impl Serialize for EndpointId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for EndpointId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(de::Error::custom)
    }
}

/// File name of the node's Endpoint Key under `<home>/artifacts/`.
const ENDPOINT_KEY_FILE: &str = "iroh.key";

/// Path to the node's Endpoint Key: `<home>/artifacts/iroh.key`.
pub fn endpoint_key_path(home: &Path) -> PathBuf {
    home.join(crate::ARTIFACTS_DIR).join(ENDPOINT_KEY_FILE)
}

/// How [`load_or_create_endpoint_key`] got the key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Created {
    /// A valid key was already on disk.
    No,
    /// No key file existed; a new key was written.
    Missing,
    /// The key file was not a valid key; a new key replaced it.
    ReplacedInvalid,
}

/// Load the node's Endpoint Key from `path`, or create one.
///
/// The Endpoint Key is the node's own iroh secret key, kept apart from
/// the radicle DID key. The file holds the raw 32 bytes. A missing or
/// invalid file gets a new key, written to a temp file with mode 0600 and
/// renamed into place, so a crash never leaves half a key.
pub fn load_or_create_endpoint_key(path: &Path) -> Result<(iroh_base::SecretKey, Created), Error> {
    let created = match read_key_file(path) {
        Ok(Some(sk)) => return Ok((sk, Created::No)),
        Ok(None) => Created::ReplacedInvalid,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Created::Missing,
        Err(e) => return Err(key_io_err(path, e)),
    };
    let sk = iroh_base::SecretKey::generate();
    write_key_file(path, &sk).map_err(|e| key_io_err(path, e))?;
    Ok((sk, created))
}

/// The [`EndpointId`] of the Endpoint Key at `path`, without creating one.
///
/// `None` when the file is missing, unreadable or not a valid key.
pub fn read_endpoint_id(path: &Path) -> Option<EndpointId> {
    read_key_file(path)
        .ok()
        .flatten()
        .map(|sk| sk.public().into())
}

/// `Ok(None)` when the file exists but does not hold exactly 32 bytes.
fn read_key_file(path: &Path) -> io::Result<Option<iroh_base::SecretKey>> {
    let bytes = fs::read(path)?;
    let arr: Result<[u8; 32], _> = bytes.try_into();
    Ok(arr.ok().map(|b| iroh_base::SecretKey::from_bytes(&b)))
}

fn write_key_file(path: &Path, sk: &iroh_base::SecretKey) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("key path has no parent directory"))?;
    fs::create_dir_all(dir)?;
    let tmp = path.with_extension("key.tmp");
    // `mode` applies only on create, so a leftover tmp file could keep
    // looser permissions. Remove it and create a fresh one.
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(&sk.to_bytes())?;
    f.sync_all()?;
    fs::rename(&tmp, path)
}

fn key_io_err(path: &Path, e: io::Error) -> Error {
    Error::Key(format!("endpoint key {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_id() -> EndpointId {
        iroh_base::SecretKey::from_bytes(&[7u8; 32]).public().into()
    }

    #[test]
    fn pkarr_uri_uses_z32() {
        let id: EndpointId = "radiroh://25igmk4u75iqsbosfvep5sxoozazizgoxfnuqzsnl22pbddig5ra"
            .parse()
            .unwrap();
        assert_eq!(
            id.to_pkarr_uri(),
            "pk:47egckhw97eo1bq1firx71zqq3y3e3gqzfpwo31pm44xbddeg7ty"
        );
    }

    #[test]
    fn display_is_endpoint_url() {
        let id = fixed_id();
        let s = id.to_string();
        assert!(s.starts_with("radiroh://"));
        // The portion after the scheme is the base32 host.
        assert!(!s["radiroh://".len()..].is_empty());
    }

    #[test]
    fn display_differs_from_iroh_default() {
        // Regression guard: the newtype's Display must not pass through
        // to iroh's own `Display`, which uses a different encoding.
        let inner = iroh_base::SecretKey::from_bytes(&[7u8; 32]).public();
        let wrapped = EndpointId::from(inner);
        assert_ne!(wrapped.to_string(), inner.to_string());
    }

    #[test]
    fn url_round_trip() {
        let id = fixed_id();
        let url = id.to_url();
        let parsed = EndpointId::from_url(&url).unwrap();
        assert_eq!(parsed, id);
    }

    #[test]
    fn fromstr_round_trip() {
        let id = fixed_id();
        let s = id.to_string();
        let parsed: EndpointId = s.parse().unwrap();
        assert_eq!(parsed, id);
        // Re-formatting produces the same string bit-for-bit.
        assert_eq!(parsed.to_string(), s);
    }

    #[test]
    fn from_url_rejects_bare() {
        let url = Url::parse("radiroh://").unwrap();
        assert!(EndpointId::from_url(&url).is_err());
    }

    #[test]
    fn from_url_wrong_scheme_errors() {
        let url = Url::parse("https://example.com").unwrap();
        assert!(EndpointId::from_url(&url).is_err());
    }

    #[test]
    fn from_url_garbage_host_errors() {
        // '1' is not in the base32 alphabet (a-z + 2-7).
        let url = Url::parse("radiroh://abc123").unwrap();
        assert!(EndpointId::from_url(&url).is_err());
    }

    #[test]
    fn from_url_rejects_legacy_iroh_scheme() {
        // Hard-break regression: legacy `iroh://` URLs must not parse,
        // so an accidental relaxation of the rename trips this test.
        let bare = Url::parse("iroh://").unwrap();
        assert!(EndpointId::from_url(&bare).is_err());
        let id = fixed_id();
        let with_host = Url::parse(&format!(
            "iroh://{}",
            HOST_BASE.encode(id.as_inner().as_bytes())
        ))
        .unwrap();
        assert!(EndpointId::from_url(&with_host).is_err());
    }

    #[test]
    fn is_endpoint_url_only_matches_endpoint_scheme() {
        assert!(EndpointId::is_endpoint_url(
            &Url::parse("radiroh://abc").unwrap()
        ));
        assert!(!EndpointId::is_endpoint_url(
            &Url::parse("https://example.com").unwrap()
        ));
        // Legacy scheme is *not* an endpoint URL on read.
        assert!(!EndpointId::is_endpoint_url(
            &Url::parse("iroh://abc").unwrap()
        ));
    }

    #[test]
    fn is_legacy_endpoint_url_matches_only_iroh_scheme() {
        assert!(EndpointId::is_legacy_endpoint_url(
            &Url::parse("iroh://abc").unwrap()
        ));
        assert!(EndpointId::is_legacy_endpoint_url(
            &Url::parse("iroh://").unwrap()
        ));
        assert!(!EndpointId::is_legacy_endpoint_url(
            &Url::parse("radiroh://abc").unwrap()
        ));
        assert!(!EndpointId::is_legacy_endpoint_url(
            &Url::parse("https://example.com").unwrap()
        ));
    }

    #[test]
    fn matches_url_rules() {
        let id = fixed_id();
        let other = iroh_base::SecretKey::from_bytes(&[9u8; 32]).public().into();
        // Bare radiroh:// is no longer read, so it matches nothing.
        assert!(!id.matches_url(&Url::parse("radiroh://").unwrap()));
        // Hosted matches only the same endpoint.
        assert!(id.matches_url(&id.to_url()));
        assert!(!id.matches_url(&EndpointId::to_url(&other)));
        // Wrong scheme and malformed host never match.
        assert!(!id.matches_url(&Url::parse("https://example.com").unwrap()));
        assert!(!id.matches_url(&Url::parse("radiroh://abc123").unwrap()));
    }

    #[test]
    fn endpoint_key_is_created_once_then_reused() {
        let tmp = tempfile::tempdir().unwrap();
        let path = endpoint_key_path(tmp.path());
        assert_eq!(read_endpoint_id(&path), None);

        let (first, created) = load_or_create_endpoint_key(&path).unwrap();
        assert_eq!(created, Created::Missing);
        let (again, created) = load_or_create_endpoint_key(&path).unwrap();
        assert_eq!(created, Created::No);
        assert_eq!(first.to_bytes(), again.to_bytes());
        assert_eq!(read_endpoint_id(&path), Some(first.public().into()));
    }

    #[test]
    fn endpoint_key_reuses_existing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = endpoint_key_path(tmp.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, [3u8; 32]).unwrap();

        let (sk, created) = load_or_create_endpoint_key(&path).unwrap();
        assert_eq!(created, Created::No);
        assert_eq!(sk.to_bytes(), [3u8; 32]);
    }

    #[test]
    fn endpoint_key_replaces_invalid_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = endpoint_key_path(tmp.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"short").unwrap();
        assert_eq!(read_endpoint_id(&path), None);

        let (sk, created) = load_or_create_endpoint_key(&path).unwrap();
        assert_eq!(created, Created::ReplacedInvalid);
        assert_eq!(fs::read(&path).unwrap(), sk.to_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn endpoint_key_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = endpoint_key_path(tmp.path());
        load_or_create_endpoint_key(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn endpoint_key_file_is_private_despite_loose_tmp_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = endpoint_key_path(tmp.path());
        let leftover = path.with_extension("key.tmp");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&leftover, b"").unwrap();
        fs::set_permissions(&leftover, fs::Permissions::from_mode(0o644)).unwrap();

        load_or_create_endpoint_key(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

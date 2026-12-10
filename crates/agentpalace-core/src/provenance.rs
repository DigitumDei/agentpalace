//! Shared provider-neutral provenance and authenticated owner types.
//!
//! This module introduces foundational domain types for Demo Hub (issue #159 / #160)
//! and the engine-level provenance contract derived from issue #157.
//!
//! # Core Architectural Invariants
//!
//! In accordance with `docs/Demo-Hub-Design.md` and `docs/Demo-Hub-REST-Inventory.md`:
//! 1. **Authenticated Human Owner:** The verified account holder identity established
//!    exclusively at authentication time (`owner.id`, `issuer`, `subject`, `email_at_write`).
//!    Never accepted from writable request payload fields.
//! 2. **Caller-Asserted Agent:** The agent or harness identity claimed in request payloads
//!    (`added_by`, `created_by`, `sender`, `actor`).
//! 3. **Original Source Author & References:** File paths, repository commits, and external
//!    citations associated with ingested content.
//! 4. **Storage Origin:** Distinguishes records created locally from those federated or
//!    replicated from remote palace instances.
//! 5. **Server Time:** Canonical UTC timestamp assigned by the server at write time,
//!    serialized using RFC 3339 conventions.
//! 6. **Legacy / Unknown Representation:** First-class representation for legacy installations
//!    lacking authenticated owner metadata, without fabricating ownership.
//! 7. **Separation of Concerns:** Evidence status (claim truth/verification) and execution
//!    authority (roles/permissions) are kept strictly outside this slice.

use std::collections::BTreeMap;
use std::fmt::{Display, Formatter};
use std::ops::Deref;
use std::str::FromStr;

use serde::de::value::MapAccessDeserializer;
use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use time::OffsetDateTime;

/// Maximum length in bytes for an [`OwnerId`].
pub const MAX_OWNER_ID_CHARS: usize = 128;

/// Maximum length in bytes for an [`Issuer`] identifier or URL.
pub const MAX_ISSUER_CHARS: usize = 256;

/// Maximum length in bytes for a provider-specific [`Subject`].
pub const MAX_SUBJECT_CHARS: usize = 256;

/// Maximum length in bytes for an [`EmailAtWrite`] address.
pub const MAX_EMAIL_CHARS: usize = 254;

/// Minimum length in bytes for an [`EmailAtWrite`] address (e.g. `a@b`).
pub const MIN_EMAIL_CHARS: usize = 3;

/// Maximum length in bytes for a caller-asserted [`AgentName`].
pub const MAX_AGENT_NAME_CHARS: usize = 128;

/// Maximum length in bytes for an original [`SourceAuthor`].
pub const MAX_SOURCE_AUTHOR_CHARS: usize = 256;

/// Maximum length in bytes for an original [`SourceReference`].
pub const MAX_SOURCE_REF_CHARS: usize = 2048;

/// Maximum length in bytes for a [`StorageOrigin`] identifier.
pub const MAX_ORIGIN_ID_CHARS: usize = 256;

/// Maximum length in bytes for an original record identifier.
pub const MAX_RECORD_ID_CHARS: usize = 256;

/// Maximum length in bytes for an operation / idempotency receipt key.
pub const MAX_OPERATION_ID_CHARS: usize = 128;

/// Maximum length in bytes for an RFC 3339 timestamp string.
pub const MAX_RFC3339_CHARS: usize = 64;

/// Maximum number of source references attached to a single provenance envelope.
pub const MAX_SOURCE_REFS: usize = 128;

/// Maximum number of modifier or additional-submission events retained in a
/// [`PersistedProvenance`] history.
pub const MAX_PROVENANCE_HISTORY: usize = 128;

/// Error returned when validating or parsing provenance fields.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProvenanceError {
    /// Field was empty when a non-empty value is required.
    #[error("{field} cannot be empty")]
    EmptyField {
        /// Name of the missing field.
        field: &'static str,
    },

    /// Value exceeded the maximum allowed length.
    #[error("{field} exceeds maximum length of {max} bytes (got {len})")]
    ValueTooLong {
        /// Name of the overflowing field.
        field: &'static str,
        /// Actual length encountered.
        len: usize,
        /// Maximum permitted length.
        max: usize,
    },

    /// Value contains an invalid character.
    #[error("{field} contains invalid character `{ch}`")]
    InvalidCharacter {
        /// Name of the invalid field.
        field: &'static str,
        /// The offending character.
        ch: char,
    },

    /// Email address is malformed.
    #[error("invalid email address `{0}`")]
    InvalidEmail(String),

    /// RFC 3339 recording timestamp string is malformed or invalid.
    #[error("invalid RFC 3339 recording timestamp: {0}")]
    InvalidRecordingTime(String),

    /// Storage origin is malformed or invalid.
    #[error("invalid storage origin: {0}")]
    InvalidStorageOrigin(String),

    /// Persisted provenance fields contradict one another.
    #[error("invalid provenance: {0}")]
    InvalidProvenance(String),

    /// Too many source references in envelope.
    #[error("source references count ({count}) exceeds maximum allowed ({max})")]
    TooManySourceRefs {
        /// Actual count encountered.
        count: usize,
        /// Maximum permitted count.
        max: usize,
    },

    /// Too many modifier or additional-submission events in persisted provenance history.
    #[error("provenance history count ({count}) exceeds maximum allowed ({max})")]
    TooManyHistoryEntries {
        /// Actual number of history entries encountered.
        count: usize,
        /// Maximum permitted number of history entries.
        max: usize,
    },

    /// Rejection of unauthenticated or spoofed owner claims in writable request fields.
    #[error("authenticated owner cannot be claimed in writable request payloads: {0}")]
    UnauthenticatedOwnerClaim(String),

    /// Owner-scoping mismatch on operation key or envelope.
    #[error("owner scoping mismatch: expected {expected}, got {actual}")]
    OwnerScopeMismatch {
        /// Expected owner identifier or scope.
        expected: String,
        /// Actual owner identifier or scope.
        actual: String,
    },

    /// Identifier uses a reserved sentinel value.
    #[error("{field} `{value}` is a reserved sentinel identifier and cannot be used for authenticated owners")]
    ReservedIdentifier {
        /// Name of the field.
        field: &'static str,
        /// Reserved value attempted.
        value: String,
    },
}

// ─── Owner identity and provider binding ─────────────────────────────────────

fn validate_owner_id(s: &str) -> Result<(), ProvenanceError> {
    if s.is_empty() {
        return Err(ProvenanceError::EmptyField { field: "owner_id" });
    }
    if s.len() > MAX_OWNER_ID_CHARS {
        return Err(ProvenanceError::ValueTooLong {
            field: "owner_id",
            len: s.len(),
            max: MAX_OWNER_ID_CHARS,
        });
    }
    let s_lower = s.to_ascii_lowercase();
    if matches!(s_lower.as_str(), "legacy" | "unknown" | "none" | "null") {
        return Err(ProvenanceError::ReservedIdentifier {
            field: "owner_id",
            value: s.to_string(),
        });
    }
    for ch in s.chars() {
        if !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')) {
            return Err(ProvenanceError::InvalidCharacter {
                field: "owner_id",
                ch,
            });
        }
    }
    Ok(())
}

/// Immutable, provider-neutral authenticated human owner identity.
///
/// Established exclusively at authentication time by the gateway/server from
/// verified credentials (e.g. Google ID token subject or OIDC claims).
/// Remains stable across credential rotation and email address renames.
/// Never accepted from writable request payload fields.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct OwnerId(String);

impl OwnerId {
    /// Construct and validate a new [`OwnerId`].
    pub fn new(value: impl Into<String>) -> Result<Self, ProvenanceError> {
        let s = value.into();
        validate_owner_id(&s)?;
        Ok(Self(s))
    }

    /// View as string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        validate_owner_id(&self.0)
    }
}

impl Deref for OwnerId {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Display for OwnerId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for OwnerId {
    type Err = ProvenanceError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl TryFrom<String> for OwnerId {
    type Error = ProvenanceError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for OwnerId {
    type Error = ProvenanceError;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl<'de> Deserialize<'de> for OwnerId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OwnerIdVisitor;

        impl<'de> Visitor<'de> for OwnerIdVisitor {
            type Value = OwnerId;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a valid owner ID string")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                OwnerId::new(v).map_err(de::Error::custom)
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                OwnerId::new(v).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_str(OwnerIdVisitor)
    }
}

fn validate_issuer(s: &str) -> Result<(), ProvenanceError> {
    if s.is_empty() {
        return Err(ProvenanceError::EmptyField { field: "issuer" });
    }
    if s.len() > MAX_ISSUER_CHARS {
        return Err(ProvenanceError::ValueTooLong {
            field: "issuer",
            len: s.len(),
            max: MAX_ISSUER_CHARS,
        });
    }
    for ch in s.chars() {
        if !ch.is_ascii_graphic() {
            return Err(ProvenanceError::InvalidCharacter {
                field: "issuer",
                ch,
            });
        }
    }
    Ok(())
}

/// Identity provider or authority that issued the authenticated credential.
///
/// Provider-neutral (e.g. `<https://accounts.google.com>`, `<https://github.com/login/oauth>`,
/// or an internal OIDC issuer URL).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct Issuer(String);

impl Issuer {
    /// Construct and validate a new [`Issuer`].
    pub fn new(value: impl Into<String>) -> Result<Self, ProvenanceError> {
        let s = value.into();
        validate_issuer(&s)?;
        Ok(Self(s))
    }

    /// View as string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        validate_issuer(&self.0)
    }
}

impl Deref for Issuer {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Display for Issuer {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Issuer {
    type Err = ProvenanceError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for Issuer {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct IssuerVisitor;

        impl<'de> Visitor<'de> for IssuerVisitor {
            type Value = Issuer;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a valid issuer string")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Issuer::new(v).map_err(de::Error::custom)
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Issuer::new(v).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_str(IssuerVisitor)
    }
}

fn validate_subject(s: &str) -> Result<(), ProvenanceError> {
    if s.is_empty() {
        return Err(ProvenanceError::EmptyField { field: "subject" });
    }
    if s.len() > MAX_SUBJECT_CHARS {
        return Err(ProvenanceError::ValueTooLong {
            field: "subject",
            len: s.len(),
            max: MAX_SUBJECT_CHARS,
        });
    }
    for ch in s.chars() {
        if !ch.is_ascii_graphic() {
            return Err(ProvenanceError::InvalidCharacter {
                field: "subject",
                ch,
            });
        }
    }
    Ok(())
}

/// Provider-specific immutable subject identifier.
///
/// Provider-neutral identifier unique to the issuer (e.g. Google subject `"104928190283019283019"`).
/// Kept stable across credential rotation and account renames.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct Subject(String);

impl Subject {
    /// Construct and validate a new [`Subject`].
    pub fn new(value: impl Into<String>) -> Result<Self, ProvenanceError> {
        let s = value.into();
        validate_subject(&s)?;
        Ok(Self(s))
    }

    /// View as string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        validate_subject(&self.0)
    }
}

impl Deref for Subject {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Display for Subject {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Subject {
    type Err = ProvenanceError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for Subject {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SubjectVisitor;

        impl<'de> Visitor<'de> for SubjectVisitor {
            type Value = Subject;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a valid subject string")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Subject::new(v).map_err(de::Error::custom)
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Subject::new(v).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_str(SubjectVisitor)
    }
}

/// Provider-neutral issuer/subject pair binding an external identity to an internal owner.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubjectBinding {
    /// Identity provider issuer.
    pub issuer: Issuer,
    /// Provider subject identifier.
    pub subject: Subject,
}

impl SubjectBinding {
    /// Create a new [`SubjectBinding`].
    pub fn new(issuer: Issuer, subject: Subject) -> Self {
        Self { issuer, subject }
    }

    /// Parse and construct a new [`SubjectBinding`] from string values.
    pub fn parse(
        issuer: impl Into<String>,
        subject: impl Into<String>,
    ) -> Result<Self, ProvenanceError> {
        Ok(Self {
            issuer: Issuer::new(issuer)?,
            subject: Subject::new(subject)?,
        })
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        self.issuer.validate()?;
        self.subject.validate()?;
        Ok(())
    }
}

fn validate_email(s: &str) -> Result<(), ProvenanceError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(ProvenanceError::EmptyField {
            field: "email_at_write",
        });
    }
    if trimmed.len() < MIN_EMAIL_CHARS {
        return Err(ProvenanceError::InvalidEmail(format!(
            "email too short: `{trimmed}`"
        )));
    }
    if trimmed.len() > MAX_EMAIL_CHARS {
        return Err(ProvenanceError::ValueTooLong {
            field: "email_at_write",
            len: trimmed.len(),
            max: MAX_EMAIL_CHARS,
        });
    }
    for ch in trimmed.chars() {
        if ch.is_ascii_whitespace() || ch.is_ascii_control() {
            return Err(ProvenanceError::InvalidCharacter {
                field: "email_at_write",
                ch,
            });
        }
    }
    let mut parts = trimmed.split('@');
    let local = parts.next();
    let domain = parts.next();
    let extra = parts.next();

    match (local, domain, extra) {
        (Some(l), Some(d), None)
            if !l.is_empty() && !d.is_empty() && !d.starts_with('.') && !d.ends_with('.') =>
        {
            Ok(())
        }
        _ => Err(ProvenanceError::InvalidEmail(trimmed.to_string())),
    }
}

/// User email address captured at the time a record or mutation was committed.
///
/// Used for human display, auditing, and contact in collaborative environments.
/// Because emails can change or be recycled, the immutable [`OwnerId`] and
/// [`Subject`] remain authoritative for identity and authorization.
/// Validation is intentionally basic and bounded (one `@`, non-empty local and
/// domain parts, and no ASCII whitespace/control characters); it is not full
/// RFC 5321 validation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct EmailAtWrite(String);

impl EmailAtWrite {
    /// Construct and validate a new [`EmailAtWrite`].
    pub fn new(value: impl Into<String>) -> Result<Self, ProvenanceError> {
        let s = value.into();
        validate_email(&s)?;
        Ok(Self(s.trim().to_string()))
    }

    /// View as string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        validate_email(&self.0)
    }
}

impl Deref for EmailAtWrite {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Display for EmailAtWrite {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for EmailAtWrite {
    type Err = ProvenanceError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for EmailAtWrite {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct EmailAtWriteVisitor;

        impl<'de> Visitor<'de> for EmailAtWriteVisitor {
            type Value = EmailAtWrite;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a valid email address string")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                EmailAtWrite::new(v).map_err(de::Error::custom)
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                EmailAtWrite::new(v).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_str(EmailAtWriteVisitor)
    }
}

/// Verified authenticated human owner identity.
///
/// Represents an authenticated account holder whose identity is verified by
/// credential context (such as an OAuth / OIDC ID token at login).
///
/// Serialization wire format matches the approved Demo Hub contract:
/// ```json
/// {
///   "id": "usr_01J8Y...",
///   "issuer": "https://accounts.google.com",
///   "subject": "104928190283019283019",
///   "email_at_write": "tester@example.com"
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct AuthenticatedOwner {
    /// Immutable, system-generated owner identifier.
    pub id: OwnerId,
    /// Identity provider issuer URL or identifier.
    pub issuer: Issuer,
    /// Provider-specific immutable subject identifier.
    pub subject: Subject,
    /// Human-readable email captured at write time.
    pub email_at_write: EmailAtWrite,
}

/// Helper enum for presence-aware field deserialization.
///
/// Distinguishes between an absent field (which defaults to [`Presence::Absent`]),
/// an explicit JSON `null` ([`Presence::Null`]), and a concrete value ([`Presence::Value`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Presence<T> {
    Absent,
    Null,
    Value(T),
}

impl<T> Default for Presence<T> {
    fn default() -> Self {
        Self::Absent
    }
}

impl<T> Presence<T> {
    fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    fn into_value(self) -> Option<T> {
        match self {
            Self::Value(v) => Some(v),
            _ => None,
        }
    }
}

fn deserialize_presence<'de, T, D>(deserializer: D) -> Result<Presence<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    match Option::<T>::deserialize(deserializer)? {
        Some(val) => Ok(Presence::Value(val)),
        None => Ok(Presence::Null),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAuthenticatedOwner {
    #[serde(default, deserialize_with = "deserialize_presence")]
    status: Presence<String>,
    id: OwnerId,
    issuer: Issuer,
    subject: Subject,
    email_at_write: EmailAtWrite,
}

impl<'de> Deserialize<'de> for AuthenticatedOwner {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawAuthenticatedOwner::deserialize(deserializer)?;
        match raw.status {
            Presence::Null => {
                return Err(de::Error::custom(
                    "invalid status for authenticated owner: explicit null 'status' is malformed; omit the field for bare authenticated representation or specify 'authenticated'",
                ));
            }
            Presence::Value(ref status) => {
                if !status.eq_ignore_ascii_case("authenticated") {
                    return Err(de::Error::custom(format!(
                        "invalid status for authenticated owner `{status}`: expected 'authenticated'"
                    )));
                }
            }
            Presence::Absent => {}
        }
        let owner = AuthenticatedOwner::new(raw.id, raw.issuer, raw.subject, raw.email_at_write);
        owner.validate().map_err(de::Error::custom)?;
        Ok(owner)
    }
}

impl AuthenticatedOwner {
    /// Create a new [`AuthenticatedOwner`].
    pub fn new(
        id: OwnerId,
        issuer: Issuer,
        subject: Subject,
        email_at_write: EmailAtWrite,
    ) -> Self {
        Self {
            id,
            issuer,
            subject,
            email_at_write,
        }
    }

    /// Parse and construct an [`AuthenticatedOwner`] from string values.
    pub fn parse(
        id: impl Into<String>,
        issuer: impl Into<String>,
        subject: impl Into<String>,
        email_at_write: impl Into<String>,
    ) -> Result<Self, ProvenanceError> {
        Ok(Self {
            id: OwnerId::new(id)?,
            issuer: Issuer::new(issuer)?,
            subject: Subject::new(subject)?,
            email_at_write: EmailAtWrite::new(email_at_write)?,
        })
    }

    /// Extract the subject binding.
    pub fn subject_binding(&self) -> SubjectBinding {
        SubjectBinding {
            issuer: self.issuer.clone(),
            subject: self.subject.clone(),
        }
    }

    /// Validate bounded invariants of all components.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        self.id.validate()?;
        self.issuer.validate()?;
        self.subject.validate()?;
        self.email_at_write.validate()?;
        Ok(())
    }
}

/// Metadata attached to authenticated private server token entries.
pub type OwnerMetadata = AuthenticatedOwner;

/// Explicit sentinel type representing legacy or unknown ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct LegacyUnknownOwner;

/// First-class owner representation supporting both authenticated owners and
/// explicitly unknown/legacy installations.
///
/// Compatible wire representations:
/// - Explicit unknown: `{"status": "unknown"}` or JSON `null`
/// - Local interface: `{"status": "local"}`
/// - Authenticated: `{"id": "...", "issuer": "...", "subject": "...", "email_at_write": "..."}`
///   or with explicit `{"status": "authenticated", ...}`
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum OwnerIdentity {
    /// Explicitly unknown owner (e.g. legacy static-token deployments).
    Unknown,
    /// Filed through this palace's own local interface (stdio MCP or the CLI).
    ///
    /// There is no account identity behind it: whoever runs the local process
    /// filed the record. This is not a verified user and must never be treated
    /// as authenticated.
    Local,
    /// Authenticated human owner with verified identity context.
    Authenticated(AuthenticatedOwner),
}

impl OwnerIdentity {
    /// Return the explicit unknown owner representation.
    pub fn unknown() -> Self {
        Self::Unknown
    }

    /// Returns `true` if this owner is authenticated.
    pub fn is_authenticated(&self) -> bool {
        matches!(self, Self::Authenticated(_))
    }

    /// Returns `true` if this owner is unknown or legacy.
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }

    /// Returns `true` if the record was filed through the local interface.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    /// View the authenticated owner, if present.
    pub fn authenticated_owner(&self) -> Option<&AuthenticatedOwner> {
        match self {
            Self::Authenticated(owner) => Some(owner),
            Self::Unknown | Self::Local => None,
        }
    }

    /// View the immutable owner ID, if authenticated.
    pub fn owner_id(&self) -> Option<&OwnerId> {
        match self {
            Self::Authenticated(owner) => Some(&owner.id),
            Self::Unknown | Self::Local => None,
        }
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        match self {
            Self::Unknown | Self::Local => Ok(()),
            Self::Authenticated(owner) => owner.validate(),
        }
    }
}

impl Serialize for OwnerIdentity {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct StatusWire {
            status: &'static str,
        }
        match self {
            Self::Unknown => StatusWire { status: "unknown" }.serialize(serializer),
            Self::Local => StatusWire { status: "local" }.serialize(serializer),
            Self::Authenticated(owner) => owner.serialize(serializer),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOwnerIdentity {
    #[serde(default, deserialize_with = "deserialize_presence")]
    status: Presence<String>,
    #[serde(default, deserialize_with = "deserialize_presence")]
    id: Presence<OwnerId>,
    #[serde(default, deserialize_with = "deserialize_presence")]
    issuer: Presence<Issuer>,
    #[serde(default, deserialize_with = "deserialize_presence")]
    subject: Presence<Subject>,
    #[serde(default, deserialize_with = "deserialize_presence")]
    email_at_write: Presence<EmailAtWrite>,
}

struct OwnerIdentityVisitor;

impl<'de> Visitor<'de> for OwnerIdentityVisitor {
    type Value = OwnerIdentity;

    fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("an owner identity (null, 'unknown', 'legacy', 'local', or owner object)")
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(OwnerIdentity::Unknown)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(OwnerIdentity::Unknown)
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        let s_lower = v.to_ascii_lowercase();
        match s_lower.as_str() {
            "unknown" | "legacy" => Ok(OwnerIdentity::Unknown),
            "local" => Ok(OwnerIdentity::Local),
            _ => Err(de::Error::custom(format!(
                "unrecognized owner identity string `{v}`: expected 'unknown', 'legacy' or 'local'"
            ))),
        }
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.visit_str(&v)
    }

    fn visit_map<M>(self, map: M) -> Result<Self::Value, M::Error>
    where
        M: de::MapAccess<'de>,
    {
        let raw = RawOwnerIdentity::deserialize(MapAccessDeserializer::new(map))?;
        let has_any_auth = !raw.id.is_absent()
            || !raw.issuer.is_absent()
            || !raw.subject.is_absent()
            || !raw.email_at_write.is_absent();
        let full_auth = match (
            raw.id.into_value(),
            raw.issuer.into_value(),
            raw.subject.into_value(),
            raw.email_at_write.into_value(),
        ) {
            (Some(id), Some(issuer), Some(subject), Some(email)) => {
                let owner = AuthenticatedOwner::new(id, issuer, subject, email);
                owner.validate().map_err(de::Error::custom)?;
                Some(owner)
            }
            _ => None,
        };

        match raw.status {
            Presence::Null => Err(de::Error::custom(
                "invalid owner identity: explicit null 'status' is malformed; omit the field for bare authenticated representation or specify a valid status string",
            )),
            Presence::Value(ref status) => {
                let status_lower = status.to_ascii_lowercase();
                match status_lower.as_str() {
                    "unknown" | "legacy" => {
                        if has_any_auth {
                            Err(de::Error::custom(format!(
                                "contradictory owner identity: status '{status}' cannot be combined with authenticated owner fields (id, issuer, subject, email_at_write)"
                            )))
                        } else {
                            Ok(OwnerIdentity::Unknown)
                        }
                    }
                    "local" => {
                        if has_any_auth {
                            Err(de::Error::custom(format!(
                                "contradictory owner identity: status '{status}' cannot be combined with authenticated owner fields (id, issuer, subject, email_at_write)"
                            )))
                        } else {
                            Ok(OwnerIdentity::Local)
                        }
                    }
                    "authenticated" => match full_auth {
                        Some(owner) => Ok(OwnerIdentity::Authenticated(owner)),
                        None => Err(de::Error::custom(
                            "incomplete authenticated owner: status 'authenticated' requires all fields: id, issuer, subject, email_at_write",
                        )),
                    },
                    _ => Err(de::Error::custom(format!(
                        "unrecognized owner identity status '{status}': expected 'unknown', 'legacy', 'local', or 'authenticated'"
                    ))),
                }
            }
            Presence::Absent => match full_auth {
                Some(owner) => Ok(OwnerIdentity::Authenticated(owner)),
                None if has_any_auth => Err(de::Error::custom(
                    "incomplete owner identity: authenticated owner object requires all fields: id, issuer, subject, email_at_write",
                )),
                None => Err(de::Error::custom(
                    "invalid owner identity: expected {status: \"unknown\"} or authenticated owner object with id, issuer, subject, email_at_write",
                )),
            },
        }
    }
}

impl<'de> Deserialize<'de> for OwnerIdentity {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(OwnerIdentityVisitor)
    }
}

impl From<AuthenticatedOwner> for OwnerIdentity {
    fn from(owner: AuthenticatedOwner) -> Self {
        Self::Authenticated(owner)
    }
}

impl From<Option<AuthenticatedOwner>> for OwnerIdentity {
    fn from(opt: Option<AuthenticatedOwner>) -> Self {
        match opt {
            Some(owner) => Self::Authenticated(owner),
            None => Self::Unknown,
        }
    }
}

impl From<OwnerIdentity> for Option<AuthenticatedOwner> {
    fn from(identity: OwnerIdentity) -> Self {
        match identity {
            OwnerIdentity::Authenticated(owner) => Some(owner),
            OwnerIdentity::Unknown | OwnerIdentity::Local => None,
        }
    }
}

// ─── Agent attribution ────────────────────────────────────────────────────────

fn validate_agent_name(s: &str) -> Result<(), ProvenanceError> {
    if s.is_empty() {
        return Err(ProvenanceError::EmptyField { field: "agent_name" });
    }
    if s.len() > MAX_AGENT_NAME_CHARS {
        return Err(ProvenanceError::ValueTooLong {
            field: "agent_name",
            len: s.len(),
            max: MAX_AGENT_NAME_CHARS,
        });
    }
    for ch in s.chars() {
        if !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | ':')) {
            return Err(ProvenanceError::InvalidCharacter {
                field: "agent_name",
                ch,
            });
        }
    }
    Ok(())
}

/// Name of the caller-asserted agent or runtime harness.
///
/// Stored in request payloads (`added_by`, `created_by`, `sender`, `actor`).
/// Remains caller-asserted unless independently verified.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct AgentName(String);

impl AgentName {
    /// Construct and validate a new [`AgentName`].
    pub fn new(value: impl Into<String>) -> Result<Self, ProvenanceError> {
        let s = value.into();
        validate_agent_name(&s)?;
        Ok(Self(s))
    }

    /// View as string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        validate_agent_name(&self.0)
    }
}

impl Deref for AgentName {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Display for AgentName {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for AgentName {
    type Err = ProvenanceError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for AgentName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct AgentNameVisitor;

        impl<'de> Visitor<'de> for AgentNameVisitor {
            type Value = AgentName;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a valid agent name string")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                AgentName::new(v).map_err(de::Error::custom)
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                AgentName::new(v).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_str(AgentNameVisitor)
    }
}

/// Assurance level for an agent attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentAssurance {
    /// Identity claimed by the caller or request body without independent cryptographic verification.
    #[default]
    CallerAsserted,
    /// Identity established by the transport from a credential the caller presented,
    /// such as the name of the bearer token on the HTTP server.
    ///
    /// It identifies the holder of a credential, not a human and not a model, and it
    /// grants no permission by itself.
    CredentialAuthenticated,
}

/// Caller-asserted agent attribution.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentAttribution {
    /// Name of the acting agent or harness.
    pub agent_name: AgentName,
    /// Assurance level of this attribution.
    #[serde(default)]
    pub assurance: AgentAssurance,
}

impl AgentAttribution {
    /// Create a new caller-asserted agent attribution.
    pub fn caller_asserted(agent_name: impl Into<String>) -> Result<Self, ProvenanceError> {
        Ok(Self {
            agent_name: AgentName::new(agent_name)?,
            assurance: AgentAssurance::CallerAsserted,
        })
    }

    /// Create with explicit assurance level.
    pub fn new(agent_name: AgentName, assurance: AgentAssurance) -> Self {
        Self {
            agent_name,
            assurance,
        }
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        self.agent_name.validate()
    }
}

// ─── Source author and references ─────────────────────────────────────────────

fn validate_source_author(s: &str) -> Result<(), ProvenanceError> {
    if s.is_empty() {
        return Err(ProvenanceError::EmptyField {
            field: "source_author",
        });
    }
    if s.len() > MAX_SOURCE_AUTHOR_CHARS {
        return Err(ProvenanceError::ValueTooLong {
            field: "source_author",
            len: s.len(),
            max: MAX_SOURCE_AUTHOR_CHARS,
        });
    }
    for ch in s.chars() {
        if ch.is_ascii_control() {
            return Err(ProvenanceError::InvalidCharacter {
                field: "source_author",
                ch,
            });
        }
    }
    Ok(())
}

/// Original author of the source content, distinct from the submitting owner.
///
/// Examples: git commit author ("Alice <alice@example.com>"), document author,
/// or external publication author.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SourceAuthor(String);

impl SourceAuthor {
    /// Construct and validate an original [`SourceAuthor`].
    pub fn new(value: impl Into<String>) -> Result<Self, ProvenanceError> {
        let s = value.into();
        let trimmed = s.trim();
        validate_source_author(trimmed)?;
        Ok(Self(trimmed.to_string()))
    }

    /// View as string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        validate_source_author(&self.0)
    }
}

impl Deref for SourceAuthor {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Display for SourceAuthor {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for SourceAuthor {
    type Err = ProvenanceError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for SourceAuthor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SourceAuthorVisitor;

        impl<'de> Visitor<'de> for SourceAuthorVisitor {
            type Value = SourceAuthor;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a valid source author string")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                SourceAuthor::new(v).map_err(de::Error::custom)
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                SourceAuthor::new(v).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_str(SourceAuthorVisitor)
    }
}

fn validate_source_reference(s: &str) -> Result<(), ProvenanceError> {
    if s.is_empty() {
        return Err(ProvenanceError::EmptyField {
            field: "source_reference",
        });
    }
    if s.len() > MAX_SOURCE_REF_CHARS {
        return Err(ProvenanceError::ValueTooLong {
            field: "source_reference",
            len: s.len(),
            max: MAX_SOURCE_REF_CHARS,
        });
    }
    for ch in s.chars() {
        if ch.is_ascii_control() {
            return Err(ProvenanceError::InvalidCharacter {
                field: "source_reference",
                ch,
            });
        }
    }
    Ok(())
}

/// Reference to an original source artifact, commit, file path, URL, or citation.
///
/// Distinct from the submitting owner and server storage identity.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SourceReference(String);

impl SourceReference {
    /// Construct and validate a [`SourceReference`].
    pub fn new(value: impl Into<String>) -> Result<Self, ProvenanceError> {
        let s = value.into();
        let trimmed = s.trim();
        validate_source_reference(trimmed)?;
        Ok(Self(trimmed.to_string()))
    }

    /// View as string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        validate_source_reference(&self.0)
    }
}

impl Deref for SourceReference {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Display for SourceReference {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for SourceReference {
    type Err = ProvenanceError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for SourceReference {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SourceReferenceVisitor;

        impl<'de> Visitor<'de> for SourceReferenceVisitor {
            type Value = SourceReference;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a valid source reference string")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                SourceReference::new(v).map_err(de::Error::custom)
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                SourceReference::new(v).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_str(SourceReferenceVisitor)
    }
}

// ─── Storage origin ───────────────────────────────────────────────────────────

fn validate_origin_id(s: &str) -> Result<(), ProvenanceError> {
    if s.is_empty() {
        return Err(ProvenanceError::EmptyField { field: "origin_id" });
    }
    if s.len() > MAX_ORIGIN_ID_CHARS {
        return Err(ProvenanceError::ValueTooLong {
            field: "origin_id",
            len: s.len(),
            max: MAX_ORIGIN_ID_CHARS,
        });
    }
    for ch in s.chars() {
        if !ch.is_ascii_graphic() {
            return Err(ProvenanceError::InvalidCharacter {
                field: "origin_id",
                ch,
            });
        }
    }
    Ok(())
}

/// Local storage origin data with private fields preventing unchecked construction.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct LocalOrigin {
    origin_id: String,
}

impl LocalOrigin {
    /// Construct and validate a local origin.
    pub fn new(origin_id: impl Into<String>) -> Result<Self, ProvenanceError> {
        let id = origin_id.into();
        validate_origin_id(&id)?;
        Ok(Self { origin_id: id })
    }

    /// View the local origin identifier.
    pub fn origin_id(&self) -> &str {
        &self.origin_id
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        validate_origin_id(&self.origin_id)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLocalOrigin {
    origin_id: String,
}

impl<'de> Deserialize<'de> for LocalOrigin {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawLocalOrigin::deserialize(deserializer)?;
        LocalOrigin::new(raw.origin_id).map_err(de::Error::custom)
    }
}

/// Federated storage origin data with private fields preventing unchecked construction.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct FederatedOrigin {
    origin_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_record_id: Option<String>,
}

impl FederatedOrigin {
    /// Construct and validate a federated origin.
    pub fn new(
        origin_id: impl Into<String>,
        original_record_id: Option<String>,
    ) -> Result<Self, ProvenanceError> {
        let id = origin_id.into();
        validate_origin_id(&id)?;
        if let Some(ref rec_id) = original_record_id {
            validate_record_id(rec_id)?;
        }
        Ok(Self {
            origin_id: id,
            original_record_id,
        })
    }

    /// View the remote origin identifier or URL.
    pub fn origin_id(&self) -> &str {
        &self.origin_id
    }

    /// View the upstream record identifier on the originating node, if preserved.
    pub fn original_record_id(&self) -> Option<&str> {
        self.original_record_id.as_deref()
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        validate_origin_id(&self.origin_id)?;
        if let Some(ref rec_id) = self.original_record_id {
            validate_record_id(rec_id)?;
        }
        Ok(())
    }
}

fn validate_record_id(s: &str) -> Result<(), ProvenanceError> {
    if s.is_empty() {
        return Err(ProvenanceError::EmptyField {
            field: "original_record_id",
        });
    }
    if s.len() > MAX_RECORD_ID_CHARS {
        return Err(ProvenanceError::ValueTooLong {
            field: "original_record_id",
            len: s.len(),
            max: MAX_RECORD_ID_CHARS,
        });
    }
    for ch in s.chars() {
        if ch.is_ascii_control() {
            return Err(ProvenanceError::InvalidCharacter {
                field: "original_record_id",
                ch,
            });
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFederatedOrigin {
    origin_id: String,
    #[serde(default)]
    original_record_id: Option<String>,
}

impl<'de> Deserialize<'de> for FederatedOrigin {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawFederatedOrigin::deserialize(deserializer)?;
        FederatedOrigin::new(raw.origin_id, raw.original_record_id).map_err(de::Error::custom)
    }
}

/// Content origin: where a record was first filed.
///
/// Distinguishes records first filed on this palace from those federated,
/// imported, or replicated from remote instances. It never says which palace
/// currently *holds* a copy; that is reader-relative and is computed at read
/// time (see [`crate::RecordProvenance`]). A `Local` origin's `origin_id` is
/// the palace ID of the filing palace; rows written before 0.3 carry the
/// sentinel `"local"`, meaning "the palace that stored this row".
///
/// Variant data is sealed behind validated types ([`LocalOrigin`], [`FederatedOrigin`]),
/// preventing unchecked external construction and exposing validated constructors
/// and read-only accessors.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StorageOrigin {
    /// Created directly on this local palace node or instance.
    Local(LocalOrigin),
    /// Ingested or synchronized from a remote or federated palace.
    Federated(FederatedOrigin),
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum RawStorageOrigin {
    Local {
        origin_id: String,
    },
    Federated {
        origin_id: String,
        #[serde(default)]
        original_record_id: Option<String>,
    },
}

impl<'de> Deserialize<'de> for StorageOrigin {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawStorageOrigin::deserialize(deserializer)?;
        match raw {
            RawStorageOrigin::Local { origin_id } => {
                StorageOrigin::local(origin_id).map_err(de::Error::custom)
            }
            RawStorageOrigin::Federated {
                origin_id,
                original_record_id,
            } => StorageOrigin::federated(origin_id, original_record_id).map_err(de::Error::custom),
        }
    }
}

impl From<LocalOrigin> for StorageOrigin {
    fn from(local: LocalOrigin) -> Self {
        Self::Local(local)
    }
}

impl From<FederatedOrigin> for StorageOrigin {
    fn from(fed: FederatedOrigin) -> Self {
        Self::Federated(fed)
    }
}

impl StorageOrigin {
    /// Create a local storage origin with the default `"local"` identifier.
    pub fn local_default() -> Self {
        Self::Local(LocalOrigin {
            origin_id: "local".to_string(),
        })
    }

    /// Create a local storage origin with a specific node/palace identifier.
    pub fn local(origin_id: impl Into<String>) -> Result<Self, ProvenanceError> {
        Ok(Self::Local(LocalOrigin::new(origin_id)?))
    }

    /// Create a federated storage origin.
    pub fn federated(
        origin_id: impl Into<String>,
        original_record_id: Option<String>,
    ) -> Result<Self, ProvenanceError> {
        Ok(Self::Federated(FederatedOrigin::new(
            origin_id,
            original_record_id,
        )?))
    }

    /// View the origin identifier.
    pub fn origin_id(&self) -> &str {
        match self {
            Self::Local(local) => local.origin_id(),
            Self::Federated(fed) => fed.origin_id(),
        }
    }

    /// View the upstream record identifier, if federated and preserved.
    pub fn original_record_id(&self) -> Option<&str> {
        match self {
            Self::Local(_) => None,
            Self::Federated(fed) => fed.original_record_id(),
        }
    }

    /// Returns `true` if this is a local origin.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }

    /// Returns `true` if this is a federated origin.
    pub fn is_federated(&self) -> bool {
        matches!(self, Self::Federated(_))
    }

    /// View the inner [`LocalOrigin`] if this is a local origin.
    pub fn as_local(&self) -> Option<&LocalOrigin> {
        match self {
            Self::Local(local) => Some(local),
            Self::Federated(_) => None,
        }
    }

    /// View the inner [`FederatedOrigin`] if this is a federated origin.
    pub fn as_federated(&self) -> Option<&FederatedOrigin> {
        match self {
            Self::Local(_) => None,
            Self::Federated(fed) => Some(fed),
        }
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        match self {
            Self::Local(local) => local.validate(),
            Self::Federated(fed) => fed.validate(),
        }
    }
}

// ─── Recording time ───────────────────────────────────────────────────────────

/// Server-assigned UTC recording time.
///
/// Enforces RFC 3339 serialization wire format, UTC normalization, and the invariant
/// that only RFC 3339-representable timestamps (UTC year `0000..=9999`) can be constructed.
/// Reuses the `time` crate conventions from `agentpalace-core`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordingTime(OffsetDateTime);

impl RecordingTime {
    /// Validates that an [`OffsetDateTime`] can be normalized to UTC and represented in RFC 3339 format.
    ///
    /// The normalized UTC timestamp must have a 4-digit calendar year in the range `0000..=9999`
    /// and successfully format as RFC 3339.
    fn validate_and_normalize(dt: OffsetDateTime) -> Result<OffsetDateTime, ProvenanceError> {
        let utc = dt
            .checked_to_offset(time::UtcOffset::UTC)
            .ok_or_else(|| {
                ProvenanceError::InvalidRecordingTime(format!(
                    "recording time year {} with offset {} cannot be represented in UTC RFC 3339 range (0000..=9999)",
                    dt.year(),
                    dt.offset()
                ))
            })?;
        let year = utc.year();
        if !(0..=9999).contains(&year) {
            return Err(ProvenanceError::InvalidRecordingTime(format!(
                "UTC recording time year {year} is out of RFC 3339 representable range (0000..=9999)"
            )));
        }
        utc.format(&time::format_description::well_known::Rfc3339)
            .map_err(|e| ProvenanceError::InvalidRecordingTime(e.to_string()))?;
        Ok(utc)
    }

    /// Create a new recording time with the current server UTC time.
    ///
    /// The clock value still passes through the same representability check as
    /// parsed and caller-supplied timestamps; a clock value that cannot be
    /// serialized as RFC 3339 is reported instead of being silently replaced.
    pub fn now_utc() -> Result<Self, ProvenanceError> {
        Self::from_offset_date_time(OffsetDateTime::now_utc())
    }

    /// Construct from an existing [`OffsetDateTime`], normalized to UTC.
    ///
    /// Returns [`ProvenanceError::InvalidRecordingTime`] if the normalized UTC timestamp
    /// is not representable in RFC 3339 format (i.e. UTC year outside `0000..=9999`).
    pub fn from_offset_date_time(dt: OffsetDateTime) -> Result<Self, ProvenanceError> {
        let utc = Self::validate_and_normalize(dt)?;
        Ok(Self(utc))
    }

    /// Parse an RFC 3339 string into UTC recording time.
    ///
    /// Validates length bounds, RFC 3339 format, and that the normalized UTC timestamp
    /// is within the representable RFC 3339 range (UTC year `0000..=9999`).
    pub fn from_rfc3339(s: &str) -> Result<Self, ProvenanceError> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(ProvenanceError::EmptyField {
                field: "recording_time",
            });
        }
        if trimmed.len() > MAX_RFC3339_CHARS {
            return Err(ProvenanceError::ValueTooLong {
                field: "recording_time",
                len: trimmed.len(),
                max: MAX_RFC3339_CHARS,
            });
        }
        let parsed =
            OffsetDateTime::parse(trimmed, &time::format_description::well_known::Rfc3339)
                .map_err(|e| ProvenanceError::InvalidRecordingTime(e.to_string()))?;
        let utc = Self::validate_and_normalize(parsed)?;
        Ok(Self(utc))
    }

    /// View inner [`OffsetDateTime`].
    pub fn as_offset_date_time(&self) -> OffsetDateTime {
        self.0
    }

    /// Convert into inner [`OffsetDateTime`].
    pub fn into_offset_date_time(self) -> OffsetDateTime {
        self.0
    }

    /// Format as RFC 3339 string.
    ///
    /// Propagates any formatting error instead of substituting Unix epoch fallback.
    pub fn to_rfc3339(&self) -> Result<String, ProvenanceError> {
        self.0
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|e| ProvenanceError::InvalidRecordingTime(e.to_string()))
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        Self::validate_and_normalize(self.0).map(|_| ())
    }
}

impl TryFrom<OffsetDateTime> for RecordingTime {
    type Error = ProvenanceError;

    fn try_from(dt: OffsetDateTime) -> Result<Self, Self::Error> {
        Self::from_offset_date_time(dt)
    }
}

impl From<RecordingTime> for OffsetDateTime {
    fn from(rt: RecordingTime) -> Self {
        rt.0
    }
}

impl Display for RecordingTime {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let formatted = self.to_rfc3339().map_err(|_| std::fmt::Error)?;
        f.write_str(&formatted)
    }
}

impl FromStr for RecordingTime {
    type Err = ProvenanceError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_rfc3339(s)
    }
}

impl Serialize for RecordingTime {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let formatted = self
            .to_rfc3339()
            .map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&formatted)
    }
}

impl<'de> Deserialize<'de> for RecordingTime {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        RecordingTime::from_rfc3339(&s).map_err(de::Error::custom)
    }
}

// ─── Owner-scoped operation keys ──────────────────────────────────────────────

/// An idempotency or receipt key scoped to an authenticated owner.
///
/// Scoping receipt lookups and idempotency keys to `(owner_id, operation_id)`
/// ensures that one user's retries or client-supplied IDs cannot collide with
/// or replay another user's operations.
///
/// Components are sealed behind private fields, preventing unchecked external
/// construction and guaranteeing invariant validation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct OwnerScopedKey {
    /// Authenticated owner ID, or None for legacy/unauthenticated scopes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_id: Option<OwnerId>,
    /// Raw operation or idempotency key.
    raw_key: String,
}

impl OwnerScopedKey {
    /// Construct and validate a new [`OwnerScopedKey`].
    pub fn new(
        owner_id: Option<OwnerId>,
        raw_key: impl Into<String>,
    ) -> Result<Self, ProvenanceError> {
        let key = raw_key.into();
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err(ProvenanceError::EmptyField { field: "raw_key" });
        }
        if trimmed.len() > MAX_OPERATION_ID_CHARS {
            return Err(ProvenanceError::ValueTooLong {
                field: "raw_key",
                len: trimmed.len(),
                max: MAX_OPERATION_ID_CHARS,
            });
        }
        validate_operation_key(trimmed)?;
        if let Some(ref owner) = owner_id {
            validate_owner_id(owner.as_str())?;
        }
        Ok(Self {
            owner_id,
            raw_key: trimmed.to_string(),
        })
    }

    /// Construct a new [`OwnerScopedKey`] with an updated owner scope while preserving and re-validating the raw key.
    pub fn with_owner_id(self, owner_id: Option<OwnerId>) -> Result<Self, ProvenanceError> {
        Self::new(owner_id, self.raw_key)
    }

    /// Validate bounded invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        let trimmed = self.raw_key.trim();
        if trimmed.is_empty() {
            return Err(ProvenanceError::EmptyField { field: "raw_key" });
        }
        if trimmed.len() > MAX_OPERATION_ID_CHARS {
            return Err(ProvenanceError::ValueTooLong {
                field: "raw_key",
                len: trimmed.len(),
                max: MAX_OPERATION_ID_CHARS,
            });
        }
        if self.raw_key != trimmed {
            return Err(ProvenanceError::InvalidCharacter {
                field: "raw_key",
                ch: ' ',
            });
        }
        validate_operation_key(trimmed)?;
        if let Some(ref owner) = self.owner_id {
            validate_owner_id(owner.as_str())?;
        }
        Ok(())
    }

    /// View raw operation key string.
    pub fn raw_key(&self) -> &str {
        &self.raw_key
    }

    /// View owner ID, if scoped to an authenticated owner.
    pub fn owner_id(&self) -> Option<&OwnerId> {
        self.owner_id.as_ref()
    }

    /// Returns `true` if this key is scoped to an authenticated owner.
    pub fn is_authenticated(&self) -> bool {
        self.owner_id.is_some()
    }

    /// Returns `true` if this key is unscoped or belongs to a legacy installation.
    pub fn is_legacy(&self) -> bool {
        self.owner_id.is_none()
    }

    /// Generate composite key string suitable for storage indexes.
    ///
    /// If an owner is present: `"{owner_id}:{raw_key}"`.
    /// For legacy/unknown owners: `"legacy:{raw_key}"`.
    ///
    /// Because sentinel identifiers (`legacy`, `unknown`, `none`, `null`) are
    /// strictly reserved and rejected as authenticated [`OwnerId`] values, the
    /// `"legacy:"` prefix is unambiguous and collision-free.
    pub fn composite_key(&self) -> String {
        match &self.owner_id {
            Some(owner) => format!("{}:{}", owner.as_str(), self.raw_key),
            None => format!("legacy:{}", self.raw_key),
        }
    }
}

fn validate_operation_key(s: &str) -> Result<(), ProvenanceError> {
    for ch in s.chars() {
        if ch.is_ascii_control() {
            return Err(ProvenanceError::InvalidCharacter {
                field: "raw_key",
                ch,
            });
        }
    }
    Ok(())
}

impl Display for OwnerScopedKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.composite_key())
    }
}

impl FromStr for OwnerScopedKey {
    type Err = ProvenanceError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(ProvenanceError::EmptyField { field: "raw_key" });
        }
        if let Some((prefix, rest)) = trimmed.split_once(':') {
            let prefix_lower = prefix.to_ascii_lowercase();
            if prefix_lower == "legacy" || prefix_lower == "unknown" {
                Self::new(None, rest)
            } else {
                let owner = OwnerId::new(prefix)?;
                Self::new(Some(owner), rest)
            }
        } else {
            Self::new(None, trimmed)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawScopedKeyStruct {
    #[serde(default)]
    owner_id: Option<OwnerId>,
    raw_key: String,
}

struct OwnerScopedKeyVisitor;

impl<'de> Visitor<'de> for OwnerScopedKeyVisitor {
    type Value = OwnerScopedKey;

    fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("an owner-scoped key (composite string or object with raw_key)")
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        OwnerScopedKey::from_str(v).map_err(de::Error::custom)
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        OwnerScopedKey::from_str(&v).map_err(de::Error::custom)
    }

    fn visit_map<M>(self, map: M) -> Result<Self::Value, M::Error>
    where
        M: de::MapAccess<'de>,
    {
        let s = RawScopedKeyStruct::deserialize(MapAccessDeserializer::new(map))?;
        OwnerScopedKey::new(s.owner_id, s.raw_key).map_err(de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for OwnerScopedKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(OwnerScopedKeyVisitor)
    }
}

// ─── Provenance envelope ──────────────────────────────────────────────────────

/// Comprehensive provenance metadata envelope for Demo Hub records.
///
/// Unites all provenance dimensions required by Demo Hub design and Issue #160:
/// - Immutable authenticated owner identity ([`OwnerIdentity`])
/// - Caller-asserted agent attribution ([`AgentAttribution`])
/// - Server-assigned recording timestamp ([`RecordingTime`])
/// - Storage origin ([`StorageOrigin`])
/// - Owner-scoped idempotency receipt key ([`OwnerScopedKey`])
/// - Original source author ([`SourceAuthor`])
/// - Original source references ([`SourceReference`])
///
/// Note: Evidence status (claim truth/verification) and execution authority
/// (roles/permissions) are intentionally excluded from this slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenanceEnvelope {
    /// Authenticated owner identity, or explicitly unknown/legacy.
    pub owner: OwnerIdentity,
    /// Caller-asserted agent or runtime harness identity.
    pub actor: Option<AgentAttribution>,
    /// Server-assigned recording timestamp in UTC.
    pub recorded_at: RecordingTime,
    /// Storage origin (local or federated).
    pub origin: StorageOrigin,
    /// Optional owner-scoped operation / idempotency key.
    pub operation_id: Option<OwnerScopedKey>,
    /// Original source author, distinct from the submitting owner.
    pub source_author: Option<SourceAuthor>,
    /// Original source references (file paths, commit SHAs, URLs, citations).
    pub source_refs: Vec<SourceReference>,
}

/// The durable kinds of authenticated provenance changes.
///
/// This is deliberately an attribution taxonomy, not an evidence or
/// authorization state machine.  A deletion or invalidation records who did
/// it; it does not assert that the underlying content was false or that the
/// caller was entitled to do it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceAction {
    /// The first durable submission of a record.
    Created,
    /// A later authenticated change to an existing record.
    Modified,
    /// A duplicate or additional submission that retained the original creator.
    AdditionalSubmission,
    /// A hard deletion or attributed deletion event.
    Deleted,
    /// An invalidation event, with its evidence/date stored by the owning domain.
    Invalidated,
}

/// One authenticated provenance event retained with a durable record.
///
/// `owner` is the authenticated human identity at write time.  `agent` is a
/// separate caller assertion and must never be used as a substitute owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvenanceHistoryEntry {
    /// What happened to the record.
    pub action: ProvenanceAction,
    /// Authenticated owner responsible for this event, or explicit legacy unknown.
    pub owner: OwnerIdentity,
    /// Caller-asserted agent or harness, if supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentAttribution>,
    /// Credential identity authenticated by the transport (for example the HTTP
    /// token name), kept apart from the caller-asserted `agent`. Absent on
    /// events recorded before 0.3 and on local writes, which have no credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<AgentName>,
    /// Server-assigned time of the event.
    pub recorded_at: RecordingTime,
}

impl ProvenanceHistoryEntry {
    /// Construct an event using the server-assigned recording time.
    pub fn new(
        action: ProvenanceAction,
        owner: OwnerIdentity,
        recorded_at: RecordingTime,
    ) -> Self {
        Self { action, owner, agent: None, credential: None, recorded_at }
    }

    /// Attach a caller-asserted agent label.
    pub fn with_agent(mut self, agent: AgentAttribution) -> Self {
        self.agent = Some(agent);
        self
    }

    /// Attach the credential identity the transport authenticated.
    pub fn with_credential(mut self, credential: AgentName) -> Self {
        self.credential = Some(credential);
        self
    }

    /// Validate all nested provenance values at a persistence boundary.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        self.owner.validate()?;
        if let Some(agent) = &self.agent {
            agent.validate()?;
        }
        if let Some(credential) = &self.credential {
            credential.validate()?;
        }
        self.recorded_at.validate()
    }
}

fn require_provenance_action(
    entry: &ProvenanceHistoryEntry,
    field: &'static str,
    expected: ProvenanceAction,
) -> Result<(), ProvenanceError> {
    if entry.action != expected {
        return Err(ProvenanceError::InvalidProvenance(format!(
            "{field} must use action {expected:?}, got {:?}",
            entry.action
        )));
    }
    Ok(())
}

/// Full provenance retained by a persistent store.
///
/// This is the storage model: issuer and provider subject remain available for
/// audit, while [`ProvenanceResponse`] below is the intentionally redacted
/// model for ordinary shared reads.  `federated_original` is kept separate
/// from `authenticated_submitter`, so importing a remote record never makes
/// the local submitter appear to be its original creator.
///
/// A stored object may carry top-level members this build does not know, written by a newer
/// build. They are kept and written back unchanged (see [`Self::unknown_members`]); they are
/// never rejected, interpreted or reported to readers. A member nested inside a known member
/// is still strict: an unknown one there fails the read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "PersistedProvenanceWire")]
pub struct PersistedProvenance {
    /// Immutable creator attribution from the first durable submission.
    pub creator: ProvenanceHistoryEntry,
    /// Authenticated owner that submitted this copy to the local store.
    pub authenticated_submitter: OwnerIdentity,
    /// Original source author, when known independently of the submitter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_author: Option<SourceAuthor>,
    /// References to the original file, commit, URL, or citation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_refs: Vec<SourceReference>,
    /// Where the content was first filed (despite the historical field name,
    /// this is the content origin, not the palace holding this copy).
    pub storage_origin: StorageOrigin,
    /// Original federated provenance, if this record was copied from elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub federated_original: Option<FederatedOriginalProvenance>,
    /// Later modifiers and additional submissions, in append order. This is
    /// independently bounded by [`MAX_PROVENANCE_HISTORY`]; source references
    /// use the separate [`MAX_SOURCE_REFS`] bound.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<ProvenanceHistoryEntry>,
    /// Attributed deletion event, if the record was deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_by: Option<ProvenanceHistoryEntry>,
    /// Attributed invalidation event, if the record was invalidated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalidated_by: Option<ProvenanceHistoryEntry>,
    /// Top-level members of the stored object that this build does not know, by name. Not
    /// public, so that only a stored object can supply them: nothing in this build creates one.
    #[serde(flatten)]
    unknown_members: BTreeMap<String, serde_json::Value>,
}

// No `deny_unknown_fields`: `unknown_members` collects every member not named here.
#[derive(Debug, Deserialize)]
struct PersistedProvenanceWire {
    creator: ProvenanceHistoryEntry,
    authenticated_submitter: OwnerIdentity,
    #[serde(default)]
    source_author: Option<SourceAuthor>,
    #[serde(default)]
    source_refs: Vec<SourceReference>,
    storage_origin: StorageOrigin,
    #[serde(default)]
    federated_original: Option<FederatedOriginalProvenance>,
    #[serde(default)]
    history: Vec<ProvenanceHistoryEntry>,
    #[serde(default)]
    deleted_by: Option<ProvenanceHistoryEntry>,
    #[serde(default)]
    invalidated_by: Option<ProvenanceHistoryEntry>,
    #[serde(flatten)]
    unknown_members: BTreeMap<String, serde_json::Value>,
}

impl TryFrom<PersistedProvenanceWire> for PersistedProvenance {
    type Error = ProvenanceError;

    fn try_from(wire: PersistedProvenanceWire) -> Result<Self, Self::Error> {
        let mut value = Self::new(
            wire.creator,
            wire.authenticated_submitter,
            wire.source_author,
            wire.source_refs,
            wire.storage_origin,
            wire.federated_original,
            wire.history,
            wire.deleted_by,
            wire.invalidated_by,
        )?;
        value.unknown_members = wire.unknown_members;
        Ok(value)
    }
}

impl PersistedProvenance {
    /// Construct and validate durable provenance, including all collection
    /// bounds. Legacy records may pass an empty `history` collection.
    pub fn new(
        creator: ProvenanceHistoryEntry,
        authenticated_submitter: OwnerIdentity,
        source_author: Option<SourceAuthor>,
        source_refs: Vec<SourceReference>,
        storage_origin: StorageOrigin,
        federated_original: Option<FederatedOriginalProvenance>,
        history: Vec<ProvenanceHistoryEntry>,
        deleted_by: Option<ProvenanceHistoryEntry>,
        invalidated_by: Option<ProvenanceHistoryEntry>,
    ) -> Result<Self, ProvenanceError> {
        let value = Self {
            creator,
            authenticated_submitter,
            source_author,
            source_refs,
            storage_origin,
            federated_original,
            history,
            deleted_by,
            invalidated_by,
            unknown_members: BTreeMap::new(),
        };
        value.validate()?;
        Ok(value)
    }

    /// Top-level members of the stored object that this build does not know, by name, as a
    /// newer build wrote them. Empty for everything this build creates.
    ///
    /// They exist so that an older build can open a palace a newer build has written to: the
    /// row is read, and when it is written back (a move, a diary update, a KG invalidation)
    /// these members go with it unchanged. This build gives them no meaning, applies no
    /// bounds to them, and leaves them out of [`Self::response`] and every other reader shape.
    pub fn unknown_members(&self) -> &BTreeMap<String, serde_json::Value> {
        &self.unknown_members
    }

    /// Provenance for a record filed through this palace's own local interface
    /// (stdio MCP, the CLI, or mining): owner `local`, the caller-asserted agent
    /// label (when it is a valid [`AgentName`]), no credential, content origin `Local` with this
    /// palace's ID, and any source attribution the caller supplied.
    pub fn local_write(
        palace_id: &str,
        agent_label: &str,
        source_author: Option<&str>,
        source_refs: &[String],
        filed_at: OffsetDateTime,
    ) -> Result<Self, ProvenanceError> {
        let mut creator = ProvenanceHistoryEntry::new(
            ProvenanceAction::Created,
            OwnerIdentity::Local,
            RecordingTime::try_from(filed_at)?,
        );
        // `added_by` has never been length-bounded. A label that does not fit an
        // `AgentName` is left out here rather than failing the write; readers
        // then fall back to the row's verbatim `added_by` (still caller asserted).
        if let Ok(agent) = AgentAttribution::caller_asserted(agent_label) {
            creator = creator.with_agent(agent);
        }
        Self::new(
            creator,
            OwnerIdentity::Local,
            source_author.map(SourceAuthor::new).transpose()?,
            source_refs.iter().map(|reference| SourceReference::new(reference.as_str())).collect::<Result<Vec<_>, _>>()?,
            StorageOrigin::local(palace_id)?,
            None,
            Vec::new(),
            None,
            None,
        )
    }

    /// Append one validated modifier or additional-submission event.
    ///
    /// History is retained in full up to [`MAX_PROVENANCE_HISTORY`]. Once the
    /// bound is reached, the append is rejected and the existing history is
    /// left unchanged; entries are never silently discarded.
    pub fn append_history(
        &mut self,
        entry: ProvenanceHistoryEntry,
    ) -> Result<(), ProvenanceError> {
        if self.history.len() >= MAX_PROVENANCE_HISTORY {
            return Err(ProvenanceError::TooManyHistoryEntries {
                count: self.history.len() + 1,
                max: MAX_PROVENANCE_HISTORY,
            });
        }
        entry.validate()?;
        if !matches!(
            entry.action,
            ProvenanceAction::Modified | ProvenanceAction::AdditionalSubmission
        ) {
            return Err(ProvenanceError::InvalidProvenance(format!(
                "history entries must use action Modified or AdditionalSubmission, got {:?}",
                entry.action
            )));
        }
        self.history.push(entry);
        Ok(())
    }

    /// Validate nested values and the bounded history/reference collections.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        self.creator.validate()?;
        require_provenance_action(&self.creator, "creator", ProvenanceAction::Created)?;
        self.authenticated_submitter.validate()?;
        if let Some(author) = &self.source_author {
            author.validate()?;
        }
        if self.source_refs.len() > MAX_SOURCE_REFS {
            return Err(ProvenanceError::TooManySourceRefs {
                count: self.source_refs.len(),
                max: MAX_SOURCE_REFS,
            });
        }
        for reference in &self.source_refs {
            reference.validate()?;
        }
        self.storage_origin.validate()?;
        if let Some(original) = &self.federated_original {
            original.validate()?;
        }
        if self.history.len() > MAX_PROVENANCE_HISTORY {
            return Err(ProvenanceError::TooManyHistoryEntries {
                count: self.history.len(),
                max: MAX_PROVENANCE_HISTORY,
            });
        }
        for entry in &self.history {
            entry.validate()?;
            if !matches!(
                entry.action,
                ProvenanceAction::Modified | ProvenanceAction::AdditionalSubmission
            ) {
                return Err(ProvenanceError::InvalidProvenance(format!(
                    "history entries must use action Modified or AdditionalSubmission, got {:?}",
                    entry.action
                )));
            }
        }
        if let Some(entry) = &self.deleted_by {
            entry.validate()?;
            require_provenance_action(entry, "deleted_by", ProvenanceAction::Deleted)?;
        }
        if let Some(entry) = &self.invalidated_by {
            entry.validate()?;
            require_provenance_action(entry, "invalidated_by", ProvenanceAction::Invalidated)?;
        }
        Ok(())
    }

    /// Project full persistence metadata into the redacted shared response.
    pub fn response(&self) -> ProvenanceResponse {
        ProvenanceResponse {
            creator: OwnerSummary::from_identity(&self.creator.owner),
            authenticated_submitter: OwnerSummary::from_identity(&self.authenticated_submitter),
            creator_agent: self.creator.agent.clone(),
            creator_credential: self.creator.credential.clone(),
            source_author: self.source_author.clone(),
            source_refs: self.source_refs.clone(),
            storage_origin: self.storage_origin.clone(),
            federated_original: self.federated_original.as_ref().map(FederatedOriginalSummary::from),
            history: self.history.iter().map(ProvenanceResponseEvent::from).collect(),
            deleted_by: self.deleted_by.as_ref().map(ProvenanceResponseEvent::from),
            invalidated_by: self.invalidated_by.as_ref().map(ProvenanceResponseEvent::from),
        }
    }
}

/// Original provenance carried by a federated/imported record.
///
/// It is intentionally not folded into the local authenticated submitter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "FederatedOriginalProvenanceWire")]
pub struct FederatedOriginalProvenance {
    /// Origin node or remote palace identifier.
    pub origin: StorageOrigin,
    /// Identifier of the record at that origin, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_id: Option<String>,
    /// Original owner attribution, which may be explicitly unknown.
    pub creator: OwnerIdentity,
    /// Original source author, independent of both owners.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_author: Option<SourceAuthor>,
    /// Original source references.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_refs: Vec<SourceReference>,
    /// When the record was first filed at that origin, as the sender of a replica stated it
    /// (issue #212). Asserted, not authenticated. `None` when the sender stated none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filed_at: Option<RecordingTime>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FederatedOriginalProvenanceWire {
    origin: StorageOrigin,
    #[serde(default)]
    record_id: Option<String>,
    creator: OwnerIdentity,
    #[serde(default)]
    source_author: Option<SourceAuthor>,
    #[serde(default)]
    source_refs: Vec<SourceReference>,
    #[serde(default)]
    filed_at: Option<RecordingTime>,
}

impl TryFrom<FederatedOriginalProvenanceWire> for FederatedOriginalProvenance {
    type Error = String;

    fn try_from(wire: FederatedOriginalProvenanceWire) -> Result<Self, Self::Error> {
        let value = Self {
            origin: wire.origin,
            record_id: wire.record_id,
            creator: wire.creator,
            source_author: wire.source_author,
            source_refs: wire.source_refs,
            filed_at: wire.filed_at,
        };
        value.validate().map_err(|error| error.to_string())?;
        Ok(value)
    }
}

impl FederatedOriginalProvenance {
    /// Validate the federated provenance boundary.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        self.origin.validate()?;
        if !self.origin.is_federated() {
            return Err(ProvenanceError::InvalidProvenance(
                "federated_original.origin must be federated".to_string(),
            ));
        }
        if let Some(record_id) = &self.record_id {
            validate_record_id(record_id)?;
        }
        if self.record_id.as_deref() != self.origin.original_record_id() {
            return Err(ProvenanceError::InvalidProvenance(
                "federated_original.record_id must match origin.original_record_id".to_string(),
            ));
        }
        self.creator.validate()?;
        if let Some(author) = &self.source_author {
            author.validate()?;
        }
        if self.source_refs.len() > MAX_SOURCE_REFS {
            return Err(ProvenanceError::TooManySourceRefs {
                count: self.source_refs.len(),
                max: MAX_SOURCE_REFS,
            });
        }
        for reference in &self.source_refs {
            reference.validate()?;
        }
        if let Some(filed_at) = &self.filed_at {
            filed_at.validate()?;
        }
        Ok(())
    }
}

/// Redacted provenance returned in ordinary shared REST responses.
///
/// Provider issuer and subject are intentionally absent.  They remain in
/// [`PersistedProvenance`] for audit and owner scoping, but ordinary readers
/// receive only the stable owner ID and the email snapshot captured at write.
/// The authenticated owner, claimed agent, original source attribution, and
/// storage origin are separate dimensions. Evidence status and execution
/// authority are domain- and policy-level concerns, not claims made by this
/// attribution response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvenanceResponse {
    /// Immutable creator, with provider-sensitive fields redacted.
    pub creator: OwnerSummary,
    /// Owner that submitted the local copy, with provider-sensitive fields redacted.
    pub authenticated_submitter: OwnerSummary,
    /// Caller-asserted agent on the creation event, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_agent: Option<AgentAttribution>,
    /// Credential identity the transport authenticated on the creation event, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_credential: Option<AgentName>,
    /// Original source author and references.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_author: Option<SourceAuthor>,
    /// References to the original source, kept separate from the authenticated
    /// owner and from the storage origin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_refs: Vec<SourceReference>,
    /// Local/federated storage origin and original record ID, if any.
    pub storage_origin: StorageOrigin,
    /// Provenance attributed to the record before it was federated or imported,
    /// if this copy came from another palace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub federated_original: Option<FederatedOriginalSummary>,
    /// Later public attribution events, also redacted to owner ID/email.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<ProvenanceResponseEvent>,
    /// The authenticated owner and agent recorded for a deletion, if one occurred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_by: Option<ProvenanceResponseEvent>,
    /// The authenticated owner and agent recorded for an invalidation, if one occurred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalidated_by: Option<ProvenanceResponseEvent>,
}

/// Owner fields allowed in an ordinary shared response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerSummary {
    /// Stable owner identifier, or `None` for explicit legacy/unknown ownership.
    pub id: Option<OwnerId>,
    /// Email snapshot captured at write, when the owner was authenticated.
    pub email_at_write: Option<EmailAtWrite>,
    /// Explicitly distinguishes migrated legacy records from authenticated owners.
    pub status: OwnerSummaryStatus,
}

impl OwnerSummary {
    /// Redact provider issuer and subject while preserving explicit unknown status.
    pub fn from_identity(identity: &OwnerIdentity) -> Self {
        match identity {
            OwnerIdentity::Authenticated(owner) => Self {
                id: Some(owner.id.clone()),
                email_at_write: Some(owner.email_at_write.clone()),
                status: OwnerSummaryStatus::Authenticated,
            },
            OwnerIdentity::Unknown => Self {
                id: None,
                email_at_write: None,
                status: OwnerSummaryStatus::Unknown,
            },
            OwnerIdentity::Local => Self {
                id: None,
                email_at_write: None,
                status: OwnerSummaryStatus::Local,
            },
        }
    }
}

/// Public owner status; unknown is never inferred from an agent or source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerSummaryStatus {
    /// The response includes the stable owner ID and email captured at write time.
    Authenticated,
    /// The record predates authenticated ownership or otherwise has no known owner.
    /// This status is explicit and is never inferred from an agent or source author.
    Unknown,
    /// Filed through the palace's own local interface (stdio MCP or the CLI),
    /// with no account identity. Never inferred for rows written before 0.3.
    Local,
}

/// Redacted history entry for an ordinary shared response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvenanceResponseEvent {
    /// Kind of durable attribution event represented by this entry.
    pub action: ProvenanceAction,
    /// Authenticated owner at event time, or explicit legacy/unknown ownership.
    pub owner: OwnerSummary,
    /// Caller-asserted agent or harness, if supplied; this is not the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentAttribution>,
    /// Credential identity the transport authenticated for this event, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<AgentName>,
    /// Server-assigned UTC time at which the event was recorded.
    pub recorded_at: RecordingTime,
}

impl From<&ProvenanceHistoryEntry> for ProvenanceResponseEvent {
    fn from(entry: &ProvenanceHistoryEntry) -> Self {
        Self {
            action: entry.action,
            owner: OwnerSummary::from_identity(&entry.owner),
            agent: entry.agent.clone(),
            credential: entry.credential.clone(),
            recorded_at: entry.recorded_at,
        }
    }
}

/// Federated provenance summary safe for an ordinary shared response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederatedOriginalSummary {
    /// Federated origin that created the original record.
    pub origin: StorageOrigin,
    /// Original record identifier at that origin, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_id: Option<String>,
    /// Original creator, summarized without provider issuer or subject.
    pub creator: OwnerSummary,
    /// Author of the original source, distinct from both the creator and the
    /// authenticated owner that submitted this copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_author: Option<SourceAuthor>,
    /// References to the original source, separate from the storage origin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_refs: Vec<SourceReference>,
}

impl From<&FederatedOriginalProvenance> for FederatedOriginalSummary {
    fn from(original: &FederatedOriginalProvenance) -> Self {
        Self {
            origin: original.origin.clone(),
            record_id: original.record_id.clone(),
            creator: OwnerSummary::from_identity(&original.creator),
            source_author: original.source_author.clone(),
            source_refs: original.source_refs.clone(),
        }
    }
}

impl Serialize for ProvenanceEnvelope {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.validate().map_err(serde::ser::Error::custom)?;
        #[derive(Serialize)]
        struct RawEnvelopeRef<'a> {
            owner: &'a OwnerIdentity,
            #[serde(skip_serializing_if = "Option::is_none")]
            actor: Option<&'a AgentAttribution>,
            recorded_at: RecordingTime,
            origin: &'a StorageOrigin,
            #[serde(skip_serializing_if = "Option::is_none")]
            operation_id: Option<&'a OwnerScopedKey>,
            #[serde(skip_serializing_if = "Option::is_none")]
            source_author: Option<&'a SourceAuthor>,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            source_refs: &'a Vec<SourceReference>,
        }
        let raw = RawEnvelopeRef {
            owner: &self.owner,
            actor: self.actor.as_ref(),
            recorded_at: self.recorded_at,
            origin: &self.origin,
            operation_id: self.operation_id.as_ref(),
            source_author: self.source_author.as_ref(),
            source_refs: &self.source_refs,
        };
        raw.serialize(serializer)
    }
}

impl ProvenanceEnvelope {
    /// Create a new provenance envelope with mandatory core fields.
    pub fn new(owner: OwnerIdentity, recorded_at: RecordingTime, origin: StorageOrigin) -> Self {
        Self {
            owner,
            actor: None,
            recorded_at,
            origin,
            operation_id: None,
            source_author: None,
            source_refs: Vec::new(),
        }
    }

    /// Attach caller-asserted agent attribution.
    pub fn with_actor(mut self, actor: AgentAttribution) -> Self {
        self.actor = Some(actor);
        self
    }

    /// Attach owner-scoped operation / idempotency receipt key from raw string.
    ///
    /// Automatically normalizes the key (rejecting empty/whitespace-only values and bounding length)
    /// and scopes it to the envelope's authenticated owner identity (or legacy if unknown).
    pub fn with_operation_id(
        mut self,
        raw_key: impl Into<String>,
    ) -> Result<Self, ProvenanceError> {
        let key = OwnerScopedKey::new(self.owner.owner_id().cloned(), raw_key)?;
        self.operation_id = Some(key);
        Ok(self)
    }

    /// Attach explicit [`OwnerScopedKey`], validating that its owner scope matches this envelope.
    pub fn with_operation_key(mut self, key: OwnerScopedKey) -> Result<Self, ProvenanceError> {
        key.validate()?;
        self.check_owner_scope(&key)?;
        self.operation_id = Some(key);
        Ok(self)
    }

    /// Attach original source author.
    pub fn with_source_author(mut self, source_author: SourceAuthor) -> Self {
        self.source_author = Some(source_author);
        self
    }

    /// Attach original source references.
    pub fn with_source_refs(
        mut self,
        refs: Vec<SourceReference>,
    ) -> Result<Self, ProvenanceError> {
        if refs.len() > MAX_SOURCE_REFS {
            return Err(ProvenanceError::TooManySourceRefs {
                count: refs.len(),
                max: MAX_SOURCE_REFS,
            });
        }
        for r in &refs {
            r.validate()?;
        }
        self.source_refs = refs;
        Ok(self)
    }

    /// View the owner-scoped operation key, if present.
    pub fn operation_id(&self) -> Option<&OwnerScopedKey> {
        self.operation_id.as_ref()
    }

    fn check_owner_scope(&self, key: &OwnerScopedKey) -> Result<(), ProvenanceError> {
        match (&self.owner, key.owner_id()) {
            (OwnerIdentity::Authenticated(owner), Some(op_owner)) => {
                if &owner.id != op_owner {
                    return Err(ProvenanceError::OwnerScopeMismatch {
                        expected: owner.id.to_string(),
                        actual: op_owner.to_string(),
                    });
                }
            }
            (OwnerIdentity::Authenticated(owner), None) => {
                return Err(ProvenanceError::OwnerScopeMismatch {
                    expected: owner.id.to_string(),
                    actual: "unscoped/legacy".to_string(),
                });
            }
            (OwnerIdentity::Unknown, Some(op_owner)) => {
                return Err(ProvenanceError::OwnerScopeMismatch {
                    expected: "unknown".to_string(),
                    actual: op_owner.to_string(),
                });
            }
            (OwnerIdentity::Local, Some(op_owner)) => {
                return Err(ProvenanceError::OwnerScopeMismatch {
                    expected: "local".to_string(),
                    actual: op_owner.to_string(),
                });
            }
            (OwnerIdentity::Unknown | OwnerIdentity::Local, None) => {}
        }
        Ok(())
    }

    /// Validate the envelope's bounded constraints, storage origin, and owner-scoping invariants.
    pub fn validate(&self) -> Result<(), ProvenanceError> {
        self.owner.validate()?;
        if let Some(ref actor) = self.actor {
            actor.validate()?;
        }
        self.recorded_at.validate()?;
        self.origin.validate()?;
        if self.source_refs.len() > MAX_SOURCE_REFS {
            return Err(ProvenanceError::TooManySourceRefs {
                count: self.source_refs.len(),
                max: MAX_SOURCE_REFS,
            });
        }
        for r in &self.source_refs {
            r.validate()?;
        }
        if let Some(ref author) = self.source_author {
            author.validate()?;
        }
        if let Some(ref key) = self.operation_id {
            key.validate()?;
            self.check_owner_scope(key)?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProvenanceEnvelope {
    owner: OwnerIdentity,
    #[serde(default)]
    actor: Option<AgentAttribution>,
    recorded_at: RecordingTime,
    origin: StorageOrigin,
    #[serde(default)]
    operation_id: Option<OwnerScopedKey>,
    #[serde(default)]
    source_author: Option<SourceAuthor>,
    #[serde(default)]
    source_refs: Vec<SourceReference>,
}

impl<'de> Deserialize<'de> for ProvenanceEnvelope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawProvenanceEnvelope::deserialize(deserializer)?;
        let mut envelope = ProvenanceEnvelope::new(raw.owner, raw.recorded_at, raw.origin);
        if let Some(actor) = raw.actor {
            envelope = envelope.with_actor(actor);
        }
        if let Some(op) = raw.operation_id {
            // Do not infer authenticated ownership from an unscoped wire key.
            // In particular, this keeps owner-less, `legacy:`, and `unknown:`
            // keys ambiguous instead of fabricating an owner during restore.
            // `with_operation_key` rejects that ambiguity for authenticated
            // envelopes and preserves it for genuinely unknown owners.
            envelope = envelope.with_operation_key(op).map_err(de::Error::custom)?;
        }
        if let Some(source_author) = raw.source_author {
            envelope = envelope.with_source_author(source_author);
        }
        if !raw.source_refs.is_empty() {
            envelope = envelope.with_source_refs(raw.source_refs).map_err(de::Error::custom)?;
        }
        envelope.validate().map_err(de::Error::custom)?;
        Ok(envelope)
    }
}

/// Reject unauthenticated owner claims originating from writable request payloads.
///
/// In accordance with the Demo Hub design invariant:
/// "Never accept authenticated owner claims from writable request fields."
/// Caller payloads must never specify or override `owner` fields.
pub fn reject_payload_owner_claim<T>(claimed: Option<T>) -> Result<(), ProvenanceError> {
    if claimed.is_some() {
        Err(ProvenanceError::UnauthenticatedOwnerClaim(
            "owner identity must be established via authenticated token context, not request payload".to_string(),
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn owner_id_validation_and_bounds() {
        let valid = OwnerId::new("usr_01J8Y9K2E4").unwrap();
        assert_eq!(valid.as_str(), "usr_01J8Y9K2E4");
        assert_eq!(valid.to_string(), "usr_01J8Y9K2E4");

        assert_eq!(
            OwnerId::new("").unwrap_err(),
            ProvenanceError::EmptyField { field: "owner_id" }
        );

        let long_id = "a".repeat(MAX_OWNER_ID_CHARS + 1);
        assert_eq!(
            OwnerId::new(long_id).unwrap_err(),
            ProvenanceError::ValueTooLong {
                field: "owner_id",
                len: MAX_OWNER_ID_CHARS + 1,
                max: MAX_OWNER_ID_CHARS,
            }
        );

        assert!(matches!(
            OwnerId::new("user with space").unwrap_err(),
            ProvenanceError::InvalidCharacter { field: "owner_id", ch: ' ' }
        ));
    }

    #[test]
    fn issuer_and_subject_validation() {
        let issuer = Issuer::new("https://accounts.google.com").unwrap();
        assert_eq!(issuer.as_str(), "https://accounts.google.com");

        let subject = Subject::new("104928190283019283019").unwrap();
        assert_eq!(subject.as_str(), "104928190283019283019");

        let binding = SubjectBinding::new(issuer, subject);
        assert_eq!(binding.issuer.as_str(), "https://accounts.google.com");
        assert_eq!(binding.subject.as_str(), "104928190283019283019");

        assert_eq!(
            Issuer::new("").unwrap_err(),
            ProvenanceError::EmptyField { field: "issuer" }
        );
        assert_eq!(
            Subject::new("").unwrap_err(),
            ProvenanceError::EmptyField { field: "subject" }
        );
    }

    #[test]
    fn email_at_write_validation() {
        let email = EmailAtWrite::new("writer@example.com").unwrap();
        assert_eq!(email.as_str(), "writer@example.com");

        assert!(EmailAtWrite::new("invalid-no-at").is_err());
        assert!(EmailAtWrite::new("@example.com").is_err());
        assert!(EmailAtWrite::new("writer@").is_err());
        assert!(EmailAtWrite::new("writer@.com").is_err());
        assert!(EmailAtWrite::new("has space@example.com").is_err());
        assert!(EmailAtWrite::new("").is_err());
    }

    #[test]
    fn authenticated_owner_wire_json() {
        let owner = AuthenticatedOwner::parse(
            "usr_01J8Y",
            "https://accounts.google.com",
            "104928190283019283019",
            "tester@example.com",
        )
        .unwrap();

        let serialized = serde_json::to_string(&owner).unwrap();
        assert_eq!(
            serialized,
            r#"{"id":"usr_01J8Y","issuer":"https://accounts.google.com","subject":"104928190283019283019","email_at_write":"tester@example.com"}"#
        );

        let roundtrip: AuthenticatedOwner = serde_json::from_str(&serialized).unwrap();
        assert_eq!(roundtrip, owner);
    }

    #[test]
    fn owner_identity_wire_compatibility() {
        // Unknown representation
        let unknown = OwnerIdentity::Unknown;
        let unknown_json = serde_json::to_string(&unknown).unwrap();
        assert_eq!(unknown_json, r#"{"status":"unknown"}"#);

        let from_unknown_status: OwnerIdentity =
            serde_json::from_str(r#"{"status":"unknown"}"#).unwrap();
        assert_eq!(from_unknown_status, OwnerIdentity::Unknown);

        let from_null: OwnerIdentity = serde_json::from_str("null").unwrap();
        assert_eq!(from_null, OwnerIdentity::Unknown);

        // Authenticated representation
        let owner = AuthenticatedOwner::parse(
            "usr_01J8Y",
            "https://accounts.google.com",
            "104928190283019283019",
            "tester@example.com",
        )
        .unwrap();
        let authenticated = OwnerIdentity::Authenticated(owner.clone());

        let auth_json = serde_json::to_string(&authenticated).unwrap();
        assert_eq!(
            auth_json,
            r#"{"id":"usr_01J8Y","issuer":"https://accounts.google.com","subject":"104928190283019283019","email_at_write":"tester@example.com"}"#
        );

        let from_bare: OwnerIdentity = serde_json::from_str(&auth_json).unwrap();
        assert_eq!(from_bare, OwnerIdentity::Authenticated(owner.clone()));

        let from_tagged: OwnerIdentity = serde_json::from_str(
            r#"{"status":"authenticated","id":"usr_01J8Y","issuer":"https://accounts.google.com","subject":"104928190283019283019","email_at_write":"tester@example.com"}"#,
        )
        .unwrap();
        assert_eq!(from_tagged, OwnerIdentity::Authenticated(owner));
    }

    #[test]
    fn agent_attribution_validation_and_serde() {
        let actor = AgentAttribution::caller_asserted("codex").unwrap();
        assert_eq!(actor.agent_name.as_str(), "codex");
        assert_eq!(actor.assurance, AgentAssurance::CallerAsserted);

        let json = serde_json::to_string(&actor).unwrap();
        assert_eq!(json, r#"{"agent_name":"codex","assurance":"caller_asserted"}"#);

        let parsed: AgentAttribution = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, actor);
    }

    #[test]
    fn source_author_and_references() {
        let author = SourceAuthor::new("Alice <alice@example.com>").unwrap();
        assert_eq!(author.as_str(), "Alice <alice@example.com>");

        let source_ref = SourceReference::new("crates/agentpalace-core/src/lib.rs").unwrap();
        assert_eq!(source_ref.as_str(), "crates/agentpalace-core/src/lib.rs");

        assert!(SourceAuthor::new("   ").is_err());
        assert!(SourceReference::new("\t").is_err());
    }

    #[test]
    fn storage_origin_local_and_federated() {
        let local_def = StorageOrigin::local_default();
        assert!(local_def.is_local());
        assert!(!local_def.is_federated());
        assert_eq!(local_def.origin_id(), "local");

        let local_actuarius = StorageOrigin::local("actuarius").unwrap();
        assert_eq!(local_actuarius.origin_id(), "actuarius");
        assert_eq!(
            serde_json::to_string(&local_actuarius).unwrap(),
            r#"{"kind":"local","origin_id":"actuarius"}"#
        );

        let fed = StorageOrigin::federated("https://remote.palace", Some("rec_42".to_string()))
            .unwrap();
        assert!(fed.is_federated());
        assert!(!fed.is_local());
        assert_eq!(fed.origin_id(), "https://remote.palace");
        assert_eq!(
            serde_json::to_string(&fed).unwrap(),
            r#"{"kind":"federated","origin_id":"https://remote.palace","original_record_id":"rec_42"}"#
        );
    }

    #[test]
    fn recording_time_rfc3339() {
        let ts = RecordingTime::from_rfc3339("2026-09-17T11:04:27Z").unwrap();
        assert_eq!(ts.to_rfc3339().unwrap(), "2026-09-17T11:04:27Z");
        assert_eq!(ts.to_string(), "2026-09-17T11:04:27Z");

        let json = serde_json::to_string(&ts).unwrap();
        assert_eq!(json, r#""2026-09-17T11:04:27Z""#);

        let parsed: RecordingTime = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, ts);

        assert!(RecordingTime::from_rfc3339("invalid-date").is_err());
        assert!(RecordingTime::from_rfc3339("").is_err());
    }

    #[test]
    fn recording_time_boundary_and_range_validation() {
        // Legitimate Unix epoch (1970-01-01T00:00:00Z) formats and serializes correctly
        let epoch = RecordingTime::from_offset_date_time(OffsetDateTime::UNIX_EPOCH).unwrap();
        assert_eq!(epoch.to_rfc3339().unwrap(), "1970-01-01T00:00:00Z");
        assert_eq!(epoch.to_string(), "1970-01-01T00:00:00Z");
        assert_eq!(
            serde_json::to_string(&epoch).unwrap(),
            r#""1970-01-01T00:00:00Z""#
        );

        // Lower boundary: year 0000 UTC
        let min_dt = time::Date::from_calendar_date(0, time::Month::January, 1)
            .unwrap()
            .midnight()
            .assume_utc();
        let min_rt = RecordingTime::from_offset_date_time(min_dt).unwrap();
        assert_eq!(min_rt.to_rfc3339().unwrap(), "0000-01-01T00:00:00Z");
        assert_ne!(min_rt.to_rfc3339().unwrap(), "1970-01-01T00:00:00Z");

        // Upper boundary: year 9999 UTC
        let max_dt = time::Date::from_calendar_date(9999, time::Month::December, 31)
            .unwrap()
            .with_time(time::Time::from_hms(23, 59, 59).unwrap())
            .assume_utc();
        let max_rt = RecordingTime::from_offset_date_time(max_dt).unwrap();
        assert_eq!(max_rt.to_rfc3339().unwrap(), "9999-12-31T23:59:59Z");
        assert_ne!(max_rt.to_rfc3339().unwrap(), "1970-01-01T00:00:00Z");

        // Negative year (year -1 / 1 BCE) must be rejected
        let neg_year_dt = time::Date::from_calendar_date(-1, time::Month::December, 31)
            .unwrap()
            .midnight()
            .assume_utc();
        let neg_err = RecordingTime::from_offset_date_time(neg_year_dt).unwrap_err();
        assert!(matches!(neg_err, ProvenanceError::InvalidRecordingTime(_)));
        assert!(RecordingTime::try_from(neg_year_dt).is_err());

        // Constructible offset-crossing: local year 0000 with positive offset shifting into UTC year -1
        let shift_neg_offset = time::UtcOffset::from_whole_seconds(3600).unwrap();
        let shift_neg_dt = time::Date::from_calendar_date(0, time::Month::January, 1)
            .unwrap()
            .with_time(time::Time::from_hms(0, 30, 0).unwrap())
            .assume_offset(shift_neg_offset);
        let shift_neg_err = RecordingTime::from_offset_date_time(shift_neg_dt).unwrap_err();
        assert!(matches!(shift_neg_err, ProvenanceError::InvalidRecordingTime(_)));
        assert!(RecordingTime::try_from(shift_neg_dt).is_err());

        // Constructible offset-crossing: local year 9999 with negative offset shifting into UTC year 10000
        let shift_pos_offset = time::UtcOffset::from_whole_seconds(-3600).unwrap();
        let shift_pos_dt = time::Date::from_calendar_date(9999, time::Month::December, 31)
            .unwrap()
            .with_time(time::Time::from_hms(23, 30, 0).unwrap())
            .assume_offset(shift_pos_offset);
        let shift_pos_err = RecordingTime::from_offset_date_time(shift_pos_dt).unwrap_err();
        assert!(matches!(shift_pos_err, ProvenanceError::InvalidRecordingTime(_)));
        assert!(RecordingTime::try_from(shift_pos_dt).is_err());

        // Parsed RFC 3339 timezone shift that pushes UTC into year -1 must be rejected
        // 0000-01-01T00:30:00+01:00 is -0001-12-31T23:30:00Z in UTC
        let shift_neg = RecordingTime::from_rfc3339("0000-01-01T00:30:00+01:00");
        assert!(shift_neg.is_err(), "Must reject RFC 3339 shifting into negative UTC year");

        // Parsed RFC 3339 timezone shift that pushes UTC into year 10000 must be rejected
        // 9999-12-31T23:30:00-01:00 is 10000-01-01T00:30:00Z in UTC
        let shift_pos = RecordingTime::from_rfc3339("9999-12-31T23:30:00-01:00");
        assert!(shift_pos.is_err(), "Must reject RFC 3339 shifting into 5-digit UTC year");

        // Serde deserialization must reject out-of-range timestamps rather than defaulting to 1970-01-01
        assert!(serde_json::from_str::<RecordingTime>(r#""-0001-12-31T23:59:59Z""#).is_err());
        assert!(serde_json::from_str::<RecordingTime>(r#""0000-01-01T00:30:00+01:00""#).is_err());
        assert!(serde_json::from_str::<RecordingTime>(r#""10000-01-01T00:00:00Z""#).is_err());
        assert!(serde_json::from_str::<RecordingTime>(r#""9999-12-31T23:30:00-01:00""#).is_err());

        // now_utc produces a valid RFC 3339 timestamp that formats without fallback
        let now = RecordingTime::now_utc().unwrap();
        let formatted = now.to_rfc3339().unwrap();
        assert!(formatted.ends_with('Z'));
        assert_ne!(formatted, "1970-01-01T00:00:00Z");
    }

    #[test]
    fn recording_time_wire_and_persistence_paths_preserve_boundaries() {
        let lower = RecordingTime::from_rfc3339("0000-01-01T00:00:00Z").unwrap();
        let upper = RecordingTime::from_rfc3339("9999-12-31T23:59:59Z").unwrap();

        for recording_time in [lower, upper] {
            let wire = serde_json::to_string(&recording_time).unwrap();
            let decoded: RecordingTime = serde_json::from_str(&wire).unwrap();
            assert_eq!(decoded, recording_time);

            let envelope = ProvenanceEnvelope::new(
                OwnerIdentity::unknown(),
                recording_time,
                StorageOrigin::local_default(),
            );
            let persisted = serde_json::to_string(&envelope).unwrap();
            let restored: ProvenanceEnvelope = serde_json::from_str(&persisted).unwrap();
            assert_eq!(restored.recorded_at, recording_time);
        }
    }

    #[test]
    fn recording_time_propagates_serializer_errors_without_epoch_fallback() {
        struct FailingWriter;

        impl std::io::Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "test writer failure",
                ))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let recording_time = RecordingTime::from_rfc3339("0000-01-01T00:00:00Z").unwrap();
        let error = serde_json::to_writer(FailingWriter, &recording_time).unwrap_err();
        assert!(error.is_io());
        assert!(error.to_string().contains("test writer failure"));
    }

    #[test]
    fn owner_scoped_key_generation_and_serde() {
        let owner_id = OwnerId::new("usr_01J8Y").unwrap();
        let key = OwnerScopedKey::new(Some(owner_id.clone()), "op_add_drawer_1").unwrap();
        assert_eq!(key.composite_key(), "usr_01J8Y:op_add_drawer_1");
        assert_eq!(key.raw_key(), "op_add_drawer_1");
        assert_eq!(key.owner_id(), Some(&owner_id));

        let legacy_key = OwnerScopedKey::new(None, "op_legacy_2").unwrap();
        assert_eq!(legacy_key.composite_key(), "legacy:op_legacy_2");
        assert_eq!(legacy_key.raw_key(), "op_legacy_2");
        assert_eq!(legacy_key.owner_id(), None);

        // Deserialization from struct
        let json_struct = r#"{"owner_id":"usr_01J8Y","raw_key":"op_add_drawer_1"}"#;
        let from_struct: OwnerScopedKey = serde_json::from_str(json_struct).unwrap();
        assert_eq!(from_struct, key);

        // Deserialization from scoped string
        let from_str: OwnerScopedKey = serde_json::from_str(r#""usr_01J8Y:op_add_drawer_1""#).unwrap();
        assert_eq!(from_str, key);

        // Deserialization from legacy string
        let from_legacy_str: OwnerScopedKey = serde_json::from_str(r#""legacy:op_legacy_2""#).unwrap();
        assert_eq!(from_legacy_str, legacy_key);
    }

    #[test]
    fn provenance_envelope_full_flow() {
        let owner = AuthenticatedOwner::parse(
            "usr_01J8Y",
            "https://accounts.google.com",
            "104928190283019283019",
            "tester@example.com",
        )
        .unwrap();
        let recorded_at = RecordingTime::from_rfc3339("2026-09-17T11:04:27Z").unwrap();
        let origin = StorageOrigin::local_default();

        let envelope = ProvenanceEnvelope::new(owner.into(), recorded_at, origin)
            .with_actor(AgentAttribution::caller_asserted("codex").unwrap())
            .with_operation_id("owner-scoped-idempotency-key")
            .unwrap()
            .with_source_author(SourceAuthor::new("Bob").unwrap())
            .with_source_refs(vec![SourceReference::new("git:commit:910be1b").unwrap()])
            .unwrap();

        envelope.validate().unwrap();

        let json = serde_json::to_string(&envelope).unwrap();
        let deserialized: ProvenanceEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, envelope);
        assert!(deserialized.owner.is_authenticated());
        assert_eq!(deserialized.actor.as_ref().unwrap().agent_name.as_str(), "codex");
        let op = deserialized.operation_id().unwrap();
        assert_eq!(op.raw_key(), "owner-scoped-idempotency-key");
        assert_eq!(op.composite_key(), "usr_01J8Y:owner-scoped-idempotency-key");
    }

    #[test]
    fn reject_payload_owner_claim_enforces_server_side_attribution() {
        assert!(reject_payload_owner_claim::<String>(None).is_ok());
        assert!(matches!(
            reject_payload_owner_claim(Some("spoofed_owner")),
            Err(ProvenanceError::UnauthenticatedOwnerClaim(_))
        ));
    }

    // ─── Negative Wire-Format Validation Tests ─────────────────────────────────

    #[test]
    fn negative_wire_owner_id_validation() {
        // Empty string
        assert!(serde_json::from_str::<OwnerId>(r#""""#).is_err());
        // Oversized (> 128)
        let long_id = format!(r#""{}""#, "a".repeat(MAX_OWNER_ID_CHARS + 1));
        assert!(serde_json::from_str::<OwnerId>(&long_id).is_err());
        // Invalid characters
        assert!(serde_json::from_str::<OwnerId>(r#""usr with space""#).is_err());
        assert!(serde_json::from_str::<OwnerId>(r#""usr@invalid""#).is_err());
    }

    #[test]
    fn negative_wire_issuer_and_subject_validation() {
        // Issuer empty
        assert!(serde_json::from_str::<Issuer>(r#""""#).is_err());
        // Issuer oversized (> 256)
        let long_issuer = format!(r#""https://example.com/{}""#, "a".repeat(MAX_ISSUER_CHARS));
        assert!(serde_json::from_str::<Issuer>(&long_issuer).is_err());
        // Issuer non-graphic / whitespace
        assert!(serde_json::from_str::<Issuer>(r#""https://exam ple.com""#).is_err());

        // Subject empty
        assert!(serde_json::from_str::<Subject>(r#""""#).is_err());
        // Subject oversized (> 256)
        let long_sub = format!(r#""{}""#, "a".repeat(MAX_SUBJECT_CHARS + 1));
        assert!(serde_json::from_str::<Subject>(&long_sub).is_err());
        // Subject non-graphic / whitespace
        assert!(serde_json::from_str::<Subject>(r#""sub with space""#).is_err());
    }

    #[test]
    fn negative_wire_email_at_write_validation() {
        // Empty string
        assert!(serde_json::from_str::<EmailAtWrite>(r#""""#).is_err());
        // Whitespace only
        assert!(serde_json::from_str::<EmailAtWrite>(r#""   ""#).is_err());
        // Missing @
        assert!(serde_json::from_str::<EmailAtWrite>(r#""not-an-email""#).is_err());
        // Missing local part
        assert!(serde_json::from_str::<EmailAtWrite>(r#""@example.com""#).is_err());
        // Missing domain
        assert!(serde_json::from_str::<EmailAtWrite>(r#""user@""#).is_err());
        // Domain starts with dot
        assert!(serde_json::from_str::<EmailAtWrite>(r#""user@.com""#).is_err());
        // Oversized (> 254)
        let long_email = format!(r#""user@{}""#, "a".repeat(MAX_EMAIL_CHARS));
        assert!(serde_json::from_str::<EmailAtWrite>(&long_email).is_err());
    }

    #[test]
    fn negative_wire_agent_name_validation() {
        // Empty string
        assert!(serde_json::from_str::<AgentName>(r#""""#).is_err());
        // Whitespace
        assert!(serde_json::from_str::<AgentName>(r#""agent name""#).is_err());
        // Invalid characters
        assert!(serde_json::from_str::<AgentName>(r#""agent!""#).is_err());
        // Oversized (> 128)
        let long_name = format!(r#""{}""#, "a".repeat(MAX_AGENT_NAME_CHARS + 1));
        assert!(serde_json::from_str::<AgentName>(&long_name).is_err());
    }

    #[test]
    fn negative_wire_source_author_and_reference_validation() {
        // SourceAuthor empty or whitespace
        assert!(serde_json::from_str::<SourceAuthor>(r#""""#).is_err());
        assert!(serde_json::from_str::<SourceAuthor>(r#""   ""#).is_err());
        // SourceAuthor control character
        assert!(serde_json::from_str::<SourceAuthor>(r#""Alice\u0000Bob""#).is_err());
        // SourceAuthor oversized (> 256)
        let long_author = format!(r#""{}""#, "a".repeat(MAX_SOURCE_AUTHOR_CHARS + 1));
        assert!(serde_json::from_str::<SourceAuthor>(&long_author).is_err());

        // SourceReference empty or whitespace
        assert!(serde_json::from_str::<SourceReference>(r#""""#).is_err());
        assert!(serde_json::from_str::<SourceReference>(r#"" \t ""#).is_err());
        // SourceReference control char
        assert!(serde_json::from_str::<SourceReference>(r#""path/\u0001/file""#).is_err());
        // SourceReference oversized (> 2048)
        let long_ref = format!(r#""{}""#, "a".repeat(MAX_SOURCE_REF_CHARS + 1));
        assert!(serde_json::from_str::<SourceReference>(&long_ref).is_err());
    }

    #[test]
    fn negative_wire_storage_origin_validation() {
        // Local with empty origin_id
        assert!(serde_json::from_str::<StorageOrigin>(r#"{"kind":"local","origin_id":""}"#).is_err());
        // Local with whitespace origin_id
        assert!(serde_json::from_str::<StorageOrigin>(r#"{"kind":"local","origin_id":"has space"}"#).is_err());
        // Local oversized origin_id (> 256)
        let long_id = "a".repeat(MAX_ORIGIN_ID_CHARS + 1);
        let json = format!(r#"{{"kind":"local","origin_id":"{long_id}"}}"#);
        assert!(serde_json::from_str::<StorageOrigin>(&json).is_err());

        // Federated with empty origin_id
        assert!(serde_json::from_str::<StorageOrigin>(r#"{"kind":"federated","origin_id":""}"#).is_err());
        // Federated with oversized original_record_id (> 256)
        let long_rec = "r".repeat(MAX_RECORD_ID_CHARS + 1);
        let fed_json = format!(r#"{{"kind":"federated","origin_id":"https://remote.palace","original_record_id":"{long_rec}"}}"#);
        assert!(serde_json::from_str::<StorageOrigin>(&fed_json).is_err());
    }

    #[test]
    fn negative_wire_owner_scoped_key_validation() {
        // Struct with empty raw_key
        assert!(serde_json::from_str::<OwnerScopedKey>(r#"{"raw_key":""}"#).is_err());
        // Struct with whitespace raw_key
        assert!(serde_json::from_str::<OwnerScopedKey>(r#"{"raw_key":"   "}"#).is_err());
        // Struct with oversized raw_key (> 128)
        let long_key = "k".repeat(MAX_OPERATION_ID_CHARS + 1);
        let json = format!(r#"{{"raw_key":"{long_key}"}}"#);
        assert!(serde_json::from_str::<OwnerScopedKey>(&json).is_err());

        // String with empty value
        assert!(serde_json::from_str::<OwnerScopedKey>(r#""""#).is_err());
        // String with whitespace
        assert!(serde_json::from_str::<OwnerScopedKey>(r#""   ""#).is_err());
        // String with oversized value
        let str_json = format!(r#""{long_key}""#);
        assert!(serde_json::from_str::<OwnerScopedKey>(&str_json).is_err());
        // Control characters are not valid operation / receipt keys.
        assert!(serde_json::from_str::<OwnerScopedKey>(r#""op\u0000id""#).is_err());
    }

    #[test]
    fn negative_wire_provenance_envelope_operation_id_validation() {
        let base_json = r#"{
            "owner": {"status": "unknown"},
            "recorded_at": "2026-09-17T11:04:27Z",
            "origin": {"kind": "local", "origin_id": "local"},
            "operation_id": "   "
        }"#;
        // Whitespace operation_id must be rejected
        assert!(serde_json::from_str::<ProvenanceEnvelope>(base_json).is_err());

        let empty_json = r#"{
            "owner": {"status": "unknown"},
            "recorded_at": "2026-09-17T11:04:27Z",
            "origin": {"kind": "local", "origin_id": "local"},
            "operation_id": ""
        }"#;
        // Empty operation_id must be rejected
        assert!(serde_json::from_str::<ProvenanceEnvelope>(empty_json).is_err());

        let long_op = "x".repeat(MAX_OPERATION_ID_CHARS + 1);
        let oversized_json = format!(r#"{{
            "owner": {{"status": "unknown"}},
            "recorded_at": "2026-09-17T11:04:27Z",
            "origin": {{"kind": "local", "origin_id": "local"}},
            "operation_id": "{long_op}"
        }}"#);
        // Oversized operation_id must be rejected
        assert!(serde_json::from_str::<ProvenanceEnvelope>(&oversized_json).is_err());
    }

    #[test]
    fn negative_wire_provenance_envelope_owner_scope_mismatch() {
        // Authenticated owner with operation_id claiming a different owner_id
        let mismatch_json = r#"{
            "owner": {
                "id": "usr_01J8Y",
                "issuer": "https://accounts.google.com",
                "subject": "104928190283019283019",
                "email_at_write": "tester@example.com"
            },
            "recorded_at": "2026-09-17T11:04:27Z",
            "origin": {"kind": "local", "origin_id": "local"},
            "operation_id": {
                "owner_id": "usr_other_hacker",
                "raw_key": "op_steal"
            }
        }"#;
        assert!(serde_json::from_str::<ProvenanceEnvelope>(mismatch_json).is_err());

        // Unknown owner with operation_id claiming an authenticated owner_id
        let unknown_with_auth_op = r#"{
            "owner": {"status": "unknown"},
            "recorded_at": "2026-09-17T11:04:27Z",
            "origin": {"kind": "local", "origin_id": "local"},
            "operation_id": {
                "owner_id": "usr_claimed",
                "raw_key": "op_legacy"
            }
        }"#;
        assert!(serde_json::from_str::<ProvenanceEnvelope>(unknown_with_auth_op).is_err());
    }

    #[test]
    fn authenticated_envelope_rejects_ambiguous_operation_keys() {
        let owner = r#"{
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#;

        for operation_id in [
            r#""op_ownerless""#,
            r#""legacy:op_legacy""#,
            r#""unknown:op_unknown""#,
        ] {
            let json = format!(
                r#"{{
                    "owner": {owner},
                    "recorded_at": "2026-09-17T11:04:27Z",
                    "origin": {{"kind": "local", "origin_id": "local"}},
                    "operation_id": {operation_id}
                }}"#
            );
            assert!(
                serde_json::from_str::<ProvenanceEnvelope>(&json).is_err(),
                "authenticated envelope must reject ambiguous operation key {operation_id}"
            );
        }

        let ownerless_object = format!(
            r#"{{
                "owner": {owner},
                "recorded_at": "2026-09-17T11:04:27Z",
                "origin": {{"kind": "local", "origin_id": "local"}},
                "operation_id": {{"raw_key": "op_ownerless"}}
            }}"#
        );
        assert!(serde_json::from_str::<ProvenanceEnvelope>(&ownerless_object).is_err());
    }

    #[test]
    fn unknown_envelope_preserves_ambiguous_operation_keys() {
        for operation_id in [
            r#""op_ownerless""#,
            r#""legacy:op_legacy""#,
            r#""unknown:op_unknown""#,
            r#"{"raw_key":"op_ownerless_object"}"#,
        ] {
            let json = format!(
                r#"{{
                    "owner": {{"status": "unknown"}},
                    "recorded_at": "2026-09-17T11:04:27Z",
                    "origin": {{"kind": "local", "origin_id": "local"}},
                    "operation_id": {operation_id}
                }}"#
            );
            let envelope: ProvenanceEnvelope = serde_json::from_str(&json).unwrap();
            assert!(envelope.owner.owner_id().is_none());
            let key = envelope.operation_id().unwrap();
            assert_eq!(key.owner_id(), None);
            assert!(!key.is_authenticated());
        }
    }

    #[test]
    fn negative_wire_provenance_envelope_source_refs_bound() {
        let refs: Vec<String> = (0..=MAX_SOURCE_REFS)
            .map(|i| format!(r#""ref_{i}""#))
            .collect();
        let refs_json = refs.join(",");
        let json = format!(r#"{{
            "owner": {{"status": "unknown"}},
            "recorded_at": "2026-09-17T11:04:27Z",
            "origin": {{"kind": "local", "origin_id": "local"}},
            "source_refs": [{refs_json}]
        }}"#);
        // Exceeds MAX_SOURCE_REFS (128) -> deserialization must fail
        assert!(serde_json::from_str::<ProvenanceEnvelope>(&json).is_err());
    }

    #[test]
    fn builder_rejects_empty_and_whitespace_operation_id() {
        let owner = OwnerIdentity::Unknown;
        let recorded_at = RecordingTime::from_rfc3339("2026-09-17T11:04:27Z").unwrap();
        let origin = StorageOrigin::local_default();
        let envelope = ProvenanceEnvelope::new(owner, recorded_at, origin);

        assert!(matches!(
            envelope.clone().with_operation_id(""),
            Err(ProvenanceError::EmptyField { field: "raw_key" })
        ));
        assert!(matches!(
            envelope.clone().with_operation_id("   "),
            Err(ProvenanceError::EmptyField { field: "raw_key" })
        ));
        assert!(matches!(
            envelope.with_operation_id("a".repeat(MAX_OPERATION_ID_CHARS + 1)),
            Err(ProvenanceError::ValueTooLong { field: "raw_key", .. })
        ));
    }

    #[test]
    fn negative_owner_id_sentinel_rejection() {
        for sentinel in &["legacy", "unknown", "none", "null", "LEGACY", "UNKNOWN", "None", "Null"] {
            assert!(matches!(
                OwnerId::new(*sentinel),
                Err(ProvenanceError::ReservedIdentifier { field: "owner_id", .. })
            ));
            assert!(OwnerId::from_str(sentinel).is_err());
            let json = format!(r#""{sentinel}""#);
            assert!(serde_json::from_str::<OwnerId>(&json).is_err());
        }
    }

    #[test]
    fn owner_scoped_key_collision_tests() {
        // Unknown owner with key "x" produces composite key "legacy:x"
        let unknown_key = OwnerScopedKey::new(None, "x").unwrap();
        assert_eq!(unknown_key.composite_key(), "legacy:x");

        // Authenticated owner with key "x" produces "{owner_id}:x"
        let auth_id = OwnerId::new("usr_01J8Y").unwrap();
        let auth_key = OwnerScopedKey::new(Some(auth_id.clone()), "x").unwrap();
        assert_eq!(auth_key.composite_key(), "usr_01J8Y:x");

        // They can never collide
        assert_ne!(unknown_key.composite_key(), auth_key.composite_key());

        // Sentinel owner IDs cannot be created to forge legacy keys
        assert!(OwnerId::new("legacy").is_err());
        assert!(OwnerId::new("unknown").is_err());

        // Both legacy and unknown string prefixes parse cleanly to None owner_id
        let from_legacy_str: OwnerScopedKey = serde_json::from_str(r#""legacy:x""#).unwrap();
        assert_eq!(from_legacy_str.owner_id(), None);
        assert_eq!(from_legacy_str.raw_key(), "x");

        let from_unknown_str: OwnerScopedKey = serde_json::from_str(r#""unknown:x""#).unwrap();
        assert_eq!(from_unknown_str.owner_id(), None);
        assert_eq!(from_unknown_str.raw_key(), "x");

        let from_legacy_upper: OwnerScopedKey = serde_json::from_str(r#""LEGACY:x""#).unwrap();
        assert_eq!(from_legacy_upper.owner_id(), None);
        assert_eq!(from_legacy_upper.raw_key(), "x");

        // Authenticated scoped string parses to Some(owner_id)
        let from_auth_str: OwnerScopedKey = serde_json::from_str(r#""usr_01J8Y:x""#).unwrap();
        assert_eq!(from_auth_str.owner_id(), Some(&auth_id));
        assert_eq!(from_auth_str.raw_key(), "x");

        // Deserializing struct with sentinel owner_id must be rejected
        assert!(serde_json::from_str::<OwnerScopedKey>(r#"{"owner_id":"legacy","raw_key":"x"}"#).is_err());
        assert!(serde_json::from_str::<OwnerScopedKey>(r#"{"owner_id":"unknown","raw_key":"x"}"#).is_err());
    }

    #[test]
    fn negative_owner_identity_deserialization_tests() {
        // 1. Unknown / unrecognized status values must be rejected even when all fields exist
        let bogus_status_with_fields = r#"{
            "status": "some_bogus_status",
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#;
        assert!(serde_json::from_str::<OwnerIdentity>(bogus_status_with_fields).is_err());

        assert!(serde_json::from_str::<OwnerIdentity>(r#"{"status":"active"}"#).is_err());
        assert!(serde_json::from_str::<OwnerIdentity>(r#"{"status":"verified"}"#).is_err());
        assert!(serde_json::from_str::<OwnerIdentity>(r#""some_bogus_status""#).is_err());

        // 2. Contradictory object shapes: status "unknown" or "legacy" with authenticated fields must be rejected
        assert!(serde_json::from_str::<OwnerIdentity>(
            r#"{"status":"unknown","id":"usr_01J8Y"}"#
        ).is_err());

        assert!(serde_json::from_str::<OwnerIdentity>(
            r#"{"status":"unknown","issuer":"https://accounts.google.com"}"#
        ).is_err());

        assert!(serde_json::from_str::<OwnerIdentity>(
            r#"{"status":"unknown","subject":"104928190283019283019"}"#
        ).is_err());

        assert!(serde_json::from_str::<OwnerIdentity>(
            r#"{"status":"unknown","email_at_write":"tester@example.com"}"#
        ).is_err());

        let unknown_with_all = r#"{
            "status": "unknown",
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#;
        assert!(serde_json::from_str::<OwnerIdentity>(unknown_with_all).is_err());

        let legacy_with_all = r#"{
            "status": "legacy",
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#;
        assert!(serde_json::from_str::<OwnerIdentity>(legacy_with_all).is_err());

        // 3. Incomplete authenticated shapes must be rejected
        assert!(serde_json::from_str::<OwnerIdentity>(
            r#"{"status":"authenticated","id":"usr_01J8Y"}"#
        ).is_err());
        assert!(serde_json::from_str::<OwnerIdentity>(
            r#"{"status":"authenticated"}"#
        ).is_err());
        assert!(serde_json::from_str::<OwnerIdentity>(
            r#"{"id":"usr_01J8Y"}"#
        ).is_err());
        assert!(serde_json::from_str::<OwnerIdentity>("{}").is_err());
        assert!(serde_json::from_str::<OwnerIdentity>(r#""""#).is_err());

        // Explicit null status must be rejected as malformed
        assert!(serde_json::from_str::<OwnerIdentity>(r#"{"status":null}"#).is_err());
        assert!(serde_json::from_str::<OwnerIdentity>(r#"{"status":null,"id":"usr_01J8Y"}"#).is_err());
        assert!(serde_json::from_str::<OwnerIdentity>(r#"{"status":"unknown","id":null}"#).is_err());

        // 4. Positive fail-closed compatibility checks
        assert_eq!(
            serde_json::from_str::<OwnerIdentity>(r#"{"status":"legacy"}"#).unwrap(),
            OwnerIdentity::Unknown
        );
        assert_eq!(
            serde_json::from_str::<OwnerIdentity>(r#"{"status":"UNKNOWN"}"#).unwrap(),
            OwnerIdentity::Unknown
        );
        assert_eq!(
            serde_json::from_str::<OwnerIdentity>(r#"{"status":"LEGACY"}"#).unwrap(),
            OwnerIdentity::Unknown
        );
        assert_eq!(
            serde_json::from_str::<OwnerIdentity>(r#""unknown""#).unwrap(),
            OwnerIdentity::Unknown
        );
        assert_eq!(
            serde_json::from_str::<OwnerIdentity>(r#""legacy""#).unwrap(),
            OwnerIdentity::Unknown
        );
        assert_eq!(
            serde_json::from_str::<OwnerIdentity>(r#""UNKNOWN""#).unwrap(),
            OwnerIdentity::Unknown
        );
        assert_eq!(
            serde_json::from_str::<OwnerIdentity>(r#""LEGACY""#).unwrap(),
            OwnerIdentity::Unknown
        );

        let tagged_upper = r#"{
            "status": "AUTHENTICATED",
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#;
        assert!(matches!(
            serde_json::from_str::<OwnerIdentity>(tagged_upper).unwrap(),
            OwnerIdentity::Authenticated(_)
        ));
    }

    #[test]
    fn sealed_storage_origin_inaccessible_unchecked_construction_and_accessors() {
        // Valid local construction via StorageOrigin and LocalOrigin
        let local_origin = LocalOrigin::new("node-primary").unwrap();
        assert_eq!(local_origin.origin_id(), "node-primary");
        local_origin.validate().unwrap();

        let storage_local = StorageOrigin::local("node-primary").unwrap();
        assert!(storage_local.is_local());
        assert!(!storage_local.is_federated());
        assert_eq!(storage_local.origin_id(), "node-primary");
        assert_eq!(storage_local.original_record_id(), None);
        assert_eq!(storage_local.as_local().unwrap().origin_id(), "node-primary");
        assert!(storage_local.as_federated().is_none());
        storage_local.validate().unwrap();

        // From<LocalOrigin> conversion
        let from_local: StorageOrigin = local_origin.into();
        assert_eq!(from_local, storage_local);

        // Pattern matching on StorageOrigin variants
        match &storage_local {
            StorageOrigin::Local(l) => assert_eq!(l.origin_id(), "node-primary"),
            StorageOrigin::Federated(_) => panic!("expected Local variant"),
        }

        // Invalid LocalOrigin inputs
        assert!(LocalOrigin::new("").is_err());
        assert!(LocalOrigin::new("   ").is_err());
        assert!(LocalOrigin::new("bad space").is_err());
        assert!(LocalOrigin::new("a".repeat(MAX_ORIGIN_ID_CHARS + 1)).is_err());

        // Valid federated construction via StorageOrigin and FederatedOrigin
        let fed_origin = FederatedOrigin::new("https://remote.palace", Some("rec_123".to_string())).unwrap();
        assert_eq!(fed_origin.origin_id(), "https://remote.palace");
        assert_eq!(fed_origin.original_record_id(), Some("rec_123"));
        fed_origin.validate().unwrap();

        let storage_fed = StorageOrigin::federated("https://remote.palace", Some("rec_123".to_string())).unwrap();
        assert!(storage_fed.is_federated());
        assert!(!storage_fed.is_local());
        assert_eq!(storage_fed.origin_id(), "https://remote.palace");
        assert_eq!(storage_fed.original_record_id(), Some("rec_123"));
        assert_eq!(storage_fed.as_federated().unwrap().origin_id(), "https://remote.palace");
        assert_eq!(storage_fed.as_federated().unwrap().original_record_id(), Some("rec_123"));
        assert!(storage_fed.as_local().is_none());
        storage_fed.validate().unwrap();

        // From<FederatedOrigin> conversion
        let from_fed: StorageOrigin = fed_origin.into();
        assert_eq!(from_fed, storage_fed);

        // Pattern matching on Federated variant
        match &storage_fed {
            StorageOrigin::Federated(f) => {
                assert_eq!(f.origin_id(), "https://remote.palace");
                assert_eq!(f.original_record_id(), Some("rec_123"));
            }
            StorageOrigin::Local(_) => panic!("expected Federated variant"),
        }

        // Invalid FederatedOrigin inputs
        assert!(FederatedOrigin::new("", None).is_err());
        assert!(FederatedOrigin::new("https://remote palace", None).is_err());
        assert!(FederatedOrigin::new("a".repeat(MAX_ORIGIN_ID_CHARS + 1), None).is_err());
        assert!(FederatedOrigin::new("https://remote.palace", Some("r".repeat(MAX_RECORD_ID_CHARS + 1))).is_err());
        assert!(FederatedOrigin::new("https://remote.palace", Some(String::new())).is_err());
        assert!(FederatedOrigin::new("https://remote.palace", Some("record\n42".to_string())).is_err());

        // Deserialization of LocalOrigin and FederatedOrigin directly
        let loc_de: LocalOrigin = serde_json::from_str(r#"{"origin_id":"node-primary"}"#).unwrap();
        assert_eq!(loc_de.origin_id(), "node-primary");
        assert!(serde_json::from_str::<LocalOrigin>(r#"{"origin_id":"bad space"}"#).is_err());
        assert!(serde_json::from_str::<LocalOrigin>(r#"{"origin_id":"node-primary","extra":1}"#).is_err());

        let fed_de: FederatedOrigin = serde_json::from_str(r#"{"origin_id":"https://remote.palace","original_record_id":"rec_123"}"#).unwrap();
        assert_eq!(fed_de.origin_id(), "https://remote.palace");
        assert_eq!(fed_de.original_record_id(), Some("rec_123"));
        assert!(serde_json::from_str::<FederatedOrigin>(r#"{"origin_id":""}"#).is_err());
        assert!(serde_json::from_str::<FederatedOrigin>(r#"{"origin_id":"https://remote.palace","extra":1}"#).is_err());
    }

    #[test]
    fn sealed_owner_scoped_key_accessors_and_scope_transition() {
        let owner_id = OwnerId::new("usr_01J8Y").unwrap();

        // Legacy key
        let legacy_key = OwnerScopedKey::new(None, "op_sync").unwrap();
        assert!(legacy_key.is_legacy());
        assert!(!legacy_key.is_authenticated());
        assert_eq!(legacy_key.raw_key(), "op_sync");
        assert_eq!(legacy_key.owner_id(), None);
        assert_eq!(legacy_key.composite_key(), "legacy:op_sync");
        legacy_key.validate().unwrap();

        // Transition from legacy to authenticated via with_owner_id
        let authed_key = legacy_key.with_owner_id(Some(owner_id.clone())).unwrap();
        assert!(authed_key.is_authenticated());
        assert!(!authed_key.is_legacy());
        assert_eq!(authed_key.raw_key(), "op_sync");
        assert_eq!(authed_key.owner_id(), Some(&owner_id));
        assert_eq!(authed_key.composite_key(), "usr_01J8Y:op_sync");
        authed_key.validate().unwrap();

        // Transition back to legacy
        let de_authed = authed_key.with_owner_id(None).unwrap();
        assert!(de_authed.is_legacy());
        assert_eq!(de_authed.composite_key(), "legacy:op_sync");

        // Leading/trailing whitespace trimmed on construction
        let trimmed_key = OwnerScopedKey::new(None, "  op_trimmed  ").unwrap();
        assert_eq!(trimmed_key.raw_key(), "op_trimmed");
    }

    #[test]
    fn fail_closed_unknown_and_misspelled_fields_rejection() {
        // StorageOrigin rejects unknown fields
        assert!(serde_json::from_str::<StorageOrigin>(r#"{"kind":"local","origin_id":"local","unknown_field":"bad"}"#).is_err());
        assert!(serde_json::from_str::<StorageOrigin>(r#"{"kind":"federated","origin_id":"https://remote.palace","unknown_field":"bad"}"#).is_err());

        // OwnerScopedKey rejects unknown fields with explicit unknown field error
        let key_err = serde_json::from_str::<OwnerScopedKey>(r#"{"raw_key":"op_1","unknown_field":"bad"}"#).unwrap_err();
        assert!(key_err.to_string().contains("unknown field"), "got: {key_err}");
        assert!(serde_json::from_str::<OwnerScopedKey>(r#"{"owner_id":"usr_01J8Y","raw_key":"op_1","extra":1}"#).is_err());

        // OwnerIdentity rejects unknown/misspelled fields with explicit unknown field error
        let unknown_err = serde_json::from_str::<OwnerIdentity>(r#"{"status":"unknown","unknown_field":1}"#).unwrap_err();
        assert!(unknown_err.to_string().contains("unknown field"), "got: {unknown_err}");
        assert!(serde_json::from_str::<OwnerIdentity>(r#"{
            "status": "authenticated",
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com",
            "unknown_extra": true
        }"#).is_err());

        // Misspelled field in AuthenticatedOwner / OwnerIdentity
        let misspelled_err = serde_json::from_str::<OwnerIdentity>(r#"{
            "id": "usr_01J8Y",
            "issur": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#).unwrap_err();
        assert!(misspelled_err.to_string().contains("unknown field"), "got: {misspelled_err}");

        let auth_misspelled_err = serde_json::from_str::<AuthenticatedOwner>(r#"{
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com",
            "extra_field": 42
        }"#).unwrap_err();
        assert!(auth_misspelled_err.to_string().contains("unknown field"), "got: {auth_misspelled_err}");

        // ProvenanceEnvelope rejects unknown fields
        assert!(serde_json::from_str::<ProvenanceEnvelope>(r#"{
            "owner": {"status": "unknown"},
            "recorded_at": "2026-09-17T11:04:27Z",
            "origin": {"kind": "local", "origin_id": "local"},
            "unknown_envelope_field": "disallowed"
        }"#).is_err());
    }

    #[test]
    fn authenticated_owner_and_owner_identity_fail_closed_invariants() {
        let valid_bare = r#"{
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#;

        let valid_tagged = r#"{
            "status": "authenticated",
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#;

        // Both bare and explicitly authenticated parse into AuthenticatedOwner / OwnerMetadata
        let owner_bare: AuthenticatedOwner = serde_json::from_str(valid_bare).unwrap();
        let owner_tagged: AuthenticatedOwner = serde_json::from_str(valid_tagged).unwrap();
        let meta_bare: OwnerMetadata = serde_json::from_str(valid_bare).unwrap();
        let meta_tagged: OwnerMetadata = serde_json::from_str(valid_tagged).unwrap();
        assert_eq!(owner_bare, owner_tagged);
        assert_eq!(owner_bare, meta_bare);
        assert_eq!(meta_bare, meta_tagged);
        assert_eq!(owner_bare.id.as_str(), "usr_01J8Y");

        // Case-insensitive status tag
        let tagged_upper = r#"{
            "status": "AUTHENTICATED",
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#;
        let owner_upper: AuthenticatedOwner = serde_json::from_str(tagged_upper).unwrap();
        assert_eq!(owner_bare, owner_upper);

        // Fail-closed rejection of unknown / misspelled fields with explicit error messages
        let misspelled_issuer = r#"{
            "id": "usr_01J8Y",
            "issur": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#;
        let err_owner = serde_json::from_str::<AuthenticatedOwner>(misspelled_issuer).unwrap_err();
        assert!(err_owner.to_string().contains("unknown field"), "got: {err_owner}");

        let err_identity = serde_json::from_str::<OwnerIdentity>(misspelled_issuer).unwrap_err();
        assert!(err_identity.to_string().contains("unknown field"), "got: {err_identity}");

        let err_meta = serde_json::from_str::<OwnerMetadata>(misspelled_issuer).unwrap_err();
        assert!(err_meta.to_string().contains("unknown field"), "got: {err_meta}");

        // Rejection of unknown field on explicitly authenticated shape
        let extra_tagged = r#"{
            "status": "authenticated",
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com",
            "extra_property": "disallowed"
        }"#;
        assert!(serde_json::from_str::<AuthenticatedOwner>(extra_tagged).is_err());
        assert!(serde_json::from_str::<OwnerIdentity>(extra_tagged).is_err());
        assert!(serde_json::from_str::<OwnerMetadata>(extra_tagged).is_err());

        // Contradictory status values on AuthenticatedOwner
        assert!(serde_json::from_str::<AuthenticatedOwner>(r#"{"status":"unknown","id":"usr_01J8Y","issuer":"https://accounts.google.com","subject":"104928190283019283019","email_at_write":"tester@example.com"}"#).is_err());
        assert!(serde_json::from_str::<AuthenticatedOwner>(r#"{"status":"legacy","id":"usr_01J8Y","issuer":"https://accounts.google.com","subject":"104928190283019283019","email_at_write":"tester@example.com"}"#).is_err());
        assert!(serde_json::from_str::<AuthenticatedOwner>(r#"{"status":"active","id":"usr_01J8Y","issuer":"https://accounts.google.com","subject":"104928190283019283019","email_at_write":"tester@example.com"}"#).is_err());

        // Incomplete shapes rejected
        assert!(serde_json::from_str::<AuthenticatedOwner>(r#"{"id":"usr_01J8Y","issuer":"https://accounts.google.com","subject":"104928190283019283019"}"#).is_err());
        assert!(serde_json::from_str::<AuthenticatedOwner>(r#"{"status":"authenticated","id":"usr_01J8Y"}"#).is_err());
        assert!(serde_json::from_str::<AuthenticatedOwner>("{}").is_err());

        // Malformed email
        let malformed_email = r#"{
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "not_an_email"
        }"#;
        assert!(serde_json::from_str::<AuthenticatedOwner>(malformed_email).is_err());
        assert!(serde_json::from_str::<OwnerIdentity>(malformed_email).is_err());

        // Spoofed sentinel IDs rejected
        for sentinel in ["legacy", "unknown", "none", "null", "LEGACY", "UNKNOWN"] {
            let spoofed = format!(r#"{{
                "id": "{sentinel}",
                "issuer": "https://accounts.google.com",
                "subject": "104928190283019283019",
                "email_at_write": "tester@example.com"
            }}"#);
            assert!(serde_json::from_str::<AuthenticatedOwner>(&spoofed).is_err());
            assert!(serde_json::from_str::<OwnerIdentity>(&spoofed).is_err());
        }

        // Non-object, non-string, non-null types rejected by OwnerIdentity
        assert!(serde_json::from_str::<OwnerIdentity>("42").is_err());
        assert!(serde_json::from_str::<OwnerIdentity>("true").is_err());
        assert!(serde_json::from_str::<OwnerIdentity>("[1, 2]").is_err());

        // SubjectBinding fail-closed
        assert!(serde_json::from_str::<SubjectBinding>(r#"{"issuer":"https://accounts.google.com","subject":"123"}"#).is_ok());
        assert!(serde_json::from_str::<SubjectBinding>(r#"{"issur":"https://accounts.google.com","subject":"123"}"#).is_err());
        assert!(serde_json::from_str::<SubjectBinding>(r#"{"issuer":"https://accounts.google.com","subject":"123","extra":1}"#).is_err());
    }

    #[test]
    fn regression_presence_aware_status_rejects_explicit_null_for_all_three_types() {
        let bare_json = r#"{
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#;

        let tagged_json = r#"{
            "status": "authenticated",
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#;

        let null_status_complete = r#"{
            "status": null,
            "id": "usr_01J8Y",
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#;

        let null_status_standalone = r#"{"status": null}"#;

        // 1. Bare authenticated representation (absent status) succeeds for all three types
        let auth_bare: AuthenticatedOwner = serde_json::from_str(bare_json).unwrap();
        let meta_bare: OwnerMetadata = serde_json::from_str(bare_json).unwrap();
        let ident_bare: OwnerIdentity = serde_json::from_str(bare_json).unwrap();
        assert_eq!(auth_bare, meta_bare);
        assert_eq!(ident_bare, OwnerIdentity::Authenticated(auth_bare.clone()));

        // 2. Explicitly tagged status succeeds for all three types
        let auth_tagged: AuthenticatedOwner = serde_json::from_str(tagged_json).unwrap();
        let meta_tagged: OwnerMetadata = serde_json::from_str(tagged_json).unwrap();
        let ident_tagged: OwnerIdentity = serde_json::from_str(tagged_json).unwrap();
        assert_eq!(auth_bare, auth_tagged);
        assert_eq!(meta_bare, meta_tagged);
        assert_eq!(ident_bare, ident_tagged);

        // 3. Complete authenticated object with "status": null is REJECTED as malformed across all three types
        let err_auth = serde_json::from_str::<AuthenticatedOwner>(null_status_complete).unwrap_err();
        assert!(
            err_auth.to_string().contains("explicit null 'status' is malformed"),
            "AuthenticatedOwner should reject explicit null status: {err_auth}"
        );

        let err_meta = serde_json::from_str::<OwnerMetadata>(null_status_complete).unwrap_err();
        assert!(
            err_meta.to_string().contains("explicit null 'status' is malformed"),
            "OwnerMetadata should reject explicit null status: {err_meta}"
        );

        let err_ident = serde_json::from_str::<OwnerIdentity>(null_status_complete).unwrap_err();
        assert!(
            err_ident.to_string().contains("explicit null 'status' is malformed"),
            "OwnerIdentity should reject explicit null status: {err_ident}"
        );

        // 4. Standalone object with "status": null is REJECTED across all three types
        assert!(serde_json::from_str::<AuthenticatedOwner>(null_status_standalone).is_err());
        assert!(serde_json::from_str::<OwnerMetadata>(null_status_standalone).is_err());
        let err_ident_null = serde_json::from_str::<OwnerIdentity>(null_status_standalone).unwrap_err();
        assert!(
            err_ident_null.to_string().contains("explicit null 'status' is malformed"),
            "OwnerIdentity should reject standalone explicit null status: {err_ident_null}"
        );

        // 5. Explicit null on auth field in complete payload is rejected across all three types
        let null_id_json = r#"{
            "id": null,
            "issuer": "https://accounts.google.com",
            "subject": "104928190283019283019",
            "email_at_write": "tester@example.com"
        }"#;
        assert!(serde_json::from_str::<AuthenticatedOwner>(null_id_json).is_err());
        assert!(serde_json::from_str::<OwnerMetadata>(null_id_json).is_err());
        assert!(serde_json::from_str::<OwnerIdentity>(null_id_json).is_err());

        // 6. Top-level JSON "null" is rejected by AuthenticatedOwner/OwnerMetadata but accepted by OwnerIdentity as Unknown
        assert!(serde_json::from_str::<AuthenticatedOwner>("null").is_err());
        assert!(serde_json::from_str::<OwnerMetadata>("null").is_err());
        assert_eq!(
            serde_json::from_str::<OwnerIdentity>("null").unwrap(),
            OwnerIdentity::Unknown
        );
    }

    #[test]
    fn persistence_boundary_validation_on_serialization_and_envelope() {
        let other_id = OwnerId::new("usr_other").unwrap();
        let auth_owner = AuthenticatedOwner::parse(
            "usr_01J8Y",
            "https://accounts.google.com",
            "104928190283019283019",
            "tester@example.com",
        )
        .unwrap();
        let recorded_at = RecordingTime::from_rfc3339("2026-09-17T11:04:27Z").unwrap();
        let origin = StorageOrigin::local_default();

        // Mismatched operation key cannot be attached via with_operation_key
        let mismatched_key = OwnerScopedKey::new(Some(other_id), "op_1").unwrap();
        let env_result = ProvenanceEnvelope::new(auth_owner.clone().into(), recorded_at, origin.clone())
            .with_operation_key(mismatched_key.clone());
        assert!(matches!(env_result, Err(ProvenanceError::OwnerScopeMismatch { .. })));

        // If an envelope is created with mismatched operation_id manually,
        // envelope.validate() and serialization both reject it at the boundary
        let mut corrupted_env = ProvenanceEnvelope::new(auth_owner.into(), recorded_at, origin);
        corrupted_env.operation_id = Some(mismatched_key);

        assert!(corrupted_env.validate().is_err());
        assert!(serde_json::to_string(&corrupted_env).is_err());
    }

    #[test]
    fn persisted_provenance_preserves_creator_and_redacts_provider_fields() {
        let owner = AuthenticatedOwner::parse(
            "usr_creator",
            "https://accounts.google.com",
            "google-subject",
            "creator@example.com",
        )
        .unwrap();
        let owner_identity = OwnerIdentity::Authenticated(owner.clone());
        let recorded_at = RecordingTime::from_rfc3339("2026-09-18T12:00:00Z").unwrap();
        let creator = ProvenanceHistoryEntry::new(
            ProvenanceAction::Created,
            owner_identity.clone(),
            recorded_at,
        )
        .with_agent(AgentAttribution::caller_asserted("codex").unwrap());
        let mut persisted = PersistedProvenance {
            creator,
            authenticated_submitter: owner_identity,
            source_author: Some(SourceAuthor::new("Original Author").unwrap()),
            source_refs: vec![SourceReference::new("git:commit:abc123").unwrap()],
            storage_origin: StorageOrigin::local_default(),
            federated_original: None,
            history: vec![ProvenanceHistoryEntry::new(
                ProvenanceAction::AdditionalSubmission,
                OwnerIdentity::Unknown,
                recorded_at,
            )],
            deleted_by: None,
            invalidated_by: None,
            unknown_members: BTreeMap::new(),
        };
        persisted.validate().unwrap();

        let response = persisted.response();
        assert_eq!(response.creator.id.as_ref().map(OwnerId::as_str), Some("usr_creator"));
        assert_eq!(response.creator.email_at_write.as_ref().map(EmailAtWrite::as_str), Some("creator@example.com"));
        assert_eq!(response.creator.status, OwnerSummaryStatus::Authenticated);
        assert_eq!(response.history[0].owner.status, OwnerSummaryStatus::Unknown);
        let wire = serde_json::to_string(&response).unwrap();
        assert!(wire.contains("usr_creator"));
        assert!(wire.contains("creator@example.com"));
        assert!(!wire.contains("google-subject"));
        assert!(!wire.contains("accounts.google.com"));

        persisted.deleted_by = Some(ProvenanceHistoryEntry::new(
            ProvenanceAction::Deleted,
            OwnerIdentity::Authenticated(owner),
            recorded_at,
        ));
        persisted.invalidated_by = Some(ProvenanceHistoryEntry::new(
            ProvenanceAction::Invalidated,
            OwnerIdentity::Unknown,
            recorded_at,
        ));
        persisted.validate().unwrap();
    }

    #[test]
    fn federated_original_provenance_stays_separate_from_local_submitter() {
        let original = FederatedOriginalProvenance {
            origin: StorageOrigin::federated("https://source.example", Some("drawer-7".into()))
                .unwrap(),
            record_id: Some("drawer-7".into()),
            creator: OwnerIdentity::Unknown,
            source_author: None,
            source_refs: vec![SourceReference::new("https://source.example/item/7").unwrap()],
            filed_at: None,
        };
        original.validate().unwrap();
        let json = serde_json::to_string(&original).unwrap();
        assert!(json.contains("\"status\":\"unknown"));
        assert!(json.contains("drawer-7"));
    }

    /// A stored object written by a newer build can carry top-level members this build does
    /// not know. They are kept through a read and a write, a later change to a known member
    /// does not drop them, and no reader shape reports them.
    #[test]
    fn persisted_provenance_keeps_unknown_top_level_members() {
        let known = serde_json::to_value(
            PersistedProvenance::local_write(
                "palace-test",
                "filer",
                Some("Original Author"),
                &["git:commit:abc123".to_owned()],
                OffsetDateTime::UNIX_EPOCH,
            )
            .unwrap(),
        )
        .unwrap();
        let mut newer = known.clone();
        newer["derived_from"] = serde_json::json!([
            {"palace_id": "palace-test", "drawer_id": "drawer_a", "relation": "summarizes"}
        ]);
        newer["a_later_scalar"] = serde_json::json!(7);

        let mut stored: PersistedProvenance = serde_json::from_value(newer.clone()).unwrap();
        assert_eq!(
            stored.unknown_members().keys().map(String::as_str).collect::<Vec<_>>(),
            ["a_later_scalar", "derived_from"]
        );
        assert_eq!(serde_json::to_value(&stored).unwrap(), newer, "written back unchanged");
        let reported = serde_json::to_string(&stored.response()).unwrap();
        assert!(!reported.contains("derived_from") && !reported.contains("a_later_scalar"), "{reported}");

        // A change this build makes to a known member keeps the unknown ones.
        stored
            .append_history(ProvenanceHistoryEntry::new(
                ProvenanceAction::Modified,
                OwnerIdentity::Local,
                RecordingTime::from_rfc3339("2026-09-18T12:00:00Z").unwrap(),
            ))
            .unwrap();
        let rewritten = serde_json::to_value(&stored).unwrap();
        assert_eq!(rewritten["derived_from"], newer["derived_from"]);
        assert_eq!(rewritten["a_later_scalar"], 7);
        assert_eq!(rewritten["history"].as_array().unwrap().len(), 1);
        let reread: PersistedProvenance = serde_json::from_value(rewritten).unwrap();
        assert_eq!(reread, stored);

        // Nothing changes for an object without such members.
        let plain: PersistedProvenance = serde_json::from_value(known.clone()).unwrap();
        assert!(plain.unknown_members().is_empty());
        assert_eq!(serde_json::to_value(&plain).unwrap(), known);
        assert_ne!(plain, serde_json::from_value::<PersistedProvenance>(newer).unwrap());
    }

    #[test]
    fn persisted_provenance_deserialization_rejects_action_role_mismatches() {
        let owner = AuthenticatedOwner::parse(
            "usr_creator",
            "https://accounts.google.com",
            "google-subject",
            "creator@example.com",
        )
        .unwrap();
        let identity = OwnerIdentity::Authenticated(owner);
        let recorded_at = RecordingTime::from_rfc3339("2026-09-18T12:00:00Z").unwrap();
        let valid = PersistedProvenance {
            creator: ProvenanceHistoryEntry::new(
                ProvenanceAction::Created,
                identity.clone(),
                recorded_at,
            ),
            authenticated_submitter: identity.clone(),
            source_author: None,
            source_refs: Vec::new(),
            storage_origin: StorageOrigin::local_default(),
            federated_original: None,
            history: Vec::new(),
            deleted_by: None,
            invalidated_by: None,
            unknown_members: BTreeMap::new(),
        };

        let mut creator = serde_json::to_value(&valid).unwrap();
        creator["creator"]["action"] = serde_json::json!("modified");
        assert!(serde_json::from_value::<PersistedProvenance>(creator).is_err());

        // An unknown member nested inside a known one is still refused. (An unknown top-level
        // member is kept: see `persisted_provenance_keeps_unknown_top_level_members`.)
        let mut nested = serde_json::to_value(&valid).unwrap();
        nested["creator"]["unexpected"] = serde_json::json!(true);
        assert!(serde_json::from_value::<PersistedProvenance>(nested).is_err());

        let history_entry = serde_json::json!({
            "action": "created",
            "owner": serde_json::to_value(&identity).unwrap(),
            "recorded_at": "2026-09-18T12:00:00Z"
        });
        let mut history = serde_json::to_value(&valid).unwrap();
        history["history"] = serde_json::json!([history_entry]);
        assert!(serde_json::from_value::<PersistedProvenance>(history).is_err());

        let mut deleted = serde_json::to_value(&valid).unwrap();
        deleted["deleted_by"] = serde_json::json!({
            "action": "modified",
            "owner": serde_json::to_value(&identity).unwrap(),
            "recorded_at": "2026-09-18T12:00:00Z"
        });
        assert!(serde_json::from_value::<PersistedProvenance>(deleted).is_err());

        let mut invalidated = serde_json::to_value(&valid).unwrap();
        invalidated["invalidated_by"] = serde_json::json!({
            "action": "deleted",
            "owner": serde_json::to_value(&identity).unwrap(),
            "recorded_at": "2026-09-18T12:00:00Z"
        });
        assert!(serde_json::from_value::<PersistedProvenance>(invalidated).is_err());
    }

    #[test]
    fn persisted_provenance_history_is_bounded_without_truncation() {
        let owner = OwnerIdentity::Unknown;
        let recorded_at = RecordingTime::from_rfc3339("2026-09-18T12:00:00Z").unwrap();
        let mut persisted = PersistedProvenance {
            creator: ProvenanceHistoryEntry::new(
                ProvenanceAction::Created,
                owner.clone(),
                recorded_at,
            ),
            authenticated_submitter: owner.clone(),
            source_author: None,
            source_refs: Vec::new(),
            storage_origin: StorageOrigin::local_default(),
            federated_original: None,
            history: Vec::new(),
            deleted_by: None,
            invalidated_by: None,
            unknown_members: BTreeMap::new(),
        };

        for _ in 0..MAX_PROVENANCE_HISTORY {
            persisted
                .append_history(ProvenanceHistoryEntry::new(
                    ProvenanceAction::Modified,
                    owner.clone(),
                    recorded_at,
                ))
                .unwrap();
        }
        assert_eq!(persisted.history.len(), MAX_PROVENANCE_HISTORY);
        let error = persisted
            .append_history(ProvenanceHistoryEntry::new(
                ProvenanceAction::AdditionalSubmission,
                owner.clone(),
                recorded_at,
            ))
            .unwrap_err();
        assert_eq!(
            error,
            ProvenanceError::TooManyHistoryEntries {
                count: MAX_PROVENANCE_HISTORY + 1,
                max: MAX_PROVENANCE_HISTORY,
            }
        );
        assert_eq!(persisted.history.len(), MAX_PROVENANCE_HISTORY);

        // The history and source-reference bounds are independent collections.
        persisted.source_refs = (0..MAX_SOURCE_REFS)
            .map(|_| SourceReference::new("git:commit:abc123").unwrap())
            .collect();
        persisted.validate().unwrap();

        let mut over_limit = serde_json::to_value(&persisted).unwrap();
        over_limit["history"] = serde_json::json!(
            (0..=MAX_PROVENANCE_HISTORY)
                .map(|_| serde_json::json!({
                    "action": "modified",
                    "owner": {"status": "unknown"},
                    "recorded_at": "2026-09-18T12:00:00Z"
                }))
                .collect::<Vec<_>>()
        );
        let error = serde_json::from_value::<PersistedProvenance>(over_limit).unwrap_err();
        assert!(error.to_string().contains("provenance history count"));
    }

    #[test]
    fn persisted_provenance_legacy_history_field_is_optional() {
        let owner = OwnerIdentity::Unknown;
        let recorded_at = RecordingTime::from_rfc3339("2026-09-18T12:00:00Z").unwrap();
        let persisted = PersistedProvenance {
            creator: ProvenanceHistoryEntry::new(
                ProvenanceAction::Created,
                owner.clone(),
                recorded_at,
            ),
            authenticated_submitter: owner,
            source_author: None,
            source_refs: Vec::new(),
            storage_origin: StorageOrigin::local_default(),
            federated_original: None,
            history: Vec::new(),
            deleted_by: None,
            invalidated_by: None,
            unknown_members: BTreeMap::new(),
        };
        let mut legacy = serde_json::to_value(&persisted).unwrap();
        legacy.as_object_mut().unwrap().remove("history");
        let restored = serde_json::from_value::<PersistedProvenance>(legacy).unwrap();
        assert!(restored.history.is_empty());
    }

    #[test]
    fn federated_original_deserialization_rejects_local_and_contradictory_origins() {
        let valid = FederatedOriginalProvenance {
            origin: StorageOrigin::federated("https://source.example", Some("drawer-7".into()))
                .unwrap(),
            record_id: Some("drawer-7".into()),
            creator: OwnerIdentity::Unknown,
            source_author: None,
            source_refs: Vec::new(),
            filed_at: None,
        };

        let mut local_origin = serde_json::to_value(&valid).unwrap();
        local_origin["origin"] = serde_json::json!({
            "kind": "local",
            "origin_id": "local"
        });
        assert!(serde_json::from_value::<FederatedOriginalProvenance>(local_origin).is_err());

        let mut unknown = serde_json::to_value(&valid).unwrap();
        unknown["unexpected"] = serde_json::json!(true);
        assert!(serde_json::from_value::<FederatedOriginalProvenance>(unknown).is_err());

        let mut mismatched_record_id = serde_json::to_value(&valid).unwrap();
        mismatched_record_id["record_id"] = serde_json::json!("drawer-8");
        assert!(
            serde_json::from_value::<FederatedOriginalProvenance>(mismatched_record_id).is_err()
        );

        let mut missing_record_id = serde_json::to_value(&valid).unwrap();
        missing_record_id["record_id"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<FederatedOriginalProvenance>(missing_record_id).is_err());
    }
}

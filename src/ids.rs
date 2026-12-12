//! Row, span and trace identities. The contract is documented on
//! [`SpanComponents`](crate::SpanComponents).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

/// Error returned when a supplied ID is not valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidId {
    kind: &'static str,
    reason: &'static str,
}

impl fmt::Display for InvalidId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid {}: {}", self.kind, self.reason)
    }
}

impl std::error::Error for InvalidId {}

impl From<InvalidId> for crate::BraintrustError {
    fn from(error: InvalidId) -> Self {
        crate::BraintrustError::InvalidConfig(error.to_string())
    }
}

macro_rules! string_id {
    ($(#[$doc:meta])* $name:ident, $kind:literal, $validate:path) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            /// Validate and wrap an ID read or chosen elsewhere.
            pub fn new(id: impl Into<String>) -> Result<Self, InvalidId> {
                let id = id.into();
                $validate(&id).map_err(|reason| InvalidId { kind: $kind, reason })?;
                Ok(Self(id))
            }

            /// The ID exactly as written to Braintrust.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl PartialEq<str> for $name {
            fn eq(&self, other: &str) -> bool {
                self.0 == other
            }
        }

        impl PartialEq<&str> for $name {
            fn eq(&self, other: &&str) -> bool {
                self.0 == *other
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl FromStr for $name {
            type Err = InvalidId;

            fn from_str(id: &str) -> Result<Self, Self::Err> {
                Self::new(id)
            }
        }

        impl TryFrom<String> for $name {
            type Error = InvalidId;

            fn try_from(id: String) -> Result<Self, Self::Error> {
                Self::new(id)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = InvalidId;

            fn try_from(id: &str) -> Result<Self, Self::Error> {
                Self::new(id)
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> Self {
                id.0
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Self::new(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
            }
        }
    };
}

string_id!(
    /// Identifies a stored row within its destination. See
    /// [`SpanComponents`](crate::SpanComponents) for the identity contract.
    ///
    /// Feedback and [`update_span`](crate::BraintrustClient::update_span) target
    /// a row by this ID. It is unrelated to the span's position in its trace.
    /// Any non-empty string is accepted.
    RowId,
    "row id",
    validate_row_id
);

string_id!(
    /// Identifies one span within its trace. See
    /// [`SpanComponents`](crate::SpanComponents) for the identity contract.
    ///
    /// Generated IDs are 16 lowercase hex characters (8 bytes), the W3C
    /// `parent-id` form. [`SpanId::new`] also accepts legacy IDs such as dashed
    /// UUIDs. It rejects an empty string and the all-zero W3C ID, which W3C
    /// reserves as invalid.
    SpanId,
    "span id",
    validate_span_id
);

string_id!(
    /// Identifies a trace. Written as `root_span_id`. See
    /// [`SpanComponents`](crate::SpanComponents) for the identity contract.
    ///
    /// Generated IDs are UUIDv7 bytes as 32 lowercase hex characters (16 bytes),
    /// the W3C `trace-id` form, so traces sort by creation time. [`TraceId::new`]
    /// also accepts legacy IDs, such as a dashed UUID that is also the root
    /// span's ID. It rejects an empty string and the all-zero W3C ID.
    TraceId,
    "trace id",
    validate_trace_id
);

impl RowId {
    /// Generate a random row ID (a dashed UUIDv4).
    pub fn generate() -> Self {
        Self(Uuid::new_v4().to_string())
    }
}

impl SpanId {
    /// Generate a random W3C-form span ID.
    pub fn generate() -> Self {
        // UUIDv4 fixes a few version and variant bits in each half. XOR-ing the
        // halves gives 64 uniformly random bits.
        let random = Uuid::new_v4().as_u128();
        let mut id = (random >> 64) as u64 ^ random as u64;
        if id == 0 {
            id = 1;
        }
        Self(format!("{id:016x}"))
    }

    /// Whether this ID has the W3C `parent-id` form: 16 lowercase hex
    /// characters, not all zero. Only such IDs can be carried in a
    /// `traceparent` header.
    pub fn is_w3c(&self) -> bool {
        self.w3c_bytes().is_some()
    }

    pub(crate) fn w3c_bytes(&self) -> Option<[u8; 8]> {
        w3c_bytes(&self.0)
    }
}

impl TraceId {
    /// Generate a W3C-form trace ID from a UUIDv7.
    pub fn generate() -> Self {
        Self(Uuid::now_v7().simple().to_string())
    }

    /// Whether this ID has the W3C `trace-id` form: 32 lowercase hex
    /// characters, not all zero.
    pub fn is_w3c(&self) -> bool {
        self.w3c_bytes().is_some()
    }

    pub(crate) fn w3c_bytes(&self) -> Option<[u8; 16]> {
        w3c_bytes(&self.0)
    }
}

fn validate_row_id(id: &str) -> Result<(), &'static str> {
    if id.is_empty() {
        return Err("must not be empty");
    }
    Ok(())
}

fn validate_span_id(id: &str) -> Result<(), &'static str> {
    validate_hex_capable::<8>(id)
}

fn validate_trace_id(id: &str) -> Result<(), &'static str> {
    validate_hex_capable::<16>(id)
}

fn validate_hex_capable<const N: usize>(id: &str) -> Result<(), &'static str> {
    if id.is_empty() {
        return Err("must not be empty");
    }
    if id.len() == N * 2 && id.bytes().all(|byte| byte == b'0') {
        return Err("the all-zero ID is reserved as invalid");
    }
    Ok(())
}

/// Decode a canonical W3C ID: exactly `2 * N` lowercase hex digits, not all
/// zero. Other spellings, such as uppercase hex, are legacy IDs.
fn w3c_bytes<const N: usize>(id: &str) -> Option<[u8; N]> {
    let digits = id.as_bytes();
    if digits.len() != N * 2 {
        return None;
    }
    let mut bytes = [0u8; N];
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
        *byte = (lower_hex_value(*high)? << 4) | lower_hex_value(*low)?;
    }
    bytes.iter().any(|byte| *byte != 0).then_some(bytes)
}

fn lower_hex_value(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    }
}

/// Format bytes as lowercase hex.
pub(crate) fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_span_ids_are_w3c_and_distinct() {
        let ids: Vec<_> = (0..64).map(|_| SpanId::generate()).collect();
        for id in &ids {
            assert_eq!(id.as_str().len(), 16, "{id}");
            assert!(id.is_w3c(), "{id}");
            assert_eq!(SpanId::new(id.as_str()).as_ref(), Ok(id));
        }
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
    }

    #[test]
    fn generated_trace_ids_are_w3c_uuidv7() {
        let id = TraceId::generate();
        assert_eq!(id.as_str().len(), 32);
        assert!(id.is_w3c());
        let uuid = Uuid::parse_str(id.as_str()).unwrap();
        assert_eq!(uuid.get_version_num(), 7);
        assert_ne!(TraceId::generate(), id);
    }

    #[test]
    fn generated_row_ids_are_uuids() {
        let id = RowId::generate();
        assert!(Uuid::parse_str(id.as_str()).is_ok());
    }

    #[test]
    fn legacy_ids_are_accepted_verbatim_but_are_not_w3c() {
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let span = SpanId::new(uuid).unwrap();
        let trace = TraceId::new(uuid).unwrap();
        assert_eq!(span.as_str(), uuid);
        assert!(!span.is_w3c());
        assert!(!trace.is_w3c());

        // Uppercase hex is kept as written rather than normalised.
        let upper = SpanId::new("0123456789ABCDEF").unwrap();
        assert_eq!(upper.as_str(), "0123456789ABCDEF");
        assert!(!upper.is_w3c());
        assert!(SpanId::new("0123456789abcdef").unwrap().is_w3c());
        assert!(!SpanId::new("0123456789abcdef0").unwrap().is_w3c());
    }

    #[test]
    fn empty_and_all_zero_ids_are_rejected() {
        assert!(RowId::new("").is_err());
        assert!(SpanId::new("").is_err());
        assert!(TraceId::new("").is_err());
        assert!(SpanId::new("0".repeat(16)).is_err());
        assert!(TraceId::new("0".repeat(32)).is_err());
        // Zeros of another length are not the reserved W3C value.
        assert!(SpanId::new("0".repeat(32)).is_ok());

        let error = SpanId::new("").unwrap_err();
        assert_eq!(error.to_string(), "invalid span id: must not be empty");
    }

    #[test]
    fn ids_serialize_as_strings_and_validate_on_read() {
        let id = SpanId::new("0123456789abcdef").unwrap();
        assert_eq!(serde_json::to_value(&id).unwrap(), "0123456789abcdef");
        assert_eq!(
            serde_json::from_value::<SpanId>(serde_json::json!("0123456789abcdef")).unwrap(),
            id
        );
        assert!(serde_json::from_value::<TraceId>(serde_json::json!("")).is_err());
    }
}

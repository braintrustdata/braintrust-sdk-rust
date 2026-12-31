//! Parsing of ingest keys, which can only write logs to one project.
//!
//! Shared by this crate and `braintrust-sdk-rust`. Not a stable API.

use reqwest::{Url, header::HeaderValue};

/// Why an operation other than logging rejects an ingest key.
pub const LOGGING_ONLY: &str =
    "ingest keys only support logging to their own project; this operation needs an API key";

const TOKEN_PREFIX: &str = "bt-ik-";

/// An ingest key, split into the endpoint it writes to and its token.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct IngestKey {
    endpoint: Url,
    token: String,
    authorization: HeaderValue,
}

impl std::fmt::Debug for IngestKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestKey")
            .field("endpoint", &self.endpoint.as_str())
            .finish_non_exhaustive()
    }
}

/// Why a value is not a usable ingest key. The messages never include it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum InvalidIngestKey {
    #[error(
        "an ingest key must be the full URL, such as https://bt-ik-<token>@<host>/ingest, \
         not only its bt-ik-<token> part"
    )]
    BareToken,
    #[error("not a valid ingest key; expected a URL such as https://bt-ik-<token>@<host>/ingest")]
    Malformed,
}

impl IngestKey {
    /// Parse a credential that may be an ingest key. Returns `None` for other
    /// credentials, such as API keys. URLs and bare ingest tokens are never API
    /// keys, so they are errors unless they are complete ingest keys.
    pub fn parse(value: &str) -> Result<Option<Self>, InvalidIngestKey> {
        let value = value.trim();
        if value.starts_with(TOKEN_PREFIX) {
            return Err(InvalidIngestKey::BareToken);
        }
        let mut endpoint = match Url::parse(value) {
            Ok(url) if matches!(url.scheme(), "http" | "https") => url,
            _ if value.contains("://") => return Err(InvalidIngestKey::Malformed),
            _ => return Ok(None),
        };
        let token = urlencoding::decode(endpoint.username())
            .ok()
            .filter(|token| token.len() > TOKEN_PREFIX.len() && token.starts_with(TOKEN_PREFIX))
            .ok_or(InvalidIngestKey::Malformed)?
            .into_owned();
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| InvalidIngestKey::Malformed)?;
        authorization.set_sensitive(true);
        // These only fail for URLs without a host, which HTTP URLs always have.
        let _ = endpoint.set_username("");
        let _ = endpoint.set_password(None);
        Ok(Some(Self {
            endpoint,
            token,
            authorization,
        }))
    }

    /// The URL to send logs to, without the credentials.
    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    /// The bearer token.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The `Authorization` header value.
    pub fn authorization(&self) -> &HeaderValue {
        &self.authorization
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_split_into_an_unchanged_endpoint_and_token() {
        for (key, endpoint) in [
            (
                "https://bt-ik-example@api.example.com/prefix/ingest",
                "https://api.example.com/prefix/ingest",
            ),
            (
                "https://bt-ik-example@api.example.com/logs3",
                "https://api.example.com/logs3",
            ),
            (
                " https://bt-ik-example:ignored@localhost:8000/custom/events/?a=b%20c\n",
                "https://localhost:8000/custom/events/?a=b%20c",
            ),
        ] {
            let parsed = IngestKey::parse(key).unwrap().unwrap();
            assert_eq!(parsed.endpoint().as_str(), endpoint);
            assert_eq!(parsed.token(), "bt-ik-example");
            assert_eq!(parsed.authorization(), "Bearer bt-ik-example");
            assert!(!format!("{parsed:?}").contains("bt-ik-"));
        }
        let encoded = IngestKey::parse("https://bt-ik-a%3Db@example.com/ingest");
        assert_eq!(encoded.unwrap().unwrap().token(), "bt-ik-a=b");
    }

    #[test]
    fn other_credentials_and_incomplete_keys_are_told_apart() {
        for api_key in ["sk-key", "", "eyJhbGciOi.J9-_x.y", "scheme:value"] {
            assert_eq!(IngestKey::parse(api_key), Ok(None), "{api_key}");
        }
        for bare in ["bt-ik-example", " bt-ik-example@example.com/ingest"] {
            assert_eq!(IngestKey::parse(bare), Err(InvalidIngestKey::BareToken));
        }
        for malformed in [
            "https://example.com/ingest",
            "https://sk-key@example.com/ingest",
            "https://bt-ik-@example.com/ingest",
            "https://bt-ik-example@/ingest",
            "https://bt-ik-example@example.com:port/ingest",
            "https://bt-ik-a%0Ab@example.com/ingest",
            "ftp://bt-ik-example@example.com/ingest",
        ] {
            assert_eq!(
                IngestKey::parse(malformed),
                Err(InvalidIngestKey::Malformed),
                "{malformed}"
            );
        }
    }
}

//! Bearer authentication for the internal control endpoints.

use axum::http::{HeaderMap, header::AUTHORIZATION};

/// Extracts the bearer credential from `Authorization`.
///
/// The scheme is matched case-insensitively per RFC 7235; the credential itself is kept
/// verbatim (only surrounding whitespace is trimmed).
pub(crate) fn bearer_credential(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, credential) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let credential = credential.trim();
    if credential.is_empty() {
        return None;
    }
    Some(credential)
}

/// Constant-time bearer comparison.
///
/// A missing expected token or missing credential is always rejected. Length differences
/// are folded into the comparison instead of short-circuiting.
pub(crate) fn is_authorized(expected: Option<&str>, headers: &HeaderMap) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    let Some(provided) = bearer_credential(headers) else {
        return false;
    };
    constant_time_eq(provided.as_bytes(), expected.as_bytes())
}

fn constant_time_eq(provided: &[u8], expected: &[u8]) -> bool {
    let mut difference = provided.len() ^ expected.len();
    for index in 0..provided.len().max(expected.len()) {
        difference |= usize::from(
            provided.get(index).copied().unwrap_or_default()
                ^ expected.get(index).copied().unwrap_or_default(),
        );
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers_with(value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static(value));
        headers
    }

    #[test]
    fn bearer_credential_accepts_any_scheme_case() {
        assert_eq!(
            bearer_credential(&headers_with("Bearer s3cret")),
            Some("s3cret")
        );
        assert_eq!(
            bearer_credential(&headers_with("bearer s3cret")),
            Some("s3cret")
        );
        assert_eq!(
            bearer_credential(&headers_with("BEARER  s3cret  ")),
            Some("s3cret")
        );
    }

    #[test]
    fn bearer_credential_rejects_other_schemes_and_empty_tokens() {
        assert_eq!(bearer_credential(&headers_with("Basic s3cret")), None);
        assert_eq!(bearer_credential(&headers_with("Bearer ")), None);
        assert_eq!(bearer_credential(&headers_with("Bearer")), None);
        assert_eq!(bearer_credential(&HeaderMap::new()), None);
    }

    #[test]
    fn authorization_requires_the_configured_token() {
        let headers = headers_with("Bearer expected-token");
        assert!(is_authorized(Some("expected-token"), &headers));
        assert!(!is_authorized(Some("other-token"), &headers));
        assert!(!is_authorized(None, &headers));
        assert!(!is_authorized(Some("expected-token"), &HeaderMap::new()));
    }

    #[test]
    fn authorization_rejects_prefixes_and_empty_expected_tokens() {
        let headers = headers_with("Bearer expected-token-extra");
        assert!(!is_authorized(Some("expected-token"), &headers));
        assert!(!is_authorized(Some(""), &headers_with("Bearer ")));
    }
}

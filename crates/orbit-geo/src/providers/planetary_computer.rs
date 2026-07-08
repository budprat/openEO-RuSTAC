//! Microsoft Planetary Computer SAS URL signing + percent-encoding.

/// Sign a Microsoft Planetary Computer asset URL.
///
/// Composes:
/// - [`planetary_computer_sign_endpoint`] — builds the sign URL (pure)
/// - HTTP GET via the supplied client
/// - [`parse_signed_response`] — extracts `href` (pure)
///
/// The HTTP layer is the only un-mocked seam; both pure helpers are
/// covered by unit tests. A live-API test (`#[ignore]` by default,
/// run on demand with `cargo test -- --ignored`) confirms wire compatibility.
#[cfg(feature = "openeo")]
pub async fn sign_planetary_computer_url(
    client: &reqwest::Client,
    raw_asset_url: &str,
) -> crate::Result<String> {
    let endpoint = planetary_computer_sign_endpoint(raw_asset_url);
    let resp = client
        .get(&endpoint)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| crate::Error::Other(format!("PC sign GET {endpoint}: {e}")))?;
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| crate::Error::Other(format!("PC sign body read: {e}")))?;
    parse_signed_response(&bytes)
}

/// Parse the JSON body returned by Microsoft Planetary Computer's
/// `/api/sas/v1/sign` endpoint and extract the `href` field.
///
/// Pure function — no HTTP. Used by [`sign_planetary_computer_url`].
pub fn parse_signed_response(body: &[u8]) -> crate::Result<String> {
    let v: serde_json::Value = serde_json::from_slice(body)
        .map_err(|e| crate::Error::Other(format!("PC sign response JSON: {e}")))?;
    v.get("href")
        .and_then(|h| h.as_str())
        .map(str::to_owned)
        .ok_or_else(|| crate::Error::Other("PC sign response missing 'href' field".into()))
}

/// Build the Microsoft Planetary Computer SAS-signing endpoint URL for a
/// raw asset href. The endpoint is unauthenticated; a GET returns
/// `{ "href": "<signed-url>", "msft:expiry": "<iso8601>" }`.
///
/// Pure function — does no HTTP. The HTTP call lives in
/// [`crate::stac::sign_planetary_computer_url`].
pub fn planetary_computer_sign_endpoint(raw_asset_url: &str) -> String {
    format!(
        "https://planetarycomputer.microsoft.com/api/sas/v1/sign?href={}",
        percent_encode(raw_asset_url)
    )
}

/// RFC-3986-style percent-encoding of every byte that's not an unreserved
/// character. Conservative on purpose — passes colons, slashes, ampersands,
/// equals signs through the encoder so they survive transport as query
/// values.
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_signed_response_extracts_href() {
        let body = br#"{"href":"https://example.com/signed?sig=abc","msft:expiry":"2026-05-21T12:00:00Z"}"#;
        let got = parse_signed_response(body).expect("valid body");
        assert_eq!(got, "https://example.com/signed?sig=abc");
    }

    #[test]
    fn parse_signed_response_errors_on_missing_href() {
        let body = br#"{"oops":"no href here"}"#;
        let result = parse_signed_response(body);
        assert!(result.is_err(), "expected Err, got {result:?}");
    }

    #[test]
    fn parse_signed_response_errors_on_invalid_json() {
        let body = b"{this is not json";
        let result = parse_signed_response(body);
        assert!(result.is_err());
    }

    #[test]
    fn planetary_computer_sign_endpoint_is_correct() {
        let raw = "https://landsateuwest.blob.core.windows.net/landsat-c2/level-2/standard/oli-tirs/2024/B04.tif";
        let endpoint = planetary_computer_sign_endpoint(raw);
        assert!(
            endpoint.starts_with("https://planetarycomputer.microsoft.com/api/sas/v1/sign?href="),
            "endpoint must point at PC sign API, got: {endpoint}"
        );
        // Asset URL must be url-encoded in the query string so colons/slashes survive.
        assert!(
            endpoint.contains("https%3A%2F%2Flandsateuwest.blob.core.windows.net"),
            "asset URL must be percent-encoded inside the query, got: {endpoint}"
        );
    }
}

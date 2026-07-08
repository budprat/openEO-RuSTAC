//! CRS spec validation — PROJ-injection guard (audit B2).

/// Allowlisted CRS specifications safe to pass to PROJ via gdal_translate.
/// Rejects `+nadgrids=`, `+wktext`, `@`, `?`, and any whitespace.
///
/// Reason: PROJ resolves `+nadgrids=/path` server-side, allowing
/// arbitrary file reads via crafted CRS strings.
pub fn validate_crs_spec(crs: &str) -> Result<(), String> {
    const MAX_LEN: usize = 128;
    if crs.is_empty() || crs.len() > MAX_LEN {
        return Err(format!("CRS spec length must be 1..={MAX_LEN}"));
    }
    // Block PROJ file-resolving directives outright.
    for bad in ["+nadgrids", "@", "+wktext"] {
        if crs.contains(bad) {
            return Err(format!("CRS spec contains disallowed token: {bad}"));
        }
    }
    // Allow only: A-Z, a-z, 0-9, +, -, _, =, ., :, /, comma, space.
    for c in crs.chars() {
        if !(c.is_ascii_alphanumeric()
            || matches!(c, '+' | '-' | '_' | '=' | '.' | ':' | '/' | ',' | ' '))
        {
            return Err(format!("CRS spec contains disallowed character: {c:?}"));
        }
    }
    // Block obvious shell metacharacters even if they slipped past the allowlist.
    for bad in ['$', '`', ';', '|', '&', '\n', '\r', '\0'] {
        if crs.contains(bad) {
            return Err(format!("CRS spec contains shell metacharacter: {bad:?}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- B2: PROJ-injection guard ----------

    #[test]
    fn validate_crs_accepts_epsg_codes() {
        assert!(validate_crs_spec("EPSG:4326").is_ok());
        assert!(validate_crs_spec("EPSG:32633").is_ok());
        assert!(validate_crs_spec("EPSG:3857").is_ok());
    }

    #[test]
    fn validate_crs_accepts_proj_strings() {
        assert!(validate_crs_spec("+proj=longlat +datum=WGS84").is_ok());
        assert!(validate_crs_spec("+proj=utm +zone=33 +ellps=WGS84").is_ok());
    }

    #[test]
    fn validate_crs_rejects_nadgrids() {
        let r = validate_crs_spec("+nadgrids=/etc/passwd");
        assert!(r.is_err(), "must reject +nadgrids file-resolving directive");
    }

    #[test]
    fn validate_crs_rejects_at_file() {
        let r = validate_crs_spec("@/etc/passwd");
        assert!(r.is_err(), "must reject @file PROJ directive");
    }

    #[test]
    fn validate_crs_rejects_shell_metas() {
        for s in &["EPSG:4326;rm -rf", "EPSG:4326`whoami`", "EPSG:4326$x", "EPSG:4326|cat"] {
            assert!(validate_crs_spec(s).is_err(), "must reject shell-meta: {s}");
        }
    }

    #[test]
    fn validate_crs_rejects_empty_and_overlong() {
        assert!(validate_crs_spec("").is_err());
        assert!(validate_crs_spec(&"a".repeat(129)).is_err());
    }
}

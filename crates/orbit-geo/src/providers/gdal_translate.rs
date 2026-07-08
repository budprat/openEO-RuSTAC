//! Subprocess downloader — spawn `gdal_translate` to fetch one COG asset.

use super::{validate_crs_spec, CropWindow};

/// Spawn `gdal_translate` to fetch one COG asset locally. This mirrors
/// the upstream raster crate's download strategy — letting GDAL handle range reads,
/// decompression, and any optional cropping rather than streaming raw
/// bytes via reqwest.
///
/// Returns the destination path on success; surfaces a clean error if the
/// subprocess can't be launched (e.g. `gdal_translate` not on `$PATH`) or
/// exits non-zero. Pure-argv construction is covered by
/// [`build_gdal_translate_argv`] tests; the spawn behaviour itself has an
/// `#[ignore]`d test that requires GDAL on PATH.
pub fn download_via_gdal_translate(
    src: &str,
    dst: &std::path::Path,
    crop: Option<CropWindow>,
) -> crate::Result<std::path::PathBuf> {
    // Backwards-compatible: assume EPSG:4326 (openEO default) for the
    // bbox. Callers that already know the bbox CRS (the openEO executor
    // post-A12) should use [`download_via_gdal_translate_with_crs`].
    download_via_gdal_translate_with_crs(src, dst, crop, Some("EPSG:4326"))
}

/// Variant of [`download_via_gdal_translate`] that lets the caller specify
/// the SRS of the `-projwin` coordinates. Pass `None` to interpret the
/// coordinates in the source raster's native CRS (no `-projwin_srs`).
///
/// Added in A12 (honor `spatial_extent.crs` per openEO 1.3.0 spec).
pub fn download_via_gdal_translate_with_crs(
    src: &str,
    dst: &std::path::Path,
    crop: Option<CropWindow>,
    crop_crs: Option<&str>,
) -> crate::Result<std::path::PathBuf> {
    if let Some(parent) = dst.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let argv = build_gdal_translate_argv(src, dst, crop, crop_crs);
    let status = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .status()
        .map_err(|e| {
            crate::Error::Other(format!(
                "spawn `{}`: {e} — is gdal installed and on PATH?",
                argv[0]
            ))
        })?;
    if !status.success() {
        return Err(crate::Error::Other(format!(
            "`{} … {}` exited with status {status}",
            argv[0],
            dst.display()
        )));
    }
    Ok(dst.to_path_buf())
}

/// Build the argv for spawning `gdal_translate` to fetch one asset.
///
/// Pure function — testable without spawning. Used by
/// [`download_via_gdal_translate`].
///
/// `crop_crs` is interpreted per the openEO 1.3.0 `spatial_extent.crs`
/// spec (A12): when both `crop` and `crop_crs` are provided, the SRS is
/// passed via `-projwin_srs <crs>`. When `crop_crs` is `None`, the
/// `-projwin` coordinates are interpreted in the source raster's
/// native CRS (no `-projwin_srs` flag).
#[must_use]
pub fn build_gdal_translate_argv(
    src: &str,
    dst: &std::path::Path,
    crop: Option<CropWindow>,
    crop_crs: Option<&str>,
) -> Vec<String> {
    let mut argv = vec!["gdal_translate".to_string(), "-q".to_string()];
    if let Some(w) = crop {
        argv.push("-projwin".to_string());
        argv.push(w.min_x.to_string());
        argv.push(w.max_y.to_string());
        argv.push(w.max_x.to_string());
        argv.push(w.min_y.to_string());
        // openEO `spatial_extent.crs` (default EPSG:4326). Without the
        // explicit `-projwin_srs`, GDAL interprets projwin in the COG's
        // native CRS (UTM meters for Sentinel-2), collapsing typical
        // degree-scale bboxes to sub-pixel windows and producing 1×1
        // outputs. When `crop_crs` is `None`, the caller has explicitly
        // opted into native-CRS interpretation.
        if let Some(crs) = crop_crs {
            // B2: defense in depth — refuse PROJ injection if a caller
            // somehow reached us without prior validation. Silently drop
            // the flag so the download still works in native CRS rather
            // than break callers; the eval_load.rs entry validator is the
            // primary gate.
            if validate_crs_spec(crs).is_ok() {
                argv.push("-projwin_srs".to_string());
                argv.push(crs.to_string());
            } else {
                tracing::warn!(crs = %crs, "dropping -projwin_srs: CRS spec failed validation");
            }
        }
    }
    // **Audit P1-8**: option-injection defense lives at the URL policy
    // layer (`UrlPolicy::OptionInjection` rejects any href starting with
    // `-` before any subprocess spawn — see
    // `apps/orbit-openeo/src/url_policy.rs`). A POSIX `--` sentinel
    // would be redundant here AND incompatible: GDAL's CLI parser
    // (verified against 3.12.1) raises "ERROR 1: Unknown argument: --"
    // when it sees a bare `--` token.
    argv.push(src.to_string());
    argv.push(dst.display().to_string());
    argv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_gdal_translate_argv_minimal() {
        // No crop window, no crs. Argv: ["gdal_translate", "-q", <src>, <dst>]
        let argv = build_gdal_translate_argv(
            "/vsicurl/https://sentinel-cogs.s3.us-west-2.amazonaws.com/x.tif",
            std::path::Path::new("/tmp/out.tif"),
            None,
            None,
        );
        assert_eq!(argv.len(), 4);
        assert_eq!(argv[0], "gdal_translate");
        assert_eq!(argv[1], "-q");
        assert_eq!(argv[2], "/vsicurl/https://sentinel-cogs.s3.us-west-2.amazonaws.com/x.tif");
        assert_eq!(argv[3], "/tmp/out.tif");
    }

    #[test]
    fn download_via_gdal_translate_reports_clean_error_when_binary_missing() {
        // Temporarily neuter $PATH so `gdal_translate` cannot be found.
        // Verifies our wrapper surfaces a clear error rather than panicking.
        let original = std::env::var_os("PATH");
        // SAFETY: tests run single-threaded by default; we restore PATH before returning.
        unsafe { std::env::set_var("PATH", ""); }

        let dst = std::env::temp_dir().join("orbit_geo_test_should_not_exist.tif");
        let result = download_via_gdal_translate(
            "/vsicurl/https://example.com/x.tif",
            &dst,
            None,
        );

        // Restore PATH immediately so subsequent tests are unaffected.
        if let Some(p) = original {
            unsafe { std::env::set_var("PATH", p); }
        } else {
            unsafe { std::env::remove_var("PATH"); }
        }

        let err = result.expect_err("expected spawn failure");
        let msg = err.to_string();
        assert!(
            msg.contains("gdal_translate") || msg.contains("PATH"),
            "error must mention the missing binary; got: {msg}"
        );
    }

    #[test]
    fn build_gdal_translate_argv_with_crop_window() {
        // -projwin convention: top-left then bottom-right corner.
        // crop_crs is None → no -projwin_srs flag emitted.
        let crop = CropWindow {
            min_x: 13.0,
            max_y: 53.0,
            max_x: 14.0,
            min_y: 52.0,
        };
        let argv = build_gdal_translate_argv(
            "/vsicurl/https://example.com/x.tif",
            std::path::Path::new("/tmp/out.tif"),
            Some(crop),
            None,
        );
        // ["gdal_translate", "-q", "-projwin", "13", "53", "14", "52", src, dst]
        let projwin_idx = argv.iter().position(|s| s == "-projwin").expect("must include -projwin");
        assert_eq!(argv[projwin_idx + 1], "13");
        assert_eq!(argv[projwin_idx + 2], "53");
        assert_eq!(argv[projwin_idx + 3], "14");
        assert_eq!(argv[projwin_idx + 4], "52");
        assert_eq!(argv[argv.len() - 1], "/tmp/out.tif");
        // Without crs argument: ["gdal_translate", "-q", "-projwin", x, y, x, y, src, dst] = 9 args.
        assert_eq!(argv.len(), 9);
    }

    #[test]
    fn build_gdal_translate_argv_with_crop_window_and_crs_emits_projwin_srs() {
        // A12: passing Some("EPSG:4326") must produce the `-projwin_srs EPSG:4326`
        // flag immediately after the four projwin coordinates.
        let crop = CropWindow {
            min_x: 13.0,
            max_y: 53.0,
            max_x: 14.0,
            min_y: 52.0,
        };
        let argv = build_gdal_translate_argv(
            "/vsicurl/https://example.com/x.tif",
            std::path::Path::new("/tmp/out.tif"),
            Some(crop),
            Some("EPSG:4326"),
        );
        // ["gdal_translate", "-q", "-projwin", x, y, x, y, "-projwin_srs", "EPSG:4326", src, dst] = 11
        assert_eq!(argv.len(), 11);
        let srs_idx = argv
            .iter()
            .position(|s| s == "-projwin_srs")
            .expect("must include -projwin_srs when crop_crs is Some");
        assert_eq!(argv[srs_idx + 1], "EPSG:4326");
        // -projwin_srs must appear AFTER the four projwin coords.
        let projwin_idx = argv.iter().position(|s| s == "-projwin").unwrap();
        assert!(srs_idx > projwin_idx + 4, "-projwin_srs must follow the projwin coords");
    }

    #[test]
    fn build_gdal_translate_argv_with_crop_window_no_crs_omits_projwin_srs() {
        // A12: explicit None for crop_crs must skip the -projwin_srs flag entirely,
        // letting GDAL interpret the projwin in the source raster's native CRS.
        let crop = CropWindow {
            min_x: 100_000.0,
            max_y: 500_000.0,
            max_x: 110_000.0,
            min_y: 490_000.0,
        };
        let argv = build_gdal_translate_argv(
            "/vsicurl/https://example.com/x.tif",
            std::path::Path::new("/tmp/out.tif"),
            Some(crop),
            None,
        );
        assert!(
            !argv.iter().any(|s| s == "-projwin_srs"),
            "no -projwin_srs flag when crop_crs is None; argv={argv:?}"
        );
        // 4 (binary+q+src+dst) + 5 (-projwin + 4 coords) = 9
        assert_eq!(argv.len(), 9);
    }

    #[test]
    fn build_gdal_translate_argv_with_crs_but_no_crop_ignores_crs() {
        // No crop window → no projwin → crop_crs argument is irrelevant.
        let argv = build_gdal_translate_argv(
            "/vsicurl/https://example.com/x.tif",
            std::path::Path::new("/tmp/out.tif"),
            None,
            Some("EPSG:4326"),
        );
        assert!(!argv.iter().any(|s| s == "-projwin_srs"));
        assert!(!argv.iter().any(|s| s == "-projwin"));
        assert_eq!(argv.len(), 4);
    }

    #[test]
    fn build_gdal_translate_argv_drops_injection_crs() {
        // Defense in depth: even if a malicious CRS reaches the argv builder,
        // the flag must not be emitted.
        let crop = CropWindow { min_x: 0.0, max_y: 1.0, max_x: 1.0, min_y: 0.0 };
        let argv = build_gdal_translate_argv(
            "/vsicurl/https://example.com/x.tif",
            std::path::Path::new("/tmp/out.tif"),
            Some(crop),
            Some("+nadgrids=/etc/passwd"),
        );
        assert!(!argv.iter().any(|s| s == "-projwin_srs"));
        assert!(!argv.iter().any(|s| s.contains("nadgrids")));
    }
}

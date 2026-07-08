//! Public STAC providers and GDAL VSI URL rewriting.
//!
//! Split by concern into submodules; the full public API is re-exported
//! here so existing `crate::providers::X` paths keep compiling. Built
//! test-first (see the `cfg(test)` block in each submodule).

mod catalog;
mod crs;
mod gdal_translate;
mod in_process;
mod planetary_computer;

pub use catalog::{configure_anonymous_s3, Provider};
pub use crs::validate_crs_spec;
pub use gdal_translate::{
    build_gdal_translate_argv, download_via_gdal_translate, download_via_gdal_translate_with_crs,
};
pub use in_process::download_in_process_with_crs;
#[cfg(feature = "openeo")]
pub use planetary_computer::sign_planetary_computer_url;
pub use planetary_computer::{parse_signed_response, planetary_computer_sign_endpoint};

/// Optional crop window in target CRS coordinates (passed to gdal_translate's `-projwin`).
#[derive(Copy, Clone, Debug)]
pub struct CropWindow {
    /// Left X (e.g. min longitude).
    pub min_x: f64,
    /// Top Y (e.g. max latitude — `-projwin` is top-left then bottom-right).
    pub max_y: f64,
    /// Right X (e.g. max longitude).
    pub max_x: f64,
    /// Bottom Y (e.g. min latitude).
    pub min_y: f64,
}

// Implementation moved to `eo_io::vsi::vsi_rewrite`. Re-exported here for
// backwards compatibility; new code should import directly from `eo_io`.
pub use eo_io::vsi::vsi_rewrite;

// **P2** -- pure-Rust async S3 downloader via `async-tiff` + `object_store`.
// Re-exported here so callers use `orbit_geo::providers::download_via_async_tiff_with_crs`
// for API parity with the subprocess + in-process variants. Implementation
// lives in [`crate::async_download`] (feature `async-tiff`).
#[cfg(feature = "async-tiff")]
pub use crate::async_download::download_via_async_tiff_with_crs;
#[cfg(feature = "async-tiff")]
pub use crate::async_download::{
    download_via_async_tiff_with_crs_and_meta, BandMetadataHint,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vsi_rewrite_https_to_vsicurl() {
        let url = "https://sentinel-cogs.s3.us-west-2.amazonaws.com/sentinel-s2-l2a-cogs/35/U/PA/2026/4/S2A/B04.tif";
        let got = vsi_rewrite(url);
        assert_eq!(
            got,
            "/vsicurl/https://sentinel-cogs.s3.us-west-2.amazonaws.com/sentinel-s2-l2a-cogs/35/U/PA/2026/4/S2A/B04.tif"
        );
    }

    #[test]
    fn vsi_rewrite_s3_protocol_to_vsis3() {
        // s3://bucket/key  →  /vsis3/bucket/key
        // GDAL's VSI S3 driver is more efficient than vsicurl for S3 URIs.
        let got = vsi_rewrite("s3://sentinel-cogs/sentinel-s2-l2a-cogs/35/B04.tif");
        assert_eq!(got, "/vsis3/sentinel-cogs/sentinel-s2-l2a-cogs/35/B04.tif");
    }

    #[test]
    fn vsi_rewrite_already_vsi_passthrough() {
        // Idempotent: already-rewritten URLs must not get a second prefix.
        let v1 = "/vsicurl/https://example.com/x.tif";
        let v2 = "/vsis3/bucket/x.tif";
        let local = "/some/local/path.tif";
        assert_eq!(vsi_rewrite(v1), v1);
        assert_eq!(vsi_rewrite(v2), v2);
        assert_eq!(vsi_rewrite(local), local);
    }
}

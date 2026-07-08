//! Public STAC catalog base-URL constants + anonymous-S3 GDAL configuration.

/// Configure GDAL for efficient anonymous access to AWS Open Data buckets
/// like `sentinel-cogs` (us-west-2) and `usgs-landsat` (us-west-2).
///
/// Sets:
/// - `AWS_NO_SIGN_REQUEST=YES` — anonymous reads, no AWS credentials needed
/// - `GDAL_HTTP_MULTIPLEX=YES` — HTTP/2 multiplexing for parallel range reads
/// - `GDAL_HTTP_VERSION=2`
/// - `VSI_CACHE=TRUE`, `VSI_CACHE_SIZE=26214400` — 25 MB block cache
/// - `GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR` — skips probing sibling files
/// - `CPL_VSIL_CURL_ALLOWED_EXTENSIONS=.tif,.TIF,.tiff,.jp2`
///
/// Idempotent — safe to call from multiple places. Equivalent to the
/// upstream raster crate's `configure_gdal_s3_defaults` (cleanly re-implemented).
pub fn configure_anonymous_s3() {
    let opts: &[(&str, &str)] = &[
        ("AWS_NO_SIGN_REQUEST", "YES"),
        ("GDAL_HTTP_MULTIPLEX", "YES"),
        ("GDAL_HTTP_VERSION", "2"),
        ("VSI_CACHE", "TRUE"),
        ("VSI_CACHE_SIZE", "26214400"),
        ("GDAL_DISABLE_READDIR_ON_OPEN", "EMPTY_DIR"),
        ("CPL_VSIL_CURL_ALLOWED_EXTENSIONS", ".tif,.TIF,.tiff,.jp2"),
    ];
    for (k, v) in opts {
        // set_config_option returns Result but failures here are non-fatal
        // (e.g. running without an initialized GDAL) — log and continue.
        let _ = gdal::config::set_config_option(k, v);
    }
}

/// Pre-configured base URLs for the public STAC catalogs orbit-geo knows
/// how to talk to without extra configuration.
///
/// Pass any of these to [`crate::stac::StacClient::new`] as the catalog
/// root.
pub struct Provider;

impl Provider {
    /// Element 84 Earth Search v1 — free, AWS Open Data, no auth.
    /// Sentinel-2 L2A + Sentinel-1 + Landsat C2 + NAIP + Copernicus DEM.
    pub const EARTH_SEARCH_V1: &'static str = "https://earth-search.aws.element84.com/v1";

    /// Microsoft Planetary Computer — free, requires per-asset SAS signing.
    /// See [`planetary_computer_sign_endpoint`] / [`crate::stac::sign_planetary_computer_url`].
    pub const PLANETARY_COMPUTER: &'static str = "https://planetarycomputer.microsoft.com/api/stac/v1";

    /// USGS Landsat Look — free, no auth. Landsat only.
    pub const USGS_LANDSAT_LOOK: &'static str = "https://landsatlook.usgs.gov/stac-server";

    /// Digital Earth Australia (DEA) — free, regional Sentinel-2 + Landsat ARD.
    pub const DEA: &'static str = "https://explorer.sandbox.dea.ga.gov.au/stac";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configure_anonymous_s3_sets_gdal_options() {
        // Should set the GDAL config keys that allow anonymous access to
        // AWS Open Data buckets (sentinel-cogs, usgs-landsat, etc.). After
        // this call, GDAL_HTTP_MULTIPLEX and AWS_NO_SIGN_REQUEST must be
        // visible via gdal::config::get_config_option.
        configure_anonymous_s3();
        assert_eq!(
            gdal::config::get_config_option("AWS_NO_SIGN_REQUEST", "").unwrap_or_default(),
            "YES"
        );
        assert_eq!(
            gdal::config::get_config_option("GDAL_HTTP_MULTIPLEX", "").unwrap_or_default(),
            "YES"
        );
    }

    #[test]
    fn public_provider_urls_are_known_endpoints() {
        // Smoke test: the four pre-configured public STAC catalogs we depend on.
        // Locking these as constants prevents accidental typos that would only
        // show up at runtime against a real network.
        assert_eq!(
            Provider::EARTH_SEARCH_V1,
            "https://earth-search.aws.element84.com/v1"
        );
        assert_eq!(
            Provider::PLANETARY_COMPUTER,
            "https://planetarycomputer.microsoft.com/api/stac/v1"
        );
        assert_eq!(
            Provider::USGS_LANDSAT_LOOK,
            "https://landsatlook.usgs.gov/stac-server"
        );
        assert_eq!(
            Provider::DEA,
            "https://explorer.sandbox.dea.ga.gov.au/stac"
        );
    }
}

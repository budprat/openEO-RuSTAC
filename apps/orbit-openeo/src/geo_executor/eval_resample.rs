//! resample_spatial process arm — reprojects every (band, scene) raster to a
//! target EPSG via `orbit_geo::gdal_utils::warp`.

use std::path::PathBuf;

use serde_json::{json, Value};

use crate::data_cube::DataCube;
use crate::executor::ExecError;

use super::GeoExecutor;

impl GeoExecutor {
    /// openEO `resample_spatial` — reproject a cube to a target EPSG via
    /// `orbit_geo::gdal_utils::warp`.
    ///
    /// **M2 (process audit)**: previously warped only the FIRST band of the
    /// FIRST scene and dropped the rest. It now reprojects EVERY (band, scene)
    /// raster and returns a `__cube` preserving the band map (one warped file
    /// per scene per band). A `__raster` input still returns a single
    /// `__raster` (back-compat). `resolution` is not yet supported by the
    /// underlying warp helper; supplying a non-zero `resolution` is rejected
    /// rather than silently ignored.
    pub(super) fn eval_resample_spatial(
        &self,
        mut args: std::collections::BTreeMap<String, Value>,
    ) -> Result<Value, ExecError> {
        let target_epsg = args
            .get("projection")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| ExecError::InvalidGraph(
                "resample_spatial: numeric `projection` (EPSG code) is required".into(),
            ))? as u32;
        // Reject a non-zero `resolution` instead of silently ignoring it
        // (same silent-wrong-answer class as the filter_* no-ops).
        if let Some(res) = args.get("resolution") {
            let nonzero = match res {
                Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
                Value::Array(a) => a.iter().any(|v| v.as_f64().map(|f| f != 0.0).unwrap_or(false)),
                _ => false,
            };
            if nonzero {
                return Err(ExecError::InvalidGraph(
                    "resample_spatial: `resolution` is not supported by this backend \
                     (projection-only reprojection); omit it or set it to 0".into(),
                ));
            }
        }
        let data = args
            .remove("data")
            .ok_or_else(|| ExecError::InvalidGraph("resample_spatial: missing `data`".into()))?;

        let warp_one = |src: &PathBuf, tag: &str| -> Result<PathBuf, ExecError> {
            let dst = self.scratch_tif(&format!("warp_epsg{target_epsg}_{tag}"));
            orbit_geo::gdal_utils::warp(src, &dst, target_epsg)
                .map_err(|e| ExecError::Backend(format!("resample_spatial: warp {tag}: {e}")))
        };

        // __raster input → single warped __raster (back-compat).
        if let Some(raster) = data.get("__raster") {
            let path_val = raster
                .get("path")
                .cloned()
                .ok_or_else(|| ExecError::InvalidGraph(
                    "resample_spatial: __raster missing `path`".into(),
                ))?;
            let src_path: PathBuf = serde_json::from_value(path_val).map_err(|e| {
                ExecError::InvalidGraph(format!("resample_spatial: bad raster.path: {e}"))
            })?;
            let warped = warp_one(&src_path, "r")?;
            return Ok(json!({
                "__raster": {
                    "path": warped,
                    "media_type": "image/tiff",
                    "produced_by": "resample_spatial",
                    "target_epsg": target_epsg,
                }
            }));
        }

        // __cube input → warp every (band, scene), preserve the band map.
        if data.get("__cube").is_some() {
            let mut cube = DataCube::from_envelope_owned(data).map_err(|e| {
                ExecError::InvalidGraph(format!("resample_spatial: bad __cube: {e}"))
            })?;
            if cube.bands.is_empty() {
                return Err(ExecError::Backend(
                    "resample_spatial: __cube.bands is empty".into(),
                ));
            }
            let band_keys: Vec<String> = cube.bands.keys().cloned().collect();
            for band_key in &band_keys {
                let paths = cube.take_band(band_key).map_err(|_| {
                    ExecError::Backend(format!("resample_spatial: band `{band_key}` vanished"))
                })?;
                let mut out_paths: Vec<PathBuf> = Vec::with_capacity(paths.len());
                for (t, src) in paths.iter().enumerate() {
                    out_paths.push(warp_one(src, &format!("{band_key}_t{t}"))?);
                }
                cube.bands.insert(band_key.clone(), out_paths);
            }
            // Reprojection invalidates the stored EPSG:4326 bbox; clear it so
            // downstream consumers re-derive from the warped rasters.
            cube.bbox = None;
            cube.extras.insert("target_epsg".into(), Value::from(target_epsg));
            return Ok(cube.to_envelope());
        }

        Err(ExecError::InvalidGraph(
            "resample_spatial: `data` must be a __raster or __cube handle".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::ProcessGraphExecutor;

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "orbit-geoexec-test-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }
    fn graph(args: serde_json::Value) -> serde_json::Value {
        json!({ "process": { "process_graph": args } })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resample_spatial_missing_projection_is_invalid_graph() {
        let body = graph(json!({
            "r": { "process_id": "resample_spatial",
                   "arguments": { "data": { "__raster": { "path": "/tmp/x.tif" } } },
                   "result": true }
        }));
        let r = GeoExecutor::new().run_sync(&body).await;
        assert!(matches!(r, Err(ExecError::InvalidGraph(_))), "got {r:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resample_spatial_non_handle_data_is_invalid_graph() {
        let body = graph(json!({
            "r": { "process_id": "resample_spatial",
                   "arguments": { "data": 42, "projection": 3857 },
                   "result": true }
        }));
        let r = GeoExecutor::new().run_sync(&body).await;
        assert!(matches!(r, Err(ExecError::InvalidGraph(_))), "got {r:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resample_spatial_warps_real_geotiff_via_gdal_utils() {
        // Generate a small fixture EPSG:4326 GeoTIFF, then warp it to EPSG:3857.
        let scratch = temp_root("warp");
        let src = scratch.join("src.tif");
        let driver = gdal::DriverManager::get_driver_by_name("GTiff").unwrap();
        let mut ds = driver
            .create_with_band_type::<i16, _>(&src, 4, 4, 1).unwrap();
        ds.set_geo_transform(&[12.0, 0.1, 0.0, 46.0, 0.0, -0.1]).unwrap();
        let srs = gdal::spatial_ref::SpatialRef::from_epsg(4326).unwrap();
        ds.set_spatial_ref(&srs).unwrap();
        let mut band = ds.rasterband(1).unwrap();
        let mut buf = gdal::raster::Buffer::new((4, 4), vec![1i16; 16]);
        band.write::<i16>((0, 0), (4, 4), &mut buf).unwrap();
        drop(band); drop(ds);

        let exe = GeoExecutor::new().with_scratch_dir(scratch.clone());
        let body = graph(json!({
            "r": { "process_id": "resample_spatial",
                   "arguments": {
                       "data": { "__raster": { "path": src.to_str().unwrap() } },
                       "projection": 3857
                   },
                   "result": true }
        }));
        // Result node is resample_spatial (not save_result), so we expect JSON.
        let r = exe.run_sync(&body).await.unwrap();
        assert_eq!(r.content_type, "application/json");
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(v["__raster"]["produced_by"], "resample_spatial");
        assert_eq!(v["__raster"]["target_epsg"], 3857);
        let out_path = v["__raster"]["path"].as_str().unwrap();
        assert!(std::path::Path::new(out_path).exists(), "warp output missing");
        // The warp should produce a real TIFF.
        let bytes = std::fs::read(out_path).unwrap();
        assert!(bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*"));
        let _ = std::fs::remove_dir_all(&scratch);
    }
}

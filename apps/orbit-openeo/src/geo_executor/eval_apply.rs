//! `apply(data, process, context?)` — openEO 1.3.0 per-pixel sub-callback process.
//!
//! The `process` argument is a Process object whose `process_graph`
//! evaluates per pixel. The sub-graph receives the pixel value via
//! `from_parameter("x")` and yields a new per-pixel value.
//!
//! The sub-graph is a small DAG of pure-numeric processes (arithmetic,
//! comparison, boolean, basic statistics). The interpreter lives in
//! `sub_graph.rs` — see `sub_graph::apply_pure_numeric_op` for the
//! supported set.

use std::path::PathBuf;

use ndarray::Array3;
use orbit_geo::types::{BlockSize, Dimension, ImageResolution};
use orbit_geo::{LayerMapping, RasterDataBlock, RasterDataset, RasterDatasetBuilder};
use serde_json::Value;

use crate::data_cube::DataCube;
use crate::executor::ExecError;

use super::sub_graph::eval_apply_subgraph;
use super::{GeoExecutor, SENTINEL_NDVI_NA};

impl GeoExecutor {
    /// openEO `apply(data, process, context?)` — per-pixel sub-callback.
    ///
    /// For each scene of `data.__cube`'s primary index/band, opens the
    /// raster as `RasterDataset<f32>`, runs the worker per pixel where
    /// each pixel is bound to `from_parameter("x")` in the sub-graph,
    /// and writes a new GeoTIFF per scene.
    ///
    /// Returns a new `__cube` with the same band name but updated paths.
    pub(super) async fn eval_apply(
        &self,
        mut args: std::collections::BTreeMap<String, Value>,
    ) -> Result<Value, ExecError> {
        let process = args
            .remove("process")
            .ok_or_else(|| ExecError::InvalidGraph("apply: missing `process` sub-callback".into()))?;
        // Validate sub-graph shape up front (before any I/O) and capture
        // for the worker.
        let sub_pg_val = match process {
            Value::Object(mut m) => m.remove("process_graph").ok_or_else(|| {
                ExecError::InvalidGraph(
                    "apply: `process` must be a Process object with `process_graph`".into(),
                )
            })?,
            _ => {
                return Err(ExecError::InvalidGraph(
                    "apply: `process` must be a Process object with `process_graph`".into(),
                ));
            }
        };
        // Tiny smoke-test with x = 0.0 to surface graph-shape errors before
        // we touch the file system.
        let _ = eval_apply_subgraph(&sub_pg_val, 0.0)?;

        let data = args
            .remove("data")
            .ok_or_else(|| ExecError::InvalidGraph("apply: missing `data`".into()))?;
        let mut cube = DataCube::from_envelope_owned(data).map_err(|e| {
            ExecError::InvalidGraph(format!(
                "apply: input is not a downloaded cube (run load_collection + ndvi first): {e}"
            ))
        })?;
        // **BUG-005 fix (2026-05-24)**: iterate over EVERY non-SCL band
        // (was: pick one allow-listed band and silently drop the rest).
        // openEO `apply(data, process)` spec: "Applies a unary process
        // (anything in `data` is replaced with the result of the inner
        // process) **on every value** in the data cube" — i.e. every
        // band, every scene, every pixel. Previously the impl picked one
        // band and dropped the others; post-merge_cubes multi-band cubes
        // therefore lost data.
        //
        // SCL (categorical 0..=11) is excluded from the per-pixel math
        // because the inner process is numeric and would corrupt the
        // classification labels. SCL is forwarded unchanged.
        let band_keys: Vec<String> = cube
            .bands
            .keys()
            .filter(|k| k.as_str() != "SCL")
            .cloned()
            .collect();
        if band_keys.is_empty() {
            return Err(ExecError::InvalidGraph(
                "apply: __cube.bands has no non-SCL band to apply over".into(),
            ));
        }
        for k in &band_keys {
            super::identifier::validate_identifier(k, "apply.band_key")?;
        }

        let n_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);

        // Per-band: take paths, apply math per scene, accumulate output paths.
        let mut applied_bands: std::collections::BTreeMap<String, Vec<PathBuf>> =
            std::collections::BTreeMap::new();
        let mut scene_count_max: u64 = 0;
        for band_key in &band_keys {
            // **Reflectance scale (Option B, 2026-05-25)**: if this band
            // carries a DN→physical scale (from STAC raster:bands.scale),
            // convert each pixel `v -> v*scale + offset` BEFORE the user's
            // sub-graph runs, so absolute-value math (thresholds, EVI, …)
            // sees true reflectance, not raw DN. Identity (1.0, 0.0) for
            // bands without scale metadata (no-op). The OUTPUT band is in
            // physical units, so it is NOT re-registered in band_scales.
            let (scale, offset): (f64, f64) =
                cube.band_scales.get(band_key).copied().unwrap_or((1.0, 0.0));
            let paths: Vec<PathBuf> = cube.take_band(band_key).map_err(|_| {
                ExecError::InvalidGraph(format!("apply: band `{band_key}` vanished from cube"))
            })?;
            if paths.is_empty() {
                return Err(ExecError::Backend(
                    format!("apply: empty band `{band_key}` in input cube"),
                ));
            }
            scene_count_max = scene_count_max.max(paths.len() as u64);

            let mut out_paths: Vec<PathBuf> = Vec::with_capacity(paths.len());
            for (t, in_path) in paths.iter().enumerate() {
            // Build a (T=1, layers=1, R, C) f32 dataset for this scene.
            let mut rds: RasterDataset<f32> = RasterDatasetBuilder::<f32>::from_files(
                std::slice::from_ref(in_path),
            )
            .map_err(|e| ExecError::Backend(format!("apply: builder t={t}: {e}")))?
            .resolution(ImageResolution { x: 10.0, y: -10.0 })
            .block_size(BlockSize {
                rows: self.crop_size as usize,
                cols: self.crop_size as usize,
            })
            .build()
            .map_err(|e| ExecError::Backend(format!("apply: build t={t}: {e}")))?;
            rds.metadata.shape.times = 1;
            rds.metadata.shape.layers = 1;
            rds.layer_mappings = vec![
                LayerMapping { source: in_path.clone(), time_pos: 0, layer_pos: 0, band: 1 },
            ];

            // Clone the sub_pg into the worker closure (Arc'd is overkill;
            // serde Value clones are cheap structurally).
            let sub_pg = sub_pg_val.clone();
            let (w_scale, w_offset) = (scale, offset);
            let worker = move |rdb: &RasterDataBlock<f32>, _dim: Dimension| -> Array3<f32> {
                let r = rdb.rows();
                let c = rdb.cols();
                let mut out = Array3::<f32>::from_elem((1, r, c), SENTINEL_NDVI_NA);
                for row in 0..r {
                    for col in 0..c {
                        let v = rdb.data[[0, 0, row, col]];
                        if !v.is_finite() || v == SENTINEL_NDVI_NA {
                            continue;
                        }
                        // Option B: DN → physical reflectance before the
                        // user's process. Identity when (1.0, 0.0).
                        let scaled = v as f64 * w_scale + w_offset;
                        match eval_apply_subgraph(&sub_pg, scaled) {
                            Ok(n) if n.is_finite() => out[[0, row, col]] = n as f32,
                            Ok(_) => {
                                // Non-finite (NaN/Inf) — treat as NA.
                            }
                            Err(ExecError::PerPixelComputation(_)) => {
                                // B4: only pixel-specific arithmetic errors
                                // are swallowed → NA. Structural graph errors
                                // are caught by the upfront smoke test below
                                // and propagated at the call site.
                            }
                            Err(_) => {
                                // Structural error reaching here is unexpected
                                // (upfront smoke test should have caught it);
                                // keep NA so we never panic from a worker.
                                // Logged for visibility.
                                tracing::warn!(
                                    "apply: unexpected structural error during per-pixel eval;                                      upfront smoke test should have caught this"
                                );
                            }
                        }
                    }
                }
                out
            };

            let out_path = self.scratch_dir.join(format!(
                "apply_{band_key}_t{t}_{}.tif",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            rds.apply_reduction::<f32, _>(
                worker,
                Dimension::Layer,
                n_threads,
                &out_path,
                SENTINEL_NDVI_NA,
            )
            .map_err(|e| ExecError::Backend(format!("apply: apply_reduction t={t}: {e}")))?;
            out_paths.push(out_path);
            } // end per-scene loop
            applied_bands.insert(band_key.clone(), out_paths);
        } // end per-band loop

        // Build the output cube: insert every applied band's new paths,
        // then forward any remaining bands (SCL) that we did not touch.
        let mut out_cube = DataCube::new();
        let layer_names: Vec<String> = applied_bands.keys().cloned().collect();
        for (k, v) in applied_bands {
            out_cube.bands.insert(k, v);
        }
        // Forward remaining bands (e.g. SCL) — moved by value.
        for (k, v) in std::mem::take(&mut cube.bands) {
            out_cube.bands.insert(k, v);
        }
        out_cube.bbox = cube.bbox.clone();
        out_cube.scene_count = Some(scene_count_max);
        out_cube.times = Some(scene_count_max);
        out_cube.layers = Some(layer_names.len() as u64);
        out_cube.layer_names = Some(layer_names);
        Ok(out_cube.to_envelope())
    }
}

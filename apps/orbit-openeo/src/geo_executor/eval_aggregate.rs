//! Spatial aggregation process arms — aggregate_spatial (openEO standard),
//! aggregate_spatial_point/_polygon (orbit extensions), zonal_histogram.

use serde_json::{json, Value};

use crate::data_cube::DataCube;
use crate::executor::ExecError;

use super::eval_reduce::{apply_reducer, parse_reducer_subgraph, ReducerKind};
use super::{extract_raster_path, GeoExecutor, SENTINEL_NDVI_NA};

impl GeoExecutor {
    /// openEO standard `aggregate_spatial(data, geometries, reducer)` (M3,
    /// process audit). Previously only the orbit extensions
    /// `aggregate_spatial_polygon`/`_point` existed, so a client calling the
    /// spec process got `UnknownProcess`.
    ///
    /// For each input geometry (GeoJSON polygon, world coords assumed
    /// EPSG:4326) and each scene of the cube's primary band, the geometry is
    /// reprojected into the raster CRS, rasterised, and the inside-pixel
    /// values are collapsed with the `reducer` callback. Returns a vector-cube
    /// JSON: `data[geometry_index][scene_index]`.
    ///
    /// v1 scope: a single statistical `reducer` (mean/min/max/sum/median/
    /// count/first/last/sd/variance); compound reducer callbacks are rejected.
    pub(super) fn eval_aggregate_spatial(
        &self,
        mut args: std::collections::BTreeMap<String, Value>,
    ) -> Result<Value, ExecError> {
        use eo_vector::{PolygonRing, Rasterizer, ScanlineRasterizer};
        use gdal::spatial_ref::{AxisMappingStrategy, CoordTransform, SpatialRef};

        let reducer_val = args.get("reducer").ok_or_else(|| {
            ExecError::InvalidGraph("aggregate_spatial: missing `reducer` callback".into())
        })?;
        let red = match parse_reducer_subgraph(reducer_val)? {
            ReducerKind::Builtin(r) => r,
            ReducerKind::SubGraph(_) => {
                return Err(ExecError::InvalidGraph(
                    "aggregate_spatial: compound reducer callbacks are not supported; \
                     use a single statistical reducer (mean/min/max/sum/median/count/…)".into(),
                ))
            }
        };
        let geometries = args.get("geometries").ok_or_else(|| {
            ExecError::InvalidGraph("aggregate_spatial: missing `geometries`".into())
        })?;
        let rings_world = collect_exterior_rings(geometries);
        if rings_world.is_empty() {
            return Err(ExecError::InvalidGraph(
                "aggregate_spatial: no polygon geometries found (expected GeoJSON polygons)".into(),
            ));
        }
        let data = args.remove("data").ok_or_else(|| {
            ExecError::InvalidGraph("aggregate_spatial: missing `data`".into())
        })?;
        let mut cube = DataCube::from_envelope_owned(data).map_err(|e| {
            ExecError::InvalidGraph(format!("aggregate_spatial: input is not a cube: {e}"))
        })?;
        // Primary band: a canonical index band if present, else first non-SCL.
        const F32_INDEX_BANDS: &[&str] = &["ndvi", "ndmi", "ndwi", "evi", "savi", "msavi"];
        let band_key: String = F32_INDEX_BANDS
            .iter()
            .find(|k| cube.bands.contains_key(**k))
            .map(|s| s.to_string())
            .or_else(|| cube.bands.keys().find(|k| k.as_str() != "SCL").cloned())
            .ok_or_else(|| ExecError::InvalidGraph(
                "aggregate_spatial: cube has no usable band".into(),
            ))?;
        let paths = cube.take_band(&band_key).map_err(|_| {
            ExecError::Backend(format!("aggregate_spatial: band `{band_key}` vanished"))
        })?;

        // data[geometry_index][scene_index].
        let mut data_out: Vec<Vec<Value>> = vec![Vec::with_capacity(paths.len()); rings_world.len()];

        for path in &paths {
            let ds = gdal::Dataset::open(path)
                .map_err(|e| ExecError::Backend(format!("aggregate_spatial: open {}: {e}", path.display())))?;
            let gt = ds.geo_transform()
                .map_err(|e| ExecError::Backend(format!("aggregate_spatial: geo_transform: {e}")))?;
            let band = ds.rasterband(1)
                .map_err(|e| ExecError::Backend(format!("aggregate_spatial: rasterband: {e}")))?;
            let (cols, rows) = band.size();
            let buf: gdal::raster::Buffer<f32> = band
                .read_as::<f32>((0, 0), (cols, rows), (cols, rows), None)
                .map_err(|e| ExecError::Backend(format!("aggregate_spatial: read: {e}")))?;
            let raster: Vec<f32> = buf.into_shape_and_vec().1;

            // Transform EPSG:4326 → raster CRS (skip if the raster is already
            // geographic / has no spatial ref).
            let mut raster_sr = ds.spatial_ref().ok();
            let xform = if let Some(sr) = raster_sr.as_mut() {
                sr.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
                let mut src = SpatialRef::from_epsg(4326)
                    .map_err(|e| ExecError::Backend(format!("aggregate_spatial: epsg4326: {e}")))?;
                src.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
                Some(CoordTransform::new(&src, sr)
                    .map_err(|e| ExecError::Backend(format!("aggregate_spatial: CoordTransform: {e}")))?)
            } else {
                None
            };

            let (pix_w, pix_h) = (gt[1], gt[5]);
            if pix_w == 0.0 || pix_h == 0.0 {
                return Err(ExecError::Backend(
                    "aggregate_spatial: degenerate geo_transform".into(),
                ));
            }

            for (gi, ring_world) in rings_world.iter().enumerate() {
                // World (lon,lat) → raster CRS → pixel (col,row).
                let mut xs: Vec<f64> = ring_world.iter().map(|(x, _)| *x).collect();
                let mut ys: Vec<f64> = ring_world.iter().map(|(_, y)| *y).collect();
                if let Some(xf) = &xform {
                    let mut zs = vec![0.0f64; xs.len()];
                    if let Err(e) = xf.transform_coords(&mut xs, &mut ys, &mut zs) {
                        return Err(ExecError::Backend(format!("aggregate_spatial: transform_coords: {e}")));
                    }
                }
                let verts: Vec<(f64, f64)> = xs
                    .iter()
                    .zip(ys.iter())
                    .map(|(&x, &y)| ((x - gt[0]) / pix_w, (y - gt[3]) / pix_h))
                    .collect();
                let pix_ring = PolygonRing { vertices: verts };
                let value = if pix_ring.is_valid() {
                    match ScanlineRasterizer.rasterise(&pix_ring, rows, cols) {
                        Ok(mask) => {
                            let mut vals: Vec<f32> = mask
                                .iter()
                                .zip(raster.iter())
                                .filter_map(|(&m, &v)| {
                                    if m == 1 && v.is_finite() && v != SENTINEL_NDVI_NA {
                                        Some(v)
                                    } else {
                                        None
                                    }
                                })
                                .collect();
                            if vals.is_empty() {
                                Value::Null
                            } else {
                                let r = apply_reducer(&mut vals, red);
                                serde_json::Number::from_f64(r as f64)
                                    .map(Value::Number)
                                    .unwrap_or(Value::Null)
                            }
                        }
                        Err(_) => Value::Null,
                    }
                } else {
                    Value::Null
                };
                data_out[gi].push(value);
            }
        }

        Ok(json!({
            "aggregate_spatial": {
                "band": band_key,
                "reducer": red.name(),
                "geometry_count": rings_world.len(),
                "scene_count": paths.len(),
                "data": data_out,
            }
        }))
    }

    /// orbit-extension `aggregate_spatial_point` — sample raster values
    /// at world-coordinate points via `orbit_geo::sampling::sample`.
    /// `data` is a __raster handle; `points` is an array of `[x, y]`.
    pub(super) fn eval_aggregate_spatial_point(
        &self,
        args: std::collections::BTreeMap<String, Value>,
    ) -> Result<Value, ExecError> {
        let data_path = extract_raster_path(args.get("data"), "data")?;
        let points_arr = args
            .get("points")
            .and_then(|v| v.as_array())
            .ok_or_else(|| ExecError::InvalidGraph(
                "aggregate_spatial_point: `points` must be an array".into(),
            ))?;
        let mut pts: Vec<(f64, f64)> = Vec::with_capacity(points_arr.len());
        for (i, p) in points_arr.iter().enumerate() {
            let pair = p.as_array().ok_or_else(|| ExecError::InvalidGraph(
                format!("points[{i}] must be [x,y]"),
            ))?;
            if pair.len() != 2 {
                return Err(ExecError::InvalidGraph(format!(
                    "points[{i}]: expected [x,y], got len={}", pair.len()
                )));
            }
            let x = pair[0].as_f64().ok_or_else(|| {
                ExecError::InvalidGraph(format!("points[{i}][0] not a number"))
            })?;
            let y = pair[1].as_f64().ok_or_else(|| {
                ExecError::InvalidGraph(format!("points[{i}][1] not a number"))
            })?;
            pts.push((x, y));
        }

        // Build a minimal RasterDataset around the single i16 raster.
        let rds = self.single_file_dataset::<i16>(&data_path, "agg_point:")?;

        let samples = orbit_geo::sampling::sample::<i16>(&rds, &pts);
        let samples_json: Vec<Value> = samples
            .into_iter()
            .map(|s| match s {
                Some(v) => Value::from(v as i64),
                None => Value::Null,
            })
            .collect();
        Ok(json!({
            "samples": samples_json,
            "count": pts.len(),
        }))
    }

    /// orbit-extension `aggregate_spatial_polygon` — per-polygon mean of
    /// raster values, via `eo_vector::{ScanlineRasterizer, SimpleZonalStats}`.
    ///
    /// Inputs:
    ///   - `data`: `__raster` handle pointing at a single-band i16 GeoTIFF
    ///   - `geometries`: JSON array of `{"coordinates": [[x,y], ...]}`
    ///     rings (GeoJSON-ish; coordinates are pixel-space for this v1)
    ///
    /// Output: `{"means": [f64, ...], "polygon_count": N}` indexed by
    /// the order of the input geometries.
    pub(super) fn eval_aggregate_spatial_polygon(
        &self,
        args: std::collections::BTreeMap<String, Value>,
    ) -> Result<Value, ExecError> {
        use eo_vector::{PolygonRing, SimpleZonalStats, ZonalStats};
        let data_path = extract_raster_path(args.get("data"), "data")?;
        let geoms = args
            .get("geometries")
            .and_then(|v| v.as_array())
            .ok_or_else(|| ExecError::InvalidGraph(
                "aggregate_spatial_polygon: `geometries` must be an array".into(),
            ))?;
        if geoms.is_empty() {
            return Err(ExecError::InvalidGraph(
                "aggregate_spatial_polygon: at least one polygon required".into(),
            ));
        }
        // Decode each geometry into a PolygonRing.
        let mut rings: Vec<PolygonRing> = Vec::with_capacity(geoms.len());
        for (i, g) in geoms.iter().enumerate() {
            let coords = g
                .get("coordinates")
                .and_then(|c| c.as_array())
                .ok_or_else(|| ExecError::InvalidGraph(format!(
                    "geometries[{i}]: missing `coordinates` array"
                )))?;
            let mut verts: Vec<(f64, f64)> = Vec::with_capacity(coords.len());
            for (j, pair) in coords.iter().enumerate() {
                let p = pair.as_array().ok_or_else(|| ExecError::InvalidGraph(
                    format!("geometries[{i}].coordinates[{j}] must be [x,y]"),
                ))?;
                if p.len() != 2 {
                    return Err(ExecError::InvalidGraph(format!(
                        "geometries[{i}].coordinates[{j}]: expected [x,y], got len={}",
                        p.len()
                    )));
                }
                let x = p[0].as_f64().ok_or_else(|| {
                    ExecError::InvalidGraph(format!("geometries[{i}].coordinates[{j}][0] not a number"))
                })?;
                let y = p[1].as_f64().ok_or_else(|| {
                    ExecError::InvalidGraph(format!("geometries[{i}].coordinates[{j}][1] not a number"))
                })?;
                verts.push((x, y));
            }
            let ring = PolygonRing { vertices: verts };
            if !ring.is_valid() {
                return Err(ExecError::InvalidGraph(format!(
                    "geometries[{i}]: polygon needs ≥3 vertices"
                )));
            }
            rings.push(ring);
        }

        // Read the raster as a single i16 buffer via GDAL.
        let ds = gdal::Dataset::open(&data_path)
            .map_err(|e| ExecError::Backend(format!("open {}: {e}", data_path.display())))?;
        let band = ds.rasterband(1)
            .map_err(|e| ExecError::Backend(format!("rasterband: {e}")))?;
        let (cols, rows) = band.size();
        let buffer: gdal::raster::Buffer<i16> = band
            .read_as::<i16>((0, 0), (cols, rows), (cols, rows), None)
            .map_err(|e| ExecError::Backend(format!("read raster: {e}")))?;
        let raster: Vec<i16> = buffer.into_shape_and_vec().1;

        // Compute means.
        let means = SimpleZonalStats
            .mean::<i16>(&rings, &raster, rows, cols)
            .map_err(|e| ExecError::Backend(format!("zonal mean: {e}")))?;
        Ok(json!({
            "means": means,
            "polygon_count": rings.len(),
        }))
    }

    /// orbit-extension `zonal_histogram` — per-zone pixel counts via
    /// `orbit_geo::zonal_stats::zonal_histogram`. Inputs are two
    /// `__raster` handles (data + zone mask). Returns
    /// `{"histogram": {"<zone>": <count>, ...}, "total": N}`.
    pub(super) fn eval_zonal_histogram(
        &self,
        args: std::collections::BTreeMap<String, Value>,
    ) -> Result<Value, ExecError> {
        let data_path = extract_raster_path(args.get("data"), "data")?;
        let mask_path = extract_raster_path(args.get("mask"), "mask")?;

        // Build minimal datasets around each path. Layer mapping: 1 band, 1 time.
        let data_rds = self.single_file_dataset::<i16>(&data_path, "zonal_histogram: data")?;
        let mask_rds = self.single_file_dataset::<u8>(&mask_path, "zonal_histogram: mask")?;

        let hist = orbit_geo::zonal_stats::zonal_histogram::<i16, u8>(&data_rds, &mask_rds)
            .map_err(|e| ExecError::Backend(format!("zonal_histogram: {e}")))?;
        let mut by_key = serde_json::Map::new();
        let mut total: u64 = 0;
        // Sort keys for deterministic output (BTreeMap-ish ordering).
        let mut entries: Vec<(i16, u64)> = hist.into_iter().collect();
        entries.sort_by_key(|(k, _)| *k);
        for (k, v) in entries {
            by_key.insert(k.to_string(), Value::from(v));
            total += v;
        }
        Ok(json!({ "histogram": Value::Object(by_key), "total": total }))
    }
}

/// Extract exterior rings (as `Vec<(x, y)>`) from a GeoJSON value. Handles
/// `Polygon`, `MultiPolygon`, `Feature`, `FeatureCollection`,
/// `GeometryCollection`, an openEO geometries array, and a bare coordinates
/// array. Only the exterior ring (first ring) of each polygon is used —
/// holes are ignored in this v1.
fn collect_exterior_rings(v: &Value) -> Vec<Vec<(f64, f64)>> {
    let mut out: Vec<Vec<(f64, f64)>> = Vec::new();
    collect_rings_inner(v, &mut out);
    out
}

/// True if `v` is a `[x, y, ...]` coordinate pair.
fn is_coord_pair(v: &Value) -> bool {
    matches!(v, Value::Array(a) if a.len() >= 2 && a[0].is_number() && a[1].is_number())
}

/// A linear ring is an array of coordinate pairs (`[[x,y], [x,y], ...]`).
fn ring_from_value(v: &Value) -> Option<Vec<(f64, f64)>> {
    let arr = v.as_array()?;
    if arr.len() < 3 || !arr.iter().all(is_coord_pair) {
        return None;
    }
    Some(
        arr.iter()
            .filter_map(|p| {
                let a = p.as_array()?;
                Some((a[0].as_f64()?, a[1].as_f64()?))
            })
            .collect(),
    )
}

fn collect_rings_inner(v: &Value, out: &mut Vec<Vec<(f64, f64)>>) {
    match v {
        Value::Object(map) => {
            let kind = map.get("type").and_then(|t| t.as_str());
            match kind {
                Some("Polygon") => {
                    // coordinates = [ exterior_ring, hole1, ... ]
                    if let Some(rings) = map.get("coordinates").and_then(|c| c.as_array()) {
                        if let Some(ext) = rings.first().and_then(ring_from_value) {
                            out.push(ext);
                        }
                    }
                }
                Some("MultiPolygon") => {
                    if let Some(polys) = map.get("coordinates").and_then(|c| c.as_array()) {
                        for poly in polys {
                            if let Some(ext) = poly.as_array().and_then(|r| r.first()).and_then(ring_from_value) {
                                out.push(ext);
                            }
                        }
                    }
                }
                Some("Feature") => {
                    if let Some(g) = map.get("geometry") {
                        collect_rings_inner(g, out);
                    }
                }
                Some("FeatureCollection") => {
                    if let Some(feats) = map.get("features").and_then(|f| f.as_array()) {
                        for f in feats {
                            collect_rings_inner(f, out);
                        }
                    }
                }
                Some("GeometryCollection") => {
                    if let Some(geoms) = map.get("geometries").and_then(|g| g.as_array()) {
                        for g in geoms {
                            collect_rings_inner(g, out);
                        }
                    }
                }
                _ => {
                    // Unknown object — try a bare `coordinates` array
                    // (interpreted as a single polygon's ring set).
                    if let Some(rings) = map.get("coordinates").and_then(|c| c.as_array()) {
                        if let Some(ext) = rings.first().and_then(ring_from_value) {
                            out.push(ext);
                        }
                    }
                }
            }
        }
        Value::Array(arr) => {
            // A bare ring `[[x,y],...]`, or an array of geometries.
            if let Some(ring) = ring_from_value(v) {
                out.push(ring);
            } else {
                for inner in arr {
                    collect_rings_inner(inner, out);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::ProcessGraphExecutor;
    use std::path::Path;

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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aggregate_spatial_point_samples_values_via_sampling() {
        // 4×4 raster with rows of values 10,11,12,13. geo_transform
        // origin (0,0), pixel (1, -1) → world coord = pixel coord here.
        let scratch = temp_root("agg-point");
        let path = scratch.join("data.tif");
        let driver = gdal::DriverManager::get_driver_by_name("GTiff").unwrap();
        let mut ds = driver.create_with_band_type::<i16, _>(&path, 4, 4, 1).unwrap();
        ds.set_geo_transform(&[0.0, 1.0, 0.0, 0.0, 0.0, -1.0]).unwrap();
        let mut band = ds.rasterband(1).unwrap();
        // Row-major data; row=0,1,2,3 each filled with 10,11,12,13.
        let data: Vec<i16> = (0..4).flat_map(|r| std::iter::repeat(10 + r as i16).take(4)).collect();
        let mut buf = gdal::raster::Buffer::new((4, 4), data);
        band.write::<i16>((0, 0), (4, 4), &mut buf).unwrap();
        drop(band); drop(ds);

        let exe = GeoExecutor::new().with_scratch_dir(scratch.clone()).with_crop(0, 4);
        let body = graph(json!({
            "s": { "process_id": "aggregate_spatial_point",
                   "arguments": {
                       "data": { "__raster": { "path": path.to_str().unwrap() } },
                       // World y descends along rows. (0.5, -0.5) = row0, (0.5, -2.5) = row2.
                       "points": [[0.5, -0.5], [0.5, -2.5], [99.0, 99.0]]
                   },
                   "result": true }
        }));
        let r = exe.run_sync(&body).await.unwrap();
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(v["count"], 3);
        let s = v["samples"].as_array().unwrap();
        assert_eq!(s[0].as_i64().unwrap(), 10);
        assert_eq!(s[1].as_i64().unwrap(), 12);
        assert!(s[2].is_null(), "out-of-extent point must be null");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn aggregate_spatial_point_bad_point_arity_is_invalid_graph() {
        let body = graph(json!({
            "s": { "process_id": "aggregate_spatial_point",
                   "arguments": {
                       "data": { "__raster": { "path": "/tmp/x.tif" } },
                       "points": [[1.0]]
                   },
                   "result": true }
        }));
        let r = GeoExecutor::new().run_sync(&body).await;
        assert!(matches!(r, Err(ExecError::InvalidGraph(_))));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aggregate_spatial_polygon_computes_mean_per_polygon() {
        // 4×4 raster with values 1..=16 (row-major). One polygon covering
        // the top-left 2×2 should have mean = (1+2+5+6)/4 = 3.5.
        let scratch = temp_root("agg-poly");
        let path = scratch.join("data.tif");
        let driver = gdal::DriverManager::get_driver_by_name("GTiff").unwrap();
        let mut ds = driver.create_with_band_type::<i16, _>(&path, 4, 4, 1).unwrap();
        ds.set_geo_transform(&[0.0, 1.0, 0.0, 0.0, 0.0, -1.0]).unwrap();
        let mut band = ds.rasterband(1).unwrap();
        let data: Vec<i16> = (1..=16i16).collect();
        let mut buf = gdal::raster::Buffer::new((4, 4), data);
        band.write::<i16>((0, 0), (4, 4), &mut buf).unwrap();
        drop(band); drop(ds);

        let exe = GeoExecutor::new().with_scratch_dir(scratch.clone());
        let body = graph(json!({
            "a": { "process_id": "aggregate_spatial_polygon",
                   "arguments": {
                       "data": { "__raster": { "path": path.to_str().unwrap() } },
                       "geometries": [
                           // Polygon covers rows 0-1 / cols 0-1 in pixel space.
                           { "coordinates": [[0.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0], [0.0, 0.0]] }
                       ]
                   },
                   "result": true }
        }));
        let r = exe.run_sync(&body).await.unwrap();
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(v["polygon_count"], 1);
        let means = v["means"].as_array().unwrap();
        let m = means[0].as_f64().unwrap();
        assert!((m - 3.5).abs() < 0.1, "expected ~3.5 got {m}");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn collect_exterior_rings_parses_geojson_shapes() {
        // Polygon.
        let poly = json!({"type":"Polygon","coordinates":[[[0.0,0.0],[2.0,0.0],[2.0,2.0],[0.0,0.0]]]});
        assert_eq!(super::collect_exterior_rings(&poly).len(), 1);
        // Feature wrapping a polygon.
        let feat = json!({"type":"Feature","geometry":{"type":"Polygon","coordinates":[[[0.0,0.0],[1.0,0.0],[1.0,1.0],[0.0,0.0]]]}});
        assert_eq!(super::collect_exterior_rings(&feat).len(), 1);
        // FeatureCollection with two features.
        let fc = json!({"type":"FeatureCollection","features":[feat.clone(), feat]});
        assert_eq!(super::collect_exterior_rings(&fc).len(), 2);
        // Non-polygon → none.
        assert!(super::collect_exterior_rings(&json!({"type":"Point","coordinates":[1.0,1.0]})).is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aggregate_spatial_reduces_per_geometry_with_reducer() {
        // M3: standard aggregate_spatial. 4x4 EPSG:4326 raster, values 1..16.
        // A world polygon over the top-left 2x2 with reducer=mean → 3.5.
        let scratch = temp_root("agg-spatial");
        let path = scratch.join("ndvi.tif");
        let driver = gdal::DriverManager::get_driver_by_name("GTiff").unwrap();
        let mut ds = driver.create_with_band_type::<f32, _>(&path, 4, 4, 1).unwrap();
        // origin (0,4), pixel (1,-1): world x∈[0,4], y∈[0,4]; row0 is y∈[3,4].
        ds.set_geo_transform(&[0.0, 1.0, 0.0, 4.0, 0.0, -1.0]).unwrap();
        let srs = gdal::spatial_ref::SpatialRef::from_epsg(4326).unwrap();
        ds.set_spatial_ref(&srs).unwrap();
        let mut band = ds.rasterband(1).unwrap();
        let data: Vec<f32> = (1..=16i32).map(|v| v as f32).collect();
        let mut buf = gdal::raster::Buffer::new((4, 4), data);
        band.write::<f32>((0, 0), (4, 4), &mut buf).unwrap();
        drop(band); drop(ds);

        let exe = GeoExecutor::new().with_scratch_dir(scratch.clone());
        let body = graph(json!({
            "a": { "process_id": "aggregate_spatial",
                   "arguments": {
                       "data": { "__cube": { "bands": { "ndvi": [path.to_str().unwrap()] } } },
                       // World polygon over top-left 2x2 (x∈[0,2], y∈[2,4]).
                       "geometries": { "type": "Polygon",
                           "coordinates": [[[0.0,2.0],[2.0,2.0],[2.0,4.0],[0.0,4.0],[0.0,2.0]]] },
                       "reducer": { "process_graph": {
                           "m": { "process_id": "mean", "arguments": {"data": {"from_parameter": "data"}}, "result": true }
                       }}
                   },
                   "result": true }
        }));
        let r = exe.run_sync(&body).await.unwrap();
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        let agg = &v["aggregate_spatial"];
        assert_eq!(agg["geometry_count"], 1);
        assert_eq!(agg["scene_count"], 1);
        let val = agg["data"][0][0].as_f64().unwrap();
        assert!((val - 3.5).abs() < 0.1, "expected ~3.5, got {val}");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn aggregate_spatial_rejects_compound_reducer() {
        let body = graph(json!({
            "a": { "process_id": "aggregate_spatial",
                   "arguments": {
                       "data": { "__cube": { "bands": { "ndvi": ["/tmp/x.tif"] } } },
                       "geometries": { "type": "Polygon", "coordinates": [[[0.0,0.0],[1.0,0.0],[1.0,1.0],[0.0,0.0]]] },
                       "reducer": { "process_graph": {
                           "mx": {"process_id":"max","arguments":{"data":{"from_parameter":"data"}}},
                           "mn": {"process_id":"min","arguments":{"data":{"from_parameter":"data"}}},
                           "rng": {"process_id":"subtract","arguments":{"x":{"from_node":"mx"},"y":{"from_node":"mn"}},"result":true}
                       }}
                   },
                   "result": true }
        }));
        let r = GeoExecutor::new().run_sync(&body).await;
        assert!(matches!(r, Err(ExecError::InvalidGraph(_))));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn aggregate_spatial_polygon_empty_geometries_is_invalid_graph() {
        let body = graph(json!({
            "a": { "process_id": "aggregate_spatial_polygon",
                   "arguments": {
                       "data": { "__raster": { "path": "/tmp/x.tif" } },
                       "geometries": []
                   },
                   "result": true }
        }));
        let r = GeoExecutor::new().run_sync(&body).await;
        assert!(matches!(r, Err(ExecError::InvalidGraph(_))));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn aggregate_spatial_polygon_bad_vertex_is_invalid_graph() {
        let body = graph(json!({
            "a": { "process_id": "aggregate_spatial_polygon",
                   "arguments": {
                       "data": { "__raster": { "path": "/tmp/x.tif" } },
                       "geometries": [{ "coordinates": [[0,0], [1,"bad"]] }]
                   },
                   "result": true }
        }));
        let r = GeoExecutor::new().run_sync(&body).await;
        assert!(matches!(r, Err(ExecError::InvalidGraph(_))));
    }

    fn write_constant_tiff_i16(path: &Path, value: i16, w: usize, h: usize) {
        let driver = gdal::DriverManager::get_driver_by_name("GTiff").unwrap();
        let mut ds = driver.create_with_band_type::<i16, _>(path, w, h, 1).unwrap();
        ds.set_geo_transform(&[12.0, 0.1, 0.0, 46.0, 0.0, -0.1]).unwrap();
        let mut band = ds.rasterband(1).unwrap();
        let mut buf = gdal::raster::Buffer::new((w, h), vec![value; w * h]);
        band.write::<i16>((0, 0), (w, h), &mut buf).unwrap();
    }

    fn write_split_mask_tiff_u8(path: &Path, w: usize, h: usize, zone_left: u8, zone_right: u8) {
        let driver = gdal::DriverManager::get_driver_by_name("GTiff").unwrap();
        let mut ds = driver.create_with_band_type::<u8, _>(path, w, h, 1).unwrap();
        ds.set_geo_transform(&[12.0, 0.1, 0.0, 46.0, 0.0, -0.1]).unwrap();
        let mut band = ds.rasterband(1).unwrap();
        let mut data = vec![0u8; w * h];
        for r in 0..h {
            for c in 0..w {
                data[r * w + c] = if c < w / 2 { zone_left } else { zone_right };
            }
        }
        let mut buf = gdal::raster::Buffer::new((w, h), data);
        band.write::<u8>((0, 0), (w, h), &mut buf).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zonal_histogram_counts_pixels_per_zone() {
        let scratch = temp_root("zonal");
        let data_path = scratch.join("data.tif");
        let mask_path = scratch.join("mask.tif");
        // 8×8 = 64 pixels. Data is constant=7. Mask splits 32 left (zone=1)
        // / 32 right (zone=2), with zero (background) excluded.
        write_constant_tiff_i16(&data_path, 7, 8, 8);
        write_split_mask_tiff_u8(&mask_path, 8, 8, 1, 2);

        let exe = GeoExecutor::new().with_scratch_dir(scratch.clone()).with_crop(0, 8);
        let body = graph(json!({
            "z": { "process_id": "zonal_histogram",
                   "arguments": {
                       "data": { "__raster": { "path": data_path.to_str().unwrap() } },
                       "mask": { "__raster": { "path": mask_path.to_str().unwrap() } }
                   },
                   "result": true }
        }));
        let r = exe.run_sync(&body).await.unwrap();
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        // Every data pixel has value 7. zonal_histogram returns
        // HashMap<data_value, count>. With masks 1 & 2 both NON-ZERO,
        // both zones count → total 64 unmasked pixels.
        assert_eq!(v["histogram"]["7"].as_u64().unwrap(), 64);
        assert_eq!(v["total"].as_u64().unwrap(), 64);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn zonal_histogram_missing_arg_is_invalid_graph() {
        let body = graph(json!({
            "z": { "process_id": "zonal_histogram",
                   "arguments": { "data": { "__raster": { "path": "/tmp/x" } } },
                   "result": true }
        }));
        let r = GeoExecutor::new().run_sync(&body).await;
        assert!(matches!(r, Err(ExecError::InvalidGraph(_))));
    }
}

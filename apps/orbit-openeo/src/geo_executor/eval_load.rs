//! `load_collection` — STAC search + one shared band download/assemble
//! pipeline, parameterised over the fetch strategy (P3 VRT-stream vs
//! eager download). Pure helpers live in `load_helpers`.

use std::path::PathBuf;

use orbit_geo::providers::CropWindow;
use serde_json::{json, Value};

use crate::executor::ExecError;

use super::stac::StacScene;
use super::GeoExecutor;

#[cfg(feature = "async-tiff-downloader")]
use super::load_helpers::to_hint;
use super::load_helpers::{
    emit_cropped_vrt_p3, p3_stream_enabled, parse_temporal, resolve_band_href,
    resolve_band_metadata, try_source_meta_from_band_metadata, validate_asset_href, vsicurl_path,
};
// Re-exports keep the pre-split `eval_load::` paths compiling
// (`eval_cube_ops` imports + the `mod.rs` public re-export).
pub use super::load_helpers::parse_eo_cloud_cover_lt;
pub(super) use super::load_helpers::{normalise_iso, parse_bbox};

/// One dispatched (scene_idx, band) fetch resolving to the local path
/// destined for that band's per-scene cube slot.
type FetchFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(usize, String, PathBuf), ExecError>> + Send + 'a>,
>;

/// Serialise the search bbox as the JSON array both cube shapes carry.
fn bbox_to_value(bbox: &[f64; 4]) -> Value {
    Value::Array(
        bbox.iter()
            .map(|x| {
                serde_json::Number::from_f64(*x)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            })
            .collect(),
    )
}

/// Shared dispatch/collect/assemble machinery for both download pipelines.
/// For every (scene, band) with a resolvable href it runs the SSRF guard,
/// then pushes the strategy's fetch future into a bounded concurrent pump.
/// `make_fetch` also reports whether cached STAC metadata backed the
/// dispatch; the aggregated hit/miss counts feed `log_dispatch_telemetry`
/// after the dispatch loop, before the pump drains (the same point both
/// pipelines logged at pre-split).
async fn dispatch_and_collect_bands<'a, F>(
    scenes: &[StacScene],
    requested_bands: &[String],
    warn_prefix: &str,
    err_ctx: &str,
    mut make_fetch: F,
    log_dispatch_telemetry: impl FnOnce(usize, usize),
) -> Result<serde_json::Map<String, Value>, ExecError>
where
    F: FnMut(usize, &StacScene, &str, String) -> Result<(FetchFuture<'a>, bool), ExecError>,
{
    use futures::stream::{FuturesUnordered, StreamExt};
    let n = scenes.len();
    // band_name → vec<Option<PathBuf>> indexed by scene.
    let mut per_band: std::collections::BTreeMap<String, Vec<Option<PathBuf>>> =
        std::collections::BTreeMap::new();
    for band in requested_bands {
        per_band.insert(band.clone(), vec![None; n]);
    }
    let mut tasks = FuturesUnordered::new();
    let mut meta_hits: usize = 0;
    let mut meta_misses: usize = 0;
    for (i, s) in scenes.iter().enumerate() {
        for band in requested_bands {
            // Resolve band on this scene: prefer exact match, then check
            // the legacy alias map. If absent, skip — handled below by
            // the "all scenes must have it" check.
            if let Some(href) = resolve_band_href(s, band) {
                // SSRF guard: validate the STAC-supplied href host/scheme
                // before issuing any server-side fetch.
                validate_asset_href(&href)?;
                let (fut, meta_hit) = make_fetch(i, s, band, href)?;
                if meta_hit {
                    meta_hits += 1;
                } else {
                    meta_misses += 1;
                }
                tasks.push(fut);
            }
        }
    }
    log_dispatch_telemetry(meta_hits, meta_misses);
    while let Some(res) = tasks.next().await {
        let (i, band, p) = res?;
        if let Some(slot) = per_band.get_mut(&band) {
            slot[i] = Some(p);
        }
    }
    // Keep only bands present on EVERY scene (all-or-none contract —
    // mixed coverage would mis-align the time axis).
    let mut bands_map = serde_json::Map::new();
    for (band, slots) in &per_band {
        if slots.iter().all(|o| o.is_some()) {
            let paths: Vec<PathBuf> = slots.iter().flat_map(|o| o.clone()).collect();
            bands_map.insert(band.clone(), super::paths_to_value(&paths));
        } else {
            tracing::warn!(
                band = %band,
                "{warn_prefix}dropping band — not present on every scene"
            );
        }
    }
    if bands_map.is_empty() {
        return Err(ExecError::Backend(format!(
            "{err_ctx}: none of the requested bands {requested_bands:?} \
             are present on every scene"
        )));
    }
    Ok(bands_map)
}

impl GeoExecutor {
    pub(super) async fn eval_load_collection(
        &self,
        args: std::collections::BTreeMap<String, Value>,
    ) -> Result<Value, ExecError> {
        let id_arg = args.get("id").cloned().unwrap_or(Value::Null);
        let id_str = id_arg
            .as_str()
            .ok_or_else(|| ExecError::InvalidGraph(
                "load_collection: `id` argument must be a string".into(),
            ))?
            .to_string();

        // Catalog round-trip (so unknown collections fail loudly).
        if let Some(cat) = &self.catalog {
            cat.get(&id_str).await.map_err(|e| match e {
                crate::catalog::CatalogError::NotFound(id) => {
                    ExecError::Backend(format!("CollectionNotFound: {id}"))
                }
                other => ExecError::Backend(format!("catalog: {other}")),
            })?;
        }

        // If we have a searcher AND an explicit spatial_extent → run the
        // real STAC search + cropped-COG download pipeline. Otherwise
        // fall back to the lightweight cube sentinel so arithmetic-only
        // graphs still work.
        let spatial = args.get("spatial_extent");
        if let (Some(searcher), Some(spatial)) = (&self.searcher, spatial) {
            let (bbox, crs) = parse_bbox(spatial)?;
            let datetime = args
                .get("temporal_extent")
                .and_then(|v| parse_temporal(v).ok())
                .as_deref()
                .map(str::to_string);
            // audit-fix (2026-06-03): clamp the scene limit. An attacker-set
            // `limit` of millions would drive an unbounded STAC fan-out +
            // per-(scene×band) download/compute task explosion (memory + disk
            // DoS). 50 scenes is well beyond any real openEO temporal composite.
            const MAX_SCENES: u64 = 50;
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(3)
                .clamp(1, MAX_SCENES) as u32;
            let max_cloud_cover = args
                .get("properties")
                .and_then(parse_eo_cloud_cover_lt);
            let scenes = searcher
                .search(&id_str, bbox, datetime.as_deref(), limit, max_cloud_cover)
                .await?;
            if scenes.is_empty() {
                return Err(ExecError::Backend(format!(
                    "STAC search returned no scenes for collection `{id_str}` in bbox {bbox:?}"
                )));
            }

            // Parse `bands` argument (openEO `load_collection.bands`).
            // When omitted, default to the canonical S2 backbone so
            // legacy graphs that don't set `bands` continue to work.
            let requested_bands: Vec<String> = args
                .get("bands")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_else(|| {
                    vec!["B04".to_string(), "B08".to_string(), "SCL".to_string()]
                });
            if requested_bands.is_empty() {
                return Err(ExecError::InvalidGraph(
                    "load_collection: `bands` argument must contain at least one band".into(),
                ));
            }
            // B1: validate every band name before it propagates to scratch_dir.join.
            for band in &requested_bands {
                super::identifier::validate_identifier(band, "load_collection.bands")?;
            }
            // B2: validate the CRS spec before it reaches gdal_translate.
            orbit_geo::providers::validate_crs_spec(&crs)
                .map_err(|e| ExecError::InvalidGraph(format!("load_collection.spatial_extent.crs: {e}")))?;

            let crop = CropWindow {
                min_x: bbox[0],
                min_y: bbox[1],
                max_x: bbox[2],
                max_y: bbox[3],
            };

            // P3 dispatch — skip the eager download pump. For each
            // (scene, band) emit a VRT file that exposes ONLY the user's
            // AOI window onto the source COG. Downstream
            // `Dataset::open(<vrt>)` reads via /vsicurl/ range requests
            // and sees the cropped raster directly — no full-tile reads,
            // no disk-overflow on multi-scene jobs.
            if p3_stream_enabled() {
                let n = scenes.len();
                // CLAUDE.md §4 P0-5: GDAL Dataset::open + VRT write are
                // blocking; route every per-(scene,band) emission through
                // spawn_blocking + the download semaphore to bound
                // parallelism the same way the eager-download path does.
                let bands_map = dispatch_and_collect_bands(
                    &scenes,
                    &requested_bands,
                    "P3: ",
                    "load_collection (P3)",
                    |i, s, band, href| {
                        let vsi = vsicurl_path(&href)?;
                        let vsi_str = vsi.to_string_lossy().into_owned();
                        let dst = self.scratch_dir.join(format!("{band}_{i}_p3.vrt"));
                        let band_owned = band.to_string();
                        let crs_owned = crs.clone();
                        let sem = self.download_sem.clone();
                        // STAC fast-path: prefer cached BandMetadata over a
                        // live /vsicurl/ probe. Falls back to None when any
                        // required field (epsg, transform, shape, dtype)
                        // is missing — downstream emits `Dataset::open`.
                        let cached = resolve_band_metadata(s, band)
                            .as_ref()
                            .and_then(try_source_meta_from_band_metadata);
                        let meta_hit = cached.is_some();
                        let fut: FetchFuture<'_> = Box::pin(async move {
                            let permit = sem
                                .acquire_owned()
                                .await
                                .map_err(|e| ExecError::Backend(format!("semaphore: {e}")))?;
                            let p = tokio::task::spawn_blocking(move || {
                                let _permit = permit;
                                emit_cropped_vrt_p3(
                                    &vsi_str, &dst, crop, &crs_owned, cached,
                                )
                            })
                            .await
                            .map_err(|e| ExecError::Backend(format!("spawn_blocking join: {e}")))??;
                            Ok::<_, ExecError>((i, band_owned, p))
                        });
                        Ok((fut, meta_hit))
                    },
                    |cache_hits, cache_misses| {
                        tracing::info!(
                            cache_hits,
                            cache_misses,
                            "P3: STAC metadata cache — probes skipped vs needed"
                        );
                    },
                )
                .await?;
                tracing::info!(
                    scenes = n,
                    bands = bands_map.len(),
                    "P3: emitted cropped-VRT cube — skipping eager download phase"
                );
                let mut cube = serde_json::Map::new();
                cube.insert("collection".into(), Value::String(id_str.clone()));
                cube.insert("bbox".into(), bbox_to_value(&bbox));
                cube.insert("scene_count".into(), Value::from(n));
                cube.insert("bands".into(), Value::Object(bands_map));
                cube.insert("crs".into(), Value::String(crs.clone()));
                cube.insert(
                    "p3_vsicurl_stream".into(),
                    Value::Bool(true),
                );
                return Ok(json!({ "__cube": Value::Object(cube) }));
            }

            // Download cropped windows for every requested band of every
            // scene. Scenes lacking a requested band cause that band to
            // be dropped from the output cube (only bands present on ALL
            // scenes survive, mirroring the old scl_paths "all-or-none"
            // contract).
            // **P0-5 / P1-9**: concurrent per-band downloads via
            // `fetch_with_cache_async`, bounded by `download_sem`.
            // **Task #34**: when the async-tiff downloader is active, pass
            // the STAC-derived `BandMetadataHint` so the bbox can be
            // pre-projected in parallel with the IFD fetch and incompatible
            // crop_crs can short-circuit to libgdal pre-open.
            let bands_map = dispatch_and_collect_bands(
                &scenes,
                &requested_bands,
                "",
                "load_collection",
                |i, s, band, href| {
                    let dst = self.scratch_dir.join(format!("{band}_{i}.tif"));
                    let band_owned = band.to_string();
                    let crs_owned = crs.clone();
                    #[cfg(feature = "async-tiff-downloader")]
                    let hint = resolve_band_metadata(s, band).and_then(|m| to_hint(&m));
                    #[cfg(feature = "async-tiff-downloader")]
                    let meta_hit = hint.is_some();
                    #[cfg(not(feature = "async-tiff-downloader"))]
                    let meta_hit = false;
                    #[cfg(not(feature = "async-tiff-downloader"))]
                    let _ = s;
                    let fut: FetchFuture<'_> = Box::pin(async move {
                        #[cfg(feature = "async-tiff-downloader")]
                        let p = self
                            .fetch_with_cache_async_with_meta(
                                href, dst, crop, Some(crs_owned), hint,
                            )
                            .await?;
                        #[cfg(not(feature = "async-tiff-downloader"))]
                        let p = self
                            .fetch_with_cache_async(href, dst, crop, Some(crs_owned))
                            .await?;
                        Ok::<_, ExecError>((i, band_owned, p))
                    });
                    Ok((fut, meta_hit))
                },
                // Telemetry: dispatches that carried a STAC hint vs. fell
                // back to the no-hint path. No-op without the feature.
                |_hint_dispatched, _hint_missing| {
                    #[cfg(feature = "async-tiff-downloader")]
                    tracing::info!(
                        hint_dispatched = _hint_dispatched,
                        hint_missing = _hint_missing,
                        "P2: STAC band_metadata hint — dispatches with hint vs without"
                    );
                },
            )
            .await?;

            // **Reflectance scale (Option B, 2026-05-25)**: harvest
            // `raster:bands.scale`/`offset` per surviving band from the
            // first scene's STAC metadata. Only emit an entry when scale
            // is present AND not the identity (1.0, 0.0) — keeps SCL and
            // scale-less backends out of the map (= no conversion). Downstream
            // `apply` consults this to convert DN → reflectance before
            // absolute math; ratio indices ignore it (scale-invariant).
            let mut band_scales = serde_json::Map::new();
            if let Some(first_scene) = scenes.first() {
                for band in bands_map.keys() {
                    if let Some(meta) = resolve_band_metadata(first_scene, band) {
                        let scale = meta.scale.unwrap_or(1.0);
                        let offset = meta.offset.unwrap_or(0.0);
                        if scale != 1.0 || offset != 0.0 {
                            band_scales.insert(
                                band.clone(),
                                Value::Array(vec![
                                    serde_json::json!(scale),
                                    serde_json::json!(offset),
                                ]),
                            );
                        }
                    }
                }
            }

            let mut cube = serde_json::Map::new();
            cube.insert("collection".into(), Value::String(id_str.clone()));
            if !band_scales.is_empty() {
                cube.insert("band_scales".into(), Value::Object(band_scales));
            }
            cube.insert("bbox".into(), bbox_to_value(&bbox));
            cube.insert("scene_count".into(), Value::from(scenes.len()));
            // **H2 (process audit)**: per-scene timestamps, index-aligned with
            // each band's path vector (scene order), so `filter_temporal` can
            // prune scenes by time. Emitted only when EVERY scene has a
            // datetime — a partial set would mis-align the time axis on prune.
            if scenes.iter().all(|s| s.datetime.is_some()) {
                let dts: Vec<Value> = scenes
                    .iter()
                    .filter_map(|s| s.datetime.clone())
                    .map(Value::String)
                    .collect();
                cube.insert("datetimes".into(), Value::Array(dts));
            }
            cube.insert("bands".into(), Value::Object(bands_map));
            return Ok(json!({ "__cube": Value::Object(cube) }));
        }

        // Lightweight fallback — no search wired (e.g. arithmetic-only graphs).
        Ok(serde_json::json!({ "type": "DataCube", "collection": id_str }))
    }
}

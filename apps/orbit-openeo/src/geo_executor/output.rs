//! `save_result` output encoding — format parsing, PNG/GTiff encoders,
//! and the shared primary-band picking heuristic.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::executor::{ExecError, SyncResult};

use super::SENTINEL_NDVI_NA;

/// Derived-index band names preferred when picking a cube's primary band.
const F32_INDEX_BANDS: &[&str] = &["ndvi", "ndmi", "ndwi", "evi", "savi", "msavi"];

/// Shared band-picking heuristic for `__cube.bands`: prefer a derived
/// index band (per [`F32_INDEX_BANDS`] priority), else the first non-SCL
/// band. Used by both `extract_raster_path` and [`extract_save_path`].
pub(super) fn pick_primary_band_key(bands: &serde_json::Map<String, Value>) -> Option<String> {
    F32_INDEX_BANDS
        .iter()
        .find(|k| bands.contains_key(**k))
        .map(|s| s.to_string())
        .or_else(|| bands.keys().find(|k| k.as_str() != "SCL").cloned())
}

/// **BUG-003 follow-on (2026-05-24)**: extract a file path from EITHER a
/// `__raster` envelope OR a `__cube` envelope (picking the primary
/// non-SCL band's first scene). Returns `None` if neither shape is
/// present or the cube has no usable band. Used by
/// [`finalise_save_result`] to render apply/reduce output via the PNG
/// or GeoTIFF path instead of falling back to the 1×1 scalar stub.
pub(super) fn extract_save_path(v: &Value) -> Option<PathBuf> {
    if let Some(raster) = v.get("__raster") {
        return raster
            .get("path")
            .and_then(|p| p.as_str())
            .map(PathBuf::from);
    }
    if let Some(cube) = v.get("__cube") {
        let bands = cube.get("bands")?.as_object()?;
        let pick_key = pick_primary_band_key(bands)?;
        let paths = bands.get(&pick_key)?.as_array()?;
        let first = paths.first()?.as_str()?;
        return Some(PathBuf::from(first));
    }
    None
}

/// Canonical openEO output format (`format` arg of `save_result`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputFormat {
    /// GeoTIFF (default for raster).
    GTiff,
    /// Cloud-Optimised GeoTIFF — same content-type as GTiff today.
    Cog,
    /// JSON (numbers, cube metadata, anything serialisable).
    Json,
    /// PNG (Float32 raster path also accepts this; we emit an 8-bit gray
    /// PNG approximation via the `image` crate when bytes are available).
    Png,
    /// NetCDF (deferred — requires GDAL netCDF driver; we map to TIFF
    /// for now to avoid lying about the bytes).
    NetCdf,
}

impl OutputFormat {
    /// Parse the openEO `format` string (case-insensitive). Falls back to
    /// `GTiff` (raster default) or `Json` (numeric default).
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_uppercase().as_str() {
            "GTIFF" | "TIFF" | "GEOTIFF" => Self::GTiff,
            "COG" | "CLOUD_OPTIMIZED_GEOTIFF" => Self::Cog,
            "JSON" => Self::Json,
            "PNG" => Self::Png,
            "NETCDF" | "NC" => Self::NetCdf,
            _ => Self::GTiff,
        }
    }

    /// IANA media-type for the produced bytes.
    pub fn media_type(self) -> &'static str {
        match self {
            Self::GTiff | Self::Cog | Self::NetCdf => "image/tiff",
            Self::Json => "application/json",
            Self::Png => "image/png",
        }
    }
}

/// Convert the value reaching the `save_result` node into a concrete
/// [`SyncResult`] using the optional `format` hint.
pub(super) async fn finalise_save_result(value: Value) -> Result<SyncResult, ExecError> {
    let (data, format) = if let Some(env) = value.get("__save_result") {
        let fmt = env.get("format").and_then(|v| v.as_str()).unwrap_or("GTiff");
        (env.get("data").cloned().unwrap_or(Value::Null), OutputFormat::parse(fmt))
    } else {
        // No explicit format — pick raster default if input is a raster
        // handle, JSON otherwise.
        let inferred = if value.get("__raster").is_some() {
            OutputFormat::GTiff
        } else if value.is_number() {
            OutputFormat::GTiff
        } else {
            OutputFormat::Json
        };
        (value, inferred)
    };

    match format {
        OutputFormat::Json => Ok(SyncResult::json(&data)),
        OutputFormat::GTiff | OutputFormat::Cog | OutputFormat::NetCdf => {
            // BUG-003 follow-on (2026-05-24): accept __raster OR __cube
            // envelopes — apply/reduce both return __cube and downstream
            // save_result needs to find the actual file path.
            if let Some(path) = extract_save_path(&data) {
                let bytes = std::fs::read(&path).map_err(|e| {
                    ExecError::Backend(format!("save_result: read {}: {e}", path.display()))
                })?;
                return Ok(SyncResult { content_type: format.media_type().to_string(), body: bytes });
            }
            let pixel = data.as_f64().unwrap_or(0.0);
            let bytes = write_float32_tiff_1x1(pixel)?;
            Ok(SyncResult { content_type: format.media_type().to_string(), body: bytes })
        }
        OutputFormat::Png => {
            // BUG-003 follow-on: accept __raster OR __cube envelopes.
            if let Some(path) = extract_save_path(&data) {
                // GDAL is blocking — route through spawn_blocking per
                // CLAUDE.md §4 P0-5. Reads the TIFF, dynamic-range stretches
                // to 8-bit grayscale, encodes via GDAL's PNG driver.
                let bytes = tokio::task::spawn_blocking(move || raster_to_png_bytes(&path))
                    .await
                    .map_err(|e| ExecError::Backend(format!("save_result PNG join: {e}")))??;
                return Ok(SyncResult { content_type: "image/png".into(), body: bytes });
            }
            // Scalar fallback — keep the 1×1 grey-pixel path for non-raster inputs.
            let pixel = data.as_f64().unwrap_or(0.0);
            let bytes = write_png_1x1(pixel)?;
            Ok(SyncResult { content_type: "image/png".into(), body: bytes })
        }
    }
}

/// Read a single-band GeoTIFF, dynamic-range stretch to 8-bit grayscale,
/// encode via GDAL's PNG driver, and return the encoded bytes. Honors the
/// `SENTINEL_NDVI_NA` (-9999) sentinel and i16::MIN: such pixels are
/// treated as no-data and rendered as 0 (and excluded from the stretch).
fn raster_to_png_bytes(tiff_path: &Path) -> Result<Vec<u8>, ExecError> {
    use gdal::raster::Buffer;
    use gdal::{Dataset, DriverManager};
    let src = Dataset::open(tiff_path)
        .map_err(|e| ExecError::Backend(format!("png: open {}: {e}", tiff_path.display())))?;
    let band = src
        .rasterband(1)
        .map_err(|e| ExecError::Backend(format!("png: band 1: {e}")))?;
    let (cols, rows) = band.size();
    // Read as f32 — covers NDVI (-1..1 with -9999 sentinel) and i16 sources.
    let buf: Buffer<f32> = band
        .read_as((0, 0), (cols, rows), (cols, rows), None)
        .map_err(|e| ExecError::Backend(format!("png: read: {e}")))?;
    let pixels: Vec<f32> = buf.data().to_vec();
    // No-data detection: SENTINEL_NDVI_NA (-9999), i16::MIN cast to f32,
    // and non-finite values are all rendered as 0.
    let is_nodata = |p: f32| {
        !p.is_finite()
            || (p - SENTINEL_NDVI_NA).abs() < 0.5
            || (p - (i16::MIN as f32)).abs() < 0.5
    };
    // Compute min/max ignoring no-data sentinels.
    let (mut mn, mut mx) = (f32::INFINITY, f32::NEG_INFINITY);
    for &p in &pixels {
        if is_nodata(p) {
            continue;
        }
        if p < mn {
            mn = p;
        }
        if p > mx {
            mx = p;
        }
    }
    if mn == f32::INFINITY {
        // All no-data raster — emit a valid PNG of pure-black at the
        // source dimensions (no panic, callers see something they can decode).
        mn = 0.0;
        mx = 1.0;
    }
    let span = (mx - mn).max(f32::EPSILON);
    let u8_pixels: Vec<u8> = pixels
        .iter()
        .map(|&p| {
            if is_nodata(p) {
                0u8
            } else {
                ((p - mn) / span * 255.0).round().clamp(0.0, 255.0) as u8
            }
        })
        .collect();
    // MEM driver → in-memory u8 dataset.
    let mem_drv = DriverManager::get_driver_by_name("MEM")
        .map_err(|e| ExecError::Backend(format!("png: MEM driver: {e}")))?;
    let mem_ds = mem_drv
        .create_with_band_type::<u8, _>("", cols, rows, 1)
        .map_err(|e| ExecError::Backend(format!("png: mem create: {e}")))?;
    {
        let mut b = mem_ds
            .rasterband(1)
            .map_err(|e| ExecError::Backend(format!("png: mem band: {e}")))?;
        let mut buffer = Buffer::new((cols, rows), u8_pixels);
        b.write::<u8>((0, 0), (cols, rows), &mut buffer)
            .map_err(|e| ExecError::Backend(format!("png: mem write: {e}")))?;
    }
    // CreateCopy via the PNG driver into a /vsimem/ file, then read it back.
    let png_drv = DriverManager::get_driver_by_name("PNG")
        .map_err(|e| ExecError::Backend(format!("png: PNG driver: {e}")))?;
    let vsi_path = format!(
        "/vsimem/orbit_save_result_{}_{}.png",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let copy = mem_ds
        .create_copy(&png_drv, &vsi_path, &Default::default())
        .map_err(|e| ExecError::Backend(format!("png: create_copy: {e}")))?;
    // Drop the copy handle to flush bytes into the /vsimem/ file.
    drop(copy);
    let bytes = gdal::vsi::get_vsi_mem_file_bytes_owned(&vsi_path)
        .map_err(|e| ExecError::Backend(format!("png: read vsimem: {e}")))?;
    // `get_vsi_mem_file_bytes_owned` unlinks the file (`unlink=true`).
    Ok(bytes)
}

/// Minimal PNG encoder for the 1×1 gray fallback. Hand-rolled to avoid
/// pulling the full `image` crate just for one pixel.
fn write_png_1x1(pixel: f64) -> Result<Vec<u8>, ExecError> {
    let v = pixel.clamp(0.0, 255.0) as u8;
    // PNG signature + IHDR + IDAT + IEND, computed by hand. Width=1,
    // height=1, bit_depth=8, color_type=0 (grayscale), interlace=0.
    let mut out: Vec<u8> = Vec::with_capacity(80);
    out.extend_from_slice(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
    // IHDR chunk (13 bytes data).
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&1u32.to_be_bytes()); // width
    ihdr.extend_from_slice(&1u32.to_be_bytes()); // height
    ihdr.push(8);  // bit depth
    ihdr.push(0);  // color type = grayscale
    ihdr.push(0);  // compression
    ihdr.push(0);  // filter
    ihdr.push(0);  // interlace
    write_png_chunk(&mut out, b"IHDR", &ihdr);
    // IDAT: deflate stream containing [filter=0, pixel].
    // We use the zero-compression "stored" deflate block format so we
    // don't need a deflate library: header + len/nlen + literal bytes.
    let raw = [0u8, v];
    let mut idat: Vec<u8> = Vec::with_capacity(16);
    idat.extend_from_slice(&[0x78, 0x01]); // zlib header (deflate, default)
    idat.push(0x01);                       // BFINAL=1, BTYPE=00 (stored)
    idat.extend_from_slice(&(raw.len() as u16).to_le_bytes());
    idat.extend_from_slice(&(!(raw.len() as u16)).to_le_bytes());
    idat.extend_from_slice(&raw);
    // Adler-32 of the raw uncompressed data.
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &x in &raw {
        a = (a + x as u32) % 65_521;
        b = (b + a) % 65_521;
    }
    idat.extend_from_slice(&((b << 16) | a).to_be_bytes());
    write_png_chunk(&mut out, b"IDAT", &idat);
    write_png_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn write_png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut crc_buf = Vec::with_capacity(tag.len() + data.len());
    crc_buf.extend_from_slice(tag);
    crc_buf.extend_from_slice(data);
    out.extend_from_slice(&png_crc32(&crc_buf).to_be_bytes());
}

fn png_crc32(buf: &[u8]) -> u32 {
    // Tiny PNG CRC-32 (poly 0xEDB88320). Standalone to avoid a crc32 dep.
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in buf {
        let mut c = (crc ^ b as u32) & 0xFF;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        crc = (crc >> 8) ^ c;
    }
    crc ^ 0xFFFF_FFFF
}

fn write_float32_tiff_1x1(pixel: f64) -> Result<Vec<u8>, ExecError> {
    use std::io::Cursor;
    use tiff::encoder::{colortype::Gray32Float, TiffEncoder};
    let mut buf: Vec<u8> = Vec::new();
    {
        let cursor = Cursor::new(&mut buf);
        let mut encoder = TiffEncoder::new(cursor)
            .map_err(|e| ExecError::Backend(format!("tiff: {e}")))?;
        encoder
            .write_image::<Gray32Float>(1, 1, &[pixel as f32])
            .map_err(|e| ExecError::Backend(format!("tiff write: {e}")))?;
    }
    Ok(buf)
}

// ---------------------------------------------------------------------
// tests — output-encoding unit tests
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_float32_tiff_1x1_produces_minimum_viable_tiff() {
        let bytes = write_float32_tiff_1x1(123.5).expect("encode");
        assert!(bytes.len() > 32);
        assert!(bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*"));
    }

    #[test]
    fn output_format_parses_known_aliases() {
        assert_eq!(OutputFormat::parse("GTiff"), OutputFormat::GTiff);
        assert_eq!(OutputFormat::parse("gtiff"), OutputFormat::GTiff);
        assert_eq!(OutputFormat::parse("TIFF"), OutputFormat::GTiff);
        assert_eq!(OutputFormat::parse("COG"), OutputFormat::Cog);
        assert_eq!(OutputFormat::parse("Json"), OutputFormat::Json);
        assert_eq!(OutputFormat::parse("png"), OutputFormat::Png);
        assert_eq!(OutputFormat::parse("NetCDF"), OutputFormat::NetCdf);
        assert_eq!(OutputFormat::parse("nc"), OutputFormat::NetCdf);
        // Unknown → default to GTiff (raster).
        assert_eq!(OutputFormat::parse("xyzzy"), OutputFormat::GTiff);
    }

    #[test]
    fn output_format_media_types() {
        assert_eq!(OutputFormat::GTiff.media_type(), "image/tiff");
        assert_eq!(OutputFormat::Cog.media_type(), "image/tiff");
        assert_eq!(OutputFormat::Json.media_type(), "application/json");
        assert_eq!(OutputFormat::Png.media_type(), "image/png");
        assert_eq!(OutputFormat::NetCdf.media_type(), "image/tiff");
    }

    #[test]
    fn png_crc32_known_vector() {
        // RFC 2083 sample (the IEND chunk type produces this CRC).
        assert_eq!(png_crc32(b"IEND"), 0xAE42_6082);
    }
}

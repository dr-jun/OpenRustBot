//! Workspace banner image validation, metadata stripping, and metadata record
//! (`server/workspace-banner.ts`, `server/routes/workspace-banner.ts`, F05).
//!
//! Pure structural parsing with no image decoder: validates PNG, JPEG, or WebP still images
//! up to `BANNER_MAX_SIDE` × `BANNER_MAX_SIDE` and `BANNER_MAX_BYTES`, stripping metadata
//! chunks/segments (text, EXIF, XMP, ICC, comments) identically to the original.

use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::js::Obj;

pub const BANNER_MAX_BYTES: usize = 400 * 1024;
pub const BANNER_MAX_SIDE: u32 = 1600;

const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const PNG_KEEP: &[&[u8; 4]] = &[
    b"IHDR", b"PLTE", b"tRNS", b"gAMA", b"cHRM", b"sRGB", b"sBIT", b"bKGD", b"IDAT", b"IEND",
];
const WEBP_ICC: u8 = 0x20;
const WEBP_EXIF: u8 = 0x08;
const WEBP_XMP: u8 = 0x04;
const WEBP_ANIMATION: u8 = 0x02;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BannerRefusal {
    Format,
    Size,
    Dimensions,
    Animated,
    Damaged,
}

impl BannerRefusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Format => "format",
            Self::Size => "size",
            Self::Dimensions => "dimensions",
            Self::Animated => "animated",
            Self::Damaged => "damaged",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Format => "Use a PNG, JPEG or WebP picture.",
            Self::Size => "Use a picture of 400 KB or less.",
            Self::Dimensions => "Use a picture of at most 1600 pixels across.",
            Self::Animated => "Use a still picture.",
            Self::Damaged => "That picture couldn't be read. Try another one.",
        }
    }

    pub fn status(self) -> u16 {
        match self {
            Self::Format => 415,
            Self::Size => 413,
            Self::Dimensions | Self::Animated | Self::Damaged => 422,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedBanner {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredBanner {
    pub name: String,
    pub width: u32,
    pub height: u32,
}

pub fn banner_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..8] == PNG_SIGNATURE {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xff && bytes[1] == 0xd8 && bytes[2] == 0xff {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn is_ascii_alpha4(bytes: &[u8]) -> bool {
    bytes.len() == 4 && bytes.iter().all(u8::is_ascii_alphabetic)
}

fn clean_png(bytes: &[u8]) -> Result<CheckedBanner, BannerRefusal> {
    let mut kept = Vec::with_capacity(bytes.len());
    kept.extend_from_slice(&PNG_SIGNATURE);
    let mut at = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut ended = false;
    let mut first = true;
    while at < bytes.len() {
        if at + 12 > bytes.len() {
            return Err(BannerRefusal::Damaged);
        }
        let length =
            u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize;
        let chunk_type = &bytes[at + 4..at + 8];
        let Some(end) = at.checked_add(12).and_then(|v| v.checked_add(length)) else {
            return Err(BannerRefusal::Damaged);
        };
        if length > bytes.len() || end > bytes.len() || !is_ascii_alpha4(chunk_type) {
            return Err(BannerRefusal::Damaged);
        }
        if first && chunk_type != b"IHDR" {
            return Err(BannerRefusal::Damaged);
        }
        if chunk_type == b"IHDR" {
            if length != 13 {
                return Err(BannerRefusal::Damaged);
            }
            width =
                u32::from_be_bytes([bytes[at + 8], bytes[at + 9], bytes[at + 10], bytes[at + 11]]);
            height = u32::from_be_bytes([
                bytes[at + 12],
                bytes[at + 13],
                bytes[at + 14],
                bytes[at + 15],
            ]);
        }
        if chunk_type == b"acTL" || chunk_type == b"fcTL" || chunk_type == b"fdAT" {
            return Err(BannerRefusal::Animated);
        }
        if PNG_KEEP.iter().any(|k| &k[..] == chunk_type) {
            kept.extend_from_slice(&bytes[at..end]);
        } else if chunk_type[0].is_ascii_uppercase() {
            return Err(BannerRefusal::Damaged);
        }
        first = false;
        at = end;
        if chunk_type == b"IEND" {
            ended = true;
            break;
        }
    }
    if !ended || width == 0 || height == 0 {
        return Err(BannerRefusal::Damaged);
    }
    Ok(CheckedBanner {
        bytes: kept,
        mime: "image/png",
        width,
        height,
    })
}

fn is_sof_marker(marker: u8) -> bool {
    matches!(
        marker,
        0xc0 | 0xc1 | 0xc2 | 0xc3 | 0xc5 | 0xc6 | 0xc7 | 0xc9 | 0xca | 0xcb | 0xcd | 0xce | 0xcf
    )
}

fn drop_jpeg_segment(marker: u8) -> bool {
    marker == 0xfe || ((0xe1..=0xef).contains(&marker) && marker != 0xee)
}

fn clean_jpeg(bytes: &[u8]) -> Result<CheckedBanner, BannerRefusal> {
    let mut kept = Vec::with_capacity(bytes.len());
    kept.extend_from_slice(&bytes[..2]);
    let mut at = 2usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut ended = false;
    let mut frames = 0usize;
    while at < bytes.len() {
        if bytes[at] != 0xff {
            return Err(BannerRefusal::Damaged);
        }
        while at < bytes.len() && bytes[at] == 0xff {
            at += 1;
        }
        if at >= bytes.len() {
            return Err(BannerRefusal::Damaged);
        }
        let marker = bytes[at];
        at += 1;
        if marker == 0xd9 {
            kept.extend_from_slice(&[0xff, 0xd9]);
            ended = true;
            break;
        }
        if (0xd0..=0xd7).contains(&marker) || marker == 0x01 {
            kept.extend_from_slice(&[0xff, marker]);
            continue;
        }
        if at + 2 > bytes.len() {
            return Err(BannerRefusal::Damaged);
        }
        let length = u16::from_be_bytes([bytes[at], bytes[at + 1]]) as usize;
        let end = at + length;
        if length < 2 || end > bytes.len() {
            return Err(BannerRefusal::Damaged);
        }
        if is_sof_marker(marker) {
            if length < 7 {
                return Err(BannerRefusal::Damaged);
            }
            height = u16::from_be_bytes([bytes[at + 3], bytes[at + 4]]) as u32;
            width = u16::from_be_bytes([bytes[at + 5], bytes[at + 6]]) as u32;
            frames += 1;
        }
        if !drop_jpeg_segment(marker) {
            kept.extend_from_slice(&[0xff, marker]);
            kept.extend_from_slice(&bytes[at..end]);
        }
        at = end;
        if marker != 0xda {
            continue;
        }
        let start = at;
        while at < bytes.len() {
            if bytes[at] == 0xff
                && at + 1 < bytes.len()
                && bytes[at + 1] != 0x00
                && !(0xd0..=0xd7).contains(&bytes[at + 1])
            {
                break;
            }
            at += 1;
        }
        kept.extend_from_slice(&bytes[start..at]);
    }
    if !ended || width == 0 || height == 0 || frames != 1 {
        return Err(BannerRefusal::Damaged);
    }
    Ok(CheckedBanner {
        bytes: kept,
        mime: "image/jpeg",
        width,
        height,
    })
}

fn clean_webp(bytes: &[u8]) -> Result<CheckedBanner, BannerRefusal> {
    let riff = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let Some(riff_end) = riff.checked_add(8) else {
        return Err(BannerRefusal::Damaged);
    };
    if riff_end > bytes.len() || riff < 4 {
        return Err(BannerRefusal::Damaged);
    }
    let mut kept = Vec::with_capacity(bytes.len());
    let mut at = 12usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut image = false;
    while at + 8 <= riff_end {
        let fourcc = &bytes[at..at + 4];
        let size = u32::from_le_bytes([bytes[at + 4], bytes[at + 5], bytes[at + 6], bytes[at + 7]])
            as usize;
        let pad = size % 2;
        let Some(data_end) = at.checked_add(8).and_then(|v| v.checked_add(size)) else {
            return Err(BannerRefusal::Damaged);
        };
        let Some(end) = data_end.checked_add(pad) else {
            return Err(BannerRefusal::Damaged);
        };
        if end > riff_end + pad || data_end > bytes.len() {
            return Err(BannerRefusal::Damaged);
        }
        let data = &bytes[at + 8..data_end];
        let slice_end = end.min(bytes.len());
        if fourcc == b"ANIM" || fourcc == b"ANMF" {
            return Err(BannerRefusal::Animated);
        }
        if fourcc == b"VP8X" {
            if size < 10 {
                return Err(BannerRefusal::Damaged);
            }
            if data[0] & WEBP_ANIMATION != 0 {
                return Err(BannerRefusal::Animated);
            }
            width = u32::from_le_bytes([data[4], data[5], data[6], 0]) + 1;
            height = u32::from_le_bytes([data[7], data[8], data[9], 0]) + 1;
            let mut header = bytes[at..slice_end].to_vec();
            header[8] = data[0] & !(WEBP_ICC | WEBP_EXIF | WEBP_XMP);
            kept.extend_from_slice(&header);
        } else if fourcc == b"VP8 " {
            if size < 10 || data[3] != 0x9d || data[4] != 0x01 || data[5] != 0x2a {
                return Err(BannerRefusal::Damaged);
            }
            if width == 0 {
                width = (u16::from_le_bytes([data[6], data[7]]) & 0x3fff) as u32;
                height = (u16::from_le_bytes([data[8], data[9]]) & 0x3fff) as u32;
            }
            image = true;
            kept.extend_from_slice(&bytes[at..slice_end]);
        } else if fourcc == b"VP8L" {
            if size < 5 || data[0] != 0x2f {
                return Err(BannerRefusal::Damaged);
            }
            if width == 0 {
                let bits = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
                width = (bits & 0x3fff) + 1;
                height = ((bits >> 14) & 0x3fff) + 1;
            }
            image = true;
            kept.extend_from_slice(&bytes[at..slice_end]);
        } else if fourcc == b"ALPH" {
            kept.extend_from_slice(&bytes[at..slice_end]);
        }
        at = end;
    }
    if !image || width == 0 || height == 0 {
        return Err(BannerRefusal::Damaged);
    }
    let mut out = Vec::with_capacity(12 + kept.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((kept.len() + 4) as u32).to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(&kept);
    Ok(CheckedBanner {
        bytes: out,
        mime: "image/webp",
        width,
        height,
    })
}

/// `checkBanner(bytes)` (`server/workspace-banner.ts:136-148`).
pub fn check_banner(bytes: &[u8]) -> Result<CheckedBanner, BannerRefusal> {
    let mime = banner_mime(bytes).ok_or(BannerRefusal::Format)?;
    if bytes.len() > BANNER_MAX_BYTES {
        return Err(BannerRefusal::Size);
    }
    let checked = match mime {
        "image/png" => clean_png(bytes)?,
        "image/jpeg" => clean_jpeg(bytes)?,
        "image/webp" => clean_webp(bytes)?,
        _ => return Err(BannerRefusal::Format),
    };
    if checked.width > BANNER_MAX_SIDE || checked.height > BANNER_MAX_SIDE {
        return Err(BannerRefusal::Dimensions);
    }
    Ok(checked)
}

/// `BANNER_NAME = /^[A-Za-z0-9-]+\.(?:png|jpg|webp)$/`.
pub fn is_valid_banner_name(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && stem.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && matches!(ext, "png" | "jpg" | "webp")
}

/// `bannerVersion(name)` (`server/routes/workspace-banner.ts:20`).
pub fn banner_version(name: &str) -> String {
    let digest = Sha256::digest(name.as_bytes());
    let encoded = URL_SAFE_NO_PAD.encode(digest);
    encoded[..16].to_owned()
}

/// `bannerSummary(banner)` (`server/routes/workspace-banner.ts:21-22`).
pub fn banner_summary(banner: Option<&StoredBanner>) -> Value {
    match banner {
        Some(banner) => {
            let mut out = Obj::new();
            out.insert("version".into(), Value::from(banner_version(&banner.name)));
            out.insert("width".into(), Value::from(banner.width));
            out.insert("height".into(), Value::from(banner.height));
            Value::Object(out)
        }
        None => Value::Null,
    }
}

/// Persisted banner record (`<data_dir>/workspace-banner.json`, `server/workspace-banner.ts:157-178`).
#[derive(Debug)]
pub struct BannerRecord {
    file: PathBuf,
    cached: Option<Option<StoredBanner>>,
}

impl BannerRecord {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            file: data_dir.join("workspace-banner.json"),
            cached: None,
        }
    }

    pub fn current(&mut self) -> Option<StoredBanner> {
        if let Some(ref cached) = self.cached {
            return cached.clone();
        }
        let loaded = fs::read_to_string(&self.file)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|val| parse_stored_banner(&val));
        self.cached = Some(loaded.clone());
        loaded
    }

    pub fn set(&mut self, next: Option<StoredBanner>) -> Result<(), String> {
        if let Some(ref banner) = next {
            let body = serde_json::to_string(&json!({
                "name": banner.name,
                "width": banner.width,
                "height": banner.height,
            }))
            .map_err(|e| e.to_string())?;
            crate::store::write_atomic_mode(&self.file, &body, 0o600)?;
        } else {
            match fs::remove_file(&self.file) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.to_string()),
            }
        }
        self.cached = Some(next);
        Ok(())
    }
}

fn parse_stored_banner(val: &Value) -> Option<StoredBanner> {
    let obj = val.as_object()?;
    let name = obj.get("name")?.as_str()?;
    if !is_valid_banner_name(name) {
        return None;
    }
    let width = parse_side(obj.get("width")?)?;
    let height = parse_side(obj.get("height")?)?;
    Some(StoredBanner {
        name: name.to_owned(),
        width,
        height,
    })
}

fn parse_side(val: &Value) -> Option<u32> {
    let n = val.as_f64()?;
    if !n.is_finite() || n.fract() != 0.0 || n < 1.0 || n > f64::from(BANNER_MAX_SIDE) {
        return None;
    }
    Some(n as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0u8; 4]); // CRC not verified by structural stripper
        out
    }

    fn make_png(w: u32, h: u32, extra: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut out = PNG_SIGNATURE.to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        out.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        for (kind, data) in extra {
            out.extend_from_slice(&png_chunk(kind, data));
        }
        out.extend_from_slice(&png_chunk(b"IDAT", &[1, 2, 3]));
        out.extend_from_slice(&png_chunk(b"IEND", &[]));
        out
    }

    fn make_jpeg(w: u16, h: u16, with_exif: bool) -> Vec<u8> {
        let mut out = vec![0xff, 0xd8];
        if with_exif {
            // APP1 EXIF segment
            out.extend_from_slice(&[0xff, 0xe1, 0x00, 0x06, b'E', b'x', b'i', b'f']);
            // COM comment segment
            out.extend_from_slice(&[0xff, 0xfe, 0x00, 0x04, b'h', b'i']);
        }
        // APP0 JFIF (kept)
        out.extend_from_slice(&[0xff, 0xe0, 0x00, 0x04, 0x00, 0x00]);
        // SOF0
        let mut sof = vec![0xff, 0xc0, 0x00, 0x0b, 0x08];
        sof.extend_from_slice(&h.to_be_bytes());
        sof.extend_from_slice(&w.to_be_bytes());
        sof.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        out.extend_from_slice(&sof);
        // SOS + scan data + EOI
        out.extend_from_slice(&[0xff, 0xda, 0x00, 0x04, 0x01, 0x00, 0x12, 0x34, 0xff, 0xd9]);
        out
    }

    fn make_webp_vp8l(w: u32, h: u32, with_exif: bool, animated: bool) -> Vec<u8> {
        let mut chunks = Vec::new();
        if with_exif || animated {
            let mut flags = WEBP_EXIF | WEBP_ICC | WEBP_XMP;
            if animated {
                flags |= WEBP_ANIMATION;
            }
            let mut vp8x = vec![flags, 0, 0, 0];
            let wm1 = (w - 1).to_le_bytes();
            let hm1 = (h - 1).to_le_bytes();
            vp8x.extend_from_slice(&wm1[..3]);
            vp8x.extend_from_slice(&hm1[..3]);
            chunks.extend_from_slice(b"VP8X");
            chunks.extend_from_slice(&(vp8x.len() as u32).to_le_bytes());
            chunks.extend_from_slice(&vp8x);
        }
        let bits = ((w - 1) & 0x3fff) | (((h - 1) & 0x3fff) << 14);
        let mut vp8l = vec![0x2f];
        vp8l.extend_from_slice(&bits.to_le_bytes());
        chunks.extend_from_slice(b"VP8L");
        chunks.extend_from_slice(&(vp8l.len() as u32).to_le_bytes());
        chunks.extend_from_slice(&vp8l);
        chunks.push(0); // pad to even
        if with_exif {
            chunks.extend_from_slice(b"EXIF");
            chunks.extend_from_slice(&4u32.to_le_bytes());
            chunks.extend_from_slice(b"test");
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((chunks.len() + 4) as u32).to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(&chunks);
        out
    }

    #[test]
    fn checks_and_strips_png_jpeg_webp_and_refuses_invalid_inputs() {
        assert_eq!(check_banner(b"not-an-image"), Err(BannerRefusal::Format));

        let png = make_png(640, 200, &[(b"tEXt", b"secret-meta"), (b"iCCP", b"icc")]);
        let cleaned = check_banner(&png).expect("valid png");
        assert_eq!(cleaned.mime, "image/png");
        assert_eq!((cleaned.width, cleaned.height), (640, 200));
        assert!(
            !cleaned
                .bytes
                .windows(4)
                .any(|w| w == b"tEXt" || w == b"iCCP")
        );

        let apng = make_png(100, 100, &[(b"acTL", &[0; 8])]);
        assert_eq!(check_banner(&apng), Err(BannerRefusal::Animated));

        let big_png = make_png(1601, 100, &[]);
        assert_eq!(check_banner(&big_png), Err(BannerRefusal::Dimensions));

        let jpeg = make_jpeg(800, 300, true);
        let cleaned_jpg = check_banner(&jpeg).expect("valid jpeg");
        assert_eq!(cleaned_jpg.mime, "image/jpeg");
        assert_eq!((cleaned_jpg.width, cleaned_jpg.height), (800, 300));
        assert!(!cleaned_jpg.bytes.windows(4).any(|w| w == b"Exif"));

        let webp = make_webp_vp8l(400, 120, true, false);
        let cleaned_webp = check_banner(&webp).expect("valid webp");
        assert_eq!(cleaned_webp.mime, "image/webp");
        assert_eq!((cleaned_webp.width, cleaned_webp.height), (400, 120));
        assert!(!cleaned_webp.bytes.windows(4).any(|w| w == b"EXIF"));
        assert_eq!(
            cleaned_webp.bytes[20] & (WEBP_EXIF | WEBP_ICC | WEBP_XMP),
            0
        );

        let anim_webp = make_webp_vp8l(100, 100, false, true);
        assert_eq!(check_banner(&anim_webp), Err(BannerRefusal::Animated));
    }
}

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use lofty::picture::{Picture, PictureType};
use lofty::prelude::*;
use lofty::tag::Tag;
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;
use walkdir::WalkDir;

use super::models::{AmbientColors, MusicSource, Track};

const SUPPORTED_EXTENSIONS: &[&str] = &["flac", "wav", "mp3", "m4a", "ogg", "opus", "aac"];
const MAX_COVER_DIM: u32 = 384;

/// Recursively scans local music folders into deduplicated, sorted [`Track`]s.
pub fn scan_folders(folders: &[String], covers_dir: &Path) -> Vec<Track> {
    let mut seen = HashSet::new();
    let mut tracks = Vec::new();

    for folder in folders {
        for entry in WalkDir::new(folder).into_iter().filter_map(|e| e.ok()) {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            let ext = ext.to_ascii_lowercase();
            if !SUPPORTED_EXTENSIONS.contains(&ext.as_str()) {
                continue;
            }

            let canonical_raw = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            let canonical_str = canonical_raw.to_string_lossy();
            let clean_path = canonical_str
                .strip_prefix(r"\\?\")
                .map(std::path::PathBuf::from)
                .unwrap_or(canonical_raw);
            let normalized = clean_path.to_string_lossy().to_lowercase();
            if !seen.insert(normalized.clone()) {
                continue;
            }

            let (tag_title, tag_artist, tag_album, duration_ms, cover_path) =
                read_metadata(&clean_path, covers_dir);
            let (stem_artist, stem_title) = split_stem(&clean_path);

            tracks.push(Track {
                id: format!("local:{:016x}", fnv1a_64(normalized.as_bytes())),
                title: tag_title.unwrap_or(stem_title),
                artist: tag_artist
                    .or(stem_artist)
                    .unwrap_or_else(|| "未知歌手".to_string()),
                album: tag_album.unwrap_or_default(),
                source: MusicSource::Local,
                duration_ms,
                local_path: Some(clean_path.to_string_lossy().into_owned()),
                cover_path,
                format_badge: Some(ext.to_ascii_uppercase()),
                ..Track::default()
            });
        }
    }

    tracks.sort_by(|a, b| {
        a.artist
            .to_lowercase()
            .cmp(&b.artist.to_lowercase())
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
    tracks
}

/// Derives a vivid 3-tone album palette (`primary_rgb`, `secondary_rgb`, `accent_rgb`)
/// using the exact 12-hue HSL bucketing algorithm from original LX Pure Desktop
/// (`DesktopAmbientColorExtractor.kt`), ignoring near-black, near-white (e.g. white album borders),
/// and low-saturation grey pixels so covers produce rich Apple-Music-style ambient glows.
pub fn extract_ambient_colors(cover_path: Option<&Path>) -> AmbientColors {
    const HUE_BUCKETS: usize = 12;
    const HUE_BUCKET_WIDTH: f32 = 360.0 / HUE_BUCKETS as f32;

    let Some(path) = cover_path else {
        return AmbientColors::default();
    };
    let Ok(img) = image::open(path) else {
        return AmbientColors::default();
    };
    let small = img.resize_exact(24, 24, FilterType::Triangle).to_rgb8();

    #[derive(Clone, Copy, Default)]
    struct HueAcc {
        weight: f32,
        r: f32,
        g: f32,
        b: f32,
    }
    impl HueAcc {
        fn add(&mut self, r: f32, g: f32, b: f32, w: f32) {
            self.weight += w;
            self.r += r * w;
            self.g += g * w;
            self.b += b * w;
        }
        fn avg_hsl(&self) -> (f32, f32, f32) {
            if self.weight <= 0.0 {
                return (0.0, 0.0, 0.0);
            }
            rgb_to_hsl(self.r / self.weight, self.g / self.weight, self.b / self.weight)
        }
    }

    let mut buckets = [HueAcc::default(); HUE_BUCKETS];
    let mut accent_buckets = [HueAcc::default(); HUE_BUCKETS];
    let mut sampled_pixels = 0usize;
    let mut colored_pixels = 0usize;

    for pixel in small.pixels() {
        sampled_pixels += 1;
        let r = pixel[0] as f32 / 255.0;
        let g = pixel[1] as f32 / 255.0;
        let b = pixel[2] as f32 / 255.0;
        let (hue, sat, light) = rgb_to_hsl(r, g, b);
        if !(0.08..=0.92).contains(&light) || sat < 0.14 {
            continue;
        }
        colored_pixels += 1;

        let idx = ((hue / HUE_BUCKET_WIDTH) as usize).min(HUE_BUCKETS - 1);
        let mid_brightness = (1.0 - (light - 0.48).abs() * 1.8).clamp(0.2, 1.0);
        buckets[idx].add(r, g, b, sat * mid_brightness);
        if (0.32..=0.86).contains(&light) {
            accent_buckets[idx].add(r, g, b, sat * (0.35 + light));
        }
    }

    if sampled_pixels == 0 || colored_pixels < (sampled_pixels / 30).max(3) {
        return AmbientColors::default();
    }

    let primary_idx = buckets
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.weight.total_cmp(&b.1.weight))
        .map(|(i, _)| i)
        .unwrap_or(0);
    if buckets[primary_idx].weight <= 1e-5 {
        return AmbientColors::default();
    }
    let (p_h, p_s, p_l) = buckets[primary_idx].avg_hsl();
    let primary_rgb = hsl_to_rgb24(p_h, p_s.clamp(0.38, 0.72), p_l.clamp(0.24, 0.42));

    let secondary_idx = buckets
        .iter()
        .enumerate()
        .filter(|(i, b)| *i != primary_idx && b.weight > 1e-5)
        .filter(|(_, b)| hue_distance(b.avg_hsl().0, p_h) >= 35.0)
        .max_by(|a, b| a.1.weight.total_cmp(&b.1.weight))
        .map(|(i, _)| i);
    let secondary_rgb = if let Some(si) = secondary_idx {
        let (s_h, s_s, s_l) = buckets[si].avg_hsl();
        hsl_to_rgb24(s_h, s_s.clamp(0.30, 0.64), s_l.clamp(0.20, 0.36))
    } else {
        hsl_to_rgb24(
            (p_h + 35.0) % 360.0,
            (p_s * 0.9).clamp(0.30, 0.64),
            (p_l - 0.05).clamp(0.20, 0.36),
        )
    };

    let accent_idx = accent_buckets
        .iter()
        .enumerate()
        .filter(|(_, b)| b.weight > 1e-5)
        .max_by(|a, b| a.1.weight.total_cmp(&b.1.weight))
        .map(|(i, _)| i);
    let accent_rgb = if let Some(ai) = accent_idx {
        let (a_h, a_s, a_l) = accent_buckets[ai].avg_hsl();
        hsl_to_rgb24(a_h, a_s.clamp(0.55, 0.85), a_l.clamp(0.50, 0.68))
    } else {
        hsl_to_rgb24((p_h + 155.0) % 360.0, p_s.clamp(0.55, 0.85), 0.58)
    };

    AmbientColors {
        primary_rgb,
        secondary_rgb,
        accent_rgb,
    }
}

fn read_metadata(
    path: &Path,
    covers_dir: &Path,
) -> (Option<String>, Option<String>, Option<String>, u64, Option<String>) {
    let Ok(tagged) = lofty::read_from_path(path) else {
        return (None, None, None, 0, None);
    };
    let duration_ms = tagged.properties().duration().as_millis() as u64;
    let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) else {
        return (None, None, None, duration_ms, None);
    };
    let title = non_empty(tag.title());
    let artist = non_empty(tag.artist());
    let album = non_empty(tag.album());
    let cover_path = front_picture(tag).and_then(|pic| save_cover(pic.data(), covers_dir));
    (title, artist, album, duration_ms, cover_path)
}

fn non_empty(value: Option<Cow<'_, str>>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn front_picture(tag: &Tag) -> Option<&Picture> {
    let pictures = tag.pictures();
    pictures
        .iter()
        .find(|pic| pic.pic_type() == PictureType::CoverFront)
        .or_else(|| pictures.first())
}

/// Resizes an embedded picture down to at most 384x384 and caches it as `<fnv1a>.jpg`.
fn save_cover(bytes: &[u8], covers_dir: &Path) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let target = covers_dir.join(format!("{:016x}.jpg", fnv1a_64(bytes)));
    if !target.is_file() {
        let img = image::load_from_memory(bytes).ok()?;
        let resized = if img.width() > MAX_COVER_DIM || img.height() > MAX_COVER_DIM {
            img.resize(MAX_COVER_DIM, MAX_COVER_DIM, FilterType::Lanczos3)
        } else {
            img
        };
        let rgb = resized.to_rgb8();
        let mut encoded = Vec::new();
        JpegEncoder::new_with_quality(&mut encoded, 85)
            .encode_image(&rgb)
            .ok()?;
        std::fs::create_dir_all(covers_dir).ok()?;
        std::fs::write(&target, encoded).ok()?;
    }
    Some(target.to_string_lossy().into_owned())
}

/// Splits a filename stem like `"Artist - Title"` into `(Some(artist), title)`.
fn split_stem(path: &Path) -> (Option<String>, String) {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if let Some((artist, title)) = stem.split_once(" - ") {
        let artist = artist.trim();
        let title = title.trim();
        if !artist.is_empty() && !title.is_empty() {
            return (Some(artist.to_string()), title.to_string());
        }
    }
    (None, stem)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn hue_distance(a: f32, b: f32) -> f32 {
    let diff = (a - b).abs() % 360.0;
    if diff > 180.0 { 360.0 - diff } else { diff }
}

fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) * 0.5;
    let d = max - min;
    if d <= 1e-5 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let h_raw = if (max - r).abs() <= 1e-6 {
        60.0 * (((g - b) / d) % 6.0)
    } else if (max - g).abs() <= 1e-6 {
        60.0 * (((b - r) / d) + 2.0)
    } else {
        60.0 * (((r - g) / d) + 4.0)
    };
    ((h_raw + 360.0) % 360.0, s.clamp(0.0, 1.0), l.clamp(0.0, 1.0))
}

fn hsl_to_rgb24(hue: f32, sat: f32, light: f32) -> u32 {
    let c = (1.0 - (2.0 * light - 1.0).abs()) * sat;
    let sector = ((hue % 360.0) + 360.0) % 360.0 / 60.0;
    let x = c * (1.0 - (sector % 2.0 - 1.0).abs());
    let (r, g, b) = match sector as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = light - c * 0.5;
    let ri = ((r + m).clamp(0.0, 1.0) * 255.0).round() as u32;
    let gi = ((g + m).clamp(0.0, 1.0) * 255.0).round() as u32;
    let bi = ((b + m).clamp(0.0, 1.0) * 255.0).round() as u32;
    (ri << 16) | (gi << 8) | bi
}

/// Writes a minimal valid 44.1 kHz mono 16-bit PCM WAV of `duration_ms` length.
#[cfg(test)]
pub(crate) fn write_test_wav(path: &Path, duration_ms: u32) {
    const SAMPLE_RATE: u32 = 44_100;
    let frames = (SAMPLE_RATE as u64 * duration_ms as u64 / 1000) as usize;
    let data_len = (frames * 2) as u32;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
    bytes.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    bytes.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    bytes.extend_from_slice(&2u16.to_le_bytes()); // block align
    bytes.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..frames {
        let t = i as f32 / SAMPLE_RATE as f32;
        let sample = (0.2 * (std::f32::consts::TAU * 440.0 * t).sin() * i16::MAX as f32) as i16;
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, bytes).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::lyrics::load_sidecar_lrc;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lx_pure_rust_local_{label}_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scans_wav_with_filename_fallback_and_sidecar_lrc() {
        let dir = temp_dir("scan");
        let music_dir = dir.join("music");
        let covers_dir = dir.join("covers");
        let wav = music_dir.join("Artist - Title.wav");
        write_test_wav(&wav, 600);
        std::fs::write(
            music_dir.join("Artist - Title.lrc"),
            "[00:00.50]Hello sidecar\n",
        )
        .unwrap();
        write_test_wav(&music_dir.join("Solo.wav"), 200);
        std::fs::write(music_dir.join("ignored.txt"), b"skip me").unwrap();

        let folders = vec![
            music_dir.to_string_lossy().into_owned(),
            music_dir.to_string_lossy().into_owned(),
        ];
        let tracks = scan_folders(&folders, &covers_dir);
        assert_eq!(tracks.len(), 2);

        // Sorted by (artist, title): "Artist" before "未知歌手".
        let first = &tracks[0];
        assert_eq!(first.title, "Title");
        assert_eq!(first.artist, "Artist");
        assert_eq!(first.album, "");
        assert_eq!(first.source, MusicSource::Local);
        assert_eq!(first.duration_ms, 600);
        assert_eq!(first.format_badge.as_deref(), Some("WAV"));
        assert!(first.id.starts_with("local:"));
        assert_eq!(first.id.len(), "local:".len() + 16);
        assert!(first.cover_path.is_none());
        let local_path = first.local_path.as_deref().expect("local path");
        assert!(local_path.ends_with("Artist - Title.wav"));
        assert_eq!(
            first.formatted_duration(),
            Track::format_duration(600),
        );

        let sidecar = load_sidecar_lrc(Path::new(local_path)).expect("sidecar lrc");
        assert_eq!(sidecar.lines.len(), 1);
        assert_eq!(sidecar.lines[0].time_ms, 500);
        assert_eq!(sidecar.lines[0].text, "Hello sidecar");

        let second = &tracks[1];
        assert_eq!(second.title, "Solo");
        assert_eq!(second.artist, "未知歌手");
        assert_eq!(second.duration_ms, 200);

        // Deterministic id on rescan with relative-ish input path.
        let rescan = scan_folders(&folders, &covers_dir);
        assert_eq!(rescan, tracks);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_cover_cache_and_ambient_colors() {
        let dir = temp_dir("cover");
        let covers_dir = dir.join("covers");

        let img = image::RgbImage::from_pixel(600, 400, image::Rgb([200, 40, 40]));
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode_image(&img)
            .unwrap();

        let cover_a = save_cover(&jpeg, &covers_dir).expect("cover saved");
        let cover_b = save_cover(&jpeg, &covers_dir).expect("cover cached");
        assert_eq!(cover_a, cover_b);
        assert!(Path::new(&cover_a).is_file());

        let decoded = image::open(&cover_a).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (384, 256));

        let colors = extract_ambient_colors(Some(Path::new(&cover_a)));
        assert_ne!(colors, AmbientColors::default());
        assert_ne!(colors.primary_rgb, colors.secondary_rgb);
        assert_ne!(colors.primary_rgb, colors.accent_rgb);
        // Primary & secondary stay dark enough for crisp white typography (L <= 0.45)
        for hex in [colors.primary_rgb, colors.secondary_rgb] {
            let r = ((hex >> 16) & 0xff) as f32 / 255.0;
            let g = ((hex >> 8) & 0xff) as f32 / 255.0;
            let b = (hex & 0xff) as f32 / 255.0;
            let (_, sat, light) = rgb_to_hsl(r, g, b);
            assert!(sat >= 0.25, "ambient tone too desaturated: sat={sat}");
            assert!(light <= 0.45, "ambient tone too bright: light={light}");
        }

        // White border around a vibrant center must not wash out the extracted hue
        let mut framed = image::RgbImage::from_pixel(240, 240, image::Rgb([252, 252, 252]));
        for y in 60..180 {
            for x in 60..180 {
                framed.put_pixel(x, y, image::Rgb([30, 140, 220]));
            }
        }
        let framed_path = dir.join("framed.jpg");
        framed.save(&framed_path).unwrap();
        let framed_colors = extract_ambient_colors(Some(&framed_path));
        assert_ne!(framed_colors, AmbientColors::default());
        let fr = ((framed_colors.primary_rgb >> 16) & 0xff) as i32;
        let fb = (framed_colors.primary_rgb & 0xff) as i32;
        assert!(fb > fr + 20, "expected blue dominant tone, got {:06x}", framed_colors.primary_rgb);

        assert_eq!(extract_ambient_colors(None), AmbientColors::default());
        assert_eq!(
            extract_ambient_colors(Some(&dir.join("missing.jpg"))),
            AmbientColors::default()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

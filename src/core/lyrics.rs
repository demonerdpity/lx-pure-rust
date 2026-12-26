use regex::{Captures, Regex};
use std::path::Path;
use std::sync::OnceLock;

use super::models::{LyricLine, LyricWord, ParsedLyrics};

fn time_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[(\d{1,3}):(\d{1,2})(?:[.:](\d+))?\]").unwrap())
}

fn offset_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\[offset:([+-]?\d+)\]$").unwrap())
}

fn yrc_line_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\[(\d+),\d+\]").unwrap())
}

fn word_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"([<(])(-?\d+),(-?\d+)(?:,(-?\d+))?([)>])").unwrap())
}

fn em_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)</?em>").unwrap())
}

fn br_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<br\s*/?>").unwrap())
}

fn numeric_entity_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"&#(?:x([0-9a-fA-F]+)|(\d+));").unwrap())
}

struct InlineText {
    text: String,
    words: Vec<LyricWord>,
}

/// Parses LRC / YRC lines, optionally merging a translation track by nearest timestamp (±450 ms).
pub fn parse_lrc(raw_lrc: &str, raw_translation: Option<&str>) -> ParsedLyrics {
    let (primary, primary_offset_ms) = parse_single(raw_lrc, 0);
    if primary.is_empty() {
        return ParsedLyrics::default();
    }

    // Inherit primary [offset:] when the translation track omits its own [offset:] tag.
    let (raw_translations, _) = parse_single(raw_translation.unwrap_or(""), primary_offset_ms);
    let translations: Vec<&LyricLine> = raw_translations
        .iter()
        .filter(|line| !line.text.trim().is_empty() && line.text != "//")
        .collect();
    if translations.is_empty() {
        return ParsedLyrics {
            lines: primary,
            has_translation: false,
        };
    }

    // 1-to-1 nearest timestamp matching keeps a translation from bleeding onto neighbors.
    let mut used = vec![false; translations.len()];
    let mut has_translation = false;
    let lines = primary
        .into_iter()
        .map(|mut line| {
            let mut best_idx: Option<usize> = None;
            let mut best_diff = i64::MAX;
            for (i, translation) in translations.iter().enumerate() {
                if used[i] {
                    continue;
                }
                let diff = (translation.time_ms as i64 - line.time_ms as i64).abs();
                if diff <= 450 && diff < best_diff {
                    best_diff = diff;
                    best_idx = Some(i);
                }
            }
            if let Some(i) = best_idx {
                used[i] = true;
                has_translation = true;
                line.translation = Some(translations[i].text.clone());
            }
            line
        })
        .collect();
    ParsedLyrics {
        lines,
        has_translation,
    }
}

/// Loads a `<stem>.lrc` file sitting next to `audio_path`; `None` when missing or empty.
pub fn load_sidecar_lrc(audio_path: &Path) -> Option<ParsedLyrics> {
    let lrc_path = audio_path.with_extension("lrc");
    let bytes = std::fs::read(lrc_path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let parsed = parse_lrc(&text, None);
    (!parsed.is_empty()).then_some(parsed)
}

/// Extracts song production credits (作词/作曲/编曲/制作人/混音/录音等) from leading lyric lines.
pub fn extract_lyric_credits(lines: &[LyricLine]) -> Vec<(String, String)> {
    const KNOWN_KEYS: [&str; 16] = [
        "作词", "词", "作曲", "曲", "编曲", "制作人", "制作", "监制",
        "混音", "母带", "录音", "和声", "吉他", "贝斯", "鼓", "出品",
    ];
    let mut out = Vec::new();
    for line in lines.iter().take(18) {
        let trimmed = line.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let split = trimmed
            .split_once('：')
            .or_else(|| trimmed.split_once(':'));
        let Some((raw_k, raw_v)) = split else {
            continue;
        };
        let k = raw_k.trim();
        let v = raw_v.trim();
        if k.is_empty() || v.is_empty() || k.chars().count() > 10 || v.chars().count() > 80 {
            continue;
        }
        if KNOWN_KEYS.iter().any(|known| k.contains(known)) {
            if !out.iter().any(|(ek, _): &(String, String)| ek == k) {
                out.push((k.to_string(), v.to_string()));
            }
        }
        if out.len() >= 10 {
            break;
        }
    }
    out
}

/// Splits multi-artist strings (e.g. `"陈奕迅 / 王菲"`, `"周杰伦、费玉清"`, `"A & B"`) into unique artists.
pub fn split_artists(raw: &str) -> Vec<String> {
    let normalized = raw
        .replace(" feat. ", "/")
        .replace(" Feat. ", "/")
        .replace(" ft. ", "/")
        .replace(" Ft. ", "/")
        .replace('、', "/")
        .replace('／', "/")
        .replace('；', "/")
        .replace(';', "/")
        .replace(" & ", "/")
        .replace(" x ", "/")
        .replace(" X ", "/");
    let mut out = Vec::new();
    for part in normalized.split('/') {
        let name = part.trim();
        if !name.is_empty() && !out.iter().any(|existing: &String| existing == name) {
            out.push(name.to_string());
        }
    }
    if out.is_empty() && !raw.trim().is_empty() {
        out.push(raw.trim().to_string());
    }
    out
}

fn parse_single(raw: &str, default_offset_ms: i64) -> (Vec<LyricLine>, i64) {
    if raw.trim().is_empty() {
        return (Vec::new(), default_offset_ms);
    }
    let cleaned = raw.strip_prefix('\u{feff}').unwrap_or(raw).replace('\r', "");
    let mut result = Vec::new();
    let mut offset_ms = default_offset_ms;

    for raw_line in cleaned.lines() {
        let line = raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line).trim();
        if line.is_empty() || line.starts_with("{\"") {
            continue;
        }

        if let Some(caps) = offset_tag_regex().captures(line) {
            offset_ms = caps[1].parse::<i64>().unwrap_or(0);
            continue;
        }

        // NetEase YRC `[startMs,duration](start,dur,0)字` / Qishui-Kugou `[startMs,duration]<start,dur,0>字`
        if let Some(caps) = yrc_line_regex().captures(line) {
            let Some(time_ms) = caps.get(1).and_then(|g| g.as_str().parse::<i64>().ok()) else {
                continue;
            };
            let Some(m) = caps.get(0) else { continue };
            let parsed = parse_inline_words(&line[m.end()..], time_ms, false);
            if !parsed.text.is_empty() {
                let words = parsed
                    .words
                    .into_iter()
                    .map(|mut word| {
                        word.start_ms = (word.start_ms as i64 - offset_ms).max(0) as u64;
                        word
                    })
                    .collect();
                result.push(LyricLine {
                    time_ms: (time_ms - offset_ms).max(0) as u64,
                    text: parsed.text,
                    translation: None,
                    words,
                });
            }
            continue;
        }

        let time_re = time_tag_regex();
        let matches: Vec<_> = time_re.captures_iter(line).collect();
        if matches.is_empty() {
            continue;
        }
        let content = time_re.replace_all(line, "");
        let parsed = parse_inline_words(&content, 0, false);
        if parsed.text.is_empty() {
            continue;
        }

        for caps in matches {
            let min = caps.get(1).and_then(|g| g.as_str().parse::<i64>().ok()).unwrap_or(0);
            let sec = caps.get(2).and_then(|g| g.as_str().parse::<i64>().ok()).unwrap_or(0);
            let frac_raw = caps.get(3).map_or("", |g| g.as_str());
            let frac_ms = match frac_raw.len() {
                0 => 0,
                1 => frac_raw.parse::<i64>().unwrap_or(0) * 100,
                2 => frac_raw.parse::<i64>().unwrap_or(0) * 10,
                _ => frac_raw
                    .get(..3)
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0),
            };
            let raw_time = min * 60_000 + sec * 1_000 + frac_ms;
            let words = if parsed.words.is_empty() {
                Vec::new()
            } else {
                parse_inline_words(&content, raw_time, false)
                    .words
                    .into_iter()
                    .map(|mut word| {
                        word.start_ms = (word.start_ms as i64 - offset_ms).max(0) as u64;
                        word
                    })
                    .collect()
            };
            result.push(LyricLine {
                time_ms: (raw_time - offset_ms).max(0) as u64,
                text: parsed.text.clone(),
                translation: None,
                words,
            });
        }
    }

    result.sort_by_key(|line| line.time_ms);
    (result, offset_ms)
}

/// Parses inline `(start,dur[,0])字` / `<start,dur[,0]>字` tags into timed words.
fn parse_inline_words(content: &str, line_start_ms: i64, angle_relative: bool) -> InlineText {
    // (is_angle, raw_start, raw_duration, byte_start, byte_end)
    let mut tags: Vec<(bool, i64, i64, usize, usize)> = Vec::new();
    for caps in word_tag_regex().captures_iter(content) {
        let (open, close) = (&caps[1], &caps[5]);
        let is_angle = open == "<";
        if !((open == "(" && close == ")") || (is_angle && close == ">")) {
            continue;
        }
        let Some(m) = caps.get(0) else { continue };
        let raw_start = caps[2].parse::<i64>().unwrap_or(0);
        let raw_duration = caps
            .get(3)
            .and_then(|g| g.as_str().parse::<i64>().ok())
            .unwrap_or(0);
        tags.push((is_angle, raw_start, raw_duration, m.start(), m.end()));
    }
    if tags.is_empty() {
        return InlineText {
            text: decode_html(content.trim()),
            words: Vec::new(),
        };
    }

    let mut plain = String::with_capacity(content.len());
    let mut raw_words: Vec<(bool, i64, i64, &str)> = Vec::with_capacity(tags.len());
    for (i, &(is_angle, raw_start, raw_duration, start, end)) in tags.iter().enumerate() {
        if i == 0 && start > 0 {
            plain.push_str(&content[..start]);
        }
        let next_start = tags.get(i + 1).map_or(content.len(), |t| t.3);
        let chunk = if end <= next_start {
            &content[end..next_start]
        } else {
            ""
        };
        plain.push_str(chunk);
        raw_words.push((is_angle, raw_start, raw_duration, chunk));
    }

    let text = decode_html(plain.trim());
    let first_non_empty = raw_words.iter().position(|w| !w.3.is_empty());
    let last_non_empty = raw_words.iter().rposition(|w| !w.3.is_empty());
    let mut words = Vec::new();
    for (i, (is_angle, raw_start, raw_duration, raw_chunk)) in raw_words.into_iter().enumerate() {
        if raw_chunk.is_empty() {
            continue;
        }
        let mut chunk = raw_chunk;
        if Some(i) == first_non_empty {
            chunk = chunk.trim_start();
        }
        if Some(i) == last_non_empty {
            chunk = chunk.trim_end();
        }
        if chunk.is_empty() {
            continue;
        }
        let start_ms = if (is_angle && angle_relative) || raw_start < line_start_ms {
            line_start_ms + raw_start
        } else {
            raw_start
        };
        words.push(LyricWord {
            start_ms: start_ms.max(0) as u64,
            duration_ms: raw_duration.max(0) as u64,
            text: decode_html(chunk),
        });
    }
    InlineText { text, words }
}

fn decode_html(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let without_tags = em_tag_regex().replace_all(input, "");
    let with_breaks = br_tag_regex().replace_all(&without_tags, "\n");
    let with_numeric = numeric_entity_regex().replace_all(&with_breaks, |caps: &Captures| {
        let code_point = caps
            .get(1)
            .and_then(|g| u32::from_str_radix(g.as_str(), 16).ok())
            .or_else(|| caps.get(2).and_then(|g| g.as_str().parse::<u32>().ok()));
        code_point
            .filter(|cp| (1..=0x10FFFF).contains(cp) && !(0xD800..=0xDFFF).contains(cp))
            .and_then(char::from_u32)
            .map_or_else(|| caps[0].to_string(), |c| c.to_string())
    });
    with_numeric
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_lrc_and_sorts_by_time() {
        let raw = "[00:12.50]Hello\n[01:02.345]World\n[00:05.00]Intro\n\n[ar:Someone]\n";
        let parsed = parse_lrc(raw, None);
        assert_eq!(parsed.lines.len(), 3);
        assert!(!parsed.has_translation);
        assert_eq!(
            parsed.lines.iter().map(|l| l.time_ms).collect::<Vec<_>>(),
            vec![5_000, 12_500, 62_345]
        );
        assert_eq!(
            parsed.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            vec!["Intro", "Hello", "World"]
        );
    }

    #[test]
    fn parses_multi_timestamp_and_offset() {
        let raw = "[offset:500]\n[00:10.00][01:20.00]Chorus\n[00:10.50]Shifted\n";
        let parsed = parse_lrc(raw, None);
        assert_eq!(parsed.lines.len(), 3);
        // [00:10.00] - 500ms = 9500, [01:20.00] - 500ms = 79500, [00:10.50] - 500ms = 10000
        assert_eq!(
            parsed.lines.iter().map(|l| (l.time_ms, l.text.as_str())).collect::<Vec<_>>(),
            vec![(9_500, "Chorus"), (10_000, "Shifted"), (79_500, "Chorus")]
        );

        let negative = parse_lrc("[offset:-250]\n[00:01.00]A\n", None);
        assert_eq!(negative.lines[0].time_ms, 1_250);
    }

    #[test]
    fn parses_yrc_and_qishui_word_tags() {
        let yrc = "[1000,500](1000,200,0)你(1200,300,0)好";
        let parsed = parse_lrc(yrc, None);
        assert_eq!(parsed.lines.len(), 1);
        let line = &parsed.lines[0];
        assert_eq!(line.time_ms, 1_000);
        assert_eq!(line.text, "你好");
        assert_eq!(line.words.len(), 2);
        assert_eq!(
            (line.words[0].start_ms, line.words[0].duration_ms, line.words[0].text.as_str()),
            (1_000, 200, "你")
        );
        assert_eq!(
            (line.words[1].start_ms, line.words[1].duration_ms, line.words[1].text.as_str()),
            (1_200, 300, "好")
        );

        let qishui = "[2000,800]<0,300,0>星<300,500,0>空";
        let parsed = parse_lrc(qishui, None);
        let line = &parsed.lines[0];
        assert_eq!(line.time_ms, 2_000);
        assert_eq!(line.text, "星空");
        assert_eq!(line.words.len(), 2);
        assert_eq!(
            (line.words[0].start_ms, line.words[0].duration_ms, line.words[0].text.as_str()),
            (2_000, 300, "星")
        );
        assert_eq!(
            (line.words[1].start_ms, line.words[1].duration_ms, line.words[1].text.as_str()),
            (2_300, 500, "空")
        );
    }

    #[test]
    fn merges_translation_by_nearest_timestamp() {
        let lrc = "[00:01.00]你好\n[00:05.00]再见\n[00:10.00]尾声";
        let tr = "[00:01.20]Hello\n[00:06.00]Too far\n[00:10.40]Outro\n[00:??]ignored";
        let parsed = parse_lrc(lrc, Some(tr));
        assert!(parsed.has_translation);
        assert_eq!(parsed.lines[0].translation.as_deref(), Some("Hello"));
        // 5000 vs 6000 is 1000ms apart (> 450ms) so no match.
        assert_eq!(parsed.lines[1].translation, None);
        assert_eq!(parsed.lines[2].translation.as_deref(), Some("Outro"));

        let no_tr = parse_lrc(lrc, None);
        assert!(!no_tr.has_translation);
        assert!(no_tr.lines.iter().all(|l| l.translation.is_none()));
    }

    #[test]
    fn active_index_tracks_latest_passed_line() {
        let parsed = parse_lrc("[00:01.00]A\n[00:05.00]B\n[00:10.00]C", None);
        assert_eq!(parsed.active_index_at(0), None);
        assert_eq!(parsed.active_index_at(999), None);
        assert_eq!(parsed.active_index_at(1_000), Some(0));
        assert_eq!(parsed.active_index_at(4_999), Some(0));
        assert_eq!(parsed.active_index_at(5_000), Some(1));
        assert_eq!(parsed.active_index_at(10_000), Some(2));
        assert_eq!(parsed.active_index_at(99_999), Some(2));
    }

    #[test]
    fn decodes_basic_html_entities() {
        let parsed = parse_lrc("[00:01.00]A &amp; B &#x4F60;&#22909;", None);
        assert_eq!(parsed.lines[0].text, "A & B 你好");
    }

    #[test]
    fn loads_sidecar_lrc_next_to_audio() {
        let dir = std::env::temp_dir().join(format!(
            "lx_pure_rust_lyrics_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let audio = dir.join("Artist - Title.wav");
        std::fs::write(&audio, b"").unwrap();

        assert!(load_sidecar_lrc(&audio).is_none());

        std::fs::write(dir.join("Artist - Title.lrc"), "\u{feff}[00:02.00]Hi\n").unwrap();
        let parsed = load_sidecar_lrc(&audio).expect("sidecar lrc should load");
        assert_eq!(parsed.lines.len(), 1);
        assert_eq!(parsed.lines[0].time_ms, 2_000);
        assert_eq!(parsed.lines[0].text, "Hi");

        std::fs::write(dir.join("Artist - Title.lrc"), "   \n").unwrap();
        assert!(load_sidecar_lrc(&audio).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_credits_and_splits_multi_artists() {
        let parsed = parse_lrc(
            "[00:00.00]作词 : 方文山\n[00:01.00]作曲：周杰伦\n[00:02.00]编曲 : 钟兴民\n[00:05.00]故事的小黄花\n",
            None,
        );
        let credits = extract_lyric_credits(&parsed.lines);
        assert_eq!(
            credits,
            vec![
                ("作词".to_string(), "方文山".to_string()),
                ("作曲".to_string(), "周杰伦".to_string()),
                ("编曲".to_string(), "钟兴民".to_string()),
            ]
        );
        assert_eq!(
            split_artists("周杰伦 / 费玉清 feat. 温岚"),
            vec!["周杰伦", "费玉清", "温岚"]
        );
        assert_eq!(split_artists("陈奕迅、王菲 & 陈奕迅"), vec!["陈奕迅", "王菲"]);
    }
}

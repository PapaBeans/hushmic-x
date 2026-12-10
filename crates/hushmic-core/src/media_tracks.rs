//! Bounded FFprobe catalog, container compatibility validation, and stream disposition planning.
//!
//! Audio ordinals are the zero-based order among audio streams (the selector
//! used by `-map 0:a:N`). `stream_index` is FFprobe's source stream ID and is
//! kept separately so muxing never confuses it with that ordinal.

use crate::process::{self, ChildKiller, ChildLifetime};
use std::{
    collections::HashSet,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const MAX_PROBE_OUTPUT: usize = 1024 * 1024;
const MAX_TRACKS: usize = 256;
const MAX_STRENGTH_DB: f32 = 200.0;
const MIN_STRENGTH_DB: f32 = 0.0;

#[derive(Clone, Debug, PartialEq)]
pub struct TrackCatalog {
    pub source: PathBuf,
    pub tracks: Vec<AudioTrack>,
    /// Container duration, before edits, as reported by FFprobe.
    pub duration_secs: Option<f64>,
    /// Non-audio stream metadata lets the muxer retain video, subtitles,
    /// captions, data and attachments by their original source IDs.
    pub other_streams: Vec<OtherStream>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioTrack {
    pub stream_index: u32,
    pub ordinal: usize,
    pub title: Option<String>,
    pub language: Option<String>,
    pub channels: Option<u16>,
    pub sample_rate: Option<u32>,
    pub codec: String,
    pub duration_secs: Option<f64>,
    /// Stream start relative to container start, in seconds.
    pub start_offset_secs: Option<f64>,
    /// Canonical sorted list of active FFprobe stream dispositions (where `=1`).
    pub dispositions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtherStream {
    pub stream_index: u32,
    pub codec_type: String,
    pub codec: String,
    pub title: Option<String>,
    pub language: Option<String>,
    /// Canonical sorted list of active FFprobe stream dispositions (where `=1`).
    pub dispositions: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TrackAction {
    /// Denoised signal only.
    Clean,
    /// Blend denoised audio with the source. 0 dB is original only;
    /// larger values approach denoised only, matching Files strength alpha.
    Mix { original_share_db: f32 },
    Keep,
    Omit,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrackEdit {
    pub stream_index: u32,
    pub action: TrackAction,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedPlan {
    /// In catalog/audio order, with an edit for every source audio stream.
    pub edits: Vec<TrackEdit>,
}

/// Container-level compatibility issues detected before export begins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContainerIssue {
    UnsupportedExtension {
        ext: String,
    },
    TooManyAudioTracks {
        retained: usize,
        ext: String,
        suggested_ext: &'static str,
    },
    VideoStreamsDropped {
        other_stream_count: usize,
        ext: String,
        suggested_ext: &'static str,
    },
}

/// Summary of validating an edit plan against a target output container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerPlanCheck {
    pub retained_audio_count: usize,
    pub has_other_streams: bool,
    pub output_ext: String,
    /// Source `stream_index` values of `Keep` tracks whose codec requires re-encoding
    /// for `output_ext` rather than packet stream-copy (`-c:a copy`).
    pub kept_transcode_tracks: Vec<u32>,
    pub issues: Vec<ContainerIssue>,
}

impl ContainerPlanCheck {
    /// True if any blocking container compatibility issue was found.
    pub fn has_blocking_issues(&self) -> bool {
        self.issues.iter().any(|issue| {
            matches!(
                issue,
                ContainerIssue::UnsupportedExtension { .. }
                    | ContainerIssue::TooManyAudioTracks { .. }
            )
        })
    }

    /// True if any issue (blocking or non-audio drop warning) was found.
    pub fn has_issues(&self) -> bool {
        !self.issues.is_empty()
    }
}

/// Find `ffprobe.exe` beside the chosen FFmpeg executable, as upstream Files
/// does. This intentionally does not guess a separate PATH executable.
pub fn sibling_ffprobe(ffmpeg: &Path) -> Option<PathBuf> {
    let parent = ffmpeg.parent()?;
    ["ffprobe.exe", "ffprobe"]
        .into_iter()
        .map(|name| parent.join(name))
        .find(|p| p.is_file())
}

/// Probe media streams, metadata tags, and dispositions using `ffprobe`.
pub fn probe(path: &Path, ffprobe: Option<&Path>) -> Result<TrackCatalog, String> {
    probe_with_killer(path, ffprobe, None)
}

/// Probe media streams with optional forceful cancellation via [`ChildKiller`].
pub fn probe_with_killer(
    path: &Path,
    ffprobe: Option<&Path>,
    killer: Option<&ChildKiller>,
) -> Result<TrackCatalog, String> {
    if killer.is_some_and(ChildKiller::is_cancelled) {
        return Err("FFprobe cancelled".into());
    }
    let exe = ffprobe.ok_or_else(|| {
        "FFprobe is unavailable; multitrack inspection needs the sibling ffprobe binary".to_string()
    })?;
    let mut cmd = Command::new(exe);
    process::configure_background(&mut cmd);
    let mut child = cmd
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-show_entries",
            "stream=index,codec_type,codec_name,channels,sample_rate,duration,start_time:stream_tags=title,language:stream_disposition:format=duration,start_time",
            "-of",
            "flat",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("starting FFprobe {}: {e}", exe.display()))?;

    let _guard = if let Some(k) = killer {
        k.attach(&mut child);
        None
    } else {
        ChildLifetime::for_child(&child)
    };

    let mut output = Vec::new();
    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            if let Some(k) = killer {
                k.detach();
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err("FFprobe stdout unavailable".into());
        }
    };
    let read_result = stdout
        .take((MAX_PROBE_OUTPUT + 1) as u64)
        .read_to_end(&mut output);
    if let Err(error) = read_result {
        let _ = child.kill();
        let _ = child.wait();
        if let Some(k) = killer {
            k.detach();
            if k.is_cancelled() {
                return Err("FFprobe cancelled".into());
            }
        }
        return Err(format!("reading FFprobe output: {error}"));
    }
    if killer.is_some_and(ChildKiller::is_cancelled) {
        let _ = child.kill();
        let _ = child.wait();
        if let Some(k) = killer {
            k.detach();
        }
        return Err("FFprobe cancelled".into());
    }
    if output.len() > MAX_PROBE_OUTPUT {
        let _ = child.kill();
        let _ = child.wait();
        if let Some(k) = killer {
            k.detach();
        }
        return Err(format!(
            "FFprobe output exceeds the {MAX_PROBE_OUTPUT}-byte safety limit"
        ));
    }
    let status = child
        .wait()
        .map_err(|e| format!("waiting for FFprobe: {e}"))?;
    if let Some(k) = killer {
        k.detach();
        if k.is_cancelled() {
            return Err("FFprobe cancelled".into());
        }
    }
    if !status.success() {
        return Err(format!("FFprobe could not inspect {}", path.display()));
    }
    let text =
        String::from_utf8(output).map_err(|_| "FFprobe returned non-UTF-8 metadata".to_string())?;
    parse_flat(path, &text)
}

/// Normalized lowercase file extension (without leading dot), or empty string if absent.
pub fn normalized_extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Whether the given lowercase extension belongs to the supported export format set.
pub fn is_supported_output_extension(ext: &str) -> bool {
    matches!(
        ext,
        "wav"
            | "wave"
            | "flac"
            | "mka"
            | "mkv"
            | "m4a"
            | "m4v"
            | "mp4"
            | "mov"
            | "webm"
            | "mp3"
            | "ogg"
            | "opus"
            | "aac"
            | "aiff"
            | "aif"
            | "avi"
            | "ts"
            | "m2ts"
            | "ogv"
            | "mpeg"
            | "mpg"
    )
}

/// Whether `ext` can carry multiple independent audio streams reliably.
pub fn supports_multiple_audio(ext: &str) -> bool {
    matches!(
        ext,
        "mkv" | "mka" | "mp4" | "m4a" | "m4v" | "mov" | "webm" | "ogg" | "ogv" | "ts" | "m2ts"
    )
}

/// Whether `ext` can retain video streams alongside audio.
pub fn supports_video(ext: &str) -> bool {
    matches!(
        ext,
        "mkv" | "mp4" | "m4v" | "mov" | "webm" | "ogv" | "ts" | "m2ts" | "avi" | "mpeg" | "mpg"
    )
}

/// Suggested multitrack container extension for `catalog` (`mkv` if non-audio streams exist,
/// otherwise `mka`).
pub fn recommended_multitrack_ext(catalog: &TrackCatalog) -> &'static str {
    if catalog.other_streams.is_empty() {
        "mka"
    } else {
        "mkv"
    }
}

/// Whether keeping `source_codec` in destination container `output_ext` requires re-encoding
/// instead of lossless packet stream-copy (`-c:a copy`).
pub fn keep_requires_transcode(source_codec: &str, output_ext: &str) -> bool {
    let codec = source_codec.to_ascii_lowercase();
    let copyable = match output_ext {
        "mkv" | "mka" => true,
        "mp4" | "m4a" | "mov" | "m4v" => {
            matches!(codec.as_str(), "aac" | "alac" | "mp3" | "ac3" | "eac3")
        }
        "webm" => matches!(codec.as_str(), "opus" | "vorbis"),
        "wav" | "wave" => codec.starts_with("pcm_"),
        "flac" => codec == "flac",
        "mp3" => codec == "mp3",
        "aac" => codec == "aac",
        "ogg" => matches!(codec.as_str(), "vorbis" | "opus"),
        "opus" => codec == "opus",
        "aiff" | "aif" => codec.starts_with("pcm_s") || codec.starts_with("pcm_f"),
        _ => true,
    };
    !copyable
}

/// Format active disposition flags for FFmpeg's `-disposition` option.
/// Returns `"0"` when empty so FFmpeg does not auto-promote another track to `default`.
pub fn ffmpeg_disposition_value(flags: &[String]) -> String {
    if flags.is_empty() {
        "0".to_string()
    } else {
        flags.join("+")
    }
}

/// Build the `[-disposition:<spec>:<ordinal>, <value>]` FFmpeg argument pair for an output stream.
pub fn build_disposition_args(
    stream_specifier: char,
    out_ordinal: usize,
    dispositions: &[String],
) -> [String; 2] {
    [
        format!("-disposition:{stream_specifier}:{out_ordinal}"),
        ffmpeg_disposition_value(dispositions),
    ]
}

/// Validate per-track edits against `catalog` stream indices and action parameters.
pub fn validate_plan(catalog: &TrackCatalog, edits: &[TrackEdit]) -> Result<ValidatedPlan, String> {
    if catalog.tracks.is_empty() {
        return Err("the input has no audio tracks".into());
    }
    if edits.len() != catalog.tracks.len() {
        return Err(format!(
            "edit plan has {} entries for {} audio tracks",
            edits.len(),
            catalog.tracks.len()
        ));
    }
    let mut seen = HashSet::with_capacity(edits.len());
    for edit in edits {
        if !seen.insert(edit.stream_index) {
            return Err(format!(
                "audio stream {} appears more than once",
                edit.stream_index
            ));
        }
        let track = catalog
            .tracks
            .iter()
            .find(|t| t.stream_index == edit.stream_index)
            .ok_or_else(|| {
                format!(
                    "stream {} is not an audio track in this input",
                    edit.stream_index
                )
            })?;
        if let TrackAction::Mix { original_share_db } = edit.action {
            if !original_share_db.is_finite()
                || !(MIN_STRENGTH_DB..=MAX_STRENGTH_DB).contains(&original_share_db)
            {
                return Err(format!(
                    "track {} strength must be finite and between {MIN_STRENGTH_DB} and {MAX_STRENGTH_DB} dB",
                    edit.stream_index
                ));
            }
        }
        let _ = track;
    }
    if catalog
        .tracks
        .iter()
        .any(|t| !seen.contains(&t.stream_index))
    {
        return Err("edit plan must explicitly keep, omit, clean, or mix every audio track".into());
    }
    Ok(ValidatedPlan {
        edits: catalog
            .tracks
            .iter()
            .map(|track| {
                *edits
                    .iter()
                    .find(|e| e.stream_index == track.stream_index)
                    .expect("validated above")
            })
            .collect(),
    })
}

/// Validate both the edit plan and target container capabilities before denoising or muxing.
pub fn validate_plan_for_container(
    catalog: &TrackCatalog,
    edits: &[TrackEdit],
    output: &Path,
) -> Result<ContainerPlanCheck, String> {
    let plan = validate_plan(catalog, edits)?;
    let ext = normalized_extension(output);
    let suggested_ext = recommended_multitrack_ext(catalog);
    let has_video_stream = catalog
        .other_streams
        .iter()
        .any(|s| s.codec_type == "video");

    let mut retained_audio_count = 0usize;
    let mut kept_transcode_tracks = Vec::new();

    for (track, edit) in catalog.tracks.iter().zip(plan.edits.iter()) {
        if edit.action == TrackAction::Omit {
            continue;
        }
        retained_audio_count += 1;
        if edit.action == TrackAction::Keep && !ext.is_empty() && keep_requires_transcode(&track.codec, &ext) {
            kept_transcode_tracks.push(track.stream_index);
        }
    }

    if retained_audio_count == 0 {
        return Err("the edit plan leaves no audio tracks to export".into());
    }

    let mut issues = Vec::new();
    if ext.is_empty() || !is_supported_output_extension(&ext) {
        issues.push(ContainerIssue::UnsupportedExtension { ext: ext.clone() });
    } else {
        if retained_audio_count > 1 && !supports_multiple_audio(&ext) {
            issues.push(ContainerIssue::TooManyAudioTracks {
                retained: retained_audio_count,
                ext: ext.clone(),
                suggested_ext,
            });
        }
        if has_video_stream && !supports_video(&ext) {
            issues.push(ContainerIssue::VideoStreamsDropped {
                other_stream_count: catalog.other_streams.len(),
                ext: ext.clone(),
                suggested_ext: "mkv",
            });
        }
    }

    Ok(ContainerPlanCheck {
        retained_audio_count,
        has_other_streams: !catalog.other_streams.is_empty(),
        output_ext: ext,
        kept_transcode_tracks,
        issues,
    })
}

/// Verify that the muxed output's audio stream count and active disposition flags
/// match the expected `(out_audio_ordinal, dispositions)` entries before publishing.
pub fn verify_output_dispositions(
    expected: &[(usize, Vec<String>)],
    output: &TrackCatalog,
) -> Result<(), String> {
    if output.tracks.len() != expected.len() {
        return Err(format!(
            "output contains {} audio track(s), expected {}",
            output.tracks.len(),
            expected.len()
        ));
    }
    for (out_ordinal, want_flags) in expected {
        let track = output.tracks.get(*out_ordinal).ok_or_else(|| {
            format!("output is missing expected audio track ordinal {out_ordinal}")
        })?;
        let mut want = want_flags.clone();
        want.sort();
        want.dedup();
        if track.dispositions != want {
            return Err(format!(
                "output audio track {out_ordinal} dispositions {:?} did not match expected {:?}",
                track.dispositions, want
            ));
        }
    }
    Ok(())
}

#[derive(Default)]
struct RawStream {
    index: Option<u32>,
    kind: String,
    codec: String,
    channels: Option<u16>,
    rate: Option<u32>,
    duration: Option<f64>,
    start: Option<f64>,
    title: Option<String>,
    language: Option<String>,
    dispositions: Vec<String>,
}

/// Parse `-of flat` FFprobe output into a structured [`TrackCatalog`].
pub fn parse_flat(path: &Path, text: &str) -> Result<TrackCatalog, String> {
    let mut streams: Vec<(usize, RawStream)> = Vec::new();
    let mut format_start = None;
    let mut format_duration = None;
    for line in text.lines() {
        let Some((key, raw)) = line.split_once('=') else {
            continue;
        };
        let value = unquote(raw);
        if key == "format.start_time" {
            format_start = value.parse::<f64>().ok().filter(|v| v.is_finite());
            continue;
        }
        if key == "format.duration" {
            format_duration = finite_nonnegative(&value);
            continue;
        }
        let Some(rest) = key.strip_prefix("streams.stream.") else {
            continue;
        };
        let Some((slot, field)) = rest.split_once('.') else {
            continue;
        };
        let Ok(slot) = slot.parse::<usize>() else {
            continue;
        };
        if slot >= MAX_TRACKS {
            return Err(format!("input has too many streams (limit {MAX_TRACKS})"));
        }
        let pos = streams.iter().position(|(n, _)| *n == slot);
        let at = match pos {
            Some(i) => i,
            None => {
                streams.push((slot, RawStream::default()));
                streams.len() - 1
            }
        };
        let s = &mut streams[at].1;
        if let Some(flag) = field.strip_prefix("disposition.") {
            if value == "1" {
                let flag = flag.trim();
                if !flag.is_empty() && !s.dispositions.iter().any(|d| d == flag) {
                    s.dispositions.push(flag.to_string());
                }
            }
            continue;
        }
        match field {
            "index" => s.index = value.parse().ok(),
            "codec_type" => s.kind = value,
            "codec_name" => s.codec = value,
            "channels" => s.channels = value.parse().ok().filter(|v| *v > 0),
            "sample_rate" => s.rate = value.parse().ok().filter(|v| *v > 0),
            "duration" => s.duration = finite_nonnegative(&value),
            "start_time" => s.start = value.parse::<f64>().ok().filter(|v| v.is_finite()),
            "tags.title" => s.title = nonempty(value),
            "tags.language" => s.language = nonempty(value),
            _ => {}
        }
    }
    streams.sort_by_key(|(slot, _)| *slot);
    let mut audio = Vec::new();
    let mut other = Vec::new();
    let mut ids = HashSet::new();
    for (_, mut stream) in streams {
        let id = stream
            .index
            .ok_or_else(|| "FFprobe stream is missing its source index".to_string())?;
        if !ids.insert(id) {
            continue;
        }
        stream.dispositions.sort();
        stream.dispositions.dedup();
        match stream.kind.as_str() {
            "audio" => {
                let ordinal = audio.len();
                let start_offset_secs = stream
                    .start
                    .zip(format_start)
                    .map(|(s, f)| s - f)
                    .filter(|v| v.is_finite());
                audio.push(AudioTrack {
                    stream_index: id,
                    ordinal,
                    title: stream.title,
                    language: stream.language,
                    channels: stream.channels,
                    sample_rate: stream.rate,
                    codec: stream.codec,
                    duration_secs: stream.duration.or_else(|| {
                        format_duration
                            .map(|duration| (duration - start_offset_secs.unwrap_or(0.0)).max(0.0))
                    }),
                    start_offset_secs,
                    dispositions: stream.dispositions,
                });
            }
            kind if !kind.is_empty() => other.push(OtherStream {
                stream_index: id,
                codec_type: kind.into(),
                codec: stream.codec,
                title: stream.title,
                language: stream.language,
                dispositions: stream.dispositions,
            }),
            _ => {}
        }
    }
    Ok(TrackCatalog {
        source: path.to_path_buf(),
        tracks: audio,
        duration_secs: format_duration,
        other_streams: other,
    })
}

fn unquote(raw: &str) -> String {
    let v = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw);
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn finite_nonnegative(s: &str) -> Option<f64> {
    s.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)
}

fn nonempty(v: String) -> Option<String> {
    let v = v.trim().to_string();
    (!v.is_empty()).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_track_mkv_catalog() -> TrackCatalog {
        let flat = "\
format.start_time=\"0.000000\"
format.duration=\"10.000000\"
streams.stream.0.index=0
streams.stream.0.codec_type=\"video\"
streams.stream.0.codec_name=\"h264\"
streams.stream.0.disposition.default=1
streams.stream.1.index=1
streams.stream.1.codec_type=\"audio\"
streams.stream.1.codec_name=\"opus\"
streams.stream.1.channels=2
streams.stream.1.sample_rate=48000
streams.stream.1.disposition.default=0
streams.stream.1.disposition.forced=0
streams.stream.2.index=2
streams.stream.2.codec_type=\"audio\"
streams.stream.2.codec_name=\"aac\"
streams.stream.2.channels=1
streams.stream.2.sample_rate=48000
streams.stream.2.start_time=\"1.271000\"
streams.stream.2.disposition.default=1
streams.stream.2.disposition.forced=1
";
        parse_flat(Path::new("sample.mkv"), flat).expect("parse sample mkv")
    }

    #[test]
    fn parses_dispositions_faithfully_per_stream() {
        let cat = two_track_mkv_catalog();
        assert_eq!(cat.tracks.len(), 2);
        assert!(cat.tracks[0].dispositions.is_empty());
        assert_eq!(
            cat.tracks[1].dispositions,
            vec!["default".to_string(), "forced".to_string()]
        );
        assert_eq!(cat.other_streams[0].dispositions, vec!["default".to_string()]);
    }

    #[test]
    fn builds_explicit_zero_or_combined_disposition_args() {
        assert_eq!(
            build_disposition_args('a', 0, &[]),
            ["-disposition:a:0".to_string(), "0".to_string()]
        );
        assert_eq!(
            build_disposition_args('a', 1, &["default".into(), "forced".into()]),
            ["-disposition:a:1".to_string(), "default+forced".to_string()]
        );
    }

    #[test]
    fn detects_single_track_container_mismatch_for_multi_audio() {
        let cat = two_track_mkv_catalog();
        let edits = [
            TrackEdit {
                stream_index: 1,
                action: TrackAction::Keep,
            },
            TrackEdit {
                stream_index: 2,
                action: TrackAction::Clean,
            },
        ];
        let wav_check =
            validate_plan_for_container(&cat, &edits, Path::new("out.wav")).expect("valid plan");
        assert!(wav_check.has_blocking_issues());
        assert!(wav_check.issues.contains(&ContainerIssue::TooManyAudioTracks {
            retained: 2,
            ext: "wav".into(),
            suggested_ext: "mkv",
        }));
        assert!(wav_check.issues.contains(&ContainerIssue::VideoStreamsDropped {
            other_stream_count: 1,
            ext: "wav".into(),
            suggested_ext: "mkv",
        }));

        // Audio-only source suggests "mka" when multiple audio tracks are kept.
        let mut audio_only = cat.clone();
        audio_only.other_streams.clear();
        let audio_wav =
            validate_plan_for_container(&audio_only, &edits, Path::new("out.wav")).unwrap();
        assert_eq!(
            audio_wav.issues,
            vec![ContainerIssue::TooManyAudioTracks {
                retained: 2,
                ext: "wav".into(),
                suggested_ext: "mka",
            }]
        );
    }

    #[test]
    fn allows_omitted_track_or_multitrack_container_and_detects_keep_transcode() {
        let cat = two_track_mkv_catalog();
        let one_omitted = [
            TrackEdit {
                stream_index: 1,
                action: TrackAction::Omit,
            },
            TrackEdit {
                stream_index: 2,
                action: TrackAction::Clean,
            },
        ];
        let wav_single =
            validate_plan_for_container(&cat, &one_omitted, Path::new("out.wav")).unwrap();
        assert!(!wav_single.has_blocking_issues());

        let both_kept = [
            TrackEdit {
                stream_index: 1,
                action: TrackAction::Keep,
            },
            TrackEdit {
                stream_index: 2,
                action: TrackAction::Clean,
            },
        ];
        let mkv_check =
            validate_plan_for_container(&cat, &both_kept, Path::new("out.mkv")).unwrap();
        assert!(!mkv_check.has_issues());
        assert!(mkv_check.kept_transcode_tracks.is_empty());

        let mp4_check =
            validate_plan_for_container(&cat, &both_kept, Path::new("out.mp4")).unwrap();
        assert!(!mp4_check.has_issues());
        assert_eq!(mp4_check.kept_transcode_tracks, vec![1]);

        assert!(keep_requires_transcode("opus", "wav"));
        assert!(!keep_requires_transcode("opus", "mkv"));
    }

    #[test]
    fn verifies_output_dispositions_matches_plan() {
        let cat = two_track_mkv_catalog();
        assert!(verify_output_dispositions(
            &[(0, vec![]), (1, vec!["default".into(), "forced".into()])],
            &cat
        )
        .is_ok());
        assert!(verify_output_dispositions(
            &[(0, vec!["default".into()]), (1, vec![])],
            &cat
        )
        .is_err());
    }
}

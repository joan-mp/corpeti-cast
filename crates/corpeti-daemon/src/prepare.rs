//! Fixes a video for a TV before sending it: ffmpeg copies the video stream untouched
//! into a temporary file, with the chosen audio track first (optionally converted to
//! AAC) and, optionally, the external subtitle file inside.

use anyhow::{Context, Result, bail};
use corpeti_core::{MediaPrepare, MediaTrack};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

/// Container written for the TV.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Matroska,
    Mp4,
}

impl Container {
    pub fn extension(self) -> &'static str {
        match self {
            Container::Matroska => "mkv",
            Container::Mp4 => "mp4",
        }
    }
}

/// Everything needed to build the ffmpeg command.
pub struct Plan<'a> {
    pub input: &'a Path,
    pub output: &'a Path,
    /// Tracks of the input, in file order (from ffprobe).
    pub tracks: &'a [MediaTrack],
    pub options: &'a MediaPrepare,
    /// External subtitle to put inside (only used with `embed_subtitles`).
    pub subtitle: Option<&'a Path>,
    /// Character set of the subtitle file when it is not UTF-8.
    pub subtitle_charset: Option<&'a str>,
    pub container: Container,
    /// "aac", or "ac3" when this ffmpeg has no AAC encoder.
    pub audio_encoder: &'a str,
}

/// Text subtitle codecs that can be converted between containers.
fn is_text_subtitle(codec: &str) -> bool {
    matches!(
        codec,
        "subrip" | "srt" | "ass" | "ssa" | "mov_text" | "webvtt" | "text"
    )
}

pub fn ffmpeg_args(plan: &Plan) -> Result<Vec<OsString>> {
    let audio: Vec<&MediaTrack> = plan.tracks.iter().filter(|t| t.kind == "audio").collect();
    let subs: Vec<&MediaTrack> = plan
        .tracks
        .iter()
        .filter(|t| t.kind == "subtitle")
        .collect();
    let chosen = match plan.options.audio_track {
        Some(i) if i >= audio.len() => {
            bail!(
                "there is no audio track {} (the file has {})",
                i + 1,
                audio.len()
            )
        }
        Some(i) => Some(i),
        None if audio.is_empty() => None,
        None => Some(audio.iter().position(|t| t.default).unwrap_or(0)),
    };
    if plan.options.convert_audio && chosen.is_none() {
        bail!("the file has no audio to convert");
    }
    let embed = plan.options.embed_subtitles;
    if embed && plan.subtitle.is_none() {
        bail!("there is no subtitle file to put inside the video");
    }

    let mut a: Vec<OsString> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-nostats",
        "-progress",
        "pipe:1",
        "-y",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    a.push("-i".into());
    a.push(plan.input.into());
    if embed {
        if let Some(cs) = plan.subtitle_charset {
            a.push("-sub_charenc".into());
            a.push(cs.into());
        }
        a.push("-i".into());
        a.push(plan.subtitle.expect("checked").into());
    }
    let mut arg = |s: String| a.push(s.into());

    // Video: every real video stream (not cover art), copied.
    arg("-map".into());
    arg("0:V".into());
    // Audio: the chosen track first, then the others.
    let mut audio_order: Vec<usize> = chosen.into_iter().collect();
    audio_order.extend((0..audio.len()).filter(|i| Some(*i) != chosen));
    for i in &audio_order {
        arg("-map".into());
        arg(format!("0:a:{i}"));
    }
    // Subtitles: the external file first, then those inside that the container can hold.
    let mut sub_out = 0usize;
    let mut sub_codecs: Vec<(usize, &'static str)> = Vec::new();
    if embed {
        arg("-map".into());
        arg("1:0".into());
        sub_codecs.push((
            sub_out,
            if plan.container == Container::Mp4 {
                "mov_text"
            } else {
                "srt_or_copy"
            },
        ));
        sub_out += 1;
    }
    for (j, s) in subs.iter().enumerate() {
        let codec = match plan.container {
            Container::Matroska if s.codec == "mov_text" => "srt",
            Container::Matroska => "copy",
            Container::Mp4 if is_text_subtitle(&s.codec) => "mov_text",
            Container::Mp4 => continue, // pictures (PGS, VobSub) do not fit in MP4
        };
        arg("-map".into());
        arg(format!("0:s:{j}"));
        sub_codecs.push((sub_out, codec));
        sub_out += 1;
    }
    if plan.container == Container::Matroska {
        // Fonts used by styled (ASS) subtitles.
        arg("-map".into());
        arg("0:t?".into());
    }

    arg("-c".into());
    arg("copy".into());
    if plan.options.convert_audio {
        let channels = audio[chosen.expect("checked")].channels.unwrap_or(2);
        let (bitrate, max_ch) = match (plan.audio_encoder, channels > 2) {
            ("aac", false) => ("192k", 2),
            ("aac", true) => ("448k", 6),
            (_, false) => ("192k", 2),
            (_, true) => ("640k", 6),
        };
        arg("-c:a:0".into());
        arg(plan.audio_encoder.into());
        arg("-b:a:0".into());
        arg(bitrate.into());
        if channels > max_ch {
            arg("-ac:a:0".into());
            arg(max_ch.to_string());
        }
    }
    for (k, codec) in &sub_codecs {
        let codec = match *codec {
            // An external .ass stays ASS in Matroska; everything else becomes SubRip.
            "srt_or_copy" => {
                let ext = plan
                    .subtitle
                    .and_then(|p| p.extension())
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if ext == "ass" || ext == "ssa" {
                    "ass"
                } else {
                    "srt"
                }
            }
            c => c,
        };
        if codec != "copy" {
            arg(format!("-c:s:{k}"));
            arg(codec.into());
        }
    }
    // The video, the chosen audio (and an embedded subtitle) are the defaults.
    arg("-disposition:v:0".into());
    arg("default".into());
    if plan.options.convert_audio {
        let enc = plan.audio_encoder.to_ascii_uppercase();
        if let Some(t) = &audio[chosen.expect("checked")].title {
            arg("-metadata:s:a:0".into());
            arg(format!("title={t} ({enc})"));
        }
    }
    if let Some(lang) = plan
        .subtitle
        .filter(|_| embed)
        .and_then(|p| subtitle_language(plan.input, p))
    {
        arg("-metadata:s:s:0".into());
        arg(format!("language={lang}"));
    }
    for k in 0..audio_order.len() {
        arg(format!("-disposition:a:{k}"));
        arg(if k == 0 { "default" } else { "0" }.into());
    }
    if embed {
        for k in 0..sub_out {
            arg(format!("-disposition:s:{k}"));
            arg(if k == 0 { "default" } else { "0" }.into());
        }
    }
    if plan.container == Container::Mp4 {
        arg("-movflags".into());
        arg("+faststart".into());
    }
    arg("-max_muxing_queue_size".into());
    arg("4096".into());
    a.push(plan.output.into());
    Ok(a)
}

/// Language code from a subtitle name like `Movie.es.srt` or `Movie.eng.forced.srt`.
pub fn subtitle_language(video: &Path, subtitle: &Path) -> Option<String> {
    let video_stem = video.file_stem()?.to_str()?;
    let sub_stem = subtitle.file_stem()?.to_str()?;
    let tag = sub_stem
        .strip_prefix(video_stem)?
        .strip_prefix('.')?
        .split('.')
        .next()?;
    ((2..=3).contains(&tag.len()) && tag.chars().all(|c| c.is_ascii_alphabetic()))
        .then(|| tag.to_ascii_lowercase())
}

/// Charset to tell ffmpeg for a subtitle file that is not UTF-8 (old Western subtitles
/// are usually Windows-1252).
pub fn subtitle_charset(path: &Path) -> Option<&'static str> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        return Some("UTF-16");
    }
    std::str::from_utf8(&bytes)
        .is_err()
        .then_some("WINDOWS-1252")
}

/// Temporary files live here; they are removed once opened (the open file keeps the
/// data until playback ends) and the folder is emptied before each preparation.
pub fn work_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("corpeti-cast").join("prepared")
}

pub fn clean_work_dir() {
    let dir = work_dir();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// "aac", or "ac3" if this ffmpeg lacks the AAC encoder. Errors when ffmpeg is missing.
pub async fn audio_encoder() -> Result<&'static str> {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .await
        .context("ffmpeg is not installed (needed to prepare videos for the TV)")?;
    let list = String::from_utf8_lossy(&out.stdout);
    let has = |name: &str| {
        list.lines()
            .any(|l| l.split_whitespace().nth(1) == Some(name))
    };
    if has("aac") {
        Ok("aac")
    } else if has("ac3") {
        Ok("ac3")
    } else {
        bail!("this ffmpeg has no AAC or AC-3 encoder")
    }
}

/// Runs ffmpeg, updating `progress` (percent of `duration_secs`).
pub async fn run(
    args: Vec<OsString>,
    duration_secs: Option<u64>,
    progress: Arc<AtomicU8>,
) -> Result<()> {
    let mut child = Command::new("ffmpeg")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("ffmpeg is not installed (needed to prepare videos for the TV)")?;
    let stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let total_us = duration_secs.filter(|d| *d > 0).map(|d| d as f64 * 1e6);
    let reader = async {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Some(us) = line
                .strip_prefix("out_time_us=")
                .and_then(|v| v.parse::<f64>().ok())
            else {
                continue;
            };
            if let Some(total) = total_us {
                progress.store(
                    ((us / total) * 100.0).clamp(0.0, 99.0) as u8,
                    Ordering::Relaxed,
                );
            }
        }
    };
    let mut err = String::new();
    let (_, _, status) = tokio::join!(reader, stderr.read_to_string(&mut err), child.wait());
    let status = status?;
    if !status.success() {
        let last = err
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("unknown error");
        bail!("ffmpeg failed: {last}");
    }
    progress.store(100, Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(kind: &str, codec: &str, channels: Option<u32>, default: bool) -> MediaTrack {
        MediaTrack {
            kind: kind.into(),
            codec: codec.into(),
            channels,
            default,
            ..Default::default()
        }
    }

    fn args(plan: &Plan) -> String {
        ffmpeg_args(plan)
            .unwrap()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn film() -> Vec<MediaTrack> {
        vec![
            track("audio", "dts", Some(6), true),
            track("audio", "aac", Some(2), false),
            track("audio", "truehd", Some(8), false),
            track("subtitle", "subrip", None, true),
            track("subtitle", "hdmv_pgs_subtitle", None, false),
        ]
    }

    #[test]
    fn chosen_audio_goes_first_converted_and_default() {
        let tracks = film();
        let opts = MediaPrepare {
            audio_track: Some(2),
            convert_audio: true,
            embed_subtitles: false,
        };
        let cmd = args(&Plan {
            input: Path::new("/v/in.mkv"),
            output: Path::new("/t/out.mkv"),
            tracks: &tracks,
            options: &opts,
            subtitle: None,
            subtitle_charset: None,
            container: Container::Matroska,
            audio_encoder: "aac",
        });
        assert!(cmd.contains("-i /v/in.mkv -map 0:V -map 0:a:2 -map 0:a:0 -map 0:a:1 -map 0:s:0 -map 0:s:1 -map 0:t? -c copy"), "{cmd}");
        // 7.1 TrueHD becomes 5.1 AAC.
        assert!(cmd.contains("-c:a:0 aac -b:a:0 448k -ac:a:0 6"), "{cmd}");
        assert!(cmd.contains("-disposition:v:0 default"), "{cmd}");
        assert!(
            cmd.contains("-disposition:a:0 default -disposition:a:1 0 -disposition:a:2 0"),
            "{cmd}"
        );
        assert!(
            !cmd.contains("-disposition:s"),
            "subtitle defaults are left alone: {cmd}"
        );
        assert!(cmd.ends_with("/t/out.mkv"));
    }

    #[test]
    fn mp4_gets_text_subtitles_only_and_the_external_one_first() {
        let tracks = film();
        let opts = MediaPrepare {
            audio_track: None,
            convert_audio: false,
            embed_subtitles: true,
        };
        let cmd = args(&Plan {
            input: Path::new("/v/in.mkv"),
            output: Path::new("/t/out.mp4"),
            tracks: &tracks,
            options: &opts,
            subtitle: Some(Path::new("/v/in.es.srt")),
            subtitle_charset: Some("WINDOWS-1252"),
            container: Container::Mp4,
            audio_encoder: "aac",
        });
        assert!(
            cmd.contains("-sub_charenc WINDOWS-1252 -i /v/in.es.srt"),
            "{cmd}"
        );
        assert!(cmd.contains("-metadata:s:s:0 language=es"), "{cmd}");
        // Default audio (DTS, track 0) stays first and is copied; PGS is dropped.
        assert!(
            cmd.contains("-map 0:V -map 0:a:0 -map 0:a:1 -map 0:a:2 -map 1:0 -map 0:s:0 -c copy"),
            "{cmd}"
        );
        assert!(
            !cmd.contains("0:s:1") && !cmd.contains("0:t?") && !cmd.contains("-c:a:0"),
            "{cmd}"
        );
        assert!(cmd.contains("-c:s:0 mov_text -c:s:1 mov_text"), "{cmd}");
        assert!(
            cmd.contains("-disposition:s:0 default -disposition:s:1 0"),
            "{cmd}"
        );
        assert!(cmd.contains("-movflags +faststart"), "{cmd}");
    }

    #[test]
    fn external_ass_stays_styled_in_matroska() {
        let tracks = vec![track("audio", "ac3", Some(2), true)];
        let opts = MediaPrepare {
            embed_subtitles: true,
            ..Default::default()
        };
        let cmd = args(&Plan {
            input: Path::new("/v/a.mp4"),
            output: Path::new("/t/o.mkv"),
            tracks: &tracks,
            options: &opts,
            subtitle: Some(Path::new("/v/a.ass")),
            subtitle_charset: None,
            container: Container::Matroska,
            audio_encoder: "ac3",
        });
        assert!(cmd.contains("-c:s:0 ass"), "{cmd}");
    }

    #[test]
    fn impossible_requests_are_explained() {
        let tracks = vec![track("audio", "aac", Some(2), true)];
        let plan = |opts: &MediaPrepare| {
            ffmpeg_args(&Plan {
                input: Path::new("/a"),
                output: Path::new("/b.mkv"),
                tracks: &tracks,
                options: opts,
                subtitle: None,
                subtitle_charset: None,
                container: Container::Matroska,
                audio_encoder: "aac",
            })
            .unwrap_err()
            .to_string()
        };
        assert!(
            plan(&MediaPrepare {
                audio_track: Some(1),
                ..Default::default()
            })
            .contains("no audio track 2")
        );
        assert!(
            plan(&MediaPrepare {
                embed_subtitles: true,
                ..Default::default()
            })
            .contains("no subtitle file")
        );
    }

    #[test]
    fn subtitle_languages_from_names() {
        let v = Path::new("/m/Film.mkv");
        let lang = |s: &str| subtitle_language(v, Path::new(s));
        assert_eq!(lang("/m/Film.es.srt").as_deref(), Some("es"));
        assert_eq!(lang("/m/Film.ENG.forced.srt").as_deref(), Some("eng"));
        assert_eq!(lang("/m/Film.srt"), None);
        assert_eq!(lang("/m/Film.English.srt"), None);
        assert_eq!(lang("/m/Other.es.srt"), None);
    }

    #[test]
    fn subtitle_charsets() {
        let dir = std::env::temp_dir().join(format!("corpeti-cs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let utf8 = dir.join("a.srt");
        let latin = dir.join("b.srt");
        std::fs::write(&utf8, "1\n00:00:01,000 --> 00:00:02,000\nAdiós\n").unwrap();
        std::fs::write(&latin, b"1\n00:00:01,000 --> 00:00:02,000\nAdi\xf3s\n").unwrap();
        assert_eq!(subtitle_charset(&utf8), None);
        assert_eq!(subtitle_charset(&latin), Some("WINDOWS-1252"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

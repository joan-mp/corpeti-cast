//! JNI bridge for playing files on DLNA/UPnP media players (TVs, speakers): the TV
//! fetches the file from a small HTTP server in this process and plays it itself.
//! Kotlin hands over detached file descriptors (Rust owns and closes them) and polls
//! status as JSON; there are no callbacks into Kotlin.

use super::{ensure_logging, jstr_to_string, runtime, set_last_error, string_to_jstr};
use anyhow::{Context, Result, bail};
use corpeti_core::dlna::{self, MediaCaster, MediaSource, Renderer};
use jni::JNIEnv;
use jni::objects::{JClass, JString};
use jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jint, jlong, jstring};
use std::fs::File;
use std::sync::OnceLock;
use std::time::Duration;

static CASTER: OnceLock<MediaCaster> = OnceLock::new();

fn caster() -> Result<&'static MediaCaster> {
    if let Some(c) = CASTER.get() {
        return Ok(c);
    }
    let c = runtime().block_on(MediaCaster::new(dlna::DEFAULT_MEDIA_PORT))?;
    let _ = CASTER.set(c);
    Ok(CASTER.get().expect("caster set"))
}

/// Takes ownership of a detached fd; `-1` means none.
fn owned_file(fd: jint) -> Option<File> {
    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd;
        // SAFETY: Kotlin passes ParcelFileDescriptor.detachFd(), whose ownership moves here.
        (fd >= 0).then(|| unsafe { File::from_raw_fd(fd) })
    }
    #[cfg(not(unix))]
    {
        let _ = fd;
        None
    }
}

fn ok_or_error(result: Result<()>) -> jboolean {
    match result {
        Ok(()) => JNI_TRUE,
        Err(e) => {
            set_last_error(format!("{e:#}"));
            JNI_FALSE
        }
    }
}

fn play(
    renderer: &str,
    file: Option<File>,
    mime: &str,
    title: &str,
    subtitle: Option<File>,
    subtitle_name: &str,
) -> Result<()> {
    let renderer: Renderer = serde_json::from_str(renderer).context("bad renderer")?;
    let file = file.context("no file")?;
    let mime = match mime {
        "" | "application/octet-stream" => dlna::mime_for_path(std::path::Path::new(title))
            .context("unknown file type")?
            .to_string(),
        m => m.to_string(),
    };
    if !renderer.plays_kind_of(&mime) {
        bail!("{} cannot play this kind of file ({mime})", renderer.name);
    }
    let subtitle = match subtitle {
        None => None,
        Some(f) => {
            let sub_mime = dlna::mime_for_path(std::path::Path::new(subtitle_name))
                .filter(|m| m.starts_with("text/") || *m == "smi/caption")
                .with_context(|| {
                    format!("{subtitle_name} is not a subtitle file (.srt, .vtt, .ass, .ssa, .smi)")
                })?;
            Some(MediaSource::from_file(
                f,
                sub_mime.to_string(),
                subtitle_name.to_string(),
            )?)
        }
    };
    let title = std::path::Path::new(title)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| title.to_string());
    let source = MediaSource::from_file(file, mime, title)
        .context("this file cannot be streamed (cloud files must be downloaded first)")?
        .with_subtitle(subtitle);
    let caster = caster()?;
    runtime().block_on(caster.play(renderer, source))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeScanRenderersJson(
    mut env: JNIEnv,
    _class: JClass,
    timeout_ms: jint,
) -> jstring {
    ensure_logging();
    let dur = Duration::from_millis(timeout_ms.clamp(1000, 10000) as u64);
    let found = runtime().block_on(dlna::discover(dur)).unwrap_or_default();
    let json = serde_json::to_string(&found).unwrap_or_else(|_| "[]".into());
    string_to_jstr(&mut env, &json)
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativePlayMedia(
    mut env: JNIEnv,
    _class: JClass,
    renderer_json: JString,
    fd: jint,
    mime: JString,
    title: JString,
    subtitle_fd: jint,
    subtitle_name: JString,
) -> jboolean {
    ensure_logging();
    // Own both fds first so every error path closes them.
    let file = owned_file(fd);
    let subtitle = owned_file(subtitle_fd);
    let strings = (|| -> Result<_> {
        Ok((
            jstr_to_string(&mut env, renderer_json)?,
            jstr_to_string(&mut env, mime)?,
            jstr_to_string(&mut env, title)?,
            jstr_to_string(&mut env, subtitle_name)?,
        ))
    })();
    ok_or_error(strings.and_then(|(r, m, t, s)| play(&r, file, &m, &t, subtitle, &s)))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeMediaControl(
    mut env: JNIEnv,
    _class: JClass,
    action: JString,
    value: jlong,
) -> jboolean {
    let result = (|| -> Result<()> {
        let action = jstr_to_string(&mut env, action)?;
        let caster = caster()?;
        let rt = runtime();
        match action.as_str() {
            "pause" => rt.block_on(caster.pause()),
            "resume" => rt.block_on(caster.resume()),
            "stop" => rt.block_on(caster.stop()),
            "seek" => rt.block_on(caster.seek(value.max(0) as u64)),
            "volume" => rt.block_on(caster.set_volume(value.clamp(0, 100) as u8)),
            other => bail!("unknown media action {other}"),
        }
    })();
    ok_or_error(result)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeMediaStatusJson(
    mut env: JNIEnv,
    _class: JClass,
) -> jstring {
    let status = match CASTER.get() {
        Some(c) => runtime().block_on(c.status()),
        None => dlna::MediaStatus::default(),
    };
    let json = serde_json::to_string(&status).unwrap_or_else(|_| "{}".into());
    string_to_jstr(&mut env, &json)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeBoostChromecast(
    mut env: JNIEnv,
    _class: JClass,
    renderer_json: JString,
) -> jstring {
    ensure_logging();
    let res = (|| -> Result<String> {
        let raw = jstr_to_string(&mut env, renderer_json)?;
        let renderer: Renderer = serde_json::from_str(&raw).context("bad renderer")?;
        let caster = caster()?;
        let info = runtime().block_on(caster.boost_chromecast(renderer))?;
        Ok(serde_json::to_string(&info)?)
    })();
    match res {
        Ok(json) => {
            set_last_error("");
            string_to_jstr(&mut env, &json)
        }
        Err(e) => {
            set_last_error(format!("{e:#}"));
            string_to_jstr(&mut env, "")
        }
    }
}

/// Of the renderers in `renderers_json` (a JSON array as `nativeScanRenderers` gave them),
/// the Chromecasts another app is casting a boostable stream to, as a JSON array. Blocks up
/// to a few seconds: call it off the main thread.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeBoostableJson(
    mut env: JNIEnv,
    _class: JClass,
    renderers_json: JString,
) -> jstring {
    ensure_logging();
    let res = (|| -> Result<String> {
        let raw = jstr_to_string(&mut env, renderers_json)?;
        let renderers: Vec<Renderer> = serde_json::from_str(&raw).context("bad renderers")?;
        let caster = caster()?;
        let streams = runtime().block_on(caster.boostable_streams(&renderers));
        Ok(serde_json::to_string(&streams)?)
    })();
    match res {
        Ok(json) => string_to_jstr(&mut env, &json),
        Err(e) => {
            set_last_error(format!("{e:#}"));
            string_to_jstr(&mut env, "[]")
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeMimeForName(
    mut env: JNIEnv,
    _class: JClass,
    name: JString,
) -> jstring {
    let mime = jstr_to_string(&mut env, name)
        .ok()
        .and_then(|n| dlna::mime_for_path(std::path::Path::new(&n)).map(str::to_string))
        .unwrap_or_default();
    string_to_jstr(&mut env, &mime)
}

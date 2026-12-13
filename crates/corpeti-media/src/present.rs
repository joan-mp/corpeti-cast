//! Chromecast-like Presentation & Google Slides Second-Monitor Launcher.
//!
//! Solves the exact pain point of presenting Google Slides / YouTube / Figma / PDFs to a TV:
//! - Detects Google Slides URLs (`docs.google.com/presentation/d/<ID>/...`), automatically
//!   transforms the TV view into a clean fullscreen distraction-free deck (`/present?start=true&rm=minimal`)
//!   placed directly on the Virtual TV Monitor coordinates `(x, y, w, h)`, while optionally opening
//!   **Presenter View / Speaker Notes** on your primary laptop monitor!
//! - Works seamlessly with Google Chrome, Chromium, Brave, Edge, and Firefox!

use anyhow::{anyhow, Context, Result};
use corpeti_core::MonitorInfo;
use std::process::Command;
use tracing::info;

/// Prepared URL pair for dual-screen presenting (TV fullscreen deck + optional Laptop speaker notes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentationPlan {
    pub tv_url: String,
    pub laptop_notes_url: Option<String>,
    pub kind_label: &'static str,
}

/// Inspects a user-provided URL and builds an optimal presentation plan for TV + Laptop.
pub fn plan_presentation(raw_url: &str, open_speaker_notes: bool) -> PresentationPlan {
    let url = raw_url.trim();

    // 1. Google Slides detection: `https://docs.google.com/presentation/d/<ID>/...`
    if let Some(slide_id) = extract_google_slides_id(url) {
        let tv_url = format!(
            "https://docs.google.com/presentation/d/{}/present?start=true&rm=minimal",
            slide_id
        );
        let laptop_notes_url = if open_speaker_notes {
            Some(format!(
                "https://docs.google.com/presentation/d/{}/edit",
                slide_id
            ))
        } else {
            None
        };
        return PresentationPlan {
            tv_url,
            laptop_notes_url,
            kind_label: "Google Slides",
        };
    }

    // 2. YouTube watch URL -> distraction-free autoplay fullscreen embed on TV!
    if let Some(yt_id) = extract_youtube_id(url) {
        return PresentationPlan {
            tv_url: format!(
                "https://www.youtube.com/embed/{}?autoplay=1&rel=0&modestbranding=1",
                yt_id
            ),
            laptop_notes_url: None,
            kind_label: "YouTube Cinema",
        };
    }

    // 3. Generic Web Presentation (Figma, Pitch, Canva, reveal.js, Slides.com, PDFs, etc.)
    PresentationPlan {
        tv_url: url.to_string(),
        laptop_notes_url: None,
        kind_label: "Web Presentation",
    }
}

/// Launches the presentation cleanly onto the virtual TV monitor (using Chromium/Chrome/Brave `--app`
/// borderless fullscreen mode at exact virtual monitor `(x, y, width, height)` coordinates, or Firefox kiosk).
pub fn launch_presentation_on_tv(
    raw_url: &str,
    monitors: &[MonitorInfo],
    open_speaker_notes: bool,
) -> Result<PresentationPlan> {
    let plan = plan_presentation(raw_url, open_speaker_notes);

    // Find virtual TV monitor geometry (or rightmost secondary monitor)
    let tv_mon = monitors
        .iter()
        .find(|m| m.is_virtual)
        .or_else(|| monitors.iter().find(|m| !m.is_primary))
        .or_else(|| monitors.first());

    let (tx, ty, tw, th) = tv_mon
        .map(|m| (m.x, m.y, m.width, m.height))
        .unwrap_or((1920, 0, 1920, 1080));

    let browser = detect_browser().ok_or_else(|| {
        anyhow!("No supported browser (google-chrome, chromium, brave, firefox) found in PATH")
    })?;

    info!(
        "Launching {} on TV monitor ({}, {} {}x{}) via {}: {}",
        plan.kind_label, tx, ty, tw, th, browser, plan.tv_url
    );

    if browser.contains("firefox") {
        Command::new(&browser)
            .args(["--new-window", "--kiosk", &plan.tv_url])
            .spawn()
            .with_context(|| format!("launch {} for TV presentation", browser))?;
    } else {
        // Chromium-based browsers support exact multi-monitor placement + clean frameless `--app` mode!
        // Use a dedicated temp profile dir so `--window-position` & `--start-fullscreen` are ALWAYS honored
        // even if the user already has Chrome open on their laptop!
        let profile_dir = format!("/tmp/corpeti-cast-tv-profile-{}", std::process::id());
        Command::new(&browser)
            .args([
                &format!("--user-data-dir={}", profile_dir),
                &format!("--app={}", plan.tv_url),
                &format!("--window-position={},{}", tx, ty),
                &format!("--window-size={},{}", tw, th),
                "--start-fullscreen",
                "--no-first-run",
                "--no-default-browser-check",
            ])
            .spawn()
            .with_context(|| format!("launch {} for TV presentation", browser))?;
    }

    // Open Speaker Notes / Editor on primary laptop screen if requested!
    if let Some(ref notes_url) = plan.laptop_notes_url {
        let _ = Command::new("xdg-open").arg(notes_url).spawn();
    }

    Ok(plan)
}

fn detect_browser() -> Option<String> {
    for candidate in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "brave-browser",
        "microsoft-edge",
        "firefox",
    ] {
        if Command::new("which")
            .arg(candidate)
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return Some(candidate.to_string());
        }
    }
    None
}

fn extract_google_slides_id(url: &str) -> Option<&str> {
    let marker = "docs.google.com/presentation/d/";
    let idx = url.find(marker)?;
    let rest = &url[idx + marker.len()..];
    let id = rest.split(['/', '?', '#']).next()?;
    if id.len() >= 10 {
        Some(id)
    } else {
        None
    }
}

fn extract_youtube_id(url: &str) -> Option<&str> {
    if let Some(idx) = url.find("youtube.com/watch?v=") {
        let rest = &url[idx + 20..];
        let id = rest.split(['&', '#']).next()?;
        if !id.is_empty() {
            return Some(id);
        }
    }
    if let Some(idx) = url.find("youtu.be/") {
        let rest = &url[idx + 9..];
        let id = rest.split(['?', '&', '#']).next()?;
        if !id.is_empty() {
            return Some(id);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_slides_url_splits_into_clean_tv_present_and_laptop_notes() {
        let plan = plan_presentation(
            "https://docs.google.com/presentation/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/edit#slide=id.p",
            true,
        );
        assert_eq!(plan.kind_label, "Google Slides");
        assert_eq!(
            plan.tv_url,
            "https://docs.google.com/presentation/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/present?start=true&rm=minimal"
        );
        assert_eq!(
            plan.laptop_notes_url.as_deref(),
            Some("https://docs.google.com/presentation/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/edit")
        );
    }

    #[test]
    fn youtube_url_transforms_to_clean_fullscreen_cinema() {
        let plan = plan_presentation("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=10s", false);
        assert_eq!(plan.kind_label, "YouTube Cinema");
        assert!(plan.tv_url.contains("youtube.com/embed/dQw4w9WgXcQ"));
    }
}

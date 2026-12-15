//! System hardware, display server, audio, and Wi-Fi P2P diagnostics probe.

use crate::encoder::{probe_available_encoders, EncoderKind};
use crate::gst_dyn::GstDyn;
use corpeti_core::SystemDiagnostics;
use std::process::Command;
use zbus::{Connection, Proxy};

/// Collects a full diagnostic report of this Linux system's casting capabilities.
pub async fn collect_diagnostics() -> SystemDiagnostics {
    let mut diag = SystemDiagnostics {
        os_pretty: read_os_pretty(),
        session_type: std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into()),
        desktop_env: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".into()),
        ..Default::default()
    };

    if let Ok(gst) = GstDyn::global() {
        diag.libgstreamer_loaded = true;
        let encs = probe_available_encoders(gst);
        diag.gpu_encoders_available = encs.iter().map(|e| e.name().to_string()).collect();
        if let Some(best) = encs.first() {
            diag.preferred_encoder = best.name().to_string();
            diag.zero_copy_dmabuf_supported = matches!(best, EncoderKind::VaApiModern);
        }
    }

    if let Ok(conn) = Connection::session().await {
        if let Ok(p) = Proxy::new(
            &conn,
            "org.gnome.Mutter.ScreenCast",
            "/org/gnome/Mutter/ScreenCast",
            "org.freedesktop.DBus.Introspectable",
        )
        .await
        {
            diag.mutter_screencast_available = p.call::<_, _, String>("Introspect", &()).await.is_ok();
        }
        if let Ok(p) = Proxy::new(
            &conn,
            "org.gnome.Mutter.DisplayConfig",
            "/org/gnome/Mutter/DisplayConfig",
            "org.freedesktop.DBus.Introspectable",
        )
        .await
        {
            diag.mutter_display_config_available = p.call::<_, _, String>("Introspect", &()).await.is_ok();
        }
        if let Ok(p) = Proxy::new(
            &conn,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.DBus.Introspectable",
        )
        .await
        {
            diag.xdg_portal_available = p.call::<_, _, String>("Introspect", &()).await.is_ok();
        }
    }

    diag.pipewire_available = Command::new("pactl")
        .arg("info")
        .output()
        .is_ok_and(|o| o.status.success());

    if let Ok(conn) = Connection::system().await
        && let Ok(nm) = Proxy::new(
            &conn,
            "org.freedesktop.NetworkManager",
            "/org/freedesktop/NetworkManager",
            "org.freedesktop.NetworkManager",
        )
        .await
            && let Ok(devs) = nm
                .call::<_, _, Vec<zbus::zvariant::OwnedObjectPath>>("GetDevices", &())
                .await
            {
                for dp in devs {
                    if let Ok(d) = Proxy::new(
                        &conn,
                        "org.freedesktop.NetworkManager",
                        dp.as_str(),
                        "org.freedesktop.NetworkManager.Device",
                    )
                    .await
                        && let Ok(30u32) = d.get_property::<u32>("DeviceType").await {
                            diag.nm_wifi_p2p_available = true;
                            diag.wifi_p2p_interface = d.get_property::<String>("Interface").await.ok();
                            break;
                        }
                }
            }

    diag.firewall_rtsp_status = probe_firewall_rtsp_status();
    diag.firewall_media_status = probe_firewall_media_status();
    diag
}

fn port_list_allows_tcp(ports_output: &str, port: u16) -> bool {
    for tok in ports_output.split_whitespace() {
        let Some(spec) = tok.strip_suffix("/tcp") else {
            continue;
        };
        if let Some((start_s, end_s)) = spec.split_once('-') {
            if let (Ok(start), Ok(end)) = (start_s.parse::<u16>(), end_s.parse::<u16>())
                && port >= start && port <= end {
                    return true;
                }
        } else if spec.parse::<u16>() == Ok(port) {
            return true;
        }
    }
    false
}

fn probe_firewall_rtsp_status() -> String {
    probe_firewall_status(7236, "Miracast RTSP")
}

/// Inbound TCP reachability of the DLNA media file server, which the TV connects to.
fn probe_firewall_media_status() -> String {
    let port = std::env::var("CORPETI_MEDIA_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(corpeti_core::dlna::DEFAULT_MEDIA_PORT);
    probe_firewall_status(port, "media file playback")
}

fn probe_firewall_status(port: u16, purpose: &str) -> String {
    // 1. Check firewalld (Fedora / RHEL / openSUSE / Arch)
    let fw_active = Command::new("systemctl")
        .args(["is-active", "--quiet", "firewalld"])
        .status()
        .is_ok_and(|s| s.success());
    if fw_active {
        let zone = Command::new("firewall-cmd")
            .arg("--get-default-zone")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|| "default".into());
        if let Ok(out) = Command::new("firewall-cmd").arg("--list-ports").output()
            && out.status.success() {
                let ports = String::from_utf8_lossy(&out.stdout);
                if port_list_allows_tcp(&ports, port) {
                    return format!("OK (firewalld zone '{zone}' allows inbound TCP {port})");
                }
                return format!(
                    "WARNING: firewalld zone '{zone}' may block inbound TCP {port} (run: sudo firewall-cmd --add-port={port}/tcp --permanent && sudo firewall-cmd --reload)"
                );
            }
        return format!(
            "firewalld active (zone '{zone}') — ensure inbound TCP {port} is allowed for {purpose}"
        );
    }

    // 2. Check ufw (Ubuntu / Debian)
    let ufw_active = Command::new("systemctl")
        .args(["is-active", "--quiet", "ufw"])
        .status()
        .is_ok_and(|s| s.success());
    if ufw_active {
        return format!("ufw active — ensure inbound TCP {port} is allowed (run: sudo ufw allow {port}/tcp)");
    }

    format!("OK (no active firewalld/ufw blocking TCP {port})")
}

fn read_os_pretty() -> String {
    if let Ok(text) = std::fs::read_to_string("/etc/os-release") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("PRETTY_NAME=") {
                return rest.trim_matches('"').to_string();
            }
        }
    }
    "Linux".into()
}

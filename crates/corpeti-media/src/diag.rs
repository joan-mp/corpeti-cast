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

    if let Ok(conn) = Connection::system().await {
        if let Ok(nm) = Proxy::new(
            &conn,
            "org.freedesktop.NetworkManager",
            "/org/freedesktop/NetworkManager",
            "org.freedesktop.NetworkManager",
        )
        .await
        {
            if let Ok(devs) = nm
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
                    {
                        if let Ok(30u32) = d.get_property::<u32>("DeviceType").await {
                            diag.nm_wifi_p2p_available = true;
                            diag.wifi_p2p_interface = d.get_property::<String>("Interface").await.ok();
                            break;
                        }
                    }
                }
            }
        }
    }

    diag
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

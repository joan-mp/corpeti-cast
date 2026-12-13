//! Keep the Dash to Panel layout on the cast's virtual monitor.
//!
//! Dash to Panel stores per-monitor settings as JSON objects keyed by
//! `"<vendor>-<serial>"`. Mutter gives every `RecordVirtual` monitor a new
//! serial (`MetaVendor-0x000028`, then `MetaVendor-0x00002e`, ...), so each
//! cast looks like an unknown monitor and gets the extension defaults.
//!
//! While a cast runs, we copy the primary monitor's entries to the virtual
//! monitor's ID, and remove them again afterwards. Only `MetaVendor-*` entries
//! are ever written or removed; real monitors are never touched. Everything here
//! is best effort: any failure leaves the settings as they were.

use serde_json::{Map, Value};
use std::process::Command;
use tracing::{debug, info, warn};

pub const EXTENSION_UUID: &str = "dash-to-panel@jderose9.github.com";
const DCONF_DIR: &str = "/org/gnome/shell/extensions/dash-to-panel/";
/// Prefix of the IDs Mutter's virtual monitors get in Dash to Panel.
pub const VIRTUAL_ID_PREFIX: &str = "MetaVendor-";

/// Per-monitor JSON keys. `panel-positions` comes last because each change to
/// it rebuilds every panel; writing it last means one rebuild with final values.
const PER_MONITOR_KEYS: [&str; 5] = [
    "panel-element-positions",
    "panel-sizes",
    "panel-lengths",
    "panel-anchors",
    "panel-positions",
];

/// A monitor as Dash to Panel sees it: one per logical monitor.
#[derive(Debug, Clone, PartialEq)]
pub struct LogicalMonitorSpec {
    pub connector: String,
    pub vendor: String,
    pub serial: String,
    pub primary: bool,
}

/// Same ID rule as Dash to Panel's `setMonitorsInfo` (panelSettings.js):
/// `vendor-serial`, else the connector on a clash, else the index.
pub fn monitor_ids(monitors: &[LogicalMonitorSpec]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::with_capacity(monitors.len());
    for (i, m) in monitors.iter().enumerate() {
        let mut id = if !m.vendor.is_empty() && !m.serial.is_empty() {
            format!("{}-{}", m.vendor, m.serial)
        } else {
            i.to_string()
        };
        if ids.contains(&id) {
            id = if !m.connector.is_empty() && !ids.contains(&m.connector) {
                m.connector.clone()
            } else {
                i.to_string()
            };
        }
        ids.push(id);
    }
    ids
}

/// Parses a GVariant string literal as printed by `dconf read` (`'...'` or `"..."`).
/// Returns `None` for anything unexpected rather than guessing.
pub fn parse_gvariant_string(text: &str) -> Option<String> {
    let text = text.trim();
    let quote = text.chars().next().filter(|c| *c == '\'' || *c == '"')?;
    let inner = text.strip_prefix(quote)?.strip_suffix(quote)?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            e @ ('\\' | '\'' | '"') => out.push(e),
            'n' => out.push('\n'),
            't' => out.push('\t'),
            _ => return None, // \uXXXX and friends never appear in these JSON values
        }
    }
    Some(out)
}

/// Formats `s` as a GVariant string literal for `dconf write`.
pub fn quote_gvariant_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// New JSON for one key: the primary's entry copied to `new_id`, and stale
/// virtual entries (not in `present_ids`) removed. `None` when nothing changes
/// or the value is not a JSON object.
pub fn plan_adopt(json: &str, primary_id: &str, new_id: &str, present_ids: &[String]) -> Option<String> {
    let mut map: Map<String, Value> = match serde_json::from_str(json) {
        Ok(Value::Object(m)) => m,
        _ => return None,
    };
    let before = map.clone();
    map.retain(|k, _| !k.starts_with(VIRTUAL_ID_PREFIX) || present_ids.iter().any(|p| p == k));
    if new_id.starts_with(VIRTUAL_ID_PREFIX) {
        if let Some(v) = map.get(primary_id).cloned() {
            map.insert(new_id.to_string(), v);
        }
    }
    (map != before).then(|| Value::Object(map).to_string())
}

/// New JSON for one key with the virtual monitor's entry removed.
pub fn plan_release(json: &str, id: &str) -> Option<String> {
    if !id.starts_with(VIRTUAL_ID_PREFIX) {
        return None;
    }
    let mut map: Map<String, Value> = match serde_json::from_str(json) {
        Ok(Value::Object(m)) => m,
        _ => return None,
    };
    map.remove(id).map(|_| Value::Object(map).to_string())
}

fn dconf_read(key: &str) -> Option<String> {
    let out = Command::new("dconf").arg("read").arg(format!("{DCONF_DIR}{key}")).output().ok()?;
    if !out.status.success() {
        return None;
    }
    // Empty output means the key is unset (schema default): nothing to copy.
    parse_gvariant_string(std::str::from_utf8(&out.stdout).ok()?)
}

fn dconf_write(key: &str, value: &str) -> bool {
    match Command::new("dconf")
        .arg("write")
        .arg(format!("{DCONF_DIR}{key}"))
        .arg(quote_gvariant_string(value))
        .output()
    {
        Ok(o) if o.status.success() => true,
        Ok(o) => {
            warn!("Dash to Panel: dconf write {} failed: {}", key, String::from_utf8_lossy(&o.stderr).trim());
            false
        }
        Err(e) => {
            warn!("Dash to Panel: cannot run dconf ({})", e);
            false
        }
    }
}

/// Copies the primary monitor's panel layout to `new_id` and prunes stale
/// virtual entries. `monitors` is the current Mutter layout. Returns true if
/// the layout was applied to `new_id`.
pub fn adopt(monitors: &[LogicalMonitorSpec], new_id: &str) -> bool {
    let ids = monitor_ids(monitors);
    if !ids.iter().any(|i| i == new_id) {
        return false;
    }
    // Dash to Panel's own primary choice wins; fall back to Mutter's primary.
    let primary_id = dconf_read("primary-monitor")
        .filter(|p| ids.contains(p))
        .or_else(|| {
            monitors
                .iter()
                .position(|m| m.primary)
                .map(|i| ids[i].clone())
        });
    let Some(primary_id) = primary_id.filter(|p| p != new_id) else {
        debug!("Dash to Panel: no primary monitor layout to copy");
        return false;
    };
    let mut copied = false;
    for key in PER_MONITOR_KEYS {
        let Some(current) = dconf_read(key) else { continue };
        if let Some(updated) = plan_adopt(&current, &primary_id, new_id, &ids) {
            let has_new = updated.contains(&format!("\"{new_id}\""));
            if dconf_write(key, &updated) && has_new {
                copied = true;
            }
        }
    }
    if copied {
        info!("Dash to Panel: applied the '{}' panel layout to virtual monitor '{}'", primary_id, new_id);
    }
    copied
}

/// Removes `id`'s entries again (the virtual monitor is gone).
pub fn release(id: &str) {
    let mut removed = false;
    for key in PER_MONITOR_KEYS {
        let Some(current) = dconf_read(key) else { continue };
        if let Some(updated) = plan_release(&current, id) {
            removed |= dconf_write(key, &updated);
        }
    }
    if removed {
        info!("Dash to Panel: removed panel layout of virtual monitor '{}'", id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(connector: &str, vendor: &str, serial: &str, primary: bool) -> LogicalMonitorSpec {
        LogicalMonitorSpec {
            connector: connector.into(),
            vendor: vendor.into(),
            serial: serial.into(),
            primary,
        }
    }

    #[test]
    fn ids_follow_dash_to_panel_rules() {
        let ids = monitor_ids(&[
            mon("eDP-1", "BOE", "0x00000000", true),
            mon("Meta-0", "MetaVendor", "0x00002e", false),
            mon("HDMI-1", "BOE", "0x00000000", false), // clash -> connector
            mon("DP-2", "", "", false),                // no vendor -> index
        ]);
        assert_eq!(ids, ["BOE-0x00000000", "MetaVendor-0x00002e", "HDMI-1", "3"]);
    }

    #[test]
    fn gvariant_strings_round_trip() {
        // What `dconf read` prints for the real settings on the test machine.
        let printed = r#"'{"BOE-0x00000000":"TOP","MetaVendor-0x000028":"TOP"}'"#;
        let json = parse_gvariant_string(printed).unwrap();
        assert_eq!(json, r#"{"BOE-0x00000000":"TOP","MetaVendor-0x000028":"TOP"}"#);
        assert_eq!(quote_gvariant_string(&json), printed);
        let tricky = r#"it's a \ "test""#;
        assert_eq!(parse_gvariant_string(&quote_gvariant_string(tricky)).unwrap(), tricky);
        assert_eq!(parse_gvariant_string(""), None); // unset key
        // Unknown escapes (e.g. a backslash-u sequence) are refused, not guessed.
        let unicode_escape = format!("'{}u00e9'", '\\');
        assert_eq!(parse_gvariant_string(&unicode_escape), None);
    }

    #[test]
    fn adopt_copies_primary_and_prunes_only_stale_virtual_entries() {
        let json = r#"{"BOE-0x00000000":"TOP","DEL-236T484":"LEFT","MetaVendor-0x000028":"TOP","MetaVendor-0x000099":"TOP"}"#;
        let present = vec![
            "BOE-0x00000000".to_string(),
            "MetaVendor-0x00002e".to_string(),
            "MetaVendor-0x000099".to_string(), // another live virtual monitor: keep
        ];
        let out = plan_adopt(json, "BOE-0x00000000", "MetaVendor-0x00002e", &present).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["MetaVendor-0x00002e"], "TOP");
        assert_eq!(v["DEL-236T484"], "LEFT"); // disconnected real monitor kept
        assert_eq!(v["MetaVendor-0x000099"], "TOP");
        assert!(v.get("MetaVendor-0x000028").is_none());
        // Already applied: no write.
        assert_eq!(plan_adopt(&out, "BOE-0x00000000", "MetaVendor-0x00002e", &present), None);
    }

    #[test]
    fn adopt_copies_structured_values_and_ignores_bad_input() {
        let json = r#"{"BOE-0x00000000":[{"element":"taskbar","visible":true,"position":"stackedTL"}]}"#;
        let ids = vec!["BOE-0x00000000".to_string(), "MetaVendor-0x000030".to_string()];
        let out = plan_adopt(json, "BOE-0x00000000", "MetaVendor-0x000030", &ids).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["MetaVendor-0x000030"], v["BOE-0x00000000"]);
        // Primary without an entry, non-object JSON, garbage: leave untouched.
        assert_eq!(plan_adopt(json, "DEL-1", "MetaVendor-0x000030", &ids), None);
        assert_eq!(plan_adopt("[1,2]", "BOE-0x00000000", "MetaVendor-0x000030", &ids), None);
        assert_eq!(plan_adopt("not json", "BOE-0x00000000", "MetaVendor-0x000030", &ids), None);
        // Never adopt onto a real monitor's ID.
        assert_eq!(plan_adopt(json, "BOE-0x00000000", "DEL-236T484", &ids), None);
    }

    #[test]
    fn release_only_removes_virtual_entries() {
        let json = r#"{"BOE-0x00000000":38,"MetaVendor-0x000030":38}"#;
        let out = plan_release(json, "MetaVendor-0x000030").unwrap();
        assert_eq!(out, r#"{"BOE-0x00000000":38}"#);
        assert_eq!(plan_release(&out, "MetaVendor-0x000030"), None);
        assert_eq!(plan_release(json, "BOE-0x00000000"), None);
    }
}

//! Build manifest written atomically by `keel dev` and the history of applied/rejected HMR updates.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub build_id: String,
    #[serde(default)]
    pub started_at: f64,
    #[serde(default)]
    pub written_at: f64,
    #[serde(default)]
    pub build_ms: f64,
    #[serde(default)]
    pub vendor: Option<String>,
    #[serde(default)]
    pub vendor_hash: String,
    #[serde(default)]
    pub js: Option<String>,
    #[serde(default)]
    pub css: Option<String>,
    #[serde(default)]
    pub js_hash: String,
    #[serde(default)]
    pub css_hash: String,
    #[serde(default)]
    pub errors: Vec<serde_json::Value>,
    #[serde(default)]
    pub app: Option<AppConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AppConfig {
    pub title: Option<String>,
    pub width: Option<f64>,
    pub height: Option<f64>,
}

impl Manifest {
    pub fn read(dir: &Path) -> Result<Manifest, String> {
        let text = std::fs::read_to_string(dir.join("manifest.json"))
            .map_err(|e| format!("manifest.json: {e}"))?;
        serde_json::from_str(&text).map_err(|e| format!("manifest.json: {e}"))
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HmrRecord {
    pub build_id: String,
    /// `initial`, `js`, `css`, `js+css`, `noop`, or `build-error`.
    pub kind: String,
    /// `applied` or `rejected`.
    pub status: String,
    pub error: Option<String>,
    /// True when JS state was discarded (full runtime reload instead of Fast Refresh).
    pub state_reset: bool,
    /// How JS was applied: `boot`, `fast-refresh`, `rollback`, or `reload`.
    pub js_strategy: Option<String>,
    pub note: Option<String>,
    pub build_started_at: f64,
    pub build_ms: f64,
    pub manifest_written_at: f64,
    pub detected_at: f64,
    pub applied_at: Option<f64>,
    pub present_called_at: Option<f64>,
    pub presented_at: Option<f64>,
    pub offscreen_rendered_at: Option<f64>,
}

pub fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

/// Inspects the JSON string returned by `globalThis.__keel_refresh_apply()`.
/// A non-empty `error` field indicates a render error that requires rolling back to `last_good_js`.
pub fn refresh_error_message(info: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(info).ok()?;
    let msg = v.get("error")?.as_str()?.trim();
    if msg.is_empty() {
        None
    } else {
        Some(msg.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmr_record_serializes_camel_case_keys() {
        let record = HmrRecord {
            build_id: "build-1".into(),
            kind: "css".into(),
            status: "applied".into(),
            error: None,
            state_reset: false,
            js_strategy: None,
            note: None,
            build_started_at: 1.0,
            build_ms: 2.5,
            manifest_written_at: 3.5,
            detected_at: 4.0,
            applied_at: Some(5.0),
            present_called_at: Some(6.0),
            presented_at: Some(6.0),
            offscreen_rendered_at: Some(7.0),
        };
        let v = serde_json::to_value(&record).unwrap();
        assert_eq!(v["buildId"], "build-1");
        assert_eq!(v["stateReset"], false);
        assert_eq!(v["presentCalledAt"], 6.0);
        assert_eq!(v["presentedAt"], 6.0);
        assert_eq!(v["offscreenRenderedAt"], 7.0);
    }

    #[test]
    fn manifest_parses_locked_schema() {
        let raw = r#"{
            "buildId": "42",
            "startedAt": 100.0,
            "writtenAt": 112.5,
            "buildMs": 12.5,
            "vendor": "vendor.js",
            "vendorHash": "vh1",
            "js": "bundle.js",
            "css": "bundle.css",
            "jsHash": "jh1",
            "cssHash": "ch1",
            "errors": []
        }"#;
        let m: Manifest = serde_json::from_str(raw).unwrap();
        assert_eq!(m.build_id, "42");
        assert_eq!(m.vendor.as_deref(), Some("vendor.js"));
        assert_eq!(m.js.as_deref(), Some("bundle.js"));
        assert_eq!(m.css.as_deref(), Some("bundle.css"));
        assert_eq!(m.js_hash, "jh1");
        assert_eq!(m.css_hash, "ch1");
        assert!(m.errors.is_empty());
    }

    #[test]
    fn refresh_error_message_detects_error_payload() {
        assert_eq!(
            refresh_error_message(r#"{"error":"boom"}"#).as_deref(),
            Some("boom")
        );
        assert_eq!(refresh_error_message(r#"{"error":""}"#), None);
        assert_eq!(refresh_error_message("null"), None);
        assert_eq!(refresh_error_message("ok"), None);
    }
}

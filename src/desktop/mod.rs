//! Desktop structure and action RPC (no Linkrd protocol knowledge here).
//!
//! Linkrd keeps the OS-specific work behind one small trait. The Linkrd
//! protocol carries JSON RPC requests through `RpcRequest`/`RpcReply`; the
//! firmware only relays them (see `docs/FIRMWARE-REQUIREMENTS.md`). The first
//! backends target Linux niri, GNOME, and AT-SPI sessions plus Windows UI
//! Automation. Other platforms answer `unsupported` instead of advertising
//! capabilities they do not have.

use serde_json::{Value, json};

pub const WINDOWS_LIST_V1: &str = "windows.list.v1";
pub const AX_READ_V1: &str = "ax.read.v1";
pub const AX_ACT_V1: &str = "ax.act.v1";
pub const WINDOW_FOCUS_V1: &str = "window.focus.v1";

/// A small, model-friendly failure. `code` is stable enough for the harness to
/// branch on; `detail` is a sentence for a person or the model.
#[derive(Debug, Clone)]
pub struct DesktopError {
    pub code: String,
    pub detail: String,
}

impl DesktopError {
    pub fn new(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for DesktopError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for DesktopError {}

/// One backend per Linkrd process. Methods block; the transport loop calls
/// them synchronously and keeps the RPC timeout bounded in the backend.
pub trait DesktopBackend {
    /// Effective capabilities, e.g. `ax.read.v1` only when AT-SPI is reachable.
    fn capabilities(&self) -> Vec<String>;

    /// Dispatch one JSON RPC method. `params` is always a JSON object (empty
    /// object when the caller omitted it). `ok: true` is implied by `Ok`.
    fn dispatch(&mut self, method: &str, params: Value) -> Result<Value, DesktopError>;
}

/// A backend for platforms not implemented yet. It still answers
/// `desktop.status`; every other method is an explicit `unsupported`.
pub struct UnsupportedDesktop;

impl DesktopBackend for UnsupportedDesktop {
    fn capabilities(&self) -> Vec<String> {
        Vec::new()
    }

    fn dispatch(&mut self, method: &str, _params: Value) -> Result<Value, DesktopError> {
        if method == "desktop.status" {
            return Ok(status_value(
                Vec::new(),
                "unsupported",
                json!({
                    "platform": std::env::consts::OS,
                    "backend": "unsupported",
                    "accessibility": false,
                    "windows": false,
                    "notes": ["desktop RPC is implemented for Linux niri/GNOME/AT-SPI sessions and Windows UI Automation in this build"],
                }),
            ));
        }
        Err(DesktopError::new(
            "unsupported",
            format!("desktop method \"{method}\" is not supported on this platform/build"),
        ))
    }
}

/// A no-op backend for protocol tests and the clipboard-only legacy path.
pub struct NoopDesktop;

impl DesktopBackend for NoopDesktop {
    fn capabilities(&self) -> Vec<String> {
        Vec::new()
    }

    fn dispatch(&mut self, method: &str, _params: Value) -> Result<Value, DesktopError> {
        if method == "desktop.status" {
            return Ok(status_value(
                Vec::new(),
                "none",
                json!({ "backend": "noop" }),
            ));
        }
        Err(DesktopError::new(
            "unsupported",
            format!("desktop method \"{method}\" is unavailable in this backend"),
        ))
    }
}

/// Build the platform backend. Construction is cheap; Linux probes happen in
/// `capabilities()`/`dispatch()` so a missing accessibility bus cannot stop the
/// clipboard session from starting.
pub fn open() -> Box<dyn DesktopBackend> {
    #[cfg(target_os = "linux")]
    {
        return Box::new(linux::LinuxDesktop::new());
    }
    #[cfg(target_os = "windows")]
    {
        return Box::new(windows::WindowsDesktop::new());
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        Box::new(UnsupportedDesktop)
    }
}

pub(crate) fn status_value(capabilities: Vec<String>, backend: &str, extra: Value) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("agent".into(), json!("linkrd"));
    object.insert("version".into(), json!(env!("CARGO_PKG_VERSION")));
    object.insert("platform".into(), json!(std::env::consts::OS));
    object.insert("backend".into(), json!(backend));
    object.insert("capabilities".into(), json!(capabilities));
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            object.insert(key, value);
        }
    }
    Value::Object(object)
}

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "windows")]
mod windows;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_backend_is_explicit_and_status_still_works() {
        let mut backend = UnsupportedDesktop;
        assert!(backend.capabilities().is_empty());
        let status = backend.dispatch("desktop.status", json!({})).unwrap();
        assert_eq!(status["agent"], "linkrd");
        assert_eq!(status["capabilities"], json!([]));
        let error = backend.dispatch("windows.list", json!({})).unwrap_err();
        assert_eq!(error.code, "unsupported");
    }
}

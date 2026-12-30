//! Linux desktop backend: niri or GNOME Shell windows, with AT-SPI
//! accessibility for window controls and actions.
//!
//! niri is preferred when its IPC socket/CLI is available. On GNOME, window
//! listing and focus use the Linkrd GNOME Shell extension and do not depend on
//! AT-SPI. If the extension is absent, the top-level accessible frames exposed
//! on the AT-SPI bus remain a fallback for window listing. AX read/act always
//! use AT-SPI; its failure never makes a GNOME session fall back to niri.

use super::{
    AX_ACT_V1, AX_READ_V1, DesktopBackend, DesktopError, WINDOW_FOCUS_V1, WINDOWS_LIST_V1,
    status_value,
};
use atspi::{
    AccessibilityConnection, CoordType, ObjectRefOwned, State,
    proxy::{
        accessible::{AccessibleProxy, ObjectRefExt},
        proxy_ext::ProxyExt,
    },
    zbus::{fdo::DBusProxy, names::BusName},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    env, fs,
    path::PathBuf,
    process::Command,
    time::Duration,
};
use tokio::time::timeout;

const NIRI_CAP: &str = "niri";
const GNOME_CAP: &str = "gnome";
const KDE_CAP: &str = "kde";
const DEFAULT_MAX_NODES: usize = 200;
const HARD_MAX_NODES: usize = 400;
const DEFAULT_MAX_DEPTH: u32 = 16;
const HARD_MAX_DEPTH: u32 = 24;
const MAX_CHILDREN_PER_NODE: usize = 64;
const MAX_NAME_CHARS: usize = 200;
const MAX_ACTION_NAME_CHARS: usize = 80;
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(8);
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);

pub struct LinuxDesktop {
    runtime: tokio::runtime::Runtime,
    snapshot: Option<Snapshot>,
    next_revision: u64,
}

struct Snapshot {
    revision: u64,
    window_id: String,
    nodes: Vec<SnapshotNode>,
    refs: HashMap<u32, ObjectRefOwned>,
}

#[derive(Debug, Clone)]
struct SnapshotNode {
    role: String,
    name: String,
    description: String,
    bounds: Option<Bounds>,
    enabled: bool,
    focused: bool,
    selected: bool,
    actions: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bounds {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Clone, Debug)]
struct DesktopWindow {
    id: String,
    title: String,
    app_id: String,
    pid: Option<u32>,
    workspace_id: Option<u64>,
    focused: bool,
    /// Exact AT-SPI child index for GNOME windows. niri windows use `None`.
    child_index: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowBackend {
    Niri,
    Gnome,
    Atspi,
    Unavailable,
}

#[derive(Clone, Copy, Debug)]
struct Probe {
    backend: WindowBackend,
    atspi: bool,
    gnome_session: bool,
    kde_session: bool,
    gnome_extension: bool,
}

impl LinuxDesktop {
    pub fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("linkrd: cannot create the desktop RPC runtime");
        Self {
            runtime,
            snapshot: None,
            next_revision: 0,
        }
    }

    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    fn probe(&self) -> Probe {
        let gnome_session = Self::is_gnome_session();
        let kde_session = Self::is_kde_session();
        let atspi = self.block_on(async {
            matches!(
                timeout(STATUS_TIMEOUT, AccessibilityConnection::new()).await,
                Ok(Ok(_))
            )
        });
        if gnome_session {
            let gnome_extension = Self::gnome_extension_ready();
            let backend = if gnome_extension || atspi {
                WindowBackend::Gnome
            } else {
                WindowBackend::Unavailable
            };
            return Probe {
                backend,
                atspi,
                gnome_session,
                kde_session: false,
                gnome_extension,
            };
        }
        let niri = self.niri_windows().is_ok();
        let backend = if niri {
            WindowBackend::Niri
        } else if atspi {
            // KDE Plasma, XFCE, Cinnamon, and other Linux desktops expose
            // top-level frames through AT-SPI even when they have no native
            // window-list RPC. This generic provider keeps the window id tied
            // to the app PID and AT-SPI child index.
            WindowBackend::Atspi
        } else {
            WindowBackend::Unavailable
        };
        Probe {
            backend,
            atspi,
            gnome_session: false,
            kde_session,
            gnome_extension: false,
        }
    }

    fn capabilities_for(&self, probe: Probe) -> Vec<String> {
        let mut caps = Vec::new();
        if probe.backend == WindowBackend::Niri
            || (probe.backend == WindowBackend::Gnome && (probe.gnome_extension || probe.atspi))
            || probe.backend == WindowBackend::Atspi
        {
            caps.push(WINDOWS_LIST_V1.to_owned());
        }
        if probe.backend == WindowBackend::Niri
            || (probe.backend == WindowBackend::Gnome && probe.gnome_extension)
            || probe.backend == WindowBackend::Atspi
        {
            caps.push(WINDOW_FOCUS_V1.to_owned());
        }
        if probe.atspi
            && matches!(
                probe.backend,
                WindowBackend::Niri | WindowBackend::Gnome | WindowBackend::Atspi
            )
        {
            caps.push(AX_READ_V1.to_owned());
            caps.push(AX_ACT_V1.to_owned());
        }
        caps
    }

    fn status(&self) -> Value {
        let probe = self.probe();
        let caps = self.capabilities_for(probe);
        let mut notes = Vec::new();
        let (desktop, backend_name, windows) = match probe.backend {
            WindowBackend::Niri => (NIRI_CAP, "linux-niri-atspi", true),
            WindowBackend::Gnome => (GNOME_CAP, "linux-gnome-atspi", true),
            WindowBackend::Atspi if probe.kde_session => (KDE_CAP, "linux-kde-atspi", true),
            WindowBackend::Atspi => ("linux", "linux-atspi", true),
            WindowBackend::Unavailable if probe.gnome_session => {
                notes.push("GNOME session detected, but neither the Linkrd GNOME Shell extension nor the AT-SPI accessibility bus is available");
                (GNOME_CAP, "linux-gnome-atspi", false)
            }
            WindowBackend::Unavailable => {
                notes.push("no supported window backend (requires niri, GNOME bridge, or an AT-SPI session such as KDE Plasma)");
                ("unknown", "linux-unavailable", false)
            }
        };
        if probe.backend == WindowBackend::Atspi {
            notes.push(if probe.kde_session {
                "KDE window list and focus use the AT-SPI application registry"
            } else {
                "window list and focus use the generic AT-SPI application registry"
            });
            notes.push("applications must expose an AT-SPI window frame to appear in windows.list");
        }
        if probe.backend == WindowBackend::Gnome {
            if probe.gnome_extension {
                notes.push(
                    "GNOME window list and focus are provided by the Linkrd GNOME Shell extension",
                );
            } else {
                notes.push("GNOME window list comes from AT-SPI frames; applications without an accessibility bridge are not listed");
                notes.push("window.focus is unavailable until the Linkrd GNOME Shell extension is enabled and the session restarted");
            }
            if !probe.atspi {
                notes.push("GNOME AT-SPI accessibility bus unavailable; AX read/act are disabled");
            }
        }
        if !probe.atspi
            && probe.backend != WindowBackend::Gnome
            && probe.backend != WindowBackend::Unavailable
        {
            notes.push("AT-SPI accessibility bus unavailable; enable toolkit accessibility in the desktop session");
        }
        status_value(
            caps,
            backend_name,
            json!({
                "desktop": desktop,
                "accessibility": probe.atspi,
                "windows": windows,
                "notes": notes,
            }),
        )
    }

    /* ---------------- niri window list/focus ---------------- */

    fn niri_socket() -> Option<PathBuf> {
        if let Some(value) = env::var_os("NIRI_SOCKET") {
            if !value.is_empty() {
                return Some(PathBuf::from(value));
            }
        }
        let runtime = env::var_os("XDG_RUNTIME_DIR")?;
        let directory = PathBuf::from(runtime);
        let entries = fs::read_dir(&directory).ok()?;
        entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("niri.") && name.ends_with(".sock"))
            })
    }

    fn niri_command(&self, args: &[&str]) -> Result<std::process::Output, DesktopError> {
        let mut command = Command::new("niri");
        command.args(args);
        if let Some(socket) = Self::niri_socket() {
            command.env("NIRI_SOCKET", socket);
        }
        command.output().map_err(|error| {
            DesktopError::new(
                "niri_unavailable",
                format!("could not run niri ({error}); this backend currently needs the niri window manager"),
            )
        })
    }

    fn niri_json(&self, args: &[&str]) -> Result<Value, DesktopError> {
        let output = self.niri_command(args)?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(DesktopError::new(
                "niri_unavailable",
                format!(
                    "niri {} failed{}",
                    args.join(" "),
                    if detail.is_empty() {
                        String::new()
                    } else {
                        format!(": {detail}")
                    }
                ),
            ));
        }
        serde_json::from_slice(&output.stdout).map_err(|error| {
            DesktopError::new(
                "niri_unavailable",
                format!("niri returned invalid JSON: {error}"),
            )
        })
    }

    fn niri_windows(&self) -> Result<Vec<DesktopWindow>, DesktopError> {
        let value = self.niri_json(&["msg", "--json", "windows"])?;
        let entries = value.as_array().ok_or_else(|| {
            DesktopError::new("niri_unavailable", "niri windows response was not an array")
        })?;
        let mut windows = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(id) = entry.get("id").and_then(Value::as_u64) else {
                continue;
            };
            windows.push(DesktopWindow {
                id: format!("niri:{id}"),
                title: entry
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                app_id: entry
                    .get("app_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                pid: entry
                    .get("pid")
                    .and_then(Value::as_u64)
                    .and_then(|pid| u32::try_from(pid).ok()),
                workspace_id: entry.get("workspace_id").and_then(Value::as_u64),
                focused: entry
                    .get("is_focused")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                child_index: None,
            });
        }
        Ok(windows)
    }

    fn parse_window_id(window_id: &str) -> Result<u64, DesktopError> {
        window_id
            .strip_prefix("niri:")
            .unwrap_or(window_id)
            .parse::<u64>()
            .map_err(|_| {
                DesktopError::new(
                    "invalid_params",
                    format!("invalid niri windowId \"{window_id}\"; expected niri:<id>"),
                )
            })
    }

    fn find_window(&self, window_id: &str) -> Result<DesktopWindow, DesktopError> {
        if window_id.starts_with("gnome:") {
            return self
                .gnome_windows()?
                .into_iter()
                .find(|window| window.id == window_id)
                .ok_or_else(|| {
                    DesktopError::new("not_found", format!("window {window_id} is no longer open"))
                });
        }
        if window_id.starts_with("kde:") || window_id.starts_with("atspi:") {
            return self
                .atspi_windows(if window_id.starts_with("kde:") {
                    KDE_CAP
                } else {
                    "linux"
                })?
                .into_iter()
                .find(|window| window.id == window_id)
                .ok_or_else(|| {
                    DesktopError::new("not_found", format!("window {window_id} is no longer open"))
                });
        }
        let id = Self::parse_window_id(window_id)?;
        let key = format!("niri:{id}");
        self.niri_windows()?
            .into_iter()
            .find(|window| window.id == key)
            .ok_or_else(|| DesktopError::new("not_found", format!("window {id} is no longer open")))
    }

    fn list_windows(&self) -> Result<Value, DesktopError> {
        let probe = self.probe();
        let caps = self.capabilities_for(probe);
        let (desktop, windows) = match probe.backend {
            WindowBackend::Niri => (NIRI_CAP, self.niri_windows()?),
            WindowBackend::Gnome => (GNOME_CAP, self.gnome_windows()?),
            WindowBackend::Atspi if probe.kde_session => (KDE_CAP, self.atspi_windows(KDE_CAP)?),
            WindowBackend::Atspi => ("linux", self.atspi_windows("linux")?),
            WindowBackend::Unavailable if probe.gnome_session => {
                return Err(DesktopError::new(
                    "gnome_backend_unavailable",
                    "GNOME session detected, but neither the Linkrd GNOME Shell extension nor the AT-SPI accessibility bus is available; enable the extension or restore AT-SPI",
                ));
            }
            WindowBackend::Unavailable => {
                return Err(DesktopError::new(
                    "niri_unavailable",
                    "no GNOME session and no reachable niri window manager; this backend supports niri and GNOME",
                ));
            }
        };
        let out: Vec<Value> = windows
            .into_iter()
            .map(|window| {
                json!({
                    "windowId": window.id,
                    "appId": window.app_id,
                    "appName": window.app_id,
                    "title": window.title,
                    "pid": window.pid,
                    "workspaceId": window.workspace_id,
                    "focused": window.focused,
                    "bounds": Value::Null,
                })
            })
            .collect();
        Ok(json!({ "windows": out, "desktop": desktop, "capabilities": caps }))
    }

    fn focus_window(&self, params: &Value) -> Result<Value, DesktopError> {
        let window_id = params
            .get("windowId")
            .and_then(Value::as_str)
            .ok_or_else(|| DesktopError::new("invalid_params", "window.focus requires windowId"))?;
        if window_id.starts_with("gnome:") {
            let window = self.find_window(window_id)?;
            return self.focus_gnome_window(&window);
        }
        if window_id.starts_with("kde:") || window_id.starts_with("atspi:") {
            let window = self.find_window(window_id)?;
            return self.focus_atspi_window(&window);
        }
        let id = Self::parse_window_id(window_id)?;
        // Make sure the id still names a live niri window before sending an action.
        let _window = self.find_window(window_id)?;
        let id_text = id.to_string();
        let output = self.niri_command(&["msg", "action", "focus-window", "--id", &id_text])?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(DesktopError::new(
                "action_failed",
                format!(
                    "niri could not focus window {id}{}",
                    if detail.is_empty() {
                        String::new()
                    } else {
                        format!(": {detail}")
                    }
                ),
            ));
        }
        Ok(json!({ "ok": true, "windowId": window_id }))
    }

    /* ---------------- GNOME window list/focus (AT-SPI) ---------------- */

    fn is_gnome_session() -> bool {
        ["XDG_CURRENT_DESKTOP", "XDG_SESSION_DESKTOP"]
            .into_iter()
            .filter_map(|name| env::var(name).ok())
            .any(|desktop| desktop.to_ascii_lowercase().contains("gnome"))
    }

    fn is_kde_session() -> bool {
        [
            "XDG_CURRENT_DESKTOP",
            "XDG_SESSION_DESKTOP",
            "KDE_FULL_SESSION",
        ]
        .into_iter()
        .filter_map(|name| env::var(name).ok())
        .any(|desktop| {
            let value = desktop.to_ascii_lowercase();
            value.contains("kde") || value.contains("plasma") || value == "1"
        })
    }

    fn gnome_windows(&self) -> Result<Vec<DesktopWindow>, DesktopError> {
        let extension_error = if Self::gnome_extension_ready() {
            match Self::gnome_extension_windows() {
                Ok(windows) => return Ok(windows),
                Err(error) => Some(error),
            }
        } else {
            None
        };
        let atspi_result = self.block_on(async {
            match timeout(SNAPSHOT_TIMEOUT, atspi_windows_async("gnome")).await {
                Ok(result) => result,
                Err(_) => Err(DesktopError::new(
                    "timeout",
                    "GNOME accessibility window enumeration exceeded its 8-second deadline",
                )),
            }
        });
        match (extension_error, atspi_result) {
            (_, Ok(windows)) => Ok(windows),
            (Some(extension), Err(atspi)) => Err(DesktopError::new(
                "gnome_unavailable",
                format!(
                    "GNOME Shell extension window listing failed ({}); AT-SPI fallback also failed ({})",
                    extension.detail, atspi.detail
                ),
            )),
            (None, Err(atspi)) => Err(atspi),
        }
    }

    fn atspi_windows(&self, desktop: &str) -> Result<Vec<DesktopWindow>, DesktopError> {
        self.block_on(async {
            match timeout(SNAPSHOT_TIMEOUT, atspi_windows_async(desktop)).await {
                Ok(result) => result,
                Err(_) => Err(DesktopError::new(
                    "timeout",
                    "AT-SPI window enumeration exceeded its 8-second deadline",
                )),
            }
        })
    }

    fn focus_atspi_window(&self, window: &DesktopWindow) -> Result<Value, DesktopError> {
        let pid = window.pid.ok_or_else(|| {
            DesktopError::new("ax_unavailable", "AT-SPI window has no owning process id")
        })?;
        let title = window.title.clone();
        let child_index = window.child_index;
        let focused = self.block_on(async {
            match timeout(
                SNAPSHOT_TIMEOUT,
                atspi_focus_async(pid, &title, child_index),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(DesktopError::new(
                    "timeout",
                    "AT-SPI window focus exceeded its 8-second deadline",
                )),
            }
        })?;
        if !focused {
            return Err(DesktopError::new(
                "action_failed",
                "AT-SPI GrabFocus returned false",
            ));
        }
        Ok(json!({ "ok": true, "windowId": window.id }))
    }

    fn gnome_extension_call(method: &str, args: &[&str]) -> Result<Value, DesktopError> {
        let mut command = Command::new("busctl");
        command.args([
            "--user",
            "--json=short",
            "call",
            "org.linkrd.GnomeBridge",
            "/org/linkrd/GnomeBridge",
            "org.linkrd.GnomeBridge",
            method,
        ]);
        command.args(args);
        let output = command.output().map_err(|error| {
            DesktopError::new(
                "action_failed",
                format!("could not run busctl for the GNOME Shell extension: {error}"),
            )
        })?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(DesktopError::new(
                "action_failed",
                format!("GNOME Shell extension call {method} failed: {detail}"),
            ));
        }
        let envelope: Value = serde_json::from_slice(&output.stdout).map_err(|error| {
            DesktopError::new(
                "action_failed",
                format!("busctl returned invalid JSON: {error}"),
            )
        })?;
        let data = envelope
            .get("data")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(Value::as_str)
            .ok_or_else(|| {
                DesktopError::new(
                    "action_failed",
                    format!("busctl reply for {method} did not contain data"),
                )
            })?;
        serde_json::from_str(data).map_err(|error| {
            DesktopError::new(
                "action_failed",
                format!("GNOME Shell extension returned invalid JSON: {error}"),
            )
        })
    }

    fn gnome_extension_windows() -> Result<Vec<DesktopWindow>, DesktopError> {
        let reply = Self::gnome_extension_call("ListWindows", &[])?;
        let entries = reply
            .get("windows")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                DesktopError::new(
                    "action_failed",
                    "GNOME Shell extension ListWindows reply did not contain a windows array",
                )
            })?;
        let mut windows = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(id) = entry.get("windowId").and_then(Value::as_str) else {
                continue;
            };
            windows.push(DesktopWindow {
                id: id.to_owned(),
                title: entry
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                app_id: entry
                    .get("appId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                pid: entry
                    .get("pid")
                    .and_then(Value::as_u64)
                    .and_then(|pid| u32::try_from(pid).ok()),
                workspace_id: entry.get("workspaceId").and_then(Value::as_u64),
                focused: entry
                    .get("focused")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                child_index: None,
            });
        }
        Ok(windows)
    }

    fn gnome_extension_ready() -> bool {
        Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.linkrd.GnomeBridge",
                "--object-path",
                "/org/linkrd/GnomeBridge",
                "--method",
                "org.linkrd.GnomeBridge.Ping",
            ])
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn focus_gnome_window(&self, window: &DesktopWindow) -> Result<Value, DesktopError> {
        if !Self::gnome_extension_ready() {
            return Err(DesktopError::new(
                "unsupported",
                "GNOME window focus requires the Linkrd GNOME Shell extension to be enabled",
            ));
        }
        let reply = match Self::gnome_extension_call("FocusWindowById", &["s", &window.id]) {
            Ok(reply) => reply,
            Err(by_id_error) => {
                // Older installed extensions only have FocusWindow(pid, title).
                // Keep focus working until the updated extension is loaded.
                let Some(pid) = window.pid else {
                    return Err(by_id_error);
                };
                let pid_text = pid.to_string();
                Self::gnome_extension_call("FocusWindow", &["us", &pid_text, &window.title])
                    .map_err(|legacy_error| {
                        DesktopError::new(
                            "action_failed",
                            format!(
                                "GNOME focus failed by window id ({}) and by legacy pid/title ({})",
                                by_id_error.detail, legacy_error.detail
                            ),
                        )
                    })?
            }
        };
        if reply.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(json!({
                "ok": true,
                "windowId": window.id,
                "nativeWindowId": reply.get("nativeWindowId").cloned().unwrap_or(Value::Null),
            }));
        }
        let reason = reply
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("action_failed");
        let code = if reason == "not_found" {
            "not_found"
        } else {
            "action_failed"
        };
        Err(DesktopError::new(
            code,
            format!("GNOME Shell focus extension returned {reason}"),
        ))
    }

    /* ---------------- AT-SPI snapshot ---------------- */

    fn ax_snapshot(&mut self, params: &Value) -> Result<Value, DesktopError> {
        let window_id = params
            .get("windowId")
            .and_then(Value::as_str)
            .ok_or_else(|| DesktopError::new("invalid_params", "ax.snapshot requires windowId"))?;
        let meta = self.find_window(window_id)?;
        let max_nodes = params
            .get("maxNodes")
            .and_then(Value::as_u64)
            .map(|value| (value as usize).clamp(1, HARD_MAX_NODES))
            .unwrap_or(DEFAULT_MAX_NODES);
        let max_depth = params
            .get("maxDepth")
            .and_then(Value::as_u64)
            .map(|value| (value as u32).min(HARD_MAX_DEPTH))
            .unwrap_or(DEFAULT_MAX_DEPTH);

        // A new observation makes old element ids unsafe immediately, even if
        // the new read later fails. Never leave a snapshot from before the call
        // available for an action.
        self.snapshot = None;
        let pid = meta.pid.ok_or_else(|| {
            DesktopError::new(
                "ax_unavailable",
                "the window has no owning process id; cannot read accessibility",
            )
        })?;
        let title = meta.title.clone();
        let window_id_owned = window_id.to_owned();
        let result = self.block_on(async {
            match timeout(
                SNAPSHOT_TIMEOUT,
                snapshot_async(pid, &title, max_nodes, max_depth, meta.child_index),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(DesktopError::new(
                    "timeout",
                    "accessibility snapshot exceeded its 8-second deadline",
                )),
            }
        });
        let (nodes, refs, truncated) = result?;
        let revision = self.next_revision.checked_add(1).ok_or_else(|| {
            DesktopError::new(
                "stale_target",
                "snapshot revision exhausted; restart linkrd",
            )
        })?;
        self.next_revision = revision;

        let nodes_json: Vec<Value> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| node_json(index, node))
            .collect();
        let response = json!({
            "windowId": window_id_owned,
            "snapshotRevision": revision,
            "nodes": nodes_json,
            "nodeCount": nodes.len(),
            "maxNodes": max_nodes,
            "maxDepth": max_depth,
            "truncated": truncated,
        });
        self.snapshot = Some(Snapshot {
            revision,
            window_id: window_id_owned,
            nodes,
            refs,
        });
        Ok(response)
    }

    fn ax_act(&mut self, params: &Value) -> Result<Value, DesktopError> {
        let window_id = params
            .get("windowId")
            .and_then(Value::as_str)
            .ok_or_else(|| DesktopError::new("invalid_params", "ax.act requires windowId"))?;
        let revision = params
            .get("snapshotRevision")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                DesktopError::new("invalid_params", "ax.act requires snapshotRevision")
            })?;
        let element_id = params
            .get("elementId")
            .and_then(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| value.as_u64().map(|n| n.to_string()))
            })
            .ok_or_else(|| DesktopError::new("invalid_params", "ax.act requires elementId"))?;
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| DesktopError::new("invalid_params", "ax.act requires action"))?;
        let value = params
            .get("value")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let index = element_id.parse::<usize>().map_err(|_| {
            DesktopError::new(
                "stale_target",
                format!("elementId \"{element_id}\" is not from the current snapshot"),
            )
        })?;

        let (revision_expected, window_expected, expected, object_ref) = {
            let snapshot = self.snapshot.as_ref().ok_or_else(|| {
                DesktopError::new(
                    "stale_target",
                    "there is no current accessibility snapshot; take ax.snapshot again",
                )
            })?;
            if snapshot.revision != revision || snapshot.window_id != window_id {
                return Err(DesktopError::new(
                    "stale_target",
                    "snapshotRevision/windowId do not match the current snapshot; take ax.snapshot again",
                ));
            }
            let expected = snapshot.nodes.get(index).cloned().ok_or_else(|| {
                DesktopError::new(
                    "stale_target",
                    format!("elementId {element_id} is not in the current snapshot"),
                )
            })?;
            let object_ref = snapshot.refs.get(&(index as u32)).cloned().ok_or_else(|| {
                DesktopError::new(
                    "stale_target",
                    format!("elementId {element_id} has no live accessibility reference"),
                )
            })?;
            (
                snapshot.revision,
                snapshot.window_id.clone(),
                expected,
                object_ref,
            )
        };
        let _ = revision_expected;
        let _ = window_expected;

        let action_name = action.to_owned();
        let value_owned = value.clone();
        let result = self.block_on(async {
            match timeout(
                SNAPSHOT_TIMEOUT,
                act_async(&object_ref, &expected, &action_name, value_owned.as_deref()),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(DesktopError::new(
                    "timeout",
                    "accessibility action exceeded its 8-second deadline",
                )),
            }
        })?;
        Ok(json!({
            "ok": true,
            "windowId": window_id,
            "snapshotRevision": revision,
            "elementId": index.to_string(),
            "action": result,
        }))
    }
}

impl DesktopBackend for LinuxDesktop {
    fn capabilities(&self) -> Vec<String> {
        self.capabilities_for(self.probe())
    }

    fn dispatch(&mut self, method: &str, params: Value) -> Result<Value, DesktopError> {
        match method {
            "desktop.status" => Ok(self.status()),
            "windows.list" => self.list_windows(),
            "window.focus" => self.focus_window(&params),
            "ax.snapshot" => self.ax_snapshot(&params),
            "ax.act" => self.ax_act(&params),
            other => Err(DesktopError::new(
                "unsupported_method",
                format!("unknown desktop method \"{other}\""),
            )),
        }
    }
}

/* ---------------- serialization helpers ---------------- */

fn clamp_text(text: String, max: usize) -> String {
    if text.chars().count() <= max {
        return text;
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn node_json(index: usize, node: &SnapshotNode) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("elementId".into(), json!(index.to_string()));
    object.insert("role".into(), json!(node.role));
    object.insert("name".into(), json!(node.name));
    if !node.description.is_empty() {
        object.insert("description".into(), json!(node.description));
    }
    if let Some(bounds) = node.bounds {
        object.insert(
            "bounds".into(),
            json!({
                "x": bounds.x, "y": bounds.y,
                "width": bounds.width, "height": bounds.height,
            }),
        );
    }
    object.insert("enabled".into(), json!(node.enabled));
    object.insert("focused".into(), json!(node.focused));
    object.insert("selected".into(), json!(node.selected));
    object.insert("actions".into(), json!(node.actions));
    Value::Object(object)
}

/* ---------------- AT-SPI async helpers ---------------- */

async fn object_ref_pid(dbus: &DBusProxy<'_>, object_ref: &ObjectRefOwned) -> Option<u32> {
    let name = object_ref.name_as_str()?;
    let bus = BusName::try_from(name.to_owned()).ok()?;
    dbus.get_connection_unix_process_id(bus).await.ok()
}

async fn registry_roots(
    conn: &AccessibilityConnection,
) -> Result<Vec<ObjectRefOwned>, DesktopError> {
    let root = conn.root_accessible_on_registry().await.map_err(|error| {
        DesktopError::new(
            "ax_unavailable",
            format!("could not open the AT-SPI registry: {error}"),
        )
    })?;
    root.get_children().await.map_err(|error| {
        DesktopError::new(
            "ax_unavailable",
            format!("could not list accessible applications: {error}"),
        )
    })
}

async fn app_by_pid(
    conn: &AccessibilityConnection,
    pid: u32,
) -> Result<Option<ObjectRefOwned>, DesktopError> {
    let roots = registry_roots(conn).await?;
    let dbus = DBusProxy::new(conn.connection()).await.map_err(|error| {
        DesktopError::new(
            "ax_unavailable",
            format!("could not query the accessibility bus: {error}"),
        )
    })?;
    for root in roots {
        if object_ref_pid(&dbus, &root).await == Some(pid) {
            return Ok(Some(root));
        }
        // Some toolkits expose an application root whose bus name belongs to a
        // helper process. The object's own PID is authoritative; keep looking.
    }
    Ok(None)
}

fn is_window_role(role: &str) -> bool {
    matches!(
        role.to_ascii_lowercase().as_str(),
        "window" | "frame" | "dialog" | "file chooser" | "alert"
    )
}

async fn choose_window(
    conn: &AccessibilityConnection,
    app_ref: &ObjectRefOwned,
    title: &str,
    child_index: Option<usize>,
) -> Result<ObjectRefOwned, DesktopError> {
    let app = app_ref
        .as_accessible_proxy(conn.connection())
        .await
        .map_err(|error| {
            DesktopError::new(
                "ax_unavailable",
                format!("could not open the application accessibility root: {error}"),
            )
        })?;
    let count = app.child_count().await.unwrap_or(0);
    if count <= 0 {
        // A few applications expose the window itself as their root.
        return Ok(app_ref.clone());
    }
    let mut candidates = Vec::new();
    for index in 0..count.min(MAX_CHILDREN_PER_NODE as i32) {
        let Ok(child) = app.get_child_at_index(index).await else {
            continue;
        };
        if child.is_null() {
            continue;
        }
        let Ok(proxy) = child.as_accessible_proxy(conn.connection()).await else {
            continue;
        };
        let role = proxy.get_role_name().await.unwrap_or_default();
        let name = proxy.name().await.unwrap_or_default();
        candidates.push((index as usize, child, role, name));
    }
    // GNOME window ids carry the exact AT-SPI child index observed by windows.list.
    if let Some(wanted) = child_index {
        if let Some((_, child, _, _)) = candidates.iter().find(|(index, _, _, _)| *index == wanted)
        {
            return Ok(child.clone());
        }
    }
    // Prefer the exact window title (niri and AT-SPI both report the title).
    if !title.is_empty() {
        if let Some((_, child, _, _)) = candidates.iter().find(|(_, _, _, name)| name == title) {
            return Ok(child.clone());
        }
    }
    if let Some((_, child, _, _)) = candidates
        .iter()
        .find(|(_, _, role, _)| is_window_role(role))
    {
        return Ok(child.clone());
    }
    candidates
        .into_iter()
        .next()
        .map(|(_, child, _, _)| child)
        .ok_or_else(|| {
            DesktopError::new(
                "ax_unavailable",
                "no accessible window was found for this application",
            )
        })
}

async fn atspi_windows_async(prefix: &str) -> Result<Vec<DesktopWindow>, DesktopError> {
    let conn = AccessibilityConnection::new().await.map_err(|error| {
        DesktopError::new(
            "ax_unavailable",
            format!("could not connect to AT-SPI for window enumeration: {error}"),
        )
    })?;
    let roots = registry_roots(&conn).await?;
    let dbus = DBusProxy::new(conn.connection()).await.map_err(|error| {
        DesktopError::new(
            "ax_unavailable",
            format!("could not query the accessibility bus: {error}"),
        )
    })?;
    let mut windows = Vec::new();
    for root in roots {
        let Some(pid) = object_ref_pid(&dbus, &root).await else {
            continue;
        };
        let Ok(app) = root.as_accessible_proxy(conn.connection()).await else {
            continue;
        };
        let app_id = app.name().await.unwrap_or_default();
        // The Shell's own hidden composition window is not a user window.
        if app_id.eq_ignore_ascii_case("gnome-shell") {
            continue;
        }
        let count = app.child_count().await.unwrap_or(0);
        if count <= 0 {
            continue;
        }
        for index in 0..count.min(MAX_CHILDREN_PER_NODE as i32) {
            let Ok(child) = app.get_child_at_index(index).await else {
                continue;
            };
            if child.is_null() {
                continue;
            }
            let Ok(proxy) = child.as_accessible_proxy(conn.connection()).await else {
                continue;
            };
            let role = proxy.get_role_name().await.unwrap_or_default();
            if !is_window_role(&role) {
                continue;
            }
            let state = proxy.get_state().await.ok();
            let focused = state
                .as_ref()
                .is_some_and(|set| set.contains(State::Active) || set.contains(State::Focused));
            windows.push(DesktopWindow {
                id: format!("{prefix}:{pid}:{index}"),
                title: proxy.name().await.unwrap_or_default(),
                app_id: app_id.clone(),
                pid: Some(pid),
                workspace_id: None,
                focused,
                child_index: Some(index as usize),
            });
        }
    }
    Ok(windows)
}

async fn atspi_focus_async(
    pid: u32,
    title: &str,
    child_index: Option<usize>,
) -> Result<bool, DesktopError> {
    let conn = AccessibilityConnection::new().await.map_err(|error| {
        DesktopError::new(
            "ax_unavailable",
            format!("could not connect to AT-SPI: {error}"),
        )
    })?;
    let Some(app_ref) = app_by_pid(&conn, pid).await? else {
        return Err(DesktopError::new(
            "not_found",
            format!("process {pid} no longer exposes an AT-SPI application"),
        ));
    };
    let window_ref = choose_window(&conn, &app_ref, title, child_index).await?;
    let proxy = window_ref
        .as_accessible_proxy(conn.connection())
        .await
        .map_err(|error| {
            DesktopError::new(
                "ax_unavailable",
                format!("could not open AT-SPI window: {error}"),
            )
        })?;
    let component = proxy
        .proxies()
        .await
        .map_err(|error| {
            DesktopError::new(
                "ax_unavailable",
                format!("could not open AT-SPI component: {error}"),
            )
        })?
        .component()
        .await
        .map_err(|error| {
            DesktopError::new(
                "ax_unavailable",
                format!("window has no AT-SPI component: {error}"),
            )
        })?;
    component.grab_focus().await.map_err(|error| {
        DesktopError::new("action_failed", format!("AT-SPI GrabFocus failed: {error}"))
    })
}

async fn read_bounds(proxy: &AccessibleProxy<'_>) -> Option<Bounds> {
    let proxies = proxy.proxies().await.ok()?;
    let component = proxies.component().await.ok()?;
    let (x, y, width, height) = component.get_extents(CoordType::Screen).await.ok()?;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(Bounds {
        x,
        y,
        width,
        height,
    })
}

async fn read_actions(proxy: &AccessibleProxy<'_>) -> Vec<String> {
    let Ok(proxies) = proxy.proxies().await else {
        return Vec::new();
    };
    let Ok(action) = proxies.action().await else {
        return Vec::new();
    };
    // Use NActions + GetName, which works for apps whose GetActions is flaky
    // (notably WebKit). The generated proxy's get_actions() is the fallback.
    let count = action
        .inner()
        .get_property::<i32>("NActions")
        .await
        .unwrap_or(0);
    let mut names = Vec::new();
    if count > 0 {
        for index in 0..count.min(32) {
            if let Ok(name) = action.get_name(index).await {
                if !name.is_empty() {
                    names.push(clamp_text(name, MAX_ACTION_NAME_CHARS));
                }
            }
        }
        return names;
    }
    if let Ok(actions) = action.get_actions().await {
        for action in actions.into_iter().take(32) {
            names.push(clamp_text(action.name, MAX_ACTION_NAME_CHARS));
        }
    }
    names
}

async fn read_node(proxy: &AccessibleProxy<'_>) -> SnapshotNode {
    let role = proxy
        .get_role_name()
        .await
        .unwrap_or_else(|_| "unknown".to_owned());
    let name = clamp_text(proxy.name().await.unwrap_or_default(), MAX_NAME_CHARS);
    let description = clamp_text(
        proxy.description().await.unwrap_or_default(),
        MAX_NAME_CHARS,
    );
    let state = proxy.get_state().await.ok();
    let enabled = state
        .as_ref()
        .map(|set| set.contains(State::Enabled))
        .unwrap_or(false);
    let focused = state
        .as_ref()
        .map(|set| set.contains(State::Focused))
        .unwrap_or(false);
    let selected = state
        .as_ref()
        .map(|set| set.contains(State::Selected))
        .unwrap_or(false);
    let bounds = read_bounds(proxy).await;
    let actions = read_actions(proxy).await;
    SnapshotNode {
        role,
        name,
        description,
        bounds,
        enabled,
        focused,
        selected,
        actions,
    }
}

async fn snapshot_async(
    pid: u32,
    title: &str,
    max_nodes: usize,
    max_depth: u32,
    child_index: Option<usize>,
) -> Result<(Vec<SnapshotNode>, HashMap<u32, ObjectRefOwned>, bool), DesktopError> {
    let conn = AccessibilityConnection::new().await.map_err(|error| {
        DesktopError::new(
            "ax_unavailable",
            format!("could not connect to AT-SPI ({error}); enable toolkit accessibility in the desktop session"),
        )
    })?;
    let Some(app_ref) = app_by_pid(&conn, pid).await? else {
        return Err(DesktopError::new(
            "ax_unavailable",
            format!(
                "process {pid} is not exposing an AT-SPI accessibility application; enable toolkit accessibility and restart the app"
            ),
        ));
    };
    let window_ref = choose_window(&conn, &app_ref, title, child_index).await?;

    let mut nodes = Vec::new();
    let mut refs = HashMap::new();
    let mut queue = VecDeque::from([(window_ref, 0usize, 0u32)]);
    let mut truncated = false;
    while let Some((object_ref, index, depth)) = queue.pop_front() {
        if nodes.len() >= max_nodes {
            truncated = true;
            break;
        }
        let proxy = match object_ref.as_accessible_proxy(conn.connection()).await {
            Ok(proxy) => proxy,
            Err(_) => continue,
        };
        let node = read_node(&proxy).await;
        nodes.push(node);
        refs.insert(index as u32, object_ref.clone());
        if depth >= max_depth {
            if queue.len() > 0 {
                truncated = true;
            }
            continue;
        }
        let child_count = proxy.child_count().await.unwrap_or(0);
        if child_count <= 0 {
            continue;
        }
        let take = child_count.min(MAX_CHILDREN_PER_NODE as i32);
        if child_count > take {
            truncated = true;
        }
        for child_index in 0..take {
            if nodes.len() + queue.len() >= max_nodes {
                truncated = true;
                break;
            }
            let Ok(child) = proxy.get_child_at_index(child_index).await else {
                continue;
            };
            if child.is_null() {
                continue;
            }
            let next_index = nodes.len() + queue.len();
            queue.push_back((child, next_index, depth + 1));
        }
    }
    Ok((nodes, refs, truncated))
}

fn same_bounds(left: Option<Bounds>, right: Option<Bounds>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            (left.x - right.x).abs() <= 4
                && (left.y - right.y).abs() <= 4
                && (left.width - right.width).abs() <= 4
                && (left.height - right.height).abs() <= 4
        }
        _ => false,
    }
}

async fn act_async(
    object_ref: &ObjectRefOwned,
    expected: &SnapshotNode,
    requested_action: &str,
    value: Option<&str>,
) -> Result<String, DesktopError> {
    let conn = AccessibilityConnection::new().await.map_err(|error| {
        DesktopError::new(
            "ax_unavailable",
            format!("could not connect to AT-SPI: {error}"),
        )
    })?;
    let proxy = object_ref
        .as_accessible_proxy(conn.connection())
        .await
        .map_err(|error| {
            DesktopError::new(
                "stale_target",
                format!("the accessibility element is gone: {error}"),
            )
        })?;
    // Revalidate the element before acting: a snapshot is an observation, not
    // a durable element handle. Role/name/bounds changes mean re-snapshot.
    let role = proxy.get_role_name().await.unwrap_or_default();
    let name = clamp_text(proxy.name().await.unwrap_or_default(), MAX_NAME_CHARS);
    let bounds = read_bounds(&proxy).await;
    if role != expected.role || name != expected.name || !same_bounds(bounds, expected.bounds) {
        return Err(DesktopError::new(
            "stale_target",
            "the element changed since ax.snapshot; take a new snapshot before acting",
        ));
    }

    let lower = requested_action.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "set_value" | "set-value" | "set_text" | "set-text"
    ) {
        let Some(value) = value else {
            return Err(DesktopError::new(
                "invalid_params",
                "set_value requires a string value",
            ));
        };
        if role.to_ascii_lowercase().contains("password") {
            return Err(DesktopError::new(
                "unsupported_action",
                "setting a password field is intentionally not supported by this first version",
            ));
        }
        let proxies = proxy.proxies().await.map_err(|error| {
            DesktopError::new(
                "unsupported_action",
                format!("could not inspect element interfaces: {error}"),
            )
        })?;
        if let Ok(numeric) = value.parse::<f64>() {
            if let Ok(value_proxy) = proxies.value().await {
                value_proxy
                    .set_current_value(numeric)
                    .await
                    .map_err(|error| {
                        DesktopError::new(
                            "action_failed",
                            format!("AT-SPI value write failed: {error}"),
                        )
                    })?;
                return Ok("set_value".to_owned());
            }
        }
        let editable = proxies.editable_text().await.map_err(|_| {
            DesktopError::new(
                "unsupported_action",
                "element does not expose EditableText or numeric Value",
            )
        })?;
        let accepted = editable.set_text_contents(value).await.map_err(|error| {
            DesktopError::new(
                "action_failed",
                format!("AT-SPI editable text write failed: {error}"),
            )
        })?;
        if !accepted {
            return Err(DesktopError::new(
                "action_failed",
                "AT-SPI rejected the new text contents",
            ));
        }
        return Ok("set_value".to_owned());
    }

    let proxies = proxy.proxies().await.map_err(|error| {
        DesktopError::new(
            "unsupported_action",
            format!("could not inspect element interfaces: {error}"),
        )
    })?;
    let action_proxy = proxies.action().await.map_err(|_| {
        DesktopError::new(
            "unsupported_action",
            "element does not expose an AT-SPI action",
        )
    })?;
    let mut actions = Vec::new();
    let count = action_proxy
        .inner()
        .get_property::<i32>("NActions")
        .await
        .unwrap_or(0);
    for index in 0..count.min(32) {
        if let Ok(name) = action_proxy.get_name(index).await {
            actions.push(name);
        }
    }
    if actions.is_empty() {
        return Err(DesktopError::new(
            "unsupported_action",
            "element has no actionable controls",
        ));
    }
    let selected = if let Ok(index) = requested_action.parse::<usize>() {
        if index < actions.len() {
            Some(index)
        } else {
            None
        }
    } else if let Some((index, _)) = actions
        .iter()
        .enumerate()
        .find(|(_, name)| name.eq_ignore_ascii_case(requested_action))
    {
        Some(index)
    } else if matches!(lower.as_str(), "press" | "click" | "activate" | "invoke") {
        actions
            .iter()
            .enumerate()
            .find(|(_, name)| {
                let name = name.to_ascii_lowercase();
                matches!(
                    name.as_str(),
                    "press" | "click" | "activate" | "invoke" | "do default"
                ) || name.contains("press")
                    || name.contains("click")
                    || name.contains("activate")
            })
            .map(|(index, _)| index)
            .or(Some(0))
    } else {
        None
    };
    let Some(index) = selected else {
        return Err(DesktopError::new(
            "unsupported_action",
            format!(
                "no action named \"{requested_action}\" is available here; available actions: {}",
                actions.join(", ")
            ),
        ));
    };
    let action_name = actions[index].clone();
    let ok = action_proxy
        .do_action(index as i32)
        .await
        .map_err(|error| {
            DesktopError::new("action_failed", format!("AT-SPI action failed: {error}"))
        })?;
    if !ok {
        return Err(DesktopError::new(
            "action_failed",
            "AT-SPI reported that the action did not run",
        ));
    }
    Ok(action_name)
}

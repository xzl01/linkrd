//! Linux desktop backend: niri window list/focus via the niri IPC CLI and
//! AT-SPI accessibility for window controls and actions.
//!
//! This first backend deliberately targets the niri session used by the
//! reference machine. AT-SPI works across toolkits; `windows.list` and
//! `window.focus` use niri's documented `niri msg` interface. If niri is not
//! reachable, only the AT-SPI methods can be advertised; callers get explicit
//! `unsupported`/`niri_unavailable` errors rather than a guessed window list.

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

struct NiriWindow {
    id: u64,
    title: String,
    app_id: String,
    pid: Option<u32>,
    workspace_id: Option<u64>,
    focused: bool,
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

    fn probe(&self) -> (bool, bool) {
        let niri = self.niri_windows().is_ok();
        let atspi = self.block_on(async {
            matches!(
                timeout(STATUS_TIMEOUT, AccessibilityConnection::new()).await,
                Ok(Ok(_))
            )
        });
        (niri, atspi)
    }

    fn capabilities_for(&self, niri: bool, atspi: bool) -> Vec<String> {
        let mut caps = Vec::new();
        if niri {
            caps.push(WINDOWS_LIST_V1.to_owned());
            caps.push(WINDOW_FOCUS_V1.to_owned());
        }
        if niri && atspi {
            caps.push(AX_READ_V1.to_owned());
            caps.push(AX_ACT_V1.to_owned());
        }
        caps
    }

    fn status(&self) -> Value {
        let (niri, atspi) = self.probe();
        let caps = self.capabilities_for(niri, atspi);
        let mut notes = Vec::new();
        if !niri {
            notes.push("niri window list/focus unavailable (NIRI_SOCKET and niri msg required)");
        }
        if !atspi {
            notes.push("AT-SPI accessibility bus unavailable; enable toolkit accessibility in the desktop session");
        }
        status_value(
            caps,
            "linux-niri-atspi",
            json!({
                "desktop": if niri { NIRI_CAP } else { "unknown" },
                "accessibility": atspi,
                "windows": niri,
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

    fn niri_windows(&self) -> Result<Vec<NiriWindow>, DesktopError> {
        let value = self.niri_json(&["msg", "--json", "windows"])?;
        let entries = value.as_array().ok_or_else(|| {
            DesktopError::new("niri_unavailable", "niri windows response was not an array")
        })?;
        let mut windows = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(id) = entry.get("id").and_then(Value::as_u64) else {
                continue;
            };
            windows.push(NiriWindow {
                id,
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

    fn find_window(&self, window_id: &str) -> Result<NiriWindow, DesktopError> {
        let id = Self::parse_window_id(window_id)?;
        self.niri_windows()?
            .into_iter()
            .find(|window| window.id == id)
            .ok_or_else(|| DesktopError::new("not_found", format!("window {id} is no longer open")))
    }

    fn list_windows(&self) -> Result<Value, DesktopError> {
        let (niri, atspi) = self.probe();
        let caps = self.capabilities_for(niri, atspi);
        let windows = self.niri_windows()?;
        let out: Vec<Value> = windows
            .into_iter()
            .map(|window| {
                json!({
                    "windowId": format!("niri:{}", window.id),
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
        Ok(json!({ "windows": out, "desktop": NIRI_CAP, "capabilities": caps }))
    }

    fn focus_window(&self, params: &Value) -> Result<Value, DesktopError> {
        let window_id = params
            .get("windowId")
            .and_then(Value::as_str)
            .ok_or_else(|| DesktopError::new("invalid_params", "window.focus requires windowId"))?;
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
                snapshot_async(pid, &title, max_nodes, max_depth),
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
        let (niri, atspi) = self.probe();
        self.capabilities_for(niri, atspi)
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
        candidates.push((child, role, name));
    }
    // Prefer the exact window title (niri and AT-SPI both report the title).
    if !title.is_empty() {
        if let Some((child, _, _)) = candidates.iter().find(|(_, _, name)| name == title) {
            return Ok(child.clone());
        }
    }
    if let Some((child, _, _)) = candidates.iter().find(|(_, role, _)| is_window_role(role)) {
        return Ok(child.clone());
    }
    candidates
        .into_iter()
        .next()
        .map(|(child, _, _)| child)
        .ok_or_else(|| {
            DesktopError::new(
                "ax_unavailable",
                "no accessible window was found for this application",
            )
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
    let window_ref = choose_window(&conn, &app_ref, title).await?;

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

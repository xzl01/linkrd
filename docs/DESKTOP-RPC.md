# Linkrd desktop RPC (preview)

Linkrd has a small desktop RPC layer alongside the clipboard protocol. It lets
the Linkr side ask the controlled computer for windows and accessibility
controls, then act on a specific control without guessing screen coordinates.
The firmware only relays; this repository owns the desktop work.

## Status in this branch

- Linux backend: **niri window list/focus**, **GNOME Shell extension window
  list/focus**, and **AT-SPI accessibility**. KDE Plasma and other accessible
  Linux desktops use the generic AT-SPI application registry for window list,
  focus, and AX read/act. On GNOME the extension is the primary window backend
  and AT-SPI remains the AX provider. The extension source is in
  `contrib/gnome-shell/linkrd@linkr.local`.
- Windows backend: **Win32 window list/focus** and **Windows UI Automation** for
  AX read/act.
- Other platforms compile and answer `unsupported` and keep clipboard working.
- A debug CLI runs the backend directly and bypasses serial/firmware:

```sh
# Run inside the desktop session. Linux needs the session D-Bus and AT-SPI
# environment. niri additionally needs NIRI_SOCKET when Linkrd is started outside
# the compositor session.
linkrd desktop status
linkrd desktop windows
linkrd desktop snapshot --window-id niri:9 --max-nodes 200 --max-depth 16
linkrd desktop act --window-id niri:9 --revision 1 --element-id 39 --action click
linkrd desktop act-by-name --window-id niri:9 --name 7 --role button
linkrd desktop focus --window-id niri:4
```

Output is JSON. `act-by-name` takes a snapshot, finds a node by accessible
name/role and acts in one process; use it to verify the whole AX path without a
firmware change. `act` uses a snapshot revision from the same process, so it is
mainly useful with an in-process/RPC caller.

## Protocol additions

`protocol_major` stays **1**. `Hello` keeps its existing fields and adds:

| field | meaning |
|---|---|
| `agent_version` | Linkrd crate version |
| `platform` | `std::env::consts::OS` |

`Hello.capabilities` keeps `clipboard.watch.text.v1` and
`clipboard.write.text.v1`, and adds:

- `linkrd.rpc.v1` — this Linkrd implements desktop RPC and wants the peer to relay it
- `windows.list.v1`
- `window.focus.v1`
- `ax.read.v1`
- `ax.act.v1`

The method capabilities are **effective**: for example `ax.read.v1` is only
advertised when the accessibility bus is reachable. A peer (firmware) that
relays RPC must include `linkrd.rpc.v1` in its own `Hello`; without it Linkrd
answers `unsupported` and does not call the backend.

Two payloads are added to the `Envelope.Payload` oneof:

```
RpcRequest  tag 10100 { 1 request_id string, 2 method string,
                        3 params bytes, 4 timeout_ms uint32 }
RpcReply    tag 10110 { 1 request_id string, 2 ok bool, 3 result bytes,
                        4 error_code string, 5 error_detail string }
```

`params` is a UTF-8 JSON object (empty bytes means `{}`); `result` is a UTF-8
JSON value. A failed call has `ok=false`, empty `result`, and a stable
`error_code` plus a sentence in `error_detail`:

`unsupported`, `unsupported_method`, `invalid_params`, `not_found`,
`ax_unavailable`, `stale_target`, `unsupported_action`, `action_failed`,
`timeout`, `niri_unavailable`, `windows_unavailable`.

Requests have no `reply_to`; replies carry `reply_to` pointing at the request
message, as normal for this protocol. A request with a duplicate/reused
message id is rejected like any other replay. The current session handles one
request at a time; a snapshot can take up to its 8-second budget.

## Methods

### `desktop.status` — `{}`

Reports effective capabilities and environment. Does not require niri or
AT-SPI to answer. Example:

```json
{"agent":"linkrd","version":"0.1.0","platform":"linux",
 "backend":"linux-niri-atspi","desktop":"niri",
 "accessibility":true,"windows":true,
 "capabilities":["windows.list.v1","window.focus.v1","ax.read.v1","ax.act.v1"]}
```

### `windows.list` — `{ "includeMinimized"?: bool }`

On niri this uses the niri IPC `niri msg --json windows`. On GNOME it asks
the Linkrd Shell extension for normal windows and falls back to top-level
AT-SPI frames when the extension is unavailable. KDE Plasma and other Linux
desktops use AT-SPI frames directly. Windows uses `EnumWindows` and reports
visible titled top-level windows. `includeMinimized` is accepted but the
backends return their currently exposed windows. `windowId` is opaque and must
be passed back unchanged. Current forms are `niri:9`, `gnome:<nativeId>`,
`kde:<pid>:<childIndex>`, `linux:<pid>:<childIndex>`, or `windows:0x<HWND>`.
`focused` comes from the native backend or AT-SPI state. Applications that do
not expose an accessibility window frame are omitted from the Linux fallback.

### `ax.snapshot` — `{ "windowId": "niri:9", "maxNodes"?: 200, "maxDepth"?: 16 }`

On Linux, finds the accessibility application by the window PID, selects the
window by title or its AT-SPI child index, and walks the tree breadth-first. On
Windows, starts from the HWND UI Automation element and walks the Control View.
The root node is `elementId "0"`; ids are only valid for this snapshot. Limits
are `maxNodes` 1–400 and `maxDepth` 0–24. The result has `truncated: true`
when a limit or a per-node child cap was hit. Linux bounds come from AT-SPI
`Component.GetExtents`, while Windows bounds come from UIA.

A node is:

```json
{"elementId":"39","role":"button","name":"7","bounds":{"x":0,"y":0,"width":132,"height":44},
 "enabled":true,"focused":false,"selected":false,"actions":["click"]}
```

Values and text content are deliberately not returned. Indices are assigned
when nodes are read, so a depth/node limit can change later ids; always use the
id from the same snapshot revision. `snapshotRevision` increments per successful
snapshot; taking a new snapshot invalidates all older ids even if the new read
then fails.

### `ax.act` — `{ "windowId", "snapshotRevision", "elementId", "action", "value"? }`

Before acting, Linkrd checks the snapshot revision and re-reads the target's
role, name, and bounds within 4 px. Any change returns `stale_target`. Linux
uses AT-SPI actions. Windows uses UIA Invoke, Toggle, SelectionItem, Value, and
focus patterns. `press`, `click`, and `activate` are convenience aliases for
invoke. `action: "set_value"` and `set_text` refuse password fields. Actions
are never retried automatically.

### `window.focus` — `{ "windowId": "niri:4" }`

Uses `niri msg action focus-window --id N` on niri. On GNOME it calls
`org.linkrd.GnomeBridge.FocusWindowById(windowId)`. KDE and other AT-SPI Linux
desktops use `Component.GrabFocus`. Windows restores the HWND, calls
`SetForegroundWindow`, and asks UIA to focus the element. Window IDs are opaque
and remain valid only while the native window is open.

## Platform prerequisites and known limits

- Linux needs a session D-Bus and AT-SPI registry. Set
  `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` when Linkrd is launched
  outside the desktop session. niri also needs `NIRI_SOCKET`. KDE Plasma uses
  the generic AT-SPI provider and does not need a KDE-specific plugin.
- GNOME window listing and focus use the extension from
  `contrib/gnome-shell/linkrd@linkr.local`. AT-SPI is still required for AX
  snapshots and actions. If the extension is absent, top-level AT-SPI frames
  provide a listing and `window.focus` is unavailable through the extension.
- AT-SPI registration is opt-in for many Linux applications. Firefox and
  Alacritty may need toolkit accessibility enabled and an application restart.
  Applications without an accessible window frame are omitted from the generic
  Linux list.
- Windows UI Automation depends on the current interactive user session.
  Elevated or secure-desktop windows can reject focus or expose a restricted
  tree. Linkrd never reads password values and does not elevate itself.
- `windows.list` and `window.focus` are capability-gated. A missing native
  provider returns an explicit error and does not make Linkrd advertise a
  guessed window list.
- No terminal, file, browser API, or screen capture is included in this preview.

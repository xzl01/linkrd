# Linkrd desktop RPC (preview, Linux first)

Linkrd has a small desktop RPC layer alongside the clipboard protocol. It lets
the Linkr side ask the controlled computer for windows and accessibility
controls, then act on a specific control without guessing screen coordinates.
The firmware only relays; this repository owns the desktop work.

## Status in this branch

- Linux backend: **niri window list/focus** and **AT-SPI accessibility**.
- Other platforms compile and answer `unsupported`; they do not advertise
  desktop capabilities.
- A debug CLI runs the backend directly and bypasses serial/firmware:

```sh
# Run inside the desktop session (or SSH with XDG_RUNTIME_DIR,
# DBUS_SESSION_BUS_ADDRESS,WAYLAND_DISPLAY and NIRI_SOCKET set).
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
`timeout`, `niri_unavailable`.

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

Currently uses the niri IPC `niri msg --json windows`; `includeMinimized` is
accepted but niri's list contains the current windows. `windowId` is an opaque
string (`niri:9`); callers must not parse it beyond passing it back.
`bounds` is `null` in this first version. `focused` is niri's focus flag.

### `ax.snapshot` — `{ "windowId": "niri:9", "maxNodes"?: 200, "maxDepth"?: 16 }`

Finds the accessibility application by the window's PID, selects the window by
title, and walks the tree breadth-first. The root node is `elementId "0"`; ids
are only valid for this snapshot. Limits: `maxNodes` 1–400, `maxDepth` 0–24;
the result has `truncated: true` when a limit or a per-node child cap was hit.
Root/child bounds come from AT-SPI `Component.GetExtents` (niri currently
reports zero x/y for controls, so do not use them for coordinate clicking yet).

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

Before acting, Linkrd reopens the element and checks role, name and bounds
within 4 px; any change returns `stale_target`. Action names come from the
snapshot's `actions` list (`click`, `Press`, …); `press` / `click` / `activate`
are convenience aliases when such an action exists. `action: "set_value"` (alias
`set_text`) writes via numeric Value or EditableText; password fields are
refused. A successful result reports the chosen AT-SPI action name. Actions are
never retried automatically.

### `window.focus` — `{ "windowId": "niri:4" }`

Uses `niri msg action focus-window --id N`. Only niri is supported in this
preview.

## Linux prerequisites and known limits

- The backend targets **niri** through `niri msg`, and AT-SPI through the
  session accessibility bus. Set `NIRI_SOCKET` when launching Linkrd outside a
  session; `XDG_RUNTIME_DIR`/`DBUS_SESSION_BUS_ADDRESS` are needed for AT-SPI.
- AT-SPI registration is opt-in for many apps. On the reference niri session,
  Firefox and Alacritty did not expose an application root until toolkit
  accessibility is enabled and the app is restarted. `gnome-calculator` was
  used to validate the tree and actions (`click` on button `7`).
- `windows.list`/`window.focus` use niri and therefore return
  `niri_unavailable` elsewhere. The AT-SPI methods need both niri (for the
  window-to-PID mapping) and AT-SPI; other desktops are not supported yet.
- Bounds on niri are currently not reliable for coordinate fallback; actions go
  through the accessibility Action interface instead.
- No terminal/file/browser API, no screen capture, and no password field reading
  are included in this first preview.

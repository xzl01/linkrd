# Linkrd desktop RPC — firmware requirements

Status: **request for firmware changes** (Linkrd side implemented in this
branch and verified on dev233 Linux/niri with AT-SPI).

## 1. What is new on Linkrd

`docs/DESKTOP-RPC.md` is the full method reference. The short version:

- Linkrd `protocol_major` remains **1**; existing clipboard messages
  (`ClipboardSetRequest`, `ClipboardSetResponse`, `ClipboardChanged`) are
  unchanged. Do **not** change or reuse control-WS fields 42–45.
- `Hello` has two additive fields: `4 agent_version string`,
  `5 platform string`. Keep existing fields 1–3.
- `Hello.capabilities` adds `linkrd.rpc.v1` plus effective method
  capabilities: `windows.list.v1`, `window.focus.v1`, `ax.read.v1`,
  `ax.act.v1`.
- New payloads in the Linkrd protocol `Envelope`:
  - `RpcRequest` tag **10100**: `1 request_id`, `2 method`, `3 params bytes`
    (JSON object), `4 timeout_ms`.
  - `RpcReply` tag **10110**: `1 request_id`, `2 ok`, `3 result bytes` (JSON),
    `4 error_code`, `5 error_detail`.
- The repository stores only generated Rust (`src/protocol/linkrd.protocol.v1.rs`); the
  authoritative `.proto` definition is outside this tree. Update that source with the same
  fields/tags (10000/10010/10020/10030/10100/10110; Hello 4/5) before merging so the generated code
  can be reproduced.
- Linkrd only serves RPC when the peer's `Hello` advertises
  `linkrd.rpc.v1`; otherwise it replies with `error_code: "unsupported"`.
  It also still requires the existing `clipboard.watch.text.v1`.
- Desktop RPC is Linux/niri+AT-SPI in this first version. Linkrd advertises
  only capabilities whose backend is actually reachable.

## 2. Firmware must do (Linkrd-facing protocol)

1. **Accept the additive Hello fields** and keep the clipboard capabilities.
   Parse `agent_version` / `platform` if useful for status.
2. **Advertise `linkrd.rpc.v1` in the firmware Hello sent to Linkrd** when the
   bridge/WS relay is implemented. Without it Linkrd will not execute RPC.
   Existing clipboard caps stay as today; `clipboard.watch.text.v1` remains
   required.
3. **Relay the new payloads both ways**:
   - Browser/agent WS request → Linkrd `RpcRequest` on the ACM session.
   - Linkrd `RpcReply` → the originating browser/agent WS.
   Forward `request_id`, `method`, `params`, `timeout_ms` unchanged. The method
   and JSON payload are **opaque to firmware**; do not parse AX contents, build
   trees, or special-case method names (beyond an optional allowlist/prefix
   check).
4. **Do not route RPC through clipboard fields 42–45**, and do not change
   clipboard revision/session/echo semantics. The RPC channel is independent.
5. **Version/capability handling**: keep old Linkrd working (clipboard only)
   and old firmware working (no RPC). If Linkrd disconnects/reconnects, refresh
   its capabilities; do not assume a previous session's caps apply.

## 3. WebSocket-facing additions (proposed fields)

Current control `/ws` fields 42–45 are the clipboard channel. Add **unused**
oneof tags; the numbers below are a proposal for the protocol owner to assign
(do not reuse 42–45):

```
46 LinkrdStatusReq   (empty)
47 LinkrdStatusReply
48 LinkrdRpcReq
49 LinkrdRpcReply
```

Suggested bodies:

```
LinkrdStatusReply {
  1 enabled bool              // Linkrd feature enabled
  2 connected bool            // Linkrd ACM session + Hello complete
  3 version string            // agent_version from Linkrd Hello
  4 platform string           // platform from Linkrd Hello
  5 capabilities repeated string // Linkrd method caps only when RPC ready
  6 max_request_bytes uint32
  7 max_response_bytes uint32
  8 last_error string
}

LinkrdRpcReq {
  1 request_id string
  2 method string
  3 params bytes               // UTF-8 JSON object, may be empty
  4 timeout_ms uint32
}

LinkrdRpcReply {
  1 request_id string
  2 ok bool
  3 result bytes               // UTF-8 JSON on success
  4 error_code string
  5 error_detail string
}
```

- Add the token to every new `WsMessage` exactly like the other messages.
- `LinkrdStatusReq/Reply` is how the harness learns version, effective caps,
  and limits before calling anything. `capabilities` must come from Linkrd's
  Hello; do not advertise `ax.*` if Linkrd did not.
- `LinkrdRpcReq.params` and `LinkrdRpcReply.result` are JSON bytes, not
  protobuf. Preserve them byte-for-byte; do not pre-validate JSON in firmware.
- At minimum support **512 KiB** `LinkrdRpcReply.result` (Linkrd's own frame
  limit is 2 MiB). If that is too large for the device/WS, add explicit chunk
  fields (e.g. 50 `LinkrdRpcChunk {request_id, seq, total, data}`); never
  silently truncate. Advertise the real limit in status. Harness limits
  `maxNodes`/`maxDepth` as a second defence.
- If the WS library needs a separate max message size, set it explicitly and
  report the rejection as `too_large`/an error, not a closed socket.

## 4. Auth, ownership and cleanup

1. The new RPC fields use the **same per-message token authentication** as the
   existing control WS. Never expose a raw Linkrd serial bridge to an
   unauthenticated WS client.
2. Only the **current control owner/lease** may send `LinkrdRpcReq` (read-only
   status may be visible to authenticated viewers). A non-owner gets an error;
   do not broadcast replies.
3. Keep a pending table keyed by `request_id` + owning WS connection. Route each
   reply only to its owner. Enforce a small in-flight limit (proposed 4 per
   connection, 8 total) and return `busy`/`too_large` when exceeded.
4. On WS disconnect, control-lease release, explicit stop, idle release, or
   Linkrd disconnect: **cancel/drop all pending entries**, send no late replies
   to a new owner, and reject late Linkrd replies. Do not automatically retry a
   request — `ax.act` can have side effects.
5. If a request was already handed to Linkrd before a stop, firmware cannot
   undo the action; report/close the pending entry and let Linkrd finish or
   time it out. This must be stated in the UI/audit rather than retried.
6. One Linkrd session / one ACM stream: serialize or carefully interleave
   clipboard messages, heartbeats and RPC. Do not let an RPC snapshot block the
   clipboard watcher, HID input, or video path. Linkrd's snapshot budget is
   up to 8 s; firmware should allow at least ~10 s for a request and keep
   heartbeat/Pong independent.
7. Do not log AX text, window titles, JSON params/results or secrets. A
   metadata log (method name, size, duration, error code) is enough.

## 5. Compatibility and minimum versions

- Capability negotiation is `linkrd.rpc.v1` plus the method caps; do not gate
  only on a version number. Old firmware without new Hello caps must still
  work for clipboard; harness falls back to capture + HID.
- Old Linkrd with new firmware: status says connected but no desktop caps;
  RPC/method requests get `unsupported`/no capabilities. Do not claim desktop
  support from firmware version alone.
- Suggested acceptance matrix:

| Linkrd | Firmware | Expected |
|---|---|---|
| old (clipboard only) | old | clipboard unchanged |
| new | old | clipboard unchanged; no RPC fields; harness uses HID fallback |
| old | new | Linkrd Hello has no `linkrd.rpc.v1`; firmware status reports no desktop caps; no RPC is sent |
| new | new | status exposes caps; `windows.list`, `ax.snapshot`, `ax.act` round-trip; cleanup on disconnect |

## 6. End-to-end acceptance examples

Using a connected Linkrd (dev233 Linux/niri/AT-SPI) and the new firmware:

1. `LinkrdStatus` → `connected: true`, `capabilities` contains
   `windows.list.v1`, `window.focus.v1`, `ax.read.v1`, `ax.act.v1`.
2. `LinkrdRpcReq {requestId:"1", method:"windows.list", params:"{}"}` →
   `ok:true`, `result.windows[]` includes the open windows with niri ids.
3. `LinkrdRpcReq {method:"ax.snapshot", params:"{\"windowId\":\"niri:9\"}"}` →
   `snapshotRevision` and nodes with element ids/roles/names/actions.
4. `LinkrdRpcReq {method:"ax.act", params:"{\"windowId\":\"niri:9\",\"snapshotRevision\":1,\"elementId\":\"39\",\"action\":\"click\"}"}`
   → `ok:true` (on the reference calculator, button `7`); result includes
   `action:"click"`.
5. Repeat step 4 with an old revision or a closed window → `stale_target` /
   `not_found`, **not** an action.
6. Disconnect the WS while a request is pending, reconnect as a different
   owner, and send a new request: no reply from the old request may arrive at
   the new owner; pending state must be empty.
7. Send a request with an invalid token and with an unauthenticated WS: both
   refused.
8. While an RPC is delaying, HID input and MJPEG/H.264 video continue to work;
   clipboard changes are still observed.

## 7. Firmware test obligations

- Protocol unit tests with a fake Linkrd: new payload encode/decode, Hello
  capability handling, request-id correlation, owner routing, cleanup,
  size/chunk limits, old/new compatibility.
- A fake-Linkrd harness that can delay replies, drop replies, disconnect
  mid-request and return oversized results.
- Real-device smoke with the Linkrd branch build on dev233:
  `linkrd desktop status` first (no firmware), then the WS steps above after
  firmware changes.
- Existing clipboard tests and 42–45 compatibility must stay green.

## 8. Explicit non-goals for this request

- No AX/tree parsing in firmware; no accessibility implementation on the device.
- No change to video capture/HID/clipboard messages or hardware.
- No physical approval button/secure-element work here.
- No Windows/macOS desktop backend in this first Linkrd preview; protocol is
  OS-neutral so those can be added later without another firmware protocol
  change (extra method caps are additive).

## 9. Linkrd reference and bypass-firmware test path

Linkrd already implements the desktop side in `feat/desktop-rpc` (Linux backend
in `src/desktop/linux.rs`, protocol in `src/protocol*`, debug CLI in `src/main.rs`):

```sh
cargo build
# in the desktop session:
./target/debug/linkrd desktop status
./target/debug/linkrd desktop windows
./target/debug/linkrd desktop snapshot --window-id niri:9
./target/debug/linkrd desktop act-by-name --window-id niri:9 --name 7 --role button
```

`cargo test` covers the RPC session (5 new tests) and existing clipboard tests;
the debug CLI was exercised against the dev233 niri session with
gnome-calculator.

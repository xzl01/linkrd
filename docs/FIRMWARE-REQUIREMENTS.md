# Linkrd desktop RPC — firmware requirements

Status: **device side implemented in the uncommitted `linkr/linkr` +
`linkr/proto` working trees (2026-12-24)**; Linkrd side is implemented in this
branch and was verified on dev233 Linux/niri with AT-SPI. See §11 for the
implementation notes.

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

Current control `/ws` fields 42–45 are the clipboard channel. But 46–49 are
**already taken** in `linkr/proto`'s `ws_message.proto` (checked 2026-12-24):
46/47 = USBStatusReq/Reply and 48/49 = StorageStatusReq/Reply. MessageType 21
and 22 are USBStatus and StorageStatus too. Use the next free numbers instead
(verified against the current proto):

```
MessageType 23 = LinkrdStatus
MessageType 24 = LinkrdRpc

50 LinkrdStatusReq   (empty)
51 LinkrdStatusReply
52 LinkrdRpcReq
53 LinkrdRpcReply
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

- Add the token to every new `WsMessage` exactly like the other messages, and
  the new `MessageType` values to the enum and the `MessageBody` oneof.
  `internal/handler/ws/ws.go`'s `MessageBodyForLog` must redact Linkrd RPC
  params/result (window titles, AX text) the way it already redacts clipboard
  text; log only metadata (method, size, duration, error code).
- `LinkrdStatusReq/Reply` is how the harness learns version, effective caps,
  and limits before calling anything. `capabilities` must come from Linkrd's
  Hello; do not advertise `ax.*` if Linkrd did not.
- `LinkrdRpcReq.params` and `LinkrdRpcReply.result` are JSON bytes, not
  protobuf. Preserve them byte-for-byte; do not pre-validate JSON in firmware.
- At minimum support **512 KiB** `LinkrdRpcReply.result` (Linkrd's own frame
  limit is 2 MiB). If that is too large for the device/WS, add explicit chunk
  fields (e.g. 54 `LinkrdRpcChunk {request_id, seq, total, data}`); never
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


## 10. Source-level landing map (read 2026-12-24)

The device's `/ws` control server and ACM bridge are the Go system service in
`linkr/linkr` (module `linkr`, Go 1.27), **not** in `radxa-kvmapp`. Its WS wire
protocol is generated from `linkr/proto` (`ws_message.proto`); `linkr`'s
`go.mod` pins a pseudo-version of that module. Read against `linkr/linkr`
@ `29b6eb2` and `linkr/proto` @ `2e0c1fc`.

- **Control WS**: `internal/router/ws/ws.go` — the `router` map from
  `pb.MessageType` to a handler, plus the per-connection subscription loops
  (clipboard status, USB status, SD); `internal/router/ws/reader.go` —
  `authorizeMessage` validates the token inside every message.
  `/ws` is registered in `internal/router/init.go` (and `/ws/media` is
  reverse-proxied to `radxa-kvmapp`). The handler loop is synchronous: one
  goroutine per connection handles messages in order, so a long RPC must not
  block it.
- **Closest model — clipboard**: `internal/handler/ws/clipboard/clipboard.go`
  → `internal/service/clipboard/clipboard.go`. `Manager.connect` opens a
  `linkrdpeer` session, runs `Handshake`, then one loop serves clipboard
  writes and `Poll`s for `ClipboardChanged`. `usb_runtime.go` watches the USB
  gadget state, opens the ACM node (from the USB model) and retries on
  disconnect; the ACM function itself is in
  `internal/pkg/usbgadget/functions/acm/acm.go`.
- **Linkrd peer protocol**: `internal/pkg/linkrdpeer/{framing,client,peer}.go`
  plus `internal/pkg/linkrdpeer/protocol/linkrd.pb.go`. That checkout has
  **only the generated Go** (no `.proto` source): its `Hello` lacks
  `agent_version`/`platform` (fields 4/5) and has no `RpcRequest`/`RpcReply`
  (tags 10100/10110). To implement this request, add a `.proto` to the repo
  (reconstructed from the Linkrd protocol), regenerate the Go, change
  `greeting()` to advertise `linkrd.rpc.v1` only when the bridge is ready, and
  parse the peer Hello's capabilities. Linkrd answers `unsupported` unless the
  firmware Hello carries `linkrd.rpc.v1`; the method caps come from Linkrd's
  Hello.
- **RPC loop**: `linkrdpeer.Client.receiveMessage` already enforces protocol
  major, 16-byte session, strictly increasing message IDs, Ping/Pong and
  `reply_to` matching. Reuse that: send `RpcRequest` with a fresh message ID,
  remember (message ID, WS owner conn, request_id), accept exactly one
  `RpcReply` whose `reply_to` matches it and `request_id` echoes it, and drop
  the pending entry when the request times out, the WS closes, or the ACM
  session ends. The Linkrd session ignores `RpcRequest.timeout_ms`, so the
  firmware must enforce it (Linkrd's snapshot budget is 8 s; allow ≥10 s).
  Do not retry: `ax.act` may have side effects.
- **Auth / ownership**: this WS has no owner or lease concept — every
  connection with a valid token passes `authorizeMessage` (multiple browser
  connections are allowed). So "only the control owner" from §4 has to be an
  explicit new rule (or dropped); the minimum safe default is the existing
  token check plus a per-connection in-flight cap and per-connection reply
  routing. Do not broadcast RPC replies.
- **Registration**: add the two `MessageType`s to `router` (or `register(...)`
  in `init`), add the handler package (e.g. `internal/handler/ws/linkrd/`), and
  add the status subscription path only if pushed status is wanted; a plain
  request/reply `LinkrdStatusReq` is enough for the harness.


## 11. Implementation notes (device side, uncommitted, 2026-12-24)

- `linkr/proto` (`ws_message.proto` + regenerated `ws_message.pb.go`):
  `MessageType.LinkrdStatus=23`, `LinkrdRpc=24`; `WsMessage` tags 50–53;
  messages `LinkrdStatusReq/Reply`, `LinkrdRpcReq/Reply`. Bodies as in §3
  (field order unchanged; PascalCase proto names, e.g. `RequestId`,
  `MaxRequestBytes`).
- `linkr/linkr`:
  - `internal/pkg/linkrdpeer/protocol/linkrd.proto` (new source, reconstructed
    from the Linkrd v1 protocol) + regenerated `linkrd.pb.go`: Hello 4/5
    (`agent_version`, `platform`) and RpcRequest 10100 / RpcReply 10110.
  - `internal/pkg/linkrdpeer`: `greeting()` advertises `linkrd.rpc.v1`;
    `Capabilities/AgentVersion/Platform/SupportsRPC` accessors; `SendRPC`;
    RpcReply is delivered through `OnRpcReply(reply, reply_to.message_id)`.
  - `internal/service/clipboard/rpc.go`: limits (`MaxRPCRequestBytes` 512 KiB,
    `MaxRPCResponseBytes` 1 MiB, default timeout 10 s, max 30 s, 8 in flight),
    `Manager.Rpc`, `Manager.LinkrdStatus`, pending table keyed by the Linkrd
    message id (not by request_id), late replies ignored, timeout/ctx cancel
    deletes the entry, session end fails all pending with `disconnected`.
  - `internal/handler/ws/linkrd/linkrd.go`: `LinkrdStatus` synchronous reply;
    `LinkrdRpc` runs on its own goroutine on the connection context; status
    errors use `MessageCode=1` while the structured `LinkrdRpcReply` carries
    `ok/error_code/error_detail`. Per-connection cap 4, global cap 8.
  - `internal/router/ws/ws.go`: registers `LinkrdStatus`; special-cases
    `LinkrdRpc` off the connection read loop (snapshot can take 8 s) so Ping and
    other messages keep flowing. `MessageBodyForLog`/`bodyForLog` redact both
    Linkrd message types (like clipboard text).
  - Tests: `internal/pkg/linkrdpeer/rpc_test.go` (in-memory ACMP peer;
    handshake/accessors/SendRPC+callback/old Linkrd/malformed reply),
    `internal/service/clipboard/rpc_test.go` (fake Linkrd over `net.Pipe`:
    status, relay, timeout+late reply, session-end cleanup, capability gate),
    `internal/router/ws/ws_test.go` (WS routing: status, bad request,
    not_connected, Ping still responsive), `internal/handler/ws/ws_test.go`
    (redaction). Relevant tests pass on Linux (dev233).
- `linkr/linkr/go.mod` has a temporary `replace forgejo.vamrs.org/linkr/proto
  => ../linkr-proto` so the two uncommitted working trees build together.
  After `linkr/proto` is committed/pushed, drop the replace and `go get
  forgejo.vamrs.org/linkr/proto@<new commit>`.
- Not done / still a policy decision: the device WS has no owner/lease concept,
  so §4's "only the current control owner" is not enforced; RPC follows the
  existing per-message-token auth (any authenticated connection) plus the
  per-connection/global in-flight caps. No request retries are performed.

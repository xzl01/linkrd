//! Desktop RPC over a Linkrd session: capability gating, JSON dispatch and
//! error replies. The OS backend is mocked here; the Linux backend is exercised
//! by `linkrd desktop ...` on a real desktop session.

use linkrd::{
    clipboard::ClipboardBackend,
    desktop::{DesktopBackend, DesktopError, NoopDesktop},
    protocol::{
        Envelope, Hello, MessageRef, RPC_V1, RpcReply, RpcRequest, WATCH_TEXT, WRITE_TEXT, hello,
        hello_with_capabilities,
    },
    session::Session,
};
use serde_json::{Value, json};

#[derive(Default)]
struct NullClipboard;
impl ClipboardBackend for NullClipboard {
    fn read_text(&mut self) -> Result<Option<String>, linkrd::protocol::ProtocolError> {
        Ok(None)
    }
    fn write_text(&mut self, _text: &str) -> Result<(), linkrd::protocol::ProtocolError> {
        Ok(())
    }
}

struct MockDesktop {
    calls: Vec<String>,
}

impl DesktopBackend for MockDesktop {
    fn capabilities(&self) -> Vec<String> {
        vec!["windows.list.v1".into()]
    }

    fn dispatch(&mut self, method: &str, params: Value) -> Result<Value, DesktopError> {
        self.calls.push(method.to_owned());
        match method {
            "desktop.status" => {
                Ok(json!({ "agent": "linkrd", "capabilities": ["windows.list.v1"] }))
            }
            "windows.list" => Ok(
                json!({ "windows": [{ "windowId": "niri:4", "title": "Demo" }], "echo": params }),
            ),
            "ax.act" => Err(DesktopError::new("stale_target", "element changed")),
            other => Err(DesktopError::new(
                "unsupported_method",
                format!("no {other}"),
            )),
        }
    }
}

fn envelope(id: u64, payload: linkrd::protocol::envelope::Payload) -> Envelope {
    Envelope {
        protocol_major: 1,
        session_id: vec![2; 16],
        message_id: id,
        reply_to: None,
        payload: Some(payload),
    }
}

fn peer_hello(extra: &[&str]) -> Hello {
    hello_with_capabilities(
        &extra
            .iter()
            .map(|value| (*value).to_owned())
            .collect::<Vec<_>>(),
    )
}

fn connect(session: &mut Session, desktop: &mut MockDesktop) -> (Vec<Envelope>, NullClipboard) {
    let mut clipboard = NullClipboard;
    let messages = session
        .receive_with_desktop(
            envelope(
                1,
                linkrd::protocol::envelope::Payload::Hello(peer_hello(&[])),
            ),
            &mut clipboard,
            desktop,
        )
        .unwrap();
    (messages, clipboard)
}

#[test]
fn hello_advertises_rpc_and_effective_method_capabilities() {
    let baseline = hello();
    assert_eq!(baseline.capabilities, [WATCH_TEXT, WRITE_TEXT]);
    assert_eq!(baseline.agent_version, env!("CARGO_PKG_VERSION"));
    let rpc = hello_with_capabilities(&["ax.read.v1".into()]);
    assert!(rpc.capabilities.iter().any(|cap| cap == RPC_V1));
    assert!(rpc.capabilities.iter().any(|cap| cap == "ax.read.v1"));
    assert!(rpc.capabilities.iter().any(|cap| cap == WATCH_TEXT));
}

#[test]
fn rpc_request_reaches_the_desktop_backend_and_returns_json() {
    let mut session = Session::new_with_capabilities([1; 16], &["windows.list.v1".into()]);
    let mut desktop = MockDesktop { calls: Vec::new() };
    let (_initial, mut clipboard) = connect(&mut session, &mut desktop);

    let request = RpcRequest {
        request_id: "req-1".into(),
        method: "windows.list".into(),
        params: br#"{"includeMinimized":false}"#.to_vec(),
        timeout_ms: 3000,
    };
    let replies = session
        .receive_with_desktop(
            envelope(2, linkrd::protocol::envelope::Payload::RpcRequest(request)),
            &mut clipboard,
            &mut desktop,
        )
        .unwrap();
    assert_eq!(replies.len(), 1);
    match replies[0].payload.as_ref().unwrap() {
        linkrd::protocol::envelope::Payload::RpcReply(reply) => {
            assert!(reply.ok);
            assert_eq!(reply.request_id, "req-1");
            let result: Value = serde_json::from_slice(&reply.result).unwrap();
            assert_eq!(result["windows"][0]["windowId"], "niri:4");
            assert_eq!(result["echo"]["includeMinimized"], false);
        }
        other => panic!("expected RpcReply, got {other:?}"),
    }
    assert_eq!(desktop.calls, ["windows.list"]);
}

#[test]
fn peer_without_rpc_capability_gets_an_explicit_unsupported_reply() {
    let mut session = Session::new([1; 16]);
    let mut desktop = MockDesktop { calls: Vec::new() };
    let mut clipboard = NullClipboard;
    session
        .receive_with_desktop(
            envelope(1, linkrd::protocol::envelope::Payload::Hello(hello())),
            &mut clipboard,
            &mut desktop,
        )
        .unwrap();
    let replies = session
        .receive_with_desktop(
            envelope(
                2,
                linkrd::protocol::envelope::Payload::RpcRequest(RpcRequest {
                    request_id: "req-2".into(),
                    method: "desktop.status".into(),
                    params: Vec::new(),
                    timeout_ms: 0,
                }),
            ),
            &mut clipboard,
            &mut desktop,
        )
        .unwrap();
    match replies[0].payload.as_ref().unwrap() {
        linkrd::protocol::envelope::Payload::RpcReply(reply) => {
            assert!(!reply.ok);
            assert_eq!(reply.error_code, "unsupported");
        }
        other => panic!("expected RpcReply, got {other:?}"),
    }
    assert!(desktop.calls.is_empty());
}

#[test]
fn malformed_params_and_backend_errors_are_mapped_into_rpc_replies() {
    let mut session = Session::new_with_capabilities([1; 16], &[]);
    let mut desktop = MockDesktop { calls: Vec::new() };
    let (_, mut clipboard) = connect(&mut session, &mut desktop);
    for (id, params, expected) in [
        (2u64, b"not json".to_vec(), "invalid_params"),
        (3, b"[]".to_vec(), "invalid_params"),
    ] {
        let replies = session
            .receive_with_desktop(
                envelope(
                    id,
                    linkrd::protocol::envelope::Payload::RpcRequest(RpcRequest {
                        request_id: format!("req-{id}"),
                        method: "windows.list".into(),
                        params,
                        timeout_ms: 100,
                    }),
                ),
                &mut clipboard,
                &mut desktop,
            )
            .unwrap();
        match replies[0].payload.as_ref().unwrap() {
            linkrd::protocol::envelope::Payload::RpcReply(reply) => {
                assert!(!reply.ok);
                assert_eq!(reply.error_code, expected);
                assert!(reply.result.is_empty());
            }
            other => panic!("expected RpcReply, got {other:?}"),
        }
    }
    let replies = session
        .receive_with_desktop(
            envelope(
                4,
                linkrd::protocol::envelope::Payload::RpcRequest(RpcRequest {
                    request_id: "req-4".into(),
                    method: "ax.act".into(),
                    params: b"{}".to_vec(),
                    timeout_ms: 100,
                }),
            ),
            &mut clipboard,
            &mut desktop,
        )
        .unwrap();
    match replies[0].payload.as_ref().unwrap() {
        linkrd::protocol::envelope::Payload::RpcReply(reply) => {
            assert!(!reply.ok);
            assert_eq!(reply.error_code, "stale_target");
            assert_eq!(reply.error_detail, "element changed");
        }
        other => panic!("expected RpcReply, got {other:?}"),
    }
}

#[test]
fn an_rpc_reply_from_the_peer_is_wrong_direction_and_a_noop_backend_is_safe() {
    let mut session = Session::new_with_capabilities([1; 16], &[]);
    let mut desktop = MockDesktop { calls: Vec::new() };
    let (_, mut clipboard) = connect(&mut session, &mut desktop);
    let wrong = envelope(
        2,
        linkrd::protocol::envelope::Payload::RpcReply(RpcReply {
            request_id: "req".into(),
            ok: true,
            result: b"{}".to_vec(),
            error_code: String::new(),
            error_detail: String::new(),
        }),
    );
    assert!(
        session
            .receive_with_desktop(wrong, &mut clipboard, &mut desktop)
            .is_err()
    );
    let mut noop = NoopDesktop;
    let error = noop.dispatch("windows.list", json!({})).unwrap_err();
    assert_eq!(error.code, "unsupported");
}

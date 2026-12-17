include!("protocol/linkrd.protocol.v1.rs");

pub const PROTOCOL_MAJOR: u32 = 1;
pub const TEXT_MIME: &str = "text/plain;charset=utf-8";
pub const WATCH_TEXT: &str = "clipboard.watch.text.v1";
pub const WRITE_TEXT: &str = "clipboard.write.text.v1";
/// Bridge capability: the other end relays Linkrd desktop RPC payloads.
pub const RPC_V1: &str = "linkrd.rpc.v1";
pub const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;
pub const HELLO_MAX_BYTES: usize = 4096;
pub const MIN_FRAME_BYTES: usize = 1024;
pub const CONTENT_OVERHEAD: usize = 512;

pub fn hello() -> Hello {
    hello_clipboard_only()
}

/// Linkrd's Hello with only clipboard capabilities (used by legacy tests and
/// peers that do not implement the desktop RPC bridge).
pub fn hello_clipboard_only() -> Hello {
    Hello {
        capabilities: [WATCH_TEXT, WRITE_TEXT].map(str::to_owned).to_vec(),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        max_clipboard_bytes: MAX_CLIPBOARD_BYTES as u32,
        agent_version: env!("CARGO_PKG_VERSION").into(),
        platform: std::env::consts::OS.into(),
    }
}

/// Linkrd's Hello when it is willing to serve desktop RPC: clipboard plus the
/// bridge capability and the backend's effective method capabilities.
pub fn hello_with_capabilities(extra: &[String]) -> Hello {
    let mut capabilities = vec![
        WATCH_TEXT.to_owned(),
        WRITE_TEXT.to_owned(),
        RPC_V1.to_owned(),
    ];
    capabilities.extend(extra.iter().cloned());
    Hello {
        capabilities,
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        max_clipboard_bytes: MAX_CLIPBOARD_BYTES as u32,
        agent_version: env!("CARGO_PKG_VERSION").into(),
        platform: std::env::consts::OS.into(),
    }
}

pub fn text_content(text: String) -> ClipboardContent {
    ClipboardContent {
        representations: vec![Representation {
            mime_type: TEXT_MIME.into(),
            data: text.into_bytes(),
        }],
    }
}

pub(crate) fn error(code: ErrorCode, detail: &'static str) -> ProtocolError {
    ProtocolError {
        code: code as i32,
        detail: detail.into(),
    }
}

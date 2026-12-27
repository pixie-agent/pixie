//! 信令核心：与运行环境无关的纯函数（p2p-screen `signaling/core.js` 的 Rust 移植）。
//!
//! 宿主客户端（signal.rs）与局域网信令服务器（lan.rs）共用：房间/对端 id 的生成、
//! 连接参数校验、准入、转发规则、速率窗口。协议见 PROTOCOL.md 第 3 节，凭据推导见附录 B。

use hmac::{Hmac, KeyInit, Mac};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::Sha256;

use crate::remote::protocol::{clean_label, utf8_length};

pub const SERVER: &str = "p2p-screen-signal/2";
pub const MAX_MESSAGE_BYTES: usize = 65536;
pub const MAX_PEERS: usize = 8;
/// 信令服务对「无票连接」的硬上限（房间里全部无票连接）。
/// 宿主对还没配对的无票连接另有一条更严的限制（2 个）。
pub const MAX_UNTICKETED_PHONES: usize = 4;
pub const MAX_NAME_CHARS: usize = 64;
pub const IDLE_TIMEOUT_MS: u64 = 120_000;
pub const RATE_MESSAGES_PER_SECOND: usize = 100;
pub const RATE_WINDOW_MS: u64 = 1000;

pub const HOST_ID: &str = "h";

/// 关闭码（协议 3.4）。
pub const CLOSE_BAD_REQUEST: u16 = 4000;
pub const CLOSE_HOST_EXISTS: u16 = 4001;
pub const CLOSE_ROOM_FULL: u16 = 4002;
pub const CLOSE_UNAUTHORIZED: u16 = 4003;
pub const CLOSE_RATE_LIMITED: u16 = 4004;
pub const CLOSE_IDLE: u16 = 4005;
pub const CLOSE_TOO_BIG: u16 = 4006;
pub const CLOSE_NO_HOST: u16 = 4007;

const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
/// 房间 id 的格式：16 个 base32 小写字符。
pub const ROOM_RE_CHARS: usize = 16;
/// 宿主/票据凭据的格式：32 字节的 base64url（43 个字符）。
pub const CREDENTIAL_CHARS: usize = 43;
/// 访客凭据的格式：10 字节的 base32（16 个字符）。
pub const GUEST_CREDENTIAL_CHARS: usize = 16;

/// 时间窗：30 天一个。服务接受当前和上一个时间窗的凭据。
pub const WINDOW_SECONDS: u64 = 2_592_000;

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// base32（RFC 4648 小写字母表）。
pub fn base32(bytes: &[u8]) -> String {
    let mut out = String::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut buf = 0u32;
    let mut bits = 0u32;
    for &b in bytes {
        buf = (buf << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buf >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((buf << (5 - bits)) & 0x1f) as usize] as char);
    }
    out
}

/// 局域网的宿主凭据：宿主每次启动随机生成，只存在于宿主进程内部。
pub fn new_host_credential() -> String {
    let mut buf = [0u8; 32];
    rand::rng().fill_bytes(&mut buf);
    crate::remote::srp::base64url_encode(&buf)
}

pub fn time_window(now_ms: u64) -> u64 {
    now_ms / 1000 / WINDOW_SECONDS
}

/// 跨网络的宿主凭据：由服务密钥、房间 id 和时间窗派生，服务端不需要保存任何东西。
pub fn derive_host_credential(service_key: &str, room: &str, window: u64) -> String {
    crate::remote::srp::base64url_encode(&hmac_sha256(
        service_key.as_bytes(),
        format!("p2ps-host-v1:{room}:{window}").as_bytes(),
    ))
}

/// 跨网络的访客凭据：每个房间单独一个，放进二维码。
pub fn derive_guest_credential(service_key: &str, room: &str, window: u64) -> String {
    base32(
        &hmac_sha256(
            service_key.as_bytes(),
            format!("p2ps-guest-v1:{room}:{window}").as_bytes(),
        )[..10],
    )
}

/// 开放模式（无服务密钥）的访客凭据：密钥就是宿主凭据字符串本身，消息带房间 id，无时间窗。
/// 与 p2p-screen 服务端开放模式必须逐字节一致（参考值见下方测试）。
pub fn derive_guest_credential_open(host_credential: &str, room: &str) -> String {
    base32(
        &hmac_sha256(
            host_credential.as_bytes(),
            format!("p2ps-guest-open-v1:{room}").as_bytes(),
        )[..10],
    )
}

/// 局域网的票据：手机用配对令牌算出，连信令时出示。
pub fn ticket_for(token: &str) -> String {
    crate::remote::srp::base64url_encode(&hmac_sha256(token.as_bytes(), b"p2ps-ticket-v1"))
}

pub fn is_room_id(s: &str) -> bool {
    // /^[a-z2-7]{16}$/
    s.len() == ROOM_RE_CHARS
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
}

/// 房间 id：16 个字符的 base32 小写。
pub fn new_room_id() -> String {
    let mut buf = [0u8; 10];
    rand::rng().fill_bytes(&mut buf);
    base32(&buf)[..ROOM_RE_CHARS].to_string()
}

/// 手机在房间里的 peer id："p" + 5 个字符。
pub fn new_peer_id() -> String {
    let mut buf = [0u8; 4];
    rand::rng().fill_bytes(&mut buf);
    let n = u32::from_be_bytes(buf);
    let mut out = String::from("p");
    for i in 0..5 {
        out.push(ALPHABET[((n >> (i * 5)) & 0x1f) as usize] as char);
    }
    out
}

/// 常数时间比较，避免用 == 泄露密钥前缀。
pub fn constant_time_equal(a: &str, b: &str) -> bool {
    let (x, y) = (a.as_bytes(), b.as_bytes());
    let mut diff = (x.len() ^ y.len()) as u32;
    for i in 0..x.len().max(y.len()) {
        let xb = x.get(i).copied().unwrap_or(0) as u32;
        let yb = y.get(i).copied().unwrap_or(0) as u32;
        diff |= xb ^ yb;
    }
    diff == 0
}

/// 出示的凭据要与「当前或上一个时间窗」的期望值之一相同。两个都比。
#[allow(dead_code)] // 与 core.js 对齐的辅助（云端双凭据形态用）
fn credential_matches(presented: &str, expected: [&str; 2]) -> bool {
    if presented.is_empty() {
        return false;
    }
    constant_time_equal(presented, expected[0]) || constant_time_equal(presented, expected[1])
}

/// 要显示的文字：C0/C1 控制字符和双向控制符已经被 clean_text 清理；再截到 64 个字符。
pub fn sanitize_name(name: &str) -> String {
    clean_label(name, MAX_NAME_CHARS)
}

#[derive(Debug, Clone, PartialEq)]
pub struct JoinFail {
    pub code: &'static str,
    pub message: &'static str,
    pub close_code: u16,
    pub http_status: u16,
    /// true = 参数不合法，在 WebSocket 握手阶段就用 HTTP 状态码拒绝。
    pub reject_at_handshake: bool,
}

#[derive(Debug, Clone)]
pub struct JoinInfo {
    pub room: String,
    pub role: &'static str,
    pub name: String,
    pub version: Option<u32>,
    pub ticket: bool,
}

/// 校验信令 WebSocket 的连接参数（局域网形态：宿主带 hostCredential，手机带票据 t）。
#[allow(clippy::too_many_arguments)] // 与 JS 版 parseJoin 一一对应的移植签名
pub fn parse_join(
    room: &str,
    role: &str,
    version: Option<&str>,
    host_credential: Option<&str>,
    ticket: Option<&str>,
    host_credential_expected: &str,
    verify_ticket: &dyn Fn(&str) -> bool,
    now_ms_value: u64,
) -> Result<JoinInfo, JoinFail> {
    let _ = now_ms_value;
    if !is_room_id(room) {
        return Err(JoinFail {
            code: "bad-request",
            message: "invalid room",
            close_code: CLOSE_BAD_REQUEST,
            http_status: 400,
            reject_at_handshake: true,
        });
    }
    let role = match role {
        "host" => "host",
        "phone" => "phone",
        _ => {
            return Err(JoinFail {
                code: "bad-request",
                message: "role must be host or phone",
                close_code: CLOSE_BAD_REQUEST,
                http_status: 400,
                reject_at_handshake: true,
            })
        }
    };
    if let Some(v) = version {
        if v.is_empty()
            || v.len() > 4
            || !v.starts_with(|c: char| c.is_ascii_digit() && c != '0')
            || !v.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(JoinFail {
                code: "bad-request",
                message: "invalid protocol version",
                close_code: CLOSE_BAD_REQUEST,
                http_status: 400,
                reject_at_handshake: true,
            });
        }
    }
    let mut ticketed = false;
    if role == "host" {
        let expected = host_credential_expected;
        if expected.is_empty() || !constant_time_equal(host_credential.unwrap_or(""), expected) {
            return Err(JoinFail {
                code: "unauthorized",
                message: "invalid host credential",
                close_code: CLOSE_UNAUTHORIZED,
                http_status: 401,
                reject_at_handshake: false,
            });
        }
    } else {
        let presented = ticket.unwrap_or("");
        if presented.len() == CREDENTIAL_CHARS && verify_ticket(presented) {
            ticketed = true;
        }
    }
    Ok(JoinInfo {
        room: room.to_string(),
        role,
        name: String::new(),
        version: version.and_then(|v| v.parse().ok()),
        ticket: ticketed,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct PeerSummary {
    pub id: String,
    pub name: String,
    pub ticket: bool,
}

/// 决定一个新连接能否进入房间、分到什么 peer id。
pub fn admit_peer(
    peers: &[PeerSummary],
    join_role: &str,
    join_ticket: bool,
) -> Result<String, JoinFail> {
    if peers.len() >= MAX_PEERS {
        return Err(JoinFail {
            code: "room-full",
            message: "room is full",
            close_code: CLOSE_ROOM_FULL,
            http_status: 409,
            reject_at_handshake: false,
        });
    }
    if join_role == "host" {
        if peers.iter().any(|p| p.id == HOST_ID) {
            return Err(JoinFail {
                code: "host-exists",
                message: "room already has a host",
                close_code: CLOSE_HOST_EXISTS,
                http_status: 409,
                reject_at_handshake: false,
            });
        }
        return Ok(HOST_ID.to_string());
    }
    // 房间只能由宿主创建：没有在线的宿主，手机进不来。
    if !peers.iter().any(|p| p.id == HOST_ID) {
        return Err(JoinFail {
            code: "no-host",
            message: "room has no host",
            close_code: CLOSE_NO_HOST,
            http_status: 404,
            reject_at_handshake: false,
        });
    }
    // 无票连接的数量有硬上限，剩下的位置留给带着二维码来的连接。
    if !join_ticket
        && peers
            .iter()
            .filter(|p| p.id != HOST_ID && !p.ticket)
            .count()
            >= MAX_UNTICKETED_PHONES
    {
        return Err(JoinFail {
            code: "room-full",
            message: "too many connections without a ticket",
            close_code: CLOSE_ROOM_FULL,
            http_status: 409,
            reject_at_handshake: false,
        });
    }
    for _ in 0..20 {
        let id = new_peer_id();
        if !peers.iter().any(|p| p.id == id) {
            return Ok(id);
        }
    }
    Err(JoinFail {
        code: "room-full",
        message: "cannot allocate peer id",
        close_code: CLOSE_ROOM_FULL,
        http_status: 409,
        reject_at_handshake: false,
    })
}

pub fn welcome_message(peer: &PeerSummary, room: &str, others: &[PeerSummary]) -> Value {
    json!({
        "type": "welcome", "id": peer.id, "room": room, "proto": crate::remote::protocol::PROTOCOL,
        "server": SERVER,
        "peers": others.iter().map(peer_summary_value).collect::<Vec<_>>(),
    })
}

pub fn joined_message(peer: &PeerSummary) -> Value {
    json!({ "type": "joined", "peer": peer_summary_value(peer) })
}

pub fn left_message(id: &str) -> Value {
    json!({ "type": "left", "id": id })
}

pub fn error_message(code: &str, message: &str) -> Value {
    json!({ "type": "error", "code": code, "message": if message.is_empty() { code } else { message } })
}

pub fn peer_summary_value(peer: &PeerSummary) -> Value {
    let mut v = json!({ "id": peer.id, "name": peer.name });
    if peer.ticket {
        v["ticket"] = json!(true);
    }
    v
}

/// 处理一条「客户端 → 服务端」的消息，返回服务端应当执行的动作（不直接操作 socket）。
pub enum ServerAction {
    /// 给 to 发送 text（原样转发，只把 from 改写为发送者、删掉 to）。
    Send { to: String, text: String },
    /// 给发送者回错误。
    Error { code: String, message: String },
    /// 发送者要离开：关闭它的连接（随后广播 left）。
    Leave,
    /// 丢弃。
    Ignore,
}

pub fn handle_client_message(peers: &[PeerSummary], from_id: &str, msg: &Value) -> ServerAction {
    let Some(msg_type) = msg.get("type").and_then(Value::as_str) else {
        return ServerAction::Error {
            code: "bad-request".into(),
            message: "message must be an object with a type".into(),
        };
    };
    if msg_type == "ping" {
        return ServerAction::Send {
            to: from_id.to_string(),
            text: r#"{"type":"pong"}"#.to_string(),
        };
    }
    if msg_type == "leave" {
        return ServerAction::Leave;
    }
    if let Some(to) = msg.get("to").and_then(Value::as_str) {
        if to.is_empty() {
            return ServerAction::Error {
                code: "bad-request".into(),
                message: "missing to".into(),
            };
        }
        if to == from_id {
            return ServerAction::Error {
                code: "bad-request".into(),
                message: "cannot send to yourself".into(),
            };
        }
        if !peers.iter().any(|p| p.id == to) {
            return ServerAction::Error {
                code: "no-such-peer".into(),
                message: format!("peer {to} is not in the room"),
            };
        }
        let mut forwarded = msg.clone();
        forwarded["from"] = json!(from_id);
        if let Some(obj) = forwarded.as_object_mut() {
            obj.remove("to");
        }
        return ServerAction::Send {
            to: to.to_string(),
            text: forwarded.to_string(),
        };
    }
    ServerAction::Error {
        code: "bad-request".into(),
        message: "missing to".into(),
    }
}

/// 每个连接的发送速率限制：固定窗口。
#[derive(Debug, Clone, Default)]
pub struct RateState {
    pub start: u64,
    pub count: usize,
}

impl RateState {
    pub fn allow(&mut self, now: u64, max: usize, window_ms: u64) -> bool {
        if now < self.start || now - self.start >= window_ms {
            self.start = now;
            self.count = 0;
        }
        self.count += 1;
        self.count <= max
    }
}

pub fn is_stale(last_seen_ms: u64, now: u64, auto_response_ms: u64) -> bool {
    let last = last_seen_ms.max(auto_response_ms);
    now - last > IDLE_TIMEOUT_MS
}

/// 信令消息大小上限检查（转发前）。
pub fn message_too_big(text: &str) -> bool {
    utf8_length(text) > MAX_MESSAGE_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_is_stable_and_43_chars() {
        let t1 = ticket_for("VXRsygt75RNM9CiPA_yl8Q");
        let t2 = ticket_for("VXRsygt75RNM9CiPA_yl8Q");
        assert_eq!(t1, t2);
        assert_eq!(t1.len(), 43);
        assert_ne!(ticket_for("other"), t1);
    }

    #[test]
    fn room_and_peer_ids_match_format() {
        for _ in 0..20 {
            let room = new_room_id();
            assert_eq!(room.len(), 16);
            assert!(is_room_id(&room), "{room}");
            let peer = new_peer_id();
            assert_eq!(peer.len(), 6);
            assert!(peer.starts_with('p'));
        }
    }

    #[test]
    fn base32_rfc4648_vectors() {
        // RFC 4648 测试向量（小写字母表）
        assert_eq!(base32(b""), "");
        assert_eq!(base32(b"f"), "my");
        assert_eq!(base32(b"fo"), "mzxq");
        assert_eq!(base32(b"foo"), "mzxw6");
        assert_eq!(
            base32(b"foobar"),
            "mzxw6ytboi=======".split('=').next().unwrap()
        );
    }

    #[test]
    fn credential_derivation_is_deterministic() {
        let w = time_window(1_700_000_000_000);
        let h1 = derive_host_credential("key-16-chars-ok", "abcdefghijklmnop", w);
        let h2 = derive_host_credential("key-16-chars-ok", "abcdefghijklmnop", w);
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 43);
        assert_ne!(
            derive_host_credential("key-16-chars-ok", "abcdefghijklmnop", w - 1),
            h1
        );
        let g = derive_guest_credential("key-16-chars-ok", "abcdefghijklmnop", w);
        assert_eq!(g.len(), 16);
    }

    #[test]
    fn open_mode_guest_credential_matches_reference() {
        // 与 p2p-screen 服务端开放模式约定的两组参考值逐字节一致
        // （HMAC-SHA256: key = h 字符串的 UTF-8 字节, msg = "p2ps-guest-open-v1:" + room）。
        let h = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
        assert_eq!(
            derive_guest_credential_open(h, "abcdefghijklmnop"),
            "622bagmfy5ohhmfp"
        );
        assert_eq!(
            derive_guest_credential_open(h, "zzzzzzzzzzzzzzzz"),
            "uuwuknaqlyfhwxzs"
        );
    }

    #[test]
    fn parse_join_lan() {
        let verify = |t: &str| t == ticket_for("tok");
        let ticket = ticket_for("tok");
        // 宿主：凭据必须一致
        assert!(parse_join(
            "abcdefghijklmnop",
            "host",
            Some("2"),
            Some("cred-43-chars-aaaaaaaaaaaaaaa"),
            None,
            "cred-43-chars-aaaaaaaaaaaaaaa",
            &verify,
            0
        )
        .is_ok());
        assert_eq!(
            parse_join(
                "abcdefghijklmnop",
                "host",
                None,
                Some("wrong"),
                None,
                "cred",
                &verify,
                0
            )
            .err()
            .unwrap()
            .close_code,
            CLOSE_UNAUTHORIZED
        );
        // 手机：有效票据 → 持票；坏票据 → 无票但不拒绝
        assert!(
            parse_join(
                "abcdefghijklmnop",
                "phone",
                None,
                None,
                Some(&ticket),
                "cred",
                &verify,
                0
            )
            .unwrap()
            .ticket
        );
        assert!(
            !parse_join(
                "abcdefghijklmnop",
                "phone",
                None,
                None,
                Some("bad"),
                "cred",
                &verify,
                0
            )
            .unwrap()
            .ticket
        );
        // 房间格式不对：握手阶段就拒绝
        assert!(
            parse_join("SHORT", "phone", None, None, None, "cred", &verify, 0)
                .unwrap_err()
                .reject_at_handshake
        );
        // 版本号格式不对
        assert!(parse_join(
            "abcdefghijklmnop",
            "phone",
            Some("0"),
            None,
            None,
            "cred",
            &verify,
            0
        )
        .is_err());
    }

    #[test]
    fn admit_peer_rules() {
        let host = PeerSummary {
            id: "h".into(),
            name: "".into(),
            ticket: false,
        };
        // 没有宿主：手机进不来
        let e = admit_peer(&[], "phone", true).unwrap_err();
        assert_eq!(e.code, "no-host");
        assert_eq!(e.close_code, CLOSE_NO_HOST);
        // 宿主：第二个进不来
        let e = admit_peer(std::slice::from_ref(&host), "host", false).unwrap_err();
        assert_eq!(e.close_code, CLOSE_HOST_EXISTS);
        // 无票手机最多 4 个
        let phones: Vec<PeerSummary> = (0..4)
            .map(|i| PeerSummary {
                id: format!("p{i:05}"),
                name: "".into(),
                ticket: false,
            })
            .collect();
        let mut room = vec![host.clone()];
        room.extend(phones);
        assert!(admit_peer(&room, "phone", false).is_err());
        assert!(admit_peer(&room, "phone", true).is_ok());
    }

    #[test]
    fn client_message_forwarding() {
        let peers = vec![
            PeerSummary {
                id: "h".into(),
                name: "".into(),
                ticket: false,
            },
            PeerSummary {
                id: "pabcde".into(),
                name: "".into(),
                ticket: true,
            },
        ];
        // 转发：from 改写、to 删除、内容原样
        let msg = serde_json::json!({ "type": "offer", "to": "pabcde", "sdp": "v=0" });
        match handle_client_message(&peers, "h", &msg) {
            ServerAction::Send { to, text } => {
                assert_eq!(to, "pabcde");
                let v: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(v["from"], "h");
                assert_eq!(v["sdp"], "v=0");
                assert!(v.get("to").is_none());
            }
            _ => panic!(),
        }
        // ping → pong
        assert!(matches!(
            handle_client_message(&peers, "pabcde", &serde_json::json!({"type": "ping"})),
            ServerAction::Send { .. }
        ));
        // 不存在的对端
        assert!(matches!(
            handle_client_message(
                &peers,
                "h",
                &serde_json::json!({"type": "x", "to": "pzzzzz"})
            ),
            ServerAction::Error { .. }
        ));
        // 没有 to
        assert!(matches!(
            handle_client_message(&peers, "h", &serde_json::json!({"type": "x"})),
            ServerAction::Error { .. }
        ));
    }

    #[test]
    fn rate_window() {
        let mut s = RateState::default();
        for i in 1..=RATE_MESSAGES_PER_SECOND {
            assert!(
                s.allow(1000, RATE_MESSAGES_PER_SECOND, RATE_WINDOW_MS),
                "第 {i} 条应该放行"
            );
        }
        assert!(!s.allow(1500, RATE_MESSAGES_PER_SECOND, RATE_WINDOW_MS));
        assert!(
            s.allow(2001, RATE_MESSAGES_PER_SECOND, RATE_WINDOW_MS),
            "跨过窗口重新计数"
        );
    }
}

// DataChannel 消息（PROTOCOL.md 第 5–12 节）的校验与构造，以及协议里写明的数值。
// 是 p2p-screen `src/shared/protocol.js` 的移植；未知字段忽略，未知 type 由调用者回
// error(unsupported)，字段缺失或类型不对回 error(bad-request)，枚举里未知的取值按默认值处理。
//
// Rust 侧的实现比 JS 简单：字符串本来就是 UTF-8，不存在落单代理项，JSON 解析时已排除。

use serde::Serialize;
use serde_json::Value;

pub const PROTOCOL: u32 = 2;
pub const APP: &str = "pixie/1.1.15";
pub const MAX_DC_BYTES: usize = 8192;
// 第 6 节：配对
pub const MIN_PAIR_START_INTERVAL_MS: u64 = 500;
pub const PAIR_CONFIRM_TIMEOUT_MS: u64 = 10_000;
pub const MAX_FAILURES_PER_CONNECTION: u32 = 5;
pub const MAX_DEVICES: usize = 4;
pub const MAX_UNPAIRED: usize = 4;
pub const MAX_UNPAIRED_UNTICKETED: usize = 2;
pub const REPLACE_PROTECT_MS: i64 = 30_000;
pub const UNPAIRED_TIMEOUT_MS: u64 = 60_000;
// 第 3、4 节：建连。LAN 直连几秒内就能开 DC；走 TURN 中继时（免费公共 TURN、跨境路径），
// 分配 + 校验对可能要 25~40s，15s 会把还差 1s 就成功的连接掐死（2026-12-27 同机冒烟实测）。
pub const CONNECT_TIMEOUT_MS: u64 = 60_000;
pub const MAX_CANDIDATES: usize = 64;
pub const MAX_CANDIDATE_BYTES: usize = 1024;
// 第 13 节：输入
pub const RATE_PER_SECOND: u32 = 500;
pub const RATE_BURST: u32 = 100;
pub const QUEUE_LIMIT: usize = 2000;
pub const IDLE_RELEASE_MS: u64 = 10_000;
pub const MAX_TEXT_CODEPOINTS: usize = 512;
pub const MAX_CLIPBOARD_CODEPOINTS: usize = 8192;
pub const MAX_DELTA: f64 = 10_000.0;
pub const MAX_NAME_CHARS: usize = 64;
// 第 8.3 节：上报的画面尺寸和帧率上限的合理范围
pub const MAX_VIDEO_DIMENSION: u32 = 16384;
pub const MAX_VIDEO_FPS: u32 = 240;
pub const MAX_VIDEO_LEVELS: u32 = 8;

pub const BUTTONS: [&str; 3] = ["left", "middle", "right"];
pub const MODS: [&str; 4] = ["shift", "ctrl", "alt", "meta"];
pub const WHEEL_PHASES: [&str; 4] = ["begin", "change", "end", "momentum"];
pub const QUALITY_LEVELS: [&str; 4] = ["auto", "high", "medium", "low"];
pub const FEATURES: [&str; 4] = ["clipboard", "quality", "display", "files"];
/// 未配对的连接只处理这几种消息（第 5 节）。其中 ping 不回应（7.11）。
pub const PRE_PAIR_TYPES: [&str; 5] = ["hello", "pair-start", "pair-confirm", "bye", "ping"];
/// 限流时只有这三种会被丢弃（第 13 节）。
pub const DROPPABLE_TYPES: [&str; 3] = ["move", "move-rel", "wheel"];

// ── 字符串清洗 ────────────────────────────────────────────────────────────

/// 要显示的文字（设备名、客户端标识）：C0、DEL、C1 控制字符，双向控制符
/// （U+202A–U+202E、U+2066–U+2069）都去掉（7.1），最多 max_chars 个字符。
pub fn clean_label(value: &str, max_chars: usize) -> String {
    value
        .chars()
        .filter(|c| {
            let u = *c as u32;
            !(u <= 0x1f
                || u == 0x7f
                || (0x80..=0x9f).contains(&u)
                || (0x202a..=0x202e).contains(&u)
                || (0x2066..=0x2069).contains(&u))
        })
        .take(max_chars)
        .collect()
}

/// text 消息里要丢弃的字符（7.8）：\t、\n、\r 以外的 C0，DEL，C1，U+202D、U+202E。
/// 其余双向控制符（U+202A–U+202C、U+2066–U+2069）是 RTL 文字正常需要的，保留。
pub fn clean_text(text: &str) -> String {
    text.chars()
        .filter(|c| {
            let u = *c as u32;
            !(u <= 0x1f && *c != '\t' && *c != '\n' && *c != '\r'
                || u == 0x7f
                || (0x80..=0x9f).contains(&u)
                || u == 0x202d
                || u == 0x202e)
        })
        .collect()
}

pub fn utf8_length(text: &str) -> usize {
    text.len()
}

pub fn codepoints(text: &str) -> usize {
    text.chars().count()
}

// ── 消息校验 ──────────────────────────────────────────────────────────────

/// 校验结果：`Known` 是一条形状合法的消息；`Unknown` 是宿主不认识的 type
/// （由调用者决定回 error(unsupported) 还是忽略）；`Err` 回 error(code)。
pub enum ValidateOutcome {
    Known(DcMessage),
    Unknown,
    Err {
        code: &'static str,
        message: String,
    },
    /// 比 v2 低的 proto：结束连接（bye unsupported-version）。
    UnsupportedVersion,
}

/// 手机 → 宿主的 DataChannel 消息（校验后的规范形状）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum DcMessage {
    #[serde(rename = "hello")]
    Hello {
        name: String,
        client: String,
        proto: u32,
        features: Vec<String>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        clipboard_push: bool,
    },
    #[serde(rename = "pair-start")]
    PairStart {
        method: String,
        a: String,
    },
    #[serde(rename = "pair-confirm")]
    PairConfirm {
        m1: String,
    },
    #[serde(rename = "move")]
    Move {
        x: f64,
        y: f64,
    },
    #[serde(rename = "move-rel")]
    MoveRel {
        dx: f64,
        dy: f64,
    },
    #[serde(rename = "button")]
    Button {
        button: String,
        down: bool,
        count: u32,
        mods: Vec<String>,
    },
    #[serde(rename = "wheel")]
    Wheel {
        dx: f64,
        dy: f64,
        phase: String,
    },
    #[serde(rename = "key")]
    Key {
        key: String,
        down: bool,
        mods: Vec<String>,
    },
    #[serde(rename = "text")]
    Text {
        text: String,
    },
    #[serde(rename = "modifier")]
    Modifier {
        #[serde(rename = "mod")]
        mod_: String,
        down: bool,
    },
    Release,
    #[serde(rename = "ping")]
    Ping {
        #[serde(skip_serializing_if = "Option::is_none")]
        ts: Option<f64>,
    },
    #[serde(rename = "clipboard")]
    Clipboard {
        text: String,
    },
    #[serde(rename = "clipboard-sync")]
    ClipboardSync {
        on: bool,
    },
    #[serde(rename = "quality")]
    Quality {
        level: String,
    },
    #[serde(rename = "set-display")]
    SetDisplay {
        index: u32,
    },
    #[serde(rename = "bye")]
    Bye {
        reason: String,
    },
}

pub fn is_key_name(name: &str) -> bool {
    key_code(name).is_some()
}

/// 协议第 11 节的按键名称表 → macOS 虚拟键码（US ANSI 布局，kVK_* 常量，
/// 取自 HIToolbox Events.h，与宿主 Swift 辅助进程使用的常量同源）。
pub fn key_code(name: &str) -> Option<u8> {
    Some(match name {
        "a" => 0x00,
        "b" => 0x0b,
        "c" => 0x08,
        "d" => 0x02,
        "e" => 0x0e,
        "f" => 0x03,
        "g" => 0x05,
        "h" => 0x04,
        "i" => 0x22,
        "j" => 0x26,
        "k" => 0x28,
        "l" => 0x25,
        "m" => 0x2e,
        "n" => 0x2d,
        "o" => 0x1f,
        "p" => 0x23,
        "q" => 0x0c,
        "r" => 0x0f,
        "s" => 0x01,
        "t" => 0x11,
        "u" => 0x20,
        "v" => 0x09,
        "w" => 0x0d,
        "x" => 0x07,
        "y" => 0x10,
        "z" => 0x06,
        "0" => 0x1d,
        "1" => 0x12,
        "2" => 0x13,
        "3" => 0x14,
        "4" => 0x15,
        "5" => 0x17,
        "6" => 0x16,
        "7" => 0x1a,
        "8" => 0x1c,
        "9" => 0x19,
        "f1" => 0x7a,
        "f2" => 0x78,
        "f3" => 0x63,
        "f4" => 0x76,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f8" => 0x64,
        "f9" => 0x65,
        "f10" => 0x6d,
        "f11" => 0x67,
        "f12" => 0x6f,
        "space" => 0x31,
        "enter" => 0x24,
        "tab" => 0x30,
        "backspace" => 0x33,
        "delete" => 0x75,
        "escape" => 0x35,
        "capslock" => 0x39,
        "insert" => 0x72,
        "left" => 0x7b,
        "up" => 0x7e,
        "right" => 0x7c,
        "down" => 0x7d,
        "home" => 0x73,
        "end" => 0x77,
        "pageup" => 0x74,
        "pagedown" => 0x79,
        "backquote" => 0x32,
        "minus" => 0x1b,
        "equal" => 0x18,
        "bracketleft" => 0x21,
        "bracketright" => 0x1e,
        "backslash" => 0x2a,
        "semicolon" => 0x29,
        "quote" => 0x27,
        "comma" => 0x2b,
        "period" => 0x2f,
        "slash" => 0x2c,
        _ => return None,
    })
}

/// 全部合法按键名（与 key_code 一一对应；测试里核对数量）。
pub const KEY_NAMES: [&str; 60] = [
    "a",
    "b",
    "c",
    "d",
    "e",
    "f",
    "g",
    "h",
    "i",
    "j",
    "k",
    "l",
    "m",
    "n",
    "o",
    "p",
    "q",
    "r",
    "s",
    "t",
    "u",
    "v",
    "w",
    "x",
    "y",
    "z",
    "0",
    "1",
    "2",
    "3",
    "4",
    "5",
    "6",
    "7",
    "8",
    "9",
    "f1",
    "f2",
    "f3",
    "f4",
    "f5",
    "f6",
    "f7",
    "f8",
    "f9",
    "f10",
    "f11",
    "f12",
    "space",
    "enter",
    "tab",
    "backspace",
    "delete",
    "escape",
    "capslock",
    "insert",
    "left",
    "up",
    "right",
    "down",
];

fn clamp_f(v: f64, lo: f64, hi: f64) -> f64 {
    v.max(lo).min(hi)
}

fn clean_mods(v: Option<&Value>) -> Option<Vec<String>> {
    match v {
        None | Some(Value::Null) => Some(vec![]),
        Some(Value::Array(list)) => {
            let present: Vec<String> = list
                .iter()
                .filter_map(|m| m.as_str())
                .filter(|m| MODS.contains(m))
                .map(String::from)
                .collect();
            // 去重、按固定顺序排列
            Some(
                MODS.iter()
                    .filter(|m| present.contains(&m.to_string()))
                    .map(|m| m.to_string())
                    .collect(),
            )
        }
        Some(_) => None,
    }
}

fn bad(message: impl Into<String>) -> ValidateOutcome {
    ValidateOutcome::Err {
        code: "bad-request",
        message: message.into(),
    }
}

fn finite(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|n| n.is_finite())
}

/// 校验一条手机 → 宿主的消息（JSON 已解析）。
pub fn validate(v: &Value) -> ValidateOutcome {
    let Some(obj) = v.as_object() else {
        return bad("message must be an object with a type");
    };
    let Some(mtype) = obj.get("type").and_then(Value::as_str) else {
        return bad("message must be an object with a type");
    };
    match mtype {
        "hello" => {
            let proto = match obj.get("proto").and_then(Value::as_f64) {
                Some(n) if n.is_finite() => n as u32,
                _ => 0,
            };
            if proto < PROTOCOL {
                return ValidateOutcome::UnsupportedVersion;
            }
            let features: Vec<String> = obj
                .get("features")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .take(32)
                        .map(|f| clean_label(f, 32))
                        .filter(|f| !f.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let clipboard_push = obj.get("clipboardPush") == Some(&Value::Bool(true));
            ValidateOutcome::Known(DcMessage::Hello {
                name: obj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|n| clean_label(n, MAX_NAME_CHARS))
                    .unwrap_or_default(),
                client: obj
                    .get("client")
                    .and_then(Value::as_str)
                    .map(|c| clean_label(c, MAX_NAME_CHARS))
                    .unwrap_or_default(),
                proto,
                features,
                clipboard_push,
            })
        }
        "pair" => ValidateOutcome::Err {
            code: "unsupported-version",
            message: "pair is not supported in protocol 2; use pair-start".into(),
        },
        "pair-start" => {
            let method = obj.get("method").and_then(Value::as_str);
            if method != Some("code") && method != Some("token") {
                return bad("method must be code or token");
            }
            let Some(a) = obj.get("a").and_then(Value::as_str) else {
                return bad("a must be 256 bytes of base64url (342 characters)");
            };
            if !srp_public_valid(a) {
                return bad("a must be 256 bytes of base64url (342 characters)");
            }
            ValidateOutcome::Known(DcMessage::PairStart {
                method: method.unwrap().into(),
                a: a.into(),
            })
        }
        "pair-confirm" => {
            let Some(m1) = obj.get("m1").and_then(Value::as_str) else {
                return bad("m1 must be 32 bytes of base64url (43 characters)");
            };
            if !srp_proof_valid(m1) {
                return bad("m1 must be 32 bytes of base64url (43 characters)");
            }
            ValidateOutcome::Known(DcMessage::PairConfirm { m1: m1.into() })
        }
        "move" => {
            let (Some(x), Some(y)) = (finite(obj.get("x")), finite(obj.get("y"))) else {
                return bad("move needs finite x and y");
            };
            ValidateOutcome::Known(DcMessage::Move {
                x: clamp_f(x, 0.0, 1.0),
                y: clamp_f(y, 0.0, 1.0),
            })
        }
        "move-rel" => {
            let (Some(dx), Some(dy)) = (finite(obj.get("dx")), finite(obj.get("dy"))) else {
                return bad("move-rel needs finite dx and dy");
            };
            if dx.abs() > MAX_DELTA || dy.abs() > MAX_DELTA {
                return bad("move-rel delta too large");
            }
            ValidateOutcome::Known(DcMessage::MoveRel { dx, dy })
        }
        "button" => {
            let Some(button) = obj
                .get("button")
                .and_then(Value::as_str)
                .filter(|b| BUTTONS.contains(b))
            else {
                return bad("unknown button");
            };
            let Some(down) = obj.get("down").and_then(Value::as_bool) else {
                return bad("button needs down: boolean");
            };
            let Some(mods) = clean_mods(obj.get("mods")) else {
                return bad("mods must be an array");
            };
            let count = obj
                .get("count")
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite())
                .map(|n| (n.floor() as i64).clamp(1, 3) as u32)
                .unwrap_or(1);
            ValidateOutcome::Known(DcMessage::Button {
                button: button.into(),
                down,
                count,
                mods,
            })
        }
        "wheel" => {
            let (Some(dx), Some(dy)) = (finite(obj.get("dx")), finite(obj.get("dy"))) else {
                return bad("wheel needs finite dx and dy");
            };
            if dx.abs() > MAX_DELTA || dy.abs() > MAX_DELTA {
                return bad("wheel delta too large");
            }
            let phase = obj
                .get("phase")
                .and_then(Value::as_str)
                .filter(|p| WHEEL_PHASES.contains(p))
                .unwrap_or("change");
            ValidateOutcome::Known(DcMessage::Wheel {
                dx,
                dy,
                phase: phase.into(),
            })
        }
        "key" => {
            let Some(key) = obj
                .get("key")
                .and_then(Value::as_str)
                .filter(|k| is_key_name(k))
            else {
                return ValidateOutcome::Err {
                    code: "unsupported",
                    message: format!("unknown key: {}", truncate_str(obj.get("key"), 32)),
                };
            };
            let Some(down) = obj.get("down").and_then(Value::as_bool) else {
                return bad("key needs down: boolean");
            };
            let Some(mods) = clean_mods(obj.get("mods")) else {
                return bad("mods must be an array");
            };
            ValidateOutcome::Known(DcMessage::Key {
                key: key.into(),
                down,
                mods,
            })
        }
        "text" => {
            let Some(text) = obj.get("text").and_then(Value::as_str) else {
                return bad("text must be a string");
            };
            if codepoints(text) > MAX_TEXT_CODEPOINTS {
                return bad("text too long");
            }
            ValidateOutcome::Known(DcMessage::Text {
                text: clean_text(text),
            })
        }
        "modifier" => {
            let Some(mod_) = obj
                .get("mod")
                .and_then(Value::as_str)
                .filter(|m| MODS.contains(m))
            else {
                return ValidateOutcome::Err {
                    code: "unsupported",
                    message: format!("unknown modifier: {}", truncate_str(obj.get("mod"), 32)),
                };
            };
            let Some(down) = obj.get("down").and_then(Value::as_bool) else {
                return bad("modifier needs down: boolean");
            };
            ValidateOutcome::Known(DcMessage::Modifier {
                mod_: mod_.into(),
                down,
            })
        }
        "release" => ValidateOutcome::Known(DcMessage::Release),
        "ping" => ValidateOutcome::Known(DcMessage::Ping {
            ts: finite(obj.get("ts")),
        }),
        "clipboard" => {
            let Some(text) = obj.get("text").and_then(Value::as_str) else {
                return bad("clipboard text must be a string");
            };
            if codepoints(text) > MAX_CLIPBOARD_CODEPOINTS {
                return bad("clipboard text too long");
            }
            ValidateOutcome::Known(DcMessage::Clipboard {
                text: text.to_string(),
            })
        }
        "clipboard-sync" => {
            let Some(on) = obj.get("on").and_then(Value::as_bool) else {
                return bad("clipboard-sync needs on: boolean");
            };
            ValidateOutcome::Known(DcMessage::ClipboardSync { on })
        }
        "quality" => {
            let level = obj
                .get("level")
                .and_then(Value::as_str)
                .filter(|l| QUALITY_LEVELS.contains(l))
                .unwrap_or("auto");
            ValidateOutcome::Known(DcMessage::Quality {
                level: level.into(),
            })
        }
        "set-display" => {
            let Some(index) = obj
                .get("index")
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite() && *n >= 0.0 && n.floor() == *n)
            else {
                return bad("set-display needs a non-negative integer index");
            };
            ValidateOutcome::Known(DcMessage::SetDisplay {
                index: index as u32,
            })
        }
        "bye" => ValidateOutcome::Known(DcMessage::Bye {
            reason: obj
                .get("reason")
                .and_then(Value::as_str)
                .map(|r| clean_label(r, 64))
                .unwrap_or_default(),
        }),
        _ => ValidateOutcome::Unknown,
    }
}

fn truncate_str(v: Option<&Value>, max: usize) -> String {
    v.map(Value::to_string)
        .unwrap_or_else(|| "null".into())
        .chars()
        .take(max)
        .collect()
}

fn b64url_charset_ok(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn srp_public_valid(s: &str) -> bool {
    s.len() == 342 && b64url_charset_ok(s)
}

fn srp_proof_valid(s: &str) -> bool {
    s.len() == 43 && b64url_charset_ok(s)
}

// ── SDP 里的 DTLS 指纹（第 4 节）─────────────────────────────────────────

/// SDP 里所有 a=fingerprint 行必须逐字节相同且为 sha-256、32 字节，取这个值；
/// 否则返回 None，配对无法完成。为什么不能只取第一行见 PROTOCOL.md 第 4 节
///（会话级插一行不同指纹的中间人）。
pub fn dtls_fingerprint(sdp: &str) -> Option<String> {
    let mut found: Option<String> = None;
    for raw in sdp.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        // 属性行是「a=名字:值」；名字不区分大小写（宁可认错也不放过）
        let Some(rest) = line.trim_start_matches([' ', '\t']).strip_prefix("a=") else {
            continue;
        };
        let Some(colon) = rest.find(':') else {
            continue;
        };
        let name = rest[..colon].to_ascii_lowercase();
        if name != "fingerprint" {
            continue;
        }
        // ^a=fingerprint:([^ \t]+)[ \t]+([0-9A-Fa-f:]+)[ \t]*$
        let value = &rest[colon + 1..];
        let space_at = value.find([' ', '\t'])?;
        let (algo, hex_part_raw) = value.split_at(space_at);
        let hex_part = hex_part_raw.trim_matches(|c: char| c == ' ' || c == '\t');
        if hex_part.is_empty() || hex_part.contains([' ', '\t']) {
            return None;
        }
        if !algo.eq_ignore_ascii_case("sha-256") {
            return None;
        }
        let hex: String = hex_part.chars().filter(|c| *c != ':').collect();
        if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let lower = hex.to_ascii_lowercase();
        match &found {
            None => found = Some(lower),
            Some(prev) if *prev != lower => return None,
            _ => {}
        }
    }
    found
}

// ── 信令 candidate 校验（第 3.2 节）──────────────────────────────────────

/// candidate 消息合不合形状和大小（数量上限由调用方按会话计数）。
/// 结束标记（candidate: null）不算候选，不转发。
pub fn valid_candidate(msg: &Value) -> bool {
    let Some(obj) = msg.as_object() else {
        return false;
    };
    let Some(candidate) = obj.get("candidate").and_then(Value::as_str) else {
        return false;
    };
    if candidate.is_empty() || candidate.len() > MAX_CANDIDATE_BYTES {
        return false;
    }
    if let Some(mid) = obj.get("sdpMid") {
        if !mid.is_null() && mid.as_str().is_none() {
            return false;
        }
    }
    if let Some(idx) = obj.get("sdpMLineIndex") {
        if !idx.is_null() && idx.as_u64().is_none() {
            return false;
        }
    }
    true
}

// ── 宿主 → 手机消息的构造 ────────────────────────────────────────────────

/// 宿主 → 手机消息（序列化时 `mod_` 写成 `mod`）。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum HostMessage {
    #[serde(rename = "paired")]
    Paired {
        proto: u32,
        m2: String,
        session: String,
        control: bool,
        features: Vec<String>,
        host: Value,
    },
    #[serde(rename = "pair-srp")]
    PairSrp {
        method: String,
        salt: String,
        b: String,
    },
    #[serde(rename = "pair-failed")]
    PairFailed {
        reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        attempts_left: Option<u32>,
    },
    #[serde(rename = "host-state")]
    HostState {
        #[serde(flatten)]
        state: Value,
    },
    #[serde(rename = "focus")]
    Focus { state: String, secure: bool },
    #[serde(rename = "bye")]
    Bye { reason: String },
    #[serde(rename = "error")]
    Error {
        code: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    #[serde(rename = "pong")]
    Pong {
        #[serde(skip_serializing_if = "Option::is_none")]
        ts: Option<f64>,
    },
    #[serde(rename = "modifier")]
    Modifier {
        #[serde(rename = "mod")]
        mod_: String,
        down: bool,
    },
    #[serde(rename = "video")]
    Video { width: u32, height: u32, fps: u32 },
    /// 第 9.1/9.5 节：电脑剪贴板（推送或 filex 之外的直发）。
    #[serde(rename = "clipboard")]
    ClipboardPush { text: String },
}

impl HostMessage {
    /// error(code, message) 通知。
    pub fn error(code: &str, message: &str) -> Self {
        Self::Error {
            code: code.to_string(),
            message: Some(message.to_string()),
        }
    }

    /// 序列化成 DataChannel 文本帧；超过 8 KiB 上限返回 Err。
    pub fn encode(&self) -> Result<String, String> {
        let text = serde_json::to_string(self).map_err(|e| e.to_string())?;
        if utf8_length(&text) > MAX_DC_BYTES {
            return Err("message too large for DataChannel".into());
        }
        Ok(text)
    }
}

// 第 10 节：归一化坐标 → 被采显示器里的点，再换到宿主全局坐标。
// x = 1 是最后一列（width - 1）：落在黑边里的触摸会被夹进显示器内，
// 如果 1 换算成 width，多显示器的 Mac 上会点到旁边的显示器。
pub fn to_display_point(x: f64, y: f64, display: &DisplayGeom) -> (i64, i64) {
    let px = display.x as f64 + clamp_f(x, 0.0, 1.0) * display.width as f64;
    let py = display.y as f64 + clamp_f(y, 0.0, 1.0) * display.height as f64;
    (
        (px.round() as i64).min(display.x + display.width as i64 - 1),
        (py.round() as i64).min(display.y + display.height as i64 - 1),
    )
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayGeom {
    pub x: i64,
    pub y: i64,
    pub width: u32,
    pub height: u32,
}

// ── 序列化修正：Modifier 的 mod_ → mod ──────────────────────────────────

// （通过 HostMessage/DcMessage 各自 Serialize 实现里手写的字段名完成，见下方 tests。）

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hello_shapes() {
        let out = validate(
            &json!({"type":"hello","name":"手机","client":"p2p-screen/0.2.5","proto":2,"features":["clipboard","quality","display","files","zzz"],"clipboardPush":true}),
        );
        match out {
            ValidateOutcome::Known(DcMessage::Hello {
                name,
                client,
                features,
                clipboard_push,
                ..
            }) => {
                assert_eq!(name, "手机");
                assert_eq!(client, "p2p-screen/0.2.5");
                // 未知 feature 字符串保留（宿主稍后取交集，行为与 JS 一致）
                assert_eq!(
                    features,
                    vec!["clipboard", "quality", "display", "files", "zzz"]
                );
                assert!(clipboard_push);
            }
            _ => panic!("expected hello"),
        }
        // 低版本
        assert!(matches!(
            validate(&json!({"type":"hello","proto":1})),
            ValidateOutcome::UnsupportedVersion
        ));
        // 无 clipboardPush 字段时不产出该字段
        match validate(&json!({"type":"hello","proto":2})) {
            ValidateOutcome::Known(m) => {
                let s = serde_json::to_string(&m).unwrap();
                assert!(!s.contains("clipboardPush"));
                assert!(!s.contains("clipboard_push"));
            }
            _ => panic!(),
        }
    }

    #[test]
    fn input_shapes() {
        assert!(matches!(
            validate(&json!({"type":"move","x":0.5,"y":2})),
            ValidateOutcome::Known(DcMessage::Move { x: 0.5, y: 1.0 })
        ));
        assert!(matches!(
            validate(&json!({"type":"move","x":"a","y":0.5})),
            ValidateOutcome::Err {
                code: "bad-request",
                ..
            }
        ));
        assert!(matches!(
            validate(&json!({"type":"move-rel","dx":1e9,"dy":0})),
            ValidateOutcome::Err {
                code: "bad-request",
                ..
            }
        ));
        // count 夹取 1..=3
        match validate(
            &json!({"type":"button","button":"left","down":true,"count":9,"mods":["zzz","shift","shift"]}),
        ) {
            ValidateOutcome::Known(DcMessage::Button { count, mods, .. }) => {
                assert_eq!(count, 3);
                assert_eq!(mods, vec!["shift"]);
            }
            _ => panic!(),
        }
        // 未知按键是 unsupported 而不是 bad-request
        assert!(matches!(
            validate(&json!({"type":"key","key":"f13","down":true})),
            ValidateOutcome::Err {
                code: "unsupported",
                ..
            }
        ));
        assert!(matches!(
            validate(&json!({"type":"key","key":"f12","down":true,"mods":["ctrl"]})),
            ValidateOutcome::Known(DcMessage::Key { mods, .. }) if mods == vec!["ctrl"]
        ));
    }

    #[test]
    fn text_cleaning() {
        // \t 保留，\u0000 和 DEL 丢弃，U+202D 丢弃
        match validate(&json!({"type":"text","text":"a\u{0}b\tc\u{7f}d\u{202d}e\u{202b}f"})) {
            ValidateOutcome::Known(DcMessage::Text { text }) => {
                assert_eq!(text, "ab\tcde\u{202b}f")
            }
            _ => panic!(),
        }
        assert!(matches!(
            validate(&json!({"type":"text","text":"好".repeat(513)})),
            ValidateOutcome::Err {
                code: "bad-request",
                ..
            }
        ));
    }

    #[test]
    fn label_cleaning() {
        assert_eq!(clean_label("a\u{7f}b\u{202e}c\u{2066}d", 64), "abcd");
        assert_eq!(clean_label("0123456789", 3), "012");
    }

    #[test]
    fn dtls_fp() {
        let fp = "AB:CD:01:02:03:04:05:06:07:08:09:0a:0b:0c:0d:0e:0f:10:11:12:13:14:15:16:17:18:19:1a:1b:1c:1d:1e";
        let sdp = format!("v=0\r\na=fingerprint:sha-256 {fp}\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=fingerprint:sha-256 {fp}\r\n");
        assert_eq!(
            dtls_fingerprint(&sdp),
            Some(fp.replace(':', "").to_ascii_lowercase())
        );
        // 会话级和 m= 段不一致：null
        let sdp2 = format!("v=0\r\na=fingerprint:sha-256 {fp}\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=fingerprint:sha-256 {}\r\n", "ee".repeat(32));
        assert_eq!(dtls_fingerprint(&sdp2), None);
        // 不是 sha-256：null
        let sdp3 = format!("v=0\r\na=fingerprint:sha-1 {fp}\r\n");
        assert_eq!(dtls_fingerprint(&sdp3), None);
        // 长度不对：null
        let sdp4 = "v=0\r\na=fingerprint:sha-256 AA:BB\r\n";
        assert_eq!(dtls_fingerprint(sdp4), None);
        // 没有 fingerprint 行：null
        assert_eq!(dtls_fingerprint("v=0\r\nm=video 9\r\n"), None);
    }

    #[test]
    fn candidates() {
        assert!(valid_candidate(
            &json!({"candidate":"candidate:1 1 UDP 123 1.2.3.4 5 typ host","sdpMid":"0","sdpMLineIndex":0})
        ));
        assert!(!valid_candidate(
            &json!({"candidate":"candidate:1 1 UDP 123 1.2.3.4 5 typ host","sdpMid":3})
        ));
        assert!(!valid_candidate(&json!({"candidate":"x".repeat(1100)})));
    }

    #[test]
    fn display_point() {
        // x=1 落在最后一列而不是下一块显示器
        let geom = DisplayGeom {
            x: 100,
            y: 50,
            width: 1000,
            height: 500,
        };
        assert_eq!(to_display_point(0.0, 0.0, &geom), (100, 50));
        assert_eq!(to_display_point(1.0, 1.0, &geom), (1099, 549));
        assert_eq!(to_display_point(0.5, 0.5, &geom), (600, 300));
        // 黑边夹取
        assert_eq!(to_display_point(-3.0, 5.0, &geom), (100, 549));
    }

    #[test]
    fn host_message_encoding() {
        let msg = HostMessage::Modifier {
            mod_: "ctrl".into(),
            down: true,
        };
        let s = msg.encode().unwrap();
        assert!(s.contains("\"mod\":\"ctrl\""), "字段名必须是 mod: {s}");
        assert!(s.contains("\"type\":\"modifier\""), "序列化结果: {s}");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "modifier");
        assert_eq!(v["mod"], "ctrl");
    }

    #[test]
    fn paired_encoding() {
        let msg = HostMessage::Paired {
            proto: 2,
            m2: "M2".into(),
            session: "abc123".into(),
            control: true,
            features: FEATURES.iter().map(|s| s.to_string()).collect(),
            host: json!({"name":"Mac","os":"macOS","osVersion":"14.0","app":"pixie","display":{"width":1920,"height":1080,"scale":2.0},"displays":[]}),
        };
        let s = msg.encode().unwrap();
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["proto"], 2);
        assert_eq!(v["features"][0], "clipboard");
        assert_eq!(v["host"]["name"], "Mac");
    }

    #[test]
    fn pre_pair_and_droppable() {
        assert_eq!(
            PRE_PAIR_TYPES,
            ["hello", "pair-start", "pair-confirm", "bye", "ping"]
        );
        assert_eq!(DROPPABLE_TYPES, ["move", "move-rel", "wheel"]);
    }
}

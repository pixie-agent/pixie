//! 配对（PROTOCOL.md 第 6 节）：配对码和配对令牌的保管、SRP 的宿主一侧、防暴力破解。
//!
//! p2p-screen `src/main/pairing.js` 的 Rust 移植。两个秘密、它们的盐和验证子只存在于
//! 宿主进程内部：手机用 SRP 证明自己掌握其中一个，宿主同时向手机证明（m2）。

use std::time::{SystemTime, UNIX_EPOCH};

use num_bigint::BigUint;
use rand::RngCore;

use super::protocol::{
    MAX_FAILURES_PER_CONNECTION, MIN_PAIR_START_INTERVAL_MS, PAIR_CONFIRM_TIMEOUT_MS,
};
use super::srp;

/// 配对码只有 6 位，能被猜：只对 method:"code" 统计失败并暂停（令牌 128 位猜不出来，不锁）。
pub const CODE_WINDOW_MS: u64 = 5 * 60 * 1000;
pub const CODE_MAX_FAILURES: usize = 20;
pub const LOCK_BASE_MS: u64 = 5 * 60 * 1000;
pub const LOCK_MAX_MS: u64 = 60 * 60 * 1000;
/// 1 小时内每再暂停一次，时长加倍：5、10、20、40、60 分钟。
pub const LOCK_ESCALATION_WINDOW_MS: u64 = 60 * 60 * 1000;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn random_code() -> String {
    let mut buf = [0u8; 4];
    rand::rng().fill_bytes(&mut buf);
    let n = u32::from_be_bytes(buf) % 1_000_000;
    format!("{n:06}")
}

fn random_token() -> String {
    let mut buf = [0u8; 16];
    rand::rng().fill_bytes(&mut buf);
    srp::base64url_encode(&buf)
}

#[derive(Clone)]
#[allow(dead_code)] // password 字段是 SRP 身份的一部分，协议形状如此
struct Secret {
    password: String,
    salt: String,
    verifier: BigUint,
}

/// 一条连接自己的配对状态（`Pairing::new_connection()`）。
#[derive(Default)]
pub struct ConnPairing {
    pub failures: u32,
    last_start: i64,
    exhausted: bool,
    pending: Option<PendingPair>,
    pub started_at: u64,
}

struct PendingPair {
    method: &'static str,
    a: String,
    b: BigUint,
    b_pub: BigUint,
    verifier: BigUint,
    salt: String,
    started_at: u64,
    generation: u64,
}

#[derive(Debug)]
/// pair-start 的结果。
pub enum StartResult {
    /// 回 pair-srp。
    Srp {
        method: &'static str,
        salt: String,
        b: String,
    },
    /// 回 pair-failed；bye 不为空时随后结束连接。
    Failed {
        reason: &'static str,
        attempts_left: u32,
        bye: Option<&'static str>,
    },
    /// 回 error(bad-request)。
    BadRequest { message: String },
}

#[derive(Debug)]
/// pair-confirm 的结果。
pub enum ConfirmResult {
    /// 配对成功；m2 是要发回手机的证明（base64url）。
    Paired {
        method: &'static str,
        m2: String,
        session: String,
    },
    Failed {
        reason: &'static str,
        attempts_left: u32,
        bye: Option<&'static str>,
    },
    BadRequest {
        message: String,
    },
    /// 没有进行中的配对、已超时、或秘密已经更换：不回应，也不计失败。
    Ignored,
}

#[derive(Clone)]
pub struct Pairing {
    code: String,
    token: String,
    code_secret: Secret,
    token_secret: Secret,
    /// 每次更换秘密加一：进行中的配对随之作废。
    generation: u64,
    rotations: u32,
    code_failures: Vec<u64>,
    code_locked_until: u64,
    last_lock_at: i64,
    lock_level: u32,
}

impl Pairing {
    /// 生成新的配对码和令牌（各带一个新的盐和验证子）。
    /// 旧的立即失效，进行中的配对作废；已配对的设备不受影响。
    pub fn new() -> Self {
        let mut p = Self {
            code: String::new(),
            token: String::new(),
            code_secret: Secret {
                password: String::new(),
                salt: String::new(),
                verifier: BigUint::from(0u32),
            },
            token_secret: Secret {
                password: String::new(),
                salt: String::new(),
                verifier: BigUint::from(0u32),
            },
            generation: 0,
            rotations: 0,
            code_failures: Vec::new(),
            code_locked_until: 0,
            last_lock_at: i64::MIN,
            lock_level: 0,
        };
        p.reset();
        p
    }

    pub fn reset(&mut self) {
        self.code = random_code();
        self.token = random_token();
        let make = |password: &str| -> Secret {
            let salt = srp::new_salt();
            let verifier =
                srp::host_verifier(&salt, password).unwrap_or_else(|_| BigUint::from(0u32));
            Secret {
                password: password.to_string(),
                salt,
                verifier,
            }
        };
        self.code_secret = make(&self.code);
        self.token_secret = make(&self.token);
        self.rotations += 1;
        self.generation += 1;
    }

    /// 界面上显示成 012 345。
    pub fn code_label(&self) -> String {
        format!("{} {}", &self.code[..3], &self.code[3..])
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// 局域网的票据：手机用配对令牌算出同样的值，连信令时出示（附录 B.1）。
    pub fn ticket(&self) -> String {
        super::signal_core::ticket_for(&self.token)
    }

    pub fn is_code_locked(&self) -> bool {
        now_ms() < self.code_locked_until
    }

    pub fn lock_remaining_ms(&self) -> u64 {
        self.code_locked_until.saturating_sub(now_ms())
    }

    /// 每条新连接调用一次，得到这条连接自己的配对状态。
    pub fn new_connection(&self) -> ConnPairing {
        ConnPairing {
            failures: 0,
            last_start: i64::MIN,
            exhausted: false,
            pending: None,
            started_at: 0,
        }
    }

    /// 收到 pair-start：记下 A，生成 B，回 pair-srp。
    pub fn start(&self, conn: &mut ConnPairing, method: &str, a_b64: &str) -> StartResult {
        let now = now_ms();
        let left = || MAX_FAILURES_PER_CONNECTION.saturating_sub(conn.failures);
        if conn.exhausted {
            return StartResult::Failed {
                reason: "locked",
                attempts_left: 0,
                bye: Some("pair-lockout"),
            };
        }
        if method == "code" && self.is_code_locked() {
            return StartResult::Failed {
                reason: "locked",
                attempts_left: left(),
                bye: Some("pair-locked"),
            };
        }
        if (now as i64).saturating_sub(conn.last_start) < MIN_PAIR_START_INTERVAL_MS as i64 {
            return StartResult::Failed {
                reason: "rate-limited",
                attempts_left: left(),
                bye: None,
            };
        }
        conn.last_start = now as i64;

        let record = match method {
            "code" => &self.code_secret,
            "token" => &self.token_secret,
            _ => {
                return StartResult::BadRequest {
                    message: "method must be code or token".to_string(),
                }
            }
        };
        let a_bytes = match srp::base64url_decode(a_b64) {
            Ok(b) => b,
            Err(_) => {
                return StartResult::BadRequest {
                    message: "a is not a valid client public value".to_string(),
                }
            }
        };
        let a = srp::from_bytes(&a_bytes);
        let n = srp::group_n();
        if num_traits::Zero::is_zero(&a) || a >= n {
            return StartResult::BadRequest {
                message: "a is not a valid client public value".to_string(),
            };
        }
        let (b, b_pub) = srp::host_start(&record.verifier, None);
        // 同一条连接同一时间只有一个进行中的配对：新的 pair-start 放弃上一个。
        let b_pub_b64 =
            srp::base64url_encode(&srp::to_bytes(&b_pub, srp::GROUP_BYTES).unwrap_or_default());
        conn.pending = Some(PendingPair {
            method: if method == "code" { "code" } else { "token" },
            a: a_b64.to_string(),
            b,
            b_pub,
            verifier: record.verifier.clone(),
            salt: record.salt.clone(),
            started_at: now,
            generation: self.generation,
        });
        conn.started_at = now;
        StartResult::Srp {
            method: if method == "code" { "code" } else { "token" },
            salt: record.salt.clone(),
            b: b_pub_b64,
        }
    }

    /// 暂停接受配对码方式的配对。1 小时内反复触发的话，每次时长加倍。
    fn lock_code(&mut self, now: u64) {
        self.lock_level = if (now as i64) - self.last_lock_at < LOCK_ESCALATION_WINDOW_MS as i64 {
            self.lock_level + 1
        } else {
            1
        };
        self.code_locked_until =
            now + LOCK_MAX_MS.min(LOCK_BASE_MS * 2u64.pow(self.lock_level.saturating_sub(1)));
        self.last_lock_at = now as i64;
    }

    /// 收到 pair-confirm：比对 M1，算出 M2。
    pub fn confirm(
        &mut self,
        conn: &mut ConnPairing,
        m1_b64: &str,
        binding: &[u8],
    ) -> ConfirmResult {
        let Some(pending) = conn.pending.take() else {
            return ConfirmResult::BadRequest {
                message: "no pairing in progress".to_string(),
            };
        };
        let now = now_ms();
        if pending.generation != self.generation {
            return ConfirmResult::Ignored; // 期间重置过配对码：这一次作废
        }
        if now - pending.started_at > PAIR_CONFIRM_TIMEOUT_MS {
            return ConfirmResult::Ignored; // 超时：放弃，不计失败
        }

        let proofs = match srp::host_finish(
            &pending.verifier,
            &pending.b,
            &pending.b_pub,
            &pending.a,
            &pending.salt,
            binding,
        ) {
            Ok(p) => p,
            Err(e) => return ConfirmResult::BadRequest { message: e },
        };
        let presented = match srp::base64url_decode(m1_b64) {
            Ok(b) => b,
            Err(e) => return ConfirmResult::BadRequest { message: e },
        };
        if presented.len() == proofs.m1.len() && presented == proofs.m1 {
            let mut buf = [0u8; 5];
            rand::rng().fill_bytes(&mut buf);
            let session: String = buf.iter().map(|b| format!("{b:02x}")).collect();
            return ConfirmResult::Paired {
                method: pending.method,
                m2: srp::base64url_encode(&proofs.m2),
                session,
            };
        }

        conn.failures += 1;
        let mut bye = None;
        if pending.method == "code" {
            while let Some(&first) = self.code_failures.first() {
                if now - first <= CODE_WINDOW_MS {
                    break;
                }
                self.code_failures.remove(0);
            }
            self.code_failures.push(now);
            if self.code_failures.len() >= CODE_MAX_FAILURES {
                self.lock_code(now);
                self.code_failures.clear();
                bye = Some("pair-locked");
            }
        }
        let left = MAX_FAILURES_PER_CONNECTION.saturating_sub(conn.failures);
        if left == 0 {
            conn.exhausted = true;
            bye = bye.or(Some("pair-lockout"));
        }
        ConfirmResult::Failed {
            reason: if pending.method == "code" {
                "bad-code"
            } else {
                "bad-token"
            },
            attempts_left: left,
            bye,
        }
    }
}

impl Default for Pairing {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::srp::{channel_binding, phone_finish, phone_start, Proofs};

    fn do_pair(p: &mut Pairing, conn: &mut ConnPairing, password: &str) -> Result<Proofs, String> {
        let (a, a_pub) = phone_start(None);
        let a_b64 = srp::base64url_encode(&srp::to_bytes(&a_pub, srp::PAD_BYTES)?);
        let StartResult::Srp { salt, b, .. } = p.start(conn, "code", &a_b64) else {
            return Err("start failed".into());
        };
        let binding = channel_binding(&"aa".repeat(32), &"bb".repeat(32));
        let proofs = phone_finish(&a, &a_pub, &b, &salt, password, &binding)?;
        Ok(proofs)
    }

    #[test]
    fn pairing_roundtrip_with_correct_code() {
        let mut p = Pairing::new();
        let code = p.code().to_string();
        let mut conn = p.new_connection();
        let proofs = do_pair(&mut p, &mut conn, &code).expect("correct code should pair");
        match p.confirm(
            &mut conn,
            &srp::base64url_encode(&proofs.m1),
            &channel_binding(&"aa".repeat(32), &"bb".repeat(32)),
        ) {
            ConfirmResult::Paired {
                method,
                m2,
                session,
            } => {
                assert_eq!(method, "code");
                assert_eq!(session.len(), 10);
                assert!(!m2.is_empty());
            }
            other => panic!("期望配对成功，得到 {other:?}"),
        }
    }

    #[test]
    fn wrong_code_fails_and_counts() {
        let mut p = Pairing::new();
        let mut conn = p.new_connection();
        let proofs = do_pair(&mut p, &mut conn, "000000").expect("SRP 自己这一侧总是能算出来");
        match p.confirm(
            &mut conn,
            &srp::base64url_encode(&proofs.m1),
            &channel_binding(&"aa".repeat(32), &"bb".repeat(32)),
        ) {
            ConfirmResult::Failed {
                reason,
                attempts_left,
                bye,
            } => {
                assert_eq!(reason, "bad-code");
                assert_eq!(attempts_left, MAX_FAILURES_PER_CONNECTION - 1);
                assert_eq!(bye, None);
            }
            other => panic!("期望失败，得到 {other:?}"),
        }
    }

    #[test]
    fn exhausted_connection_locks() {
        let mut p = Pairing::new();
        let mut conn = p.new_connection();
        let binding = channel_binding(&"aa".repeat(32), &"bb".repeat(32));
        for i in 0..MAX_FAILURES_PER_CONNECTION {
            // 同一条连接的 pair-start 有 500ms 间隔限制（wall clock），歇一下再试
            std::thread::sleep(std::time::Duration::from_millis(510));
            let proofs = do_pair(&mut p, &mut conn, "000000").unwrap();
            match p.confirm(&mut conn, &srp::base64url_encode(&proofs.m1), &binding) {
                ConfirmResult::Failed {
                    attempts_left, bye, ..
                } => {
                    assert_eq!(attempts_left, MAX_FAILURES_PER_CONNECTION - i - 1);
                    if i + 1 == MAX_FAILURES_PER_CONNECTION {
                        assert_eq!(bye, Some("pair-lockout"));
                    }
                }
                other => panic!("期望失败，得到 {other:?}"),
            }
        }
        // 第 6 次 pair-start：locked + bye(pair-lockout)
        let (_a, a_pub) = phone_start(None);
        let a_b64 = srp::base64url_encode(&srp::to_bytes(&a_pub, srp::PAD_BYTES).unwrap());
        match p.start(&mut conn, "code", &a_b64) {
            StartResult::Failed {
                reason: "locked",
                attempts_left: 0,
                bye: Some("pair-lockout"),
            } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn token_pairing_works_after_reset() {
        let mut p = Pairing::new();
        let token = p.token().to_string();
        p.reset(); // 更换配对码/令牌
        let mut conn = p.new_connection();
        let (a, a_pub) = phone_start(None);
        let a_b64 = srp::base64url_encode(&srp::to_bytes(&a_pub, srp::PAD_BYTES).unwrap());
        let StartResult::Srp { salt, b, .. } = p.start(&mut conn, "token", &a_b64) else {
            panic!("token 配对应当被接受");
        };
        let binding = channel_binding(&"aa".repeat(32), &"bb".repeat(32));
        // reset 换掉了令牌：旧令牌配不上
        let proofs = phone_finish(&a, &a_pub, &b, &salt, &token, &binding).unwrap();
        assert!(matches!(
            p.confirm(&mut conn, &srp::base64url_encode(&proofs.m1), &binding),
            ConfirmResult::Failed {
                reason: "bad-token",
                ..
            }
        ));
        // 新令牌可以
        let mut conn2 = p.new_connection();
        let (a2, a2_pub) = phone_start(None);
        let a2_b64 = srp::base64url_encode(&srp::to_bytes(&a2_pub, srp::PAD_BYTES).unwrap());
        let StartResult::Srp {
            salt: salt2, b: b2, ..
        } = p.start(&mut conn2, "token", &a2_b64)
        else {
            panic!();
        };
        let proofs2 = phone_finish(&a2, &a2_pub, &b2, &salt2, p.token(), &binding).unwrap();
        assert!(matches!(
            p.confirm(&mut conn2, &srp::base64url_encode(&proofs2.m1), &binding),
            ConfirmResult::Paired {
                method: "token",
                ..
            }
        ));
    }

    #[test]
    fn confirm_without_start_is_bad_request() {
        let mut p = Pairing::new();
        let mut conn = p.new_connection();
        assert!(matches!(
            p.confirm(&mut conn, "x", &[]),
            ConfirmResult::BadRequest { message } if message.contains("no pairing")
        ));
    }

    #[test]
    fn code_label_groups_digits() {
        let p = Pairing::new();
        let code = p.code().to_string();
        assert_eq!(code.len(), 6);
        assert_eq!(p.code_label(), format!("{} {}", &code[..3], &code[3..]));
        assert_eq!(
            p.ticket().len(),
            43,
            "HMAC-SHA256 的 base64url 是 43 个字符"
        );
    }
}

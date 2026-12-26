// 配对用的 SRP-6a：算法取自 RFC 5054，SHA-256，RFC 5054 附录 A.3 的 2048 位组。
// 是 p2p-screen `src/shared/srp.js` 的 Rust 移植，两端必须逐字节互通
//（互通由 `tests::cross_language_vectors` 用参考实现产出的固定向量保证）。
//
// 设计动机见 srp.js 头注：配对码只有 6 位，必须用 PAKE；双方的 DTLS 指纹
// 混进会话密钥（channel binding），中间人转发证明对不上。

use num_bigint::BigUint;
use num_traits::Zero;
use rand::RngCore;
use sha2::{Digest, Sha256};

/// RFC 5054 附录 A.3 的 2048 位安全素数，生成元 g = 2。
const GROUP_2048_HEX: &str = "AC6BDB41324A9A9BF166DE5E1389582FAF72B6651987EE07FC3192943DB56050A37329CBB4A099ED8193E0757767A13DD52312AB4B03310DCD7F48A9DA04FD50E8083969EDB767B0CF6095179A163AB3661A05FBD5FAAAE82918A9962F0B93B855F97993EC975EEAA80D740ADBF4FF747359D041D5C33EA71D281E446B14773BCA97B43A23FB801676BD207A436C6481F1D2B9078717461A5B9D32E688F87748544523B524B0D57D5EA77A2775D2ECFA032CFBDBF52FB3786160279004E57AE6AF874E7303CE53299CCC041C7BC308D82A5698F3A8D0C38271AE35F8E9DBFBB694B5C803D89F7AE435DE236D525F54759B65E372FCD68EF20FA7111F9E4AFF73";

/// x = H(s | H(I | ":" | P)) 里的 I：SRP 身份固定为 "phone"。
pub const IDENTITY: &str = "phone";
pub const SALT_BYTES: usize = 16;
pub const EPHEMERAL_BYTES: usize = 32;
pub const BINDING_LABEL: &str = "p2ps-channel-v1";
/// PAD(A)、PAD(B)、PAD(S) 的字节数（组的字节长度）。
pub const PAD_BYTES: usize = 256;
/// 群模数的字节长度（256）。
pub const GROUP_BYTES: usize = 256;

pub fn group_n() -> BigUint {
    from_bytes(&hex_to_bytes(GROUP_2048_HEX))
}

fn hex_to_bytes(s: &str) -> Vec<u8> {
    assert!(s.len() % 2 == 0, "hex string has odd length");
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).expect("valid hex digit"))
        .collect()
}

pub fn to_bytes(value: &BigUint, length: usize) -> Result<Vec<u8>, String> {
    if value.bits() as usize > length * 8 {
        return Err(format!("value does not fit in {length} bytes"));
    }
    let raw = value.to_bytes_be();
    let mut out = vec![0u8; length];
    out[length - raw.len()..].copy_from_slice(&raw);
    Ok(out)
}

pub fn from_bytes(bytes: &[u8]) -> BigUint {
    BigUint::from_bytes_be(bytes)
}

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

/// 一次性临时私钥：32 字节随机数，不能是 0。
fn ephemeral_secret() -> BigUint {
    loop {
        let mut buf = [0u8; EPHEMERAL_BYTES];
        use rand::RngCore;
        rand::rng().fill_bytes(&mut buf);
        let v = from_bytes(&buf);
        if !v.is_zero() {
            return v;
        }
    }
}

/// base64url，无填充（协议里所有 base64url 字段都是这个形状）。
pub fn base64url_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn base64url_decode(s: &str) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(s)
        .map_err(|e| e.to_string())
}

// ── 通用核心 ──────────────────────────────────────────────────────────────

/// k = H(N | PAD(g))
fn multiplier(n: &BigUint, g: u32) -> BigUint {
    let mut buf = to_bytes(n, PAD_BYTES).expect("N fits");
    let pad_g = to_bytes(&BigUint::from(g), PAD_BYTES).expect("g fits");
    buf.extend_from_slice(&pad_g);
    from_bytes(&sha256(&[&buf]))
}

/// x = H(s | H(I | ":" | P))
fn private_key(salt: &[u8], identity: &str, password: &str) -> BigUint {
    let inner = sha256(&[format!("{identity}:{password}").as_bytes()]);
    from_bytes(&sha256(&[salt, &inner]))
}

/// v = g^x mod N
fn verifier(n: &BigUint, g: u32, salt: &[u8], identity: &str, password: &str) -> BigUint {
    BigUint::from(g).modpow(&private_key(salt, identity, password), n)
}

/// u = H(PAD(A) | PAD(B))
fn scramble(_n: &BigUint, a: &BigUint, b: &BigUint) -> BigUint {
    let pa = to_bytes(a, PAD_BYTES).expect("A fits");
    let pb = to_bytes(b, PAD_BYTES).expect("B fits");
    from_bytes(&sha256(&[&pa, &pb]))
}

fn valid_public(n: &BigUint, value: &BigUint) -> bool {
    !value.is_zero() && value < n
}

/// 宿主：S = (A · v^u)^b mod N
fn server_secret(
    n: &BigUint,
    _g: u32,
    v: &BigUint,
    b: &BigUint,
    b_pub: &BigUint,
    a: &BigUint,
) -> Result<BigUint, String> {
    if !valid_public(n, a) {
        return Err("invalid client public value".into());
    }
    let u = scramble(n, a, b_pub);
    let base = (a * &v.modpow(&u, n)) % n;
    Ok(base.modpow(b, n))
}

/// 手机：S = (B − k·g^x)^(a + u·x) mod N
fn client_secret(
    n: &BigUint,
    g: u32,
    a: &BigUint,
    a_pub: &BigUint,
    b_pub: &BigUint,
    x: &BigUint,
) -> Result<BigUint, String> {
    if !valid_public(n, b_pub) {
        return Err("invalid server public value".into());
    }
    let u = scramble(n, a_pub, b_pub);
    let k = multiplier(n, g);
    let base = (b_pub + n - &(k * &BigUint::from(g).modpow(x, n)) % n) % n;
    Ok(base.modpow(&(a + &u * x), n))
}

/// K = H(PAD(S) | binding)
fn session_key(_n: &BigUint, s: &BigUint, binding: &[u8]) -> [u8; 32] {
    let mut buf = to_bytes(s, PAD_BYTES).expect("S fits");
    buf.extend_from_slice(binding);
    sha256(&[&buf])
}

/// 通道绑定 = 标签 + 宿主 DTLS 指纹字节 + 手机 DTLS 指纹字节。
pub fn channel_binding(host_fp_hex: &str, phone_fp_hex: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(BINDING_LABEL.as_bytes());
    out.extend_from_slice(&hex_to_bytes(host_fp_hex));
    out.extend_from_slice(&hex_to_bytes(phone_fp_hex));
    out
}

/// M1 = H(H(N) XOR H(g) | H(I) | s | PAD(A) | PAD(B) | K)
/// M2 = H(H(N) XOR H(g) | H(PAD(A)) | M1 | K)
fn proofs(n: &BigUint, g: u32, a: &BigUint, b: &BigUint, salt: &[u8], key: &[u8; 32]) -> Proofs {
    let n_hash = sha256(&[&to_bytes(n, PAD_BYTES).expect("N fits")]);
    let g_hash = sha256(&[&to_bytes(&BigUint::from(g), PAD_BYTES).expect("g fits")]);
    let mut mask = [0u8; 32];
    for i in 0..32 {
        mask[i] = n_hash[i] ^ g_hash[i];
    }
    let pad_a = to_bytes(a, PAD_BYTES).expect("A fits");
    let pad_b = to_bytes(b, PAD_BYTES).expect("B fits");
    let m1 = sha256(&[
        &mask,
        &sha256(&[IDENTITY.as_bytes()]),
        salt,
        &pad_a,
        &pad_b,
        key,
    ]);
    let m2 = sha256(&[&mask, &sha256(&[&pad_a]), &m1, key]);
    Proofs { m1, m2 }
}

/// 配对证明对（M1 宿主用来比对，M2 放进 `paired` 消息发给手机）。
pub struct Proofs {
    pub m1: [u8; 32],
    pub m2: [u8; 32],
}

fn fixed_bytes(b64: &str, bytes: usize, what: &str) -> Result<Vec<u8>, String> {
    let out = base64url_decode(b64)?;
    if out.len() != bytes {
        return Err(format!("bad {what} length"));
    }
    Ok(out)
}

// ── 生产接口（SHA-256、2048 位组）─────────────────────────────────────────

/// 生成新的 16 字节盐（base64url，22 个字符）。
pub fn new_salt() -> String {
    let mut buf = [0u8; SALT_BYTES];
    rand::rng().fill_bytes(&mut buf);
    base64url_encode(&buf)
}

/// 宿主在生成/更换配对码或令牌时调用：算验证子 v。salt 是 16 字节的 base64url。
pub fn host_verifier(salt_b64: &str, password: &str) -> Result<BigUint, String> {
    let salt = fixed_bytes(salt_b64, SALT_BYTES, "salt")?;
    if password.is_empty() {
        return Err("bad password".into());
    }
    Ok(verifier(&group_n(), 2, &salt, IDENTITY, password))
}

/// 宿主收到 pair-start 时调用：B = k·v + g^b mod N。
/// `secret` 传 `Some` 只在复现固定向量时用；生产传 `None`（随机生成）。
pub fn host_start(v: &BigUint, secret: Option<BigUint>) -> (BigUint, BigUint) {
    let n = group_n();
    let b = secret.unwrap_or_else(ephemeral_secret);
    let b_pub = (&multiplier(&n, 2) * v + &BigUint::from(2u32).modpow(&b, &n)) % &n;
    (b, b_pub)
}

pub struct HostFinish {
    pub proofs: Proofs,
}

/// 宿主收到 pair-confirm 时调用。`a_b64` / `salt_b64` 是消息里的字段；
/// `binding` 见 [`channel_binding`]。A 不合法时返回 Err（手机应收到 bad-request）。
pub fn host_finish(
    v: &BigUint,
    b: &BigUint,
    b_pub: &BigUint,
    a_b64: &str,
    salt_b64: &str,
    binding: &[u8],
) -> Result<Proofs, String> {
    let n = group_n();
    let a_bytes = fixed_bytes(a_b64, PAD_BYTES, "a")?;
    let a = from_bytes(&a_bytes);
    let salt = fixed_bytes(salt_b64, SALT_BYTES, "salt")?;
    let s = server_secret(&n, 2, v, b, b_pub, &a)?;
    let key = session_key(&n, &s, binding);
    Ok(proofs(&n, 2, &a, b_pub, &salt, &key))
}

/// 手机发起配对：A = g^a mod N。`secret` 传 `Some` 只在复现固定向量时用。
pub fn phone_start(secret: Option<BigUint>) -> (BigUint, BigUint) {
    let n = group_n();
    let a = secret.unwrap_or_else(ephemeral_secret);
    let a_pub = BigUint::from(2u32).modpow(&a, &n);
    (a, a_pub)
}

/// 手机收到 pair-srp 时调用。B 不合法时返回 Err：对面不是持有验证子的宿主。
pub fn phone_finish(
    a: &BigUint,
    a_pub: &BigUint,
    b_b64: &str,
    salt_b64: &str,
    password: &str,
    binding: &[u8],
) -> Result<Proofs, String> {
    let n = group_n();
    let b_bytes = fixed_bytes(b_b64, PAD_BYTES, "b")?;
    let b_pub = from_bytes(&b_bytes);
    let salt = fixed_bytes(salt_b64, SALT_BYTES, "salt")?;
    if password.is_empty() {
        return Err("bad password".into());
    }
    let x = private_key(&salt, IDENTITY, password);
    let s = client_secret(&n, 2, a, a_pub, &b_pub, &x)?;
    let key = session_key(&n, &s, binding);
    Ok(proofs(&n, 2, a_pub, &b_pub, &salt, &key))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 与 p2p-screen 参考 JS 实现（src/shared/srp.js）的逐字节互通：
    /// 向量由参考实现以固定临时密钥/盐产出（见 docs/remote-desktop.md 附录）。
    #[test]
    fn cross_language_vectors() {
        let salt_b64 = "AAECAwQFBgcICQoLDA0ODw";
        let password = "123456";
        let fp_host = "aa".repeat(32);
        let fp_phone = "bb".repeat(32);
        let binding = channel_binding(&fp_host, &fp_phone);

        let a_b64 = "US8hg0Y2UrnzuURW-Ox7HzP83yxOOCGkVhvdpe-PwtjK-wash2a7Xt6IwBZ5Gfojb-gxQRry2yUkhGO1wlbqGA9hvDXs4qrdYsxfayX5LyLquO9I9UyQJ6mSyUH_U6UKR4HjYj03QHCV6Pa0ZffUOWqbKBgqpDloWKv4CYhZnK7fbGy37o9XVRBBoV7EARmStwWt_A-jZzPgtSGyZplda-hgxCkM13-lI4RlUXRinQF8ba4zPdyL_vEnM5NOBHXnbCao0xGTEBSo8ArXAdH5CRI4Vtw76nCz9rd9X2BV3zMeS2e7b6Lm46fuu1qdJDDesVTwF6YRYkRQYpDbsIf1GA";
        let b_b64 = "Bdq9A1JkAPEfJfoYHsWBfe2aXB8mfrnnOi6RXOVSTss_PUNj9dE8M7fMatfb_LK87pchFM6ubLEfew5-EFHpBc6YlKuSaB3hUqTnSZfDY8BmTchtEiuFFmEExv5CVB1ib8bKfTk-_OyLtF7YgdWyLQxkTGGKECZ-rnDjJVWvuyKqnCdwUG1sjnDCZ1UYuUdAFGZkSJpz4zRymo1Vixmcf91VqzSlzBK41pPUsBhaS43R7TN7syydVokkd14xII6LwhYSuqkvQKES5wSOHay6gjJyVheu5aVDMjJOIm1hIzx6bv57vz9K7bYwFRPdBIcuyXrqE2evMjeoU5piH6Qm7Q";
        let verifier_b64 = "Q7BBQBO-7ffy-8wml5djv9RCXSXLKzzk0df4S2xRkwDwQTE-rBu7xY-tgb5ZnDMkhMuLrJHKQGRPWskzkZ2yhCu8rOb3XVPwxjtnt14bfJduAAQ7XwQ10vTiwf5vBVu0al1uPAj5cWjkD6TId2OQ3Dox0O4QtFXK9GmrRRj0rGNGJSKcBWx6LDzvdxYBGeekm3R3DGTrbxd_2tuD05tnyw004hJ-sDnQge6MgY-YuqgOfYioxmli2QFpAGOtUtqUez9lp70QLF4Z_8y35_KIeH-osqF0Ic7n9DL_8Zefj6i5ZVpkjepmjXWV5qILIqwjVCBJvbnvwIRrgkBg3RwT_Q";
        let m1 = "LQh0pNag6-Y_XHQ6P0eLQqqeFCdH-wG8gNECxhzYic0";
        let m2 = "_oR3I7Qpu-lHFRC84eMEmC3QB6kdN9XPmJR-TWKL7qs";

        // 验证子一致
        let v = host_verifier(salt_b64, password).unwrap();
        assert_eq!(
            base64url_encode(&to_bytes(&v, PAD_BYTES).unwrap()),
            verifier_b64
        );

        // 用向量里的 A、B 复现双方的证明
        let n = group_n();
        let a_pub = from_bytes(&fixed_bytes(a_b64, PAD_BYTES, "a").unwrap());
        let b_pub = from_bytes(&fixed_bytes(b_b64, PAD_BYTES, "b").unwrap());

        // 宿主侧需要 (b, B) 配对的临时密钥：从 B 反推 b 不可行，改为
        // 用固定临时密钥重算一遍 B，应与向量一致（向量同样出自这对临时密钥）。
        let a = BigUint::from_bytes_be(&[
            0x60, 0x97, 0x55, 0x27, 0x03, 0x5c, 0xf2, 0xad, 0x19, 0x89, 0x80, 0x6f, 0x04, 0x07,
            0x21, 0x0b, 0xc8, 0x1e, 0xdc, 0x04, 0xe2, 0x76, 0x2a, 0x56, 0xaf, 0xd5, 0x29, 0xdd,
            0xda, 0x95, 0xd3, 0x98,
        ]);
        let b = BigUint::from_bytes_be(&[
            0xe4, 0x87, 0xcb, 0x59, 0x33, 0x1a, 0xef, 0x9a, 0x42, 0x15, 0x7c, 0x51, 0x56, 0xc0,
            0xea, 0xe1, 0x3a, 0x6d, 0xf3, 0x35, 0xdc, 0xc4, 0xb7, 0xc2, 0x46, 0x70, 0xd0, 0xbf,
            0xc1, 0x2f, 0x85, 0xf5,
        ]);
        let b_used = ((b.clone() % &n) + 1u32) % &n;
        let (_, b_recomputed) = host_start(&v, Some(b_used.clone()));
        assert_eq!(
            base64url_encode(&to_bytes(&b_recomputed, PAD_BYTES).unwrap()),
            b_b64,
            "B 由 (v, b) 决定，重算必须一致"
        );
        let a_used = ((a.clone() % &n) + 1u32) % &n;
        let (_, a_recomputed) = phone_start(Some(a_used.clone()));
        assert_eq!(
            base64url_encode(&to_bytes(&a_recomputed, PAD_BYTES).unwrap()),
            a_b64,
            "A 由 a 决定，重算必须一致"
        );

        let server = host_finish(&v, &b_used, &b_pub, a_b64, salt_b64, &binding).unwrap();
        let client = phone_finish(&a_used, &a_pub, b_b64, salt_b64, password, &binding).unwrap();
        assert_eq!(base64url_encode(&server.m1), m1);
        assert_eq!(base64url_encode(&server.m2), m2);
        assert_eq!(base64url_encode(&client.m1), m1);
        assert_eq!(base64url_encode(&client.m2), m2);
        let _ = &n;
    }

    /// 随机两端互通：宿主和手机算出的 M1/M2 一致；口令不对就不一致。
    #[test]
    fn roundtrip_both_sides() {
        for password in ["123456", "k3Ef-9_zQ2xWb7vR1mNcDg"] {
            let salt = new_salt();
            let v = host_verifier(&salt, password).unwrap();
            let (b, b_pub) = host_start(&v, None);
            let (a, a_pub) = phone_start(None);
            let binding = channel_binding(&"11".repeat(32), &"22".repeat(32));
            let a_b64 = base64url_encode(&to_bytes(&a_pub, PAD_BYTES).unwrap());
            let b_b64 = base64url_encode(&to_bytes(&b_pub, PAD_BYTES).unwrap());
            let server = host_finish(&v, &b, &b_pub, &a_b64, &salt, &binding).unwrap();
            let client = phone_finish(&a, &a_pub, &b_b64, &salt, password, &binding).unwrap();
            assert_eq!(server.m1, client.m1);
            assert_eq!(server.m2, client.m2);
        }
    }

    #[test]
    fn wrong_password_fails() {
        let salt = new_salt();
        let v = host_verifier(&salt, "123456").unwrap();
        let (b, b_pub) = host_start(&v, None);
        let (a, a_pub) = phone_start(None);
        let binding = channel_binding(&"11".repeat(32), &"22".repeat(32));
        let a_b64 = base64url_encode(&to_bytes(&a_pub, PAD_BYTES).unwrap());
        let server = host_finish(&v, &b, &b_pub, &a_b64, &salt, &binding).unwrap();
        let client = phone_finish(
            &a,
            &a_pub,
            &base64url_encode(&to_bytes(&b_pub, PAD_BYTES).unwrap()),
            &salt,
            "000000",
            &binding,
        )
        .unwrap();
        assert_ne!(server.m1, client.m1);
    }

    /// A / B 为 0 或 ≥ N 时宿主/手机必须拒绝（协议第 6.4 节）。
    #[test]
    fn invalid_public_values_rejected() {
        let n = group_n();
        let salt = new_salt();
        let v = host_verifier(&salt, "123456").unwrap();
        let (b, b_pub) = host_start(&v, None);
        let binding = channel_binding(&"11".repeat(32), &"22".repeat(32));
        // A = 0
        let zero = base64url_encode(&vec![0u8; PAD_BYTES]);
        assert!(host_finish(&v, &b, &b_pub, &zero, &salt, &binding).is_err());
        // A = N（恰好 256 字节？N 是 2048 位 = 256 字节，to_bytes 放得下）
        let n_bytes = to_bytes(&n, PAD_BYTES).unwrap();
        assert_eq!(n_bytes.len(), PAD_BYTES);
        let a_n = base64url_encode(&n_bytes);
        assert!(host_finish(&v, &b, &b_pub, &a_n, &salt, &binding).is_err());
        // 长度不对
        assert!(host_finish(&v, &b, &b_pub, "abc", &salt, &binding).is_err());
    }

    #[test]
    fn base64url_roundtrip() {
        let bytes: Vec<u8> = (0..=u8::MAX).collect();
        let enc = base64url_encode(&bytes);
        assert!(!enc.contains('=') && !enc.contains('+') && !enc.contains('/'));
        assert_eq!(base64url_decode(&enc).unwrap(), bytes);
    }
}

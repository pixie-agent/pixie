// 配对用的 SRP-6a：算法取自 RFC 5054，散列换成 SHA-256，组用 RFC 5054 附录 A.3 的 2048 位素数。
// PROTOCOL.md 第 6 节。
//
// 配对的本质是双方各自向对方证明「我掌握同一个秘密」（配对码或配对令牌）。这里必须用
// 口令认证密钥交换（PAKE）而不是「挑战 → HMAC(秘密, 挑战)」，原因有两个：
//
//   1. 配对码只有 6 位。如果宿主对手机发来的随机数回 HMAC(配对码, 随机数)，任何能连上宿主
//      的人都能拿到这个值，离线把一百万种配对码试一遍。
//   2. HMAC 证明只能说明「对面知道秘密」。一个同时连着手机和真宿主的中间人可以把手机的
//      挑战转给真宿主、再把应答转回来。所以这里把双方的 DTLS 指纹也混进会话密钥
//      （channelBinding），中间人两头的指纹不同，转发过来的证明就对不上。
//
// SRP 的每一段记录都不能用来离线验证猜测：验证一个猜测需要对方的临时私钥。所以攻击者
// 每建立一次会话只能猜一次，由两端的次数限制约束（宿主：每条连接 5 次、配对码 5 分钟 20 次）。
//
// 正确性靠 test/unit/srp.test.js 保证：用 RFC 5054 附录 B 的公开向量核对核心计算，
// 再做两端互通、错误口令、指纹不符等检查。改动这个文件之后必须重跑那个测试。
(function (root, factory) {
  const crypto = typeof module === 'object' && module.exports ? require('./crypto.js') : root.P2PSCrypto;
  if (typeof module === 'object' && module.exports) module.exports = factory(crypto);
  else root.P2PSSrp = factory(crypto);
})(typeof self !== 'undefined' ? self : this, function (crypto) {
  'use strict';

  // RFC 5054 附录 A.3：2048 位安全素数（N = 2q + 1，q 也是素数），生成元 g = 2。
  const GROUP_2048 = 'AC6BDB41324A9A9BF166DE5E1389582FAF72B6651987EE07FC3192943DB56050A37329CBB4A099ED8193E0757767A13DD52312AB4B03310DCD7F48A9DA04FD50E8083969EDB767B0CF6095179A163AB3661A05FBD5FAAAE82918A9962F0B93B855F97993EC975EEAA80D740ADBF4FF747359D041D5C33EA71D281E446B14773BCA97B43A23FB801676BD207A436C6481F1D2B9078717461A5B9D32E688F87748544523B524B0D57D5EA77A2775D2ECFA032CFBDBF52FB3786160279004E57AE6AF874E7303CE53299CCC041C7BC308D82A5698F3A8D0C38271AE35F8E9DBFBB694B5C803D89F7AE435DE236D525F54759B65E372FCD68EF20FA7111F9E4AFF73';
  // RFC 5054 附录 A.1：1024 位。附录 B 的测试向量用的是它，只在测试里用来核对实现。
  const GROUP_1024 = 'EEAF0AB9ADB38DD69C33F80AFA8FC5E86072618775FF3C0B9EA2314C9C256576D674DF7496EA81D3383B4813D692C6E0E0D5D8E250B98BE48E495C1D6089DAD15DC7D7B46154D6B6CE8EF4AD69B15D4982559B297BCF1885C529F566660E57EC68EDBC3C05726CC02FD4CBF4976EAA9AFD5138FE8376435B9FC61D2FC0EB06E3';

  const GROUP = Object.freeze({ n: BigInt('0x' + GROUP_2048), g: 2n, bytes: 256 });
  const TEST_GROUP = Object.freeze({ n: BigInt('0x' + GROUP_1024), g: 2n, bytes: 128 });

  const IDENTITY = 'phone'; // x = H(s | H(I | ":" | P)) 里的 I
  const SALT_BYTES = 16;
  const EPHEMERAL_BYTES = 32;
  const BINDING_LABEL = 'p2ps-channel-v1';

  // ── 大整数与字节 ──────────────────────────────────────────────────────────

  function mod(value, modulus) {
    const r = value % modulus;
    return r < 0n ? r + modulus : r;
  }

  // 平方-乘。不是常数时间：指数的比特会通过耗时泄露。这里可以接受，因为指数都是一次性的
  // （a、b 每次会话重新生成），而配对证明在同一毫秒级时间里就发出，远端拿不到同一次会话的
  // 第二个计时样本；真正长期的秘密（x）只在宿主生成配对码时用一次，不由远端触发。
  function modPow(base, exponent, modulus) {
    let result = 1n;
    base = ((base % modulus) + modulus) % modulus;
    while (exponent > 0n) {
      if (exponent & 1n) result = (result * base) % modulus;
      base = (base * base) % modulus;
      exponent >>= 1n;
    }
    return result;
  }

  // 定长编码：高位的 0 不省略。放不下时抛错，不能悄悄截断（截断后的 PAD(A)、PAD(B)
  // 会变成另一个数，证明就对不上了）。
  function toBytes(value, length) {
    if (value < 0n) throw new Error('negative value');
    if (value >> BigInt(length * 8) !== 0n) throw new Error('value does not fit in ' + length + ' bytes');
    const out = new Uint8Array(length);
    for (let i = length - 1; i >= 0 && value > 0n; i--) {
      out[i] = Number(value & 0xffn);
      value >>= 8n;
    }
    return out;
  }

  function fromBytes(bytes) {
    let value = 0n;
    for (const b of bytes) value = (value << 8n) | BigInt(b);
    return value;
  }

  // 临时私钥不能是 0（概率 2^-256，但结果必须确定正确）。
  function ephemeralSecret() {
    for (;;) {
      const value = fromBytes(crypto.randomBytes(EPHEMERAL_BYTES));
      if (value > 0n) return value;
    }
  }

  // ── 通用核心 ──────────────────────────────────────────────────────────────
  // hash 是 (Uint8Array) → Uint8Array。生产用 SHA-256；测试里换成 SHA-1 来复现 RFC 5054 的向量。

  function hashOf(hash, ...parts) {
    return hash(parts.length === 1 ? parts[0] : crypto.concat(parts));
  }

  // k = H(N | PAD(g))
  function multiplier(group, hash) {
    return fromBytes(hashOf(hash, toBytes(group.n, group.bytes), toBytes(group.g, group.bytes)));
  }

  // x = H(s | H(I | ":" | P))
  function privateKey(hash, salt, identity, password) {
    return fromBytes(hashOf(hash, salt, hashOf(hash, crypto.utf8(identity + ':' + password))));
  }

  // v = g^x mod N
  function verifier(group, hash, salt, identity, password) {
    return modPow(group.g, privateKey(hash, salt, identity, password), group.n);
  }

  // u = H(PAD(A) | PAD(B))
  function scramble(group, hash, A, B) {
    return fromBytes(hashOf(hash, toBytes(A, group.bytes), toBytes(B, group.bytes)));
  }

  // 宿主：B = k·v + g^b mod N
  function serverEphemeral(group, hash, v, secret) {
    const b = secret === undefined ? ephemeralSecret() : secret;
    return { b, B: mod(multiplier(group, hash) * v + modPow(group.g, b, group.n), group.n) };
  }

  // 手机：A = g^a mod N
  function clientEphemeral(group, secret) {
    const a = secret === undefined ? ephemeralSecret() : secret;
    return { a, A: modPow(group.g, a, group.n) };
  }

  function validPublic(group, value) {
    return value > 0n && value < group.n;
  }

  // 宿主：S = (A · v^u)^b mod N
  function serverSecret(group, hash, v, b, B, A) {
    if (!validPublic(group, A)) throw new Error('invalid client public value');
    const u = scramble(group, hash, A, B);
    return modPow(mod(A * modPow(v, u, group.n), group.n), b, group.n);
  }

  // 手机：S = (B − k·g^x)^(a + u·x) mod N
  function clientSecret(group, hash, a, A, B, x) {
    if (!validPublic(group, B)) throw new Error('invalid server public value');
    const u = scramble(group, hash, A, B);
    const base = mod(B - multiplier(group, hash) * modPow(group.g, x, group.n), group.n);
    return modPow(base, a + u * x, group.n);
  }

  // K = H(PAD(S) | 绑定数据)。绑定数据 = 标签 + 宿主 DTLS 指纹 + 手机 DTLS 指纹（见 channelBinding）。
  function sessionKey(group, hash, S, binding) {
    return hashOf(hash, toBytes(S, group.bytes), binding || new Uint8Array(0));
  }

  function channelBinding(hostFingerprintHex, phoneFingerprintHex) {
    return crypto.concat([
      crypto.utf8(BINDING_LABEL),
      crypto.fingerprintToBytes(hostFingerprintHex),
      crypto.fingerprintToBytes(phoneFingerprintHex),
    ]);
  }

  // M1 = H(H(N) XOR H(g) | H(I) | s | PAD(A) | PAD(B) | K)
  // M2 = H(H(N) XOR H(g) | H(PAD(A)) | M1 | K)
  function proofs(group, hash, A, B, salt, key, identity) {
    const nHash = hashOf(hash, toBytes(group.n, group.bytes));
    const gHash = hashOf(hash, toBytes(group.g, group.bytes));
    const mask = new Uint8Array(nHash.length);
    for (let i = 0; i < mask.length; i++) mask[i] = nHash[i] ^ gHash[i];
    const padA = toBytes(A, group.bytes);
    const padB = toBytes(B, group.bytes);
    const m1 = hashOf(hash, mask, hashOf(hash, crypto.utf8(identity || IDENTITY)), salt, padA, padB, key);
    const m2 = hashOf(hash, mask, hashOf(hash, padA), m1, key);
    return { m1, m2 };
  }

  // 消息里和消息相关的字段长度是固定的：PAD(A)、PAD(B) 都是 256 字节（342 个字符），
  // 盐是 16 字节（22 个字符）。长度不对的输入一律抛错，由调用方回 bad-request。
  function fixedBytes(b64, bytes, what) {
    const out = crypto.base64urlToBytes(b64);
    if (out.length !== bytes) throw new Error('bad ' + what + ' length');
    return out;
  }

  // 口令是配对码（6 位数字）或配对令牌（22 个字符）。空的或不是字符串的都是程序错误。
  function passwordText(password) {
    if (typeof password !== 'string' || password.length === 0) throw new Error('bad password');
    return password;
  }

  // ── 生产接口（SHA-256、2048 位组）──────────────────────────────────────────

  const sha256 = crypto.sha256;
  const PAD_BYTES = GROUP.bytes; // PAD(A)、PAD(B) 的字节数

  return {
    IDENTITY, SALT_BYTES, EPHEMERAL_BYTES, BINDING_LABEL, GROUP, TEST_GROUP, GROUP_2048, GROUP_1024,
    modPow, toBytes, fromBytes, channelBinding,
    generic: {
      hashOf, multiplier, privateKey, verifier, serverEphemeral, clientEphemeral, serverSecret, clientSecret, sessionKey, proofs,
    },

    newSalt() {
      return crypto.base64url(crypto.randomBytes(SALT_BYTES));
    },

    // 宿主在生成或更换秘密时调用：为配对码和配对令牌各算一个验证子 v。
    // saltB64 是 base64url 的 16 字节盐；password 是配对码或配对令牌的字符串。返回 BigInt。
    hostVerifier(saltB64, password) {
      return verifier(GROUP, sha256, fixedBytes(saltB64, SALT_BYTES, 'salt'), IDENTITY, passwordText(password));
    },

    // 宿主收到 pair-start 时调用。secret 平时省略（随机生成）；只在复现 PROTOCOL.md 附录 A.5 的
    // 测试向量时传入。返回 { b, B }（BigInt）。
    hostStart(v, secret) {
      return serverEphemeral(GROUP, sha256, v, secret);
    },

    // 宿主收到 pair-confirm 时调用。aB64 / saltB64 是消息里的字段；binding 见 channelBinding。
    // 返回 { m1, m2 }（Uint8Array）：m1 用来与手机发来的比对，m2 放进 paired 消息。
    // A 不合法（0、≥ N、长度不是 342 个字符）时抛错，手机应当收到 pair-failed bad-request。
    hostFinish(v, b, B, aB64, saltB64, binding) {
      const A = fromBytes(fixedBytes(aB64, PAD_BYTES, 'a'));
      const salt = fixedBytes(saltB64, SALT_BYTES, 'salt');
      const S = serverSecret(GROUP, sha256, v, b, B, A);
      return proofs(GROUP, sha256, A, B, salt, sessionKey(GROUP, sha256, S, binding));
    },

    // 手机发起配对时调用。secret 平时省略（随机生成）；只在复现测试向量时传入。
    // 返回 { a, A }（BigInt）。
    phoneStart(secret) {
      return clientEphemeral(GROUP, secret);
    },

    // 手机收到 pair-srp 时调用。password 是配对码或配对令牌的字符串。
    // 返回 { m1, m2 }（Uint8Array）。B 不合法（0、≥ N、长度不是 342 个字符）时抛错：
    // 对面不是持有验证子的宿主，或者消息被改过。手机应当断开并提示「可能有人在冒充这台电脑」。
    phoneFinish(a, A, bB64, saltB64, password, binding) {
      const B = fromBytes(fixedBytes(bB64, PAD_BYTES, 'b'));
      const salt = fixedBytes(saltB64, SALT_BYTES, 'salt');
      const x = privateKey(sha256, salt, IDENTITY, passwordText(password));
      const S = clientSecret(GROUP, sha256, a, A, B, x);
      return proofs(GROUP, sha256, A, B, salt, sessionKey(GROUP, sha256, S, binding));
    },
  };
});

// 协议用到的基础密码学工具：SHA-256、HMAC-SHA-256、base64url / base32、随机字节。
//
// 做成纯 JS、无依赖，是因为三个运行环境都要用同一份代码：宿主的 Electron 主进程（Node）、
// 单元测试，以及手机调试页。调试页在局域网里是用 http:// 加载的，浏览器在这种页面里
// 不提供 crypto.subtle，所以不能依赖它。
//
// 正确性靠 test/unit/crypto.test.js 保证：与 node:crypto 在大量随机输入上逐字节比对，
// 并用公开的测试向量核对。改动这个文件之后必须重跑那个测试。
(function (root, factory) {
  if (typeof module === 'object' && module.exports) module.exports = factory();
  else root.P2PSCrypto = factory();
})(typeof self !== 'undefined' ? self : this, function () {
  'use strict';

  // ── 字节与字符串 ──────────────────────────────────────────────────────────

  let textEncoder = null;
  function utf8(text) {
    if (!textEncoder) textEncoder = new TextEncoder();
    return textEncoder.encode(text);
  }
  const textDecoder = new TextDecoder('utf-8', { fatal: false });

  function concat(parts) {
    let length = 0;
    for (const part of parts) length += part.length;
    const out = new Uint8Array(length);
    let offset = 0;
    for (const part of parts) {
      out.set(part, offset);
      offset += part.length;
    }
    return out;
  }

  function toHex(bytes) {
    let out = '';
    for (const b of bytes) out += (b < 16 ? '0' : '') + b.toString(16);
    return out;
  }

  function fromHex(hex) {
    if (typeof hex !== 'string' || hex.length % 2 !== 0 || !/^[0-9a-fA-F]*$/.test(hex)) throw new Error('bad hex');
    const out = new Uint8Array(hex.length / 2);
    for (let i = 0; i < out.length; i++) out[i] = parseInt(hex.slice(i * 2, i * 2 + 2), 16);
    return out;
  }

  // SDP 里 a=fingerprint:sha-256 后面的写法：大写或小写的十六进制，字节之间用冒号分隔。
  // SHA-256 的指纹一定是 32 个字节；长度不对的输入（不是 sha-256 的指纹，或者被截断了）一律拒绝。
  function fingerprintToBytes(text) {
    if (typeof text !== 'string') throw new Error('bad fingerprint');
    const out = fromHex(text.replace(/:/g, ''));
    if (out.length !== 32) throw new Error('bad fingerprint');
    return out;
  }

  const B64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';

  function base64url(bytes) {
    let out = '';
    for (let i = 0; i < bytes.length; i += 3) {
      const n = (bytes[i] << 16) | ((bytes[i + 1] || 0) << 8) | (bytes[i + 2] || 0);
      out += B64[(n >> 18) & 63] + B64[(n >> 12) & 63] + (i + 1 < bytes.length ? B64[(n >> 6) & 63] : '') + (i + 2 < bytes.length ? B64[n & 63] : '');
    }
    return out;
  }

  function base64urlToBytes(text) {
    if (typeof text !== 'string' || text.length % 4 === 1 || !/^[A-Za-z0-9_-]*$/.test(text)) throw new Error('bad base64url');
    const out = new Uint8Array(Math.floor(text.length * 3 / 4));
    let buffer = 0;
    let bits = 0;
    let offset = 0;
    for (const ch of text) {
      buffer = (buffer << 6) | B64.indexOf(ch);
      bits += 6;
      if (bits >= 8) {
        bits -= 8;
        out[offset++] = (buffer >> bits) & 0xff;
      }
    }
    return out;
  }

  const B32 = 'abcdefghijklmnopqrstuvwxyz234567';

  function base32(bytes) {
    let out = '';
    let buffer = 0;
    let bits = 0;
    for (const b of bytes) {
      buffer = (buffer << 8) | b;
      bits += 8;
      while (bits >= 5) {
        bits -= 5;
        out += B32[(buffer >> bits) & 31];
      }
    }
    if (bits > 0) out += B32[(buffer << (5 - bits)) & 31];
    return out;
  }

  function base32ToBytes(text) {
    if (typeof text !== 'string' || !/^[a-z2-7]*$/.test(text)) throw new Error('bad base32');
    const out = new Uint8Array(Math.floor(text.length * 5 / 8));
    let buffer = 0;
    let bits = 0;
    let offset = 0;
    for (const ch of text) {
      buffer = (buffer << 5) | B32.indexOf(ch);
      bits += 5;
      if (bits >= 8) {
        bits -= 8;
        out[offset++] = (buffer >> bits) & 0xff;
      }
    }
    return out;
  }

  function randomBytes(n) {
    const out = new Uint8Array(n);
    // 浏览器（包括 http:// 的非安全上下文）和 Node 22 都有 getRandomValues。
    globalThis.crypto.getRandomValues(out);
    return out;
  }

  // ── SHA-256（FIPS 180-4）──────────────────────────────────────────────────

  const K = new Uint32Array([
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
  ]);
  const H0 = new Uint32Array([0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19]);
  const w = new Uint32Array(64);

  // 把若干段字节依次拼接后求 SHA-256。返回新的 Uint8Array(32)。
  function sha256(...parts) {
    const message = parts.length === 1 ? parts[0] : concat(parts);
    const blocks = ((message.length + 9 + 63) >> 6) << 6;
    const padded = new Uint8Array(blocks);
    padded.set(message);
    padded[message.length] = 0x80;
    // 长度字段是比特数。这里只支持小于 2^32 比特（512 MiB）的输入，协议里的消息远小于此。
    const view = new DataView(padded.buffer);
    view.setUint32(blocks - 8, Math.floor(message.length / 536870912));
    view.setUint32(blocks - 4, (message.length << 3) >>> 0);

    const h = new Uint32Array(H0);
    for (let offset = 0; offset < blocks; offset += 64) {
      for (let i = 0; i < 16; i++) w[i] = view.getUint32(offset + i * 4);
      for (let i = 16; i < 64; i++) {
        const x = w[i - 15];
        const y = w[i - 2];
        const s0 = ((x >>> 7) | (x << 25)) ^ ((x >>> 18) | (x << 14)) ^ (x >>> 3);
        const s1 = ((y >>> 17) | (y << 15)) ^ ((y >>> 19) | (y << 13)) ^ (y >>> 10);
        w[i] = (w[i - 16] + s0 + w[i - 7] + s1) >>> 0;
      }
      let [a, b, c, d, e, f, g, hh] = h;
      for (let i = 0; i < 64; i++) {
        const S1 = ((e >>> 6) | (e << 26)) ^ ((e >>> 11) | (e << 21)) ^ ((e >>> 25) | (e << 7));
        const ch = (e & f) ^ (~e & g);
        const t1 = (hh + S1 + ch + K[i] + w[i]) >>> 0;
        const S0 = ((a >>> 2) | (a << 30)) ^ ((a >>> 13) | (a << 19)) ^ ((a >>> 22) | (a << 10));
        const maj = (a & b) ^ (a & c) ^ (b & c);
        const t2 = (S0 + maj) >>> 0;
        hh = g; g = f; f = e; e = (d + t1) >>> 0;
        d = c; c = b; b = a; a = (t1 + t2) >>> 0;
      }
      h[0] = (h[0] + a) >>> 0; h[1] = (h[1] + b) >>> 0; h[2] = (h[2] + c) >>> 0; h[3] = (h[3] + d) >>> 0;
      h[4] = (h[4] + e) >>> 0; h[5] = (h[5] + f) >>> 0; h[6] = (h[6] + g) >>> 0; h[7] = (h[7] + hh) >>> 0;
    }
    const out = new Uint8Array(32);
    new DataView(out.buffer).setUint32(0, h[0]); new DataView(out.buffer).setUint32(4, h[1]);
    new DataView(out.buffer).setUint32(8, h[2]); new DataView(out.buffer).setUint32(12, h[3]);
    new DataView(out.buffer).setUint32(16, h[4]); new DataView(out.buffer).setUint32(20, h[5]);
    new DataView(out.buffer).setUint32(24, h[6]); new DataView(out.buffer).setUint32(28, h[7]);
    return out;
  }

  // ── HMAC-SHA-256（RFC 2104）────────────────────────────────────────────────

  function hmacSha256(key, ...parts) {
    if (key.length > 64) key = sha256(key);
    const inner = new Uint8Array(64);
    const outer = new Uint8Array(64);
    inner.set(key);
    outer.set(key);
    for (let i = 0; i < 64; i++) {
      inner[i] ^= 0x36;
      outer[i] ^= 0x5c;
    }
    return sha256(outer, sha256(inner, ...parts));
  }

  // ── 比较 ──────────────────────────────────────────────────────────────────

  // 不随内容变化的比较（长度不同直接返回 false；长度本身不是秘密）。
  function timingSafeEqual(a, b) {
    if (typeof a === 'string') a = utf8(a);
    if (typeof b === 'string') b = utf8(b);
    if (a.length !== b.length) return false;
    let diff = 0;
    for (let i = 0; i < a.length; i++) diff |= a[i] ^ b[i];
    return diff === 0;
  }

  return {
    utf8, textDecoder, concat, toHex, fromHex, fingerprintToBytes,
    base64url, base64urlToBytes, base32, base32ToBytes, randomBytes,
    sha256, hmacSha256, timingSafeEqual,
  };
});

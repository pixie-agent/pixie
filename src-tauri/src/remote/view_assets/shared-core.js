// P2P Screen 信令核心：与运行环境无关的纯函数。
// 同一份代码被两处使用：① Cloudflare Worker + Durable Objects（cloudflare/worker.js）；
// ② 宿主自带的局域网信令（src/main/signal-server.js）。两边只是「把消息送到哪个 socket」不同。
// 协议见 PROTOCOL.md 第 3 节，凭据的推导见附录 B。
(function (root, factory) {
  const crypto = typeof module === 'object' && module.exports ? require('../src/shared/crypto.js') : root.P2PSCrypto;
  if (typeof module === 'object' && module.exports) module.exports = factory(crypto);
  else root.P2PSignalCore = factory(crypto);
})(typeof self !== 'undefined' ? self : this, function (crypto) {
  'use strict';

  const PROTOCOL = 2;
  const SERVER = 'p2p-screen-signal/2';
  const MAX_MESSAGE_BYTES = 65536;
  const MAX_PEERS = 8;
  // 信令服务这一层对「无票连接」的硬上限（房间里全部无票连接，不论是否已配对）。
  // 宿主对还没配对的无票连接另有一条更严的限制（2 个，见协议第 6 节），不在这里。
  const MAX_UNTICKETED_PHONES = 4;
  const MAX_NAME_CHARS = 64;
  const IDLE_TIMEOUT_MS = 120000;
  const RATE_MESSAGES_PER_SECOND = 100;
  const RATE_WINDOW_MS = 1000;

  const ROOM_RE = /^[a-z2-7]{16}$/;
  const ALPHABET = 'abcdefghijklmnopqrstuvwxyz234567';
  const HOST_ID = 'h';

  // ── 凭据（附录 B）──────────────────────────────────────────────────────────
  const WINDOW_SECONDS = 2592000; // 30 天
  const MIN_SERVICE_KEY_CHARS = 16;
  const HOST_CREDENTIAL_RE = /^[A-Za-z0-9_-]{43}$/; // 32 字节
  const TICKET_RE = /^[A-Za-z0-9_-]{43}$/;
  const GUEST_CREDENTIAL_RE = /^[a-z2-7]{16}$/; // 10 字节

  // 局域网的宿主凭据：宿主每次启动随机生成，只存在于宿主进程内部。
  function newHostCredential() {
    return crypto.base64url(crypto.randomBytes(32));
  }

  // 时间窗：30 天一个。服务接受当前和上一个时间窗的凭据。
  function timeWindow(nowMs) {
    return Math.floor(Math.floor((nowMs == null ? Date.now() : nowMs) / 1000) / WINDOW_SECONDS);
  }

  // 跨网络的宿主凭据：由服务密钥、房间 ID 和时间窗派生，服务端不需要保存任何东西。
  function deriveHostCredential(serviceKey, room, window) {
    return crypto.base64url(crypto.hmacSha256(crypto.utf8(serviceKey), crypto.utf8('p2ps-host-v1:' + room + ':' + window)));
  }

  // 跨网络的访客凭据：每个房间单独一个，放进二维码。
  function deriveGuestCredential(serviceKey, room, window) {
    return crypto.base32(crypto.hmacSha256(crypto.utf8(serviceKey), crypto.utf8('p2ps-guest-v1:' + room + ':' + window)).slice(0, 10));
  }

  // 局域网的票据：手机用配对令牌算出，连信令时出示。
  function ticketFor(token) {
    return crypto.base64url(crypto.hmacSha256(crypto.utf8(token), crypto.utf8('p2ps-ticket-v1')));
  }

  function validServiceKey(serviceKey) {
    // 按 UTF-16 单元数计（与「至少 16 个字符」的本意一致；全是空白的密钥不算数）。
    return typeof serviceKey === 'string' && serviceKey.length >= MIN_SERVICE_KEY_CHARS && /\S/.test(serviceKey);
  }

  const CLOSE = Object.freeze({
    BAD_REQUEST: 4000,
    HOST_EXISTS: 4001,
    ROOM_FULL: 4002,
    UNAUTHORIZED: 4003,
    RATE_LIMITED: 4004,
    IDLE: 4005,
    TOO_BIG: 4006,
    NO_HOST: 4007,
  });
  const CLOSE_REASON = Object.freeze({
    4000: 'bad request',
    4001: 'room already has a host',
    4002: 'room full',
    4003: 'unauthorized',
    4004: 'rate limited',
    4005: 'idle timeout',
    4006: 'message too big',
    4007: 'room has no host',
  });

  let encoder = null;
  function utf8Length(text) {
    if (!encoder) encoder = new TextEncoder();
    return encoder.encode(text).length;
  }

  function encode(obj) {
    return JSON.stringify(obj);
  }

  // 随机 ID：room 是 16 个字符，phone 的 peer id 是 "p" + 5 个字符。
  function randomChars(length, rng) {
    const random = rng || defaultRng;
    let out = '';
    for (let i = 0; i < length; i++) out += ALPHABET[Math.floor(random() * ALPHABET.length) % ALPHABET.length];
    return out;
  }
  function defaultRng() {
    const buf = new Uint32Array(1);
    globalThis.crypto.getRandomValues(buf);
    return buf[0] / 4294967296;
  }
  function newRoomId(rng) {
    return randomChars(16, rng);
  }
  function newPeerId(rng) {
    return 'p' + randomChars(5, rng);
  }

  // 常数时间比较，避免用 === 泄露密钥前缀。不依赖 node:crypto，Workers 里也能用。
  function constantTimeEqual(a, b) {
    const x = String(a), y = String(b);
    let diff = x.length ^ y.length;
    const n = Math.max(x.length, y.length);
    for (let i = 0; i < n; i++) diff |= (x.charCodeAt(i) || 0) ^ (y.charCodeAt(i) || 0);
    return diff === 0;
  }

  // 出示的凭据要与「当前或上一个时间窗」的期望值之一相同。两个都比，不因为第一个不匹配就提前返回。
  function credentialMatches(presented, expected) {
    if (typeof presented !== 'string' || presented.length === 0) return false;
    let same = constantTimeEqual(presented, expected[0]);
    if (expected.length > 1) same = constantTimeEqual(presented, expected[1]) || same;
    return same;
  }

  // 要显示的文字（连接参数里的 name、hello 里的设备名）：
  // C0 控制字符和 DEL 换成空格；C1 控制字符、双向控制符（U+202A–U+202E、U+2066–U+2069）、
  // 落单的代理项去掉。然后去掉首尾空白，最多 64 个字符。
  const NAME_SPACE_RE = /[\u0000-\u001f\u007f]+/g;
  const NAME_DROP_RE = /[\u0080-\u009f\u202a-\u202e\u2066-\u2069]|[\ud800-\udbff](?![\udc00-\udfff])|(?<![\ud800-\udbff])[\udc00-\udfff]/g;
  function sanitizeName(name) {
    const text = String(name == null ? '' : name).replace(NAME_SPACE_RE, ' ').replace(NAME_DROP_RE, '').trim();
    return Array.from(text).slice(0, MAX_NAME_CHARS).join('');
  }

  // 失败。rejectAtHandshake 为 true 的（参数不合法）在 WebSocket 握手阶段就用 HTTP 状态码拒绝；
  // 其余的先建立连接，发一条 error，再按约定的 close code 关闭（协议 3.4 要求手机能看到 error 码）。
  function fail(code, message, closeCode, httpStatus, rejectAtHandshake) {
    return { ok: false, code, message, closeCode, httpStatus, rejectAtHandshake: !!rejectAtHandshake };
  }

  /**
   * 校验信令 WebSocket 的连接参数。
   *
   * 两种部署形态靠 options 区分：
   *   - 跨网络（配置了 serviceKey）：宿主必须带派生出的宿主凭据 h，手机必须带访客凭据 g
   *     （当前或上一个时间窗的都行）。带 g 的连接都是持票连接。
   *   - 局域网（没有 serviceKey）：宿主必须带 hostCredential 本身；手机可以带票据 t，
   *     由 verifyTicket(t) 判断是否有效。没有配置 hostCredential 时，谁都当不了宿主。
   *
   * @param {URLSearchParams} params
   * @param {{ serviceKey?: string, hostCredential?: string, verifyTicket?: (ticket: string) => boolean, now?: number }} [options]
   */
  function parseJoin(params, options) {
    const config = options || {};
    const room = params.get('r') || '';
    if (!ROOM_RE.test(room)) return fail('bad-request', 'invalid room', CLOSE.BAD_REQUEST, 400, true);
    const role = params.get('role') || '';
    if (role !== 'host' && role !== 'phone') return fail('bad-request', 'role must be host or phone', CLOSE.BAD_REQUEST, 400, true);
    const version = params.get('v');
    if (version != null && !/^[1-9]\d{0,3}$/.test(version)) return fail('bad-request', 'invalid protocol version', CLOSE.BAD_REQUEST, 400, true);

    let ticket = false;
    if (config.serviceKey) {
      const window = timeWindow(config.now);
      if (role === 'host') {
        const expected = [deriveHostCredential(config.serviceKey, room, window), deriveHostCredential(config.serviceKey, room, window - 1)];
        if (!credentialMatches(params.get('h'), expected)) return fail('unauthorized', 'invalid host credential', CLOSE.UNAUTHORIZED, 401);
      } else {
        const expected = [deriveGuestCredential(config.serviceKey, room, window), deriveGuestCredential(config.serviceKey, room, window - 1)];
        if (!credentialMatches(params.get('g'), expected)) return fail('unauthorized', 'invalid guest credential', CLOSE.UNAUTHORIZED, 401);
        ticket = true;
      }
    } else if (role === 'host') {
      const expected = typeof config.hostCredential === 'string' ? config.hostCredential : '';
      if (!expected || !constantTimeEqual(params.get('h') || '', expected)) return fail('unauthorized', 'invalid host credential', CLOSE.UNAUTHORIZED, 401);
    } else {
      const presented = params.get('t') || '';
      // 票据不对（格式不对、或宿主说无效）就按无票对待，不拒绝连接：拿不到位置的只是它自己。
      if (TICKET_RE.test(presented) && typeof config.verifyTicket === 'function') {
        try {
          ticket = config.verifyTicket(presented) === true;
        } catch {
          ticket = false;
        }
      }
    }
    return { ok: true, room, role, name: sanitizeName(params.get('name')), version: version ? Number(version) : null, ticket };
  }

  // welcome、joined 里描述一个连接的摘要。ticket 只在对方是持票连接时出现。
  function peerSummary(peer) {
    const out = { id: peer.id, name: peer.name };
    if (peer.ticket) out.ticket = true;
    return out;
  }

  /**
   * 决定一个新连接能否进入房间、分到什么 peer id。
   * @param {{id:string,name:string,ticket?:boolean}[]} peers 房间里已有的连接
   */
  function admitPeer(peers, join, rng) {
    if (peers.length >= MAX_PEERS) return fail('room-full', 'room is full', CLOSE.ROOM_FULL, 409);
    if (join.role === 'host') {
      if (peers.some((p) => p.id === HOST_ID)) return fail('host-exists', 'room already has a host', CLOSE.HOST_EXISTS, 409);
      return { ok: true, id: HOST_ID };
    }
    // 房间只能由宿主创建：没有在线的宿主，手机进不来。
    if (!peers.some((p) => p.id === HOST_ID)) return fail('no-host', 'room has no host', CLOSE.NO_HOST, 404);
    // 无票连接的数量有硬上限，剩下的位置留给带着二维码来的连接。
    if (!join.ticket && peers.filter((p) => p.id !== HOST_ID && !p.ticket).length >= MAX_UNTICKETED_PHONES) {
      return fail('room-full', 'too many connections without a ticket', CLOSE.ROOM_FULL, 409);
    }
    for (let i = 0; i < 20; i++) {
      const id = newPeerId(rng);
      if (!peers.some((p) => p.id === id)) return { ok: true, id };
    }
    return fail('room-full', 'cannot allocate peer id', CLOSE.ROOM_FULL, 409);
  }

  function welcomeMessage(peer, room, others) {
    return {
      type: 'welcome', id: peer.id, room, proto: PROTOCOL, server: SERVER,
      peers: others.map(peerSummary),
    };
  }
  function joinedMessage(peer) {
    return { type: 'joined', peer: peerSummary(peer) };
  }
  function leftMessage(id) {
    return { type: 'left', id };
  }
  function errorMessage(code, message, extra) {
    return Object.assign({ type: 'error', code, message: message || code }, extra || {});
  }

  /**
   * 处理一条「客户端 → 服务端」的消息，返回服务端应当执行的动作（不直接操作 socket）。
   *   { kind: 'send',  to, text }  给 to 发送 text
   *   { kind: 'error', code, message, target }  给发送者回错误
   *   { kind: 'leave' }  发送者要离开：关闭它的连接（随后会广播 left）
   *   { kind: 'ignore' }  丢弃
   * @param {{id:string,name:string}[]} peers 当前房间成员（包含发送者）
   */
  function handleClientMessage(peers, fromId, msg) {
    if (!msg || typeof msg !== 'object' || Array.isArray(msg) || typeof msg.type !== 'string') {
      return { kind: 'error', code: 'bad-request', message: 'message must be an object with a type' };
    }
    if (msg.type === 'ping') return { kind: 'send', to: fromId, text: '{"type":"pong"}' };
    if (msg.type === 'leave') return { kind: 'leave' };

    if (typeof msg.to === 'string' && msg.to.length > 0) {
      if (msg.to === fromId) return { kind: 'error', code: 'bad-request', message: 'cannot send to yourself' };
      if (!peers.some((p) => p.id === msg.to)) {
        return { kind: 'error', code: 'no-such-peer', message: 'peer ' + msg.to + ' is not in the room', target: msg.to };
      }
      // 服务端不解析内容：原样转发，只把 from 改写为发送者、删掉 to。
      const forwarded = Object.assign({}, msg, { from: fromId });
      delete forwarded.to;
      return { kind: 'send', to: msg.to, text: encode(forwarded) };
    }
    return { kind: 'error', code: 'bad-request', message: 'missing to' };
  }

  // 每个连接的发送速率限制：固定窗口，每个窗口最多 max 条。
  // 状态只有 { start, count } 两个数，跟着连接走（Node 里放在连接对象上，Worker 里放进 socket 附件），
  // 所以 Durable Object 休眠再唤醒之后计数不会丢。
  function newRateState() {
    return { start: 0, count: 0 };
  }

  function rateAllow(state, now, max, windowMs) {
    const t = now == null ? Date.now() : now;
    const window = windowMs == null ? RATE_WINDOW_MS : windowMs;
    const limit = max == null ? RATE_MESSAGES_PER_SECOND : max;
    if (!state || t < state.start || t - state.start >= window) {
      state.start = t;
      state.count = 0;
    }
    state.count += 1;
    return state.count <= limit;
  }

  function isStale(lastSeenMs, now, autoResponseMs) {
    const t = now == null ? Date.now() : now;
    const last = Math.max(lastSeenMs || 0, autoResponseMs > 0 ? autoResponseMs : 0);
    return t - last > IDLE_TIMEOUT_MS;
  }

  return {
    PROTOCOL, SERVER, MAX_MESSAGE_BYTES, MAX_PEERS, MAX_UNTICKETED_PHONES, MAX_NAME_CHARS,
    IDLE_TIMEOUT_MS, RATE_MESSAGES_PER_SECOND, RATE_WINDOW_MS,
    ROOM_RE, HOST_ID, CLOSE, CLOSE_REASON,
    WINDOW_SECONDS, MIN_SERVICE_KEY_CHARS, HOST_CREDENTIAL_RE, TICKET_RE, GUEST_CREDENTIAL_RE,
    newHostCredential, timeWindow, deriveHostCredential, deriveGuestCredential, ticketFor, validServiceKey,
    encode, utf8Length, newRoomId, newPeerId, sanitizeName, constantTimeEqual, peerSummary,
    parseJoin, admitPeer, welcomeMessage, joinedMessage, leftMessage, errorMessage,
    handleClientMessage, newRateState, rateAllow, isStale,
  };
});

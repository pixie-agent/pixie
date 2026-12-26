// DataChannel 消息（PROTOCOL.md 第 5–12 节）的校验与构造。纯函数、无副作用，
// 同时被宿主（Electron 主进程）、调试页和单元测试使用。
//
// 这里还放着协议里写明的几个数值（配对的间隔和次数、容量、限流、队列上限……）：
// 宿主的 host.js / pairing.js / input-router.js 和文档一致性测试（test/unit/protocol-doc.test.js）
// 都从这里取，文档和实现任一方改了，测试就会失败。
//
// 校验规则遵循第 14 节：未知字段忽略；未知 type 交给调用者回 error(unsupported)；
// 字段缺失或类型不对回 error(bad-request)；枚举里未知的取值按默认值处理。
(function (root, factory) {
  const keys = typeof module === 'object' && module.exports ? require('./keys.js') : root.P2PSKeys;
  if (typeof module === 'object' && module.exports) module.exports = factory(keys);
  else root.P2PSProtocol = factory(keys);
})(typeof self !== 'undefined' ? self : this, function (keys) {
  'use strict';

  const PROTOCOL = 2;
  const APP = 'p2p-screen/0.1.0';
  const MAX_DC_BYTES = 8192;
  // 第 6 节：配对
  const MIN_PAIR_START_INTERVAL_MS = 500; // 同一条连接上两次 pair-start 之间的最小间隔
  const PAIR_CONFIRM_TIMEOUT_MS = 10000; // pair-start 之后多久没等到 pair-confirm 就放弃
  const MAX_FAILURES_PER_CONNECTION = 5;
  const MAX_DEVICES = 4; // 已配对的设备
  const MAX_UNPAIRED = 4; // 还没配对的连接
  const MAX_UNPAIRED_UNTICKETED = 2; // 其中无票的
  const REPLACE_PROTECT_MS = 30000; // 发过 pair-start 的无票连接在这段时间内不会被 replaced
  const UNPAIRED_TIMEOUT_MS = 60000;
  // 第 3、4 节：建连
  const CONNECT_TIMEOUT_MS = 15000;
  const MAX_CANDIDATES = 64; // 每个会话每个方向
  const MAX_CANDIDATE_BYTES = 1024;
  // 第 13 节：输入
  const RATE_PER_SECOND = 500;
  const RATE_BURST = 100;
  const QUEUE_LIMIT = 2000;
  const IDLE_RELEASE_MS = 10000;
  const MAX_TEXT_CODEPOINTS = 512;
  const MAX_CLIPBOARD_CODEPOINTS = 8192;
  const MAX_DELTA = 10000;
  const MAX_NAME_CHARS = 64;
  // 第 8.3 节的 video：渲染进程报上来的画面尺寸和帧率上限的合理范围（超出的一律不采信）。
  const MAX_VIDEO_DIMENSION = 16384;
  const MAX_VIDEO_FPS = 240;
  const MAX_VIDEO_LEVELS = 8;

  const BUTTONS = ['left', 'middle', 'right'];
  const MODS = ['shift', 'ctrl', 'alt', 'meta'];
  const WHEEL_PHASES = ['begin', 'change', 'end', 'momentum'];
  const QUALITY_LEVELS = ['auto', 'high', 'medium', 'low'];
  const FEATURES = ['clipboard', 'quality', 'display', 'files']; // files：文件拖拽/取文件（第 9.4 节，filex.js）
  // 文件传输的消息类型（第 9.4 节）：细节的校验在 filex.js 的 validateFileMessage
  const FILE_MESSAGE_TYPES = ['file-pick', 'file-accept', 'file-offer', 'file-chunk', 'file-ack', 'file-done', 'file-cancel', 'file-error'];
  // 未配对的连接只处理这几种消息（第 5 节）。其中 ping 不回应（7.11）。
  const PRE_PAIR_TYPES = ['hello', 'pair-start', 'pair-confirm', 'bye', 'ping'];
  const SRP_PUBLIC_RE = /^[A-Za-z0-9_-]{342}$/; // 256 字节
  const SRP_PROOF_RE = /^[A-Za-z0-9_-]{43}$/; // 32 字节
  const SRP_SALT_RE = /^[A-Za-z0-9_-]{22}$/; // 16 字节
  const INPUT_TYPES = ['move', 'move-rel', 'button', 'wheel', 'key', 'text', 'modifier', 'release'];
  // 限流时只有这两种会被丢弃（第 13 节）。
  const DROPPABLE_TYPES = ['move', 'move-rel', 'wheel'];

  let encoder = null;
  function utf8Length(text) {
    if (!encoder) encoder = new TextEncoder();
    return encoder.encode(text).length;
  }
  function codepoints(text) {
    return Array.from(text).length;
  }
  function isFiniteNumber(v) {
    return typeof v === 'number' && Number.isFinite(v);
  }
  function clamp(v, lo, hi) {
    return Math.min(hi, Math.max(lo, v));
  }
  function string(value, maxChars) {
    return typeof value === 'string' ? Array.from(value.replace(/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/g, '')).slice(0, maxChars).join('') : '';
  }
  // 要显示的文字（设备名、客户端标识）：C0、DEL、C1 控制字符，双向控制符（U+202A–U+202E、U+2066–U+2069），
  // 落单的代理项都去掉（7.1）。最多 maxChars 个字符。
  const LABEL_DROP_RE = /[\u0000-\u001f\u007f\u0080-\u009f\u202a-\u202e\u2066-\u2069]|[\ud800-\udbff](?![\udc00-\udfff])|(?<![\ud800-\udbff])[\udc00-\udfff]/g;
  function cleanLabel(value, maxChars) {
    return typeof value === 'string' ? Array.from(value.replace(LABEL_DROP_RE, '')).slice(0, maxChars || MAX_NAME_CHARS).join('') : '';
  }
  // text 消息里要丢弃的字符（7.8）：\t、\n、\r 以外的 C0，DEL，C1，落单的代理项，U+202D、U+202E。
  // 其余的双向控制符（U+202A–U+202C、U+2066–U+2069）是 RTL 文字正常需要的，保留。
  const TEXT_DROP_RE = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f\u0080-\u009f\u202d\u202e]|[\ud800-\udbff](?![\udc00-\udfff])|(?<![\ud800-\udbff])[\udc00-\udfff]/g;
  function cleanText(text) {
    return typeof text === 'string' ? text.replace(TEXT_DROP_RE, '') : '';
  }
  // SDP 里的 DTLS 指纹（第 4 节）：64 个小写十六进制字符（32 字节，去掉冒号）；拿不到唯一一致的指纹就返回 null。
  //
  // SDP 里所有 a=fingerprint 行——会话级的和各个 m= 段里的——必须逐字节相同，取的就是这个值。
  // 只要有一行和别的不一样、算法不是 sha-256、或者不是 32 字节，就返回 null，配对无法完成。
  //
  // 为什么不能只取第一行：WebRTC 校验 DTLS 证书用的是 m= 段里的那一行，却接受「会话级另有一行、而且不一样」
  // 的 SDP（浏览器和 Android 自己生成的 SDP 里指纹只在 m= 段）。处在手机和宿主中间的转发者只要在转发的
  // offer / answer 的会话级各插一行对端真正的指纹，两边就会拿对端真正的指纹去算会话密钥，而实际的 DTLS
  // 连接是「手机 ↔ 转发者 ↔ 宿主」两条，配对证明被原样转发也能成立（2026-12-22 第二轮审查的 V1）。
  // 指纹行怎么写才算数，和 Android 的 DtlsFingerprint.fromSdp 保持一致：
  //   a=fingerprint:sha-256 <十六进制，字节之间可以有冒号>      算法名不分大小写；冒号去掉后必须正好 64 个十六进制字符
  // 别的写法（别的散列算法、多出别的内容、属性名的大小写不一样）一律当作「这一行不能用」，整个 SDP 返回 null。
  const FINGERPRINT_LINE_RE = /^a=fingerprint:([^ \t]+)[ \t]+([0-9A-Fa-f:]+)[ \t]*$/;
  function dtlsFingerprint(sdp) {
    if (typeof sdp !== 'string') return null;
    let found = null;
    // 和 WebRTC 的 SDP 解析一样：只在 \n 处分行，行尾的 \r 去掉。单独的 \r 不算换行。
    for (let raw of sdp.split('\n')) {
      const line = raw.endsWith('\r') ? raw.slice(0, -1) : raw;
      // 属性行的形状是「a=名字:值」。名字是 fingerprint（连大小写不同的写法也算，宁可认错也不放过）的这一行，
      // 必须是上面那种严格的写法；a= 前面有空格或制表符的也按同样办法处理。
      const at = line.indexOf('a=');
      if (at < 0 || !/^[ \t]*$/.test(line.slice(0, at))) continue;
      const colon = line.indexOf(':', at + 2);
      const name = line.slice(at + 2, colon < 0 ? undefined : colon).toLowerCase();
      if (name !== 'fingerprint') continue;
      const match = FINGERPRINT_LINE_RE.exec(line);
      if (!match || match[1].toLowerCase() !== 'sha-256') return null;
      const hex = match[2].replace(/:/g, '').toLowerCase();
      if (hex.length !== 64) return null;
      if (found === null) found = hex;
      else if (found !== hex) return null;
    }
    return found;
  }
  // 信令里的 candidate 消息合不合第 3.2 节的形状和大小（数量上限由调用方按会话计数）。
  function validCandidate(msg) {
    if (!msg || typeof msg !== 'object') return false;
    if (typeof msg.candidate !== 'string') return false; // 结束标记（candidate: null）不算候选，不转发
    if (msg.candidate.length > MAX_CANDIDATE_BYTES) return false;
    if (msg.sdpMid !== undefined && msg.sdpMid !== null && typeof msg.sdpMid !== 'string') return false;
    if (msg.sdpMLineIndex !== undefined && msg.sdpMLineIndex !== null && !(typeof msg.sdpMLineIndex === 'number' && Number.isInteger(msg.sdpMLineIndex) && msg.sdpMLineIndex >= 0)) return false;
    return true;
  }
  function bad(message) {
    return { ok: false, code: 'bad-request', message };
  }
  // 去重、按固定顺序排列、丢弃未知的修饰键名。
  function cleanMods(list) {
    if (list === undefined) return [];
    if (!Array.isArray(list)) return null;
    const present = new Set(list.filter((m) => MODS.includes(m)));
    return MODS.filter((m) => present.has(m));
  }

  /**
   * 校验一条手机 → 宿主的消息。
   * @returns {{ok: true, msg: object} | {ok: false, code: string, message: string} | null}
   *   返回 null 表示 type 未知（由调用者决定回 unsupported 还是忽略）。
   */
  function validate(input) {
    if (!input || typeof input !== 'object' || Array.isArray(input) || typeof input.type !== 'string') {
      return bad('message must be an object with a type');
    }
    const m = input;
    switch (m.type) {
      case 'hello': {
        // proto 必须是 2。缺失或小于 2：回 error(unsupported-version) 并结束连接（close 告诉调用方 bye 的 reason）。
        // 比 2 大：按 v2 尽力工作（第 14 节第 3 条），由宿主在界面上提示升级。
        const proto = isFiniteNumber(m.proto) ? Math.floor(m.proto) : 0;
        if (proto < PROTOCOL) return { ok: false, code: 'unsupported-version', message: 'protocol version ' + PROTOCOL + ' is required', close: 'unsupported-version' };
        const features = Array.isArray(m.features) ? m.features.filter((f) => typeof f === 'string').slice(0, 32).map((f) => cleanLabel(f, 32)).filter(Boolean) : [];
        // clipboardPush：客户端请求宿主在这条会话存续期间把电脑剪贴板的变化推给它（第 9.5 节）。
        // 只在请求了的时候出现在校验结果里（没请求就不加字段，保持消息的形状和 v2 原来的一样）。
        const out = { type: 'hello', name: cleanLabel(m.name), client: cleanLabel(m.client), proto, features };
        if (m.clipboardPush === true) out.clipboardPush = true;
        return { ok: true, msg: out };
      }
      // v1 的 pair 消息（在网上传配对码或令牌）不再支持：告诉手机升级，并结束连接（7.2）。
      case 'pair':
        return { ok: false, code: 'unsupported-version', message: 'pair is not supported in protocol ' + PROTOCOL + '; use pair-start', close: 'unsupported-version' };
      // 第 6 节：SRP。这里只查字段的形状；A 的取值范围、证明对不对由 pairing.js 判断。
      case 'pair-start': {
        if (m.method !== 'code' && m.method !== 'token') return bad('method must be code or token');
        if (typeof m.a !== 'string' || !SRP_PUBLIC_RE.test(m.a)) return bad('a must be 256 bytes of base64url (342 characters)');
        return { ok: true, msg: { type: 'pair-start', method: m.method, a: m.a } };
      }
      case 'pair-confirm': {
        if (typeof m.m1 !== 'string' || !SRP_PROOF_RE.test(m.m1)) return bad('m1 must be 32 bytes of base64url (43 characters)');
        return { ok: true, msg: { type: 'pair-confirm', m1: m.m1 } };
      }
      case 'move': {
        if (!isFiniteNumber(m.x) || !isFiniteNumber(m.y)) return bad('move needs finite x and y');
        return { ok: true, msg: { type: 'move', x: clamp(m.x, 0, 1), y: clamp(m.y, 0, 1) } };
      }
      case 'move-rel': {
        if (!isFiniteNumber(m.dx) || !isFiniteNumber(m.dy)) return bad('move-rel needs finite dx and dy');
        if (Math.abs(m.dx) > MAX_DELTA || Math.abs(m.dy) > MAX_DELTA) return bad('move-rel delta too large');
        return { ok: true, msg: { type: 'move-rel', dx: m.dx, dy: m.dy } };
      }
      case 'button': {
        if (!BUTTONS.includes(m.button)) return bad('unknown button');
        if (typeof m.down !== 'boolean') return bad('button needs down: boolean');
        const mods = cleanMods(m.mods);
        if (mods === null) return bad('mods must be an array');
        const count = isFiniteNumber(m.count) ? clamp(Math.floor(m.count), 1, 3) : 1;
        return { ok: true, msg: { type: 'button', button: m.button, down: m.down, count, mods } };
      }
      case 'wheel': {
        if (!isFiniteNumber(m.dx) || !isFiniteNumber(m.dy)) return bad('wheel needs finite dx and dy');
        if (Math.abs(m.dx) > MAX_DELTA || Math.abs(m.dy) > MAX_DELTA) return bad('wheel delta too large');
        const phase = WHEEL_PHASES.includes(m.phase) ? m.phase : 'change';
        return { ok: true, msg: { type: 'wheel', dx: m.dx, dy: m.dy, phase } };
      }
      case 'key': {
        if (!keys.isKeyName(m.key)) return { ok: false, code: 'unsupported', message: 'unknown key: ' + String(m.key).slice(0, 32) };
        if (typeof m.down !== 'boolean') return bad('key needs down: boolean');
        const mods = cleanMods(m.mods);
        if (mods === null) return bad('mods must be an array');
        return { ok: true, msg: { type: 'key', key: m.key, down: m.down, mods } };
      }
      case 'text': {
        if (typeof m.text !== 'string') return bad('text must be a string');
        if (codepoints(m.text) > MAX_TEXT_CODEPOINTS) return bad('text too long');
        return { ok: true, msg: { type: 'text', text: cleanText(m.text) } };
      }
      case 'modifier': {
        if (!MODS.includes(m.mod)) return { ok: false, code: 'unsupported', message: 'unknown modifier: ' + String(m.mod).slice(0, 32) };
        if (typeof m.down !== 'boolean') return bad('modifier needs down: boolean');
        return { ok: true, msg: { type: 'modifier', mod: m.mod, down: m.down } };
      }
      case 'release':
        return { ok: true, msg: { type: 'release' } };
      case 'ping': {
        const ts = isFiniteNumber(m.ts) ? m.ts : null;
        return { ok: true, msg: { type: 'ping', ts } };
      }
      case 'clipboard': {
        if (typeof m.text !== 'string') return bad('clipboard text must be a string');
        if (codepoints(m.text) > MAX_CLIPBOARD_CODEPOINTS) return bad('clipboard text too long');
        return { ok: true, msg: { type: 'clipboard', text: m.text } };
      }
      case 'clipboard-sync': {
        // 第 9.5 节：客户端请求开 / 关这条会话的「电脑 → 客户端」剪贴板推送。
        if (typeof m.on !== 'boolean') return bad('clipboard-sync needs on: boolean');
        return { ok: true, msg: { type: 'clipboard-sync', on: m.on } };
      }
      case 'quality': {
        const level = QUALITY_LEVELS.includes(m.level) ? m.level : 'auto';
        return { ok: true, msg: { type: 'quality', level } };
      }
      case 'set-display': {
        if (!isFiniteNumber(m.index) || m.index < 0 || Math.floor(m.index) !== m.index) return bad('set-display needs a non-negative integer index');
        return { ok: true, msg: { type: 'set-display', index: m.index } };
      }
      default:
        return null;
    }
  }

  function encode(msg) {
    const text = JSON.stringify(msg);
    if (utf8Length(text) > MAX_DC_BYTES) throw new Error('message too large for DataChannel');
    return text;
  }

  // ---- 宿主 → 手机的消息 ----
  function paired(session, control, features, host, m2) {
    return { type: 'paired', proto: PROTOCOL, m2, session, control, features: features.slice(), host };
  }
  function pairSrp(method, salt, b) {
    return { type: 'pair-srp', method, salt, b };
  }
  function pairFailed(reason, attemptsLeft) {
    return attemptsLeft === undefined ? { type: 'pair-failed', reason } : { type: 'pair-failed', reason, attemptsLeft };
  }
  function hostState(partial) {
    return Object.assign({ type: 'host-state' }, partial || {});
  }
  // 第 8.3 节的 video：宿主此刻发给这台手机的画面——编码之后的分辨率和帧率上限。渲染进程报上来的还带着 level
  // （画质的自动档：档位序号；固定档位时是 null），只给宿主自己的界面和日志用，不发给手机。
  function videoInfo(value) {
    if (!value || typeof value !== 'object') return null;
    const { width, height, fps } = value;
    if (![width, height, fps].every((n) => Number.isInteger(n) && n > 0)) return null;
    if (width > MAX_VIDEO_DIMENSION || height > MAX_VIDEO_DIMENSION || fps > MAX_VIDEO_FPS) return null;
    const level = value.level;
    return { level: Number.isInteger(level) && level >= 0 && level < MAX_VIDEO_LEVELS ? level : null, width, height, fps };
  }
  /** 两份 video 是不是同一幅画面（帧率上限和分辨率都没变）。 */
  function sameVideo(a, b) {
    return !!a && !!b && a.width === b.width && a.height === b.height && a.fps === b.fps && a.level === b.level;
  }
  // 第 8.7 节：电脑上的键盘焦点（宿主 → 手机）。state 是 text（文字输入控件）、other（别处）、unknown（判不了）；
  // secure 只在 text 时有意义：是密码框。
  const FOCUS_STATES = ['text', 'other', 'unknown'];
  function focus(state, secure) {
    return { type: 'focus', state: FOCUS_STATES.includes(state) ? state : 'unknown', secure: state === 'text' && secure === true };
  }
  function bye(reason) {
    return { type: 'bye', reason };
  }
  function error(code, message) {
    return message ? { type: 'error', code, message } : { type: 'error', code };
  }
  function pong(ts) {
    return ts === null || ts === undefined ? { type: 'pong' } : { type: 'pong', ts };
  }

  // 第 10 节：归一化坐标 → 被采显示器里的点，再换到宿主全局坐标。
  // 结果是整数点，并且一定落在这块显示器里：x = 0 是第一列，x = 1 是最后一列（width - 1）。
  // 手机画面与电脑显示器长宽比不同时两侧（或上下）有黑边，落在黑边里的触摸会被夹成 0 或 1 ——
  // 如果 1 换算成 width，多显示器的 Mac 上这一下就会点到旁边的显示器上。
  function toDisplayPoint(x, y, display) {
    return {
      x: display.x + Math.min(display.width - 1, Math.round(clamp(x, 0, 1) * display.width)),
      y: display.y + Math.min(display.height - 1, Math.round(clamp(y, 0, 1) * display.height)),
    };
  }

  // 信令里带 to 的点对点消息的候选缓存（trickle）：candidate 可能先于 offer / answer 到达。
  // 每个 peer 最多留 64 条（第 3.2 节），超出的丢弃，不让没配对的连接靠它占内存。
  function createCandidateBuffer(limit) {
    const max = limit == null ? MAX_CANDIDATES : limit;
    const pending = new Map(); // peerId -> candidate[]
    return {
      push(peerId, candidate) {
        if (!pending.has(peerId)) pending.set(peerId, []);
        const list = pending.get(peerId);
        if (list.length < max) list.push(candidate);
      },
      take(peerId) {
        const out = pending.get(peerId) || [];
        pending.delete(peerId);
        return out;
      },
      forget(peerId) {
        pending.delete(peerId);
      },
    };
  }

  return {
    PROTOCOL, APP, MAX_DC_BYTES, MAX_TEXT_CODEPOINTS, MAX_CLIPBOARD_CODEPOINTS, MAX_DELTA, MAX_NAME_CHARS,
    MIN_PAIR_START_INTERVAL_MS, PAIR_CONFIRM_TIMEOUT_MS, MAX_FAILURES_PER_CONNECTION, MAX_DEVICES, MAX_UNPAIRED, MAX_UNPAIRED_UNTICKETED,
    REPLACE_PROTECT_MS, UNPAIRED_TIMEOUT_MS, CONNECT_TIMEOUT_MS, MAX_CANDIDATES, MAX_CANDIDATE_BYTES,
    RATE_PER_SECOND, RATE_BURST, QUEUE_LIMIT, IDLE_RELEASE_MS,
    BUTTONS, MODS, WHEEL_PHASES, QUALITY_LEVELS, FEATURES, PRE_PAIR_TYPES, INPUT_TYPES, DROPPABLE_TYPES, FILE_MESSAGE_TYPES,
    SRP_PUBLIC_RE, SRP_PROOF_RE, SRP_SALT_RE,
    validate, encode, utf8Length, cleanText, cleanLabel, dtlsFingerprint, validCandidate,
    FOCUS_STATES, focus,
    paired, pairSrp, pairFailed, hostState, bye, error, pong, toDisplayPoint, createCandidateBuffer, videoInfo, sameVideo,
  };
});

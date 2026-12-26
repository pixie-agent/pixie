// 文件传输（桌面端 v1，PROTOCOL.md 第 9.4 节）的纯逻辑：消息的校验与构造、文件名消毒、
// 分块与重组的状态机、隔离属性（com.apple.quarantine）的值。没有 IO：写盘由宿主（src/main/filex-host.js）
// 和控制端主进程（src/desktop/control.js 的保存会话）各自接，浏览器里的发送端（public/view.js）直接用它。
//
// 走的是现有 WebRTC 数据通道（label「input」），全部消息仍是 JSON 文本：单条不超过 protocol.js 的
// MAX_DC_BYTES（8192 字节）——分块大小按这个预算倒推，不去改协议的上限。
// 和输入消息共用一条通道：发送端用「未确认的字节」窗口（WINDOW_BYTES）做背压，接收端定期回 file-ack，
// 保证排队在文件块后面的鼠标、键盘消息不用等太久（第 9.4 节）。
//
// 断线续传不要求：任何一方取消、出错、断开，半截文件（临时文件）作废、删掉。
(function (root, factory) {
  const protocol = typeof module === 'object' && module.exports ? require('./protocol.js') : root.P2PSProtocol;
  if (typeof module === 'object' && module.exports) module.exports = factory(protocol);
  else root.P2PSFileX = factory(protocol);
})(typeof self !== 'undefined' ? self : this, function (protocol) {
  'use strict';

  // ---- 上限（PROTOCOL.md 第 9.4 节）----
  const MAX_FILE_BYTES = 2 * 1024 * 1024 * 1024; // 单个文件 2 GiB，超过明确报错不做
  const FILE_CHUNK_BYTES = 6000; // 每块原始字节数；base64url 之后 8000 字符，整条消息 ≈ 8060 字节 < MAX_DC_BYTES
  const ACK_EVERY_BYTES = 128 * 1024; // 接收端每收到这么多新字节至少回一条 file-ack
  const WINDOW_BYTES = 512 * 1024; // 发送端未确认字节超过这个数就等 ack（背压：别把画面饿死）
  const STALL_TIMEOUT_MS = 30000; // 这么久没有任何进展（没有新块 / 没有 ack）就取消
  const MAX_ACTIVE_PER_DEVICE = 4; // 每条连接同时进行的传输（Finder 一次能拖来好几个文件）
  const MAX_ACTIVE_TOTAL = 8; // 全部连接合计
  const MAX_FILES_PER_PICK = 10; // 「从电脑取文件」一次最多选几个
  const NAME_MAX_BYTES = 180; // 消毒后的文件名上限（UTF-8 字节；macOS 文件名上限 255，留出重名序号的空间）
  const ID_RE = /^[0-9a-f]{8}$/; // 一次传输的 id（本地生成，8 个十六进制字符）

  // 要从文件名里去掉的：C0 控制字符（保留是没法写进文件系统的）、DEL、C1 控制字符。
  const NAME_CONTROL_RE = /[\u0000-\u001f\u007f\u0080-\u009f]/g;
  // 这几个字符在文件名里不安全（路径成分、macOS Finder 显示会变样）：换成下划线，而不是整个拒绝。
  const NAME_BAD_CHARS_RE = /[\\/:]/g;

  function utf8Length(text) {
    return protocol.utf8Length(text);
  }

  /**
   * 文件名消毒（第 9.4 节）：只留最后的路径成分（/ 和 \ 都算分隔符，防穿越），去掉控制字符，
   * 路径分隔符和冒号换成下划线，去掉结尾的点和空格，截到 NAME_MAX_BYTES 个 UTF-8 字节（尽量保留扩展名）。
   * 什么都没剩下（名字是「..」「/」「空」这类）时回退成「file」。永远返回一个非空字符串。
   */
  function sanitizeName(input) {
    let name = typeof input === 'string' ? input : '';
    name = name.replace(/\\/g, '/').split('/').pop() || '';
    name = name.replace(NAME_CONTROL_RE, '').replace(NAME_BAD_CHARS_RE, '_');
    name = name.replace(/[. ]+$/, '');
    if (!name || /^[.]+$/.test(name)) return 'file';
    // 超长：先试着整体截断；截掉之后如果连扩展名都没了，就保扩展名截前面的部分。
    if (utf8Length(name) <= NAME_MAX_BYTES) return name;
    const dot = name.lastIndexOf('.');
    const ext = dot > 0 && dot < name.length - 1 && utf8Length(name.slice(dot)) <= 24 ? name.slice(dot) : '';
    const base = ext ? name.slice(0, dot) : name;
    let cut = base.length;
    while (cut > 0 && utf8Length(base.slice(0, cut) + ext) > NAME_MAX_BYTES) cut -= 1;
    return (base.slice(0, cut) + ext) || 'file';
  }

  /**
   * 重名不覆盖：目标目录里已有同名文件时，在扩展名前加「 (序号)」（Finder 的写法）。
   * exists(name) 返回这个目标名是否已存在。999 个都占着时返回 null（调用方按 IO 错误处理）。
   */
  function uniqueName(name, exists) {
    if (!exists(name)) return name;
    const dot = name.lastIndexOf('.');
    const ext = dot > 0 && dot < name.length - 1 ? name.slice(dot) : '';
    const base = ext ? name.slice(0, dot) : name;
    for (let n = 1; n <= 999; n++) {
      const candidate = `${base} (${n})${ext}`;
      if (!exists(candidate)) return candidate;
    }
    return null;
  }

  // ---- 消息（第 9.4 节）----
  // 方向：file-pick / file-offer / file-chunk / file-cancel 都可以由发起方发出（拖入是控制端发起，
  // 取文件是电脑在「控制端点了按钮」之后发起）；file-accept / file-ack / file-done 是接收方回应；
  // file-error 两边都能发。接收方收到 file-offer 才建接收状态（拖入）或者准备好保存（取文件，回 file-accept）。
  function bad(message, code) {
    return { ok: false, code: code || 'bad-request', message };
  }
  function checkId(value) {
    return typeof value === 'string' && ID_RE.test(value);
  }
  function checkName(value) {
    return typeof value === 'string' && value.length > 0 && value.length <= 512 && utf8Length(value) <= 600;
  }
  function checkSize(value) {
    return Number.isInteger(value) && value > 0 && value <= MAX_FILE_BYTES;
  }
  function checkSeq(value) {
    return Number.isInteger(value) && value >= 0 && value <= 400000;
  }
  function checkBytes(value) {
    return Number.isInteger(value) && value >= 0 && value <= MAX_FILE_BYTES;
  }
  function checkCode(value) {
    return ['too-large', 'bad-name', 'bad-request', 'io', 'cancelled', 'busy', 'no-files', 'unsupported', 'stalled'].includes(value);
  }
  const FILE_TYPES = protocol.FILE_MESSAGE_TYPES;

  /**
   * 校验一条文件传输的消息。返回 null 表示不是文件消息（交给别的处理）；形状不对返回 { ok: false, ... }。
   * 内容的合法性（size 和实际字节对不对、名字能不能用）由接收方在状态机里判断。
   */
  function validateFileMessage(input) {
    if (!input || typeof input !== 'object' || Array.isArray(input) || FILE_TYPES.includes(input.type) === false) return null;
    const m = input;
    switch (m.type) {
      case 'file-pick':
        return { ok: true, msg: { type: 'file-pick' } };
      case 'file-accept':
      case 'file-cancel':
        if (!checkId(m.id)) return bad('file message needs an 8-hex-char id');
        return { ok: true, msg: { type: m.type, id: m.id } };
      case 'file-offer': {
        if (!checkId(m.id)) return bad('file-offer needs an 8-hex-char id');
        if (!checkName(m.name)) return bad('file-offer needs a name');
        if (Number.isInteger(m.size) && m.size > MAX_FILE_BYTES) return bad('size 超过这个版本的上限（2 GiB）', 'too-large');
        if (!checkSize(m.size)) return bad(m.size === undefined ? 'file-offer needs a size' : 'size must be an integer between 1 and ' + MAX_FILE_BYTES);
        return { ok: true, msg: { type: 'file-offer', id: m.id, name: m.name, size: m.size } };
      }
      case 'file-chunk': {
        if (!checkId(m.id)) return bad('file-chunk needs an 8-hex-char id');
        if (!checkSeq(m.seq)) return bad('file-chunk needs a seq');
        if (typeof m.data !== 'string' || !/^[A-Za-z0-9_-]{0,11000}$/.test(m.data)) return bad('file-chunk needs base64url data');
        return { ok: true, msg: { type: 'file-chunk', id: m.id, seq: m.seq, data: m.data } };
      }
      case 'file-ack': {
        if (!checkId(m.id)) return bad('file-ack needs an 8-hex-char id');
        if (!checkBytes(m.bytes)) return bad('file-ack needs bytes');
        return { ok: true, msg: { type: 'file-ack', id: m.id, bytes: m.bytes } };
      }
      case 'file-done': {
        if (!checkId(m.id)) return bad('file-done needs an 8-hex-char id');
        if (!checkName(m.name)) return bad('file-done needs the saved name');
        return { ok: true, msg: { type: 'file-done', id: m.id, name: m.name } };
      }
      case 'file-error': {
        if (!checkCode(m.code)) return bad('file-error needs a known code');
        return { ok: true, msg: { type: 'file-error', id: checkId(m.id) ? m.id : '', code: m.code } };
      }
      default:
        return null;
    }
  }

  function fileOffer(id, name, size) {
    return { type: 'file-offer', id, name, size };
  }
  function fileChunk(id, seq, data) {
    return { type: 'file-chunk', id, seq, data };
  }
  function fileAck(id, bytes) {
    return { type: 'file-ack', id, bytes };
  }
  function fileDone(id, name) {
    return { type: 'file-done', id, name };
  }
  function fileAccept(id) {
    return { type: 'file-accept', id };
  }
  function fileCancel(id) {
    return { type: 'file-cancel', id };
  }
  function fileError(id, code) {
    return { type: 'file-error', id, code };
  }

  // 整条 file-chunk 消息必须装进一条 DataChannel 消息（协议第 5 节的 8192 字节）：这里做阳性断言，
  // 编码超了会在 protocol.encode 抛错——静默变大块是 bug，宁可当场炸出来。
  function assertChunkFits(id, seq, bytes) {
    const text = JSON.stringify(fileChunk(id, seq, bytesToBase64url(bytes)));
    if (protocol.utf8Length(text) > protocol.MAX_DC_BYTES) throw new Error('file-chunk 消息超过单条 DataChannel 消息的上限（' + protocol.utf8Length(text) + ' > ' + protocol.MAX_DC_BYTES + '）');
    return true;
  }

  // ---- base64url（协议第 0 节的写法：不带填充）----
  // Node 里调用方可以直接用 Buffer；这里给的实现不依赖 Buffer，浏览器里也用同一份。
  const B64URL_CHARS = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';
  function bytesToBase64url(bytes) {
    let out = '';
    const n = bytes.length;
    for (let i = 0; i < n; i += 3) {
      const b0 = bytes[i];
      const b1 = i + 1 < n ? bytes[i + 1] : 0;
      const b2 = i + 2 < n ? bytes[i + 2] : 0;
      out += B64URL_CHARS[b0 >> 2];
      out += B64URL_CHARS[((b0 & 3) << 4) | (b1 >> 4)];
      if (i + 1 < n) out += B64URL_CHARS[((b1 & 15) << 2) | (b2 >> 6)];
      if (i + 2 < n) out += B64URL_CHARS[b2 & 63];
    }
    return out;
  }
  function base64urlToBytes(text) {
    if (typeof text !== 'string') return null;
    const clean = text.replace(/=+$/, '');
    const n = clean.length;
    if (!n) return new Uint8Array(0);
    const bytes = new Uint8Array(Math.floor((n * 3) / 4));
    let out = 0;
    let buffer = 0;
    let bits = 0;
    for (let i = 0; i < n; i++) {
      const value = B64URL_CHARS.indexOf(clean[i]);
      if (value < 0) return null;
      buffer = (buffer << 6) | value;
      bits += 6;
      if (bits >= 8) {
        bits -= 8;
        bytes[out++] = (buffer >> bits) & 255;
      }
    }
    // 结尾剩下的位必须全是 0（合法的 base64url 编码）：不是的话这段编码不合法。
    if (buffer & ((1 << bits) - 1)) return null;
    return bytes.subarray(0, out);
  }

  // ---- 接收端状态机（纯逻辑；写盘通过 write / end 回调）----
  /**
   * @param {object} spec { id, name, size, write(bytes), end(), timeoutMs?, now? }
   *   write 按顺序收到每一块的字节（Uint8Array）；全部写完时调 end()。返回的对象：
   *   chunk(seq, bytes) → 'ok' | 'done' | 'ignored'，出错时已经调用了 fail 回调并进入 failed 状态；
   *   ackDue() → 自上次 ack 之后新收到的字节数达到 ACK_EVERY_BYTES 时返回累计字节数（并记下），否则返回 0；
   *   acked(bytes) / cancel() / stalled() / state。
   */
  function createFileRx(spec) {
    const now = spec.now || Date.now;
    const timeoutMs = spec.timeoutMs === undefined ? STALL_TIMEOUT_MS : spec.timeoutMs;
    const state = { id: spec.id, name: sanitizeName(spec.name), size: spec.size, received: 0, seq: 0, failed: null, cancelled: false, done: false, lastAt: now(), ackedReported: 0 };
    function fail(code) {
      if (!state.failed && !state.done) state.failed = code;
    }
    return {
      state,
      chunk(seq, bytes) {
        if (state.cancelled || state.done || state.failed) return 'ignored';
        if (seq !== state.seq) {
          fail(seq < state.seq ? 'bad-request' : 'bad-request');
          return 'ignored';
        }
        if (!bytes || bytes.length === 0 || bytes.length > FILE_CHUNK_BYTES) {
          fail('bad-request');
          return 'ignored';
        }
        if (state.received + bytes.length > state.size) {
          fail('bad-request');
          return 'ignored';
        }
        try {
          spec.write(bytes);
        } catch (err) {
          fail('io');
          return 'ignored';
        }
        state.received += bytes.length;
        state.seq += 1;
        state.lastAt = now();
        if (state.received === state.size) {
          state.done = true;
          try {
            spec.end();
          } catch {
            fail('io');
          }
          return 'done';
        }
        return 'ok';
      },
      /** 接收方给发送方回 ack：攒够了 ACK_EVERY_BYTES 才回一条（最终那次由 done 逻辑发 file-done）。 */
      ackDue() {
        if (state.failed || state.done || state.cancelled) return 0;
        if (state.received - state.ackedReported >= ACK_EVERY_BYTES) {
          state.ackedReported = state.received;
          return state.received;
        }
        return 0;
      },
      cancel() {
        if (!state.done && !state.failed) state.cancelled = true;
      },
      stalled() {
        return !state.done && !state.failed && !state.cancelled && now() - state.lastAt > timeoutMs;
      },
    };
  }

  // ---- 发送端：把一个 0..size 的字节序列切成块、按窗口发送（读写都在调用方）----
  /**
   * 发送端不需要复杂状态机：循环 seq，直到发完并收到覆盖全部字节的 ack 或 file-done。
   * 这里只提供两个判定：
   *   maySend(ackedBytes, nextOffset) —— 未确认字节没超过 WINDOW_BYTES 才继续发（背压）；
   *   isComplete(ackedBytes, doneSeen) —— ack 覆盖了全部字节，或者收到了 file-done。
   */
  function maySend(ackedBytes, nextOffset) {
    return nextOffset - ackedBytes <= WINDOW_BYTES;
  }
  function isComplete(size, ackedBytes, doneSeen) {
    return doneSeen === true || ackedBytes >= size;
  }

  // ---- 隔离属性（com.apple.quarantine）----
  // 值的写法和浏览器下载一致：标志;下载时间（十六进制秒）;来源应用;UUID。0083 是「浏览器之外的网络下载」，
  // 有了这个属性，Gatekeeper 对里面的可执行内容照常把关——和「等效浏览器下载」的意思一致。
  function quarantineValue(nowMs, uuid) {
    const seconds = Math.max(0, Math.floor(Number(nowMs) / 1000)).toString(16);
    const id = String(uuid || '').replace(/[^0-9A-Fa-f-]/g, '').toUpperCase();
    return `0083;${seconds};P2P Screen;${id || '00000000-0000-0000-0000-000000000000'}`;
  }

  /** 一次传输对外的进度快照（界面、日志、测试用）。 */
  function describeTransfer(t) {
    return { id: t.id, name: t.name, size: t.size, received: t.received, done: t.done === true, failed: t.failed || null };
  }

  return {
    MAX_FILE_BYTES, FILE_CHUNK_BYTES, ACK_EVERY_BYTES, WINDOW_BYTES, STALL_TIMEOUT_MS,
    MAX_ACTIVE_PER_DEVICE, MAX_ACTIVE_TOTAL, MAX_FILES_PER_PICK, NAME_MAX_BYTES, ID_RE, FILE_TYPES,
    sanitizeName, uniqueName, validateFileMessage,
    fileOffer, fileChunk, fileAck, fileDone, fileAccept, fileCancel, fileError, assertChunkFits,
    bytesToBase64url, base64urlToBytes, createFileRx, maySend, isComplete,
    quarantineValue, describeTransfer,
  };
});

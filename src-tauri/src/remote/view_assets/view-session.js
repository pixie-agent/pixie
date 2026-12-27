// 电脑连电脑的网页（public/view.html）的会话逻辑：信令、WebRTC、配对、配对之后的输入闸门。
//
// 这一份对应手机端的 SessionDriver.kt + PairLockoutGate.kt + InputPipeline.kt：同样的协议（PROTOCOL.md v2）、
// 同样的信令、同样的数据通道，安全检查一条不少、一条不放松：
//   · 连信令时带票据（令牌 k 推出来的）或访客凭据 g，不把令牌本身放进信令连接（3.1）；
//   · 只处理来自宿主（from === "h"）的消息（3.5）；
//   · offer 里的 DTLS 指纹必须唯一一致，否则不接，发 bye（auth-failed）后断开、不重试（第 4 节）；
//   · 候选的条数和大小有上限，先于 offer 到达的先缓存（3.2）；
//   · 用 SRP 配对，校验宿主的证明 m2（恒定时间比较）；没有人请求就来的 paired、证明不对、协议版本过低都断开，
//     在此之前一个输入消息也不发（第 6 节）；
//   · 配对失败不自动重试；bad-code 忘掉输入的配对码，bad-token 记下令牌已被拒绝；
//   · pair-lockout / pair-locked 之后按协议等待（30 秒；5 分钟起逐次加倍到 60 分钟），冷却按「信令地址 + 房间」记；
//   · 没有配对成功之前，输入消息一律不出这个页面（sendInput 和更底下的 send 各挡一道）；
//   · 宿主暂停远程控制（control: false）时输入不出这个页面；另有手机端没有的「只看」开关，打开时同样不出。
//
// 这个文件不碰浏览器界面：界面（public/view.js）只调用这里的方法、读 snapshot()。
// RTCPeerConnection、信令客户端、计时器都能从外面换掉（单元测试用假的），页面里用浏览器自己的。
(function (root, factory) {
  const inNode = typeof module === 'object' && module.exports;
  const deps = inNode
    ? [require('./protocol.js'), require('./crypto.js'), require('./srp.js'), require('./signal-client.js'), require('./view-core.js'), require('../../signaling/core.js')]
    : [root.P2PSProtocol, root.P2PSCrypto, root.P2PSSrp, root.P2PSSignalClient, root.P2PSViewCore, root.P2PSignalCore];
  if (inNode) module.exports = factory(...deps);
  else root.P2PSViewSession = factory(...deps);
})(typeof self !== 'undefined' ? self : this, function (P, C, Srp, SignalClientModule, core, signalCore) {
  'use strict';

  const HOST_ID = 'h';
  // 协议 3.3 的默认 STUN。v2 的宿主一定会在 offer 之前发 config；offer 都到了还没有 config 时才用这个列表。
  const DEFAULT_STUN = [
    { urls: 'stun:stun.l.google.com:19302' },
    { urls: 'stun:stun1.l.google.com:19302' },
    { urls: 'stun:stun.cloudflare.com:3478' },
  ];
  const CODE_RE = /^\d{6}$/;
  const CLIENT = 'web-view/0.1.0';
  // 各个等待的时间（毫秒），和手机端取相同的值；测试可以用 options.timeouts 改短。
  const DEFAULT_TIMEOUTS = Object.freeze({
    offer: 15000, // 进了房间之后多久没收到 offer 就放弃
    // 发出 answer 之后多久数据通道没打开就放弃。LAN 直连 20s 足够；走 TURN 中继（免费公共 TURN、跨境路径）
    // ICE 校验就要 12~25s，再加 DTLS/SCTP，20s 会把恰好差一点的连接掐死（2026-12-27 同机冒烟：20.0s 整秒输给
    // 定时器、页面 teardown 顺手把信令也关了，宿主按协议把会话结束掉）。放宽到 45s，和宿主侧 60s 建连上限一致。
    channel: 45000,
    pair: 10000, // pair-start / pair-confirm 之后多久没有下文就放弃
    disconnected: 5000, // 点对点连接断开之后给多久恢复
    keepaliveIdle: 3000, // 第 13 节：已配对的设备每 2–5 秒发一次 ping
    keepaliveHolding: 1000, // 有按键或鼠标键按住时每秒一次
    noHostDelay: 1500, // 电脑还没连上信令时隔多久重试
  });
  const NO_HOST_RETRIES = 8;
  const MAX_DISPLAYS = 16;
  const ICE_URL_RE = /^(stun|turn|turns):/;

  // 电脑的**非致命**权限提示 code（与宿主 host.rs 的 screen_notice_code 同一
  // 份名单，2026-12-28 权限明确化）：会话继续、绝不断开、不触发重连——画面
  // 没了是「缺权限」这类状态问题，重连解决不了，显示成常驻状态才有用。
  // 恢复类 code（*-restored）清掉对应提示。
  const ALERT_CODES = new Set([
    'no-screen-permission',
    'screen-unavailable',
    'screen-restored',
    'no-accessibility',
    'accessibility-restored',
  ]);
  // 宿主没带 message（老版本）时的兜底文案；有 message 用宿主的。
  const ALERT_FALLBACK = {
    'no-screen-permission': '电脑端缺少「屏幕录制」权限，暂时看不到屏幕画面',
    'screen-unavailable': '电脑端屏幕采集不可用，暂时看不到屏幕画面',
    'no-accessibility': '电脑端缺少「辅助功能」权限：能看画面，但鼠标键盘不会生效',
  };

  const BYE_TEXT = {
    'host-shutdown': '电脑已退出',
    'ice-failed': '无法直连：NAT 穿透失败。请确认两台电脑在同一局域网，或者给电脑端配置 TURN 中继后重试',
    'unsupported-version': '网页的协议版本过低，请刷新页面',
    'unpaired-timeout': '连接后 60 秒内没有完成配对，电脑断开了连接',
    'too-many-devices': '电脑上的设备已满，请稍后再试',
    replaced: '等待配对的连接太多，这一条被后来的连接取代，请稍后再试',
    'pair-lockout': '这条连接上配对失败的次数太多，至少等 30 秒再试',
    'pair-locked': '电脑暂停接受「输入配对码」的配对，至少等 5 分钟再试；用配对地址里的令牌配对不受影响',
    'control-revoked': '电脑上断开了这台设备，配对码和配对地址已经更换，请重新打开电脑上当前的配对地址',
    'auth-failed': '无法确认对面是这台电脑，已断开连接',
    user: '已断开',
  };
  const PAIR_LABEL = { code: '配对码', token: '配对地址里的令牌' };

  const isIceUrl = (u) => typeof u === 'string' && ICE_URL_RE.test(u);
  /** 宿主的 config 里的 iceServers：只认 stun: / turn: / turns: 三种地址。协议要求原样使用宿主给的列表（第 4 节），空列表也照用。 */
  function readIceServers(config) {
    if (!config || !Array.isArray(config.iceServers)) return null;
    const out = [];
    for (const server of config.iceServers.slice(0, 16)) {
      if (!server || typeof server !== 'object') continue;
      const urls = [server.urls].flat().filter(isIceUrl).map((u) => u.slice(0, 512));
      if (!urls.length) continue;
      const entry = { urls: urls.length === 1 ? urls[0] : urls };
      if (typeof server.username === 'string' && server.username) entry.username = server.username.slice(0, 256);
      if (typeof server.credential === 'string' && server.credential) entry.credential = server.credential.slice(0, 256);
      out.push(entry);
    }
    return out;
  }
  // 宿主报的显示器：{ index, name, width, height, scale, x, y, main }
  function readDisplay(d) {
    if (!d || typeof d !== 'object') return null;
    const { index, width, height, x, y } = d;
    if (!(Number.isInteger(index) && index >= 0)) return null;
    if (!(Number.isFinite(width) && width > 0 && Number.isFinite(height) && height > 0)) return null;
    if (!(Number.isFinite(x) && Number.isFinite(y))) return null;
    return { index, name: P.cleanLabel(d.name, P.MAX_NAME_CHARS), width, height, scale: Number.isFinite(d.scale) && d.scale > 0 ? d.scale : 1, x, y, main: d.main === true };
  }
  function readDisplays(list) {
    if (!Array.isArray(list)) return [];
    return list.slice(0, MAX_DISPLAYS).map(readDisplay).filter(Boolean);
  }
  function readHost(h) {
    const host = h && typeof h === 'object' ? h : {};
    return { name: P.cleanLabel(host.name, P.MAX_NAME_CHARS), os: P.cleanLabel(host.os, 32), osVersion: P.cleanLabel(host.osVersion, 32), app: P.cleanLabel(host.app, 32) };
  }
  const methodName = (method) => PAIR_LABEL[method] || method;

  /**
   * @param {{ SignalClient?: Function, createPeerConnection?: Function, now?: Function, setTimeout?: Function, clearTimeout?: Function,
   *           setInterval?: Function, clearInterval?: Function, timeouts?: object, hooks?: object, onChange?: Function, onTrack?: Function,
   *           onGateClosed?: Function, onHostClipboard?: Function, onFile?: Function, clientName?: string, features?: string[], log?: Function }} [options]
   *   onFile：电脑发来的文件传输消息（第 9.4 节）转到这里；校验和实际收发在页面（view.js + filex.js）里做。
   *   hooks（测试用）：beforeSend(msg) 返回 null 表示丢掉这条消息、afterReceive(msg) 返回 null 表示丢掉收到的消息。
   */
  class ViewSession {
    constructor(options = {}) {
      this.Signal = options.SignalClient || SignalClientModule.SignalClient;
      this.createPeerConnection = options.createPeerConnection || ((config) => new RTCPeerConnection(config));
      this.now = options.now || Date.now;
      // 浏览器的计时器函数不能带着别的 this 调用（Illegal invocation），所以用箭头函数包一层。
      this.setTimer = options.setTimeout || ((fn, ms) => setTimeout(fn, ms));
      this.clearTimer = options.clearTimeout || ((id) => clearTimeout(id));
      this.setTick = options.setInterval || ((fn, ms) => setInterval(fn, ms));
      this.clearTick = options.clearInterval || ((id) => clearInterval(id));
      this.T = Object.assign({}, DEFAULT_TIMEOUTS, options.timeouts || {});
      this.hooks = options.hooks || {};
      this.onChange = options.onChange || (() => {});
      this.onTrack = options.onTrack || (() => {});
      this.onGateClosed = options.onGateClosed || (() => {});
      this.onHostClipboardCb = options.onHostClipboard || (() => {});
      this.onFileCb = options.onFile || (() => {});
      this.logFn = options.log || null;
      this.clientName = P.cleanLabel(options.clientName, P.MAX_NAME_CHARS) || '网页浏览器';
      // hello 里声明本页面支持的扩展。clipboard：电脑上的剪贴板变了时接收电脑发来的文字（页面能写本机剪贴板时才声明）。
      this.features = (Array.isArray(options.features) ? options.features : []).filter((f) => P.FEATURES.includes(f));
      // 第 9.5 节：页面能不能写本机剪贴板（features 里有 clipboard）并且请求电脑推送剪贴板变化时，hello 里带上 clipboardPush: true。
      // 宿主按设备粒度开这条会话的推送，断开即停。
      this.clipboardPush = options.clipboardPush === true && this.features.includes('clipboard');
      this.reset();
    }

    /** 回到什么都没有的状态（不带界面提示）。 */
    reset() {
      this.phase = 'idle';
      this.target = null;
      this.saved = null;
      this.cooldownKey = '';
      this.cooldown = new core.CooldownGate(this.now);
      this.ticketed = false;
      this.pairMethod = '';
      this.attemptsLeft = null;
      this.byeReason = '';
      this.notice = '';
      this.authFailed = false;
      this.tokenRejected = false;
      // 电脑的非致命权限提示（code → message）：error 消息里名单内的 code 挂
      // 这里，恢复类 code 摘掉。界面显示成常驻状态，不影响会话。
      this.hostAlerts = {};
      this.lastCode = '';
      this.session = '';
      this.hostName = '';
      this.host = null;
      this.featuresHost = [];
      this.display = null;
      this.displays = [];
      this.control = null;
      this.quality = 'auto';
      this.video = null;
      this.focus = null;
      this.pairedAt = 0;
      this.viewOnly = false;
      this.ice = '';
      this.rtt = null;
      this.received = 0;
      this.sentCount = 0;
      this.droppedInputs = 0; // 闸门关着的时候挡下来的输入条数（界面提示和测试用）
      this.heldCount = 0;
      this.sent = []; // 发出的消息类型（pair-start 另记方式），最多留 2000 条
      this.logLines = [];
      this.signal = null;
      this.pc = null;
      this.dc = null;
      this.config = null;
      this.pending = [];
      this.candidatesSeen = 0;
      this.remoteSet = false;
      this.fpHost = '';
      this.fpPhone = '';
      this.pair = null;
      this.lastPairStartAt = -Infinity;
      this.noHostRetries = 0;
      this.retryNoHost = false;
      this.timer = {};
      this.keepalive = null;
    }

    // ---- 给界面读的状态 ----
    snapshot() {
      return {
        phase: this.phase, notice: this.notice, byeReason: this.byeReason, authFailed: this.authFailed,
        room: this.saved ? this.saved.room : '', saved: !!this.saved, hasToken: !!(this.saved && this.saved.token), ticketed: this.ticketed, pairMethod: this.pairMethod, attemptsLeft: this.attemptsLeft,
        hostName: this.hostName, host: this.host, session: this.session, features: this.featuresHost.slice(),
        hostAlerts: Object.assign({}, this.hostAlerts),
        display: this.display, displays: this.displays.slice(), control: this.control, quality: this.quality, video: this.video, focus: this.focus,
        paired: this.phase === 'paired', viewOnly: this.viewOnly, inputOpen: this.inputOpen(), clipPush: this.clipboardPush,
        pairedAt: this.pairedAt, ice: this.ice, rtt: this.rtt, received: this.received, sent: this.sentCount,
        droppedInputs: this.droppedInputs, heldCount: this.heldCount,
        cooldownMs: this.cooldown.remainingMs(this.cooldownKey, 'code'),
        lockoutMs: this.cooldown.remainingMs(this.cooldownKey, 'token'),
        tokenRejected: this.tokenRejected,
        canToken: !!(this.saved && this.saved.token && !this.tokenRejected),
      };
    }
    /** 通知界面状态变了。 */
    changed() {
      try {
        this.onChange(this.snapshot());
      } catch (err) {
        this.log('界面回调出错：' + (err && err.message));
      }
    }
    log(text) {
      const line = `${new Date(this.now()).toTimeString().slice(0, 8)} ${text}`;
      this.logLines.push(line);
      if (this.logLines.length > 200) this.logLines.shift();
      if (this.logFn) {
        try {
          this.logFn(text);
        } catch {
          /* 界面的日志出错不影响会话 */
        }
      }
    }
    setPhase(phase, text) {
      this.phase = phase;
      this.notice = text || '';
      this.changed();
    }

    // ---- 闸门 ----
    /** 输入消息现在能不能发：已配对、数据通道开着、电脑没有暂停远程控制、本页面不在「只看」。 */
    inputOpen() {
      return this.phase === 'paired' && !!this.dc && this.dc.readyState === 'open' && this.control === true && !this.viewOnly;
    }
    /** 发一条输入消息。闸门关着就记一条「挡下来了」并返回 false。 */
    sendInput(msg) {
      if (!this.inputOpen()) {
        this.droppedInputs += 1;
        return false;
      }
      const ok = this.send(msg);
      if (ok) this.trackHeld(msg);
      return ok;
    }
    /** 数着有多少按键 / 鼠标键 / 修饰键按着没松：决定 ping 的间隔，界面也用它提醒「有键没松开」。 */
    trackHeld(msg) {
      if (msg.type === 'release') this.heldCount = 0;
      else if ((msg.type === 'button' || msg.type === 'key' || msg.type === 'modifier') && msg.down === true) this.heldCount += 1;
      else if ((msg.type === 'button' || msg.type === 'key' || msg.type === 'modifier') && msg.down === false && this.heldCount > 0) this.heldCount -= 1;
    }
    release() {
      return this.sendInput({ type: 'release' });
    }
    /** 「只看」：打开时先把这台设备按住的一切松开（闸门还开着的时候），再关闸门。 */
    setViewOnly(on) {
      on = !!on;
      if (on && !this.viewOnly) {
        if (this.inputOpen()) this.release();
        this.heldCount = 0;
      }
      const was = this.viewOnly;
      this.viewOnly = on;
      // 第 9.5 节：只看时不共享剪贴板。请求过推送、且真的开着的会话，把这个变化告诉电脑（关掉只看再打开）。
      if (was !== on && this.phase === 'paired' && this.clipboardPush && this.hasFeature('clipboard')) {
        this.send({ type: 'clipboard-sync', on: !on });
      }
      this.changed();
    }
    /** 请求电脑开 / 关这条会话的剪贴板推送（第 9.5 节）。没请求过推送、或者电脑没声明支持剪贴板扩展时不发，返回 false。 */
    setClipboardSync(on) {
      if (!this.clipboardPush || !this.hasFeature('clipboard')) return false;
      return this.send({ type: 'clipboard-sync', on: !!on });
    }
    /** 电脑暂停了远程控制，或者连接断了：本页面记的「按着的键」全部作废（电脑那边自己会松开）。 */
    gateClosed() {
      this.heldCount = 0;
      try {
        this.onGateClosed();
      } catch {
        /* ignore */
      }
    }
    /** 一段文字（输入法上屏的、粘贴的）：按一条的上限分几条，每条都过闸门。至少发出一条才返回 true。 */
    sendText(text) {
      let ok = false;
      for (const chunk of core.textChunks(text)) ok = this.sendInput({ type: 'text', text: chunk }) || ok;
      return ok;
    }
    move(x, y) {
      if (!Number.isFinite(x) || !Number.isFinite(y)) return false;
      return this.sendInput({ type: 'move', x: clamp(x, 0, 1), y: clamp(y, 0, 1) });
    }
    button(name, down, extra) {
      if (!P.BUTTONS.includes(name)) return false;
      return this.sendInput(Object.assign({ type: 'button', button: name, down: !!down }, extra || {}));
    }
    wheel(dx, dy, phase) {
      if (!Number.isFinite(dx) || !Number.isFinite(dy)) return false;
      return this.sendInput({ type: 'wheel', dx, dy, phase: P.WHEEL_PHASES.includes(phase) ? phase : 'change' });
    }
    // 扩展（第 9 节）：只在电脑声明支持时才发。画质和显示器是「看」的设置，只看时也能用；剪贴板是往电脑里送内容，只看时不发。
    hasFeature(name) {
      return this.phase === 'paired' && this.featuresHost.includes(name);
    }
    setQuality(level) {
      if (!P.QUALITY_LEVELS.includes(level) || !this.hasFeature('quality')) return false;
      return this.send({ type: 'quality', level });
    }
    setDisplay(index) {
      if (!Number.isInteger(index) || index < 0 || !this.hasFeature('display')) return false;
      return this.send({ type: 'set-display', index });
    }
    sendClipboard(text) {
      if (!this.hasFeature('clipboard')) return false;
      const chars = Array.from(typeof text === 'string' ? text : '');
      if (!chars.length || chars.length > P.MAX_CLIPBOARD_CODEPOINTS) return false;
      return this.sendInput({ type: 'clipboard', text: chars.join('') });
    }

    // ---- 连接 ----
    /** target：{ room, token, guest, signalUrl }（view-core.parseViewSearch / parsePastedTarget 的结果）。 */
    connect(target) {
      const t = target || {};
      const room = String(t.room || '').trim().toLowerCase();
      const token = String(t.token || '').trim();
      const guest = String(t.guest || '').trim();
      const signalUrl = String(t.signalUrl || '');
      if (!core.SIGNAL_RE.test(signalUrl) || !core.ROOM_RE.test(room)) {
        this.setPhase('failed', '信令地址或房间 ID 不对');
        return false;
      }
      if (token && !core.TOKEN_RE.test(token)) {
        this.setPhase('failed', '配对令牌格式不对（应该是 22 个字符）');
        return false;
      }
      if (guest && !core.GUEST_RE.test(guest)) {
        this.setPhase('failed', '访客凭据格式不对（应该是 16 个字符）');
        return false;
      }
      this.teardown();
      this.saved = { room, token, guest, signalUrl };
      this.noHostRetries = 0;
      this.retryNoHost = false;
      this.byeReason = '';
      this.notice = '';
      this.authFailed = false;
      this.tokenRejected = false;
      this.pairMethod = '';
      this.setPhase('signaling', '正在连接…');
      this.openSignal();
      return true;
    }
    /** 用上一次的地址再连一次。 */
    reconnect() {
      return this.saved ? this.connect(this.saved) : false;
    }
    /** 主动断开：先松开一切，再告诉电脑。 */
    disconnect() {
      if (this.inputOpen()) this.release();
      this.send({ type: 'bye', reason: 'user' });
      this.byeReason = 'user';
      this.setPhase('disconnected', BYE_TEXT.user);
      this.teardown();
    }

    openSignal() {
      const { room, token, guest, signalUrl } = this.saved;
      this.cooldownKey = signalUrl + '|' + room;
      // 「持票连接」按协议 3.3 的意思：局域网里是带着有效票据（令牌的 HMAC）的连接；跨网络里带着访客凭据的连接都算
      // （信令服务把带访客凭据的连接按持票对待）。它决定电脑那边给不给 TURN 条目、房间里留不留位置。
      this.ticketed = !!(token || guest);
      const signal = new this.Signal({ reconnect: false });
      this.signal = signal;
      // 这条信令连接上的事件，只在它还是当前这条连接时才处理（2026-12-26，独立复查的中 2）。
      // 旧连接 close() 之后，它的 close 事件可能迟到很久：对端不应答关闭握手时（电脑睡眠、断网、进程卡住），浏览器要到
      // 关闭握手超时（无界面 Chrome 里量到的是 60 秒）才派发。这期间如果已经重新连上并配对了，迟到的 close 不能把新的连接断掉；
      // 迟到的 message（电脑的 bye、offer）、left、server-error 也一样，都是旧连接上的事。teardown() 里不摘这些回调，
      // 靠这里核对「是不是当前这条」：teardown() 先把 this.signal 置空再 close()，所以同一条连接自己收掉之后事件也不再处理。
      const current = () => this.signal === signal;
      signal.on('message', (msg) => {
        if (current()) this.onSignalMessage(msg);
      });
      signal.on('left', (id) => {
        if (!current() || id !== HOST_ID) return;
        this.log('电脑离开了房间');
        this.byeReason = this.byeReason || 'host-left';
        this.heldCount = 0;
        this.setPhase('disconnected', '电脑已离开');
        this.gateClosed();
        this.teardown();
      });
      signal.on('server-error', (msg) => {
        if (current()) this.onServerError(msg);
      });
      signal.on('close', (ev) => {
        if (current()) this.onSignalClose(ev);
      });
      // 票据 = HMAC(令牌)，不把令牌本身放进信令连接；访客凭据只出现在跨网络的配对地址里（3.1）。
      // 两种凭据都有的地址：用访客凭据连信令，用令牌配对。
      const ticket = token && !guest ? signalCore.ticketFor(token) : undefined;
      signal.connect(signalUrl, { r: room, role: 'phone', name: this.clientName, g: guest || undefined, t: ticket });
      this.arm('offer', this.T.offer, () => this.fail('电脑没有回应（15 秒内没有收到连接请求）'));
    }

    onSignalMessage(msg) {
      if (!msg || msg.from !== HOST_ID) return; // 只处理来自宿主的消息（3.5）
      if (msg.type === 'config') {
        this.config = msg;
        this.flushCandidates();
      } else if (msg.type === 'offer') {
        this.onOffer(msg).catch((err) => this.fail('建立连接失败：' + (err && err.message)));
      } else if (msg.type === 'candidate') {
        if (!P.validCandidate(msg)) return; // 形状和大小不合 3.2：不加进去
        if (this.candidatesSeen >= P.MAX_CANDIDATES) return; // 每个会话最多 64 条，超出的忽略
        this.candidatesSeen += 1;
        this.pending.push(msg);
        this.flushCandidates();
      } else if (msg.type === 'bye') {
        this.hostBye(msg.reason);
      }
    }

    onServerError(msg) {
      if (!msg) return;
      this.log(`信令：${msg.code}${msg.message ? '，' + msg.message : ''}`);
      if (msg.code === 'no-host') this.retryNoHost = true; // 电脑还没连上信令：等一下再连（3.1）
      else if (msg.code === 'unauthorized') {
        this.byeReason = 'unauthorized';
        this.setPhase('failed', '信令服务拒绝了连接（凭据不对）：配对地址可能已经失效，请重新打开电脑上当前的配对地址');
      } else if (msg.code === 'room-full') {
        this.byeReason = 'room-full';
        this.setPhase('failed', '房间已满，请稍后再试');
      }
    }

    onSignalClose(ev) {
      if (this.phase === 'disconnected' || this.phase === 'failed' || this.phase === 'idle') return;
      if (this.retryNoHost && this.noHostRetries < NO_HOST_RETRIES) {
        this.retryNoHost = false;
        this.noHostRetries += 1;
        const again = this.saved;
        const seconds = Math.round(this.T.noHostDelay / 1000);
        this.log(`电脑还没有连上信令（no-host），${seconds} 秒后重试（${this.noHostRetries}/${NO_HOST_RETRIES}）`);
        this.teardown();
        this.setPhase('signaling', `电脑暂时不在线，${seconds} 秒后重试（${this.noHostRetries}/${NO_HOST_RETRIES}）`);
        this.arm('nohost', this.T.noHostDelay, () => {
          if (this.phase === 'signaling' && again) this.openSignal();
        });
        return;
      }
      const code = ev && Number.isInteger(ev.code) ? ev.code : 0;
      this.byeReason = this.byeReason || (code ? `signal-closed-${code}` : 'signal-closed');
      this.heldCount = 0;
      this.setPhase('disconnected', `信令断开${code ? `（close ${code}）` : ''}`);
      this.gateClosed();
      this.teardown();
    }

    /** 宿主的 config 里的 iceServers；没有 config 时用默认 STUN。 */
    iceServers() {
      const servers = readIceServers(this.config);
      return servers === null ? DEFAULT_STUN.slice() : servers;
    }

    async onOffer(msg) {
      this.disarm('offer');
      if (this.pc) return; // 同一条连接上的第二个 offer：不理
      // offer 里没有指纹行，或者各行不一致（第 4 节）：无法确认对面是这台电脑，不接这个 offer。
      this.fpHost = P.dtlsFingerprint(msg.sdp) || '';
      if (!this.fpHost) return this.authFail('电脑的 offer 里没有一致的 DTLS 指纹');
      const pc = this.createPeerConnection({ iceServers: this.iceServers() });
      this.pc = pc;
      // 对等连接和数据通道上的回调也都先核对「还是当前这条连接」：这条连接收掉之后（断开、重新连接）迟到的候选、轨道、
      // 状态变化、数据通道消息都不能作用到新的连接上。teardown() 也会把这些回调置空，这里是第二道。
      const live = () => this.pc === pc;
      pc.onicecandidate = (e) => {
        if (!live()) return;
        if (e.candidate) this.signalSend({ type: 'candidate', to: HOST_ID, candidate: e.candidate.candidate, sdpMid: e.candidate.sdpMid, sdpMLineIndex: e.candidate.sdpMLineIndex });
      };
      pc.ontrack = (e) => {
        if (!live()) return;
        try {
          this.onTrack(e.streams && e.streams[0] ? e.streams[0] : null, e.track);
        } catch (err) {
          this.log('显示画面出错：' + (err && err.message));
        }
      };
      pc.ondatachannel = (e) => {
        if (live()) this.onDataChannel(e.channel);
      };
      pc.oniceconnectionstatechange = () => {
        if (live()) this.onIce();
      };
      pc.onconnectionstatechange = () => {
        if (live()) this.onIce();
      };
      // 下面每一步 await 之后都可能已经不在当前这条连接上了（等待期间断开、重新连接）：那就什么都不要再做；
      // 出错也不能去 fail()——那会把新的连接断掉。
      try {
        await pc.setRemoteDescription({ type: 'offer', sdp: msg.sdp });
        if (!live()) return;
        this.remoteSet = true;
        this.flushCandidates();
        const answer = await pc.createAnswer();
        if (!live()) return;
        await pc.setLocalDescription(answer);
        if (!live()) return;
        this.fpPhone = P.dtlsFingerprint(pc.localDescription.sdp) || '';
        if (!this.fpPhone) return this.authFail('拿不到这条连接自己的 DTLS 指纹');
        this.arm('channel', this.T.channel, () => this.fail('数据通道没有建立（20 秒）'));
        this.signalSend({ type: 'answer', to: HOST_ID, sdp: pc.localDescription.sdp });
        this.log('已回复 answer');
      } catch (err) {
        if (live()) this.fail('建立连接失败：' + (err && err.message));
      }
    }

    flushCandidates() {
      const pc = this.pc;
      if (!pc || !this.remoteSet) return;
      for (const c of this.pending.splice(0)) Promise.resolve(pc.addIceCandidate({ candidate: c.candidate, sdpMid: c.sdpMid, sdpMLineIndex: c.sdpMLineIndex })).catch(() => {});
    }

    onIce() {
      const pc = this.pc;
      if (!pc) return;
      this.ice = pc.iceConnectionState || pc.connectionState || '';
      if (pc.iceConnectionState === 'failed' || pc.connectionState === 'failed') {
        this.fail('无法建立点对点连接（ICE failed）');
        return;
      }
      if (pc.iceConnectionState === 'disconnected' || pc.connectionState === 'disconnected') {
        if (this.timer.disconnected === undefined) this.arm('disconnected', this.T.disconnected, () => this.fail('连接中断'));
      } else this.disarm('disconnected');
      this.changed();
    }

    onDataChannel(channel) {
      if (!channel || channel.label !== 'input') return; // 协议约定的 DataChannel label
      if (this.dc) return;
      this.dc = channel;
      // 数据通道上的回调同样核对是当前这条通道（teardown() 会把它们置空，这里是第二道）
      const live = () => this.dc === channel;
      channel.onopen = () => {
        if (live()) this.onChannelOpen();
      };
      channel.onmessage = (ev) => {
        if (!live()) return;
        if (typeof ev.data !== 'string') return;
        let obj;
        try {
          obj = JSON.parse(ev.data);
        } catch {
          return;
        }
        const fixed = this.hooks.afterReceive ? this.hooks.afterReceive(obj) : obj;
        if (fixed) this.onMessage(fixed);
      };
      channel.onclose = () => {
        if (!live()) return;
        this.log('数据通道已关闭');
        this.gateClosed();
        if (this.phase !== 'disconnected' && this.phase !== 'failed' && this.phase !== 'idle') {
          this.byeReason = this.byeReason || 'channel-closed';
          this.setPhase('disconnected', '连接已断开');
        }
        this.teardown();
      };
      channel.onerror = () => {};
    }

    onChannelOpen() {
      this.disarm('channel');
      this.log('数据通道已打开');
      this.send({
        type: 'hello', name: this.clientName, client: CLIENT, proto: P.PROTOCOL, features: this.features,
        ...(this.clipboardPush ? { clipboardPush: true } : {}),
      });
      // 配对地址里带着令牌：不用输入配对码。令牌已经被拒绝过（bad-token）就只剩配对码这一条路。
      if (this.saved && this.saved.token && !this.tokenRejected) {
        if (this.startPair('token', this.saved.token)) return;
        // 没能开始：还在冷却里（电脑用 pair-lockout 断开过），或者离开上一次 pair-start 不到 500 毫秒（刚断开马上又连上）。
        // 等够之后自动配对一次；这段时间里界面停在「等待配对」，不是卡在「正在连接」。（单元测试查出来的。）
        const wait = Math.max(this.cooldown.remainingMs(this.cooldownKey, 'token'), P.MIN_PAIR_START_INTERVAL_MS - (this.now() - this.lastPairStartAt));
        this.setPhase('awaiting-pair', this.notice || '已连接到电脑，请稍等');
        if (wait > 0) {
          this.arm('autopair', wait, () => {
            if (this.phase !== 'awaiting-pair' || this.pair || !this.saved || !this.saved.token || this.tokenRejected) return;
            this.startPair('token', this.saved.token);
          });
        }
      } else this.setPhase('awaiting-pair', '已连接到电脑，请输入电脑窗口里显示的 6 位配对码');
    }

    /**
     * 发起一次配对（第 6 节）。secret 是配对码或配对令牌，只在这里用一次，不会以任何形式发出去。
     * 一条连接上同一时间只做一次；不自动重试（每建立一次会话，对面只有一次猜的机会）。
     */
    startPair(method, secret) {
      const dc = this.dc;
      if (!dc || dc.readyState !== 'open') return false;
      if (this.pair) {
        this.log('上一次配对还没有结束');
        return false;
      }
      if (!this.fpHost || !this.fpPhone) {
        this.authFail('拿不到这条连接的 DTLS 指纹');
        return false;
      }
      secret = String(secret == null ? '' : secret).trim();
      if (method === 'code' ? !CODE_RE.test(secret) : !(method === 'token' && core.TOKEN_RE.test(secret))) return false;
      // 两次 pair-start 之间至少 500 毫秒（宿主对更快的回 rate-limited）：这里先挡住。
      if (this.now() - this.lastPairStartAt < P.MIN_PAIR_START_INTERVAL_MS) {
        this.notice = '点得太快了，稍等一下再试';
        this.changed();
        return false;
      }
      const wait = this.cooldown.remainingMs(this.cooldownKey, method);
      if (wait > 0) {
        this.notice = `还要等 ${Math.ceil(wait / 1000)} 秒才能再用配对码配对`;
        this.changed();
        return false;
      }
      const { a, A } = Srp.phoneStart();
      this.pair = { method, a, A, secret, expectedM2: '', confirmSent: false };
      this.lastPairStartAt = this.now();
      this.pairMethod = method;
      this.attemptsLeft = null;
      this.setPhase('pairing', `正在配对（${methodName(method)}）…`);
      this.arm('pair', this.T.pair, () => this.pairTimedOut());
      const ok = this.send({ type: 'pair-start', method, a: C.base64url(Srp.toBytes(A, Srp.GROUP.bytes)) });
      if (!ok) {
        this.disarm('pair');
        this.pair = null;
      }
      return ok;
    }
    pairWithCode(code) {
      const text = String(code == null ? '' : code).trim();
      if (!CODE_RE.test(text)) {
        this.notice = '配对码是电脑窗口里显示的 6 位数字';
        this.changed();
        return false;
      }
      this.lastCode = text;
      return this.startPair('code', text);
    }
    /** pair-start 之后 10 秒没有下文。已经发过 pair-confirm、在等电脑的证明时没等到：按无法确认对面处理。 */
    pairTimedOut() {
      const pair = this.pair;
      if (!pair) return;
      if (pair.confirmSent) this.authFail('电脑没有给出配对证明');
      else {
        this.pair = null;
        this.pairMethod = '';
        this.setPhase('awaiting-pair', '配对没有回应，请重新输入配对码');
      }
    }

    /** 无法确认对面是这台电脑：告诉对方，然后断开。不发任何输入，不重试。 */
    // 方法名不叫 authFailed：那个名字是这个对象上的状态位（snapshot 里的 authFailed），同名的话方法会被盖住、
    // 调用时报「不是函数」。（无界面浏览器的 V18 查出来的。）
    authFail(detail) {
      this.log(`无法确认对面是这台电脑，已断开连接${detail ? '：' + detail : ''}`);
      // 数据通道还没打开时（刚收到 offer 就发现问题），bye 走信令发（8.4）；和手机端一样两边都发。
      this.send({ type: 'bye', reason: 'auth-failed' });
      if (this.signal && this.signal.open) this.signal.send({ type: 'bye', to: HOST_ID, reason: 'auth-failed' });
      this.byeReason = 'auth-failed';
      this.authFailed = true;
      this.fail(BYE_TEXT['auth-failed']);
      return false;
    }

    /**
     * 最底层的一条发送。数据通道没开着发不出去；没有配对成功时只可能有 hello / pair-start / pair-confirm / bye / ping
     * 这几种（第 5 节），别的（包括全部输入消息）在这里也出不去。
     * 输入消息（协议的 8 种，加上剪贴板）还要过闸门：电脑暂停了远程控制、本页面在「只看」，在这里也出不去——
     * 和 sendInput 各挡一道，界面里哪个调用绕过了 sendInput 也一样。
     */
    send(obj) {
      const dc = this.dc;
      if (!dc || dc.readyState !== 'open') return false;
      if (this.phase !== 'paired' && !P.PRE_PAIR_TYPES.includes(obj.type)) return false;
      if ((P.INPUT_TYPES.includes(obj.type) || obj.type === 'clipboard') && !this.inputOpen()) {
        this.droppedInputs += 1;
        return false;
      }
      const out = this.hooks.beforeSend ? this.hooks.beforeSend(obj) : obj;
      if (!out) return false;
      dc.send(JSON.stringify(out));
      this.sentCount += 1;
      this.sent.push(out.type === 'pair-start' ? 'pair-start:' + out.method : out.type);
      if (this.sent.length > 2000) this.sent.shift();
      return true;
    }
    signalSend(obj) {
      if (this.signal) this.signal.send(obj);
    }

    /**
     * 文件传输消息的发送口（第 9.4 节）。方向闸门在这里：
     *   · 拖进来（file-offer / file-chunk，把本机文件发过去）＝完整控制权：inputOpen()（配对 + 通道 +
     *     control===true + 不在「只看」），和 sendInput 同一道闸——电脑暂停控制、只看模式时文件发不出去；
     *   · 取文件的请求与回应（file-pick / file-accept / file-ack / file-done / file-cancel）＝配对 +
     *     电脑声明了 files 就行：「只看」也能从电脑取文件。
     * file-error 两边都发，按配对 + feature 挡。
     */
    sendFile(obj) {
      const t = obj && obj.type;
      if (t !== 'file-offer' && t !== 'file-chunk' && t !== 'file-pick' && t !== 'file-accept' && t !== 'file-ack' && t !== 'file-done' && t !== 'file-cancel' && t !== 'file-error') return false;
      if (this.phase !== 'paired' || !this.hasFeature('files')) return false;
      if ((t === 'file-offer' || t === 'file-chunk') && !this.inputOpen()) {
        this.droppedInputs += 1;
        return false;
      }
      const dc = this.dc;
      if (!dc || dc.readyState !== 'open') return false;
      dc.send(JSON.stringify(obj));
      this.sentCount += 1;
      this.sent.push(t);
      if (this.sent.length > 2000) this.sent.shift();
      return true;
    }

    onMessage(obj) {
      if (!obj || typeof obj.type !== 'string') return;
      this.received += 1;
      switch (obj.type) {
        case 'pair-srp': {
          const pair = this.pair;
          if (!pair) {
            this.log('收到 pair-srp，但没有进行中的配对（忽略）');
            return;
          }
          let proofs;
          try {
            // 字段必须与自己的 pair-start 对得上；b、salt 的长度和解码由 phoneFinish 检查，B 不在 1 ≤ B < N 里会抛错
            if (obj.method !== pair.method) throw new Error('method 与 pair-start 不一致');
            proofs = Srp.phoneFinish(pair.a, pair.A, obj.b, obj.salt, pair.secret, Srp.channelBinding(this.fpHost, this.fpPhone));
          } catch (err) {
            return this.authFail(`电脑发来的公开值不合法（${(err && err.message) || err}）`);
          }
          pair.expectedM2 = C.base64url(proofs.m2);
          if (this.send({ type: 'pair-confirm', m1: C.base64url(proofs.m1) })) pair.confirmSent = true;
          return;
        }
        case 'paired': {
          const pair = this.pair;
          if (!pair || !pair.confirmSent || !pair.expectedM2) return this.authFail('没有在配对却收到了 paired');
          // 校验电脑的证明：通过才算配对完成。不对就断开，在此之前不发任何输入（第 6 节）。
          let same = false;
          try {
            const given = C.base64urlToBytes(obj.m2);
            same = given.length === 32 && C.timingSafeEqual(given, C.base64urlToBytes(pair.expectedM2));
          } catch {
            same = false; // 缺失、长度不对、不是 base64url
          }
          if (!same) return this.authFail('电脑的证明（m2）不对，可能有人在冒充这台电脑');
          if (!(typeof obj.proto === 'number' && obj.proto >= P.PROTOCOL)) {
            this.byeReason = 'unsupported-version';
            this.send({ type: 'bye', reason: 'unsupported-version' });
            return this.fail(BYE_TEXT['unsupported-version']);
          }
          this.disarm('pair');
          this.pair = null;
          this.pairMethod = '';
          this.lastCode = '';
          this.session = typeof obj.session === 'string' ? obj.session : '';
          this.featuresHost = Array.isArray(obj.features) ? obj.features.filter((f) => P.FEATURES.includes(f)) : [];
          this.host = readHost(obj.host);
          this.hostName = this.host.name;
          this.display = readDisplay(obj.host && obj.host.display);
          this.displays = readDisplays(obj.host && obj.host.displays);
          this.control = obj.control === true; // 和手机端一样：只有布尔值 true 才算开着，缺的、null、别的类型都当暂停了控制
          this.pairedAt = this.now();
          this.heldCount = 0;
          this.cooldown.clearLockout(this.cooldownKey);
          this.tokenRejected = false;
          this.startKeepalive();
          this.log(`配对成功（已确认对面是这台电脑）：${this.hostName || '?'}`);
          this.setPhase('paired', this.control ? '' : '已配对：电脑暂停了远程控制');
          // hello 里请求过剪贴板推送（第 9.5 节）；只看是在配对之前就打开的话，这里马上告诉电脑先别推。
          // 放在 setPhase 后面：send 只放行配对之后的非握手消息。
          if (this.clipboardPush && this.viewOnly) this.send({ type: 'clipboard-sync', on: false });
          return;
        }
        case 'pair-failed': {
          this.disarm('pair');
          this.pair = null;
          this.pairMethod = '';
          this.attemptsLeft = Number.isInteger(obj.attemptsLeft) ? obj.attemptsLeft : null;
          if (obj.reason === 'bad-code') this.lastCode = ''; // 输错的配对码不留着，也不自动再试
          if (obj.reason === 'bad-token') this.tokenRejected = true; // 这条连接上不再用这个令牌
          const left = this.attemptsLeft === null ? '' : `（这条连接上还能试 ${this.attemptsLeft} 次）`;
          const text =
            obj.reason === 'bad-code'
              ? '配对码不对：请核对电脑窗口里当前显示的 6 位数字' + left
              : obj.reason === 'bad-token'
                ? '配对地址里的令牌已经失效（电脑重启过，或者重置过配对、断开过设备）。请输入电脑窗口里当前的配对码，或者重新打开当前的配对地址'
                : obj.reason === 'rate-limited'
                  ? '试得太快了，请稍等一下再试'
                  : `配对没有成功（${String(obj.reason).slice(0, 32)}）`;
          this.log(`配对失败：${obj.reason}${left}`);
          this.setPhase('awaiting-pair', text);
          return;
        }
        case 'host-state': {
          if (this.phase !== 'paired') return;
          const control = obj.control === true; // 同上：只采信布尔值
          if (obj.control !== undefined && control !== this.control) {
            this.control = control;
            if (!this.control) {
              this.gateClosed();
              this.log('电脑暂停了远程控制' + (obj.reason ? '：' + String(obj.reason).slice(0, 64) : ''));
            } else this.log('电脑恢复了远程控制');
          }
          if (obj.display !== undefined) this.display = readDisplay(obj.display);
          if (obj.displays !== undefined) this.displays = readDisplays(obj.displays);
          if (P.QUALITY_LEVELS.includes(obj.quality)) this.quality = obj.quality;
          const video = P.videoInfo(obj.video);
          if (video) this.video = video;
          if (obj.focus && typeof obj.focus === 'object') this.focus = P.focus(obj.focus.state, obj.focus.secure);
          this.changed();
          return;
        }
        case 'bye':
          this.hostBye(obj.reason);
          return;
        case 'error': {
          // 名单内的权限类 code：非致命常驻状态——挂进 hostAlerts 让界面显示
          // 成状态行；会话继续，不 teardown、不重连（画面没了是「缺权限」
          // 这类状态问题，重连解决不了）。恢复类 code 摘掉对应提示。
          const code = typeof obj.code === 'string' ? obj.code : '';
          const message = typeof obj.message === 'string' ? obj.message.slice(0, 200) : '';
          if (ALERT_CODES.has(code)) {
            if (code === 'screen-restored') {
              delete this.hostAlerts['no-screen-permission'];
              delete this.hostAlerts['screen-unavailable'];
            } else if (code === 'accessibility-restored') {
              delete this.hostAlerts['no-accessibility'];
            } else {
              this.hostAlerts[code] = message || ALERT_FALLBACK[code] || code;
            }
            this.log(`电脑提示（${code}）：${message || ALERT_FALLBACK[code] || code}`);
            this.changed();
            return;
          }
          this.log(`电脑返回错误：${code}${obj.message ? '，' + obj.message : ''}`);
          return;
        }
        case 'clipboard': {
          const text = typeof obj.text === 'string' ? Array.from(obj.text).slice(0, P.MAX_CLIPBOARD_CODEPOINTS).join('') : '';
          this.log(`收到电脑上的剪贴板文字（${Array.from(text).length} 个字符）`);
          try {
            this.onHostClipboardCb(text);
          } catch {
            /* ignore */
          }
          return;
        }
        case 'pong':
          if (typeof obj.ts === 'number' && Number.isFinite(obj.ts)) {
            this.rtt = Math.max(0, this.now() - obj.ts);
            this.changed();
          }
          return;
        default:
          // 文件传输（第 9.4 节）：只在配对之后转发给页面（校验、落盘、进度都在 view.js + filex.js 里）。
          if (P.FILE_MESSAGE_TYPES.includes(obj.type)) {
            if (this.phase !== 'paired') return;
            try {
              this.onFileCb(obj);
            } catch {
              /* 页面处理出错不连坐会话 */
            }
          }
          return;
      }
    }

    hostBye(reason) {
      reason = typeof reason === 'string' ? reason.slice(0, 32) : 'bye';
      this.byeReason = reason;
      // 冷却（第 6 节「手机的规则」）：这条连接上失败次数用完了 → 两种方式都等 30 秒；电脑暂停接受配对码 → 只挡配对码。
      if (reason === 'pair-lockout') this.cooldown.lockout(this.cooldownKey);
      if (reason === 'pair-locked') this.cooldown.lockCode(this.cooldownKey);
      this.log(`电脑结束会话（bye: ${reason}）`);
      this.heldCount = 0;
      this.setPhase('disconnected', BYE_TEXT[reason] || `电脑断开了连接（${reason}）`);
      this.gateClosed(); // 连接断了：界面记的「按着的键」作废（电脑那边自己会松开）
      this.teardown();
    }

    fail(text) {
      this.log(text);
      this.byeReason = this.byeReason || 'connect-failed';
      this.gateClosed();
      this.setPhase('failed', text);
      this.teardown();
    }

    /** 结束这一条连接：松开本地的引用、关计时器。不改 phase。 */
    teardown() {
      for (const name of Object.keys(this.timer)) this.disarm(name);
      this.stopKeepalive();
      const dc = this.dc;
      this.dc = null;
      if (dc) {
        dc.onopen = null;
        dc.onmessage = null;
        dc.onclose = null;
        dc.onerror = null;
        try {
          dc.close();
        } catch {
          /* 已关闭 */
        }
      }
      const pc = this.pc;
      this.pc = null;
      if (pc) {
        pc.onicecandidate = null;
        pc.ontrack = null;
        pc.ondatachannel = null;
        pc.oniceconnectionstatechange = null;
        pc.onconnectionstatechange = null;
        try {
          pc.close();
        } catch {
          /* 已关闭 */
        }
      }
      const signal = this.signal;
      this.signal = null;
      if (signal) {
        try {
          signal.close();
        } catch {
          /* 已关闭 */
        }
      }
      this.pending = [];
      this.candidatesSeen = 0;
      this.remoteSet = false;
      this.config = null;
      this.pair = null;
      this.fpHost = '';
      this.fpPhone = '';
      this.control = null;
      this.heldCount = 0;
      this.ice = '';
    }

    // ---- 计时器 ----
    arm(name, ms, fn) {
      this.disarm(name);
      this.timer[name] = this.setTimer(() => {
        delete this.timer[name];
        fn();
      }, typeof ms === 'number' && ms >= 0 ? ms : 0);
    }
    disarm(name) {
      if (this.timer[name] !== undefined) {
        this.clearTimer(this.timer[name]);
        delete this.timer[name];
      }
    }
    startKeepalive() {
      this.stopKeepalive();
      let lastPing = -Infinity;
      // 第 13 节：已配对的设备每 2–5 秒发一次 ping；有按键或鼠标键按着时每秒一次（宿主据此让按住的键继续重复）。
      this.keepalive = this.setTick(() => {
        if (this.phase !== 'paired') return;
        const interval = this.heldCount > 0 ? this.T.keepaliveHolding : this.T.keepaliveIdle;
        if (this.now() - lastPing < interval) return;
        lastPing = this.now();
        this.send({ type: 'ping', ts: this.now() });
      }, Math.max(50, Math.min(this.T.keepaliveIdle, this.T.keepaliveHolding)));
    }
    stopKeepalive() {
      if (this.keepalive !== null) {
        this.clearTick(this.keepalive);
        this.keepalive = null;
      }
    }

    // ---- 冷却的存取（界面把它存进浏览器的本地存储，刷新页面、关掉再开都接着等） ----
    cooldownSnapshot(offsetMs) {
      return this.cooldown.snapshot(offsetMs || 0);
    }
    restoreCooldown(records, wallNow) {
      this.cooldown.restore(records, wallNow);
    }
    /** 用配对码再连这台电脑还要等多久（毫秒）。 */
    codeCooldownMs() {
      return this.cooldown.remainingMs(this.cooldownKey, 'code');
    }
  }
  const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));

  return { ViewSession, BYE_TEXT, DEFAULT_STUN, DEFAULT_TIMEOUTS, NO_HOST_RETRIES, CLIENT, CODE_RE, readDisplay, readDisplays, readIceServers };
});

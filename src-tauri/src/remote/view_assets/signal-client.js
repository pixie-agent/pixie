// 信令 WebSocket 客户端（PROTOCOL.md 第 3 节）。宿主、调试页（手机一侧）和测试共用。
// 只负责连接、心跳和把服务端的消息分发成事件，不认识 WebRTC。
(function (root, factory) {
  if (typeof module === 'object' && module.exports) module.exports = factory();
  else root.P2PSSignalClient = factory();
})(typeof self !== 'undefined' ? self : this, function () {
  'use strict';

  const PROTOCOL = 2;
  const HEARTBEAT_MS = 25000; // 协议要求 20–30 秒
  const MAX_BACKOFF_MS = 10000;

  function isHostExists(ev) {
    return ev && ev.code === 4001;
  }

  class SignalClient {
    /**
     * @param {{ WebSocketImpl?: typeof WebSocket, reconnect?: boolean, log?: (...a: any[]) => void }} [options]
     */
    constructor(options = {}) {
      this.WebSocketImpl = options.WebSocketImpl || globalThis.WebSocket;
      if (!this.WebSocketImpl) throw new Error('No WebSocket implementation available');
      this.reconnect = options.reconnect !== false;
      this.log = options.log || (() => {});
      this.listeners = new Map();
      this.ws = null;
      this.url = null;
      this.intentionalClose = false;
      this.attempts = 0;
      this.queue = [];
      this.id = null;
      this.heartbeat = null;
      this.reconnectTimer = null;
    }

    on(event, fn) {
      if (!this.listeners.has(event)) this.listeners.set(event, new Set());
      this.listeners.get(event).add(fn);
      return () => this.listeners.get(event).delete(fn);
    }

    emit(event, payload) {
      for (const fn of this.listeners.get(event) || []) {
        try {
          fn(payload);
        } catch (err) {
          this.log('listener error for ' + event, err);
        }
      }
    }

    get open() {
      return !!this.ws && this.ws.readyState === 1;
    }

    /**
     * 连接信令服务。query: { r, role, name?, h?, g?, t? }（协议 3.1）。
     * query 也可以是一个返回它的函数：每次（重新）连接时重新求值，跨网络宿主用它按当前时间窗取凭据（附录 B.2）。
     */
    connect(url, query) {
      this.url = url;
      this.query = query;
      this.intentionalClose = false;
      this.openSocket();
      return this;
    }

    buildUrl() {
      const query = typeof this.query === 'function' ? this.query() : this.query;
      const params = new URLSearchParams();
      for (const [k, v] of Object.entries(Object.assign({ v: PROTOCOL }, query))) {
        if (v !== undefined && v !== null && v !== '') params.set(k, String(v));
      }
      return this.url + '?' + params.toString();
    }

    openSocket() {
      let ws;
      try {
        ws = new this.WebSocketImpl(this.buildUrl());
      } catch (err) {
        this.scheduleReconnect(err);
        return;
      }
      this.ws = ws;
      ws.onopen = () => {
        this.emit('open');
        for (const text of this.queue.splice(0)) this.sendRaw(text);
        this.startHeartbeat();
      };
      ws.onmessage = (ev) => {
        let msg;
        try {
          msg = JSON.parse(typeof ev.data === 'string' ? ev.data : String(ev.data));
        } catch {
          return; // 不是 JSON：忽略
        }
        if (!msg || typeof msg !== 'object' || typeof msg.type !== 'string') return;
        switch (msg.type) {
          case 'welcome':
            this.id = msg.id;
            // 只有真正进了房间才把重试计数清零。连接建立后被服务端拒绝（例如宿主位置已被占用，
            // close 4001）不算成功：那样每次重试都是「等 1.5 秒」，不会逐步拉长间隔。
            this.attempts = 0;
            this.emit('welcome', msg);
            break;
          case 'joined':
            this.emit('joined', msg.peer);
            break;
          case 'left':
            this.emit('left', msg.id);
            break;
          case 'pong':
            this.emit('pong', msg);
            break;
          case 'error':
            this.emit('server-error', msg);
            break;
          default:
            if (typeof msg.from === 'string') this.emit('message', msg);
            else this.emit('server-error', msg);
        }
      };
      ws.onerror = () => {
        /* 随后一定有 close 事件 */
      };
      ws.onclose = (ev) => {
        this.stopHeartbeat();
        this.id = null;
        this.emit('close', { code: ev.code, reason: ev.reason });
        if (!this.intentionalClose) this.scheduleReconnect(null, ev);
      };
    }

    // 断线重连：先等 1.5 秒（旧连接可能还没被服务端察觉），之后逐步放慢到 10 秒。
    scheduleReconnect(err, ev) {
      if (!this.reconnect) return;
      if (err) this.log('信令连接失败，稍后重试', err.message || err);
      else if (ev && ev.code !== 1000 && !isHostExists(ev)) this.log('信令断开（close ' + ev.code + '），稍后重连');
      const delay = this.attempts === 0 ? 1500 : Math.min(MAX_BACKOFF_MS, 1500 * 2 ** (this.attempts - 1));
      this.attempts += 1;
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = setTimeout(() => this.openSocket(), delay);
    }

    startHeartbeat() {
      this.stopHeartbeat();
      this.heartbeat = setInterval(() => this.sendRaw('{"type":"ping"}'), HEARTBEAT_MS);
    }

    stopHeartbeat() {
      clearInterval(this.heartbeat);
      this.heartbeat = null;
    }

    /** 发一条带 to 的点对点消息（服务端原样转发）。连接没建立时先缓存。 */
    send(obj) {
      const text = typeof obj === 'string' ? obj : JSON.stringify(obj);
      if (this.open) this.sendRaw(text);
      else this.queue.push(text);
    }

    sendRaw(text) {
      if (this.ws && this.ws.readyState === 1) this.ws.send(text);
    }

    /** 主动离开房间（服务端随后关闭连接），不再重连。 */
    close() {
      this.intentionalClose = true;
      clearTimeout(this.reconnectTimer);
      this.stopHeartbeat();
      if (this.ws && this.ws.readyState === 1) this.ws.send('{"type":"leave"}');
      if (this.ws && this.ws.readyState < 2) this.ws.close();
      this.ws = null;
    }
  }

  return { SignalClient, HEARTBEAT_MS };
});

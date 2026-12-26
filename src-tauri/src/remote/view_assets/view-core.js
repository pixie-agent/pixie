// 电脑连电脑的网页（public/view.html，「另一台电脑上的浏览器」这一侧）用到的、不碰浏览器接口的纯函数和状态机。
//
// 同一份代码给五处用：页面自己（public/view.js）、会话逻辑（src/shared/view-session.js）、宿主的 HTTP 服务
// （src/main/http-server.js）、信令站点的 Worker（cloudflare/view.js、cloudflare/worker.js）和单元测试。
//
// 这里放的东西：
//   · VIEW_FILES      页面由哪些文件组成、两处各按什么路径提供（宿主和 Worker 用同一张表）；
//   · 配对地址的解析  页面地址里的 r / k / g，或者操作者粘贴进来的一段配对地址；
//   · 配对页的判断    用电脑浏览器打开配对页时才多一个「在浏览器里打开」的按钮；
//   · 坐标换算        适应（留黑边）、拉伸铺满、放大之后，页面上的一个点对应电脑屏幕上的哪里；
//   · 键盘            浏览器的按键事件 → 协议的 key / text / modifier 消息（和手机端同一套约定）；
//   · 输入法          只把上屏的文字发出去；
//   · 冷却            被宿主用 pair-lockout / pair-locked 断开之后要等多久。
//
// 这个文件里的函数都不发消息：它们把「要发的消息」交给调用方给的 emit，发不发由会话的配对闸门决定
// （view-session.js 的 sendInput）。
(function (root, factory) {
  const inNode = typeof module === 'object' && module.exports;
  const deps = inNode ? [require('./protocol.js'), require('./keys.js')] : [root.P2PSProtocol, root.P2PSKeys];
  if (inNode) module.exports = factory(...deps);
  else root.P2PSViewCore = factory(...deps);
})(typeof self !== 'undefined' ? self : this, function (protocol, keys) {
  'use strict';

  const HOST_ID = 'h';
  const ROOM_RE = /^[a-z2-7]{16}$/;
  const TOKEN_RE = /^[A-Za-z0-9_-]{22}$/;
  const GUEST_RE = /^[a-z2-7]{16}$/;
  const SIGNAL_RE = /^wss?:\/\/\[?[^\]/?#]+\]?(?::\d{1,5})?\/signal$/;
  const VIEW_PATH = '/view';
  const PAIR_PATH = '/pair';
  const SIGNAL_PATH = '/signal';

  // ---- 页面的文件 ----
  // 两处（宿主自己的 HTTP 服务、信令站点的 Worker）都只按这张表提供页面，路径相同：
  //   宿主        http://<宿主的局域网地址>:<端口>/view            直接读仓库里的 file；
  //   信令站点    https://<信令站点>/view                          读 Worker 的静态资源 asset（cloudflare/dl/<asset>，
  //               scripts/view-assets.js 保证它和 file 逐字节相同）。
  // 表外的路径一律 404：不能列目录，也读不到仓库里的其它文件。
  // 页面的样式和脚本全在表里，没有内联的：响应头的内容安全策略只放行本站的脚本和样式。
  const VIEW_FILES = Object.freeze([
    Object.freeze({ path: VIEW_PATH, file: 'public/view.html', asset: 'view/index.html', type: 'text/html; charset=utf-8' }),
    Object.freeze({ path: '/view/view.css', file: 'public/view.css', asset: 'view/view.css', type: 'text/css; charset=utf-8' }),
    Object.freeze({ path: '/view/view.js', file: 'public/view.js', asset: 'view/view.js', type: 'text/javascript; charset=utf-8' }),
    Object.freeze({ path: '/view/view-core.js', file: 'src/shared/view-core.js', asset: 'view/view-core.js', type: 'text/javascript; charset=utf-8' }),
    Object.freeze({ path: '/view/view-session.js', file: 'src/shared/view-session.js', asset: 'view/view-session.js', type: 'text/javascript; charset=utf-8' }),
    // 页面依赖的共享模块：和宿主、调试页、单元测试用的是同一份源码。
    Object.freeze({ path: '/view/shared/keys.js', file: 'src/shared/keys.js', asset: 'view/shared/keys.js', type: 'text/javascript; charset=utf-8' }),
    Object.freeze({ path: '/view/shared/protocol.js', file: 'src/shared/protocol.js', asset: 'view/shared/protocol.js', type: 'text/javascript; charset=utf-8' }),
    Object.freeze({ path: '/view/shared/filex.js', file: 'src/shared/filex.js', asset: 'view/shared/filex.js', type: 'text/javascript; charset=utf-8' }),
    Object.freeze({ path: '/view/shared/crypto.js', file: 'src/shared/crypto.js', asset: 'view/shared/crypto.js', type: 'text/javascript; charset=utf-8' }),
    Object.freeze({ path: '/view/shared/srp.js', file: 'src/shared/srp.js', asset: 'view/shared/srp.js', type: 'text/javascript; charset=utf-8' }),
    Object.freeze({ path: '/view/shared/signal-client.js', file: 'src/shared/signal-client.js', asset: 'view/shared/signal-client.js', type: 'text/javascript; charset=utf-8' }),
    Object.freeze({ path: '/view/shared/core.js', file: 'signaling/core.js', asset: 'view/shared/core.js', type: 'text/javascript; charset=utf-8' }),
  ]);
  const VIEW_PATHS = Object.freeze(VIEW_FILES.map((entry) => entry.path));
  // Worker 静态资源单个文件的上限（和安装包一样）；页面连代码带样式自己定的上限。
  const MAX_VIEW_FILE_BYTES = 25 * 1024 * 1024;
  const MAX_VIEW_TOTAL_BYTES = 1024 * 1024;

  // 控制页面的内容安全策略：宿主和 Worker 用同一段（两处的响应头一样，单元测试比对）。
  // 页面没有内联的脚本，也没有内联的样式（样式都在 view.css 里，页面上改外观走的是元素的 style 属性对象），
  // 所以 script-src 和 style-src 都只放行本站，不加 'unsafe-inline'——即使页面某处把地址栏里的文字写进了元素，
  // 也变不成脚本或者样式。信令是本站的 WebSocket：局域网里的宿主是 http，页面跟着是 http，所以除了 wss: 还要 ws:。
  const VIEW_CSP = [
    "default-src 'none'",
    "script-src 'self'",
    "style-src 'self'",
    "connect-src 'self' ws: wss:",
    "img-src 'self' data:",
    "media-src 'self' blob:",
    "base-uri 'none'",
    "form-action 'none'",
    "frame-ancestors 'none'",
  ].join('; ');

  /** 按对外路径取表里的那一项（路径要逐字相同，不解码、不做任何规范化）。 */
  function viewFile(pathname) {
    return VIEW_FILES.find((entry) => entry.path === pathname) || null;
  }

  // ---- 配对地址 ----
  // 页面只连自己所在这个站点的信令（协议第 2 节第 1 条：信令地址由配对地址推导，路径固定是 /signal）。
  // 页面地址里或者粘贴进来的地址里都不接受「信令地址」这样的参数： 别人给的链接不能让这个页面去连别的站点。
  const wsOrigin = (pageOrigin) => String(pageOrigin).replace(/^http/, 'ws') + SIGNAL_PATH;

  const cleanOptional = (value) => {
    const text = String(value == null ? '' : value).trim();
    return text ? text : null;
  };

  /**
   * 从一组查询参数里取出连接要用的信息（r 房间、k 令牌、g 访客凭据）。
   * @returns {{ ok: true, room: string, token: string, guest: string } | { ok: false, reason: string, message: string }}
   */
  function readPairParams(get) {
    const room = String(get('r') || '').trim().toLowerCase();
    if (!room) return { ok: false, reason: 'no-room', message: '地址里没有房间 ID（r）' };
    if (!ROOM_RE.test(room)) return { ok: false, reason: 'bad-room', message: '房间 ID 应该是 16 个字符（小写字母 a–z 和数字 2–7）' };
    // v1 的 key（服务密钥）：带着它的地址连不了，也不把它发给任何地方。
    if (get('key') != null && !get('g')) return { ok: false, reason: 'legacy-key', message: '这是旧版电脑端的配对地址：请先把电脑端更新，再重新复制地址' };
    const tokenText = cleanOptional(get('k'));
    if (tokenText !== null && !TOKEN_RE.test(tokenText)) return { ok: false, reason: 'bad-token', message: '配对令牌格式不对（应该是 22 个字符）' };
    const guestText = cleanOptional(get('g'));
    if (guestText !== null && !GUEST_RE.test(guestText)) return { ok: false, reason: 'bad-guest', message: '访客凭据格式不对（应该是 16 个字符）' };
    return { ok: true, room, token: tokenText || '', guest: guestText || '' };
  }

  /**
   * 页面自己的地址（/view?r=…&k=… 或 /view?r=…&g=…）。
   * @param {string} search  location.search
   * @param {string} pageOrigin  location.origin
   */
  function parseViewSearch(search, pageOrigin) {
    const params = new URLSearchParams(String(search || ''));
    const read = readPairParams((name) => params.get(name));
    if (!read.ok) return read;
    return { ok: true, ...read, signalUrl: wsOrigin(pageOrigin) };
  }

  /**
   * 操作者粘贴进来的一段配对地址（配对页 /pair?… 或者信令地址 /signal?…）。
   * 和手机端一样在本地解析，不去请求这个地址；另外多一条要求：它必须就是本页面所在的这个站点
   * （协议主机和端口相同），否则告诉操作者去那个地址上打开 /view。
   * 中文输入法容易打出全角标点，先换成半角。
   */
  function parsePastedTarget(text, pageOrigin) {
    let body = String(text == null ? '' : text).trim().replace(/：/g, ':').replace(/？/g, '?').replace(/＆/g, '&');
    if (!body) return { ok: false, reason: 'empty', message: '请粘贴电脑窗口里的配对地址' };
    if (!/^[A-Za-z][A-Za-z0-9+.-]*:\/\//.test(body)) body = 'http://' + body; // 只写了主机和端口
    let url;
    try {
      url = new URL(body);
    } catch {
      return { ok: false, reason: 'bad-url', message: '这不像一个地址' };
    }
    if (!/^(https?|wss?):$/.test(url.protocol)) return { ok: false, reason: 'bad-scheme', message: '地址应该是 http、https、ws 或 wss 开头' };
    const page = new URL(pageOrigin);
    if (url.host !== page.host) return { ok: false, reason: 'other-site', message: '这个地址指向另一个站点。请在那个地址上把 /pair 换成 /view 打开' };
    const params = new URLSearchParams(url.search);
    const read = readPairParams((name) => params.get(name));
    if (!read.ok) return read;
    return { ok: true, ...read, signalUrl: wsOrigin(url.origin) };
  }

  // ---- 配对页：电脑还是手机 ----
  // 配对页（/pair?…）本身不执行脚本，所以只能看 User-Agent。手机（iPhone、Android 手机、Windows Phone）
  // 看到的页面和以前一样；电脑浏览器多一个「在浏览器里打开」。
  // 认不准的按电脑算：多一个按钮不影响手机 App 扫码。iPadOS 13 以后的 Safari 自报的是 Macintosh，这里认不出来，也按电脑算。
  // 没有 User-Agent 的（命令行工具、测试，或者浏览器把它去掉了）是 'unknown'：不给按钮——按钮的地址里带着令牌，
  // 只在对面肯定是个电脑浏览器时才放进页面。
  function pairPageDevice(userAgent) {
    const ua = String(userAgent == null ? '' : userAgent).trim();
    if (!ua) return 'unknown';
    if (/iPhone|iPod/i.test(ua)) return 'phone';
    if (/Android/i.test(ua)) return /Mobile/i.test(ua) ? 'phone' : 'desktop'; // 没有 Mobile 的 Android 是平板
    if (/Mobile|Windows Phone|IEMobile/i.test(ua)) return 'phone';
    if (/iPad/i.test(ua)) return 'phone';
    return 'desktop';
  }

  /**
   * 「在浏览器里打开」的地址：把配对地址里的连接信息带到 /view。
   * 只带房间和凭据（令牌 k，访客凭据 g），别的一律不带（电脑名 n 只是显示用的文字，不带进控制页面：
   * 配对完成之前页面不显示地址里写的电脑名，配对之后显示的是宿主在 paired 消息里报的、经过证明的那一个）。
   * 房间 ID 不对的地址不给按钮。
   * @returns {string|null} 相对地址；这个地址连不了时是 null
   */
  function viewLink(get) {
    const read = readPairParams(get);
    if (!read.ok) return null;
    const params = new URLSearchParams();
    params.set('r', read.room);
    if (read.token) params.set('k', read.token);
    if (read.guest) params.set('g', read.guest);
    return VIEW_PATH + '?' + params.toString();
  }

  /**
   * 这台设备在电脑的设备列表里叫什么（信令连接和 hello 里的 name）：「浏览器 · 操作系统」，例如「Chrome · Windows」。
   * 只看 User-Agent 里的浏览器和操作系统，认不出的写「浏览器」。最多 64 个字符，由协议的 cleanLabel 过滤。
   */
  function describeClient(userAgent) {
    const ua = String(userAgent == null ? '' : userAgent);
    const browser = /Edg(?:e|A|iOS)?\//.test(ua) ? 'Edge' : /OPR\/|Opera/.test(ua) ? 'Opera' : /Firefox\//.test(ua) ? 'Firefox' : /CriOS\//.test(ua) ? 'Chrome' : /Chrome\//.test(ua) ? 'Chrome' : /Safari\//.test(ua) ? 'Safari' : '';
    const os = /Windows/.test(ua) ? 'Windows' : /Android/.test(ua) ? 'Android' : /iPhone|iPad/.test(ua) ? 'iOS' : /Mac OS X|Macintosh/.test(ua) ? 'macOS' : /CrOS/.test(ua) ? 'ChromeOS' : /Linux/.test(ua) ? 'Linux' : '';
    const label = [browser || '浏览器', os].filter(Boolean).join(' · ');
    return protocol.cleanLabel(label, protocol.MAX_NAME_CHARS) || '浏览器';
  }

  // ---- 坐标 ----
  // 画面在页面上怎么摆（三种显示方式）：
  //   fit    适应：等比缩放到整个画面都在容器里，两边（或上下）留黑边；
  //   fill   拉伸铺满：画面的宽高各缩各的，铺满容器（画面会变形）；
  //   zoom   放大：在适应的基础上再放大 zoom 倍（≥ 1），容器只显示画面的一部分，cx / cy 是容器正对着画面里的哪个位置
  //          （0 到 1：0 是最左 / 最上，1 是最右 / 最下，0.5 是正中）。
  // 拉伸铺满时不放大（整个画面已经都在了）。
  const DEFAULT_VIEW = Object.freeze({ mode: 'fit', zoom: 1, cx: 0.5, cy: 0.5 });
  const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));

  /**
   * 画面（不含黑边）在页面上的矩形，CSS 像素。
   * @param {{left:number,top:number,width:number,height:number}} box 容器的矩形
   * @param {{width:number,height:number}} video 画面的像素尺寸（video.videoWidth / videoHeight）
   * @param {{mode?:string,zoom?:number,cx?:number,cy?:number}} [view]
   */
  function contentRect(box, video, view) {
    const v = view || DEFAULT_VIEW;
    const vw = Math.max(1, Number(video && video.width) || 16);
    const vh = Math.max(1, Number(video && video.height) || 9);
    const bw = Math.max(0, Number(box.width) || 0);
    const bh = Math.max(0, Number(box.height) || 0);
    const fill = v.mode === 'fill';
    const zoom = !fill && Number.isFinite(v.zoom) ? Math.max(1, v.zoom) : 1;
    const scale = fill ? null : Math.min(bw / vw, bh / vh) * zoom;
    const width = fill ? bw : vw * scale;
    const height = fill ? bh : vh * scale;
    // 画面比容器小（或一样大）：居中，cx / cy 不起作用；比容器大：容器的中心对准画面的 cx / cy 处，并且不让容器露出画面之外。
    const place = (size, boxSize, center) => {
      if (size <= boxSize) return (boxSize - size) / 2;
      const half = boxSize / 2;
      const c = clamp(Number.isFinite(center) ? center : 0.5, half / size, 1 - half / size);
      return half - c * size;
    };
    return { left: box.left + place(width, bw, v.cx), top: box.top + place(height, bh, v.cy), width, height };
  }

  /**
   * 页面上的一个点 → 相对当前显示器完整画面的归一化坐标（协议第 10 节）。
   * inside 为 false 表示这个点落在黑边里（或者在画面容器之外）：不产生任何输入。
   * 矩形右、下边界上的点算在外面：最右一列像素的中心在矩形右边界往左半个像素。
   */
  function toNormalized(clientX, clientY, rect) {
    const x = (clientX - rect.left) / rect.width;
    const y = (clientY - rect.top) / rect.height;
    return { x, y, inside: x >= 0 && x < 1 && y >= 0 && y < 1 };
  }

  /**
   * 页面上的像素位移 → 宿主屏幕的点（协议第 10 节：滚轮、move-rel 的单位是点）。
   * display 是宿主报的当前显示器（width / height 是点数）；还不知道时按画面一个像素就是一个点算。
   */
  function pixelsToPoints(dxPx, dyPx, rect, display) {
    const pointsW = display && Number.isFinite(display.width) && display.width > 0 ? display.width : rect.width;
    const pointsH = display && Number.isFinite(display.height) && display.height > 0 ? display.height : rect.height;
    return { dx: (dxPx * pointsW) / rect.width, dy: (dyPx * pointsH) / rect.height };
  }

  // 滚轮事件里的位移换算成 CSS 像素。行模式和页模式的值浏览器之间差别很大，按常用的行高估：
  // 一行按 20 像素、一页按画面容器的高度算。
  const LINE_PX = 20;
  function wheelPixels(event, rect) {
    const unit = event.deltaMode === 1 ? LINE_PX : event.deltaMode === 2 ? Math.max(1, rect.height) : 1;
    return { dx: (Number(event.deltaX) || 0) * unit, dy: (Number(event.deltaY) || 0) * unit };
  }
  /**
   * 滚轮事件 → wheel 消息的 dx / dy（点）。
   * 协议第 12 节：dy 是「内容」的位移，向下为正；浏览器里往下滚（deltaY > 0）是内容向上走，所以符号反过来。
   * 横向（deltaX）是内容向右走为正，符号不变。
   */
  function wheelDelta(event, rect, display) {
    const px = wheelPixels(event, rect);
    const points = pixelsToPoints(px.dx, px.dy, rect, display);
    return { dx: points.dx, dy: -points.dy };
  }

  // ---- 文字 ----
  /** 一段文字按协议 7.8 过滤后，切成每条不超过 512 个码点的若干条（空的不发）。 */
  function textChunks(text) {
    const chars = Array.from(protocol.cleanText(String(text == null ? '' : text)));
    const out = [];
    for (let i = 0; i < chars.length; i += protocol.MAX_TEXT_CODEPOINTS) out.push(chars.slice(i, i + protocol.MAX_TEXT_CODEPOINTS).join(''));
    return out;
  }

  // ---- 键盘 ----
  // 浏览器的 KeyboardEvent.code（物理键位，US 布局的命名）→ 协议第 11 节的按键名。
  // 用 code 而不是 key：组合键（Ctrl+C、⌘Q、Ctrl+Shift+3）按的是物理位置，操作者的键盘是什么布局、开没开输入法都不影响。
  // 字母例外，见 keyNameFor。
  const KEY_BY_CODE = {
    Space: 'space', Enter: 'enter', NumpadEnter: 'enter', Tab: 'tab', Backspace: 'backspace', Delete: 'delete', Escape: 'escape', CapsLock: 'capslock', Insert: 'insert',
    ArrowLeft: 'left', ArrowUp: 'up', ArrowDown: 'down', ArrowRight: 'right', Home: 'home', End: 'end', PageUp: 'pageup', PageDown: 'pagedown',
    Backquote: 'backquote', Minus: 'minus', Equal: 'equal', BracketLeft: 'bracketleft', BracketRight: 'bracketright', Backslash: 'backslash',
    Semicolon: 'semicolon', Quote: 'quote', Comma: 'comma', Period: 'period', Slash: 'slash',
  };
  for (let i = 0; i < 26; i++) KEY_BY_CODE[`Key${String.fromCharCode(65 + i)}`] = String.fromCharCode(97 + i);
  for (let i = 0; i < 10; i++) KEY_BY_CODE[`Digit${i}`] = String(i);
  for (let i = 1; i <= 12; i++) KEY_BY_CODE[`F${i}`] = `f${i}`;
  // 修饰键：操作者键盘上的 Ctrl / Alt / Shift / ⌘（Windows 的 Win）就是协议的 ctrl / alt / shift / meta。
  const MOD_BY_CODE = { ShiftLeft: 'shift', ShiftRight: 'shift', ControlLeft: 'ctrl', ControlRight: 'ctrl', AltLeft: 'alt', AltRight: 'alt', MetaLeft: 'meta', MetaRight: 'meta' };
  // 这些键连同行按下的修饰键一起看。Alt 在 Mac 上叫 Option，在 Windows 上有时叫 Menu。
  const MOD_FLAGS = [
    ['shift', 'shiftKey'],
    ['ctrl', 'ctrlKey'],
    ['alt', 'altKey'],
    ['meta', 'metaKey'],
  ];
  // 表里没有的键位：提示用（不是错，只是协议发不了）。
  const UNMAPPED_CODES = /Numpad(Add|Subtract|Multiply|Divide|Decimal|Comma)|ContextMenu|OSLeft|OSRight|PrintScreen|ScrollLock|Pause|NumLock|Fn|FnLock|Audio.*|Volume.*|Media.*|Launch.*|Browser.*|Power|Sleep|Wake/;

  /** 按键事件上按着的修饰键，按协议的固定顺序（去重）。没按的是空数组。 */
  function modsOf(ev) {
    return MOD_FLAGS.filter(([, flag]) => ev && ev[flag]).map(([mod]) => mod);
  }

  /**
   * 一个按键事件对应的协议按键名；不是表里的键返回空串。
   *
   * 字母：平时按布局打出来的那个字母算（AZERTY 这类布局上标着 Z 的键在 US 布局的 W 的位置）；
   * 布局给出的不是单个英文字母（俄文、阿拉伯文等布局，或者 AltGr 组合出来的符号）时按物理位置算。
   * 其它键都按物理位置算：数字键和符号键在 Shift 下的 key 是另一个符号（Shift+1 是「!」），组合键要的是键位。
   */
  function keyNameFor(code, key) {
    if (/^Key[A-Z]$/.test(code)) {
      const letter = typeof key === 'string' && key.length === 1 ? key.toLowerCase() : '';
      return /^[a-z]$/.test(letter) ? letter : code.slice(3).toLowerCase();
    }
    return KEY_BY_CODE[code] || '';
  }

  /** 一个字符「是哪个键按出来的」（US 布局）：小写字母、数字；大写字母要 Shift。其它的认不出。 */
  function strokeFor(char) {
    if (/^[a-z]$/.test(char)) return { key: char, shift: false };
    if (/^[A-Z]$/.test(char)) return { key: char.toLowerCase(), shift: true };
    if (/^[0-9]$/.test(char)) return { key: char, shift: false };
    return null;
  }

  // ---- 按键条上的按钮 ----
  // public/view.js 按这两张表生成按键条第二行里的 F1–F12 和第三行（字母、数字、符号、空格）：[协议的键名, 按钮上的字]。
  // 表放在这里（不碰浏览器接口），单元测试核对每个键名协议都认得、条数对得上；端到端逐个按钮点一遍，核对电脑收到的就是那一个键。
  // 2026-12-26 之前这些按钮点了没有反应：它们都被挂到了第一行的容器上，回调拿到的「键名」是容器元素而不是键名
  // （独立复查查出来的）。
  const FN_BAR = Object.freeze(Array.from({ length: 12 }, (_, i) => Object.freeze({ name: `f${i + 1}`, label: `F${i + 1}` })));
  const CHAR_BAR = Object.freeze(
    [...'abcdefghijklmnopqrstuvwxyz0123456789']
      .map((ch) => Object.freeze({ name: ch, label: ch }))
      .concat(
        [['space', 'Space'], ['backquote', '`'], ['minus', '-'], ['equal', '='], ['bracketleft', '['], ['bracketright', ']'], ['backslash', '\\'], ['semicolon', ';'], ['quote', "'"], ['comma', ','], ['period', '.'], ['slash', '/']].map(
          ([name, label]) => Object.freeze({ name, label }),
        ),
      ),
  );

  const orderedMods = (set) => protocol.MODS.filter((m) => set.has(m));
  const unionMods = (...lists) => orderedMods(new Set(lists.flat().filter((m) => protocol.MODS.includes(m))));

  /**
   * 键盘逻辑（和手机端的 KeyboardController / ModifierLatches 同一套约定，协议 7.9）：
   *   · 工具条上点一下修饰键 = 只作用于下一个按键或点击（随事件的 mods 发出，用完就没了）；
   *     快速点两下 = 一直保持（发 modifier 消息），再点一下取消；
   *   · 物理键盘上的修饰键按下 / 松开原样变成 modifier 消息；按着的普通键记下按下时的修饰键，抬起时用同一组；
   *   · 发纯文字之前先结束工具条上的粘滞修饰键。
   *
   * emit(msg) 返回 false 表示这条消息没有发出去（没配对、只看、电脑暂停了控制……）。
   * 没发出去的「按下」不记：之后对应的「抬起」也就不会发（电脑上不会留下按住不放的键）。
   */
  class KeyLogic {
    constructor(emit, now) {
      this.emit = emit;
      this.now = now || Date.now;
      this.latched = new Set();
      this.locked = new Set();
      this.latchedAt = new Map();
      this.physical = new Set();
      this.held = new Map(); // 按键名 → 按下时的 mods
    }

    /** 现在生效的全部修饰键（工具条上的 + 物理键盘按着的），按协议的固定顺序。 */
    active() {
      return orderedMods(new Set([...this.latched, ...this.locked, ...this.physical]));
    }
    get idle() {
      return this.latched.size === 0 && this.locked.size === 0 && this.physical.size === 0 && this.held.size === 0;
    }

    /** 工具条上的修饰键点了一下。返回 'lock'（现在开始保持）、'unlock'（取消保持）、'latch'、'off'、null（没变化）。 */
    tapModifier(mod) {
      if (!protocol.MODS.includes(mod)) return null;
      if (this.locked.has(mod)) {
        this.locked.delete(mod);
        this.emit({ type: 'modifier', mod, down: false });
        return 'unlock';
      }
      if (this.latched.has(mod)) {
        const since = this.latchedAt.get(mod);
        this.latched.delete(mod);
        this.latchedAt.delete(mod);
        if (since !== undefined && this.now() - since <= LOCK_DOUBLE_TAP_MS) {
          if (!this.emit({ type: 'modifier', mod, down: true })) return 'off';
          this.locked.add(mod);
          return 'lock';
        }
        return 'off';
      }
      this.latched.add(mod);
      this.latchedAt.set(mod, this.now());
      return 'latch';
    }

    consumeLatches() {
      this.latched.clear();
      this.latchedAt.clear();
    }

    /** 按一下键（按下再松开），extraMods 用来组成预设的快捷键。工具条上粘滞的修饰键一并带上并用掉。 */
    tapKey(name, extraMods) {
      if (!keys.isKeyName(name)) return false;
      const mods = unionMods(this.active(), extraMods || []);
      const down = this.emit({ type: 'key', key: name, down: true, mods });
      this.emit({ type: 'key', key: name, down: false, mods });
      this.consumeLatches();
      return down;
    }

    physicalModifierDown(mod) {
      if (this.physical.has(mod)) return false;
      if (!this.emit({ type: 'modifier', mod, down: true })) return false;
      this.physical.add(mod);
      return true;
    }
    physicalModifierUp(mod) {
      if (!this.physical.delete(mod)) return false;
      return this.emit({ type: 'modifier', mod, down: false });
    }

    /** 物理键盘上按下一个普通的键。系统自己的重复事件（repeat）不调用这里：宿主在按住期间自己重复。 */
    physicalKeyDown(name, mods) {
      if (!keys.isKeyName(name) || this.held.has(name)) return false;
      const all = unionMods(mods || [], this.active());
      if (!this.emit({ type: 'key', key: name, down: true, mods: all })) return false;
      this.held.set(name, all);
      this.consumeLatches();
      return true;
    }
    physicalKeyUp(name) {
      const mods = this.held.get(name);
      if (mods === undefined) return false; // 没有对应按下的抬起事件丢掉：按下 / 抬起一定成对
      this.held.delete(name);
      return this.emit({ type: 'key', key: name, down: false, mods });
    }
    get heldKeys() {
      return [...this.held.keys()];
    }

    /** 结束工具条上的粘滞修饰键：只作用于下一个的那些直接丢掉，保持着的发消息松开。 */
    endSticky() {
      this.consumeLatches();
      const locked = [...this.locked];
      this.locked.clear();
      for (const mod of locked) this.emit({ type: 'modifier', mod, down: false });
    }

    /**
     * 一段已经定稿的文字（输入法上屏的、或者直接打出来的）。先按宿主的规则过滤（7.8），超过一条的上限就分成几条。
     * @returns {boolean} 至少有一条发出去了
     */
    text(text) {
      const chunks = textChunks(text);
      let sent = false;
      for (const chunk of chunks) sent = this.emit({ type: 'text', text: chunk }) || sent;
      return sent;
    }

    /**
     * 输入法上屏的文字。和 text() 只差一处：工具条上粘滞着 Ctrl / Alt / ⌘、上屏的恰好是「一个字符加可选的空白」时，
     * 说明操作者想按的是快捷键（点一下 Ctrl 再打出「c」），改发组合键。
     */
    onText(text) {
      const clean = protocol.cleanText(String(text == null ? '' : text));
      if (!clean) return false;
      const combo = [...this.latched].filter((m) => m !== 'shift');
      if (combo.length > 0 && looksLikeSingleKey(clean)) {
        const stroke = strokeFor(Array.from(clean)[0]);
        if (stroke && stroke.key !== 'space') {
          const mods = unionMods(this.active(), stroke.shift ? ['shift'] : []);
          let ok = this.emit({ type: 'key', key: stroke.key, down: true, mods });
          ok = this.emit({ type: 'key', key: stroke.key, down: false, mods }) || ok;
          this.consumeLatches();
          const rest = Array.from(clean).slice(1).join('');
          if (rest) {
            this.endSticky();
            ok = this.text(rest) || ok;
          }
          return ok;
        }
      }
      this.endSticky();
      return this.text(clean);
    }

    /** 松开这台设备按住的一切：先忘掉本地记的，再发一条 release（宁可多发，也不能让电脑卡键）。 */
    releaseAll() {
      this.reset();
      return this.emit({ type: 'release' });
    }
    /** 连接断了之类：只清空本地状态，不发任何消息。 */
    reset() {
      this.latched.clear();
      this.locked.clear();
      this.latchedAt.clear();
      this.physical.clear();
      this.held.clear();
    }
  }
  const LOCK_DOUBLE_TAP_MS = 350;
  const looksLikeSingleKey = (text) => {
    const chars = Array.from(text);
    return chars.length >= 1 && chars.slice(1).every((c) => /\s/.test(c));
  };

  // ---- 输入法 ----
  // 组字期间（输入法还没上屏的拼音、候选）什么都不发；compositionend 带来的 data 是最终上屏的文字，发一条 text。
  // 各家浏览器在「上屏的那一下」前后补发的事件不一样，这里都按「以 composition 事件为准」处理：
  //   · 组字期间的 keydown 一律不发（isComposing，或者 keyCode 是 229 / key 是 "Process"：输入法接手了的键都这样）；
  //   · 有的浏览器（Chrome）在 compositionend 之后还会给「确认上屏的那一下回车」补发一个 isComposing 为 false 的 keydown，
  //     上屏之后很短的时间里跟着来的 Enter / 空格 / Tab 当作那一下，不发（COMMIT_SWALLOW_MS）；
  //   · 上屏前后那一条不带组字标记的 input 事件也不再发一遍（调用方用 takeCommittedInput 交接）。
  const COMMIT_SWALLOW_MS = 80;
  const COMMIT_KEYS = new Set(['Enter', ' ', 'Tab']);
  class ImeComposer {
    constructor(now) {
      this.now = now || Date.now;
      this.composing = false;
      this.committedAt = -Infinity;
      this.committed = 0; // 上屏过几次（界面提示和测试用）
    }
    start() {
      this.composing = true;
    }
    update() {
      /* 组字中的内容不发 */
    }
    /** 上屏。返回最终上屏的文字（取消组字时是空串，调用方就不用发）。 */
    end(data) {
      this.composing = false;
      this.committedAt = this.now();
      const text = protocol.cleanText(String(data == null ? '' : data));
      if (text) this.committed += 1;
      return text;
    }
    /** 一个 keydown 要不要让路给输入法（让路的既不发，也不拦浏览器默认行为）。 */
    isComposingKey(ev) {
      if (this.composing) return true;
      if (!ev) return false;
      if (ev.isComposing || ev.keyCode === 229 || ev.key === 'Process') return true;
      // 刚上屏就跟着来的确认键：算上屏那一下的。
      return this.now() - this.committedAt <= COMMIT_SWALLOW_MS && COMMIT_KEYS.has(ev.key);
    }
  }

  // ---- 冷却 ----
  // 被宿主拒绝配对之后的等待（协议第 6 节「手机的规则」）。和手机端的 PairLockoutGate 相同：
  //   · pair-lockout（这一条连接上失败了 5 次）：两种配对方式都至少等 30 秒；
  //   · pair-locked（宿主暂停接受配对码）：只挡配对码，令牌不受影响；每次暂停最短 5 分钟，
  //     1 小时内每再暂停一次就加倍（5、10、20、40、60 分钟）。
  // 冷却按「信令地址 + 房间」记。冷却存在页面内存里，截止时刻（墙钟）另由页面存进浏览器的本地存储：
  // 刷新页面、关掉再开都接着等（restore 的理由和手机端「冷却要跨进程生效」一样）。
  const LOCKOUT_MS = 30000;
  const LOCKED_STEPS_MS = [300000, 600000, 1200000, 2400000, 3600000];
  const REPEAT_WINDOW_MS = 3600000;
  const MAX_COOLDOWN_MS = 3600000;
  const PAIR_METHODS = ['code', 'token'];
  class CooldownGate {
    constructor(now) {
      this.now = now || Date.now;
      this.hosts = new Map();
    }
    entry(key) {
      let e = this.hosts.get(key);
      if (!e) {
        e = { lockoutUntil: 0, codeUntil: 0, codeLockedAt: -Infinity, codeStep: -1 };
        this.hosts.set(key, e);
      }
      return e;
    }
    /** 宿主用 bye pair-lockout 断开了连接。 */
    lockout(key) {
      this.entry(key).lockoutUntil = this.now() + LOCKOUT_MS;
    }
    /** 宿主用 bye pair-locked 暂停了配对码。 */
    lockCode(key) {
      const t = this.now();
      const e = this.entry(key);
      const step = t - e.codeLockedAt > REPEAT_WINDOW_MS ? 0 : e.codeStep + 1;
      e.codeStep = clamp(step, 0, LOCKED_STEPS_MS.length - 1);
      e.codeLockedAt = t;
      e.codeUntil = t + LOCKED_STEPS_MS[e.codeStep];
    }
    /** 用 method 再连这台电脑还要等多久（毫秒）；不受冷却影响时是 0。 */
    remainingMs(key, method) {
      const e = this.hosts.get(key);
      if (!e) return 0;
      const t = this.now();
      const lockout = e.lockoutUntil - t;
      const code = method === 'code' || method === undefined ? e.codeUntil - t : 0;
      return Math.max(0, lockout, code);
    }
    /** 配对成功了：这条连接上的失败次数在宿主那边已经不重要了。 */
    clearLockout(key) {
      const e = this.hosts.get(key);
      if (e) e.lockoutUntil = 0;
    }
    /** 丢掉已经过期的记录。 */
    prune() {
      const t = this.now();
      for (const [key, e] of this.hosts) if (e.lockoutUntil <= t && e.codeUntil <= t) this.hosts.delete(key);
    }
    /** 还在生效的冷却，截止时刻换成墙钟（now() 可能是别的时钟），用来存盘。 */
    snapshot(offsetMs) {
      this.prune();
      const out = {};
      for (const [key, e] of this.hosts) out[key] = { lockoutUntil: e.lockoutUntil > 0 ? e.lockoutUntil + offsetMs : 0, codeUntil: e.codeUntil + offsetMs, codeLockedAt: Number.isFinite(e.codeLockedAt) ? e.codeLockedAt + offsetMs : 0, codeStep: e.codeStep };
      return out;
    }
    /** 把存盘的冷却放回来，剩下的时间接着算；剩下的时间比协议里最长的冷却还多的记录不可信，不恢复。 */
    restore(records, wallNow) {
      if (!records || typeof records !== 'object') return;
      const t = this.now();
      for (const [key, r] of Object.entries(records)) {
        if (!r || typeof r !== 'object') continue;
        const left = (deadline) => (deadline > 0 ? deadline - wallNow : 0);
        const lockoutLeft = left(r.lockoutUntil);
        const codeLeft = left(r.codeUntil);
        if (lockoutLeft > MAX_COOLDOWN_MS || codeLeft > MAX_COOLDOWN_MS) continue;
        if (lockoutLeft <= 0 && codeLeft <= 0) continue;
        const e = this.entry(key);
        if (lockoutLeft > 0) e.lockoutUntil = Math.max(e.lockoutUntil, t + lockoutLeft);
        if (codeLeft > 0) {
          e.codeUntil = Math.max(e.codeUntil, t + codeLeft);
          e.codeStep = Math.max(e.codeStep, Number.isInteger(r.codeStep) ? r.codeStep : -1);
          if (r.codeLockedAt > 0) e.codeLockedAt = Math.max(e.codeLockedAt, t - Math.max(0, wallNow - r.codeLockedAt));
        }
      }
    }
    get size() {
      this.prune();
      return this.hosts.size;
    }
  }

  // ---- 防回声：这台电脑在控制它自己 ----
  // 场景（2026-12-26 独立复查的中 3）：在运行宿主的这台电脑的浏览器里打开自己的配对地址，页面和自己的电脑配对并拿到控制权。
  // 页面发出一个点按，电脑把它注入到屏幕上；页面正盖在那个位置上时（全屏时就是），注入的事件落回页面，页面把它当成新的本地输入再发一次，
  // 如此往复。注入的事件在浏览器看来就是真实的用户事件，页面只能靠「和自己刚发出去的那条一模一样，而且是跟着自己发出来的来的」认出它。
  //
  // 做法（纯逻辑，不碰浏览器接口；页面在 public/view.js 里调用）。鼠标按下、打出的文字、按键、修饰键、滚轮各有一条状态机：
  //   1. 页面每发出一条会被注入的输入，记下它的样子和时间（sent；输入法一次上屏几个字的，每个字各记一条）。
  //   2. 页面收到一个事件（receive）：和最近发过的某一条一样（鼠标：同一个键、位置差不超过 ECHO_POS_PX；文字：同一个字；按键、修饰键：同一个键；
  //      滚轮：同一个方向），而且是在那一条发出之后 ECHO_LOCK_MS 之内来的，算一次「跟得上」。
  //      连着 ECHO_TRIGGER 次（滚轮 ECHO_WHEEL_TRIGGER 次）跟得上，就把这一个扣住先不发。
  //      人手在同一个位置点、连着打同一个字，最快 10 次一秒（间隔 100 毫秒以上），也会到这个数——所以到这里只是「可疑」，不是结论。
  //   3. 扣住之后看还有没有事件来。回声只跟在页面自己的发送后面：不发就没有。人手还会继续：
  //        · 鼠标按下、按键、修饰键：一条注入只会有一个回声，所以扣着的时候又来一个就是人做的；
  //        · 文字、滚轮：一条发送可能带回不止一个事件（一次上屏的几个字、密的一串滚动），扣着之后 ECHO_ECHO_MS 之内来的接着扣，
  //          过了这么久还有事件来才是人；滚轮扣着的到 ECHO_WHEEL_HUMAN_EVENTS 个也按人算。
  //        认出是人：扣着的按顺序发出去，接着照常发，这一串里不再扣（停手 ECHO_IDLE_MS 之后才算新的一串）。
  //        按住不放时系统自己的重复事件（repeat）不经过这里（页面直接转发），从来不扣。
  //      扣着之后上一条发出 ECHO_QUIET_MS 以来没有新的事件：停下来的是人还是回声还分不清，把扣着的发出去。这一次发送同时是一次探测。
  //   4. 探测：发出去之后 ECHO_ECHO_MS 之内跟着来一个一样的，算一次确认（人刚停手又恰好在这个窗口里做一个一模一样的动作，偶尔会有；
  //      所以确认过之后那一个扣着再等一阵才发：等的长短交替（ECHO_PROBE_MS），照着固定节奏点的人至多对上一次），并把它扣住回到第 3 步；
  //      隔了这么久没有、或者来的不是同一个，
  //      就认作是人：清零，照常发。连着 ECHO_STRIKES 次确认，就是这台电脑在控制它自己：调用 onEcho(info)，之后 receive 一律返回 'drop'。
  //      页面在 onEcho 里停止发送输入、切到只看；恢复要人点一下（页面上调 reset）。
  // 认不出的情况（文档里如实写着）：回声在 ECHO_LOCK_MS 之后才到（电脑很慢）时不算「跟得上」，认不出来；按着拖动时注入回来的移动
  // 不经过这里（页面只在按着时发移动，松开就停，跟着人的按住走）；带着修饰键打出的字、快捷键里的字母，发出去的和回来的样子对不上时认不出。
  const ECHO = Object.freeze({
    LOCK_MS: 120, // 「跟得上」：那一条发出之后这么多毫秒之内来
    TRIGGER: 3, // 鼠标按下、文字、按键、修饰键：连着几次跟得上就扣住
    WHEEL_TRIGGER: 8, // 滚轮：连着几次跟得上就扣住
    QUIET_MS: 130, // 第一次探测之前：上一条发出之后这么多毫秒没有新的事件才发
    PROBE_MS: [600, 350], // 确认过一次之后那一个扣着等多久才发（下一次探测）：长短交替，先短后长——照着固定节奏点的人两次对不上
    ECHO_MS: 120, // 探测之后这么多毫秒之内跟来一个一样的算一次确认；文字、滚轮扣着的时候这段时间里来的接着扣
    STRIKES: 3, // 连着几次确认才算
    IDLE_MS: 500, // 停手这么久算新的一串
    POS_PX: 3, // 鼠标：位置差不超过这么多 CSS 像素
    RECENT: 8, // 每条状态机记着最近发出的几条（一次上屏的字多、或者几条都在路上时也认得出）
    WHEEL_HUMAN_EVENTS: 4, // 滚轮：扣着的到这么多就是人（一条注入只有一个回声）
  });
  const ECHO_MULTI = new Set(['text', 'wheel']); // 一条发送可能带回不止一个事件的
  const sameEcho = (kind, a, b) => {
    if (!a || !b) return false;
    if (kind === 'button') return a.button === b.button && Math.abs(a.x - b.x) <= ECHO.POS_PX && Math.abs(a.y - b.y) <= ECHO.POS_PX;
    if (kind === 'wheel') return (!!a.dx || !!a.dy) && Math.sign(a.dx) === Math.sign(b.dx) && Math.sign(a.dy) === Math.sign(b.dy);
    return a === b;
  };

  /**
   * @param {{ now?: Function, setTimer?: Function, clearTimer?: Function, onEcho?: Function }} options
   *   onEcho(info) 在认定「这台电脑在控制它自己」时调用：info = { kind, events, sends, strikes, held, at }
   *   （kind：哪一条状态机；events：这一条上收到过几个事件；sends：发出去过几条；held：认定那一刻还扣着几个）。
   */
  class EchoGuard {
    constructor(options = {}) {
      this.now = options.now || Date.now;
      this.setTimer = options.setTimer || ((fn, ms) => setTimeout(fn, ms));
      this.clearTimer = options.clearTimer || ((id) => clearTimeout(id));
      this.onEcho = options.onEcho || (() => {});
      this.channels = new Map();
      this.locked = false;
      this.locks = 0; // 认定过几次（人点「恢复」之后重新认）
      this.info = null; // 最近一次认定的说明
      this.maxDelay = 0; // 扣着的事件从收到到发出去，最长等了多久（看人手有没有被拖慢）
    }
    tracker(kind) {
      let tr = this.channels.get(kind);
      if (!tr) {
        tr = {
          kind, multi: ECHO_MULTI.has(kind), state: 'normal', recent: [], matched: 0, strikes: 0, queue: [], timer: null,
          human: false, lastEventAt: -Infinity, lastSendAt: -Infinity, probeAt: 0, sends: 0, events: 0, maxDelay: 0,
        };
        this.channels.set(kind, tr);
      }
      return tr;
    }
    disarm(tr) {
      if (tr.timer !== null) {
        this.clearTimer(tr.timer);
        tr.timer = null;
      }
    }
    /** 扣着的都不发了（闸门关上了：只看、断开、电脑暂停了控制）。 */
    clearHolds() {
      for (const tr of this.channels.values()) {
        this.disarm(tr);
        tr.queue = [];
        tr.state = 'normal';
      }
    }
    /** 人点过「恢复」：重新开始认。 */
    reset() {
      this.clearHolds();
      this.channels.clear();
      this.locked = false;
    }
    /** 页面真的发出了一条会被注入的输入（kind：button / text / key / mod / wheel；sig 和 receive 里的同一种写法）。 */
    sent(kind, sig) {
      const tr = this.tracker(kind);
      const at = this.now();
      tr.recent.push({ sig, at });
      if (tr.recent.length > ECHO.RECENT) tr.recent.shift();
      tr.lastSendAt = at;
      tr.sends += 1;
    }
    /** 最近发过的里头有一条一样、发出去之后 window 之内、发的时间不早于 since。 */
    matchRecent(tr, sig, t, window, since) {
      return tr.recent.some((r) => r.at >= since && t - r.at <= window && sameEcho(tr.kind, sig, r.sig));
    }
    drain(tr, t) {
      const items = tr.queue.splice(0);
      for (const item of items) {
        tr.maxDelay = Math.max(tr.maxDelay, t - item.at);
        this.maxDelay = Math.max(this.maxDelay, tr.maxDelay);
        item.payload(item.released);
      }
      return items.length;
    }
    arm(tr, at) {
      this.disarm(tr);
      tr.timer = this.setTimer(() => {
        tr.timer = null;
        if (tr.state !== 'hold' || this.locked) return;
        const t = this.now();
        this.drain(tr, t); // 放行，同时也是一次探测
        tr.probeAt = t;
        tr.state = 'probe';
      }, Math.max(0, at - this.now()));
    }
    lock(tr, t) {
      this.locked = true;
      this.locks += 1;
      this.info = { kind: tr.kind, events: tr.events, sends: tr.sends, strikes: tr.strikes, held: tr.queue.length + 1, at: t };
      for (const other of this.channels.values()) {
        this.disarm(other);
        other.queue = [];
        other.state = 'normal';
      }
      try {
        this.onEcho(Object.assign({}, this.info));
      } catch {
        /* 页面的回调出错不影响这里的状态 */
      }
      return 'drop';
    }
    /** 共用的开头：已经认定了、或者这一串已经认出是人。返回 true 表示照常发。 */
    plain(tr, t) {
      if (this.locked) return true;
      if (tr.human && t - tr.lastEventAt > ECHO.IDLE_MS) tr.human = false;
      tr.lastEventAt = t;
      tr.events += 1;
      return tr.human;
    }
    /** 扣着的时候来了一个不像回声的事件：是人。扣着的按顺序发出去，这一个也发。 */
    humanExit(tr, t, payload) {
      this.drain(tr, t);
      this.disarm(tr);
      tr.state = 'normal';
      tr.strikes = 0;
      tr.matched = 0;
      tr.human = true;
      payload(false);
      return 'send';
    }
    /** 探测之后来的事件：跟着来一个一样的算一次确认。返回 'hold' / 'drop'，null 表示不是回声，按平常的处理。 */
    probe(tr, sig, payload, t) {
      if (tr.state !== 'probe') return null;
      if (!this.matchRecent(tr, sig, t, ECHO.ECHO_MS, tr.probeAt)) {
        tr.state = 'normal';
        tr.strikes = 0;
        return null;
      }
      tr.strikes += 1;
      if (tr.strikes >= ECHO.STRIKES) return this.lock(tr, t);
      tr.state = 'hold';
      tr.queue.push({ sig, payload, at: t, released: false });
      // 确认过的那一个扣着等下一次探测；长短交替，人手照着一个节奏点，至多对上一次
      this.arm(tr, tr.lastSendAt + ECHO.PROBE_MS[tr.strikes % ECHO.PROBE_MS.length]);
      return 'hold';
    }
    hold(tr, sig, payload, t, wait) {
      tr.state = 'hold';
      tr.queue.push({ sig, payload, at: t, released: false });
      this.arm(tr, tr.lastSendAt + wait);
      return 'hold';
    }
    /**
     * 页面收到一个离散的事件（鼠标按下、打出一个字、按下一个键或修饰键）。payload(released) 把它发出去：
     * released 为 true 表示它对应的「松开」已经到了，按下和松开要一起发。
     * @returns {'send'|'hold'|'drop'} 'send'：已经替页面调用了 payload；'hold'：先扣着，稍后由这里决定发不发；'drop'：丢弃。
     */
    receive(kind, sig, payload) {
      if (this.locked) return 'drop';
      const t = this.now();
      const tr = this.tracker(kind);
      if (this.plain(tr, t)) {
        payload(false);
        return 'send';
      }
      if (tr.state === 'hold') {
        if (tr.multi && t - tr.lastSendAt <= ECHO.ECHO_MS && (tr.kind !== 'wheel' || tr.queue.length < ECHO.WHEEL_HUMAN_EVENTS)) {
          // 可能还是上一条的回声：接着扣
          tr.queue.push({ sig, payload, at: t, released: false });
          return 'hold';
        }
        return this.humanExit(tr, t, payload);
      }
      const probed = this.probe(tr, sig, payload, t);
      if (probed) return probed;
      const follows = this.matchRecent(tr, sig, t, ECHO.LOCK_MS, -Infinity);
      tr.matched = follows ? tr.matched + 1 : 0;
      if (tr.matched >= ECHO.TRIGGER) return this.hold(tr, sig, payload, t, ECHO.QUIET_MS);
      payload(false);
      return 'send';
    }
    /** 对应的「松开」到了（鼠标松开、键抬起），而按下还扣着：并进去，放行时按下和松开一起发。返回 true 表示这次松开已经被并进去了。 */
    release(kind, sig) {
      const tr = this.channels.get(kind);
      if (!tr || tr.state !== 'hold') return false;
      for (let i = tr.queue.length - 1; i >= 0; i--) {
        const item = tr.queue[i];
        // 鼠标只认键：人点的时候按下和松开的位置差几个像素是常事
        if (!item.released && (kind === 'button' ? !!item.sig && item.sig.button === sig.button : sameEcho(kind, item.sig, sig))) {
          item.released = true;
          return true;
        }
      }
      return false;
    }
    /** 滚轮事件。sig 是 { dx, dy }（只看方向）；payload() 把它记进这一帧要发的里头。 */
    wheel(sig, payload) {
      if (this.locked) return 'drop';
      const t = this.now();
      const tr = this.tracker('wheel');
      if (this.plain(tr, t)) {
        payload();
        return 'send';
      }
      if (tr.state === 'hold') {
        if (t - tr.lastSendAt <= ECHO.ECHO_MS && tr.queue.length < ECHO.WHEEL_HUMAN_EVENTS) {
          // 可能还是上一条的回声（一条注入也可能带来不止一个事件）：接着扣
          tr.queue.push({ sig, payload, at: t, released: false });
          return 'hold';
        }
        this.drain(tr, t);
        this.disarm(tr);
        tr.state = 'normal';
        tr.strikes = 0;
        tr.matched = 0;
        tr.human = true;
        payload();
        return 'send';
      }
      const probed = this.probe(tr, sig, payload, t);
      if (probed) return probed;
      const follows = this.matchRecent(tr, sig, t, ECHO.LOCK_MS, -Infinity);
      tr.matched = follows ? tr.matched + 1 : 0;
      if (tr.matched >= ECHO.WHEEL_TRIGGER) return this.hold(tr, sig, payload, t, ECHO.QUIET_MS);
      payload();
      return 'send';
    }
    /** 给界面和测试看的：认没认出来、每条状态机现在在哪一步、扣着几个。 */
    snapshot() {
      const out = { locked: this.locked, locks: this.locks, maxDelay: this.maxDelay, info: this.info, channels: {} };
      for (const [kind, tr] of this.channels) {
        out.channels[kind] = { state: tr.state, matched: tr.matched, strikes: tr.strikes, held: tr.queue.length, human: tr.human, events: tr.events, sends: tr.sends, maxDelay: tr.maxDelay };
      }
      return out;
    }
  }

  return {
    HOST_ID, ROOM_RE, TOKEN_RE, GUEST_RE, SIGNAL_RE, VIEW_PATH, PAIR_PATH, SIGNAL_PATH,
    VIEW_FILES, VIEW_PATHS, MAX_VIEW_FILE_BYTES, MAX_VIEW_TOTAL_BYTES, VIEW_CSP, viewFile,
    parseViewSearch, parsePastedTarget, readPairParams, pairPageDevice, viewLink, describeClient,
    DEFAULT_VIEW, contentRect, toNormalized, pixelsToPoints, wheelDelta,
    textChunks,
    KEY_BY_CODE, MOD_BY_CODE, MOD_FLAGS, UNMAPPED_CODES, modsOf, keyNameFor, strokeFor, KeyLogic, LOCK_DOUBLE_TAP_MS, FN_BAR, CHAR_BAR,
    ImeComposer, COMMIT_SWALLOW_MS,
    CooldownGate, LOCKOUT_MS, LOCKED_STEPS_MS, PAIR_METHODS,
    ECHO, EchoGuard,
  };
});

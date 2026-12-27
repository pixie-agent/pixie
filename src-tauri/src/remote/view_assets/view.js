// 电脑连电脑的网页（public/view.html）的界面逻辑：把浏览器里的鼠标、键盘、输入法、滚轮事件变成协议的输入消息，
// 交给 view-session.js 的闸门；把连接、配对、断开的状态显示出来。
//
// 几条约定：
//   · 页面自己不直接发任何消息：所有输入都经过 pageSend() → session.sendInput()，没有配对成功、电脑暂停了控制、
//     或者开着「只看」时，输入在这里就被挡下来（记进 counters.blocked）；
//   · 鼠标：悬停不发送；按下时先发 move（把指针移到点的位置）再发 button down；按着拖动时移动每帧最多发一条；
//     落在黑边里（适应模式下画面之外）的点不产生任何输入；
//   · 键盘：可打印的字符发 text，其余的键发 key（第 7.7 节）；修饰键按物理键发 modifier；组合键按物理键位（code）；
//   · 输入法：靠一个看不见的小输入框（#catcher）组字，组字期间什么都不发，上屏的文字才发一条 text；
//   · 工具栏用完把焦点放回 #catcher：否则按键会落在下拉框上。
//
// 末尾的 window.__view 是给自动化测试用的入口（只读状态、读画面像素、量延迟），不能用它发消息。
(function () {
  'use strict';
  const P = window.P2PSProtocol;
  const core = window.P2PSViewCore;
  const { ViewSession } = window.P2PSViewSession;

  const $ = (id) => document.getElementById(id);
  const stage = $('stage');
  const video = $('screen');
  const catcher = $('catcher');
  const chip = $('compose-chip');
  const overlay = $('overlay');
  const pasteCard = $('paste-card');
  const codeInput = $('code');
  const pasteBox = $('paste-box');
  const keysBar = $('keys');
  const STORE = 'p2ps-view-cooldown';
  const BUTTON = { 0: 'left', 1: 'middle', 2: 'right' };
  const TEXT_FIELDS = new Set([codeInput, pasteBox, $('address-box')]);
  const isTextField = (el) => !!el && TEXT_FIELDS.has(el);

  // ---- 显示方式 ----
  const view = { mode: 'fit', zoom: 1, cx: 0.5, cy: 0.5 };
  let collapsed = false; // 收起工具栏：画面占满窗口
  let activated = false; // 操作者点过画面：之后工具栏用完把焦点放回接盘
  const counters = { moves: 0, buttons: 0, wheels: 0, keys: 0, texts: 0, modifiers: 0, releases: 0, blocked: 0, imeCommits: 0, imeBlocked: 0, pastes: 0, clipSent: 0, clipFromHost: 0, clipWrote: 0, clipEchoSkips: 0, clipBigSkips: 0 };
  const viewLog = []; // 最近 300 条经过 pageSend 的输入消息（自动化测试核对坐标用）

  // ---- 剪贴板桥（只有桌面 App 的预加载脚本会提供；网页版没有它，自动共享一律不开，行为和从前一样）----
  const deskClip = window.__p2psDesktopClipboard || null;
  const deskClipOk = !!deskClip && typeof deskClip.readText === 'function' && typeof deskClip.writeText === 'function';

  // ---- 会话 ----
  const session = new ViewSession({
    clientName: core.describeClient(navigator.userAgent),
    // 桌面 App 里能读写本机剪贴板：声明支持剪贴板扩展（收电脑的推送），并请求电脑开推送（第 9.5 节）。网页版不声明。
    // 文件传输（第 9.4 节）：桌面端才声明 files（window.p2psd 只有桌面端的 preload 会暴露）；网页版行为不变。
    features: (() => {
      const f = [];
      if (deskClipOk) f.push('clipboard');
      if (window.p2psd && window.p2psd.desktop === true) f.push('files');
      return f;
    })(),
    clipboardPush: deskClipOk,
    onFile: (msg) => onHostFile(msg),
    onChange: render,
    onTrack: (stream, track) => {
      // 电脑的 offer 里不一定给轨道绑了流（msid）：没绑就用轨道自己拼一个
      const source = stream || (track ? new MediaStream([track]) : null);
      if (source && source !== video.srcObject) {
        video.srcObject = source;
        video.play().catch(() => {});
      }
    },
    // 电脑暂停了控制、连接断了：本页面记着的「按着的键 / 鼠标键」全部作废（电脑那边自己会松开）
    onGateClosed: () => gateClosed(),
    log: (text) => appendLog(text),
    // 电脑推来的剪贴板文字（电脑已截到 8192 个字符以内；闸门开着才写本机剪贴板，见下面的 clipboardShare 一节）
    onHostClipboard: (text) => clipboardFromHost(String(text)),
  });
  const logLines = [];
  function appendLog(text) {
    logLines.push(text);
    if (logLines.length > 200) logLines.shift();
  }

  /** 所有输入的唯一出口。返回 false 表示闸门关着、没有发出去。 */
  function pageSend(msg, at) {
    const ok = session.sendInput(msg);
    if (ok && msg.type === 'move') lastMoveSent = { x: msg.x, y: msg.y, at: Date.now() }; // 悬停的移动靠它不重复发（见 mousemove）
    // at：这条消息是根据哪个鼠标事件、当时的画面矩形算出来的（自动化测试核对用）
    viewLog.push({ type: msg.type, x: msg.x, y: msg.y, dx: msg.dx, dy: msg.dy, button: msg.button, down: msg.down, count: msg.count, key: msg.key, mods: msg.mods ? msg.mods.slice() : undefined, mod: msg.mod, text: msg.text ? Array.from(msg.text).length : undefined, ok, at });
    if (viewLog.length > 300) viewLog.shift();
    if (ok) {
      if (msg.type === 'move') counters.moves += 1;
      else if (msg.type === 'button') counters.buttons += 1;
      else if (msg.type === 'wheel') counters.wheels += 1;
      else if (msg.type === 'key') counters.keys += 1;
      else if (msg.type === 'text') counters.texts += 1;
      else if (msg.type === 'modifier') counters.modifiers += 1;
      else if (msg.type === 'release') counters.releases += 1;
    } else counters.blocked += 1;
    if (ok) echoSent(msg, at);
    if (ok && msg.type !== 'move' && msg.type !== 'wheel') syncModButtons(); // 工具条上的修饰键是粘滞的：用掉之后按钮的样子要跟着变
    return ok;
  }
  const keys = new core.KeyLogic(pageSend, Date.now);
  const ime = new core.ImeComposer(Date.now);

  // ---- 防回声：这台电脑在控制它自己（判定在 view-core.js 的 EchoGuard，条数和时间窗在那里） ----
  const echo = new core.EchoGuard({ onEcho: selfControl });
  // 每一条会被电脑注入的输入，记下它的样子：receive 里按同一种写法比对
  function echoSent(msg, at) {
    if (msg.type === 'button' && msg.down && at) echo.sent('button', { button: msg.button, x: at.clientX, y: at.clientY });
    else if (msg.type === 'text') for (const ch of String(msg.text)) echo.sent('text', 'text:' + ch);
    else if (msg.type === 'key' && msg.down) echo.sent('key', 'key:' + msg.key);
    else if (msg.type === 'modifier' && msg.down) echo.sent('mod', 'mod:' + msg.mod);
    else if (msg.type === 'wheel') echo.sent('wheel', { dx: msg.dx, dy: msg.dy });
  }
  let selfLocked = false; // 认定过，直到人点「恢复」
  function selfControl() {
    selfLocked = true;
    session.setViewOnly(true); // 闸门关上：页面记着的按着的键、鼠标键全部作废（gateClosed）
    $('self-card').hidden = false;
    appendLog('检测到这台电脑在控制它自己，已经停止发送操作');
  }
  function recoverSelf() {
    selfLocked = false;
    $('self-card').hidden = true;
    echo.reset();
    session.setViewOnly(false);
  }

  // ---- 画面摆放 ----
  function relayout() {
    const box = stage.getBoundingClientRect();
    const r = core.contentRect({ left: 0, top: 0, width: box.width, height: box.height }, { width: video.videoWidth, height: video.videoHeight }, view);
    video.style.left = r.left + 'px';
    video.style.top = r.top + 'px';
    video.style.width = r.width + 'px';
    video.style.height = r.height + 'px';
  }
  const rect = () => video.getBoundingClientRect();
  const point = (ev) => core.toNormalized(ev.clientX, ev.clientY, rect());
  if (typeof ResizeObserver === 'function') new ResizeObserver(relayout).observe(stage);
  window.addEventListener('resize', relayout);
  video.addEventListener('resize', relayout); // 画面尺寸变了（videoWidth / videoHeight）
  video.addEventListener('loadedmetadata', () => {
    stage.classList.add('ready');
    relayout();
  });

  // ---- 鼠标 ----
  const pressed = new Set(); // 按着没松的鼠标键
  let dragQueued = null; // 拖动中这一帧要发的位置
  let wheelQueued = { dx: 0, dy: 0 };
  let lastMoveSent = null; // 最近一条真正发出去的移动（悬停、拖动、按下和滚轮自己带的都算）：位置和时间
  // 闸门关上了（打开只看、电脑暂停了控制、连接断了）：电脑那边已经松开了一切，页面记的按着的键、粘滞的修饰键全部作废。
  // 不作废的话，关掉只看之后下一个键会带上早就松开了的修饰键。
  let wasOpen = false; // 上一次刷新页面时闸门是开着的
  function gateClosed() {
    pressed.clear();
    keys.reset();
    dragQueued = null;
    wheelQueued = { dx: 0, dy: 0 };
    lastMoveSent = null;
    echo.clearHolds(); // 防回声扣着的都不发了
    cancelAllFiles('连接断开'); // 进行中的文件传输作废（电脑那边自己会清场；本地保存的半截文件也让主进程删掉）
    syncModButtons();
  }
  let frame = 0;
  function flush() {
    frame = 0;
    const q = dragQueued;
    dragQueued = null;
    if (q) pageSend({ type: 'move', x: q.x, y: q.y });
    const w = wheelQueued;
    wheelQueued = { dx: 0, dy: 0 };
    if ((w.dx || w.dy) && session.inputOpen()) pageSend({ type: 'wheel', dx: w.dx, dy: w.dy, phase: 'change' });
  }
  const schedule = () => {
    if (!frame) frame = requestAnimationFrame(flush);
  };
  const flushNow = () => {
    if (frame) {
      cancelAnimationFrame(frame);
      flush();
    }
  };

  // 一次按下（页面正盖在电脑屏幕上时，这一条可能是注入回来的回声，所以经过防回声：扣着的放行时才调用）
  function sendPress(ev, button, p, at, released) {
    const queued = dragQueued; // 这一帧排队、还没发出去的移动（悬停跟着走的，或者拖动中的）
    const same = !!queued && queued.x === p.x && queued.y === p.y; // 正好就是按下的这个点：发它一条就够了
    flushNow(); // 先把排队的移动发出去，保证 move(起点) → button down 的顺序
    if (!same) pageSend({ type: 'move', x: p.x, y: p.y }, at);
    const count = ev.detail >= 3 ? 3 : ev.detail === 2 ? 2 : 1; // 双击 / 三连击：浏览器数好的次数
    pageSend(count > 1 ? { type: 'button', button, down: true, count } : { type: 'button', button, down: true }, at);
    if (released) pageSend({ type: 'button', button, down: false }, at); // 松开已经到了（扣着的时候到的）：按下和松开一起发
    else pressed.add(button);
  }
  stage.addEventListener('mousedown', (ev) => {
    // 只有按在画面上才算：黑边、提示卡片、右上角的把手都不产生输入
    if (ev.target !== video && ev.target !== catcher) return;
    if (!session.inputOpen()) return;
    ev.preventDefault(); // 不选中文字、不抢焦点
    activated = true;
    focusCatcher(ev.clientX, ev.clientY);
    const p = point(ev);
    const button = BUTTON[ev.button];
    if (!p.inside || !button) return;
    const at = { clientX: ev.clientX, clientY: ev.clientY, rect: { left: rect().left, top: rect().top, width: rect().width, height: rect().height } };
    echo.receive('button', { button, x: ev.clientX, y: ev.clientY }, (released) => sendPress(ev, button, p, at, released));
  });
  window.addEventListener('mousemove', (ev) => {
    const drag = pressed.size > 0;
    // 没按键（悬停）：对面的指针也跟着走。2026-12-26 之前悬停不发送移动，对面的指针停在上一次点过的位置，
    // 滚轮、悬停提示都落在那里，用起来像「先点一下才生效」。
    // 只看、没配对、电脑暂停了控制的时候不动对面的指针；悬停在画面外（黑边、工具栏）或者盖在画面上的提示卡片、右上角的把手上
    // 也不动（操作者这时是在用这一边的界面，和点按、滚轮同一个规矩）。
    if (!drag && (!session.inputOpen() || (ev.target !== video && ev.target !== catcher))) return;
    const p = point(ev);
    if (!drag && !p.inside) return; // 画面外没有对应的屏幕位置
    // 同一个点 1 秒之内不重复发。这台电脑在控制它自己的时候，发出去的移动会被注入回来，页面在同一个点上又收到一次移动事件：
    // 不挡住就成了「发一条、回来一条」的循环（按住拖动时本来就有这个循环，人一松开就停；悬停的没有人松开，自己停不下来）。
    if (!drag && lastMoveSent && lastMoveSent.x === p.x && lastMoveSent.y === p.y && Date.now() - lastMoveSent.at < 1000) return;
    dragQueued = { x: p.x, y: p.y }; // 拖出画面时由会话夹到边缘（和手机一样）
    schedule();
  });
  window.addEventListener('mouseup', (ev) => {
    const button = BUTTON[ev.button];
    if (!button) return;
    if (echo.release('button', { button })) return; // 按下还被防回声扣着：松开并进去
    if (!pressed.delete(button)) return; // 没有对应按下的抬起事件丢掉：按下 / 松开一定成对
    flushNow();
    if (session.inputOpen()) pageSend({ type: 'button', button, down: false });
  });
  stage.addEventListener('contextmenu', (ev) => {
    // 画面上的右键是给电脑的：不在本机弹出菜单
    if (ev.target === video || ev.target === catcher) ev.preventDefault();
  });
  stage.addEventListener('wheel', (ev) => {
    // 只有画面上的滚轮才是给电脑的：黑边里没有对应的屏幕位置，不滚
    if (ev.target !== video && ev.target !== catcher) return;
    if (!session.inputOpen()) return;
    const p = point(ev);
    if (!p.inside) return;
    ev.preventDefault();
    // 滚动落在指针现在的位置上：发滚动的时候先把对面的指针移过来（同一次刷新里先发移动、再发滚动），不靠上一次移动到的位置——
    // 窗口不在最前面时 macOS 不给这个窗口发移动事件，指针可能一直没跟过来。
    const d = core.wheelDelta(ev, rect(), session.display);
    const add = () => {
      dragQueued = { x: p.x, y: p.y };
      wheelQueued.dx += d.dx;
      wheelQueued.dy += d.dy;
      schedule();
    };
    echo.wheel({ dx: d.dx, dy: d.dy }, add);
  }, { passive: false });

  // ---- 键盘 ----
  const isPrintable = (ev) =>
    typeof ev.key === 'string' && ev.key.length === 1 && !ev.ctrlKey && !ev.metaKey && (!ev.altKey || (typeof ev.getModifierState === 'function' && ev.getModifierState('AltGraph')));
  document.addEventListener('keydown', (ev) => {
    if (isTextField(ev.target)) return; // 操作者正在配对码 / 粘贴框 / 地址框里输入：不拦
    if (!session.inputOpen()) return; // 没配对、只看、电脑暂停了控制：不拦，按键留给浏览器
    if (ime.isComposingKey(ev)) return; // 输入法接手了：不发，也不拦
    const mod = core.MOD_BY_CODE[ev.code];
    if (mod) {
      ev.preventDefault();
      // 系统自己的重复事件不发；防回声扣着的按下，松开时并进去（keyup 里）
      if (!ev.repeat) echo.receive('mod', 'mod:' + mod, (released) => keys.physicalModifierDown(mod) && (released ? keys.physicalModifierUp(mod) : true));
      return;
    }
    if (isPrintable(ev)) {
      ev.preventDefault();
      // 普通字符：一条 text（7.7）。和输入法上屏走同一个出口：工具条上粘滞着 Ctrl / Alt / ⌘ 时打出单个字符算快捷键，
      // 其余情况先结束粘滞的修饰键再发文字。按住不放时系统自己的重复事件原样转发，不经过防回声（电脑只对 key 消息自己重复）。
      if (ev.repeat) keys.onText(ev.key);
      else echo.receive('text', 'text:' + ev.key, () => keys.onText(ev.key));
      return;
    }
    const name = core.keyNameFor(ev.code, ev.key);
    if (!name) return; // 协议里没有的键（小键盘运算符、多媒体键……）：留给浏览器
    ev.preventDefault();
    // 系统的重复事件不发，也不经过防回声：电脑在按住期间自己重复。扣着的按下，松开时并进去（keyup 里）
    if (!ev.repeat) {
      const mods = core.modsOf(ev);
      echo.receive('key', 'key:' + name, (released) => keys.physicalKeyDown(name, mods) && (released ? keys.physicalKeyUp(name) : true));
    }
  }, true);
  document.addEventListener('keyup', (ev) => {
    if (isTextField(ev.target)) return;
    const mod = core.MOD_BY_CODE[ev.code];
    if (mod) {
      if (echo.release('mod', 'mod:' + mod) || keys.physicalModifierUp(mod)) ev.preventDefault();
      return;
    }
    const name = core.keyNameFor(ev.code, ev.key);
    if (name && !isPrintable(ev) && (echo.release('key', 'key:' + name) || keys.physicalKeyUp(name))) ev.preventDefault();
  }, true);

  // ---- 输入法 ----
  function focusCatcher(clientX, clientY) {
    const box = stage.getBoundingClientRect();
    catcher.style.left = Math.max(0, Math.min(box.width - 8, clientX - box.left - 4)) + 'px';
    catcher.style.top = Math.max(0, Math.min(box.height - 18, clientY - box.top - 9)) + 'px';
    catcher.focus({ preventScroll: true });
    moveChip();
  }
  function moveChip() {
    chip.style.left = Math.max(0, catcher.offsetLeft - 4) + 'px';
    chip.style.top = catcher.offsetTop + 20 + 'px';
  }
  let committed = { text: '', at: -Infinity }; // 刚上屏的文字和时间：跟着来的 input / keydown 不再发一遍
  // 自动化测试用：拦下「发到电脑剪贴板」的那一条消息，只记不发。这是第二道：第一道是试运行的宿主自己不写系统剪贴板
  // （src/main/host.js）；留着这一道，是为了别的宿主当测试的靶子时也不至于改掉本机真实的剪贴板。
  const clipboardHeld = [];
  let holdClipboard = false;

  // ---- 剪贴板自动共享（只有桌面 App 开；第 9.5 节）----
  // 两个方向都是「变了才发」：桌面端这头每秒读一次本机剪贴板，和上次比，变了就发给电脑；电脑那头自己也是这样
  // 推过来的。防回环是两道：电脑收到后记成新基线、一样的不再注入；这边刚收到电脑的推送之后 5 秒里的回读
  // （多半是这次写入本身）不当成新的复制。
  let pollLast = null; // 上一次见到的本机剪贴板：接上时先记一次、不发（不把接上之前复制的东西自动推过去）
  let lastFromHost = null; // 最近一次电脑推来的文字
  let lastSentToHost = null; // 最近一次发给电脑的文字
  let echoUntil = 0; // 这之前读到的变化当作回读，不发送
  let pollTimer = 0;
  function clipboardFromHost(text) {
    if (!session.inputOpen()) return; // 只看、暂停控制、没配对：不写本机剪贴板（宿主本不该在这时推，这里是兜底）
    counters.clipFromHost += 1;
    lastFromHost = text;
    echoUntil = Date.now() + 5000;
    if (holdClipboard) {
      clipboardHeld.push('⇦ ' + text); // 「只记不发」开着：收到电脑的也只记下、不写本机剪贴板
      return;
    }
    counters.clipWrote += 1;
    try {
      const r = deskClip.writeText(text);
      if (r && typeof r.catch === 'function') r.catch(() => hint('没能把电脑的剪贴板写进本机'));
    } catch {
      hint('没能把电脑的剪贴板写进本机');
    }
  }
  async function pollClipboard() {
    if (!session.inputOpen()) {
      pollLast = null; // 只看、暂停控制、没配对时不共享；解开之后先把当前内容记一次、不自动发
      return;
    }
    let text;
    try {
      text = await deskClip.readText();
    } catch {
      return;
    }
    if (typeof text !== 'string' || !text) return;
    if (pollLast === null) {
      pollLast = text;
      return;
    }
    if (text === pollLast || text === lastFromHost) return;
    if (Date.now() < echoUntil) {
      counters.clipEchoSkips += 1;
      return;
    }
    const chars = Array.from(text).length;
    if (chars > P.MAX_CLIPBOARD_CODEPOINTS) {
      if (counters.clipBigSkips === 0) hint(`本机剪贴板有 ${chars} 个字符，超过一次能发上限（${P.MAX_CLIPBOARD_CODEPOINTS}），没自动发`);
      counters.clipBigSkips += 1;
      pollLast = text;
      return;
    }
    if (holdClipboard) {
      clipboardHeld.push(text); // 「只记不发」开着：要发给电脑的只记下、不发
      pollLast = text;
      return;
    }
    if (session.sendClipboard(text)) {
      pollLast = text;
      lastSentToHost = text;
      counters.clipSent += 1;
    }
    // 发不出去（闸门刚好关上）：pollLast 不动，下一秒重试
  }
  if (deskClipOk) pollTimer = setInterval(() => { pollClipboard().catch(() => {}); }, 1000);
  function commitText(text) {
    if (!text) return false;
    if (!session.inputOpen()) {
      counters.imeBlocked += 1;
      hint('现在不能输入：先配对，并且关掉「只看」');
      return false;
    }
    const ok = keys.onText(text);
    counters.imeCommits += 1;
    return ok;
  }
  catcher.addEventListener('compositionstart', () => {
    ime.start();
    chip.textContent = '…';
    chip.hidden = false;
  });
  catcher.addEventListener('compositionupdate', (ev) => {
    chip.textContent = String(ev.data || '');
    chip.hidden = false;
  });
  catcher.addEventListener('compositionend', (ev) => {
    const text = ime.end(ev.data);
    chip.hidden = true;
    catcher.value = ''; // 接盘始终是空的
    if (text) committed = { text, at: Date.now() };
    commitText(text);
  });
  catcher.addEventListener('input', (ev) => {
    if (ime.composing || ev.isComposing) return; // 组字中的内容不发
    catcher.value = '';
    // 上屏那一下自带的 input 事件（各浏览器里它和 compositionend 的先后不一样）：文字已经发过了。
    if (ev.data && ev.data === committed.text && Date.now() - committed.at <= 150) return;
    // 没有组字事件、直接插进来的文字（听写、表情面板、某些输入法）：也算上屏，发一条 text。
    if (ev.data && ev.inputType === 'insertText') commitText(ev.data);
  });

  // 切到别的窗口、页面要关了：先松开一切（第 7.10 节）。
  const releaseAll = () => {
    if (session.inputOpen()) keys.releaseAll();
    else keys.reset(); // 现在不能输入：电脑那边没有按着的键，页面这边记的也作废
    pressed.clear();
  };
  window.addEventListener('blur', releaseAll);
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) releaseAll();
  });
  window.addEventListener('pagehide', releaseAll);

  // ---- 粘贴 ----
  async function pasteToComputer() {
    if (!session.inputOpen()) {
      hint('现在不能输入：先配对，并且关掉「只看」');
      return;
    }
    let text = '';
    let problem = '';
    try {
      if (deskClipOk) text = await deskClip.readText();
      else if (!navigator.clipboard || !navigator.clipboard.readText) problem = '这个浏览器不让网页读剪贴板';
      else text = await navigator.clipboard.readText();
    } catch (err) {
      problem = '浏览器没有允许读取剪贴板' + (err && err.name ? '（' + err.name + '）' : '');
    }
    if (problem || !text) {
      openPasteBox((problem || '剪贴板里没有文字') + '。请把文字粘贴到下面的框里，再点「发到电脑」：');
      return;
    }
    sendPaste(text);
  }
  /** 电脑支持剪贴板扩展时：把文字放进电脑的剪贴板，再按 ⌘V（电脑是 Mac）。否则把文字逐个打上去。 */
  function sendPaste(text) {
    if (!session.inputOpen()) {
      hint('现在不能输入：先配对，并且关掉「只看」');
      return false;
    }
    const chars = Array.from(String(text)).length;
    if (!chars) return false;
    let ok;
    if (session.hasFeature('clipboard') && chars <= P.MAX_CLIPBOARD_CODEPOINTS) {
      ok = holdClipboard ? (clipboardHeld.push(String(text)), true) : session.sendClipboard(text);
      if (ok) keys.tapKey('v', ['meta']);
      if (ok) hint(`已把 ${chars} 个字符放到电脑的剪贴板，并按了 ⌘V`);
    } else {
      ok = keys.text(text);
      if (ok) hint(`已把 ${chars} 个字符打到电脑上（分 ${Math.ceil(chars / P.MAX_TEXT_CODEPOINTS)} 条）`);
    }
    if (ok) counters.pastes += 1;
    else hint('没有发出去：现在不能输入');
    return ok;
  }
  function openPasteBox(message) {
    $('paste-text').textContent = message || '';
    pasteBox.value = '';
    pasteCard.hidden = false;
    pasteBox.focus({ preventScroll: true });
  }
  $('paste').addEventListener('click', (ev) => {
    ev.currentTarget.blur();
    pasteToComputer();
  });
  $('paste-form').addEventListener('submit', (ev) => {
    ev.preventDefault();
    if (sendPaste(pasteBox.value)) pasteCard.hidden = true;
    pasteBox.blur();
    refocus();
  });
  $('paste-cancel').addEventListener('click', () => {
    pasteCard.hidden = true;
    pasteBox.blur();
    refocus();
  });
  pasteBox.addEventListener('keydown', (ev) => {
    if (ev.key === 'Escape') {
      ev.preventDefault();
      pasteCard.hidden = true;
      pasteBox.blur();
      refocus();
    }
  });

  // ---- 工具栏 ----
  function refocus() {
    if (!activated || !session.inputOpen() || pasteCard.hidden === false) return;
    const el = document.activeElement;
    if (el && el !== catcher && el !== document.body && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA')) return;
    catcher.focus({ preventScroll: true });
  }
  $('view-only').addEventListener('change', (ev) => {
    // 认定「这台电脑在控制它自己」之后只看是页面自己打开的：人把它关掉也算点过恢复
    if (selfLocked && !ev.target.checked) recoverSelf();
    else session.setViewOnly(ev.target.checked);
    ev.target.blur();
    refocus();
  });
  $('self-recover').addEventListener('click', () => {
    recoverSelf();
    refocus();
  });
  $('view-mode').addEventListener('change', (ev) => {
    view.mode = ev.target.value === 'fill' ? 'fill' : 'fit';
    view.cx = 0.5;
    view.cy = 0.5;
    ev.target.blur();
    syncViewControls();
    relayout();
    refocus();
  });
  $('zoom').addEventListener('change', (ev) => {
    view.zoom = Number(ev.target.value) || 1;
    view.cx = 0.5;
    view.cy = 0.5;
    ev.target.blur();
    syncViewControls();
    relayout();
    refocus();
  });
  const pan = (dcx, dcy) => {
    view.cx = Math.min(1, Math.max(0, view.cx + dcx));
    view.cy = Math.min(1, Math.max(0, view.cy + dcy));
    relayout();
  };
  $('pan-left').addEventListener('click', (ev) => { pan(-0.25, 0); ev.currentTarget.blur(); refocus(); });
  $('pan-right').addEventListener('click', (ev) => { pan(0.25, 0); ev.currentTarget.blur(); refocus(); });
  $('pan-up').addEventListener('click', (ev) => { pan(0, -0.25); ev.currentTarget.blur(); refocus(); });
  $('pan-down').addEventListener('click', (ev) => { pan(0, 0.25); ev.currentTarget.blur(); refocus(); });
  function syncViewControls() {
    const zoomed = view.mode === 'fit' && view.zoom > 1;
    $('zoom').disabled = view.mode !== 'fit';
    $('pan').hidden = !zoomed;
  }
  $('quality').addEventListener('change', (ev) => {
    const level = ev.target.value;
    if (!session.setQuality(level)) ev.target.value = session.quality;
    ev.target.blur();
    refocus();
  });
  $('display').addEventListener('change', (ev) => {
    const index = Number(ev.target.value);
    if (!session.setDisplay(index)) ev.target.value = String(session.display ? session.display.index : 0);
    ev.target.blur();
    refocus();
  });
  $('fullscreen').addEventListener('click', async (ev) => {
    ev.currentTarget.blur();
    try {
      if (document.fullscreenElement) await document.exitFullscreen();
      else await document.documentElement.requestFullscreen();
    } catch {
      hint('这个浏览器不允许全屏');
    }
  });
  // 全屏时把按键交给页面（只有 Chromium 支持）：Ctrl+W / Ctrl+T / F11 这类本来留给浏览器自己的键也能发给电脑。
  // Escape 也在其中：这时要长按 Esc（约 2 秒）才退出全屏。
  const LOCK_CODES = [...Object.keys(core.KEY_BY_CODE), ...Object.keys(core.MOD_BY_CODE)];
  let keyboardLockResult = '没有进过全屏'; // 最近一次锁按键的结果（自动化测试读）
  document.addEventListener('fullscreenchange', () => {
    const on = !!document.fullscreenElement;
    $('fullscreen').textContent = on ? '退出全屏' : '全屏';
    if (navigator.keyboard && typeof navigator.keyboard.lock === 'function') {
      if (on) {
        keyboardLockResult = '还没有结果';
        navigator.keyboard.lock(LOCK_CODES).then(() => (keyboardLockResult = '锁上了'), () => (keyboardLockResult = '没有锁上'));
      } else {
        keyboardLockResult = '没有进过全屏';
        navigator.keyboard.unlock();
      }
    }
  });
  $('collapse').addEventListener('click', () => setCollapsed(true));
  $('reveal').addEventListener('click', (ev) => {
    setCollapsed(false);
    ev.currentTarget.blur();
    refocus();
  });
  function setCollapsed(on) {
    collapsed = on;
    $('bar').hidden = on;
    $('reveal').hidden = !on;
    relayout();
  }
  $('disconnect').addEventListener('click', (ev) => {
    session.disconnect();
    ev.currentTarget.blur();
  });

  // ---- 按键条 ----
  const MOD_BUTTONS = [];
  const keyButton = (parent, html, title, onClick, extra) => {
    const b = document.createElement('button');
    b.type = 'button';
    b.innerHTML = html;
    b.title = title;
    if (extra) b.classList.add(extra);
    b.addEventListener('click', (ev) => {
      onClick();
      ev.currentTarget.blur();
      refocus();
    });
    parent.appendChild(b);
    return b;
  };
  const separator = (parent) => {
    const s = document.createElement('span');
    s.className = 'sep';
    parent.appendChild(s);
  };
  (function buildKeys() {
    const mods = $('keys-mods');
    for (const [mod, label] of [['ctrl', 'Ctrl'], ['alt', 'Alt'], ['shift', 'Shift'], ['meta', '⌘ / Win']]) {
      const b = keyButton(mods, label, `${label}：点一下只作用于下一个按键或点击；快速点两下一直保持，再点一下取消`, () => {
        keys.tapModifier(mod);
        syncModButtons();
      });
      b.dataset.mod = mod;
      MOD_BUTTONS.push(b);
    }
    // 按钮挂在 parent 这一行上；name 是协议的键名（2026-12-26 之前这里把第一行的容器写死成了 parent，name 的位置上传进来的
    // 是第二、三行的容器：这些按钮点了没有任何消息发出）。
    const tap = (parent, name, label, title) => keyButton(parent, label, title || `发 ${label} 键（带上工具条上粘滞的修饰键）`, () => keys.tapKey(name));
    separator(mods);
    tap(mods, 'escape', 'Esc'); tap(mods, 'tab', 'Tab'); tap(mods, 'enter', 'Enter'); tap(mods, 'backspace', '⌫'); tap(mods, 'delete', 'Del'); tap(mods, 'insert', 'Ins'); tap(mods, 'capslock', 'Caps');
    separator(mods);
    tap(mods, 'left', '←'); tap(mods, 'up', '↑'); tap(mods, 'down', '↓'); tap(mods, 'right', '→'); tap(mods, 'home', 'Home'); tap(mods, 'end', 'End'); tap(mods, 'pageup', 'PgUp'); tap(mods, 'pagedown', 'PgDn');
    keyButton(mods, '松开全部', '松开这台设备按着的一切（卡键时用）', () => {
      keys.releaseAll();
      pressed.clear();
      syncModButtons();
    }, 'wide');

    const combos = $('keys-edit');
    for (const [list, key, label] of [
      [['ctrl'], 'c', 'Ctrl+C'], [['ctrl'], 'v', 'Ctrl+V'], [['ctrl'], 'x', 'Ctrl+X'], [['ctrl'], 'z', 'Ctrl+Z'],
      [['ctrl', 'shift'], 'z', 'Ctrl+Shift+Z'], [['ctrl'], 'a', 'Ctrl+A'], [['ctrl'], 's', 'Ctrl+S'], [['ctrl'], 'f', 'Ctrl+F'],
      [['alt'], 'tab', 'Alt+Tab'], [['shift'], 'tab', 'Shift+Tab'],
    ]) {
      keyButton(combos, label, `发组合键 ${label}`, () => keys.tapKey(key, list), 'wide');
    }
    separator(combos);
    for (const { name, label } of core.FN_BAR) tap(combos, name, label, `发 ${label} 键`);

    const chars = $('keys-chars');
    for (const { name, label } of core.CHAR_BAR) tap(chars, name, label);
  })();
  function syncModButtons() {
    for (const b of MOD_BUTTONS) {
      b.classList.toggle('active', keys.latched.has(b.dataset.mod));
      b.classList.toggle('locked', keys.locked.has(b.dataset.mod));
    }
  }
  // ---- 连接、配对 ----
  function render(s) {
    if (wasOpen && !s.inputOpen) gateClosed();
    wasOpen = s.inputOpen;
    const status = $('status');
    const st = { idle: '未连接', signaling: '连接中…', 'awaiting-pair': '等待配对', pairing: '配对中…', paired: '已配对', disconnected: '已断开', failed: '连接失败' }[s.phase] || s.phase;
    status.textContent = st + (s.paired && s.control === false ? '（电脑暂停了控制）' : '');
    status.className = 'status ' + (s.paired ? 'on' : s.phase === 'disconnected' || s.phase === 'failed' ? 'off' : '');
    $('host-name').textContent = s.paired ? s.hostName || '未命名的电脑' : '';
    $('host-name').title = s.paired && s.display ? `${s.display.width} × ${s.display.height} 点${s.video ? `，画面 ${s.video.width} × ${s.video.height}` : ''}` : '';
    const banner = $('banner');
    // 电脑的非致命权限提示（hostAlerts，见 view-session.js）：和只看/暂停控制
    // 一样显示成常驻状态条——缺权限时画面没有帧，条上的话就是控制端看到的
    // 「明确的一句话」，不是黑屏也不是一闪而过的报错。
    const alerts = s.paired ? Object.values(s.hostAlerts || {}) : [];
    banner.hidden = !(s.paired && (s.viewOnly || s.control === false || selfLocked || alerts.length > 0));
    banner.textContent = !s.paired
      ? ''
      : selfLocked
        ? '检测到这台电脑在控制它自己，已经停止发送操作，点这里恢复'
        : (s.viewOnly ? '只看：鼠标和键盘不发到电脑' : '') +
          (s.control === false ? ' 电脑暂停了远程控制' : '') +
          (alerts.length ? (s.viewOnly || s.control === false ? ' ' : '') + alerts.join(' ') : '');
    $('self-card').hidden = !(selfLocked && s.paired);
    stage.classList.toggle('control', s.inputOpen);

    overlay.hidden = s.paired;
    if (!s.paired) {
      const title = { idle: '没有可连的地址', signaling: '正在连接…', 'awaiting-pair': '输入配对码', pairing: '正在配对…', disconnected: '连接已断开', failed: '连接失败' }[s.phase] || '';
      $('ov-title').textContent = title;
      $('ov-text').textContent = s.notice || '';
      $('pair-form').hidden = s.phase !== 'awaiting-pair';
      if (s.phase !== 'awaiting-pair') codeInput.value = '';
      const ended = s.phase === 'disconnected' || s.phase === 'failed' || s.phase === 'idle';
      $('reconnect').hidden = !s.saved;
      updateReconnect(s);
      $('open-address').hidden = !ended;
      if (!ended) $('address-form').hidden = true;
    }
    keysBar.hidden = !(s.paired && !collapsed);
    if (!s.paired) pasteCard.hidden = true;

    // 只看：保留操作者的选择；电脑那边控制权变了时只改提示
    $('view-only').checked = s.viewOnly;
    // 画质和显示器：电脑声明支持时才能用
    $('quality').disabled = !s.paired || !s.features.includes('quality');
    if (s.paired && s.features.includes('quality')) $('quality').value = s.quality;
    const displays = s.displays;
    const sel = $('display');
    const showDisplays = s.paired && s.features.includes('display') && displays.length > 1;
    $('display-field').hidden = !showDisplays;
    if (showDisplays) {
      const signature = displays.map((d) => `${d.index}:${d.name}:${d.width}x${d.height}:${d.x},${d.y}`).join('|');
      if (sel.dataset.signature !== signature) {
        sel.dataset.signature = signature;
        sel.textContent = '';
        for (const d of displays) {
          const o = document.createElement('option');
          o.value = String(d.index);
          o.textContent = `${d.index + 1}. ${d.name || '显示器'}（${d.width} × ${d.height}）`;
          sel.appendChild(o);
        }
      }
      if (s.display) sel.value = String(s.display.index);
    }
    $('paste').disabled = !s.paired;
    // 文件传输（第 9.4 节）：电脑声明了 files 且在桌面端里才显示「取文件」；拖进来同样要求对面支持
    $('fetch-files').hidden = !(s.paired && s.features.includes('files') && !!fileSave);
    if (!s.paired) {
      dropVeil.hidden = true;
      dragDepth = 0;
    }
    saveCooldown();
  }
  let hintTimer = 0;
  function hint(text, ms) {
    const el = $('hint');
    el.textContent = text;
    el.hidden = !text;
    clearTimeout(hintTimer);
    if (text && ms !== 0) hintTimer = setTimeout(() => (el.hidden = true), ms || 4000);
  }
  // 冷却（被电脑拒绝配对之后的等待）存在浏览器的本地存储里：刷新页面、关掉再开都接着等。
  try {
    session.restoreCooldown(JSON.parse(localStorage.getItem(STORE) || 'null'), Date.now());
  } catch {
    /* 读不了本地存储：冷却只在这次打开期间有效 */
  }
  function saveCooldown() {
    try {
      const snap = session.cooldownSnapshot(0);
      if (Object.keys(snap).length) localStorage.setItem(STORE, JSON.stringify(snap));
      else localStorage.removeItem(STORE);
    } catch {
      /* 存不了就不存 */
    }
  }
  // 「重新连接」按钮：连接断了才能点；还在冷却里（配对失败太多）时点是灰的，上面写着还要等几秒。
  // 刷新页面（render）和每半秒一次的倒数都走这里，断开的那一下按钮就不会先亮半秒。
  function updateReconnect(snapshot) {
    const b = $('reconnect');
    if (b.hidden) return;
    const st = snapshot || session.snapshot();
    const ended = st.phase === 'disconnected' || st.phase === 'failed';
    const left = session.cooldown.remainingMs(session.cooldownKey, st.hasToken ? 'token' : 'code');
    if (left > 0 && ended) {
      b.disabled = true;
      b.textContent = `还要等 ${Math.ceil(left / 1000)} 秒`;
    } else {
      b.disabled = !ended && st.phase !== 'idle';
      b.textContent = '重新连接';
    }
  }
  setInterval(() => updateReconnect(), 500);

  $('pair-form').addEventListener('submit', (ev) => {
    ev.preventDefault();
    session.pairWithCode(codeInput.value);
    codeInput.value = '';
    codeInput.blur();
  });
  $('reconnect').addEventListener('click', (ev) => {
    session.reconnect();
    ev.currentTarget.blur();
  });
  $('open-address').addEventListener('click', (ev) => {
    const form = $('address-form');
    form.hidden = !form.hidden;
    if (!form.hidden) $('address-box').focus();
    ev.currentTarget.blur();
  });
  $('address-form').addEventListener('submit', (ev) => {
    ev.preventDefault();
    const target = core.parsePastedTarget($('address-box').value, location.origin);
    if (!target.ok) {
      $('ov-text').textContent = target.message;
      return;
    }
    $('address-box').value = '';
    $('address-form').hidden = true;
    session.connect(target);
  });

  // ---- 提示文字 ----
  const TITLE_HINT = '点一下画面就可以用键盘：字母和数字直接打字，Ctrl / Alt / Shift / ⌘ 组合键照常按。中文等需要输入法的文字，点一下画面后直接用电脑上的输入法打，上屏的文字会发到那台电脑。';
  video.addEventListener('loadedmetadata', () => hint(TITLE_HINT, 12000));

  // ---- 文件传输（第 9.4 节，桌面端 v1）----
  // 拖进来：把本机文件分块发给电脑，电脑存进它的「下载/P2P Screen」；取文件：让电脑弹文件选择框，选中的文件
  // 传回来，这里的字节经 window.p2psd 交给桌面端主进程落盘。进度、速度、取消都如实显示。协议细节（分块大小、
  // 名字消毒、背压窗口、上限）都在 filex.js；这里只做编排和界面。
  const FX = window.P2PSFileX;
  const fileSave = window.p2psd && window.p2psd.desktop === true ? window.p2psd : null;
  const dropVeil = $('drop-veil');
  const filesCard = $('files-card');
  const filesList = $('files-list');
  let dragDepth = 0; // 嵌套元素进出各计一次，回到 0 才收起提示
  const transfers = new Map(); // id → 传输（两个方向都在这里）
  let lastFilesRender = 0;

  function randomFileId() {
    const b = new Uint8Array(4);
    crypto.getRandomValues(b);
    return Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');
  }
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const fmtBytes = (n) => {
    if (n >= 1024 * 1024 * 1024) return (n / (1024 * 1024 * 1024)).toFixed(2) + ' GB';
    if (n >= 1024 * 1024) return (n / (1024 * 1024)).toFixed(1) + ' MB';
    if (n >= 1024) return (n / 1024).toFixed(0) + ' KB';
    return n + ' B';
  };

  /** 拖进来：开始一次「发过去」。返回 false = 没发成（闸门/上限/超限），给个提示。 */
  async function sendFileOut(file) {
    if (!file || typeof file.size !== 'number') return false;
    if (file.size === 0) {
      hint(`「${file.name}」是空的，没有传`);
      return false;
    }
    if (file.size > FX.MAX_FILE_BYTES) {
      hint(`「${file.name}」超过 2 GiB，这个版本传不了`);
      return false;
    }
    if (transfers.size >= FX.MAX_ACTIVE_TOTAL) {
      hint('同时进行的文件传输太多了，先等手头的结束');
      return false;
    }
    const id = randomFileId();
    const t = { direction: 'out', id, name: file.name, size: file.size, progress: 0, acked: 0, state: 'sending', error: '', savedName: '', samples: [], startedAt: Date.now() };
    transfers.set(id, t);
    renderFiles(true);
    if (!session.sendFile(FX.fileOffer(id, file.name, file.size))) {
      transfers.delete(id);
      hint('文件发不出去：电脑暂停了远程控制，或者开着「只看」');
      renderFiles(true);
      return false;
    }
    // 分块发送：未确认的字节超过窗口就等 ack（背压——文件块和输入消息共用一条通道，不能把画面操作饿死）
    for (let offset = 0, seq = 0; offset < file.size; offset += FX.FILE_CHUNK_BYTES, seq++) {
      if (t.state !== 'sending') return true; // 被取消了（本地或电脑）
      while (!FX.maySend(t.acked, offset)) {
        await sleep(10);
        if (t.state !== 'sending') return true;
      }
      const slice = file.slice(offset, Math.min(file.size, offset + FX.FILE_CHUNK_BYTES));
      const bytes = new Uint8Array(await slice.arrayBuffer());
      if (!session.sendFile(FX.fileChunk(id, seq, FX.bytesToBase64url(bytes)))) {
        t.state = 'failed';
        t.error = '连接断了，文件没有传完';
        hint(t.error);
        renderFiles(true);
        return true;
      }
      t.progress = offset + bytes.length;
      noteProgress(t);
      renderFiles(false);
    }
    return true;
  }

  /** 取文件：让电脑弹文件选择框（v1 没有远程文件浏览器）。 */
  function fetchFromHost() {
    if (!session.hasFeature('files') || !fileSave) return;
    if (!session.sendFile({ type: 'file-pick' })) hint('发不出去：电脑暂停了远程控制');
  }

  // 电脑发来的文件消息（方向相反的那一半）：校验后按类型处理
  function onHostFile(raw) {
    const checked = FX.validateFileMessage(raw);
    if (!checked || !checked.ok) return;
    const m = checked.msg;
    if (m.type === 'file-offer') return beginIncoming(m);
    if (m.type === 'file-chunk') return incomingChunk(m);
    const t = transfers.get(m.id);
    if (!t) return; // 刚结束/刚取消的传输的尾巴：忽略
    if (m.type === 'file-ack' && t.direction === 'out') t.acked = Math.max(t.acked, m.bytes);
    else if (m.type === 'file-done' && t.direction === 'out' && t.state === 'sending') {
      t.state = 'done';
      t.savedName = m.name;
      finishTransfer(t, `已存到电脑的「下载/P2P Screen」：${m.name}`);
    } else if (m.type === 'file-error') {
      failTransfer(t, `电脑报错（${m.code}）：传输没有完成`);
    } else if (m.type === 'file-cancel') {
      failTransfer(t, '电脑取消了这次传输');
    }
  }

  /** 取文件流程：电脑对 file-pick 的回应。先在本机准备好保存位置（主进程建临时文件），再告诉电脑开始发。 */
  async function beginIncoming(m) {
    if (transfers.has(m.id)) return;
    if (transfers.size >= FX.MAX_ACTIVE_TOTAL) {
      session.sendFile(FX.fileError(m.id, 'busy'));
      hint('同时进行的文件传输太多了');
      return;
    }
    const t = { direction: 'in', id: m.id, name: m.name, size: m.size, progress: 0, state: 'receiving', error: '', savedName: '', samples: [], startedAt: Date.now() };
    let begun;
    try {
      begun = await fileSave.saveBegin(m.id, m.name, m.size);
    } catch {
      begun = { ok: false, code: 'io' };
    }
    if (!begun || !begun.ok) {
      const code = begun && begun.code ? begun.code : 'io';
      session.sendFile(FX.fileError(m.id, code));
      hint(code === 'unsupported' ? '这个目录存不了文件（试运行模式下没有指定下载目录）' : code === 'too-large' ? '文件超过 2 GiB，没有收' : '文件保存失败');
      return;
    }
    if (begun.name) t.name = begun.name; // 主进程消毒后的名字
    transfers.set(m.id, t);
    renderFiles(true);
    if (!session.sendFile(FX.fileAccept(m.id))) failTransfer(t, '连接断了，文件没有收完');
  }

  async function incomingChunk(m) {
    const t = transfers.get(m.id);
    if (!t || t.direction !== 'in' || t.state !== 'receiving') return; // 没接的（busy 被拒过的）：数据来了也不收
    const bytes = FX.base64urlToBytes(m.data);
    if (!bytes || bytes.length === 0) {
      fileSave.saveFail(m.id, 'bad-data').catch(() => {});
      failTransfer(t, '收到的数据不对，传输没有完成');
      session.sendFile(FX.fileError(m.id, 'bad-request'));
      return;
    }
    let saved;
    try {
      saved = await fileSave.saveData(m.id, bytes);
    } catch {
      saved = { ok: false, code: 'io' };
    }
    if (!saved || !saved.ok) {
      failTransfer(t, '文件保存失败');
      session.sendFile(FX.fileError(m.id, saved && saved.code ? saved.code : 'io'));
      return;
    }
    t.progress = saved.received;
    noteProgress(t);
    renderFiles(false);
    if (saved.received >= t.size) {
      let end;
      try {
        end = await fileSave.saveEnd(m.id);
      } catch {
        end = { ok: false };
      }
      if (end && end.ok) {
        t.state = 'done';
        t.savedName = end.name || t.name;
        session.sendFile(FX.fileDone(m.id, t.savedName));
        finishTransfer(t, `已存到「下载/P2P Screen」：${t.savedName}`);
      } else {
        failTransfer(t, '文件保存失败');
        session.sendFile(FX.fileError(m.id, 'io'));
      }
    }
  }

  // 速度：最近 3 秒的字节差（如实显示，不美化）
  function noteProgress(t) {
    const nowMs = Date.now();
    t.samples.push([nowMs, t.progress]);
    while (t.samples.length > 2 && nowMs - t.samples[0][0] > 3000) t.samples.shift();
  }
  function speedOf(t) {
    const s = t.samples;
    if (!s || s.length < 2) return 0;
    const [t0, b0] = s[0];
    const [t1, b1] = s[s.length - 1];
    const dt = (t1 - t0) / 1000;
    return dt > 0.2 ? Math.max(0, (b1 - b0) / dt) : 0;
  }

  function failTransfer(t, message) {
    if (t.state === 'done') return;
    t.state = 'failed';
    t.error = message;
    if (t.direction === 'in' && fileSave) fileSave.saveFail(t.id, 'failed').catch(() => {});
    if (t.direction === 'out') session.sendFile(FX.fileCancel(t.id));
    hint(message);
    renderFiles(true);
    setTimeout(() => {
      transfers.delete(t.id);
      renderFiles(true);
    }, 6000); // 失败的一行留 6 秒让人看清原因
  }
  function finishTransfer(t, message) {
    hint(message, 6000);
    renderFiles(true);
    setTimeout(() => {
      transfers.delete(t.id);
      renderFiles(true);
    }, 5000); // 完成的一行留 5 秒
  }
  function cancelTransfer(id) {
    const t = transfers.get(id);
    if (!t) return;
    if (t.direction === 'out' && t.state === 'sending') session.sendFile(FX.fileCancel(t.id));
    if (t.direction === 'in' && t.state === 'receiving') {
      if (fileSave) fileSave.saveFail(t.id, 'cancelled').catch(() => {});
      session.sendFile(FX.fileCancel(t.id));
    }
    t.state = 'cancelled';
    transfers.delete(id);
    renderFiles(true);
  }
  function cancelAllFiles(reason) {
    for (const t of [...transfers.values()]) {
      if (t.state !== 'sending' && t.state !== 'receiving') {
        transfers.delete(t.id);
        continue;
      }
      if (t.direction === 'out') session.sendFile(FX.fileCancel(t.id));
      if (t.direction === 'in' && fileSave) fileSave.saveFail(t.id, 'cancelled').catch(() => {});
      t.state = 'cancelled';
      t.error = reason || '传输已取消';
      transfers.delete(t.id);
    }
    renderFiles(true);
  }
  $('fetch-files').addEventListener('click', (ev) => {
    fetchFromHost();
    ev.currentTarget.blur();
  });

  // 失速看门狗：30 秒没有任何进展就取消（和电脑端一致的时长）
  setInterval(() => {
    const nowMs = Date.now();
    for (const t of [...transfers.values()]) {
      if (t.state !== 'sending' && t.state !== 'receiving') continue;
      const last = t.samples.length ? t.samples[t.samples.length - 1][0] : t.startedAt;
      if (nowMs - last > FX.STALL_TIMEOUT_MS) {
        if (t.direction === 'out') session.sendFile(FX.fileCancel(t.id));
        else {
          if (fileSave) fileSave.saveFail(t.id, 'stalled').catch(() => {});
          session.sendFile(FX.fileError(t.id, 'stalled'));
        }
        failTransfer(t, '传输没有进展，已取消');
      }
    }
  }, 5000);

  // ---- 拖进来：拖放事件（桌面端：preload 已把默认导航挡掉；网页版不声明 files，不接拖放，行为和以前一样） ----
  function canDropFiles() {
    const s = session.snapshot();
    return s.paired && s.features.includes('files') && s.inputOpen;
  }
  stage.addEventListener('dragenter', (ev) => {
    if (!canDropFiles() || !ev.dataTransfer || ![...(ev.dataTransfer.types || [])].includes('Files')) return;
    dragDepth += 1;
    dropVeil.hidden = false;
  });
  stage.addEventListener('dragover', (ev) => {
    if (!canDropFiles()) return; // 不 preventDefault：浏览器按默认处理（桌面端 preload 在窗口层挡掉导航）
    ev.preventDefault();
  });
  stage.addEventListener('dragleave', () => {
    dragDepth = Math.max(0, dragDepth - 1);
    if (dragDepth === 0) dropVeil.hidden = true;
  });
  stage.addEventListener('drop', (ev) => {
    dragDepth = 0;
    dropVeil.hidden = true;
    if (!canDropFiles()) return;
    ev.preventDefault();
    const files = ev.dataTransfer ? Array.from(ev.dataTransfer.files || []) : [];
    if (!files.length) return;
    for (const f of files.slice(0, FX.MAX_ACTIVE_TOTAL)) sendFileOut(f); // 一次拖来多个：并发发（上限内），电脑各自落盘
  });

  /** 传输列表。immediate=true 立刻重画；false = 一秒最多 10 次（块到得很密，不值得每块都重画）。 */
  function renderFiles(immediate) {
    if (!immediate) {
      const nowMs = Date.now();
      if (nowMs - lastFilesRender < 100) return;
      lastFilesRender = nowMs;
    }
    const items = [...transfers.values()];
    filesCard.hidden = items.length === 0;
    filesList.textContent = '';
    for (const t of items) {
      const row = document.createElement('div');
      row.className = 'file-row';
      row.dataset.id = t.id;
      const head = document.createElement('div');
      head.className = 'file-head';
      const name = document.createElement('span');
      name.className = 'file-name';
      name.textContent = `${t.direction === 'out' ? '→' : '←'} ${t.name}`;
      const info = document.createElement('span');
      info.className = 'file-info muted';
      const pct = t.size ? Math.min(100, Math.round((t.progress / t.size) * 100)) : 0;
      const speed = speedOf(t);
      info.textContent =
        t.state === 'done'
          ? `完成（${fmtBytes(t.size)}）`
          : t.state === 'failed'
            ? '失败'
            : t.state === 'cancelled'
              ? '已取消'
              : `${pct}% · ${fmtBytes(t.progress)} / ${fmtBytes(t.size)}${speed > 0 ? ` · ${fmtBytes(speed)}/s` : ''}`;
      head.appendChild(name);
      head.appendChild(info);
      const bar = document.createElement('div');
      bar.className = 'file-bar';
      const fill = document.createElement('div');
      fill.className = 'file-bar-fill' + (t.state === 'failed' ? ' bad' : t.state === 'done' ? ' good' : '');
      fill.style.width = (t.state === 'done' ? 100 : pct) + '%';
      bar.appendChild(fill);
      row.appendChild(head);
      row.appendChild(bar);
      if (t.state === 'sending' || t.state === 'receiving') {
        const cancel = document.createElement('button');
        cancel.type = 'button';
        cancel.className = 'file-cancel';
        cancel.textContent = '取消';
        cancel.addEventListener('click', () => cancelTransfer(t.id));
        row.appendChild(cancel);
      } else if (t.error) {
        const why = document.createElement('div');
        why.className = 'file-error muted';
        why.textContent = t.error;
        row.appendChild(why);
      }
      filesList.appendChild(row);
    }
  }

  // ---- 自动化测试用的入口（只读） ----
  async function nextFrame() {
    if (!video.videoWidth) throw new Error('还没有画面');
    if (typeof video.requestVideoFrameCallback === 'function') await Promise.race([new Promise((r) => video.requestVideoFrameCallback(() => r())), new Promise((r) => setTimeout(r, 1500))]);
  }
  async function sample() {
    await nextFrame();
    const canvas = document.createElement('canvas');
    canvas.width = video.videoWidth;
    canvas.height = video.videoHeight;
    const ctx = canvas.getContext('2d', { willReadFrequently: true });
    ctx.drawImage(video, 0, 0);
    const mean = (fx, fy) => {
      const r = Math.max(2, Math.round(canvas.width * 0.03));
      const x = Math.round(canvas.width * fx);
      const y = Math.round(canvas.height * fy);
      const data = ctx.getImageData(x - r, y - r, r * 2, r * 2).data;
      const sum = [0, 0, 0];
      for (let i = 0; i < data.length; i += 4) {
        sum[0] += data[i];
        sum[1] += data[i + 1];
        sum[2] += data[i + 2];
      }
      const n = data.length / 4;
      return sum.map((v) => Math.round(v / n));
    };
    const quality = video.getVideoPlaybackQuality ? video.getVideoPlaybackQuality() : null;
    return {
      width: canvas.width,
      height: canvas.height,
      frames: quality ? quality.totalVideoFrames : null,
      tl: mean(0.12, 0.15), tr: mean(0.88, 0.15), bl: mean(0.12, 0.7), br: mean(0.88, 0.7), center: mean(0.5, 0.47),
      marker: mean(0.5, 0.095),
    };
  }
  async function stats() {
    const pc = session.pc;
    if (!pc) return null;
    const out = {};
    const rows = await pc.getStats();
    rows.forEach((r) => {
      if (r.type === 'inbound-rtp' && r.kind === 'video') Object.assign(out, r);
      else if (r.type === 'candidate-pair' && r.nominated && r.state === 'succeeded') out.rttMs = r.currentRoundTripTime ? r.currentRoundTripTime * 1000 : null;
    });
    return out;
  }
  window.__view = {
    state() {
      const r = rect();
      const s = session.snapshot();
      return Object.assign(s, {
        view: Object.assign({}, view), collapsed, pressed: [...pressed], held: keys.heldKeys, latched: [...keys.latched], locked: [...keys.locked], physical: [...keys.physical],
        composing: ime.composing, imeCommits: ime.committed, counters: Object.assign({}, counters),
        rect: { left: r.left, top: r.top, width: r.width, height: r.height }, box: (() => { const b = stage.getBoundingClientRect(); return { left: b.left, top: b.top, width: b.width, height: b.height }; })(),
        video: { width: video.videoWidth, height: video.videoHeight, frames: video.getVideoPlaybackQuality ? video.getVideoPlaybackQuality().totalVideoFrames : null },
        viewport: { width: innerWidth, height: innerHeight }, fullscreen: !!document.fullscreenElement, keyboardLock: !!(navigator.keyboard && navigator.keyboard.lock), keyboardLockResult,
        focused: document.activeElement ? document.activeElement.id || document.activeElement.tagName : '', hint: $('hint').hidden ? '' : $('hint').textContent,
        qualityDisabled: $('quality').disabled, displayShown: !$('display-field').hidden,
        pasteCardOpen: !pasteCard.hidden, reconnectDisabled: $('reconnect').disabled, reconnectText: $('reconnect').textContent,
        codeFormShown: !$('pair-form').hidden, ovTitle: $('ov-title').textContent, ovText: $('ov-text').textContent,
        selfControl: selfLocked, selfCard: $('self-card').hidden ? '' : $('self-card').textContent.trim(), banner: $('banner').hidden ? '' : $('banner').textContent,
        echo: echo.snapshot(), search: location.search,
        clip: { bridge: deskClipOk, pollLast, lastFromHost, lastSentToHost, echoForMs: Math.max(0, echoUntil - Date.now()) },
      });
    },
    /** 页面试着发过的输入消息（最近 300 条）和会话真正发出去的消息类型。 */
    log() {
      return { viewLog: viewLog.slice(), sent: session.sent.slice(), sessionLines: session.logLines.slice(), clipboardHeld: clipboardHeld.slice(), clipboardHeldOnly: holdClipboard }; // clipboardHeldOnly：「剪贴板只记不发」现在是不是开着
    },
    /** 只给自动化测试用：之后剪贴板往来只记下来、不发出也不写入（log().clipboardHeld，收到电脑的带 ⇦ 前缀）。
     *  只能拦，不能多发。带参数可关（holdClipboard(false)），不带参数当开。 */
    holdClipboard(on) {
      holdClipboard = on === undefined ? true : !!on;
      return holdClipboard;
    },
    /** 文件传输的状态（第 9.4 节，只读）：每个传输的进度、两个方向都有。 */
    files() {
      return {
        desktopSave: !!fileSave,
        veilShown: !dropVeil.hidden,
        fetchShown: !$('fetch-files').hidden,
        transfers: [...transfers.values()].map((t) => ({ id: t.id, direction: t.direction, name: t.name, size: t.size, progress: t.progress, acked: t.acked || 0, state: t.state, savedName: t.savedName || '', error: t.error || '' })),
      };
    },
    sample,
    stats,
  };

  // ---- 开始 ----
  relayout();
  syncViewControls();
  const target = core.parseViewSearch(location.search, location.origin);
  // 地址里的房间和凭据读过一遍就够了：从地址栏和这一条历史记录里拿掉，不再留在浏览器的界面和记录里
  try {
    history.replaceState(null, '', location.pathname + location.hash);
  } catch {
    /* 有的内嵌浏览器不让改：地址照旧，别的不受影响 */
  }
  if (target.ok) session.connect(target);
  else session.setPhase('failed', target.message);
})();

// 协议第 11 节的按键名称表 → macOS 虚拟键码（US ANSI 布局）。
// 数值取自 SDK 头文件 HIToolbox.framework/Headers/Events.h 里的 kVK_* 常量
// （/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/...），与宿主 Swift 辅助进程使用的常量同源。
// 这张表用于在 JS 里校验按键名，并在测试里与辅助进程的 dry-run 输出交叉核对（test/unit/keys.test.js）。
(function (root, factory) {
  if (typeof module === 'object' && module.exports) module.exports = factory();
  else root.P2PSKeys = factory();
})(typeof self !== 'undefined' ? self : this, function () {
  'use strict';

  const KEY_CODES = Object.freeze({
    // 字母
    a: 0x00, b: 0x0b, c: 0x08, d: 0x02, e: 0x0e, f: 0x03, g: 0x05, h: 0x04, i: 0x22, j: 0x26, k: 0x28, l: 0x25, m: 0x2e, n: 0x2d, o: 0x1f, p: 0x23, q: 0x0c, r: 0x0f, s: 0x01, t: 0x11, u: 0x20, v: 0x09, w: 0x0d, x: 0x07, y: 0x10, z: 0x06,
    // 数字
    0: 0x1d, 1: 0x12, 2: 0x13, 3: 0x14, 4: 0x15, 5: 0x17, 6: 0x16, 7: 0x1a, 8: 0x1c, 9: 0x19,
    // 功能键
    f1: 0x7a, f2: 0x78, f3: 0x63, f4: 0x76, f5: 0x60, f6: 0x61, f7: 0x62, f8: 0x64, f9: 0x65, f10: 0x6d, f11: 0x67, f12: 0x6f,
    // 编辑与空白
    space: 0x31, enter: 0x24, tab: 0x30, backspace: 0x33, delete: 0x75, escape: 0x35, capslock: 0x39, insert: 0x72,
    // 方向与导航
    left: 0x7b, up: 0x7e, right: 0x7c, down: 0x7d, home: 0x73, end: 0x77, pageup: 0x74, pagedown: 0x79,
    // 符号键（US 布局的物理位置）
    backquote: 0x32, minus: 0x1b, equal: 0x18, bracketleft: 0x21, bracketright: 0x1e, backslash: 0x2a, semicolon: 0x29, quote: 0x27, comma: 0x2b, period: 0x2f, slash: 0x2c,
  });

  const KEY_NAMES = Object.freeze(Object.keys(KEY_CODES));

  function isKeyName(name) {
    return typeof name === 'string' && Object.prototype.hasOwnProperty.call(KEY_CODES, name);
  }

  return { KEY_CODES, KEY_NAMES, isKeyName };
});

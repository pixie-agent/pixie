// 按键名称 → macOS 虚拟键码（美式 US ANSI 布局）。与 PROTOCOL.md 第 11 节一一对应。
// JS 侧（src/shared/keys.js）有同样的表，测试会交叉校验两份表是否一致。

import Carbon.HIToolbox
import CoreGraphics
import Foundation

enum KeyMap {
    static let carrierReturn = CGKeyCode(kVK_Return)
    static let tab = CGKeyCode(kVK_Tab)
    /// Unicode 文本注入时借用的键码（字母 a 的位置），事件里真正起作用的是附带的 Unicode 字符串。
    static let unicodeCarrierKey = CGKeyCode(kVK_ANSI_A)
    /// 每段 Unicode 字符串的最大 UTF-16 长度。旧系统上 CGEvent 对长字符串支持不佳，按 20 分段。
    static let unicodeChunkSize = 20

    private static let k: (Int) -> CGKeyCode = { CGKeyCode($0) }

    static let table: [String: CGKeyCode] = [
        // 字母
        "a": k(kVK_ANSI_A), "s": k(kVK_ANSI_S), "d": k(kVK_ANSI_D), "f": k(kVK_ANSI_F), "h": k(kVK_ANSI_H),
        "g": k(kVK_ANSI_G), "z": k(kVK_ANSI_Z), "x": k(kVK_ANSI_X), "c": k(kVK_ANSI_C), "v": k(kVK_ANSI_V),
        "b": k(kVK_ANSI_B), "q": k(kVK_ANSI_Q), "w": k(kVK_ANSI_W), "e": k(kVK_ANSI_E), "r": k(kVK_ANSI_R),
        "y": k(kVK_ANSI_Y), "t": k(kVK_ANSI_T), "u": k(kVK_ANSI_U), "i": k(kVK_ANSI_I), "o": k(kVK_ANSI_O),
        "p": k(kVK_ANSI_P), "l": k(kVK_ANSI_L), "j": k(kVK_ANSI_J), "k": k(kVK_ANSI_K), "n": k(kVK_ANSI_N),
        "m": k(kVK_ANSI_M),
        // 数字
        "0": k(kVK_ANSI_0), "1": k(kVK_ANSI_1), "2": k(kVK_ANSI_2), "3": k(kVK_ANSI_3), "4": k(kVK_ANSI_4),
        "5": k(kVK_ANSI_5), "6": k(kVK_ANSI_6), "7": k(kVK_ANSI_7), "8": k(kVK_ANSI_8), "9": k(kVK_ANSI_9),
        // 功能键
        "f1": k(kVK_F1), "f2": k(kVK_F2), "f3": k(kVK_F3), "f4": k(kVK_F4), "f5": k(kVK_F5), "f6": k(kVK_F6),
        "f7": k(kVK_F7), "f8": k(kVK_F8), "f9": k(kVK_F9), "f10": k(kVK_F10), "f11": k(kVK_F11), "f12": k(kVK_F12),
        // 编辑与空白
        "space": k(kVK_Space), "enter": k(kVK_Return), "tab": k(kVK_Tab), "backspace": k(kVK_Delete),
        "delete": k(kVK_ForwardDelete), "escape": k(kVK_Escape), "capslock": k(kVK_CapsLock), "insert": k(kVK_Help),
        // 方向与导航
        "left": k(kVK_LeftArrow), "up": k(kVK_UpArrow), "right": k(kVK_RightArrow), "down": k(kVK_DownArrow),
        "home": k(kVK_Home), "end": k(kVK_End), "pageup": k(kVK_PageUp), "pagedown": k(kVK_PageDown),
        // 符号键（按 US 布局的物理位置）
        "backquote": k(kVK_ANSI_Grave), "minus": k(kVK_ANSI_Minus), "equal": k(kVK_ANSI_Equal),
        "bracketleft": k(kVK_ANSI_LeftBracket), "bracketright": k(kVK_ANSI_RightBracket),
        "backslash": k(kVK_ANSI_Backslash), "semicolon": k(kVK_ANSI_Semicolon), "quote": k(kVK_ANSI_Quote),
        "comma": k(kVK_ANSI_Comma), "period": k(kVK_ANSI_Period), "slash": k(kVK_ANSI_Slash),
    ]

    private static let modifiers: [Mod: CGKeyCode] = [
        .shift: k(kVK_Shift), .ctrl: k(kVK_Control), .alt: k(kVK_Option), .meta: k(kVK_Command),
    ]

    /// 按住时系统会自动重复的键。修饰键、功能键、Caps Lock、Esc、Help 不重复。
    private static let nonRepeating: Set<String> = [
        "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12",
        "capslock", "escape", "insert",
    ]

    private static let arrowKeys: Set<CGKeyCode> = [k(kVK_LeftArrow), k(kVK_UpArrow), k(kVK_RightArrow), k(kVK_DownArrow)]
    private static let fnKeys: Set<CGKeyCode> = Set((1...12).map { table["f\($0)"]! })
    private static let pseudoFnKeys: Set<CGKeyCode> = [k(kVK_Home), k(kVK_End), k(kVK_PageUp), k(kVK_PageDown), k(kVK_ForwardDelete)]

    static func keyCode(for name: String) -> CGKeyCode? { table[name] }

    static func name(for keyCode: CGKeyCode) -> String? {
        table.first { $0.value == keyCode }?.key
    }

    static func modifierKeyCode(_ m: Mod) -> CGKeyCode { modifiers[m]! }

    static func isRepeatable(_ name: String) -> Bool { !nonRepeating.contains(name) }

    /// 物理键盘发出这些键时会一并带上的标志位，这里模仿系统，让应用看到的事件和真实按键一致。
    static func extraFlags(_ keyCode: CGKeyCode) -> CGEventFlags? {
        if arrowKeys.contains(keyCode) { return .maskNumericPad }
        if fnKeys.contains(keyCode) || pseudoFnKeys.contains(keyCode) { return .maskSecondaryFn }
        if keyCode == table["capslock"] { return .maskAlphaShift }
        return nil
    }
}

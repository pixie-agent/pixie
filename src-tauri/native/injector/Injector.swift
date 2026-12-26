// P2P Screen 宿主辅助进程的核心：把宿主发来的操作转换成真实的 macOS 输入事件（CGEvent）。
//
// 设计要点：
// - 所有事件都用同一个「私有」事件源创建，修饰键标志显式设置，不和本地物理键盘状态混在一起。
// - 修饰键用引用计数管理：随消息的 mods、modifier 消息、按键/鼠标键的按住期都可以引用同一个修饰键，
//   只有最后一个引用消失时才真正松开。
// - 任何情况下都能 releaseAll：松开所有按键、鼠标键、修饰键（防止电脑卡键）。
// - dry-run 模式下照常构造 CGEvent 并回读字段用于校验，但从不 post。

import Foundation
import CoreGraphics
import ApplicationServices

enum Mod: String, CaseIterable {
    case shift
    case ctrl
    case alt
    case meta

    var flag: CGEventFlags {
        switch self {
        case .shift: return .maskShift
        case .ctrl: return .maskControl
        case .alt: return .maskAlternate
        case .meta: return .maskCommand
        }
    }

    static func named(_ name: String) -> Mod? { Mod(rawValue: name) }
}

enum MouseButton: Int, CaseIterable {
    case left = 0
    case right = 1
    case middle = 2

    var cg: CGMouseButton {
        self == .middle ? .center : CGMouseButton(rawValue: UInt32(rawValue))!
    }

    var name: String {
        switch self {
        case .left: return "left"
        case .right: return "right"
        case .middle: return "middle"
        }
    }

    static func named(_ name: String) -> MouseButton? { MouseButton(rawValue: ["left": 0, "right": 1, "middle": 2][name] ?? -1) }
}

enum ScrollUnit: String {
    case pixel
    case line
}

/// 从真实的 CGEvent 对象回读出来的描述，用于 dry-run 输出和测试。
enum EventRecord {
    static func typeName(_ t: CGEventType) -> String {
        switch t {
        case .mouseMoved: return "mouseMoved"
        case .leftMouseDown: return "leftMouseDown"
        case .leftMouseUp: return "leftMouseUp"
        case .leftMouseDragged: return "leftMouseDragged"
        case .rightMouseDown: return "rightMouseDown"
        case .rightMouseUp: return "rightMouseUp"
        case .rightMouseDragged: return "rightMouseDragged"
        case .otherMouseDown: return "middleMouseDown"
        case .otherMouseUp: return "middleMouseUp"
        case .otherMouseDragged: return "middleMouseDragged"
        case .keyDown: return "keyDown"
        case .keyUp: return "keyUp"
        case .flagsChanged: return "flagsChanged"
        case .scrollWheel: return "scrollWheel"
        default: return "other(\(t.rawValue))"
        }
    }

    static func flagNames(_ flags: CGEventFlags) -> [String] {
        var names: [String] = []
        if flags.contains(.maskShift) { names.append("shift") }
        if flags.contains(.maskControl) { names.append("ctrl") }
        if flags.contains(.maskAlternate) { names.append("alt") }
        if flags.contains(.maskCommand) { names.append("meta") }
        if flags.contains(.maskAlphaShift) { names.append("capslock") }
        if flags.contains(.maskSecondaryFn) { names.append("fn") }
        if flags.contains(.maskNumericPad) { names.append("numpad") }
        return names
    }

    static func describe(_ e: CGEvent) -> [String: Any] {
        var d: [String: Any] = ["type": typeName(e.type)]
        switch e.type {
        case .mouseMoved, .leftMouseDown, .leftMouseUp, .leftMouseDragged,
             .rightMouseDown, .rightMouseUp, .rightMouseDragged,
             .otherMouseDown, .otherMouseUp, .otherMouseDragged:
            let p = e.location
            d["x"] = Int(p.x.rounded())
            d["y"] = Int(p.y.rounded())
            if e.type != .mouseMoved {
                d["button"] = e.getIntegerValueField(.mouseEventButtonNumber)
                d["clickState"] = e.getIntegerValueField(.mouseEventClickState)
            }
        case .keyDown, .keyUp, .flagsChanged:
            d["keyCode"] = e.getIntegerValueField(.keyboardEventKeycode)
            if let s = unicodeString(e) { d["chars"] = s }
            // 自动重复的 keyDown 才有这一项（见 postKey 的 autorepeat）。
            if e.type == .keyDown, e.getIntegerValueField(.keyboardEventAutorepeat) != 0 { d["autorepeat"] = true }
        case .scrollWheel:
            // 落点也记下来：滚动发生在屏幕的哪里，测试和证据里要量得到（2026-12-26 之前不记，只能从源码推）。
            let p = e.location
            d["x"] = Int(p.x.rounded())
            d["y"] = Int(p.y.rounded())
            let continuous = e.getIntegerValueField(.scrollWheelEventIsContinuous) != 0
            d["unit"] = continuous ? "pixel" : "line"
            d["dx"] = e.getIntegerValueField(.scrollWheelEventPointDeltaAxis2)
            d["dy"] = e.getIntegerValueField(.scrollWheelEventPointDeltaAxis1)
            if !continuous {
                // 「行」为单位的事件：定点增量字段才是写入的行数（点增量是系统换算出来的）。
                d["lines"] = [e.getDoubleValueField(.scrollWheelEventFixedPtDeltaAxis2), e.getDoubleValueField(.scrollWheelEventFixedPtDeltaAxis1)]
            }
        default:
            break
        }
        d["flags"] = flagNames(e.flags)
        return d
    }

    private static func unicodeString(_ e: CGEvent) -> String? {
        var length = 0
        var buffer = [UniChar](repeating: 0, count: 256)
        e.keyboardGetUnicodeString(maxStringLength: buffer.count, actualStringLength: &length, unicodeString: &buffer)
        guard length > 0 else { return nil }
        return String(utf16CodeUnits: buffer, count: length)
    }
}

final class InputInjector {
    let dryRun: Bool
    /// 每个事件生成后都会回调：真实模式下投递，dry-run 模式下只记录。参数为（事件，描述）。
    var onEvent: ((CGEvent, [String: Any]) -> Void)?

    private let source = CGEventSource(stateID: .privateState)
    private var modRefs: [Mod: Int] = [:]
    private var stickyMods: Set<Mod> = []
    private var heldKeys: Set<CGKeyCode> = []
    private var keyMods: [CGKeyCode: [Mod]] = [:]
    private var heldButtons: Set<MouseButton> = []
    private var buttonOrder: [MouseButton] = []
    private var buttonCounts: [MouseButton: Int] = [:]
    /// 最近一次移动到的目标位置和那次移动的时刻。鼠标按下/松开和滚轮用它，见 anchorPosition()。
    private var lastTargetPos: CGPoint?
    private var lastMoveAt: Double = 0
    /// 移动之后这段时间内，鼠标键和滚轮事件沿用移动的目标位置（见 anchorPosition()）。
    private static let freshMoveMs: Double = 500
    private var buttonMods: [MouseButton: [Mod]] = [:]
    private var scrollRemainderX = 0.0
    private var scrollRemainderY = 0.0
    private var repeats: [(key: CGKeyCode, nextAt: Double)] = []
    private var displayUnion: CGRect = .zero
    private var displayUnionAt: Double = 0

    var repeatEnabled = true
    var scrollUnit: ScrollUnit = .pixel
    var scrollInverted = false
    var keyRepeat = (initialMs: 375, repeatMs: 90)

    static var now: Double { Date().timeIntervalSince1970 * 1000 }

    init(dryRun: Bool) {
        self.dryRun = dryRun
    }

    // MARK: - 查询

    var canPost: Bool {
        dryRun || CGPreflightPostEventAccess()
    }

    var hasHeldInput: Bool {
        !heldKeys.isEmpty || !heldButtons.isEmpty || !modRefs.isEmpty
    }

    func currentPosition() -> CGPoint {
        CGEvent(source: source)?.location ?? .zero
    }

    /// 当前指针位置。dry-run 下事件不会真的投递，所以返回模拟到的位置。
    func cursorPosition() -> CGPoint {
        (dryRun && lastTargetPos != nil) ? lastTargetPos! : currentPosition()
    }

    /// 鼠标键和滚轮事件应使用的位置。
    /// 刚移动过：事件可能还没被系统处理完，现读会得到旧位置，所以用移动的目标位置。
    /// 已过了一会儿：读指针的真实位置。本地用户动过鼠标时，点击落在指针现在所在的位置，
    /// 而不是上一次远程移动到的地方。
    private func anchorPosition() -> CGPoint {
        guard let target = lastTargetPos else { return currentPosition() }
        if dryRun || InputInjector.now - lastMoveAt <= Self.freshMoveMs { return target }
        return currentPosition()
    }

    func heldSnapshot() -> [String: Any] {
        let keys = heldKeys.sorted().map { KeyMap.name(for: $0) ?? "key\($0)" }
        let buttons = MouseButton.allCases.filter { heldButtons.contains($0) }.map { $0.name }
        let mods = Mod.allCases.filter { isPressed($0) }.map { $0.rawValue }
        return ["buttons": buttons, "keys": keys, "modifiers": mods]
    }

    // MARK: - 鼠标

    /// 绝对移动（点，全局坐标）。按住鼠标键时发送的是拖动事件。
    func move(x: Double, y: Double) throws {
        guard x.isFinite, y.isFinite else { throw InjectorError.invalidCoordinates }
        let p = clampToDisplays(CGPoint(x: x, y: y))
        lastTargetPos = p
        lastMoveAt = InputInjector.now
        postMouse(dragType(), button: buttonOrder.last ?? .left, location: p, clickState: 1)
    }

    /// 相对移动（点）。每次都读取指针的真实位置，避免本地用户动过鼠标后产生跳变。
    func moveRel(dx: Double, dy: Double) throws {
        guard dx.isFinite, dy.isFinite else { throw InjectorError.invalidCoordinates }
        // 真实运行时以指针现在的位置为准（用户可能在电脑上动过鼠标）；
        // dry-run 下事件不会真的投递，指针不会动，所以以上一次模拟到的位置为起点。
        let p = cursorPosition()
        let target = clampToDisplays(CGPoint(x: p.x + dx, y: p.y + dy))
        lastTargetPos = target
        lastMoveAt = InputInjector.now
        postMouse(dragType(), button: buttonOrder.last ?? .left, location: target, clickState: 1)
    }

    func button(_ button: MouseButton, down: Bool, count: Int, mods: [Mod]) throws {
        if down {
            guard !heldButtons.contains(button) else { return } // 重复的 down：忽略
            pressMods(mods)
            buttonMods[button] = mods
            heldButtons.insert(button)
            buttonOrder.append(button)
            buttonCounts[button] = max(1, min(count, 3))
            postMouse(downType(button), button: button, location: anchorPosition(), clickState: buttonCounts[button]!)
        } else {
            guard heldButtons.contains(button) else { return } // 没有配对的 up：忽略
            // 双击/三击时，松开事件要带上和按下时相同的点击次数，应用才能识别为连击。
            let clickState = buttonCounts.removeValue(forKey: button) ?? 1
            postMouse(upType(button), button: button, location: anchorPosition(), clickState: clickState)
            heldButtons.remove(button)
            buttonOrder.removeAll { $0 == button }
            releaseMods(buttonMods.removeValue(forKey: button) ?? [])
        }
    }

    private func dragType() -> CGEventType {
        guard let b = buttonOrder.last, heldButtons.contains(b) else { return .mouseMoved }
        switch b {
        case .left: return .leftMouseDragged
        case .right: return .rightMouseDragged
        case .middle: return .otherMouseDragged
        }
    }

    private func downType(_ b: MouseButton) -> CGEventType {
        switch b {
        case .left: return .leftMouseDown
        case .right: return .rightMouseDown
        case .middle: return .otherMouseDown
        }
    }

    private func upType(_ b: MouseButton) -> CGEventType {
        switch b {
        case .left: return .leftMouseUp
        case .right: return .rightMouseUp
        case .middle: return .otherMouseUp
        }
    }

    // MARK: - 滚轮

    /// dx / dy 是「内容」的位移（点）：dy > 0 内容向下移动。小数部分会累加，不会丢。
    func wheel(dx: Double, dy: Double, mods: [Mod]) throws {
        guard dx.isFinite, dy.isFinite else { throw InjectorError.invalidCoordinates }
        let sign = scrollInverted ? -1.0 : 1.0
        let tx = dx * sign + scrollRemainderX
        let ty = dy * sign + scrollRemainderY
        let ix = Int32(tx), iy = Int32(ty) // 向零截断
        scrollRemainderX = tx - Double(ix)
        scrollRemainderY = ty - Double(iy)
        guard ix != 0 || iy != 0 else { return }
        pressMods(mods)
        defer { releaseMods(mods) }
        guard let e = CGEvent(scrollWheelEvent2Source: source, units: scrollUnit == .line ? .line : .pixel,
                              wheelCount: 2, wheel1: iy, wheel2: ix, wheel3: 0) else { return }
        e.location = anchorPosition()
        e.flags = activeFlags()
        dispatch(e)
    }

    // MARK: - 按键

    func key(_ keyCode: CGKeyCode, down: Bool, mods: [Mod], repeatable: Bool) throws {
        if down {
            // 已经按住时再收到 down，相当于一次重复：只发 keyDown，不重复计算修饰键引用。
            let isRepeat = heldKeys.contains(keyCode)
            if !isRepeat {
                pressMods(mods)
                heldKeys.insert(keyCode)
                keyMods[keyCode] = mods
                if repeatEnabled && repeatable && keyRepeat.repeatMs > 0 {
                    repeats.append((keyCode, InputInjector.now + Double(keyRepeat.initialMs)))
                }
            }
            postKey(isDown: true, keyCode: keyCode, chars: nil, autorepeat: isRepeat)
        } else {
            guard heldKeys.contains(keyCode) else { return } // 没有配对的 up：忽略
            stopRepeat(keyCode)
            postKey(isDown: false, keyCode: keyCode, chars: nil)
            heldKeys.remove(keyCode)
            releaseMods(keyMods.removeValue(forKey: keyCode) ?? [])
        }
    }

    /// 粘滞修饰键：按住直到 down:false 或 releaseAll。
    func modifier(_ mod: Mod, down: Bool) {
        if down {
            guard !stickyMods.contains(mod) else { return }
            stickyMods.insert(mod)
            pressMods([mod])
        } else {
            guard stickyMods.contains(mod) else { return }
            stickyMods.remove(mod)
            releaseMods([mod])
        }
    }

    // MARK: - 文本

    /// text 命令里不该出现的字符（与协议 7.8、宿主的 protocol.cleanText 相同）：
    /// \t、\n、\r 以外的 C0 控制字符、DEL、C1 控制字符、U+202D / U+202E（双向覆盖）。
    /// 换行和制表符保留：它们会变成真实的回车键和 Tab 键，是输入多行文字时需要的。
    static func sanitizedText(_ input: String) -> String {
        var out = String.UnicodeScalarView()
        for scalar in input.unicodeScalars {
            let v = scalar.value
            let control = (v < 0x20 && v != 0x09 && v != 0x0A && v != 0x0D) || v == 0x7F || (v >= 0x80 && v <= 0x9F)
            if !control && v != 0x202D && v != 0x202E { out.append(scalar) }
        }
        return String(out)
    }

    /// 把 Unicode 文本原样注入。换行用回车键、制表符用 Tab 键，其余每段最多 20 个 UTF-16 单元且不拆开代理对。
    func text(_ input: String) throws {
        guard !input.isEmpty else { return }
        let units = Array(input.utf16)
        var chunk: [UniChar] = []
        func flush() {
            guard !chunk.isEmpty else { return }
            postKey(isDown: true, keyCode: KeyMap.unicodeCarrierKey, chars: chunk, flags: [])
            postKey(isDown: false, keyCode: KeyMap.unicodeCarrierKey, chars: chunk, flags: [])
            chunk.removeAll(keepingCapacity: true)
        }
        var i = 0
        while i < units.count {
            let u = units[i]
            if u == 0x0D { // CR / CRLF → 回车
                flush()
                tapPlainKey(KeyMap.carrierReturn)
                if i + 1 < units.count, units[i + 1] == 0x0A { i += 1 }
            } else if u == 0x0A {
                flush()
                tapPlainKey(KeyMap.carrierReturn)
            } else if u == 0x09 {
                flush()
                tapPlainKey(KeyMap.tab)
            } else if u >= 0xD800 && u <= 0xDBFF, i + 1 < units.count, units[i + 1] >= 0xDC00, units[i + 1] <= 0xDFFF {
                // 代理对（一个码点占两个单元）：整段放进去会超过上限时，先把前面的发出去，保证不拆开。
                if chunk.count + 2 > KeyMap.unicodeChunkSize { flush() }
                chunk.append(u)
                i += 1
                chunk.append(units[i])
                if chunk.count >= KeyMap.unicodeChunkSize { flush() }
            } else {
                chunk.append(u)
                if chunk.count >= KeyMap.unicodeChunkSize { flush() }
            }
            i += 1
        }
        flush()
    }

    /// 文本里的回车/制表符：不带修饰键、不计入按住状态的一次性按键。
    private func tapPlainKey(_ keyCode: CGKeyCode) {
        postKey(isDown: true, keyCode: keyCode, chars: nil, flags: [])
        postKey(isDown: false, keyCode: keyCode, chars: nil, flags: [])
    }

    // MARK: - 释放

    /// 强制松开指定的按键、鼠标键、修饰键，不管本进程有没有记录它们是按下的。
    /// 宿主在辅助进程崩溃后被换成新进程时用：旧进程没来得及松开，而新进程的账本是空的，
    /// 普通的 up 会被当成「没有配对的松开」忽略。顺序与 releaseAll 一致。
    @discardableResult
    func forceRelease(keys: [String], buttons: [String], modifiers: [String]) throws -> Int {
        var keyCodes: [CGKeyCode] = []
        for name in keys {
            guard let keyCode = KeyMap.keyCode(for: name) else { throw InjectorError.unknownKey }
            if !keyCodes.contains(keyCode) { keyCodes.append(keyCode) }
        }
        var mouseButtons: [MouseButton] = []
        for name in buttons {
            guard let b = MouseButton.named(name) else { throw InjectorError.unknownButton }
            if !mouseButtons.contains(b) { mouseButtons.append(b) }
        }
        var mods: [Mod] = []
        for name in modifiers {
            guard let m = Mod.named(name) else { throw InjectorError.unknownModifier }
            if !mods.contains(m) { mods.append(m) }
        }
        var count = 0
        for keyCode in keyCodes.sorted() {
            stopRepeat(keyCode)
            heldKeys.remove(keyCode)
            keyMods[keyCode] = nil
            postKey(isDown: false, keyCode: keyCode, chars: nil)
            count += 1
        }
        for b in mouseButtons.sorted(by: { $0.rawValue < $1.rawValue }) {
            let clickState = buttonCounts[b] ?? 1
            heldButtons.remove(b)
            buttonCounts[b] = nil
            buttonOrder.removeAll { $0 == b }
            buttonMods[b] = nil
            postMouse(upType(b), button: b, location: anchorPosition(), clickState: clickState)
            count += 1
        }
        // 修饰键的顺序与系统一致：先 shift 再 ctrl / option，最后 command。
        for m in [Mod.shift, .ctrl, .alt, .meta] where mods.contains(m) {
            modRefs[m] = nil
            stickyMods.remove(m)
            postKey(isDown: false, keyCode: KeyMap.modifierKeyCode(m), chars: nil)
            count += 1
        }
        return count
    }

    /// 松开本进程按住的一切。返回产生的事件数。
    @discardableResult
    func releaseAll() -> Int {
        var count = 0
        repeats.removeAll()
        for key in heldKeys.sorted() {
            postKey(isDown: false, keyCode: key, chars: nil)
            count += 1
        }
        heldKeys.removeAll()
        keyMods.removeAll()
        for b in heldButtons.sorted(by: { $0.rawValue < $1.rawValue }) {
            postMouse(upType(b), button: b, location: anchorPosition(), clickState: buttonCounts[b] ?? 1)
            count += 1
        }
        heldButtons.removeAll()
        buttonMods.removeAll()
        buttonCounts.removeAll()
        buttonOrder.removeAll()
        stickyMods.removeAll()
        // 修饰键最后松开，顺序与系统一致：先 shift 再 ctrl / option，最后 command。
        for m in [Mod.shift, .ctrl, .alt, .meta] where modRefs[m] != nil {
            modRefs[m] = nil
            postKey(isDown: false, keyCode: KeyMap.modifierKeyCode(m), chars: nil)
            count += 1
        }
        modRefs.removeAll()
        scrollRemainderX = 0
        scrollRemainderY = 0
        return count
    }

    // MARK: - 按键重复

    /// 最近一个到期的重复时刻（毫秒单调时钟）；没有则返回 nil。
    func nextRepeatDeadline() -> Double? {
        repeats.map { $0.nextAt }.min()
    }

    func fireDueRepeats(now: Double) {
        guard !repeats.isEmpty else { return }
        var kept: [(key: CGKeyCode, nextAt: Double)] = []
        for r in repeats {
            if r.nextAt <= now {
                postKey(isDown: true, keyCode: r.key, chars: nil, autorepeat: true)
                kept.append((r.key, now + Double(keyRepeat.repeatMs)))
            } else {
                kept.append(r)
            }
        }
        repeats = kept
    }

    private func stopRepeat(_ keyCode: CGKeyCode) {
        repeats.removeAll { $0.key == keyCode }
    }

    // MARK: - 修饰键引用计数

    private func isPressed(_ m: Mod) -> Bool {
        (modRefs[m] ?? 0) > 0
    }

    private func activeFlags() -> CGEventFlags {
        var flags = CGEventFlags()
        for m in Mod.allCases where isPressed(m) { flags.insert(m.flag) }
        return flags
    }

    private func pressMods(_ mods: [Mod]) {
        for m in mods { modRefs[m, default: 0] += 1 }
        for m in mods where modRefs[m] == 1 {
            postKey(isDown: true, keyCode: KeyMap.modifierKeyCode(m), chars: nil)
        }
    }

    private func releaseMods(_ mods: [Mod]) {
        for m in mods {
            let n = (modRefs[m] ?? 0) - 1
            if n > 0 {
                modRefs[m] = n
            } else {
                modRefs[m] = nil
                postKey(isDown: false, keyCode: KeyMap.modifierKeyCode(m), chars: nil)
            }
        }
    }

    // MARK: - 事件构造与投递

    private func clampToDisplays(_ p: CGPoint) -> CGPoint {
        if InputInjector.now - displayUnionAt > 2000 {
            displayUnion = Self.computeDisplayUnion()
            displayUnionAt = InputInjector.now
        }
        let r = displayUnion
        guard r.width > 0, r.height > 0 else { return CGPoint(x: p.x.rounded(), y: p.y.rounded()) }
        return CGPoint(x: min(max(p.x, r.minX), r.maxX - 1).rounded(),
                       y: min(max(p.y, r.minY), r.maxY - 1).rounded())
    }

    nonisolated static func computeDisplayUnion() -> CGRect {
        var ids = [CGDirectDisplayID](repeating: 0, count: 16)
        var count: UInt32 = 0
        guard CGGetActiveDisplayList(UInt32(ids.count), &ids, &count) == .success, count > 0 else {
            return CGDisplayBounds(CGMainDisplayID())
        }
        var r = CGRect.null
        for i in 0..<Int(count) { r = r.union(CGDisplayBounds(ids[i])) }
        return r
    }

    private func postMouse(_ type: CGEventType, button: MouseButton, location: CGPoint, clickState: Int) {
        guard let e = CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: location, mouseButton: button.cg) else { return }
        if type != .mouseMoved {
            e.setIntegerValueField(.mouseEventClickState, value: Int64(clickState))
        }
        if button == .middle {
            e.setIntegerValueField(.mouseEventButtonNumber, value: 2)
        }
        e.flags = activeFlags()
        dispatch(e)
    }

    /// flags 传 nil 表示使用当前按住的修饰键；文本注入显式传空，保证不带任何修饰键。
    /// autorepeat：自动重复产生的 keyDown 带上系统的「自动重复」标志（AppKit 的 isARepeat、网页的 KeyboardEvent.repeat），
    /// 应用据此知道这是按住不放产生的重复，快捷键、菜单不会把它当成新按的一次 —— 和物理键盘一样。
    /// 真实模式验证时发现：不带这个标志时，每一次重复在应用看来都是一次新的按键。
    private func postKey(isDown: Bool, keyCode: CGKeyCode, chars: [UniChar]?, flags explicitFlags: CGEventFlags? = nil, autorepeat: Bool = false) {
        guard let e = CGEvent(keyboardEventSource: source, virtualKey: keyCode, keyDown: isDown) else { return }
        var flags = explicitFlags ?? activeFlags()
        if explicitFlags == nil, let extra = KeyMap.extraFlags(keyCode) { flags.formUnion(extra) }
        e.flags = flags
        if autorepeat { e.setIntegerValueField(.keyboardEventAutorepeat, value: 1) }
        if let chars, !chars.isEmpty {
            chars.withUnsafeBufferPointer { buf in
                e.keyboardSetUnicodeString(stringLength: buf.count, unicodeString: buf.baseAddress)
            }
        }
        dispatch(e)
    }

    private func dispatch(_ e: CGEvent) {
        if dryRun {
            onEvent?(e, EventRecord.describe(e))
        } else {
            guard CGPreflightPostEventAccess() else { return }
            e.post(tap: .cghidEventTap)
            onEvent?(e, [:])
        }
    }
}

enum InjectorError: String, Error {
    case invalidCoordinates = "invalid-coordinates"
    case unknownKey = "unknown-key"
    case unknownButton = "unknown-button"
    case unknownModifier = "unknown-modifier"
    case textTooLong = "text-too-long"
}

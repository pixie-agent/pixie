// P2P Screen 宿主辅助进程：从 stdin 读取 JSON 行，转换成真实的 macOS 输入事件（CGEvent）。
//
// 用法：
//   p2ps-injector              交互模式（宿主启动后通过 stdin/stdout 通信）
//   p2ps-injector --dry-run    交互模式，但只构造事件、不投递（回包里带事件描述），用于测试
//   p2ps-injector --info       打印系统信息 JSON 后退出
//
// 协议（一行一个 JSON 对象）：
//   {"id":1,"op":"hello"}
//   {"id":2,"op":"move","x":100,"y":200}                         绝对移动，单位是点（全局坐标）
//   {"id":3,"op":"moveRel","dx":10,"dy":-5}                     相对移动，单位是点
//   {"id":4,"op":"button","button":"left","down":true,"count":1,"mods":["shift"]}
//   {"id":5,"op":"wheel","dx":0,"dy":-12.5,"mods":[]}           dx/dy 是内容位移（点）
//   {"id":6,"op":"key","key":"c","down":true,"mods":["meta"]}
//   {"id":7,"op":"modifier","mod":"meta","down":true}
//   {"id":8,"op":"text","text":"你好"}
//   {"id":9,"op":"release"}                                     松开本进程按住的一切
//   {"id":14,"op":"releaseKeys","keys":["c"],"buttons":["left"],"modifiers":["shift"]}   强制松开指定的键（不管本进程有没有记录）
//   {"id":10,"op":"hb"}                                         心跳（看门狗：按住输入时 3 秒收不到任何行就全部松开）
//   {"id":11,"op":"cursor"}                                     当前指针位置
//   {"id":12,"op":"requestAccess","screen":true,"accessibility":false}   触发系统授权弹窗（仅在用户主动点击时调用）
//   {"id":13,"op":"setConfig","repeatEnabled":false,"scrollUnit":"line","scrollInverted":false}
//   {"id":15,"op":"displays"}                                   重新读取显示器列表（显示器接入、移除、改分辨率之后）；
//                                                               回复里带 displays 和 mainDisplay，格式与 hello 的 info 里相同
//   {"id":16,"op":"focus"}                                      问一次键盘焦点；回复里带 focus: {"state":"text|other|unknown","secure":bool}
//   {"id":17,"op":"watchFocus","enabled":true}                  开始 / 停止跟踪焦点；回复里带此刻的 focus，
//                                                               之后焦点变了发 {"event":"focus","state":…,"secure":…}
//
// 焦点查询只读焦点元素的角色（见 Focus.swift），不读里面的文字或值。
// --dry-run 下不碰辅助功能 API：focus 一律回 unknown，watchFocus 什么都不做。
//
// 每条命令回一行：{"id":…,"ok":true,"events":[…],"held":{…}}。--dry-run 时 events 是本应投递的事件描述
// （从真实构造出的 CGEvent 对象回读），否则只给数量。
// 异步通知：{"event":"released","reason":"eof|signal|watchdog"}、{"event":"permissions",…}、{"event":"focus",…}
// stdin 关闭（宿主退出）或收到 SIGTERM/SIGINT/SIGHUP 时，立刻松开所有按下的鼠标键、按键、修饰键。

import Foundation
import CoreGraphics
import ApplicationServices

let appVersion = "0.1.0"
let arguments = CommandLine.arguments
let dryRun = arguments.contains("--dry-run")
let printInfo = arguments.contains("--info")

var injector: InputInjector! = InputInjector(dryRun: dryRun)
var pendingEvents: [[String: Any]] = []
// 键盘焦点跟踪（宿主 → 手机的 focus 消息）。--dry-run 下它永远不会被打开。
let focusWatcher = FocusWatcher()

func writeLine(_ data: Data) {
    data.withUnsafeBytes { buf in
        _ = write(1, buf.baseAddress, buf.count)
    }
}

func emit(_ obj: [String: Any]) {
    guard JSONSerialization.isValidJSONObject(obj),
          let data = try? JSONSerialization.data(withJSONObject: obj, options: [.withoutEscapingSlashes]) else { return }
    writeLine(data + Data([0x0A]))
}

func emitReleased(reason: String, count: Int) {
    emit(["event": "released", "reason": reason, "count": count, "held": injector.heldSnapshot()])
}

func handleTermination(_ sig: Int32) {
    let n = injector.releaseAll()
    emitReleased(reason: "signal", count: n)
    focusWatcher.shutdown() // 尽力替应用关掉自己打开的辅助功能树
    _exit(0)
}

signal(SIGTERM, handleTermination)
signal(SIGINT, handleTermination)
signal(SIGHUP, handleTermination)
signal(SIGPIPE, SIG_IGN)

var handlingLine = false

injector.onEvent = { _, record in
    if dryRun && !handlingLine {
        // 不是由某条命令触发的 events（目前只有按键自动重复）：立刻单独发一行，便于测试和日志。
        emit(["event": "async", "events": [record]])
    } else {
        pendingEvents.append(dryRun ? record : [:])
    }
}

if printInfo {
    emit(SystemInfo.snapshot(dryRun: dryRun, appVersion: appVersion))
    exit(0)
}

injector.repeatEnabled = true
let repeatSettings = SystemInfo.keyRepeatSettings()
injector.keyRepeat = (initialMs: repeatSettings["initialMs"] ?? 375, repeatMs: repeatSettings["repeatMs"] ?? 90)

// MARK: - JSON 取值

func jDouble(_ o: [String: Any], _ key: String) -> Double? {
    guard let v = o[key] else { return nil }
    if let d = v as? Double { return d.isFinite ? d : nil }
    if let n = v as? NSNumber { let d = n.doubleValue; return d.isFinite ? d : nil }
    if let s = v as? String, let d = Double(s) { return d.isFinite ? d : nil }
    return nil
}

func jBool(_ o: [String: Any], _ key: String) -> Bool? {
    if let b = o[key] as? Bool { return b }
    if let n = o[key] as? NSNumber { return n.boolValue }
    return nil
}

func jInt(_ o: [String: Any], _ key: String) -> Int? {
    if let i = o[key] as? Int { return i }
    if let n = o[key] as? NSNumber { return n.intValue }
    return nil
}

func jStringArray(_ o: [String: Any], _ key: String) -> [String] {
    (o[key] as? [String]) ?? []
}

func parseMods(_ o: [String: Any]) throws -> [Mod] {
    var mods: [Mod] = []
    for name in jStringArray(o, "mods") {
        guard let m = Mod.named(name) else { throw InjectorError.unknownModifier }
        if !mods.contains(m) { mods.append(m) }
    }
    return mods
}

// MARK: - 命令

func perform(_ o: [String: Any]) -> (ok: Bool, error: String?) {
    let op = o["op"] as? String ?? ""
    do {
        switch op {
        case "hello":
            return (true, nil)
        case "move":
            guard let x = jDouble(o, "x"), let y = jDouble(o, "y") else { return (false, "bad-arguments") }
            try injector.move(x: x, y: y)
        case "moveRel":
            guard let dx = jDouble(o, "dx"), let dy = jDouble(o, "dy") else { return (false, "bad-arguments") }
            try injector.moveRel(dx: dx, dy: dy)
        case "button":
            guard let name = o["button"] as? String, let button = MouseButton.named(name) else { return (false, "unknown-button") }
            guard let down = jBool(o, "down") else { return (false, "bad-arguments") }
            try injector.button(button, down: down, count: jInt(o, "count") ?? 1, mods: parseMods(o))
        case "wheel":
            try injector.wheel(dx: jDouble(o, "dx") ?? 0, dy: jDouble(o, "dy") ?? 0, mods: parseMods(o))
        case "key":
            guard let name = o["key"] as? String, let keyCode = KeyMap.keyCode(for: name) else { return (false, "unknown-key") }
            guard let down = jBool(o, "down") else { return (false, "bad-arguments") }
            try injector.key(keyCode, down: down, mods: parseMods(o), repeatable: KeyMap.isRepeatable(name))
        case "modifier":
            guard let name = o["mod"] as? String, let mod = Mod.named(name) else { return (false, "unknown-modifier") }
            guard let down = jBool(o, "down") else { return (false, "bad-arguments") }
            injector.modifier(mod, down: down)
        case "text":
            guard let text = o["text"] as? String else { return (false, "bad-arguments") }
            // 控制字符在协议层已经过滤过（协议 7.8）。这里是辅助进程自己的防线：即使调用方漏了，
            // 也不会把 Ctrl、Esc、方向键之类的控制字符当成按键敲进别人的窗口。
            let clean = InputInjector.sanitizedText(text)
            guard clean.utf16.count <= 2048 else { return (false, "text-too-long") }
            try injector.text(clean)
        case "release":
            injector.releaseAll()
        case "releaseKeys":
            guard (o["keys"] ?? o["buttons"] ?? o["modifiers"]) != nil else { return (false, "bad-arguments") }
            if ["keys", "buttons", "modifiers"].contains(where: { o[$0] != nil && !(o[$0] is [String]) }) { return (false, "bad-arguments") }
            try injector.forceRelease(keys: jStringArray(o, "keys"), buttons: jStringArray(o, "buttons"), modifiers: jStringArray(o, "modifiers"))
        case "hb":
            break
        case "cursor":
            return (true, nil)
        case "displays":
            return (true, nil)
        case "focus":
            return (true, nil)
        case "watchFocus":
            // 宿主只在有已配对的手机、并且没有暂停控制时才打开它。--dry-run 不碰辅助功能 API。
            guard let on = jBool(o, "enabled") else { return (false, "bad-arguments") }
            if !dryRun {
                if on { _ = focusWatcher.enable() } else { focusWatcher.disable() }
            }
        case "requestAccess":
            if jBool(o, "screen") == true { CGRequestScreenCaptureAccess() }
            if jBool(o, "accessibility") == true {
                let options = [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary
                _ = AXIsProcessTrustedWithOptions(options)
            }
        case "setConfig":
            if let v = jBool(o, "repeatEnabled") { injector.repeatEnabled = v }
            if let v = o["scrollUnit"] as? String, let unit = ScrollUnit(rawValue: v) { injector.scrollUnit = unit }
            if let v = jBool(o, "scrollInverted") { injector.scrollInverted = v }
            if let v = jInt(o, "repeatInitialMs") { injector.keyRepeat.initialMs = max(30, v) }
            if let v = jInt(o, "repeatMs") { injector.keyRepeat.repeatMs = max(15, v) }
            // 让 Chromium / Electron 应用打开辅助功能树（这样才读得到网页里的焦点元素）。默认关闭。
            if !dryRun, let v = jBool(o, "chromiumAccessibility") { focusWatcher.setChromiumAccessibility(v) }
        default:
            return (false, "unknown-op")
        }
        return (true, nil)
    } catch let e as InjectorError {
        return (false, e.rawValue)
    } catch {
        return (false, "internal-error")
    }
}

func handleLine(_ data: Data) {
    guard let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else {
        emit(["event": "error", "error": "bad-json"])
        return
    }
    pendingEvents.removeAll(keepingCapacity: true)
    handlingLine = true
    let result = perform(obj)
    handlingLine = false
    var reply: [String: Any] = ["id": obj["id"] ?? NSNull(), "ok": result.ok]
    if let error = result.error { reply["error"] = error }
    reply["held"] = injector.heldSnapshot()
    if dryRun {
        reply["events"] = pendingEvents
    } else {
        reply["posted"] = pendingEvents.count
    }
    switch obj["op"] as? String ?? "" {
    case "hello":
        reply["info"] = SystemInfo.snapshot(dryRun: dryRun, appVersion: appVersion)
    case "cursor":
        let p = injector.cursorPosition()
        reply["x"] = p.x
        reply["y"] = p.y
    case "displays":
        let list = SystemInfo.displays()
        reply["displays"] = list
        if let main = list.first(where: { ($0["main"] as? Bool) ?? false }) ?? list.first {
            reply["mainDisplay"] = main
        }
    case "focus", "watchFocus":
        reply["focus"] = (dryRun ? FocusSnapshot.unknown : focusWatcher.read()).json
    default:
        break
    }
    emit(reply)
}

// MARK: - 主循环

// 用 poll 同时等待 stdin 和定时任务（按键重复、看门狗、权限轮询）。
func runLoop() -> Never {
    var buffer = Data()
    var lastActivity = InputInjector.now
    var lastPermissionCheck = 0.0
    var lastPermissions: [String: Bool] = [:]
    let stdin: Int32 = 0

    func checkPermissions() {
        let now = InputInjector.now
        guard now - lastPermissionCheck >= 1900 else { return }
        lastPermissionCheck = now
        let current = SystemInfo.permissions()
        guard current != lastPermissions else { return }
        let first = lastPermissions.isEmpty
        lastPermissions = current
        if !first { emit(["event": "permissions"].merging(current) { _, new in new }) }
        if !first, !dryRun { focusWatcher.permissionChanged(current["accessibility"] == true) }
    }

    while true {
        var timeoutMs: Int32 = 2000 // 权限轮询间隔
        if let deadline = injector.nextRepeatDeadline() {
            timeoutMs = Int32(min(Double(timeoutMs), max(0, deadline - InputInjector.now).rounded(.up)))
        }
        if injector.hasHeldInput {
            let left = 3000 - (InputInjector.now - lastActivity)
            timeoutMs = Int32(min(Double(timeoutMs), max(0, left).rounded(.up)))
        }
        // 焦点跟踪：辅助功能线程的通知走 eventFd（没有在跟踪时是 -1，poll 会忽略）；定时任务是看最前面的应用换没换。
        if let focusTimeout = focusWatcher.timeoutMs {
            timeoutMs = Int32(min(Double(timeoutMs), Double(focusTimeout)))
        }
        var fds = [pollfd(fd: stdin, events: Int16(POLLIN), revents: 0),
                   pollfd(fd: focusWatcher.eventFd, events: Int16(POLLIN), revents: 0)]
        let ready = poll(&fds, 2, timeoutMs)
        if fds[1].revents & Int16(POLLIN) != 0 { focusWatcher.notified() }
        if ready > 0, fds[0].revents & Int16(POLLIN) != 0 {
            var chunk = [UInt8](repeating: 0, count: 65536)
            let n = chunk.withUnsafeMutableBytes { read(stdin, $0.baseAddress, $0.count) }
            if n < 0 {
                if errno == EINTR { continue }
                break
            }
            if n == 0 { break } // 宿主退出：stdin 关闭
            lastActivity = InputInjector.now
            buffer.append(chunk, count: n)
            while let newline = buffer.firstIndex(of: 0x0A) {
                let line = buffer.subdata(in: buffer.startIndex..<newline)
                buffer.removeSubrange(buffer.startIndex...newline)
                if !line.isEmpty { handleLine(line) }
            }
            if buffer.count > 1_048_576 { buffer.removeAll(keepingCapacity: false) } // 防御：单行异常长
            checkPermissions()
        } else if ready == 0 {
            focusWatcher.tick()
            let now = InputInjector.now
            injector.fireDueRepeats(now: now)
            if injector.hasHeldInput, now - lastActivity > 3000 {
                let count = injector.releaseAll()
                emitReleased(reason: "watchdog", count: count)
            }
            checkPermissions()
        } else if ready < 0, errno != EINTR {
            break
        }
        // ready > 0 但 stdin 没有数据：只有焦点通知到了，上面已经处理。
    }
    let count = injector.releaseAll()
    emitReleased(reason: "eof", count: count)
    focusWatcher.shutdown() // 替应用关掉自己打开的辅助功能树
    exit(0)
}

runLoop()

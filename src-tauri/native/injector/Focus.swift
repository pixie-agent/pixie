// 键盘焦点在哪里：宿主 → 手机的 focus 消息（PROTOCOL.md 第 8.7 节）。
//
// 只回答一个问题：最前面的应用里，键盘焦点是不是落在一个能输入文字的控件上，是不是密码框。
//
// **只读焦点元素的角色（kAXRoleAttribute、kAXSubroleAttribute）和「是不是密码框」（AXSecureTextField）。
// 不读、也不传回焦点元素里的任何文字或值。** 这个文件里不许出现 kAXValueAttribute、kAXTitleAttribute、
// kAXSelectedTextAttribute 这些会读到内容的属性；test/unit/helper.test.js 每次都会检查。
//
// 怎么找焦点元素：系统级的 AXUIElement（AXUIElementCreateSystemWide）在这种命令行辅助进程里用不了——
// 焦点应用和焦点元素一律立刻返回 kAXErrorCannotComplete（2026-12-22 实测，要先把它注册成 GUI 应用才行）。
// 所以改问「最前面的应用」自己：NSWorkspace 给出最前面应用的 pid，再用 AXUIElementCreateApplication(pid)
// 读它的 kAXFocusedUIElementAttribute。两者是一个意思：系统级的焦点元素就是最前面应用的焦点元素。
//
// 判不了的一律报 unknown：没有「辅助功能」权限、最前面的应用不回应或者没有焦点元素、读不到角色。
// Chromium / Electron 应用默认不暴露网页里的焦点元素（读焦点元素返回 noValue），所以是 unknown。
// 宿主可以打开 helper.chromiumAccessibility：对这样的应用设 AXManualAccessibility = true（Chromium 专门给
// 辅助工具留的开关，VoiceOver 用的是另一个 AXEnhancedUserInterface），它就建出自己的辅助功能树，之后能判断。
// 打开它会让那个应用多占一些内存和 CPU，所以默认关闭。
//
// 什么时候读：宿主（watchFocus）说有已配对的手机、并且没有暂停控制时才跟踪，其余时候这里什么都不做。
// 跟踪期间最前面应用的焦点变化由 AXObserver 的通知触发（在一条自己的线程上等，不占主循环）；
// 换应用靠每 0.5 秒看一次最前面的 pid；应用上建不了监听器、或者刚让它打开辅助功能树时才按 0.2 秒轮询。
// 状态变了（文字输入控件 ↔ 其它，或者是不是密码框变了）才发一行 {"event":"focus",…}。
//
// --dry-run 下不碰辅助功能 API：focus 一律回 unknown，watchFocus 什么都不做。

import Foundation
import AppKit
import ApplicationServices

/// 键盘焦点的三种状态。
enum FocusKind: String {
    /// 文字输入控件：文本框、文本区域、密码框、搜索框、组合框。
    case text
    /// 焦点在别处：按钮、列表、窗口本身、网页里没有获得焦点的元素……
    case other
    /// 判不了。
    case unknown
}

struct FocusSnapshot: Equatable {
    var kind: FocusKind
    var secure: Bool
    /// 焦点元素所在的进程；不知道是哪个应用时是 -1。只在辅助进程内部用，不发给宿主。
    var pid: pid_t

    static let unknown = FocusSnapshot(kind: .unknown, secure: false, pid: -1)

    /// 发给宿主的两个字段。
    var json: [String: Any] { ["state": kind.rawValue, "secure": secure] }
}

final class FocusWatcher {
    /// 这个辅助进程支持焦点查询（写在 hello 的 info 里）。
    static let supported = true

    /// 算文字输入控件的角色。
    private static let textRoles: Set<String> = ["AXTextField", "AXTextArea", "AXComboBox", "AXSecureTextField", "AXSearchField"]
    /// 读不到角色时也算判不了的角色。
    private static let unreadableRoles: Set<String> = ["AXUnknown", "AXApplication"]
    /// 最前面的应用不回应时，一次访问最多等多久（秒）。正常的应用一次访问不到 1 毫秒。
    private static let messagingTimeout: Float = 0.1
    /// 每隔多久（秒）看一次最前面的应用换没换。
    private static let appCheckInterval = 0.5
    /// 轮询（建不了监听器、等 Chromium 建辅助功能树）的间隔（秒）。
    private static let pollInterval = 0.2
    /// 让 Chromium 打开辅助功能树之后最多再轮询多久（秒）：实测 1 秒多就能读到，这里留足余量。
    private static let warmupLimit = 4.0

    private let lock = NSLock()
    private let ready = DispatchSemaphore(value: 0)
    private let workspace = NSWorkspace.shared
    private var thread: Thread?

    // 下面五项两条线程都会碰，读写都拿着 lock。
    private var wakeSource: CFRunLoopSource?
    private var threadLoop: CFRunLoop?
    private var wantedPid: pid_t = -1
    private var observedPid: pid_t = -1
    private var hasObserver = false
    // 只在辅助功能线程上用。
    private var observer: AXObserver?
    private var observerSource: CFRunLoopSource?

    // 以下几项只由主线程（主循环）读写。
    private(set) var enabled = false
    private var trusted = false
    private var eventReadFd: Int32 = -1
    private var eventWriteFd: Int32 = -1
    private var releasing = false
    private var reportedKind: FocusKind?
    private var reportedSecure = false
    private var nextAppCheck = 0.0
    /// 下一次轮询的时刻；0 表示现在不用轮询。
    private var nextPoll = 0.0
    /// 等到什么时候让 Chromium 把辅助功能树建好；0 表示没在等。
    private var warmupUntil = 0.0
    private var chromiumAccessibility = false
    /// 这个应用能不能打开辅助功能树、有没有去看过。
    private var inspectedPids: Set<pid_t> = []
    /// 这个辅助进程亲手打开了辅助功能树的进程：停止跟踪和退出时替它们关上。
    private var requestedPids: Set<pid_t> = []

    private func now() -> Double { Date().timeIntervalSince1970 }

    private func observedState() -> (pid: pid_t, hasObserver: Bool) {
        lock.lock()
        defer { lock.unlock() }
        return (observedPid, hasObserver)
    }

    // MARK: - 对外（都在主线程上）

    /** 主循环 poll 用的文件描述符；没有在跟踪时是 -1（poll 会忽略）。 */
    var eventFd: Int32 { enabled ? eventReadFd : -1 }

    /** 主循环最多过多久要调一次 tick()（毫秒）；不需要时是 nil。 */
    var timeoutMs: Int32? {
        guard enabled, trusted else { return nil }
        var next = nextAppCheck
        if nextPoll > 0 { next = min(next, nextPoll) }
        return Int32(max(0, (next - now()) * 1000).rounded(.up))
    }

    /** 开始跟踪。返回此刻的焦点状态（不单独发事件，宿主自己把它发给手机）。 */
    func enable() -> FocusSnapshot {
        if eventReadFd < 0 { openEventPipe() }
        enabled = true
        trusted = AXIsProcessTrusted()
        reportedKind = nil
        nextAppCheck = now() + Self.appCheckInterval
        guard trusted else { return .unknown }
        startObserverThread()
        return refreshNow()
    }

    /** 停止跟踪：不再发事件，忘掉上一份状态；替应用关掉自己打开的辅助功能树。 */
    func disable() {
        enabled = false
        reportedKind = nil
        nextPoll = 0
        warmupUntil = 0
        releaseRequested()
        observe(-1)
    }

    /** 宿主问一次焦点状态。回复给它，同时记成「已经报告过的」，之后同一个状态不会再发事件。 */
    func read() -> FocusSnapshot {
        guard enabled, trusted else { return .unknown }
        return refreshNow()
    }

    /** 主循环：辅助功能线程发来了通知（焦点变了）。和上一次报告的不一样才发事件。 */
    func notified() {
        drainEventPipe()
        guard enabled, trusted else { return }
        publish(readFocus())
    }

    /** 主循环的定时任务：看最前面的应用换没换，必要时读一次焦点。 */
    func tick() {
        guard enabled, trusted else { return }
        let t = now()
        let appDue = t >= nextAppCheck
        if appDue { nextAppCheck = t + Self.appCheckInterval }
        if warmupUntil > 0 && t >= warmupUntil { warmupUntil = 0 } // 等 Chromium 等够了
        let (observed, hasListener) = observedState()
        // 只能靠轮询的两种情况：刚让 Chromium 打开辅助功能树、还没读到；这个应用上建不了监听器。
        let polling = warmupUntil > 0 || (observed >= 0 && !hasListener)
        let pollDue = nextPoll > 0 && t >= nextPoll
        if !polling {
            nextPoll = 0
        } else if appDue || pollDue {
            nextPoll = t + Self.pollInterval
        }
        guard appDue || pollDue else { return }
        let front = frontmostPid()
        guard front != observed || pollDue || (appDue && !hasListener) else { return }
        publish(readFocus(front))
    }

    /** 「辅助功能」权限变了（主循环每 2 秒查一次权限）。 */
    func permissionChanged(_ isTrusted: Bool) {
        guard enabled, isTrusted != trusted else { return }
        trusted = isTrusted
        if !isTrusted {
            observe(-1)
            publish(.unknown)
            return
        }
        startObserverThread()
        reportedKind = nil // 重新报告一次当前的状态
        publish(refreshNow())
    }

    func setChromiumAccessibility(_ on: Bool) {
        if chromiumAccessibility == on { return }
        chromiumAccessibility = on
        if !on {
            warmupUntil = 0
            releaseRequested()
        }
    }

    /** 辅助进程退出之前：替应用关掉自己打开的辅助功能树。 */
    func shutdown() {
        enabled = false
        releaseRequested()
    }

    // MARK: - 读焦点

    /** 读一次并把结果记成已经报告过的（不发事件）：宿主显式问的那一次。通知和轮询走 publish。 */
    private func refreshNow(front: pid_t = -1) -> FocusSnapshot {
        let snapshot = readFocus(front)
        reportedKind = snapshot.kind
        reportedSecure = snapshot.secure
        return snapshot
    }

    /** 状态和上一次报告的不一样才发事件。 */
    private func publish(_ snapshot: FocusSnapshot) {
        guard reportedKind != snapshot.kind || reportedSecure != snapshot.secure else { return }
        reportedKind = snapshot.kind
        reportedSecure = snapshot.secure
        var event = snapshot.json
        event["event"] = "focus"
        emit(event)
    }

    private func frontmostPid() -> pid_t {
        workspace.frontmostApplication?.processIdentifier ?? -1
    }

    /**
     * 最前面的应用里，键盘焦点在哪。只访问三个属性：角色、子角色、是不是密码框。
     * @param front 最前面的应用；还不知道时传 -1，这里再查。
     */
    func readFocus(_ front: pid_t = -1) -> FocusSnapshot {
        let pid = front >= 0 ? front : frontmostPid()
        guard pid >= 0 else { return .unknown }
        let unknown = FocusSnapshot(kind: .unknown, secure: false, pid: pid)
        observe(pid)
        let application = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(application, Self.messagingTimeout)
        var value: AnyObject?
        let err = AXUIElementCopyAttributeValue(application, kAXFocusedUIElementAttribute as CFString, &value)
        guard err == .success, let focused = value else {
            if err == .apiDisabled { trusted = false }
            if err == .noValue { requestAccessibility(application, pid) }
            return unknown
        }
        let snapshot = Self.classify(role: Self.string(focused as! AXUIElement, kAXRoleAttribute),
                                     subrole: Self.string(focused as! AXUIElement, kAXSubroleAttribute),
                                     secureFlag: Self.flag(focused as! AXUIElement, "AXSecureTextField"),
                                     pid: pid)
        if snapshot.kind != .unknown && warmupUntil > 0 { warmupUntil = 0 } // 等的东西读到了
        return snapshot
    }

    private static func string(_ element: AXUIElement, _ attribute: String) -> String? {
        var value: AnyObject?
        guard AXUIElementCopyAttributeValue(element, attribute as CFString, &value) == .success, let text = value as? String, !text.isEmpty else { return nil }
        return text
    }

    private static func flag(_ element: AXUIElement, _ attribute: String) -> Bool? {
        var value: AnyObject?
        guard AXUIElementCopyAttributeValue(element, attribute as CFString, &value) == .success, let flag = value as? Bool else { return nil }
        return flag
    }

    /** 角色 → 状态。读不到角色、或者角色是「未知 / 应用本身」时判不了。 */
    static func classify(role: String?, subrole: String?, secureFlag: Bool?, pid: pid_t) -> FocusSnapshot {
        guard let role = role, !unreadableRoles.contains(role) else { return FocusSnapshot(kind: .unknown, secure: false, pid: pid) }
        let secure = role == "AXSecureTextField" || subrole == "AXSecureTextField" || secureFlag == true
        return FocusSnapshot(kind: textRoles.contains(role) ? .text : .other, secure: secure, pid: pid)
    }

    // MARK: - 让 Chromium / Electron 打开辅助功能树（可选）

    /** 这个应用读不到焦点元素（noValue）时调用。只对认 AXManualAccessibility 的应用有效。 */
    private func requestAccessibility(_ application: AXUIElement, _ pid: pid_t) {
        guard chromiumAccessibility, !inspectedPids.contains(pid) else { return }
        inspectedPids.insert(pid)
        let attribute = "AXManualAccessibility" as CFString
        var settable = DarwinBoolean(false)
        guard AXUIElementIsAttributeSettable(application, attribute, &settable) == .success, settable.boolValue else { return }
        // 已经是开着的（别的辅助工具打开的）：不碰它，之后也不去关。
        if Self.flag(application, "AXManualAccessibility") == true { return }
        guard AXUIElementSetAttributeValue(application, attribute, kCFBooleanTrue) == .success else { return }
        requestedPids.insert(pid)
        warmupUntil = now() + Self.warmupLimit
        nextPoll = now() + Self.pollInterval
    }

    /** 替自己打开过辅助功能树的进程把它关上。别的辅助工具打开的不动。
     * 退出信号的处理函数里也会调它（进程收到 SIGTERM 就直接退出了，来不及走 stdin 关闭那条路）：
     * 所以这里不拿 lock；正在关的时候又被调一次（信号恰好打断了它）就直接返回。 */
    private func releaseRequested() {
        guard !releasing else { return }
        releasing = true
        defer { releasing = false }
        let pids = requestedPids
        requestedPids.removeAll()
        inspectedPids.removeAll()
        for pid in pids {
            let application = AXUIElementCreateApplication(pid)
            AXUIElementSetMessagingTimeout(application, Self.messagingTimeout)
            AXUIElementSetAttributeValue(application, "AXManualAccessibility" as CFString, kCFBooleanFalse)
        }
    }

    // MARK: - 辅助功能线程：等焦点变化的通知

    private static let focusChanged: AXObserverCallbackWithInfo = { _, _, _, _, info in
        guard let info = info else { return }
        Unmanaged<FocusWatcher>.fromOpaque(info).takeUnretainedValue().signalChanged()
    }

    private func signalChanged() {
        // 非阻塞的管道：主循环还没读走的那一字节已经在里面了，写不进去也不丢东西。
        _ = write(eventWriteFd, "n", 1)
    }

    private func openEventPipe() {
        var fds: [Int32] = [-1, -1]
        guard pipe(&fds) == 0 else { return }
        for fd in fds { _ = fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK) }
        eventReadFd = fds[0]
        eventWriteFd = fds[1]
    }

    private func drainEventPipe() {
        var buffer = [UInt8](repeating: 0, count: 64)
        while Darwin.read(eventReadFd, &buffer, buffer.count) > 0 {}
    }

    private func startObserverThread() {
        if thread != nil { return }
        let t = Thread { [self] in observerThreadMain() }
        t.name = "focus-observer"
        t.start()
        thread = t
        ready.wait()
    }

    private func observerThreadMain() {
        // 退出的信号只让主线程处理（它的处理函数要松开按住的键）；这条线程挡掉它们。
        var set = sigset_t()
        sigemptyset(&set)
        sigaddset(&set, SIGTERM)
        sigaddset(&set, SIGINT)
        sigaddset(&set, SIGHUP)
        pthread_sigmask(SIG_BLOCK, &set, nil)
        let runLoop = CFRunLoopGetCurrent()
        var context = CFRunLoopSourceContext()
        context.version = 0
        context.info = Unmanaged.passUnretained(self).toOpaque()
        context.perform = { info in
            guard let info = info else { return }
            Unmanaged<FocusWatcher>.fromOpaque(info).takeUnretainedValue().applyWanted()
        }
        let source = CFRunLoopSourceCreate(kCFAllocatorDefault, 0, &context)
        CFRunLoopAddSource(runLoop, source, .defaultMode)
        lock.lock()
        wakeSource = source
        threadLoop = runLoop
        lock.unlock()
        ready.signal()
        CFRunLoopRun()
    }

    /** 改成监听 pid 这个应用（-1 = 不监听）。任何时候都可以调；真正换监听器在辅助功能线程上做。 */
    private func observe(_ pid: pid_t) {
        lock.lock()
        let changed = wantedPid != pid
        wantedPid = pid
        let (source, loop) = (wakeSource, threadLoop)
        lock.unlock()
        guard changed, let source = source, let loop = loop else { return }
        CFRunLoopSourceSignal(source)
        CFRunLoopWakeUp(loop)
    }

    /** 只在辅助功能线程上执行：换成监听 wantedPid 那个应用。 */
    private func applyWanted() {
        lock.lock()
        let pid = wantedPid
        lock.unlock()
        let runLoop = CFRunLoopGetCurrent()
        if let old = observerSource {
            CFRunLoopRemoveSource(runLoop, old, .defaultMode)
            observer = nil
            observerSource = nil
        }
        var created: AXObserver?
        var listening = false
        var source: CFRunLoopSource?
        if pid >= 0, AXObserverCreateWithInfoCallback(pid, Self.focusChanged, &created) == .success, let observer = created {
            let application = AXUIElementCreateApplication(pid)
            AXUIElementSetMessagingTimeout(application, Self.messagingTimeout)
            let refcon = Unmanaged.passUnretained(self).toOpaque()
            let a = AXObserverAddNotification(observer, application, kAXFocusedUIElementChangedNotification as CFString, refcon)
            let b = AXObserverAddNotification(observer, application, kAXFocusedWindowChangedNotification as CFString, refcon)
            // 一个应用只支持其中一种时也够用；两种都加不上就当作没有监听器（主循环会改成轮询）。
            if a == .success || b == .success {
                source = AXObserverGetRunLoopSource(observer)
                CFRunLoopAddSource(runLoop, source!, .defaultMode)
                self.observer = observer
                listening = true
            }
        }
        lock.lock()
        observerSource = source
        observedPid = pid
        hasObserver = listening
        lock.unlock()
    }
}

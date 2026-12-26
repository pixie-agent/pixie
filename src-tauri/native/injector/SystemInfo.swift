// 系统信息：权限状态、显示器、启动链（用于告诉用户该给哪个应用授权）、系统偏好。

import Foundation
import AppKit
import ApplicationServices
import CoreGraphics

enum SystemInfo {
    static func permissions() -> [String: Bool] {
        [
            "screenCapture": CGPreflightScreenCaptureAccess(),
            "accessibility": AXIsProcessTrusted(),
            "postEvent": CGPreflightPostEventAccess(),
        ]
    }

    /// 显示器列表，坐标一律用 CG 的全局坐标系（主显示器左上角为原点，y 向下），单位是点。主显示器排第一。
    static func displays() -> [[String: Any]] {
        var ids = [CGDirectDisplayID](repeating: 0, count: 16)
        var count: UInt32 = 0
        guard CGGetActiveDisplayList(UInt32(ids.count), &ids, &count) == .success, count > 0 else { return [] }
        let mainID = CGMainDisplayID()
        var result: [[String: Any]] = []
        for i in 0..<Int(count) {
            let id = ids[i]
            let bounds = CGDisplayBounds(id)
            guard let mode = CGDisplayCopyDisplayMode(id) else { continue }
            let pixelWidth = Double(mode.pixelWidth)
            let pixelHeight = Double(mode.pixelHeight)
            var name = ""
            for screen in NSScreen.screens {
                let number = (screen.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.uint32Value
                if number == id { name = screen.localizedName; break }
            }
            result.append([
                "id": Int(id),
                "name": name,
                "x": bounds.origin.x,
                "y": bounds.origin.y,
                "width": bounds.size.width,
                "height": bounds.size.height,
                "pixelWidth": pixelWidth,
                "pixelHeight": pixelHeight,
                "scale": bounds.size.width > 0 ? (pixelWidth / bounds.size.width).rounded(toPlaces: 3) : 1.0,
                "main": id == mainID,
            ])
        }
        result.sort { a, b in
            let am = a["main"] as? Bool ?? false, bm = b["main"] as? Bool ?? false
            if am != bm { return am }
            return (a["id"] as? Int ?? 0) < (b["id"] as? Int ?? 0)
        }
        for i in result.indices { result[i]["index"] = i }
        return result
    }

    // MARK: - 启动链

    struct ProcessEntry {
        let pid: pid_t
        let ppid: pid_t
        let path: String
        let bundlePath: String?
        let bundleName: String?
        let bundleID: String?
    }

    /// 从本进程一路向上到 launchd 的祖先进程。
    static func launchChain() -> [ProcessEntry] {
        var chain: [ProcessEntry] = []
        var pid: pid_t = getpid()
        for _ in 0..<24 {
            var mib: [Int32] = [CTL_KERN, KERN_PROC, KERN_PROC_PID, pid]
            var info = kinfo_proc()
            var length = MemoryLayout<kinfo_proc>.stride
            guard sysctl(&mib, UInt32(mib.count), &info, &length, nil, 0) == 0 else { break }
            let parent: pid_t = info.kp_eproc.e_ppid
            var buffer = [CChar](repeating: 0, count: 4096)
            let n = proc_pidpath(pid, &buffer, UInt32(buffer.count))
            let path = n > 0 ? String(cString: buffer) : ""
            let bundle = bundle(forExecutable: path)
            let entry = ProcessEntry(
                pid: pid, ppid: parent, path: path,
                bundlePath: bundle?.path, bundleName: bundle?.name, bundleID: bundle?.id
            )
            chain.append(entry)
            if parent <= 1 { break }
            pid = parent
        }
        return chain
    }

    private static func bundle(forExecutable path: String) -> (path: String, name: String, id: String)? {
        guard let range = path.range(of: ".app/") else { return nil }
        let bundlePath = String(path[path.startIndex..<range.lowerBound] + ".app")
        let dict = NSDictionary(contentsOf: URL(fileURLWithPath: bundlePath + "/Contents/Info.plist"))
        let name = (dict?["CFBundleDisplayName"] as? String)
            ?? (dict?["CFBundleName"] as? String)
            ?? (bundlePath as NSString).lastPathComponent.replacingOccurrences(of: ".app", with: "")
        return (bundlePath, name, dict?["CFBundleIdentifier"] as? String ?? "")
    }

    /// 用户需要在「系统设置 → 隐私与安全性」里授权的应用名，从最可能的到次可能的。
    ///
    /// macOS 把一个进程申请的权限归属到「负责的」App：由系统（Dock、访达、`open`）启动的 App 自己负责，
    /// 它之后启动的所有子进程都算在它头上。所以：
    ///   · 父进程是 launchd 的 App 是由系统启动的 —— 用 build/P2P Screen.app 启动时就是「P2P Screen」自己；
    ///   · 否则顺着启动链往上，最外层的 App（通常是终端）负责 —— 直接在终端里用 npm start 启动时就是终端。
    /// node_modules 里 Electron 自己的运行时包不算在内：那样启动时系统不会把它当成一个 App 条目。
    static func responsibleCandidates() -> [String] {
        let apps = launchChain().compactMap { entry -> (name: String, launchedBySystem: Bool)? in
            guard let bundlePath = entry.bundlePath, !bundlePath.hasSuffix("/Electron.app"), let name = entry.bundleName else { return nil }
            return (name, entry.ppid <= 1)
        }
        var names: [String] = []
        func add(_ name: String) {
            if !names.contains(name) { names.append(name) }
        }
        for app in apps where app.launchedBySystem { add(app.name) }
        for app in apps.reversed() where !app.launchedBySystem { add(app.name) }
        return names
    }

    static func launchChainJSON() -> [[String: Any]] {
        launchChain().map { entry in
            var dict: [String: Any] = ["pid": Int(entry.pid), "path": entry.path]
            if let name = entry.bundleName {
                dict["bundle"] = name
                dict["bundlePath"] = entry.bundlePath ?? ""
                dict["bundleID"] = entry.bundleID ?? ""
            }
            return dict
        }
    }

    // MARK: - 系统偏好

    static func keyRepeatSettings() -> [String: Int] {
        func read(_ key: String) -> Int? {
            (CFPreferencesCopyAppValue(key as CFString, kCFPreferencesAnyApplication) as? NSNumber)?.intValue
        }
        // 单位是 15ms。系统未设置时的默认值：InitialKeyRepeat 25，KeyRepeat 6。
        let initialUnits = read("InitialKeyRepeat") ?? 25
        let repeatUnits = read("KeyRepeat") ?? 6
        let initialMs = min(max(initialUnits, 6), 120) * 15
        let repeatMs = repeatUnits <= 0 ? 0 : min(max(repeatUnits, 1), 30) * 15
        return ["initialMs": initialMs, "repeatMs": repeatMs]
    }

    static func snapshot(dryRun: Bool, appVersion: String) -> [String: Any] {
        let os = ProcessInfo.processInfo.operatingSystemVersion
        var info: [String: Any] = [
            "app": "p2p-screen-injector/\(appVersion)",
            "dryRun": dryRun,
            "permissions": permissions(),
            "displays": displays(),
            "launchChain": launchChainJSON(),
            "responsible": responsibleCandidates(),
            "keyRepeat": keyRepeatSettings(),
            "doubleClickIntervalMs": Int(NSEvent.doubleClickInterval * 1000),
            "naturalScrolling": (CFPreferencesCopyAppValue("com.apple.swipescrolldirection" as CFString, kCFPreferencesAnyApplication) as? Bool) ?? true,
            "osVersion": "\(os.majorVersion).\(os.minorVersion).\(os.patchVersion)",
            // 这个辅助进程会不会查键盘焦点（op "focus" / "watchFocus"）。
            "focus": FocusWatcher.supported,
        ]
        info["mainDisplay"] = (info["displays"] as? [[String: Any]])?.first { ($0["main"] as? Bool) ?? false }
        return info
    }
}

extension Double {
    func rounded(toPlaces places: Int) -> Double {
        let divisor = pow(10.0, Double(places))
        return (self * divisor).rounded() / divisor
    }
}

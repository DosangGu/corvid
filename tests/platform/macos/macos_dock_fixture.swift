import AppKit
import ApplicationServices
import Darwin
import Foundation

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data((message + "\n").utf8))
    exit(1)
}

var rawArgs = Array(CommandLine.arguments.dropFirst())
var relaunchStderrPath: String?
rawArgs.removeAll { arg in
    if arg.hasPrefix("--relaunch-stderr=") {
        relaunchStderrPath = String(arg.dropFirst("--relaunch-stderr=".count))
        return true
    }
    return false
}
let args = [CommandLine.arguments[0]] + rawArgs
guard args.count >= 4 else {
    fail("Usage: dock-test <op> <app> <bookmark> [...]")
}
let app = URL(fileURLWithPath: args[2], isDirectory: true).resolvingSymlinksInPath()
let bookmark = URL(fileURLWithPath: args[3])
guard let bundle = Bundle(url: app), let identifier = bundle.bundleIdentifier else {
    fail("Invalid fixture bundle at \(app.path)")
}
let prefs = UserDefaults(suiteName: "com.apple.dock")!
let label = bundle.object(forInfoDictionaryKey: "CFBundleDisplayName") as? String
    ?? bundle.object(forInfoDictionaryKey: "CFBundleName") as? String
    ?? app.deletingPathExtension().lastPathComponent

func tiles() -> [[String: Any]] {
    prefs.synchronize()
    return prefs.array(forKey: "persistent-apps") as? [[String: Any]] ?? []
}

func data(_ tile: [String: Any]) -> [String: Any] {
    tile["tile-data"] as? [String: Any] ?? [:]
}

func writeTiles(_ values: [[String: Any]]) {
    prefs.set(values, forKey: "persistent-apps")
    prefs.synchronize()
}

func reloadDock() throws {
    let command = Process()
    command.executableURL = URL(fileURLWithPath: "/usr/bin/killall")
    command.arguments = ["Dock"]
    try command.run()
    command.waitUntilExit()
}

func applications() -> [NSRunningApplication] {
    NSRunningApplication.runningApplications(withBundleIdentifier: identifier).filter {
        !isProcessGone($0) && $0.bundleURL?.resolvingSymlinksInPath().path == app.path
    }
}

func describe(_ apps: [NSRunningApplication]) -> String {
    apps.map {
        "pid=\($0.processIdentifier) executable=\($0.executableURL?.path ?? "?") bundle=\($0.bundleURL?.path ?? "?")"
    }.joined(separator: ", ")
}

func singleApplication(_ phase: String) -> NSRunningApplication? {
    let apps = applications()
    if apps.count > 1 {
        fail("\(phase): found \(apps.count) running apps: \(describe(apps))")
    }
    return apps.first
}

func waitForApplication(after previous: pid_t?) -> NSRunningApplication {
    let deadline = ContinuousClock.now + .seconds(10)
    repeat {
        if let current = singleApplication("Waiting for Desktop"),
           current.processIdentifier != previous {
            return current
        }
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.05))
    } while ContinuousClock.now < deadline
    fail("Desktop did not register a new process (previous PID \(String(describing: previous))); found: \(describe(applications()))")
}

func isProcessGone(_ app: NSRunningApplication) -> Bool {
    if app.isTerminated { return true }
    return kill(app.processIdentifier, 0) != 0 && errno == ESRCH
}

func waitForExit(_ apps: [NSRunningApplication], timeout: Duration, observing: () -> Void) -> Bool {
    let deadline = ContinuousClock.now + timeout
    repeat {
        observing()
        if apps.allSatisfy(isProcessGone) { return true }
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.05))
    } while ContinuousClock.now < deadline
    return false
}

func quit(_ apps: [NSRunningApplication], observing: () -> Void = {}) {
    for app in apps { app.terminate() }
    if waitForExit(apps, timeout: .seconds(4), observing: observing) { return }
    for app in apps where !isProcessGone(app) {
        _ = kill(app.processIdentifier, SIGTERM)
    }
    if waitForExit(apps, timeout: .seconds(3), observing: observing) { return }
    for app in apps where !isProcessGone(app) { app.forceTerminate() }
    if !waitForExit(apps, timeout: .seconds(5), observing: observing) {
        fail("Desktop did not quit: \(describe(apps.filter { !isProcessGone($0) }))")
    }
}

func axAttribute(_ element: AXUIElement, _ attribute: String) -> CFTypeRef? {
    var value: CFTypeRef?
    let err = AXUIElementCopyAttributeValue(element, attribute as CFString, &value)
    return err == .success ? value : nil
}

func axString(_ element: AXUIElement, _ attribute: String) -> String {
    guard let value = axAttribute(element, attribute) as? String else { return "" }
    return value
        .replacingOccurrences(of: "\t", with: " ")
        .replacingOccurrences(of: "\r", with: " ")
        .replacingOccurrences(of: "\n", with: " ")
}

func axURL(_ element: AXUIElement) -> URL? {
    axAttribute(element, kAXURLAttribute) as? URL
}

func dockAccessibilityItems() -> [AXUIElement]? {
    guard let dock = NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.dock").first else {
        return nil
    }
    let dockElement = AXUIElementCreateApplication(dock.processIdentifier)
    guard let children = axAttribute(dockElement, kAXChildrenAttribute) as? [AXUIElement] else {
        return nil
    }
    var items: [AXUIElement] = []
    for child in children {
        if let subitems = axAttribute(child, kAXChildrenAttribute) as? [AXUIElement] {
            items.append(contentsOf: subitems)
        }
    }
    return items.isEmpty ? nil : items
}

switch args[1] {
case "dock-items":
    guard let items = dockAccessibilityItems() else {
        print("waiting for Dock")
        break
    }
    for item in items {
        let title = axString(item, kAXTitleAttribute)
        let urlString = axURL(item)?.absoluteString ?? ""
        let subrole = axString(item, kAXSubroleAttribute)
        let description = axString(item, kAXDescriptionAttribute)
        print("\(title)\t\(urlString)\t\(subrole)\t\(description)")
    }
case "press-tile":
    guard let items = dockAccessibilityItems() else {
        print("missing")
        break
    }
    let prefix = app.path.hasSuffix("/") ? app.path : app.path + "/"
    var pressed = false
    for item in items {
        guard let itemPath = axURL(item)?.resolvingSymlinksInPath().path else { continue }
        if itemPath == app.path || itemPath.hasPrefix(prefix) {
            if AXUIElementPerformAction(item, kAXPressAction as CFString) == .success {
                pressed = true
                break
            }
        }
    }
    print(pressed ? "pressed" : "missing")
case "save-bookmark":
    try app.bookmarkData().write(to: bookmark)
case "resolve-bookmark":
    var stale = false
    let resolved = try URL(resolvingBookmarkData: Data(contentsOf: bookmark), options: .withoutUI,
                           relativeTo: nil, bookmarkDataIsStale: &stale)
    print(resolved.resolvingSymlinksInPath().path)
case "pin":
    let reference = try app.bookmarkData()
    try reference.write(to: bookmark)
    let guid = Int.random(in: 1...Int(Int32.max))
    writeTiles(tiles() + [[
        "GUID": guid,
        "tile-type": "file-tile",
        "tile-data": [
            "file-label": label,
            "file-type": 32,
            "bundle-identifier": identifier,
            "file-data": ["_CFURLString": app.absoluteString, "_CFURLStringType": 15],
            "book": reference,
        ],
    ]])
    try reloadDock()
    print(guid)
case "resolve":
    let guid = Int(args[4])!
    let tile = tiles().first { ($0["GUID"] as? Int) == guid }!
    let saved = try data(tile)["book"] as? Data ?? Data(contentsOf: bookmark)
    var stale = false
    let resolved = try URL(resolvingBookmarkData: saved, options: .withoutUI,
                           relativeTo: nil, bookmarkDataIsStale: &stale)
    if resolved.resolvingSymlinksInPath().path != app.path {
        fail("Dock bookmark resolved to \(resolved.path), expected \(app.path)")
    }
case "inspect":
    let running = NSRunningApplication.runningApplications(withBundleIdentifier: identifier).filter {
        !isProcessGone($0)
    }
    print("Running \(identifier) applications: \(describe(running))")
    for tile in tiles() {
        let entry = data(tile)
        guard (entry["bundle-identifier"] as? String) == identifier ||
              (entry["file-label"] as? String) == label else { continue }
        let file = entry["file-data"] as? [String: Any]
        print("Pinned Dock item \(tile["GUID"] ?? "?"): \(file?["_CFURLString"] ?? "?")")
    }

case "handoff", "handoff-with-launch-error":
    // Emulate the published updater. Hold the helper's parent alive until the
    // old GUI quits, so early foreground registration is observable.
    guard let original = singleApplication("Before relaunch handoff") else {
        fail("The original Desktop is missing")
    }
    let originalPID = original.processIdentifier
    let replacement = Process()
    replacement.executableURL = app.appendingPathComponent(args[4])
    let ready = URL(fileURLWithPath: args[5]).appendingPathComponent("ready")
    replacement.arguments = ["--update-ready-directory", args[5]] + Array(args.dropFirst(6))
    replacement.standardOutput = FileHandle.nullDevice
    var stderrHandle: FileHandle?
    if let relaunchStderrPath {
        FileManager.default.createFile(atPath: relaunchStderrPath, contents: nil)
        guard let handle = FileHandle(forWritingAtPath: relaunchStderrPath) else {
            fail("Could not open relaunch stderr log at \(relaunchStderrPath)")
        }
        replacement.standardError = handle
        stderrHandle = handle
    }
    defer { try? stderrHandle?.close() }
    try replacement.run()
    for _ in 0..<200 {
        if !replacement.isRunning {
            fail("Relaunch helper exited early with status \(replacement.terminationStatus)")
        }
        let current = singleApplication("Before relaunch acknowledgment")
        if current?.processIdentifier != originalPID {
            fail("Original Desktop PID \(originalPID) changed: \(describe([current].compactMap { $0 }))")
        }
        if FileManager.default.fileExists(atPath: ready.path) { break }
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.05))
    }
    if !FileManager.default.fileExists(atPath: ready.path) {
        fail("Relaunch handoff timed out")
    }
    quit([original]) {
        let current = singleApplication("During relaunch handoff")
        if let current, !isProcessGone(original) {
            if current.processIdentifier != originalPID {
                fail("Replacement registered before original PID \(originalPID) exited: \(describe([current]))")
            }
        }
    }
    if args[1] == "handoff-with-launch-error" {
        // The helper has acknowledged the handoff and is waiting for this process to exit.
        // Keep the executable unavailable until Launch Services rejects the first open.
        let held = app.deletingLastPathComponent().appendingPathComponent("held-desktop", isDirectory: false)
        try FileManager.default.moveItem(at: bundle.executableURL!, to: held)
    }
    print(originalPID)
case "running":
    let previous = args.count > 4 ? pid_t(args[4])! : nil
    print(waitForApplication(after: previous).processIdentifier)
case "quit":
    quit(applications())
    if !applications().isEmpty {
        fail("Desktop did not finish quitting: \(describe(applications()))")
    }
case "remove":
    let guid = Int(args[4])!
    quit(applications())
    writeTiles(tiles().filter { ($0["GUID"] as? Int) != guid })
    try reloadDock()
    let remaining = applications()
    if !remaining.isEmpty {
        fail("The Dock fixture is still running: \(describe(remaining))")
    }
default:
    fail("Unknown Dock fixture operation: \(args[1])")
}

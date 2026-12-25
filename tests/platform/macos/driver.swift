import AppKit
import ApplicationServices
import Carbon
import CoreGraphics
import CoreServices
import Foundation

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data((message + "\n").utf8))
    exit(1)
}

let arguments = CommandLine.arguments
let command = arguments[1]

if command == "frontmost" {
    if let app = NSWorkspace.shared.frontmostApplication {
        print("\(app.processIdentifier) \(app.bundleIdentifier ?? "-")")
    }
    exit(0)
}

func isDeckWindow(_ window: [String: Any], pid: Int, expectedExecutable: String?) -> Bool {
    guard let app = NSRunningApplication(processIdentifier: pid_t(pid)) else {
        return false
    }
    if let expectedExecutable {
        return app.executableURL?.resolvingSymlinksInPath().path == expectedExecutable
    }
    if let ownerName = window[kCGWindowOwnerName as String] as? String,
       ownerName == "Corvid Agent Deck" || ownerName == "corvid-agent-deck" {
        return true
    }
    return app.executableURL?.lastPathComponent == "corvid-agent-deck"
        || app.localizedName == "Corvid Agent Deck"
        || app.bundleIdentifier?.hasPrefix("org.corvid.agent-deck") == true
}

if command == "deck-window" {
    let expectedExecutable = arguments.count > 2
        ? URL(fileURLWithPath: arguments[2]).resolvingSymlinksInPath().path
        : nil
    for window in visibleWindows() {
        guard let pid = window[kCGWindowOwnerPID as String] as? Int,
              isDeckWindow(window, pid: pid, expectedExecutable: expectedExecutable),
              let layer = window[kCGWindowLayer as String] as? Int,
              layer == 0 || layer == NSWindow.Level.popUpMenu.rawValue else {
            continue
        }
        print("\(pid) \(window[kCGWindowNumber as String] as! Int)")
        break
    }
    exit(0)
}

if command == "dump-windows" {
    for window in visibleWindows() {
        let pid = window[kCGWindowOwnerPID as String] as? Int ?? -1
        let owner = window[kCGWindowOwnerName as String] as? String ?? "-"
        let layer = window[kCGWindowLayer as String] as? Int ?? -1
        let number = window[kCGWindowNumber as String] as? Int ?? -1
        let bounds = window[kCGWindowBounds as String] ?? "-"
        print("pid=\(pid) owner=\(owner) layer=\(layer) num=\(number) bounds=\(bounds)")
    }
    exit(0)
}

func inputSourceString(_ source: TISInputSource, _ property: CFString) -> String? {
    guard let ptr = TISGetInputSourceProperty(source, property) else {
        return nil
    }
    return Unmanaged<CFString>.fromOpaque(ptr).takeUnretainedValue() as String
}

func inputSourceBool(_ source: TISInputSource, _ property: CFString) -> Bool {
    guard let ptr = TISGetInputSourceProperty(source, property) else {
        return false
    }
    return CFBooleanGetValue(Unmanaged<CFBoolean>.fromOpaque(ptr).takeUnretainedValue())
}

func selectableInputSources() -> [TISInputSource] {
    guard let raw = TISCreateInputSourceList(nil, false)?.takeRetainedValue() else {
        return []
    }
    guard let list = raw as? [TISInputSource] else {
        return []
    }
    return list.filter { inputSourceBool($0, kTISPropertyInputSourceIsSelectCapable) }
}

if command == "current-input-source" {
    if let current = TISCopyCurrentKeyboardInputSource()?.takeRetainedValue(),
       let id = inputSourceString(current, kTISPropertyInputSourceID) {
        print(id)
    }
    exit(0)
}

if command == "select-input-source" {
    let targetID = arguments[2]
    guard let source = selectableInputSources().first(where: {
        inputSourceString($0, kTISPropertyInputSourceID) == targetID
    }) else {
        exit(2)
    }
    let status = TISSelectInputSource(source)
    guard status == noErr else {
        fail("TISSelectInputSource(\(targetID)) failed: \(status)")
    }
    print(targetID)
    exit(0)
}

if command == "select-ascii-input-source" {
    let sources = selectableInputSources()
    let preferred = ["com.apple.keylayout.ABC", "com.apple.keylayout.US"]
    let chosen = preferred.compactMap { id in
        sources.first(where: { inputSourceString($0, kTISPropertyInputSourceID) == id })
    }.first ?? sources.first(where: {
        inputSourceBool($0, kTISPropertyInputSourceIsASCIICapable)
            && inputSourceString($0, kTISPropertyInputSourceType) == (kTISTypeKeyboardLayout as String)
    })
    guard let source = chosen,
          let id = inputSourceString(source, kTISPropertyInputSourceID) else {
        exit(2)
    }
    let status = TISSelectInputSource(source)
    guard status == noErr else {
        fail("TISSelectInputSource(\(id)) failed: \(status)")
    }
    print(id)
    exit(0)
}

let pid = Int(arguments[2])!

func visibleWindows() -> [[String: Any]] {
    CGWindowListCopyWindowInfo(.optionOnScreenOnly, kCGNullWindowID)
        as? [[String: Any]] ?? []
}

if command == "window" {
    for window in visibleWindows() where window[kCGWindowOwnerPID as String] as? Int == pid {
        let layer = window[kCGWindowLayer as String] as? Int
        if layer == 0 || layer == NSWindow.Level.popUpMenu.rawValue {
            print(window[kCGWindowNumber as String] as! Int)
            break
        }
    }
    exit(0)
}

if command == "windows" {
    for window in visibleWindows() where window[kCGWindowOwnerPID as String] as? Int == pid {
        let layer = window[kCGWindowLayer as String] as? Int
        if layer == 0 || layer == NSWindow.Level.popUpMenu.rawValue {
            print(window[kCGWindowNumber as String] as! Int)
        }
    }
    exit(0)
}

guard CGPreflightPostEventAccess() else {
    fail("macOS denied synthetic input. Enable Accessibility for the test launcher.")
}

if command == "window-titles" {
    let app = AXUIElementCreateApplication(pid_t(pid))
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(app, kAXWindowsAttribute as CFString, &value) == .success,
          let windows = value as? [AXUIElement] else {
        exit(0)
    }
    for window in windows {
        var titleValue: CFTypeRef?
        let status = AXUIElementCopyAttributeValue(window, kAXTitleAttribute as CFString, &titleValue)
        let title = status == .success ? (titleValue as? String ?? "-") : "-"
        print(title.isEmpty ? "-" : title)
    }
    exit(0)
}

if command == "reopen" {
    var targetPid = pid_t(pid)
    var target = AEDesc()
    var event = AppleEvent()
    let descStatus = AECreateDesc(DescType(typeKernelProcessID), &targetPid, MemoryLayout<pid_t>.size, &target)
    guard descStatus == noErr else { fail("AECreateDesc failed: \(descStatus)") }
    defer { AEDisposeDesc(&target) }
    let eventStatus = AECreateAppleEvent(
        AEEventClass(kCoreEventClass),
        AEEventID(kAEReopenApplication),
        &target,
        AEReturnID(kAutoGenerateReturnID),
        AETransactionID(kAnyTransactionID),
        &event
    )
    guard eventStatus == noErr else { fail("AECreateAppleEvent failed: \(eventStatus)") }
    defer { AEDisposeDesc(&event) }
    let sendStatus = AESendMessage(&event, nil, AESendMode(kAENoReply), Int(kAEDefaultTimeout))
    guard sendStatus == noErr else { fail("AESendMessage(reopen) failed: \(sendStatus)") }
    exit(0)
}

if command == "ax-button" {
    let label = arguments[3]
    guard let winInfo = visibleWindows().first(where: {
        ($0[kCGWindowOwnerPID as String] as? Int) == pid
            && (($0[kCGWindowLayer as String] as? Int) == 0)
    }), let bounds = winInfo[kCGWindowBounds as String] as? [String: Any],
       let winRect = CGRect(dictionaryRepresentation: bounds as CFDictionary) else {
        exit(0)
    }
    let app = AXUIElementCreateApplication(pid_t(pid))
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(app, kAXWindowsAttribute as CFString, &value) == .success,
          let windows = value as? [AXUIElement] else {
        exit(0)
    }
    var queue = windows
    var idx = 0
    while idx < queue.count && idx < 600 {
        let el = queue[idx]
        idx += 1
        var titleVal: CFTypeRef?
        var descVal: CFTypeRef?
        var valueVal: CFTypeRef?
        let title = (AXUIElementCopyAttributeValue(el, kAXTitleAttribute as CFString, &titleVal) == .success ? titleVal as? String : nil)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let desc = (AXUIElementCopyAttributeValue(el, kAXDescriptionAttribute as CFString, &descVal) == .success ? descVal as? String : nil)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let val = (AXUIElementCopyAttributeValue(el, kAXValueAttribute as CFString, &valueVal) == .success ? valueVal as? String : nil)?.trimmingCharacters(in: .whitespacesAndNewlines)
        if title == label || desc == label || val == label {
            var posVal: CFTypeRef?
            var sizeVal: CFTypeRef?
            if AXUIElementCopyAttributeValue(el, kAXPositionAttribute as CFString, &posVal) == .success,
               AXUIElementCopyAttributeValue(el, kAXSizeAttribute as CFString, &sizeVal) == .success {
                var pos = CGPoint.zero
                var size = CGSize.zero
                if AXValueGetValue(posVal as! AXValue, .cgPoint, &pos),
                   AXValueGetValue(sizeVal as! AXValue, .cgSize, &size),
                   size.width > 0 && size.height > 0 {
                    print("\(Int(pos.x + size.width / 2 - winRect.minX)) \(Int(pos.y + size.height / 2 - winRect.minY))")
                    exit(0)
                }
            }
        }
        var childrenVal: CFTypeRef?
        if AXUIElementCopyAttributeValue(el, kAXChildrenAttribute as CFString, &childrenVal) == .success,
           let children = childrenVal as? [AXUIElement] {
            queue.append(contentsOf: children)
        }
    }
    exit(0)
}

if command == "click-status" {
    guard let window = visibleWindows().first(where: {
        ($0[kCGWindowOwnerPID as String] as? Int) == pid
            && ($0[kCGWindowLayer as String] as? Int) == Int(CGWindowLevelForKey(.statusWindow))
    }), let bounds = window[kCGWindowBounds as String] as? [String: Any],
       let rect = CGRect(dictionaryRepresentation: bounds as CFDictionary) else {
        fail("Fixture Agent Deck status item is not visible")
    }
    let point = CGPoint(x: rect.midX, y: rect.midY)
    for type in [CGEventType.leftMouseDown, .leftMouseUp] {
        guard let event = CGEvent(mouseEventSource: nil, mouseType: type,
                                  mouseCursorPosition: point, mouseButton: .left) else {
            fail("Could not create macOS mouse event")
        }
        event.setIntegerValueField(.mouseEventClickState, value: 1)
        event.post(tap: CGEventTapLocation.cghidEventTap)
    }
    exit(0)
}

if command == "click" || command == "size" {
    let number = Int(arguments[3])!
    guard let window = visibleWindows().first(where: {
        $0[kCGWindowOwnerPID as String] as? Int == pid
            && $0[kCGWindowNumber as String] as? Int == number
    }), let bounds = window[kCGWindowBounds as String] as? [String: Any],
       let rect = CGRect(dictionaryRepresentation: bounds as CFDictionary) else {
        fail("Fixture window \(number) is no longer visible")
    }
    if command == "size" {
        print("\(Int(rect.width)) \(Int(rect.height))")
        exit(0)
    }
    let point = CGPoint(x: rect.minX + Double(arguments[4])!, y: rect.minY + Double(arguments[5])!)
    guard rect.contains(point) else { fail("Click falls outside fixture window \(number)") }
    if let move = CGEvent(mouseEventSource: nil, mouseType: .mouseMoved,
                          mouseCursorPosition: point, mouseButton: .left) {
        move.post(tap: .cghidEventTap)
    }
    Thread.sleep(forTimeInterval: 0.03)
    for (index, type) in [CGEventType.leftMouseDown, .leftMouseUp].enumerated() {
        guard let event = CGEvent(mouseEventSource: nil, mouseType: type,
                                  mouseCursorPosition: point, mouseButton: .left) else {
            fail("Could not create macOS mouse event")
        }
        event.setIntegerValueField(.mouseEventClickState, value: 1)
        event.post(tap: .cghidEventTap)
        if index == 0 {
            Thread.sleep(forTimeInterval: 0.04)
        }
    }
    exit(0)
}

if command == "minimize" {
    let app = AXUIElementCreateApplication(pid_t(pid))
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(app, kAXWindowsAttribute as CFString, &value) == .success,
          let windows = value as? [AXUIElement], windows.count == 1,
          AXUIElementSetAttributeValue(windows[0], kAXMinimizedAttribute as CFString,
                                       kCFBooleanTrue) == .success else {
        fail("Could not minimize the single Desktop fixture window")
    }
    exit(0)
}

guard let app = NSRunningApplication(processIdentifier: pid_t(pid)) else {
    fail("Fixture application is no longer available")
}
if command != "keys-focused" && !app.isActive {
    AXUIElementSetAttributeValue(AXUIElementCreateApplication(pid_t(pid)),
                                 kAXFrontmostAttribute as CFString, kCFBooleanTrue)
    app.activate(options: [])
    let deadline = Date().addingTimeInterval(2)
    while !app.isActive && Date() < deadline {
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
    }
}

guard app.isActive else { fail("Fixture window lacks macOS keyboard focus") }

if command == "scroll" {
    let number = Int(arguments[3])!
    guard let window = visibleWindows().first(where: {
        $0[kCGWindowOwnerPID as String] as? Int == pid
            && $0[kCGWindowNumber as String] as? Int == number
    }), let bounds = window[kCGWindowBounds as String] as? [String: Any],
       let rect = CGRect(dictionaryRepresentation: bounds as CFDictionary) else {
        fail("Fixture window \(number) is no longer visible")
    }
    let point = CGPoint(x: rect.minX + Double(arguments[4])!, y: rect.minY + Double(arguments[5])!)
    guard rect.contains(point) else { fail("Scroll falls outside fixture window \(number)") }
    let deltaY = Int32(arguments[6])!
    let count = Int(arguments[7])!
    if let move = CGEvent(mouseEventSource: nil, mouseType: .mouseMoved,
                          mouseCursorPosition: point, mouseButton: .left) {
        move.post(tap: .cghidEventTap)
    }
    Thread.sleep(forTimeInterval: 0.03)
    for _ in 0..<count {
        guard let event = CGEvent(scrollWheelEvent2Source: nil, units: .line, wheelCount: 1,
                                  wheel1: deltaY, wheel2: 0, wheel3: 0) else {
            fail("Could not create macOS scroll event")
        }
        event.location = point
        event.post(tap: .cghidEventTap)
        Thread.sleep(forTimeInterval: 0.02)
    }
    exit(0)
}

if command == "drag" {
    let number = Int(arguments[3])!
    guard let window = visibleWindows().first(where: {
        $0[kCGWindowOwnerPID as String] as? Int == pid
            && $0[kCGWindowNumber as String] as? Int == number
    }), let bounds = window[kCGWindowBounds as String] as? [String: Any],
       let rect = CGRect(dictionaryRepresentation: bounds as CFDictionary) else {
        fail("Fixture window \(number) is no longer visible")
    }
    let p1 = CGPoint(x: rect.minX + Double(arguments[4])!, y: rect.minY + Double(arguments[5])!)
    let p2 = CGPoint(x: rect.minX + Double(arguments[6])!, y: rect.minY + Double(arguments[7])!)
    guard rect.contains(p1), rect.contains(p2) else { fail("Drag falls outside fixture window \(number)") }
    if let move = CGEvent(mouseEventSource: nil, mouseType: .mouseMoved,
                          mouseCursorPosition: p1, mouseButton: .left) {
        move.post(tap: .cghidEventTap)
    }
    Thread.sleep(forTimeInterval: 0.04)
    guard let down = CGEvent(mouseEventSource: nil, mouseType: .leftMouseDown,
                             mouseCursorPosition: p1, mouseButton: .left) else {
        fail("Could not create macOS mouseDown event")
    }
    down.setIntegerValueField(.mouseEventClickState, value: 1)
    down.post(tap: .cghidEventTap)
    Thread.sleep(forTimeInterval: 0.06)
    let steps = 12
    for i in 1...steps {
        let t = Double(i) / Double(steps)
        let pt = CGPoint(x: p1.x + (p2.x - p1.x) * t, y: p1.y + (p2.y - p1.y) * t)
        if let dragEvent = CGEvent(mouseEventSource: nil, mouseType: .leftMouseDragged,
                                   mouseCursorPosition: pt, mouseButton: .left) {
            dragEvent.post(tap: .cghidEventTap)
        }
        Thread.sleep(forTimeInterval: 0.015)
    }
    Thread.sleep(forTimeInterval: 0.06)
    guard let up = CGEvent(mouseEventSource: nil, mouseType: .leftMouseUp,
                           mouseCursorPosition: p2, mouseButton: .left) else {
        fail("Could not create macOS mouseUp event")
    }
    up.setIntegerValueField(.mouseEventClickState, value: 1)
    up.post(tap: .cghidEventTap)
    exit(0)
}

if command == "submit" {
    let data = FileHandle.standardInput.readDataToEndOfFile()
    let text = String(decoding: data, as: UTF8.self)
    let clipboard = NSPasteboard.general
    clipboard.clearContents()
    guard clipboard.setString(text, forType: .string) else {
        fail("Could not write the fixture clipboard")
    }
}

let keys: [String: (CGKeyCode, CGEventFlags)] = [
    "leader": (30, .maskControl), "t": (17, []), "n": (45, []), "h": (4, []),
    "p": (35, []), "r": (15, []), "d": (2, []), "x": (7, []),
    "j": (38, []), "k": (40, []), "l": (37, []),
    "left": (123, []), "right": (124, []), "down": (125, []), "up": (126, []),
    "lbracket": (33, []), "rbracket": (30, []),
    "home": (115, []), "end": (119, []), "delete": (117, []),
    "tab": (48, []), "shift-tab": (48, .maskShift),
    "question": (44, .maskShift), "bang": (18, .maskShift),
    "paste": (9, .maskCommand), "copy": (8, .maskCommand),
    "close-window": (13, .maskCommand), "quit": (12, .maskCommand),
    "new-window": (45, [.maskCommand, .maskShift]),
    "return": (36, []), "shift-return": (36, .maskShift),
    "clear": (32, .maskControl), "escape": (53, []),
    "ctrl-home": (115, .maskControl), "shift-delete": (117, .maskShift),
    "ctrl-shift-x": (7, [.maskControl, .maskShift]), "ctrl-v": (9, .maskControl),
    "0": (29, []), "1": (18, []), "2": (19, []), "3": (20, []),
    "4": (21, []), "5": (23, []), "6": (22, []), "7": (26, []),
    "8": (28, []), "9": (25, []),
]
for name in arguments.dropFirst(3) {
    guard app.isActive else { fail("Fixture window lost macOS keyboard focus") }
    if command == "keys-focused" && NSWorkspace.shared.frontmostApplication?.processIdentifier != app.processIdentifier {
        fail("Fixture application is no longer frontmost")
    }
    let (code, flags) = keys[name]!
    for down in [true, false] {
        guard let event = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: down) else {
            fail("Could not create macOS keyboard event")
        }
        event.flags = flags
        event.post(tap: .cghidEventTap)
    }
    Thread.sleep(forTimeInterval: 0.1)
}

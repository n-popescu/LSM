// WSM Bridge: the native side of wsm inside macOS. One universal binary, installed by the session
// as ~/Applications/WSM Bridge.app, with subcommands for everything that crosses between the two
// systems:
//
//   wsmbridge windows [--interval MS] [--once]
//       The window list (CGWindowListCopyWindowInfo, front to back) as one JSON line whenever it
//       changes; wsm-coherence reads it over SSH to place macOS windows on Hyprland. Replaces the
//       JavaScript-for-Automation poller (50 ms, and much more CPU through the ObjC bridge).
//   wsmbridge view --url URL --title TITLE [--selftest]
//       A Linux window as a real macOS window: frames from wsm-coherence's exporter (MJPEG over
//       HTTP from the host at 10.0.2.2), keys back to it, resize and close sent to Hyprland.
//       Replaces showing the stream in Safari.
//   wsmbridge tray [--url URL] [--selftest]
//       Linux tray icons (Steam, Discord, nm-applet...) in the macOS menu bar: one status item per
//       icon, with its real image and its menu, from the host's app bridge (tray/list every 2 s,
//       trayicon/<id> as PNG when its tag changes). Clicks go back as tray/<id>?p=<entry>.
//       One instance (~/.wsm/tray.lock). Replaces the text-only JXA "Linux" menu.
//   wsmbridge proxies [--selftest]   (--selftest: {"op":"selftest","id"} drives that proxy, for CI)
//       Linux windows as macOS knows them, in macOS mode: for each, a real macOS window (title bar,
//       traffic lights, shadow) whose transparent content area lies exactly under the Linux window
//       (Hyprland draws it on top of the macOS desktop). JSON lines in from the session agent:
//       {"op":"set","id","title","x","y","w","h"} (the content rect, in global points, top-left
//       origin, as CGWindowList gives them), {"op":"remove","id"}, {"op":"front","id"}. JSON lines
//       out: {"ev":"hello","w","h"} (the main screen in points), then for what the person does to a
//       proxy: "moved"/"resized" (with x, y, w, h), "minimized", "restored", "close", "focus".
//       The agent makes the Linux window follow. Stdin closing ends it.
//   wsmbridge apps --port PORT --token TOKEN [--host 10.0.2.2] [--selftest]
//       Linux windows contained in real macOS windows: each window of wsm's app host (a headless
//       compositor on the host, `wsm-coherence --app-host`) becomes a macOS window showing its
//       frames, and the mouse, keys, resizing and closing go back to the Linux app. macOS does the
//       rest (stacking, moving, minimising, Mission Control, focus). The wire is appwire.rs.
//   wsmbridge activate PID      bring an app to the front
//   wsmbridge version
//
// Networking is plain BSD sockets: no App Transport Security for plain HTTP to 10.0.2.2, and no
// URLSession special-casing of multipart/x-mixed-replace (which would hold each frame back).
//
// Built by macos/bridge/build.sh (CI, on a macOS runner): x86_64 + arm64, ad-hoc signed.
import AppKit
import CoreGraphics
import Foundation
import Carbon.HIToolbox
import Compression
import ImageIO

let bridgeVersion = (Bundle.main.object(forInfoDictionaryKey: "WSMSourceHash") as? String) ?? "dev"

func log(_ s: String) {
    FileHandle.standardError.write(("wsmbridge: " + s + "\n").data(using: .utf8)!)
}

func arg(_ name: String, _ args: [String]) -> String? {
    guard let i = args.firstIndex(of: name), i + 1 < args.count else { return nil }
    return args[i + 1]
}

// MARK: - windows

/// The same JSON objects the JXA poller printed: id, pid, owner, title, layer, x, y, w, h.
func windowSnapshot() -> String {
    let opts: CGWindowListOption = [.optionOnScreenOnly, .excludeDesktopElements]
    guard let list = CGWindowListCopyWindowInfo(opts, kCGNullWindowID) as? [[String: Any]] else { return "[]" }
    func n(_ v: Any?) -> Int { (v as? NSNumber).map { Int($0.doubleValue.rounded()) } ?? 0 }
    var out: [[String: Any]] = []
    out.reserveCapacity(list.count)
    for w in list {
        if let a = w[kCGWindowAlpha as String] as? NSNumber, a.doubleValue == 0 { continue }
        let b = w[kCGWindowBounds as String] as? [String: Any] ?? [:]
        out.append([
            "id": n(w[kCGWindowNumber as String]),
            "pid": n(w[kCGWindowOwnerPID as String]),
            "owner": w[kCGWindowOwnerName as String] as? String ?? "",
            "title": w[kCGWindowName as String] as? String ?? "",
            "layer": n(w[kCGWindowLayer as String]),
            "x": n(b["X"]), "y": n(b["Y"]), "w": n(b["Width"]), "h": n(b["Height"]),
        ])
    }
    guard let data = try? JSONSerialization.data(withJSONObject: out, options: [.sortedKeys]),
          let s = String(data: data, encoding: .utf8) else { return "[]" }
    return s
}

func runWindows(_ args: [String]) -> Never {
    setvbuf(stdout, nil, _IOLBF, 0)
    let interval = max(5, Int(arg("--interval", args) ?? "16") ?? 16)
    if args.contains("--once") {
        print(windowSnapshot())
        exit(0)
    }
    var last = ""
    while true {
        let s = autoreleasepool { windowSnapshot() }
        if s != last {
            print(s)
            if ferror(stdout) != 0 { exit(0) }  // wsm-coherence went away
            last = s
        }
        usleep(UInt32(interval * 1000))
    }
}

// MARK: - view

/// Browser-style key names (what the Safari page sent), so the host side maps them unchanged.
func keyName(_ e: NSEvent) -> String? {
    let special: [UInt16: String] = [
        36: "Enter", 76: "Enter", 51: "Backspace", 48: "Tab", 53: "Escape", 49: " ",
        123: "ArrowLeft", 124: "ArrowRight", 125: "ArrowDown", 126: "ArrowUp",
        117: "Delete", 115: "Home", 119: "End", 116: "PageUp", 121: "PageDown",
        122: "F1", 120: "F2", 99: "F3", 118: "F4", 96: "F5", 97: "F6",
        98: "F7", 100: "F8", 101: "F9", 109: "F10", 103: "F11", 111: "F12",
    ]
    if let s = special[e.keyCode] { return s }
    guard let c = e.charactersIgnoringModifiers, c.count == 1 else { return nil }
    return c
}

func keyJSON(_ e: NSEvent) -> Data? {
    guard let k = keyName(e) else { return nil }
    let m = e.modifierFlags
    let o: [String: Any] = ["key": k, "code": "", "ctrl": m.contains(.control), "alt": m.contains(.option),
                            "shift": m.contains(.shift), "meta": m.contains(.command)]
    return try? JSONSerialization.data(withJSONObject: o)
}

/// Splits a multipart/x-mixed-replace stream into its JPEG parts.
final class MJPEGParser {
    private var buf = Data()
    func feed(_ d: Data, _ onFrame: (Data) -> Void) {
        buf.append(d)
        while true {
            guard let hdrEnd = buf.range(of: Data("\r\n\r\n".utf8)) else { return }
            let header = String(decoding: buf[buf.startIndex..<hdrEnd.lowerBound], as: UTF8.self)
            guard let lenLine = header.lowercased().components(separatedBy: "\r\n").first(where: { $0.hasPrefix("content-length:") }),
                  let len = Int(lenLine.dropFirst("content-length:".count).trimmingCharacters(in: .whitespaces)) else {
                // Not a part header (yet): drop up to the boundary marker and resync.
                buf.removeSubrange(buf.startIndex..<hdrEnd.upperBound)
                continue
            }
            let start = hdrEnd.upperBound
            guard buf.distance(from: start, to: buf.endIndex) >= len else { return }
            let end = buf.index(start, offsetBy: len)
            onFrame(buf.subdata(in: start..<end))
            buf.removeSubrange(buf.startIndex..<end)
        }
    }
}

final class FrameView: NSView {
    var send: (String, Data) -> Void = { _, _ in }
    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.backgroundColor = NSColor.black.cgColor
        layer?.contentsGravity = .resizeAspect
        layerContentsRedrawPolicy = .never
    }
    required init?(coder: NSCoder) { fatalError("unused") }

    override func keyDown(with e: NSEvent) {
        if let j = keyJSON(e) { send("key", j) }
    }

    /// Cmd shortcuts reach the Linux app (as Ctrl, host side), except the window's own Cmd+W/Cmd+Q.
    override func performKeyEquivalent(with e: NSEvent) -> Bool {
        guard window?.isKeyWindow == true, e.type == .keyDown, e.modifierFlags.contains(.command) else { return false }
        switch e.charactersIgnoringModifiers {
        case "q": NSApp.terminate(nil)
        case "w": window?.performClose(nil)
        default: if let j = keyJSON(e) { send("key", j) }
        }
        return true
    }

    func show(_ img: CGImage) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        layer?.contents = img
        CATransaction.commit()
    }
}

/// Minimal HTTP over a TCP socket: QEMU's user network maps 10.0.2.2 to the host's loopback.
struct HTTP {
    let host: String
    let port: UInt16
    let prefix: String  // "/TOKEN/"

    func connect() -> Int32? {
        var hints = addrinfo(ai_flags: 0, ai_family: AF_INET, ai_socktype: SOCK_STREAM, ai_protocol: 0,
                             ai_addrlen: 0, ai_canonname: nil, ai_addr: nil, ai_next: nil)
        var res: UnsafeMutablePointer<addrinfo>?
        guard getaddrinfo(host, String(port), &hints, &res) == 0, let ai = res else { return nil }
        defer { freeaddrinfo(res) }
        let fd = socket(ai.pointee.ai_family, ai.pointee.ai_socktype, ai.pointee.ai_protocol)
        guard fd >= 0 else { return nil }
        var one: Int32 = 1
        setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, socklen_t(MemoryLayout<Int32>.size))
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
        guard Darwin.connect(fd, ai.pointee.ai_addr, ai.pointee.ai_addrlen) == 0 else { close(fd); return nil }
        return fd
    }

    static func writeAll(_ fd: Int32, _ d: Data) -> Bool {
        d.withUnsafeBytes { (p: UnsafeRawBufferPointer) -> Bool in
            var off = 0
            while off < p.count {
                let n = write(fd, p.baseAddress! + off, p.count - off)
                if n <= 0 { return false }
                off += n
            }
            return true
        }
    }

    /// Fire-and-forget POST (keys, resize, close).
    func post(_ path: String, _ body: Data) {
        DispatchQueue.global(qos: .userInteractive).async {
            guard let fd = connect() else { return }
            defer { close(fd) }
            let head = "POST \(prefix)\(path) HTTP/1.1\r\nHost: \(host)\r\nContent-Length: \(body.count)\r\nConnection: close\r\n\r\n"
            guard HTTP.writeAll(fd, Data(head.utf8) + body) else { return }
            var b = [UInt8](repeating: 0, count: 256)
            _ = read(fd, &b, b.count)
        }
    }

    /// GET a stream; calls `chunk` with each piece of the body until the connection ends.
    func stream(_ path: String, _ chunk: (Data) -> Void) -> Bool {
        guard let fd = connect() else { return false }
        defer { close(fd) }
        let head = "GET \(prefix)\(path) HTTP/1.1\r\nHost: \(host)\r\nConnection: close\r\n\r\n"
        guard HTTP.writeAll(fd, Data(head.utf8)) else { return false }
        var headers = Data()
        var b = [UInt8](repeating: 0, count: 1 << 16)
        var inBody = false
        while true {
            let n = read(fd, &b, b.count)
            if n <= 0 { return inBody }
            if inBody { chunk(Data(b[0..<n])); continue }
            headers.append(contentsOf: b[0..<n])
            if let r = headers.range(of: Data("\r\n\r\n".utf8)) {
                guard String(decoding: headers.prefix(12), as: UTF8.self).contains(" 200") else { return false }
                inBody = true
                let rest = headers[r.upperBound...]
                if !rest.isEmpty { chunk(Data(rest)) }
            }
        }
    }
}

final class Viewer: NSObject, NSApplicationDelegate, NSWindowDelegate {
    let http: HTTP
    let title: String
    let selftest: Bool
    var window: NSWindow!
    let view = FrameView(frame: NSRect(x: 0, y: 0, width: 800, height: 600))
    var frames = 0
    var sized = false
    var closing = false

    init(http: HTTP, title: String, selftest: Bool) {
        self.http = http
        self.title = title
        self.selftest = selftest
    }

    func applicationDidFinishLaunching(_ n: Notification) {
        window = NSWindow(contentRect: view.frame, styleMask: [.titled, .closable, .miniaturizable, .resizable],
                          backing: .buffered, defer: false)
        window.title = title
        window.contentView = view
        window.delegate = self
        window.isReleasedWhenClosed = false
        window.tabbingMode = .disallowed
        window.center()
        view.send = { [weak self] path, body in self?.http.post(path, body) }
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(view)
        NSApp.activate(ignoringOtherApps: true)
        Thread.detachNewThread { self.receive() }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ a: NSApplication) -> Bool { true }

    /// The exporter stops when the Linux window closes: after a few failed reconnects, so does this.
    func receive() {
        var failures = 0
        while !closing && failures <= 5 {
            let parser = MJPEGParser()
            let got = http.stream("stream") { data in
                parser.feed(data) { jpeg in
                    guard let src = CGImageSourceCreateWithData(jpeg as CFData, nil),
                          let img = CGImageSourceCreateImageAtIndex(src, 0, nil) else { return }
                    failures = 0
                    DispatchQueue.main.async { self.present(img) }
                }
            }
            failures += 1
            log("stream ended (\(got ? "after frames" : "no connection")), attempt \(failures)")
            Thread.sleep(forTimeInterval: 1)
        }
        DispatchQueue.main.async { NSApp.terminate(nil) }
    }

    func present(_ img: CGImage) {
        frames += 1
        if !sized {
            // The window opens at the Linux window's size (points = guest pixels on the VGA display).
            sized = true
            window.setContentSize(NSSize(width: img.width, height: img.height))
            window.contentAspectRatio = NSSize(width: img.width, height: img.height)
            window.center()
            if selftest { runSelftest() }
        }
        if frames == 1 || frames % 300 == 0 { log("frame \(frames) \(img.width)x\(img.height)") }
        view.show(img)
    }

    func windowDidEndLiveResize(_ n: Notification) {
        let s = view.bounds.size
        let o: [String: Any] = ["w": Int(s.width), "h": Int(s.height)]
        if let j = try? JSONSerialization.data(withJSONObject: o) { http.post("resize", j) }
    }

    func windowShouldClose(_ w: NSWindow) -> Bool {
        // Closing the macOS window closes the Linux one, as on a real desktop.
        closing = true
        http.post("close", Data("{}".utf8))
        return true
    }

    /// CI: type Cmd+A and Return into this window through AppKit's own event path.
    func runSelftest() {
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) {
            for (chars, code, mods) in [("a", UInt16(0), NSEvent.ModifierFlags.command), ("\r", UInt16(36), [])] {
                guard let e = NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: mods, timestamp: 0,
                                               windowNumber: self.window.windowNumber, context: nil, characters: chars,
                                               charactersIgnoringModifiers: chars, isARepeat: false, keyCode: code) else { continue }
                NSApp.sendEvent(e)
            }
            log("selftest: keys sent")
        }
    }
}

/// `http://HOST:PORT/TOKEN/` as an HTTP client.
func httpFrom(_ s: String?) -> HTTP? {
    guard let s = s, let url = URL(string: s), let host = url.host, let port = url.port else { return nil }
    var prefix = url.path.isEmpty ? "/" : url.path
    if !prefix.hasSuffix("/") { prefix += "/" }
    return HTTP(host: host, port: UInt16(port), prefix: prefix)
}

func runView(_ args: [String]) -> Never {
    guard let http = httpFrom(arg("--url", args)) else {
        log("view needs --url http://10.0.2.2:PORT/TOKEN/")
        exit(2)
    }
    let app = NSApplication.shared
    app.setActivationPolicy(.regular)
    let v = Viewer(http: http, title: arg("--title", args) ?? "Linux", selftest: args.contains("--selftest"))
    app.delegate = v
    app.run()
    exit(0)
}

// MARK: - tray

extension HTTP {
    /// A plain GET: the body when the answer is 200, else nil.
    func get(_ path: String, timeout: Int = 5) -> Data? {
        guard let fd = connect() else { return nil }
        defer { close(fd) }
        var tv = timeval(tv_sec: timeout, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        let head = "GET \(prefix)\(path) HTTP/1.0\r\nHost: \(host)\r\nConnection: close\r\n\r\n"
        guard HTTP.writeAll(fd, Data(head.utf8)) else { return nil }
        var all = Data()
        var b = [UInt8](repeating: 0, count: 1 << 16)
        while true {
            let n = read(fd, &b, b.count)
            if n < 0 { return nil }
            if n == 0 { break }
            all.append(contentsOf: b[0..<n])
        }
        guard let r = all.range(of: Data("\r\n\r\n".utf8)),
              String(decoding: all.prefix(12), as: UTF8.self).contains(" 200") else { return nil }
        return all.subdata(in: r.upperBound..<all.endIndex)
    }
}

struct TrayEntry { let id: String; let depth: Int; let label: String; let enabled: Bool }
struct TrayItem { let id: String; let title: String; let icon: String; var menu: [TrayEntry] }

/// `item<TAB>id<TAB>title<TAB>icon tag` lines, each followed by its
/// `menu<TAB>item id<TAB>entry id<TAB>depth<TAB>label<TAB>1|0` lines (a label of "-" is a separator).
func parseTray(_ text: String) -> [TrayItem] {
    var items: [TrayItem] = []
    for line in text.components(separatedBy: .newlines) where !line.isEmpty {
        let f = line.components(separatedBy: "\t")
        if f[0] == "item", f.count >= 3 {
            items.append(TrayItem(id: f[1], title: f[2], icon: f.count > 3 ? f[3] : "", menu: []))
        } else if f[0] == "menu", f.count >= 6, let last = items.last, last.id == f[1] {
            items[items.count - 1].menu.append(TrayEntry(id: f[2], depth: Int(f[3]) ?? 1, label: f[4], enabled: f[5] == "1"))
        }
    }
    return items
}

final class Tray: NSObject, NSApplicationDelegate {
    let http: HTTP
    let selftest: Bool
    var items: [String: NSStatusItem] = [:]  // main thread
    var iconTags: [String: String] = [:]     // poll thread
    var lastText = ""                        // poll thread
    var applied = 0

    init(http: HTTP, selftest: Bool) {
        self.http = http
        self.selftest = selftest
    }

    func applicationDidFinishLaunching(_ n: Notification) {
        Thread.detachNewThread { self.poll() }
    }

    func poll() {
        var failures = 0
        while true {
            if let d = http.get("tray/list"), let text = String(data: d, encoding: .utf8) {
                failures = 0
                if text != lastText {
                    lastText = text
                    let list = parseTray(text)
                    var icons: [String: Data] = [:]
                    for it in list where !it.icon.isEmpty && iconTags[it.id] != it.icon {
                        if let png = http.get("trayicon/\(it.id)") {
                            icons[it.id] = png
                            iconTags[it.id] = it.icon
                        } else {
                            lastText = ""  // try again next time
                        }
                    }
                    let ids = Set(list.map { $0.id })
                    iconTags = iconTags.filter { ids.contains($0.key) }
                    DispatchQueue.main.sync { self.apply(list, icons) }
                }
            } else {
                failures += 1
                // The Linux session is gone (logged out, agent stopped): take the icons away.
                if failures == 3 {
                    lastText = ""
                    iconTags = [:]
                    DispatchQueue.main.sync { self.apply([], [:]) }
                }
            }
            Thread.sleep(forTimeInterval: selftest ? 0.5 : 2)
        }
    }

    func apply(_ list: [TrayItem], _ icons: [String: Data]) {
        let ids = Set(list.map { $0.id })
        for (id, si) in Array(items) where !ids.contains(id) {
            NSStatusBar.system.removeStatusItem(si)
            items[id] = nil
        }
        var summary: [String] = []
        for it in list {
            let si = items[it.id] ?? NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
            items[it.id] = si
            if let png = icons[it.id], let img = NSImage(data: png) {
                img.size = NSSize(width: 18, height: 18)
                si.button?.image = img
                si.button?.title = ""
            } else if si.button?.image == nil {
                si.button?.title = String(it.title.prefix(14))
            }
            si.button?.toolTip = it.title
            si.menu = buildMenu(it)
            if let img = si.button?.image { summary.append("\(it.id) image \(Int(img.size.width))") } else { summary.append("\(it.id) text") }
        }
        applied += 1
        log("tray \(list.count) items: " + summary.joined(separator: ", "))
        if selftest && applied == 1, let first = list.first { selftestClick(first) }
    }

    func buildMenu(_ it: TrayItem) -> NSMenu {
        let root = NSMenu()
        root.autoenablesItems = false
        let open = NSMenuItem(title: "Open \(it.title)", action: #selector(click(_:)), keyEquivalent: "")
        open.target = self
        open.representedObject = "\(it.id)|activate"
        root.addItem(open)
        if !it.menu.isEmpty { root.addItem(NSMenuItem.separator()) }
        var lastAt: [Int: NSMenuItem] = [:]  // the latest entry at each depth: parent of the next level
        for e in it.menu {
            let d = max(1, e.depth)
            var parent = root
            if d > 1, let p = lastAt[d - 1] {
                if p.submenu == nil {
                    let m = NSMenu()
                    m.autoenablesItems = false
                    p.submenu = m
                }
                parent = p.submenu!
            }
            if e.label == "-" {
                parent.addItem(NSMenuItem.separator())
                continue
            }
            let mi = NSMenuItem(title: e.label, action: #selector(click(_:)), keyEquivalent: "")
            mi.target = self
            mi.representedObject = "\(it.id)|\(e.id)"
            mi.isEnabled = e.enabled
            parent.addItem(mi)
            lastAt[d] = mi
        }
        return root
    }

    @objc func click(_ sender: NSMenuItem) {
        guard let rep = sender.representedObject as? String else { return }
        let parts = rep.split(separator: "|", maxSplits: 1).map(String.init)
        guard parts.count == 2 else { return }
        let path = "tray/\(parts[0])?p=\(parts[1])"
        let http = self.http
        DispatchQueue.global(qos: .userInitiated).async { _ = http.get(path) }
    }

    /// CI: click the first real menu entry (after "Open" and the separator) through NSMenu.
    func selftestClick(_ it: TrayItem) {
        guard let menu = items[it.id]?.menu else { return }
        let idx = menu.numberOfItems > 2 ? 2 : 0
        log("selftest: clicking \(menu.item(at: idx)?.title ?? "?")")
        menu.performActionForItem(at: idx)
    }
}

func runTray(_ args: [String]) -> Never {
    let home = NSHomeDirectory()
    var u = arg("--url", args)
    if u == nil, let c = try? String(contentsOfFile: home + "/.wsm/bridge", encoding: .utf8) {
        let f = c.split(whereSeparator: { $0 == " " || $0 == "\n" }).map(String.init)
        if f.count >= 2 { u = "http://10.0.2.2:\(f[0])/\(f[1])/" }
    }
    guard let http = httpFrom(u) else {
        log("tray needs --url http://10.0.2.2:PORT/TOKEN/ (or ~/.wsm/bridge)")
        exit(2)
    }
    try? FileManager.default.createDirectory(atPath: home + "/.wsm", withIntermediateDirectories: true)
    let lock = open(home + "/.wsm/tray.lock", O_CREAT | O_RDWR, 0o600)
    if lock >= 0 && flock(lock, LOCK_EX | LOCK_NB) != 0 {
        log("tray: already running")
        exit(0)
    }
    let app = NSApplication.shared
    app.setActivationPolicy(.accessory)
    let t = Tray(http: http, selftest: args.contains("--selftest"))
    app.delegate = t
    app.run()
    exit(0)
}

// MARK: - proxies

/// A Linux window's stand-in among macOS's windows (`wsmbridge proxies`).
final class ProxyWindow: NSWindow {
    var lid = ""
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
}

final class Proxies: NSObject, NSApplicationDelegate, NSWindowDelegate {
    var wins: [String: ProxyWindow] = [:]
    /// Set while a frame comes from the agent: AppKit's notifications of it are no person's doing.
    var applying = false
    let selftest: Bool
    var events: [String] = []

    init(selftest: Bool) { self.selftest = selftest }

    func emit(_ o: [String: Any]) {
        guard let d = try? JSONSerialization.data(withJSONObject: o, options: [.sortedKeys]),
              let line = String(data: d, encoding: .utf8) else { return }
        print(line)
        fflush(stdout)
        if let ev = o["ev"] as? String { events.append(ev) }
    }

    /// The primary screen's height: AppKit counts y up from its bottom, CGWindowList down from its top.
    var screenH: CGFloat { NSScreen.screens.first?.frame.height ?? 0 }

    func appKitRect(_ x: Double, _ y: Double, _ w: Double, _ h: Double) -> NSRect {
        NSRect(x: x, y: Double(screenH) - y - h, width: w, height: h)
    }

    /// A window's content rect as the agent counts it (top-left origin, whole points).
    func agentRect(_ w: NSWindow) -> [String: Int] {
        let c = w.contentRect(forFrameRect: w.frame)
        return ["x": Int(c.minX.rounded()), "y": Int((screenH - c.maxY).rounded()),
                "w": Int(c.width.rounded()), "h": Int(c.height.rounded())]
    }

    func applicationDidFinishLaunching(_ n: Notification) {
        let f = NSScreen.screens.first?.frame ?? .zero
        emit(["ev": "hello", "w": Int(f.width), "h": Int(f.height)])
        Thread.detachNewThread {
            while let line = readLine() {
                guard let d = line.data(using: .utf8),
                      let o = (try? JSONSerialization.jsonObject(with: d)) as? [String: Any] else { continue }
                DispatchQueue.main.async { self.apply(o) }
            }
            DispatchQueue.main.async { NSApp.terminate(nil) }
        }
    }

    func apply(_ o: [String: Any]) {
        guard let op = o["op"] as? String, let id = o["id"] as? String else { return }
        func num(_ k: String) -> Double? { (o[k] as? NSNumber)?.doubleValue }
        switch op {
        case "set":
            guard let x = num("x"), let y = num("y"), let w = num("w"), let h = num("h"), w >= 1, h >= 1 else { return }
            let win = wins[id] ?? make(id)
            let title = o["title"] as? String ?? ""
            if win.title != title { win.title = title }
            let want = win.frameRect(forContentRect: appKitRect(x, y, w, h))
            let cur = win.frame
            if abs(want.minX - cur.minX) > 0.5 || abs(want.minY - cur.minY) > 0.5
                || abs(want.width - cur.width) > 0.5 || abs(want.height - cur.height) > 0.5 {
                applying = true
                win.setFrame(want, display: true)
                applying = false
            }
            if !win.isVisible && !win.isMiniaturized { applying = true; win.orderFront(nil); applying = false }
        case "remove":
            if let win = wins.removeValue(forKey: id) {
                win.delegate = nil
                win.close()
            }
        case "front":
            guard let win = wins[id] else { return }
            applying = true
            if win.isMiniaturized { win.deminiaturize(nil) }
            NSApp.activate(ignoringOtherApps: true)
            win.makeKeyAndOrderFront(nil)
            applying = false
        case "selftest":
            if selftest, let win = wins[id] { runSelftest(win) }
        default:
            break
        }
    }

    func make(_ id: String) -> ProxyWindow {
        let w = ProxyWindow(contentRect: NSRect(x: 0, y: 0, width: 100, height: 100),
                            styleMask: [.titled, .closable, .miniaturizable, .resizable],
                            backing: .buffered, defer: false)
        w.lid = id
        w.isReleasedWhenClosed = false
        w.tabbingMode = .disallowed
        // The content area shows the desktop through it: the Linux window lies over it on the host.
        w.isOpaque = false
        w.backgroundColor = .clear
        w.collectionBehavior = [.managed, .participatesInCycle, .fullScreenNone]
        w.delegate = self
        wins[id] = w
        return w
    }

    func proxy(_ n: Notification) -> ProxyWindow? {
        guard let w = n.object as? ProxyWindow, !applying, wins[w.lid] === w else { return nil }
        return w
    }

    func windowDidMove(_ n: Notification) {
        guard let w = proxy(n), !w.isMiniaturized else { return }
        var o: [String: Any] = agentRect(w) as [String: Any]
        o["ev"] = "moved"; o["id"] = w.lid
        emit(o)
    }

    func windowDidResize(_ n: Notification) {
        guard let w = proxy(n), !w.isMiniaturized else { return }
        var o: [String: Any] = agentRect(w) as [String: Any]
        o["ev"] = "resized"; o["id"] = w.lid
        emit(o)
    }

    func windowDidMiniaturize(_ n: Notification) {
        if let w = proxy(n) { emit(["ev": "minimized", "id": w.lid]) }
    }

    func windowDidDeminiaturize(_ n: Notification) {
        if let w = proxy(n) { emit(["ev": "restored", "id": w.lid]) }
    }

    func windowDidBecomeKey(_ n: Notification) {
        if let w = proxy(n) { emit(["ev": "focus", "id": w.lid]) }
    }

    /// The Linux window closes; the agent removes the proxy once it has.
    func windowShouldClose(_ sender: NSWindow) -> Bool {
        if let w = sender as? ProxyWindow, wins[w.lid] === w { emit(["ev": "close", "id": w.lid]) }
        return false
    }

    /// CI: what a person does to a window, through AppKit, and the events it gives.
    var steps: [() -> Void] = []

    func runSelftest(_ w: ProxyWindow) {
        steps = [
            { w.makeKeyAndOrderFront(nil); NSApp.activate(ignoringOtherApps: true) },
            { w.setFrameOrigin(NSPoint(x: w.frame.minX + 40, y: w.frame.minY - 30)) },
            { w.setContentSize(NSSize(width: 500, height: 300)) },
            { w.miniaturize(nil) },
            { w.deminiaturize(nil) },
            { w.performClose(nil) },
            { log("selftest: events \(self.events.joined(separator: " "))") },
        ]
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { self.step() }
    }

    func step() {
        guard !steps.isEmpty else { return }
        let s = steps.removeFirst()
        s()
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.0) { self.step() }
    }
}

func runProxies(_ args: [String]) -> Never {
    setvbuf(stdout, nil, _IOLBF, 0)
    let app = NSApplication.shared
    // No Dock icon or Cmd-Tab entry of its own: the stand-ins are the Linux apps there.
    app.setActivationPolicy(.accessory)
    let p = Proxies(selftest: args.contains("--selftest"))
    app.delegate = p
    app.run()
    exit(0)
}

// MARK: - apps (contained Linux windows)

/// The app host's wire (crates/wsm-coherence/src/appwire.rs): u32 little-endian length, u8 kind,
/// then the fields (u32 / f32 little-endian, strings as u32 length + UTF-8).
struct Wire {
    var b = Data()
    mutating func u8(_ v: UInt8) { b.append(v) }
    mutating func u32(_ v: UInt32) { withUnsafeBytes(of: v.littleEndian) { b.append(contentsOf: $0) } }
    mutating func f32(_ v: Float) { u32(v.bitPattern) }
    mutating func str(_ s: String) { let d = Data(s.utf8); u32(UInt32(d.count)); b.append(d) }
    /// The message with its length in front.
    func framed() -> Data {
        var out = Data()
        withUnsafeBytes(of: UInt32(b.count).littleEndian) { out.append(contentsOf: $0) }
        out.append(b)
        return out
    }
}

struct WireReader {
    let d: Data
    var at: Int
    init(_ d: Data) { self.d = d; at = d.startIndex }
    mutating func u8() -> UInt8? { guard at < d.endIndex else { return nil }; defer { at += 1 }; return d[at] }
    mutating func u32() -> UInt32? {
        guard d.endIndex - at >= 4 else { return nil }
        var v: UInt32 = 0
        for i in 0..<4 { v |= UInt32(d[at + i]) << (8 * UInt32(i)) }
        at += 4
        return v
    }
    mutating func str() -> String? {
        guard let n = u32().map(Int.init), d.endIndex - at >= n else { return nil }
        defer { at += n }
        return String(decoding: d[at..<(at + n)], as: UTF8.self)
    }
    var rest: Data { d.subdata(in: at..<d.endIndex) }
}

/// macOS virtual key codes (positions on the keyboard) to Linux evdev codes (the same positions).
/// Cmd types as Ctrl, so Cmd+C / Cmd+V / Cmd+W do what a Mac user expects in Linux apps.
let macToEvdev: [UInt16: UInt32] = [
    0: 30, 1: 31, 2: 32, 3: 33, 4: 35, 5: 34, 6: 44, 7: 45, 8: 46, 9: 47, 10: 86, 11: 48,
    12: 16, 13: 17, 14: 18, 15: 19, 16: 21, 17: 20, 18: 2, 19: 3, 20: 4, 21: 5, 22: 7, 23: 6,
    24: 13, 25: 10, 26: 8, 27: 12, 28: 9, 29: 11, 30: 27, 31: 24, 32: 22, 33: 26, 34: 23, 35: 25,
    36: 28, 37: 38, 38: 36, 39: 40, 40: 37, 41: 39, 42: 43, 43: 51, 44: 53, 45: 49, 46: 50, 47: 52,
    48: 15, 49: 57, 50: 41, 51: 14, 53: 1,
    54: 97, 55: 29, 56: 42, 57: 58, 58: 56, 59: 29, 60: 54, 61: 100, 62: 97,
    65: 83, 67: 55, 69: 78, 71: 69, 75: 98, 76: 96, 78: 74, 81: 117,
    82: 82, 83: 79, 84: 80, 85: 81, 86: 75, 87: 76, 88: 77, 89: 71, 91: 72, 92: 73,
    96: 63, 97: 64, 98: 65, 99: 61, 100: 66, 101: 67, 103: 87, 109: 68, 111: 88,
    114: 110, 115: 102, 116: 104, 117: 111, 118: 62, 119: 107, 120: 60, 121: 109, 122: 59,
    123: 105, 124: 106, 125: 108, 126: 103,
]

/// The modifier flag each modifier key's code holds while it is down.
let modifierFlag: [UInt16: NSEvent.ModifierFlags] = [
    54: .command, 55: .command, 56: .shift, 60: .shift, 58: .option, 61: .option, 59: .control, 62: .control,
]

/// One contained Linux window's content: shows its frames, sends its input.
final class AppView: NSView {
    var id: UInt32 = 0
    var send: (Wire) -> Void = { _ in }
    /// The Linux window's size in pixels (the last frame's).
    var pixels = CGSize(width: 1, height: 1)
    var tracking: NSTrackingArea?

    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }
    override func acceptsFirstMouse(for e: NSEvent?) -> Bool { true }

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.backgroundColor = NSColor.black.cgColor
        layer?.contentsGravity = .resize
        layerContentsRedrawPolicy = .never
    }
    required init?(coder: NSCoder) { fatalError() }

    func show(_ img: CGImage) {
        pixels = CGSize(width: img.width, height: img.height)
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        layer?.contentsScale = window?.backingScaleFactor ?? 1
        layer?.contents = img
        CATransaction.commit()
    }

    override func updateTrackingAreas() {
        if let t = tracking { removeTrackingArea(t) }
        tracking = NSTrackingArea(rect: bounds, options: [.mouseMoved, .activeInKeyWindow, .inVisibleRect, .enabledDuringMouseDrag], owner: self)
        addTrackingArea(tracking!)
        super.updateTrackingAreas()
    }

    func msg(_ kind: UInt8, _ fill: (inout Wire) -> Void) {
        var w = Wire()
        w.u8(kind)
        w.u32(id)
        fill(&w)
        send(w)
    }

    func pointer(_ e: NSEvent) {
        let p = convert(e.locationInWindow, from: nil)
        let scale = window?.backingScaleFactor ?? 1
        msg(66) { $0.f32(Float(p.x * scale)); $0.f32(Float(p.y * scale)) }
    }
    func button(_ e: NSEvent, _ code: UInt32, _ down: Bool) {
        pointer(e)
        msg(67) { $0.u32(code); $0.u8(down ? 1 : 0) }
    }
    override func mouseMoved(with e: NSEvent) { pointer(e) }
    override func mouseDragged(with e: NSEvent) { pointer(e) }
    override func rightMouseDragged(with e: NSEvent) { pointer(e) }
    override func otherMouseDragged(with e: NSEvent) { pointer(e) }
    override func mouseDown(with e: NSEvent) {
        window?.makeFirstResponder(self)
        // Ctrl-click is the Mac's right click.
        button(e, e.modifierFlags.contains(.control) ? 0x111 : 0x110, true)
    }
    override func mouseUp(with e: NSEvent) {
        button(e, 0x110, false)
        button(e, 0x111, false)
    }
    override func rightMouseDown(with e: NSEvent) { button(e, 0x111, true) }
    override func rightMouseUp(with e: NSEvent) { button(e, 0x111, false) }
    override func otherMouseDown(with e: NSEvent) { button(e, otherButton(e), true) }
    override func otherMouseUp(with e: NSEvent) { button(e, otherButton(e), false) }
    func otherButton(_ e: NSEvent) -> UInt32 {
        switch e.buttonNumber { case 3: return 0x113; case 4: return 0x114; default: return 0x112 }
    }
    override func scrollWheel(with e: NSEvent) {
        pointer(e)
        // AppKit's deltas are "natural" already; positive y in the wire scrolls down (content up).
        let precise = e.hasPreciseScrollingDeltas
        let k: CGFloat = precise ? 1 : 15
        msg(68) { $0.f32(Float(-e.scrollingDeltaX * k)); $0.f32(Float(-e.scrollingDeltaY * k)); $0.u8(precise ? 0 : 1) }
    }

    func key(_ code: UInt16, _ down: Bool) {
        // On an ISO keyboard macOS swaps the codes of the key left of 1 (10 there) and the key
        // right of left Shift (50); the table is for ANSI.
        let iso = Int(KBGetLayoutType(Int16(LMGetKbdType()))) == kKeyboardISO
        let code = iso && code == 10 ? 50 : iso && code == 50 ? 10 : code
        guard let k = macToEvdev[code] else { return }
        msg(69) { $0.u32(k); $0.u8(down ? 1 : 0) }
    }
    override func keyDown(with e: NSEvent) {
        // Linux apps repeat keys themselves.
        if !e.isARepeat { key(e.keyCode, true) }
    }
    override func keyUp(with e: NSEvent) { key(e.keyCode, false) }
    override func flagsChanged(with e: NSEvent) {
        if e.keyCode == 57 { key(57, true); key(57, false); return }  // Caps Lock: a press each change
        guard let f = modifierFlag[e.keyCode] else { return }
        key(e.keyCode, e.modifierFlags.contains(f))
    }
    // Cmd+key combinations go to the Linux app, not to the (empty) macOS menu.
    override func performKeyEquivalent(with e: NSEvent) -> Bool {
        guard window?.firstResponder === self, e.type == .keyDown else { return false }
        if e.modifierFlags.contains(.command) && (e.keyCode == 12 || e.keyCode == 4) { return false }  // Cmd+Q, Cmd+H stay macOS's
        keyDown(with: e)
        return true
    }
}

final class Apps: NSObject, NSApplicationDelegate, NSWindowDelegate {
    let host: String
    let port: UInt16
    let token: String
    let selftest: Bool
    var fd: Int32 = -1                       // written on `out` only
    let out = DispatchQueue(label: "apps-out")
    var windows: [UInt32: NSWindow] = [:]    // main thread
    var views: [UInt32: AppView] = [:]       // main thread
    var frames = 0

    init(host: String, port: UInt16, token: String, selftest: Bool) {
        self.host = host
        self.port = port
        self.token = token
        self.selftest = selftest
    }

    func applicationDidFinishLaunching(_ n: Notification) {
        Thread.detachNewThread { self.run() }
    }

    func send(_ w: Wire) {
        let d = w.framed()
        out.async { if self.fd >= 0 { _ = HTTP.writeAll(self.fd, d) } }
    }

    /// Connects (again, with a growing pause, for as long as it runs) and reads the app host.
    func run() {
        var pause = 1.0
        while true {
            let started = Date()
            if let fd = HTTP(host: host, port: port, prefix: "/").connect() {
                out.sync { self.fd = fd }
                var hello = Wire()
                // JPEG (bit 0) for older app hosts; lossless deltas (bit 2) where it has them.
                hello.u8(64); hello.str(token); hello.u8(1 | 4); hello.u8(85)
                pictures = [:]
                send(hello)
                log("apps: connected to \(host):\(port)")
                read(fd)
                out.sync { close(self.fd); self.fd = -1 }
                DispatchQueue.main.sync {
                    for w in self.windows.values { w.delegate = nil; w.close() }
                    self.windows = [:]
                    self.views = [:]
                }
                log("apps: disconnected")
            }
            if selftest { exit(1) }
            pause = Date().timeIntervalSince(started) > 30 ? 1 : min(pause * 2, 15)
            Thread.sleep(forTimeInterval: pause)
        }
    }

    /// Each window's picture so far (BGRX), for lossless deltas; only the reading thread uses it.
    var pictures: [UInt32: (w: Int, h: Int, px: Data)] = [:]

    /// Applies a delta frame (count, then rectangles x, y, w, h, length, raw LZ4 of the BGRX rows)
    /// to the window's picture, and returns the picture as an image.
    func applyDelta(_ id: UInt32, _ w: Int, _ h: Int, _ d: Data) -> CGImage? {
        guard w > 0, h > 0, w <= 16384, h <= 16384 else { return nil }
        var pic: (w: Int, h: Int, px: Data) = pictures[id] ?? (w: w, h: h, px: Data(count: w * h * 4))
        if pic.w != w || pic.h != h { pic = (w: w, h: h, px: Data(count: w * h * 4)) }
        var r = WireReader(d)
        guard let count = r.u32() else { return nil }
        var rows = Data()
        for _ in 0..<count {
            guard let x = r.u32().map(Int.init), let y = r.u32().map(Int.init), let rw = r.u32().map(Int.init),
                  let rh = r.u32().map(Int.init), let n = r.u32().map(Int.init),
                  x + rw <= w, y + rh <= h, r.d.endIndex - r.at >= n else { return nil }
            let want = rw * rh * 4
            if rows.count < want { rows = Data(count: want) }
            let got = rows.withUnsafeMutableBytes { dst in
                r.d.withUnsafeBytes { src in
                    compression_decode_buffer(dst.bindMemory(to: UInt8.self).baseAddress!, want,
                                              src.bindMemory(to: UInt8.self).baseAddress! + (r.at - r.d.startIndex), n,
                                              nil, COMPRESSION_LZ4_RAW)
                }
            }
            guard got == want else { return nil }
            r.at += n
            pic.px.withUnsafeMutableBytes { dst in
                rows.withUnsafeBytes { src in
                    for i in 0..<rh {
                        memcpy(dst.baseAddress! + ((y + i) * w + x) * 4, src.baseAddress! + i * rw * 4, rw * 4)
                    }
                }
            }
        }
        pictures[id] = pic
        // The image keeps its own copy: the next delta changes the picture under it otherwise.
        guard let provider = CGDataProvider(data: Data(pic.px) as CFData) else { return nil }
        return CGImage(width: w, height: h, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: w * 4,
                       space: CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB(),
                       bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue),
                       provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent)
    }

    func readFull(_ fd: Int32, _ n: Int) -> Data? {
        var d = Data(count: n)
        var got = 0
        while got < n {
            let r = d.withUnsafeMutableBytes { Darwin.read(fd, $0.baseAddress! + got, n - got) }
            if r <= 0 { return nil }
            got += r
        }
        return d
    }

    func read(_ fd: Int32) {
        while true {
            guard let head = readFull(fd, 4) else { return }
            var hr = WireReader(head)
            guard let n = hr.u32(), n > 0, n < 200_000_000, let body = readFull(fd, Int(n)) else { return }
            var r = WireReader(body)
            switch r.u8() {
            case 1:  // WINDOW
                guard let id = r.u32(), let w = r.u32(), let h = r.u32(), let title = r.str(), let appId = r.str() else { return }
                DispatchQueue.main.async { self.window(id, Int(w), Int(h), title, appId) }
            case 2:  // FRAME
                guard let id = r.u32(), let fw = r.u32(), let fh = r.u32(), let fmt = r.u8() else { continue }
                let img: CGImage
                if fmt == 4, let i = applyDelta(id, Int(fw), Int(fh), r.rest) {
                    img = i
                } else if fmt == 1, let src = CGImageSourceCreateWithData(r.rest as CFData, nil),
                          let i = CGImageSourceCreateImageAtIndex(src, 0, nil) {
                    img = i
                } else {
                    log("apps: a frame of window \(id) it could not read (format \(fmt))")
                    DispatchQueue.main.async { self.next(id) }
                    continue
                }
                DispatchQueue.main.async {
                    guard let v = self.views[id] else { return }
                    v.show(img)
                    self.frames += 1
                    if self.frames == 1 || self.frames % 1000 == 0 { log("apps: frame \(self.frames)") }
                    if self.selftest && self.frames == 3 { self.runSelftest(id) }
                    self.next(id)
                }
            case 3:  // GONE
                guard let id = r.u32() else { return }
                pictures[id] = nil
                DispatchQueue.main.async {
                    if let w = self.windows.removeValue(forKey: id) { w.delegate = nil; w.close() }
                    self.views[id] = nil
                }
            default:
                continue
            }
        }
    }

    /// CI: type A into the window through AppKit's own event path, then leave a few seconds for
    /// the window list to see the window.
    func runSelftest(_ id: UInt32) {
        guard let win = windows[id] else { return }
        for type in [NSEvent.EventType.keyDown, .keyUp] {
            if let e = NSEvent.keyEvent(with: type, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: win.windowNumber,
                                        context: nil, characters: "a", charactersIgnoringModifiers: "a", isARepeat: false, keyCode: 0) {
                NSApp.sendEvent(e)
            }
        }
        log("apps: selftest ok (\(frames) frames, \(win.title))")
        DispatchQueue.main.asyncAfter(deadline: .now() + 5) { exit(0) }
    }

    func next(_ id: UInt32) {
        var w = Wire()
        w.u8(65); w.u32(id)
        send(w)
    }

    func idOf(_ n: Notification) -> UInt32? {
        guard let w = n.object as? NSWindow else { return nil }
        return windows.first(where: { $0.value === w })?.key
    }

    func window(_ id: UInt32, _ w: Int, _ h: Int, _ title: String, _ appId: String) {
        let label = title.isEmpty ? appId : title
        if let win = windows[id] {
            win.title = label
            // The app chose another size itself: follow it (not while the person drags an edge).
            let scale = win.backingScaleFactor
            let want = NSSize(width: CGFloat(w) / scale, height: CGFloat(h) / scale)
            if !win.inLiveResize, let v = views[id], abs(v.bounds.width - want.width) > 1 || abs(v.bounds.height - want.height) > 1 {
                win.setContentSize(want)
            }
            return
        }
        let scale = NSScreen.main?.backingScaleFactor ?? 1
        let v = AppView(frame: NSRect(x: 0, y: 0, width: CGFloat(w) / scale, height: CGFloat(h) / scale))
        v.id = id
        v.send = { [weak self] m in self?.send(m) }
        let win = NSWindow(contentRect: v.frame, styleMask: [.titled, .closable, .miniaturizable, .resizable],
                           backing: .buffered, defer: false)
        win.title = label
        win.contentView = v
        win.delegate = self
        win.isReleasedWhenClosed = false
        win.tabbingMode = .disallowed
        win.acceptsMouseMovedEvents = true
        win.contentMinSize = NSSize(width: 120, height: 80)
        if let last = windows.values.max(by: { $0.windowNumber < $1.windowNumber }) {
            win.setFrameTopLeftPoint(win.cascadeTopLeft(from: NSPoint(x: last.frame.minX, y: last.frame.maxY)))
        } else {
            win.center()
        }
        windows[id] = win
        views[id] = v
        win.makeKeyAndOrderFront(nil)
        win.makeFirstResponder(v)
        NSApp.activate(ignoringOtherApps: true)
        next(id)
    }

    func resized(_ n: Notification) {
        guard let id = idOf(n), let win = windows[id], let v = views[id] else { return }
        let s = win.backingScaleFactor
        var m = Wire()
        m.u8(70); m.u32(id); m.u32(UInt32(max(1, v.bounds.width * s))); m.u32(UInt32(max(1, v.bounds.height * s)))
        send(m)
    }
    // While dragging an edge too, so the app follows live (the host turns each into a mode change).
    func windowDidResize(_ n: Notification) { resized(n) }
    func windowDidEndLiveResize(_ n: Notification) { resized(n) }

    func windowShouldClose(_ w: NSWindow) -> Bool {
        // The Linux app decides (it may ask to save); its window going away closes this one.
        guard let id = windows.first(where: { $0.value === w })?.key else { return true }
        var m = Wire()
        m.u8(71); m.u32(id)
        send(m)
        return false
    }
    func windowDidBecomeKey(_ n: Notification) {
        guard let id = idOf(n) else { return }
        var m = Wire()
        m.u8(72); m.u32(id)
        send(m)
    }
    func windowDidResignKey(_ n: Notification) {
        guard let id = idOf(n) else { return }
        var m = Wire()
        m.u8(73); m.u32(id)
        send(m)
    }
    func applicationShouldTerminateAfterLastWindowClosed(_ a: NSApplication) -> Bool { false }
}

func runApps(_ args: [String]) -> Never {
    guard let port = arg("--port", args).flatMap({ UInt16($0) }), let token = arg("--token", args) else {
        log("apps needs --port PORT --token TOKEN [--host 10.0.2.2]")
        exit(2)
    }
    let app = NSApplication.shared
    app.setActivationPolicy(.regular)
    let a = Apps(host: arg("--host", args) ?? "10.0.2.2", port: port, token: token, selftest: args.contains("--selftest"))
    app.delegate = a
    app.run()
    exit(0)
}

// MARK: - main

let args = Array(CommandLine.arguments.dropFirst())
switch args.first {
case "windows": runWindows(args)
case "view": runView(args)
case "tray": runTray(args)
case "proxies": runProxies(args)
case "apps": runApps(args)
case "activate":
    if let p = args.dropFirst().first.flatMap({ pid_t($0) }), let a = NSRunningApplication(processIdentifier: p) {
        a.activate(options: [.activateAllWindows])
    }
case "version": print(bridgeVersion)
default:
    log("usage: wsmbridge windows|view|tray|proxies|apps|activate|version (see the source header)")
    exit(2)
}

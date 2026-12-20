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

func runView(_ args: [String]) -> Never {
    guard let u = arg("--url", args), let url = URL(string: u), let host = url.host, let port = url.port else {
        log("view needs --url http://10.0.2.2:PORT/TOKEN/")
        exit(2)
    }
    var prefix = url.path.isEmpty ? "/" : url.path
    if !prefix.hasSuffix("/") { prefix += "/" }
    let app = NSApplication.shared
    app.setActivationPolicy(.regular)
    let v = Viewer(http: HTTP(host: host, port: UInt16(port), prefix: prefix), title: arg("--title", args) ?? "Linux",
                   selftest: args.contains("--selftest"))
    app.delegate = v
    app.run()
    exit(0)
}

// MARK: - main

let args = Array(CommandLine.arguments.dropFirst())
switch args.first {
case "windows": runWindows(args)
case "view": runView(args)
case "activate":
    if let p = args.dropFirst().first.flatMap({ pid_t($0) }), let a = NSRunningApplication(processIdentifier: p) {
        a.activate(options: [.activateAllWindows])
    }
case "version": print(bridgeVersion)
default:
    log("usage: wsmbridge windows|view|activate|version (see the source header)")
    exit(2)
}

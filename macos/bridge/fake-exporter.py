# Stands in for the host in CI: wsm-coherence's exporter (one JPEG as an MJPEG stream at
# /tok/stream; every POST, i.e. key, resize, close, appended to a log) and the app bridge's tray
# (tray/list, trayicon/<id>, clicks logged as GET lines). Prints its port.
import http.server, socketserver, sys, time
jpeg = open(sys.argv[1], 'rb').read()
log = sys.argv[2]
png = open(sys.argv[3], 'rb').read() if len(sys.argv) > 3 else b''
TRAY = ('item\tsteam\tSteam\tabc123\n'
        'menu\tsteam\t1\t1\tLibrary\t1\n'
        'menu\tsteam\t2\t1\t-\t1\n'
        'menu\tsteam\t4\t1\tStatus\t1\n'
        'menu\tsteam\t5\t2\tAway\t0\n'
        'item\tnm\tNetwork\t\n').encode()
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def reply(self, body, ty='text/plain'):
        self.send_response(200); self.send_header('Content-Type', ty); self.send_header('Content-Length', str(len(body))); self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        if self.path == '/tok/tray/list': return self.reply(TRAY)
        if self.path == '/tok/trayicon/steam' and png: return self.reply(png, 'image/png')
        if self.path.startswith('/tok/tray/'):
            with open(log, 'a') as f: f.write('GET ' + self.path + '\n')
            return self.reply(b'ok')
        if self.path != '/tok/stream':
            self.send_response(404); self.end_headers(); return
        self.send_response(200)
        self.send_header('Content-Type', 'multipart/x-mixed-replace; boundary=wsmframe')
        self.end_headers()
        try:
            while True:
                self.wfile.write(b'--wsmframe\r\nContent-Type: image/jpeg\r\nContent-Length: %d\r\n\r\n' % len(jpeg) + jpeg + b'\r\n')
                self.wfile.flush(); time.sleep(0.1)
        except (BrokenPipeError, ConnectionResetError):
            pass
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get('Content-Length', 0)))
        with open(log, 'a') as f: f.write(self.path + ' ' + body.decode() + '\n')
        self.send_response(204); self.end_headers()
class S(socketserver.ThreadingMixIn, http.server.HTTPServer): daemon_threads = True
s = S(('127.0.0.1', 0), H)
print(s.server_address[1], flush=True)
s.serve_forever()

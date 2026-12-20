# Stands in for wsm-coherence's exporter in CI: serves one JPEG as an MJPEG stream at /tok/stream
# and appends every POST (key, resize, close) to a log. Prints its port.
import http.server, socketserver, sys, time
jpeg = open(sys.argv[1], 'rb').read()
log = sys.argv[2]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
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

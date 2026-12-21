import os
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        body = f"{VERSION}\n".encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


ThreadingHTTPServer.request_queue_size = 128

VERSION = sys.argv[1]
host, port = sys.argv[2].rsplit(":", 1)
pidfile = sys.argv[3]
hold = float(sys.argv[4]) if len(sys.argv) > 4 else 1.0

server = ThreadingHTTPServer((host, int(port)), Handler)
r, w = os.pipe()
if os.fork() > 0:
    os.close(w)
    os.read(r, 1)
    time.sleep(hold)
    os._exit(0)
os.close(r)
os.setsid()
with open(pidfile, "w") as f:
    f.write(f"{os.getpid()}\n")
os.write(w, b"1")
os.close(w)
server.serve_forever()

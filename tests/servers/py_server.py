import os
import sys
import time
from http.server import BaseHTTPRequestHandler, HTTPServer, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path.startswith("/slow"):
            secs = float(self.path.split("=", 1)[1]) if "=" in self.path else 3.0
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.end_headers()
            self.wfile.write(f"{VERSION} slow start\n".encode())
            self.wfile.flush()
            end = time.time() + secs
            while time.time() < end:
                time.sleep(0.1)
                self.wfile.write(b".")
                self.wfile.flush()
            self.wfile.write(f"\n{VERSION} slow done\n".encode())
            return
        body = f"{VERSION}\n".encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


ThreadingHTTPServer.request_queue_size = 128


class V6Server(ThreadingHTTPServer):
    import socket
    address_family = socket.AF_INET6


VERSION = sys.argv[1]
args = sys.argv[2:]
systemd = "--systemd" in args
addrs = [a for a in args if a != "--systemd"] or ["0.0.0.0:8000"]
servers = []
if systemd and os.environ.get("LISTEN_PID") == str(os.getpid()):
    import socket
    for i in range(int(os.environ["LISTEN_FDS"])):
        sock = socket.socket(fileno=3 + i)
        srv = ThreadingHTTPServer(sock.getsockname()[:2], Handler, bind_and_activate=False)
        srv.socket.close()
        srv.socket = sock
        servers.append(srv)
    addrs = [f"fd {3 + i}" for i in range(len(servers))]
for a in [] if servers else addrs:
    host, port = a.rsplit(":", 1)
    if host.startswith("["):
        servers.append(V6Server((host[1:-1], int(port)), Handler))
    else:
        servers.append(ThreadingHTTPServer((host, int(port)), Handler))
print(f"{VERSION} pid {os.getpid()} serving on {', '.join(addrs)}", flush=True)
import threading
for s in servers[1:]:
    threading.Thread(target=s.serve_forever, daemon=True).start()
servers[0].serve_forever()

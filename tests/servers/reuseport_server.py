import socket, sys, threading, os
v = sys.argv[1]
socks = []
for i in range(2):
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
    s.bind(("0.0.0.0", int(sys.argv[2])))
    s.listen(128)
    socks.append(s)
def serve(s, n):
    while True:
        c, _ = s.accept()
        c.recv(1000)
        body = f"{v}\n".encode()
        c.sendall(b"HTTP/1.0 200 OK\r\nContent-Length: %d\r\n\r\n%s" % (len(body), body))
        c.close()
for i, s in enumerate(socks):
    threading.Thread(target=serve, args=(s, i)).start()
print(v, os.getpid(), flush=True)

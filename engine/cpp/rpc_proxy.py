"""Local HTTP -> HTTPS JSON-RPC forwarder (DEVNET). Keep-alive pooled connections (public devnet limits new connections per IP)."""

import http.server, http.client, sys, time, threading, queue
import os

HOST = os.environ.get("PROXY_HOST", "api.devnet.solana.com")
POOL = queue.Queue()
RATE = float(os.environ.get("PROXY_RPS", "9"))
LK = threading.Lock()
NEXT = [0.0]


def gate():
    with LK:
        t = max(time.time(), NEXT[0])
        NEXT[0] = t + 1 / RATE
    time.sleep(max(0, t - time.time()))


for _ in range(4):
    POOL.put(None)


def call(body):
    c = POOL.get()
    try:
        for i in range(30):
            gate()
            try:
                if c is None:
                    c = http.client.HTTPSConnection(HOST, timeout=30)
                c.request("POST", "/", body, {"Content-Type": "application/json", "Connection": "keep-alive"})
                r = c.getresponse()
                d = r.read()
                if r.status == 429:
                    time.sleep(min(5, 1 + i))
                    continue
                return d
            except Exception:
                try:
                    c.close()
                except Exception:
                    pass
                c = None
                time.sleep(min(5, 1 + i))
        return b'{"jsonrpc":"2.0","id":1,"error":{"message":"proxy"}}'
    finally:
        POOL.put(c)


class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def do_POST(self):
        r = call(self.rfile.read(int(self.headers["Content-Length"])))
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(r)))
        self.end_headers()
        self.wfile.write(r)

    def log_message(self, *a):
        pass


http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()

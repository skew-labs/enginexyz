# Mock of the Jupiter swap API for local tests. The "swap" is real SPL work on the validator: the user's input tokens go to a
# sink (Transfer) and output tokens are minted to the user (MintTo; the test mints have the MM key as mint authority).
# MODE file: "ok" delivers the quoted amount, "short" delivers one unit under the threshold (assert_state must revert all).
import http.server, json, sys, urllib.parse, base64, struct

CFG = json.load(open(sys.argv[2]))
RATE = CFG["rate"]  # output units per input unit, by direction "in>out"


def ix(pid, accs, data):
    return {
        "programId": pid,
        "accounts": [{"pubkey": k, "isSigner": s, "isWritable": w} for k, s, w in accs],
        "data": base64.b64encode(data).decode(),
    }


class H(http.server.BaseHTTPRequestHandler):
    def reply(self, o):
        b = json.dumps(o).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def do_GET(self):
        q = dict(urllib.parse.parse_qsl(urllib.parse.urlparse(self.path).query))
        amt = int(q["amount"])
        out = int(amt * RATE[q["inputMint"] + ">" + q["outputMint"]])
        self.reply(
            {
                "inputMint": q["inputMint"],
                "outputMint": q["outputMint"],
                "inAmount": str(amt),
                "outAmount": str(out),
                "otherAmountThreshold": str(int(out * (1 - int(q["slippageBps"]) / 1e4))),
            }
        )

    def do_POST(self):
        b = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        q = b["quoteResponse"]
        user = b["userPublicKey"]
        T = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"
        give = (
            int(q["outAmount"])
            if open(CFG["mode_file"]).read().strip() == "ok"
            else int(q["otherAmountThreshold"]) - 1
        )
        a = CFG["accounts"]
        self.reply(
            {
                "setupInstructions": [
                    ix(
                        T,
                        [
                            (a[q["inputMint"]], False, True),
                            (CFG["sink"][q["inputMint"]], False, True),
                            (user, True, False),
                        ],
                        bytes([3]) + struct.pack("<Q", int(q["inAmount"])),
                    )
                ],
                "swapInstruction": ix(
                    T,
                    [(q["outputMint"], False, True), (a[q["outputMint"]], False, True), (user, True, False)],
                    bytes([7]) + struct.pack("<Q", give),
                ),
                "cleanupInstruction": None,
                "addressLookupTableAddresses": [CFG["alt"]],
            }
        )

    def log_message(self, *a):
        pass


http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()

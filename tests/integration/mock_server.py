#!/usr/bin/env python3
"""HTTP + DNS mock for running the integration scenarios against the Rust binary.

It has no behaviour of its own: every HTTP request is translated back into the
curl command line the Bash script used and answered by tests/integration/bin/curl
(the same stub the Bash run uses), and DNS answers come from $HDATA/dns/<name>.<TYPE>
like tests/integration/bin/dig. So both implementations see the same fake
Cloudflare, Telegram and hayahora, and calls.log has the same lines.

The current case directory ($HDATA) is read from --ctl on every request.

  /cf/...        -> https://api.cloudflare.com/...   (TOGGLE_TEST_CF_API_BASE=http://127.0.0.1:P/cf/client/v4)
  /tg/...        -> https://api.telegram.org/...     (TOGGLE_TEST_TELEGRAM_API_BASE=http://127.0.0.1:P/tg)
  /hayahora/...  -> https://hayahora.futbol/...      (HAYAHORA_API=http://127.0.0.1:P/hayahora/estado/data.json)

A curl failure (exit != 0, e.g. the 28 of patch_ambiguous) closes the connection
without a response; `curl -f` exit 22 on the feed is answered with feed_code.
"""
import argparse
import ipaddress
import os
import socket
import struct
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
STUB_CURL = os.path.join(HERE, "bin", "curl")


def current_hdata(ctl):
    with open(ctl) as f:
        return f.read().strip()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"
    ctl = None

    def log_message(self, *args):
        pass

    def _handle(self):
        hdata = current_hdata(self.ctl)
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length).decode("utf-8", "surrogateescape") if length else ""
        path = self.path
        if path.startswith("/cf/"):
            url = "https://api.cloudflare.com/" + path[len("/cf/"):]
            args = ["-s", "-w", "\n%{http_code}", "-X", self.command,
                    "-H", "Authorization: " + (self.headers.get("Authorization") or ""),
                    "-H", "Content-Type: application/json", url]
            if body:
                args += ["-d", body]
            kind = "cf"
        elif path.startswith("/tg/"):
            url = "https://api.telegram.org/" + path[len("/tg/"):]
            args = ["-s", "--max-time", "10", url, "-H", "Content-Type: application/json",
                    "--data-binary", body]
            kind = "tg"
        elif path.startswith("/hayahora/"):
            url = "https://hayahora.futbol/" + path[len("/hayahora/"):]
            args = ["-sf", "--compressed", "--max-time", "15", url]
            kind = "feed"
        else:
            self.send_error(404)
            return
        env = dict(os.environ, HDATA=hdata)
        proc = subprocess.run([STUB_CURL] + args, env=env, capture_output=True)
        out = proc.stdout
        if kind == "cf":
            if proc.returncode != 0:
                self.close_connection = True
                return
            out, _, code = out.rpartition(b"\n")
            self._reply(int(code), out)
        elif kind == "feed":
            if proc.returncode == 22:
                try:
                    code = int(open(os.path.join(hdata, "feed_code")).read().strip())
                except OSError:
                    code = 500
                self._reply(code, b"")
            elif proc.returncode != 0:
                self.close_connection = True
            else:
                self._reply(200, out)
        else:
            if proc.returncode != 0:
                self.close_connection = True
            else:
                self._reply(200, out)

    def _reply(self, code, payload):
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    do_GET = _handle
    do_POST = _handle
    do_PATCH = _handle


# --- DNS ----------------------------------------------------------------------

TYPES = {1: "A", 28: "AAAA"}


def parse_query(data):
    qid, flags, qd = struct.unpack("!HHH", data[:6])
    pos, labels = 12, []
    while data[pos]:
        n = data[pos]
        labels.append(data[pos + 1:pos + 1 + n].decode("ascii", "replace"))
        pos += 1 + n
    qend = pos + 5
    qtype = struct.unpack("!H", data[pos + 1:pos + 3])[0]
    ecs = ""
    rest = data[qend:]
    # OPT record: name(0) type(41) class ttl rdlen rdata
    if len(rest) >= 11 and rest[0] == 0 and struct.unpack("!H", rest[1:3])[0] == 41:
        rdlen = struct.unpack("!H", rest[9:11])[0]
        opts = rest[11:11 + rdlen]
        i = 0
        while i + 4 <= len(opts):
            code, olen = struct.unpack("!HH", opts[i:i + 4])
            if code == 8:
                fam, src = struct.unpack("!HB", opts[i + 4:i + 7])
                addr = opts[i + 8:i + 4 + olen] + b"\0" * 4
                ecs = " +subnet=%s/%d" % (socket.inet_ntoa(addr[:4]), src)
            i += 4 + olen
    return qid, ".".join(labels), qtype, data[12:qend], ecs


def dns_loop(sock, ctl):
    while True:
        data, addr = sock.recvfrom(4096)
        try:
            qid, name, qtype, question, ecs = parse_query(data)
        except Exception:
            continue
        hdata = current_hdata(ctl)
        tname = TYPES.get(qtype, str(qtype))
        with open(os.path.join(hdata, "dig.log"), "a") as log:
            log.write("%s %s @mock%s %s %s\n" % (tname, name, ecs, name, tname))
        answers = []
        try:
            with open(os.path.join(hdata, "dns", "%s.%s" % (name, tname))) as f:
                for line in f:
                    line = line.strip()
                    try:
                        ip = ipaddress.ip_address(line)
                    except ValueError:
                        continue
                    if qtype == 1 and ip.version == 4:
                        answers.append(struct.pack("!HHHIH", 0xC00C, 1, 1, 60, 4) + ip.packed)
                    elif qtype == 28 and ip.version == 6:
                        answers.append(struct.pack("!HHHIH", 0xC00C, 28, 1, 60, 16) + ip.packed)
        except OSError:
            pass
        header = struct.pack("!HHHHHH", qid, 0x8180, 1, len(answers), 0, 0)
        sock.sendto(header + question + b"".join(answers), addr)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--ctl", required=True, help="file holding the current HDATA path")
    ap.add_argument("--ports", required=True, help="file to write '<http> <dns>' into")
    a = ap.parse_args()
    Handler.ctl = a.ctl
    httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    udp.bind(("127.0.0.1", 0))
    threading.Thread(target=dns_loop, args=(udp, a.ctl), daemon=True).start()
    tmp = a.ports + ".tmp"
    with open(tmp, "w") as f:
        f.write("%d %d\n" % (httpd.server_address[1], udp.getsockname()[1]))
    os.rename(tmp, a.ports)
    httpd.serve_forever()


if __name__ == "__main__":
    main()

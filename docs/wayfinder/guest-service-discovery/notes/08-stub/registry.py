#!/usr/bin/env python3
"""Throwaway reference registry for docs/wayfinder/guest-service-discovery ticket 08.

Implements the contract settled in tickets 04-07, deliberately small:
  PUT  /v1/register                      body: {name, guest, endpoints[], txt, ttl_secs}
  GET  /v1/discover[?guest=LABEL]        ETag = generation, If-None-Match -> 304
  DELETE /v1/services/NAME?guest=&port=  204 | 404
  auth: Authorization: Bearer <base64(label)>.<hmac_hex(secret,label)>
NOT cang code. Throwaway.
"""
import base64, hashlib, hmac, json, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse, parse_qs

TTL_DEFAULT = 30
REAP_SECS = 5
STATE = {}            # key -> record
LOCK = threading.Lock()
GEN = [0]
CFG = {}

def now():
    return int(time.time())

def mint(secret: bytes, label: str) -> str:
    enc = base64.urlsafe_b64encode(label.encode()).decode().rstrip("=")
    mac = hmac.new(secret, label.encode(), hashlib.sha256).hexdigest()
    return enc + "." + mac

def label_of(secret: bytes, token: str):
    try:
        enc, mac = token.split(".", 1)
        label = base64.urlsafe_b64decode(enc + "=" * (-len(enc) % 4)).decode()
    except Exception:
        return None
    return label if hmac.compare_digest(mint(secret, label), token) else None

def expire():
    t = now()
    with LOCK:
        dead = [k for k, r in STATE.items() if r["expires_at_unix_secs"] <= t]
        for k in dead:
            del STATE[k]
        if dead:
            GEN[0] += 1

def reaper():
    while True:
        time.sleep(REAP_SECS)
        expire()

def dump(guest=None):
    expire()
    with LOCK:
        rows = {}
        for (name, g, addr, port), r in STATE.items():
            if guest is not None and g not in (guest, "*"):
                continue
            svc = rows.setdefault((name, g), {"name": name,
                                              "fqdn": "_%s._tcp.svc.cang.internal" % name,
                                              "guest": g, "endpoints": [],
                                              "txt": r["txt"],
                                              "registered_at_unix_secs": r["registered_at_unix_secs"],
                                              "expires_at_unix_secs": r["expires_at_unix_secs"]})
            svc["endpoints"].append({"target": r["target"], "addr": addr, "port": port,
                                     "proto": "tcp", "priority": r["priority"], "weight": r["weight"]})
        return {"generation": GEN[0], "services": list(rows.values())}

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/" + "1.1"
    def log_message(self, *a):
        pass

    def _send(self, code, body=None, headers=()):
        payload = b"" if body is None else json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        for k, v in headers:
            self.send_header(k, v)
        self.end_headers()
        if payload:
            self.wfile.write(payload)

    def _err(self, code, c, m):
        self._send(code, {"error": {"code": c, "message": m}})

    def _auth(self):
        """Returns the token's label, or None after sending 401."""
        if CFG["auth"] == "none":
            return "*"
        h = self.headers.get("Authorization", "")
        if not h.startswith("Bearer "):
            self._err(401, "unauthenticated", "missing bearer token")
            return None
        label = label_of(CFG["secret"], h[7:].strip())
        if label is None:
            self._err(401, "unauthenticated", "unknown or rotated-out token")
            return None
        return label

    def do_PUT(self):
        n = int(self.headers.get("Content-Length", "0"))
        try:
            body = json.loads(self.rfile.read(n) or b"{}")
            name = body["name"]; guest = body["guest"]; eps = body["endpoints"]
            ttl = int(body.get("ttl_secs", TTL_DEFAULT))
            if not name or not guest or not eps or ttl < 5 or ttl > 600:
                raise ValueError("bad field")
        except Exception as e:
            return self._err(400, "bad_request", "malformed body: %s" % e)
        t = now()
        with LOCK:
            for ep in eps:
                key = (name, guest, ep["addr"], int(ep["port"]))
                STATE[key] = {"target": ep.get("target", "host.containers.internal"),
                              "txt": body.get("txt", {}),
                              "priority": int(ep.get("priority", 0)),
                              "weight": int(ep.get("weight", 0)),
                              "registered_at_unix_secs": t,
                              "expires_at_unix_secs": t + ttl}
            GEN[0] += 1
        self._send(200, {"generation": GEN[0], "services": dump()[ "services" ]})

    def do_GET(self):
        u = urlparse(self.path)
        if u.path != "/v1/discover":
            return self._err(404, "not_found", "no such route")
        label = self._auth()
        if label is None:
            return
        q = parse_qs(u.query)
        want = q.get("guest", [None])[0]
        if CFG["auth"] != "none":
            if want is not None and want not in (label, "*"):
                return self._err(401, "label_mismatch",
                                 "token for %r cannot ask for %r" % (label, want))
            want = label if label != "*" else None
        body = dump(want)
        etag = '"%d"' % body["generation"]
        if self.headers.get("If-None-Match") == etag:
            self.send_response(304)
            self.send_header("ETag", etag)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        self._send(200, body, [("ETag", etag)])

    def do_DELETE(self):
        u = urlparse(self.path)
        if not u.path.startswith("/v1/services/"):
            return self._err(404, "not_found", "no such route")
        name = u.path.rsplit("/", 1)[-1]
        q = parse_qs(u.query)
        guest = q.get("guest", [None])[0]
        port = q.get("port", [None])[0]
        port = int(port) if port is not None else None
        with LOCK:
            keys = [k for k in STATE
                    if k[0] == name and (guest is None or k[1] == guest)
                    and (port is None or k[3] == port)]
            for k in keys:
                del STATE[k]
            if keys:
                GEN[0] += 1
        if not keys:
            return self._err(404, "not_found", "no such registration")
        self.send_response(204)
        self.send_header("Content-Length", "0")
        self.end_headers()

def main():
    argv = sys.argv[1:]
    if argv and argv[0] == "mint":
        label = argv[argv.index("--label") + 1]
        secret = open(argv[argv.index("--secret-file") + 1], "rb").read().strip()
        print(mint(secret, label)); return
    def opt(k, d):
        return argv[argv.index(k) + 1] if k in argv else d
    bind, port = opt("--bind", "127.0.0.1"), int(opt("--port", "47311"))
    CFG["auth"] = opt("--auth", "token")
    CFG["secret"] = open(opt("--secret-file", "/tmp/probe08-secret"), "rb").read().strip()
    threading.Thread(target=reaper, daemon=True).start()
    srv = ThreadingHTTPServer((bind, port), H)
    srv.daemon_threads = True
    print("registry listening on %s:%d auth=%s" % (bind, port, CFG["auth"]), flush=True)
    srv.serve_forever()

if __name__ == "__main__":
    main()

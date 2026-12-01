#!/usr/bin/env python3
"""Stub service `foo`: serves one endpoint and keeps its registry lease alive.

Renews by re-PUTting every 10s (ticket 05 Q3: renewal IS a re-PUT), deletes on
SIGTERM, and registers the address a *guest* must dial - which for a loopback
listener is the host's default-route gateway, the ambiguity ticket 08 exists to
surface.
"""
import json, os, signal, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.request import Request, urlopen

CFG = {}

class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass
    def do_GET(self):
        body = b"foo:ok\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

def register():
    body = json.dumps({
        "name": CFG["name"], "guest": CFG["guest"],
        "endpoints": [{"target": "host.containers.internal", "addr": CFG["addr"],
                       "port": CFG["port"], "proto": "tcp"}],
        "txt": {"version": "0.0.1-probe", "health": "/"},
        "ttl_secs": 30,
    }).encode()
    req = Request(CFG["registry"] + "/v1/register", data=body,
                  headers={"Content-Type": "application/json"}, method="PUT")
    with urlopen(req, timeout=4) as r:
        return r.status

def keepalive():
    while True:
        try:
            register()
            print("renewed at %d" % int(time.time()), flush=True)
        except Exception as e:
            print("renew failed: %s" % e, flush=True)
        time.sleep(CFG["interval"])

def stop(*_):
    try:
        url = "%s/v1/services/%s?guest=%s&port=%d" % (CFG["registry"], CFG["name"], CFG["guest"], CFG["port"])
        req = Request(url, method="DELETE")
        with urlopen(req, timeout=4) as r:
            print("deregistered: %d" % r.status, flush=True)
    except Exception as e:
        print("deregister failed: %s" % e, flush=True)
    os._exit(0)

def main():
    a = sys.argv[1:]
    def opt(k, d):
        return a[a.index(k) + 1] if k in a else d
    CFG.update(name=opt("--name", "foo"), guest=opt("--guest", "cang-probe-08"),
               port=int(opt("--port", "18090")), addr=opt("--addr", "169.254.1.2"),
               registry=opt("--registry", "http://127.0.0.1:47311"),
               bind=opt("--bind", "127.0.0.1"), interval=int(opt("--interval", "10")))
    signal.signal(signal.SIGTERM, stop)
    print("foo listening on %s:%d, advertising %s:%d to guest %s" %
          (CFG["bind"], CFG["port"], CFG["addr"], CFG["port"], CFG["guest"]), flush=True)
    print("first register: %s" % register(), flush=True)
    threading.Thread(target=keepalive, daemon=True).start()
    ThreadingHTTPServer((CFG["bind"], CFG["port"]), H).serve_forever()

if __name__ == "__main__":
    main()

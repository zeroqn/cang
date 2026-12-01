import json, sys, urllib.request, urllib.error
sys.path.insert(0, ".")
import registry as R
secret = open("secret","rb").read().strip()
tok = R.mint(secret, "cang-probe-08")
base = "http" + "://127.0.0.1:47311"
def put(body, token=None):
    h = {"Content-Type": "application/json"}
    if token: h["Authorization"] = "Bearer " + token
    req = urllib.request.Request(base + "/v1/register", data=json.dumps(body).encode(), headers=h, method="PUT")
    with urllib.request.urlopen(req) as r: return r.status
def get(path, token=None):
    h = {}
    if token: h["Authorization"] = "Bearer " + token
    req = urllib.request.Request(base + path, headers=h)
    try:
        with urllib.request.urlopen(req) as r: return r.status, json.loads(r.read())
    except urllib.error.HTTPError as e: return e.code, json.loads(e.read())
# two endpoints, one name, same guest -> a set, both listed
for port in (18090, 18091):
    print("register port", port, put({"name":"foo","guest":"cang-probe-08",
        "endpoints":[{"addr":"10.16.1.17","port":port}],"txt":{"v":"1"},"ttl_secs":30}))
s, b = get("/v1/discover", tok)
print("endpoints:", [(e["addr"], e["port"]) for sv in b["services"] for e in sv["endpoints"]])
# upsert same key with new txt -> same count, txt updated
print("re-put", put({"name":"foo","guest":"cang-probe-08",
    "endpoints":[{"addr":"10.16.1.17","port":18090}],"txt":{"v":"2"},"ttl_secs":30}))
s, b = get("/v1/discover", tok)
print("after upsert:", [(e["port"], sv["txt"]) for sv in b["services"] for e in sv["endpoints"]])
# token for this label asking for another
print("label mismatch ->", get("/v1/discover?guest=cang-beta", tok))
# wildcard-visible service
print("register wildcard", put({"name":"shared","guest":"*","endpoints":[{"addr":"10.16.1.17","port":18110}],"txt":{},"ttl_secs":30}))
s, b = get("/v1/discover", tok)
print("visible to token holder:", sorted(x["name"] for x in b["services"]))

import json, sys, urllib.request
def put(url, body):
    req = urllib.request.Request(url, data=json.dumps(body).encode(), headers={"Content-Type": "application/json"}, method="PUT")
    with urllib.request.urlopen(req) as r: return r.status
def get(url):
    try:
        with urllib.request.urlopen(url) as r: return r.status, json.loads(r.read())
    except Exception as e: return str(e), None
base = "http" + "://127.0.0.1:47312"
for guest, name, port in [("cang-alpha","bar-svc",18100), ("cang-beta","baz-svc",18101)]:
    print("register", guest, put(base + "/v1/register", {"name": name, "guest": guest,
          "endpoints":[{"addr":"10.16.1.17","port":port}], "txt":{}, "ttl_secs":30}))
s, b = get(base + "/v1/discover")
print("unfiltered:", s, [(x["name"], x["guest"]) for x in b["services"]])
s, b = get(base + "/v1/discover?guest=cang-alpha")
print("guest=cang-alpha:", s, [(x["name"], x["guest"]) for x in b["services"]])
s, b = get(base + "/v1/discover?guest=nobody")
print("guest=nobody:", s, [(x["name"], x["guest"]) for x in b["services"]])

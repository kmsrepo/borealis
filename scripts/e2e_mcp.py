#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Drives a real `borealis mcp` against live Google Play. Never touches adb.

Usage: python3 -I e2e_mcp.py <borealis binary> <empty work directory>
"""
import hashlib, json, os, queue, subprocess, sys, threading, time, zipfile

binary, work = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
root = os.path.join(work, "apks")
SMALL, LARGE = "com.beemdevelopment.aegis", "org.mozilla.firefox"
failed = []


def check(name, ok, note=""):
    print(("ok    " if ok else "FAIL  ") + name + (f"  [{note}]" if note else ""), flush=True)
    if not ok:
        failed.append(name)


class Server:
    def __init__(self, *flags):
        self.p = subprocess.Popen([binary, "mcp", "--download-dir", root, *flags], cwd=work, text=True,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        self.lines, self.notes, self.n = queue.Queue(), [], 0
        threading.Thread(target=self.pump, daemon=True).start()
        self.info = self.ask("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                            "clientInfo": {"name": "e2e", "version": "1"}})["result"]
        self.send({"method": "notifications/initialized"})

    def pump(self):
        for line in self.p.stdout:
            self.lines.put(json.loads(line))  # anything but JSON on stdout is a bug

    def send(self, m):
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", **m}) + "\n")
        self.p.stdin.flush()

    def start(self, method, params):
        self.n += 1
        self.send({"id": self.n, "method": method, "params": params})
        return self.n

    def wait(self, want, timeout=60):
        end = time.time() + timeout
        while True:
            m = self.lines.get(timeout=max(0.01, end - time.time()))
            if m.get("id") == want:
                return m
            self.notes.append(m)

    def ask(self, method, params):
        return self.wait(self.start(method, params))

    def tool(self, name, **args):
        r = self.ask("tools/call", {"name": name, "arguments": args, "_meta": {"progressToken": "p"}})
        if "error" in r:
            return None, r["error"]
        return r["result"].get("structuredContent"), r["result"].get("isError", False)

    def close(self):
        self.p.stdin.close()
        return self.p.wait(10)


def sha256(path):
    with open(path, "rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def tree(path):
    return sum(os.path.getsize(os.path.join(d, f)) for d, _, fs in os.walk(path) for f in fs)


s = Server()
check("handshake", s.info["protocolVersion"] == "2025-11-25", s.info["serverInfo"]["name"])
names = [t["name"] for t in s.ask("tools/list", {})["result"]["tools"]]
check("adb tools hidden by default", len(names) == 9 and not {"install_app", "check_updates", "list_adb_devices"} & set(names), f"{len(names)} tools")
_, err = s.tool("install_app", package=SMALL)
check("install_app refused without flags", bool(err))

out, err = s.tool("search_apps", query="firefox browser", limit=5)
check("search", not err and any(a["package"] == LARGE for a in out["apps"]) and len(out["apps"]) == 5)
out, err = s.tool("get_app_details", packages=[LARGE, "org.example.does.not.exist"])
check("details + unknown package", not err and out["apps"][0]["version_code"] > 0 and out["not_found"] == ["org.example.does.not.exist"], out["apps"][0]["version_name"])
out, err = s.tool("get_data_safety", package=LARGE)
check("data safety", not err)

for bad in ["../out", "/tmp/out", "a/../../out"]:
    out, err = s.tool("download_app", package=SMALL, subdirectory=bad)
    check(f"escape refused: {bad}", bool(err), json.dumps(out)[:70] if out else "")
os.makedirs(root, exist_ok=True)
os.symlink("/tmp", os.path.join(root, "link"))
out, err = s.tool("download_app", package=SMALL, subdirectory="link")
check("escape refused: symlink", bool(err))

t = time.time()
out, err = s.tool("download_app", package=SMALL)
took = time.time() - t
check("download", not err, f"{took:.1f} s" if not err else json.dumps(out)[:200])
if not err:
    print(json.dumps(out)[:600])
    base = os.path.join(root, SMALL, str(out["version_code"]))
    listing, _ = s.tool("list_app_files", package=SMALL, version_code=out["version_code"])
    want = {f["name"]: f for f in listing["files"]}
    have = sorted(os.listdir(base))
    check("files on disk match Play's list", have == sorted(want), ", ".join(have))
    check("sizes and SHA-256 match (checked independently)", all(
        os.path.getsize(os.path.join(base, n)) == f["size"] and f.get("sha256") == sha256(os.path.join(base, n)) for n, f in want.items()))
    check("base.apk is an APK", "AndroidManifest.xml" in zipfile.ZipFile(os.path.join(base, "base.apk")).namelist())
    check("progress was reported", any(m.get("method") == "notifications/progress" for m in s.notes))
    check("no signed links in answers", "googleapis" not in json.dumps([out, listing]) and "http" not in json.dumps(listing))
    again, err = s.tool("download_app", package=SMALL)
    check("second download reuses the files", not err and all(f.get("reused") for f in again["files"]))

s.notes.clear()
call = s.start("tools/call", {"name": "download_app", "arguments": {"package": LARGE}, "_meta": {"progressToken": "c"}})
end = time.time() + 20
while time.time() < end and not any(m.get("params", {}).get("progress", 0) > 1_000_000 for m in s.notes):
    try:
        s.notes.append(s.lines.get(timeout=0.2))
    except queue.Empty:
        pass
check("ping answers during a download", s.ask("ping", {}).get("result") == {})
s.send({"method": "notifications/cancelled", "params": {"requestId": call}})
time.sleep(1)
one = tree(os.path.join(root, LARGE))
time.sleep(2)
two = tree(os.path.join(root, LARGE))
total = max([m["params"].get("total", 0) for m in s.notes if m.get("method") == "notifications/progress"] or [0])
check("cancel stops the transfer", 0 < one == two < total, f"{one} of {total} bytes on disk, then unchanged")
check("clean exit at end of input", s.close() == 0)

s = Server("--allow-adb")
names = {t["name"] for t in s.ask("tools/list", {})["result"]["tools"]}
check("--allow-adb alone does not offer installs", "check_updates" in names and "install_app" not in names)
s.close()
print("FAILED: " + ", ".join(failed) if failed else "all checks passed")
sys.exit(bool(failed))

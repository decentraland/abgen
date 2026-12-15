"""Exercise the abgen candidate from Catalyst's unmodified route handlers."""
import argparse
import base64
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import hashlib
import json
import os
import re
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
import urllib.request


def capture(fixture):
    fixture.mkdir(parents=True, exist_ok=True)
    content = "https://dcl.dev/content/contents/"
    cdn = "https://abgen-cdn.decentraland.org/dcl-dev"
    cases = [
        ("QmPLuDaGMm3YkBA46PeKQhfRhN1nc7aookKWka7mRFndaH", "v1002"),
        ("bafkreigz7h2jvi4zd53rnvfrqtaavuyyiazuqftb3ph7fgm3ylzkgibpxi", "v1003"),
    ]

    def fetch(url):
        return subprocess.check_output([
            "curl", "--fail", "--silent", "--show-error", "--max-time", "22",
            "--max-filesize", "2000000", url,
        ])

    records = []
    for entity_id, expected in cases:
        doc = json.loads(fetch(content + entity_id))
        doc["id"] = entity_id
        platforms = {}
        for platform in ("windows", "mac"):
            manifest = f"/manifest/{entity_id}_{platform}.json"
            manifest_body = fetch(cdn + manifest)
            published = json.loads(manifest_body)
            assert (published["version"], published["exitCode"]) == (expected, 0), manifest
            filename = next(name for name in published["files"] if name != "dcl")
            assert re.fullmatch(r"[A-Za-z0-9_.-]+", filename), filename
            key = f"/{expected}/assets/{filename}"
            bundle = fetch(cdn + key)
            manifest_file = f"{entity_id}-{platform}-manifest"
            object_file = f"{entity_id}-{platform}-object"
            (fixture / manifest_file).write_bytes(manifest_body)
            (fixture / object_file).write_bytes(bundle)
            platforms[platform] = {
                "manifest": manifest, "manifestFile": manifest_file, "object": key,
                "objectFile": object_file, "hash": hashlib.sha256(bundle).hexdigest(),
            }
        records.append({"id": entity_id, "expected": expected, "pointer": doc["pointers"][0],
                        "doc": doc, "platforms": platforms})
    (fixture / "fixture.json").write_text(json.dumps(records), encoding="utf-8")


def run(abgen, catalyst, fixture):
    assert {iface.name for iface in Path("/sys/class/net").iterdir()} == {"lo"}
    try:
        with socket.create_connection(("192.0.2.1", 443), timeout=1):
            raise AssertionError("non-loopback egress unexpectedly worked")
    except OSError as exc:
        print(f"Egress control: {exc}; the container has only lo", flush=True)
    cases = json.loads((fixture / "fixture.json").read_text(encoding="utf-8"))
    objects = {}
    hits = Counter()
    for case in cases:
        for lane in case["platforms"].values():
            body = (fixture / lane["objectFile"]).read_bytes()
            assert hashlib.sha256(body).hexdigest() == lane["hash"]
            objects["/dcl-dev" + lane["object"]] = (body, "application/wasm")
            manifest_body = (fixture / lane["manifestFile"]).read_bytes()
            objects["/dcl-dev" + lane["manifest"]] = (manifest_body, "application/json")
    docs = [case["doc"] for case in cases]
    ids = []
    for index in range(3):
        # Distinct CID-shaped IDs mapped by the fixture to synthetic pointers.
        entity_id = "bafkreiaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" + "abc"[index]
        ids.append(entity_id)
        docs.append(dict(docs[0], id=entity_id, pointers=[f"{95 + index},95"]))
    # The retired origin has a manifest for a scene absent from local content.
    org_only = "bafkreic3vcmajgnnfhnftqdscrqdoclndfry5nbibo74m4wcyg2bkppqky"
    org_only_key = f"/manifest/{org_only}_windows.json"
    objects["/legacy" + org_only_key] = (
        b'{"version":"v49","exitCode":0,"files":["org_only_windows"]}', "application/json"
    )
    failed = f"/dcl-dev/manifest/{ids[1]}_windows.json"
    flaky = f"/dcl-dev/manifest/{ids[2]}_windows.json"
    objects[failed] = (b'{"version":"v1002","exitCode":1,"files":["dcl"]}', "application/json")
    objects[flaky] = (b'{"version":"v1010","exitCode":12,"files":["proof_windows","dcl"]}', "application/json")

    # The real world resolver verifies every document against its CID.
    urns = []
    for index in range(17):
        doc = dict(docs[0], pointers=[f"{index},0"])
        doc.pop("id", None)
        body = json.dumps(doc).encode()
        cid_bytes = bytes((1, 0x55, 0x12, 32)) + hashlib.sha256(body).digest()
        cid = "b" + base64.b32encode(cid_bytes).decode().lower().rstrip("=")
        urns.append(f"urn:decentraland:entity:{cid}")
        objects[f"/world-proof/contents/{cid}"] = (body, "application/json")
        objects[f"/dcl-dev/manifest/{cid}_windows.json"] = (
            b'{"version":"v1020","exitCode":0,"files":["proof_windows"]}', "application/json"
        )
    objects["/world-proof/world/test.dcl.eth/about"] = (
        json.dumps({"configurations": {"scenesUrn": urns}}).encode(), "application/json"
    )

    class Origin(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_):
            pass

        def reply(self, status, body=b"", media="text/plain"):
            self.send_response(status)
            self.send_header("Content-Type", media)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        def do_GET(self):
            path = self.path.partition("?")[0]
            hits[path] += 1
            if path == flaky and hits[path] == 1:
                return self.reply(503)
            if path in objects:
                return self.reply(200, *objects[path])
            if path.startswith("/legacy/"):
                return self.reply(503)
            for doc in docs:
                if path in ("/content/contents/" + doc["id"], "/content/entities/" + doc["id"]):
                    return self.reply(200, json.dumps(doc).encode(), "application/json")
            self.reply(404)

        do_HEAD = do_GET

        def do_POST(self):
            path, _, query = self.path.partition("?")
            hits[path] += 1
            if path != "/content/entities/active":
                return self.reply(404)
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if query != "fields=content,pointers,metadata":
                hits["/content/unscoped-lookup"] += 1
                return self.reply(500, b"unscoped lookup would contact read-through peers")
            if max(len(body.get("pointers", [])), len(body.get("ids", []))) > 1000:
                return self.reply(400, b"Too many content selectors")
            keys = set(body.get("pointers", []) + body.get("ids", []))
            # Catalyst always includes the identity and timestamp for this projection.
            fields = ("id", "type", "timestamp", "content", "pointers", "metadata")
            rows = [
                {field: doc[field] for field in fields}
                for doc in docs
                if keys.intersection(set(doc["pointers"]) | {doc["id"]})
            ]
            self.reply(200, json.dumps(rows).encode(), "application/json")

    class FixtureServer(ThreadingHTTPServer):
        request_queue_size = 32

    with FixtureServer(("127.0.0.1", 0), Origin) as server, tempfile.TemporaryDirectory() as scratch:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        origin = f"http://127.0.0.1:{server.server_port}"
        listen = "http://127.0.0.1:54447"
        root = Path(scratch)
        out = root / "out"
        cache = root / "cache"
        out.mkdir()
        cache.mkdir()
        env = {
            "PATH": os.environ["PATH"], "HOME": scratch, "TMPDIR": scratch, "NO_PROXY": "*",
            "ABGEN_HTTP_HOST": "127.0.0.1", "ABGEN_HTTP_PORT": "54447",
            "ABGEN_OUT_ROOT": str(out), "ABGEN_CACHE_DIR": str(cache),
            "ABGEN_CATALYST_URL": origin + "/content",
            "ABGEN_WORLDS_CONTENT_URL": origin + "/world-proof",
            "ABGEN_ALLOW_PRIVATE_BASE_URL": "1",
            "ABGEN_UPSTREAM_AB_CDN": origin + "/dcl-dev", "ABGEN_UPSTREAM_AB_REGISTRY": "manifests",
            "ABGEN_VERSION": "v49", "ABGEN_SHADER_JIT": "off", "ABGEN_JIT_CONTENT_DIGEST": "off",
            "RUST_LOG": "warn",
        }
        log_path = root / "abgen.log"
        with log_path.open("w", encoding="utf-8") as log:
            proc = subprocess.Popen([str(abgen)], env=env, cwd=root, stdout=log, stderr=log)
            try:
                for _ in range(100):
                    if proc.poll() is not None:
                        raise RuntimeError(log_path.read_text())
                    try:
                        with urllib.request.urlopen(listen + "/ping", timeout=1) as response:
                            assert response.status == 200
                        break
                    except OSError:
                        time.sleep(0.1)
                else:
                    raise RuntimeError(log_path.read_text())
                subprocess.run(
                    [str(catalyst), "--exact",
                     "api::tests::published_registry_cutover_proof::published_registry_cutover", "--nocapture"],
                    check=True, timeout=120, env={**env, "PROOF_REGISTRY": listen,
                    "PROOF_ORIGIN": origin, "PROOF_FIXTURE": str(fixture)},
                )
                legacy = [n for p, n in hits.items() if p.startswith("/legacy/")]
                assert legacy == [1], hits
                assert hits["/legacy" + org_only_key] == 0, hits
                assert hits["/content/unscoped-lookup"] == 0, hits
                assert hits["/dcl-dev" + org_only_key] == 1, hits
                assert all(org_only not in p for p in hits if p.startswith("/content/")), hits
                for case in cases:
                    for lane in case["platforms"].values():
                        assert hits["/dcl-dev" + lane["object"]] == 1, hits
                        # One metadata lookup, one Catalyst artifact request.
                        assert hits["/dcl-dev" + lane["manifest"]] == 2, hits
                assert hits[flaky] == 2, hits
                assert not any(out.rglob("*.manifest.json")) and not any(cache.rglob("*.manifest.json"))
                assert hits["/world-proof/world/test.dcl.eth/about"] == 1, hits
                assert sum(n for p, n in hits.items() if p.startswith("/world-proof/contents/")) == len(urns)
                assert all(p.startswith(("/content/", "/dcl-dev/", "/legacy/", "/world-proof/")) for p in hits), hits
                print("All real artifact bodies were checked. No cached abgen manifests were written.", flush=True)
                print(json.dumps({"originRequests": dict(sorted(hits.items()))}, sort_keys=True), flush=True)
            except BaseException:
                print(log_path.read_text(), flush=True)
                print(json.dumps({"originRequests": dict(sorted(hits.items()))}, sort_keys=True), flush=True)
                raise
            finally:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)
                server.shutdown()
                worker.join()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    operations = parser.add_subparsers(dest="operation", required=True)
    capture_args = operations.add_parser("capture")
    capture_args.add_argument("fixture", type=Path)
    run_args = operations.add_parser("run")
    run_args.add_argument("abgen", type=Path)
    run_args.add_argument("catalyst", type=Path)
    run_args.add_argument("fixture", type=Path)
    args = parser.parse_args()
    if args.operation == "capture":
        capture(args.fixture.resolve())
    else:
        run(args.abgen.resolve(), args.catalyst.resolve(), args.fixture.resolve())

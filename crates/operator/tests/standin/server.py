"""Plays the server in the operator's tests: it answers health checks, and
asks Kubernetes whose a runner's token is, as the server does."""

import json
import os
import socket
import ssl
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ACCOUNT = "/var/run/secrets/kubernetes.io/serviceaccount"
API = "https://kubernetes.default.svc"
TLS = ssl.create_default_context(cafile=f"{ACCOUNT}/ca.crt")


def call(method, path, token, body=None):
    data = json.dumps(body).encode() if body else None
    headers = {"Authorization": f"Bearer {token}", "Content-Type": "application/json"}
    request = urllib.request.Request(API + path, data, headers, method=method)
    try:
        with urllib.request.urlopen(request, context=TLS, timeout=10) as reply:
            return reply.status, json.load(reply)
    except urllib.error.HTTPError as error:
        return error.code, None


def database_up():
    url = urllib.parse.urlsplit(os.environ["DATABASE_URL"])
    try:
        socket.create_connection((url.hostname, url.port or 5432), timeout=2).close()
        return True
    except OSError:
        return False


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/healthz":
            return self.reply(200, "ok")
        if self.path == "/readyz":
            return self.reply(200, "ok") if database_up() else self.reply(503, "no database")
        if self.path == "/whoami":
            return self.reply(200, self.whoami())
        self.reply(404, "no such route")

    def whoami(self):
        token = self.headers.get("Authorization", "").removeprefix("Bearer ")
        own = open(f"{ACCOUNT}/token").read()
        review = {
            "apiVersion": "authentication.k8s.io/v1",
            "kind": "TokenReview",
            "spec": {"token": token, "audiences": ["grateful"]},
        }
        code, reviewed = call("POST", "/apis/authentication.k8s.io/v1/tokenreviews", own, review)
        status = (reviewed or {}).get("status", {})
        user = status.get("user", {})
        pod = user.get("extra", {}).get("authentication.kubernetes.io/pod-name", [])
        # The runner's token, straight at the API server.
        namespace = os.environ["GRATEFUL_NAMESPACE"]
        api, _ = call("GET", f"/api/v1/namespaces/{namespace}/pods", token)
        return (
            f"review={code} authenticated={status.get('authenticated')} "
            f"user={user.get('username')} pod={','.join(pod)} api={api}"
        )

    def reply(self, code, text):
        body = text.encode()
        self.send_response(code)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    needed = ["DATABASE_URL", "GRATEFUL_INSTALL_TOKEN", "GRATEFUL_TOKEN_KEY", "GRATEFUL_NAMESPACE",
              "GRATEFUL_RUNNER_ACCOUNT", "GRATEFUL_RUNNER_IMAGE", "GRATEFUL_SERVER_URL"]
    print("missing:", [name for name in needed if not os.environ.get(name)], flush=True)
    host, port = os.environ.get("GRATEFUL_LISTEN", "0.0.0.0:8080").rsplit(":", 1)
    ThreadingHTTPServer((host, int(port)), Handler).serve_forever()

#!/usr/bin/env python3
"""Nephos updater (UPD-06, AD-15): the only service that holds the Docker socket.

It accepts one request from the panel, "update to version X", pulls only Nephos's own
images, restarts the two Nephos services, waits for /readyz and rolls back on failure.
Standard library only; every command is a fixed argv list, never a shell string.
"""
import hmac
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

IMAGE_PREFIX = "ghcr.io/suppakorn-tae/"
IMAGES = ("nephos", "nephos-web")
SERVICES = ("nephos", "nephos-web")
VERSION_RE = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?")
MAX_VERSION_LEN = 128  # the longest tag Docker accepts
MAX_BODY = 4096
MAX_REASON = 2048
ENV_KEY = b"NEPHOS_VERSION"
STALE_REASON = "updater restarted during the update"


def now():
    return datetime.now(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")


def tail(text, limit=MAX_REASON):
    """The last `limit` bytes of text (stdout/stderr tails go into the reason)."""
    data = text.encode("utf-8", "replace")
    return data[-limit:].decode("utf-8", "replace")


class Config:
    def __init__(self, environ):
        get = environ.get
        self.token_file = get("NEPHOS_UPDATER_TOKEN_FILE", "/run/secrets/updater_token")
        self.deploy_dir = get("NEPHOS_UPDATER_DEPLOY_DIR", "/deploy")
        self.state_dir = get("NEPHOS_UPDATER_STATE_DIR", "/state")
        self.ready_url = get("NEPHOS_UPDATER_READY_URL", "http://nephos:8080/readyz")
        self.ready_timeout = float(get("NEPHOS_UPDATER_READY_TIMEOUT_S", "300"))
        self.poll_interval = float(get("NEPHOS_UPDATER_POLL_INTERVAL_S", "5"))
        self.cmd_timeout = float(get("NEPHOS_UPDATER_CMD_TIMEOUT_S", "600"))
        self.self_id = get("NEPHOS_UPDATER_SELF") or get("HOSTNAME", "")  # own container id
        self.bind = get("NEPHOS_UPDATER_BIND", "0.0.0.0")
        self.port = int(get("NEPHOS_UPDATER_PORT", "9000"))

    @property
    def env_path(self):
        return os.path.join(self.deploy_dir, ".env")

    @property
    def compose_path(self):
        return os.path.join(self.deploy_dir, "compose.yaml")

    @property
    def status_path(self):
        return os.path.join(self.state_dir, "status.json")


def atomic_write(path, data, like=None):
    """Write bytes to path through a temp file in the same directory and a rename."""
    directory = os.path.dirname(path)
    fd, tmp = tempfile.mkstemp(dir=directory, prefix=".tmp-")
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        if like is not None:  # keep the mode and owner of the file being replaced
            os.chmod(tmp, like.st_mode & 0o7777)
            try:
                os.chown(tmp, like.st_uid, like.st_gid)
            except OSError:
                pass
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def read_version(env_path):
    """NEPHOS_VERSION from the .env file (the last assignment wins); `latest` if unset."""
    value = b""
    try:
        with open(env_path, "rb") as handle:
            for line in handle.read().splitlines():
                if line.startswith(ENV_KEY + b"="):
                    value = line[len(ENV_KEY) + 1:].strip().strip(b"\"'")
    except FileNotFoundError:
        pass
    return value.decode("utf-8", "replace") or "latest"


def write_version(env_path, version):
    """Set NEPHOS_VERSION in .env; every other line is kept byte for byte."""
    try:
        with open(env_path, "rb") as handle:
            raw = handle.read()
        like = os.stat(env_path)
    except FileNotFoundError:
        raw, like = b"", None
    new = ENV_KEY + b"=" + version.encode("ascii")
    lines, found = [], False
    for line in raw.splitlines(keepends=True):
        if line.startswith(ENV_KEY + b"="):
            ending = line[len(line.rstrip(b"\r\n")):]
            line, found = new + ending, True
        lines.append(line)
    if not found:
        if lines and not lines[-1].endswith((b"\n", b"\r")):
            lines[-1] += b"\n"
        lines.append(new + b"\n")
    atomic_write(env_path, b"".join(lines), like)


def run(argv, timeout, keep_stdout=False):
    """Run a fixed argv list. Returns (ok, output tail; with keep_stdout, the whole stdout)."""
    try:
        done = subprocess.run(argv, capture_output=True, text=True, timeout=timeout, stdin=subprocess.DEVNULL)
    except subprocess.TimeoutExpired:
        return False, "timed out after %g s" % timeout
    except OSError as err:
        return False, "cannot run %s: %s" % (argv[0], err)
    if keep_stdout and done.returncode == 0:
        return True, done.stdout
    out = tail((done.stdout or "") + (done.stderr or ""), 800).strip()
    return done.returncode == 0, "exit %d: %s" % (done.returncode, out) if done.returncode else out


def host_deploy_dir(config):
    """The host path of this container's /deploy mount, from `docker inspect` (fail closed).

    Compose runs in here but the daemon runs on the host, so relative binds such as ./master.key
    must resolve against the real host directory: it is passed as --project-directory.
    """
    if not config.self_id:
        raise ValueError("cannot tell which container this is (no HOSTNAME or NEPHOS_UPDATER_SELF)")
    argv = ["docker", "inspect", "--format", "{{json .Mounts}}", config.self_id]
    ok, out = run(argv, config.cmd_timeout, keep_stdout=True)
    if not ok:
        raise ValueError("docker inspect %s failed: %s" % (config.self_id, out))
    try:
        mounts = json.loads(out)
        sources = [m.get("Source") for m in mounts if m.get("Destination") == config.deploy_dir]
    except (ValueError, AttributeError, TypeError):
        raise ValueError("docker inspect %s gave no readable Mounts list" % config.self_id)
    if len(sources) != 1 or not isinstance(sources[0], str) or not sources[0].startswith("/"):
        raise ValueError("expected exactly one %s mount with a host path, found %r" % (config.deploy_dir, sources))
    return sources[0]


class Updater:
    """Holds the status, persists it and runs one update at a time."""

    def __init__(self, config):
        self.cfg = config
        self.lock = threading.Lock()
        self.status = {"state": "idle", "version": None, "previous": None, "reason": None, "updated_at": None}
        try:
            with open(config.status_path, "r", encoding="utf-8") as handle:
                saved = json.load(handle)
            if isinstance(saved, dict):
                self.status.update({k: saved.get(k) for k in self.status})
        except (OSError, ValueError):
            pass  # no or unreadable status file: start idle
        if self.status["state"] == "updating":
            self._set(state="failed", reason=STALE_REASON)

    def snapshot(self):
        with self.lock:
            return dict(self.status)

    def _set(self, **fields):
        with self.lock:
            self.status.update(fields, updated_at=now())
            data = json.dumps(self.status).encode("utf-8")
        try:
            os.makedirs(self.cfg.state_dir, exist_ok=True)
            atomic_write(self.cfg.status_path, data)
        except OSError as err:
            print("cannot persist status: %s" % err, file=sys.stderr, flush=True)

    def start(self, version):
        """Returns True and runs the update in a background thread, or False if one is running."""
        with self.lock:
            if self.status["state"] == "updating":
                return False
            self.status["state"] = "updating"  # claimed under the lock; _set stamps and persists it
        self._set(version=version, previous=None, reason=None)
        threading.Thread(target=self._guarded, args=(version,), daemon=True).start()
        return True

    def _guarded(self, version):
        try:
            self._update(version)
        except Exception as err:  # never leave the status stuck in `updating`
            self._set(state="failed", reason=tail("unexpected error: %r" % (err,)))

    def _up(self, project_dir):
        argv = ["docker", "compose", "-p", "nephos", "--project-directory", project_dir,
                "-f", self.cfg.compose_path, "--env-file", self.cfg.env_path, "up", "-d", *SERVICES]
        return run(argv, self.cfg.cmd_timeout)

    def _update(self, version):
        cfg = self.cfg
        try:
            project_dir = host_deploy_dir(cfg)
        except ValueError as err:
            return self._set(state="failed", reason=tail("cannot find the host path of %s: %s" % (cfg.deploy_dir, err)))
        previous = read_version(cfg.env_path)
        self._set(previous=previous)
        for name in IMAGES:
            image = "%s%s:%s" % (IMAGE_PREFIX, name, version)
            ok, out = run(["docker", "pull", image], cfg.cmd_timeout)
            if not ok:
                return self._set(state="failed", reason=tail("docker pull %s failed: %s" % (image, out)))
        try:
            write_version(cfg.env_path, version)
            ok, out = self._up(project_dir)
            reason = None if ok else "docker compose up failed: " + out
        except OSError as err:
            reason = "cannot write %s: %s" % (cfg.env_path, err)
        if reason is None:
            reason = self._wait_ready()
            if reason is None:
                return self._set(state="succeeded", reason=None)
        self._rollback(previous, reason, project_dir)

    def _wait_ready(self):
        """None once /readyz answers 200, else the reason it did not."""
        cfg = self.cfg
        deadline = time.monotonic() + cfg.ready_timeout
        last = "no answer"
        while True:
            try:
                with urllib.request.urlopen(cfg.ready_url, timeout=5) as resp:
                    if resp.status == 200:
                        return None
                    last = "HTTP %d" % resp.status
            except Exception as err:  # connection refused, 503, timeout...
                last = str(err)
            left = deadline - time.monotonic()
            if left <= 0:
                return "/readyz not ready within %g s (last: %s)" % (cfg.ready_timeout, last)
            time.sleep(min(cfg.poll_interval, left))

    def _rollback(self, previous, reason, project_dir):
        try:
            write_version(self.cfg.env_path, previous)
            ok, out = self._up(project_dir)
            problem = None if ok else "docker compose up failed: " + out
        except OSError as err:
            problem = "cannot write %s: %s" % (self.cfg.env_path, err)
        if problem is None:
            self._set(state="rolled_back", reason=tail(reason))
        else:
            self._set(state="failed", reason=tail("%s; rollback failed: %s" % (reason, problem)))


class Handler(BaseHTTPRequestHandler):
    timeout = 10  # a stalled client cannot hold a thread forever
    server_version = "nephos-updater"

    def _send(self, code, body):
        data = json.dumps(body).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _authorized(self):
        header = self.headers.get("Authorization", "")
        if not header.startswith("Bearer "):
            return False
        return hmac.compare_digest(header[7:].encode("utf-8"), self.server.token)

    def _body_version(self):
        """The version from a body of exactly {"version": "<semver>"}, else None."""
        try:
            length = int(self.headers.get("Content-Length", ""))
            if not 0 < length <= MAX_BODY:
                return None
            body = json.loads(self.rfile.read(length).decode("utf-8"))
        except (ValueError, OSError):
            return None
        if not isinstance(body, dict) or set(body) != {"version"}:
            return None
        version = body["version"]
        if not isinstance(version, str) or len(version) > MAX_VERSION_LEN or not VERSION_RE.fullmatch(version):
            return None
        return version

    def do_POST(self):
        if self.path != "/v1/update":
            return self._send(404, {"error": "not found"})
        if not self._authorized():
            return self._send(401, {"error": "unauthorized"})
        version = self._body_version()
        if version is None:
            return self._send(400, {"error": 'body must be {"version": "<semver>"}'})
        if not self.server.updater.start(version):
            return self._send(409, {"error": "an update is already running"})
        self._send(202, {"state": "updating", "version": version})

    def do_GET(self):
        if self.path != "/v1/status":
            return self._send(404, {"error": "not found"})
        if not self._authorized():
            return self._send(401, {"error": "unauthorized"})
        self._send(200, self.server.updater.snapshot())


def load_token(path):
    try:
        with open(path, "rb") as handle:
            token = handle.read().strip()
    except OSError as err:
        raise SystemExit("updater: cannot read token file %s: %s" % (path, err))
    if not token:
        raise SystemExit("updater: token file %s is empty; refusing to start" % path)
    return token


def make_server(config):
    token = load_token(config.token_file)
    try:
        host_deploy_dir(config)  # fail closed at start-up too
    except ValueError as err:
        raise SystemExit("updater: cannot find the host path of %s: %s" % (config.deploy_dir, err))
    server = ThreadingHTTPServer((config.bind, config.port), Handler)
    server.daemon_threads = True
    server.token = token
    server.updater = Updater(config)
    return server


def main():
    server = make_server(Config(os.environ))
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))  # PID 1 ignores SIGTERM by default
    print("updater listening on %s:%d" % server.server_address, flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()

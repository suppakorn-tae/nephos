"""Tests for updater.py: a fake `docker` on PATH, a fake /readyz server and temp dirs. Run: python3 -m unittest deploy/updater/test_updater.py"""
import importlib.util
import json
import os
import stat
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest import mock

# Load by path: run from deploy/, the name `updater` would otherwise resolve to this directory.
_spec = importlib.util.spec_from_file_location("nephos_updater", os.path.join(os.path.dirname(os.path.abspath(__file__)), "updater.py"))
updater = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(updater)

TOKEN = "s3cret-token"
FAKE_DOCKER = """#!/bin/sh
# Logs its argv (and the NEPHOS_VERSION in .env at that moment); the exit code comes from the environment.
echo "$*" >> "$FAKE_DOCKER_LOG"
echo "  env: $(grep '^NEPHOS_VERSION=' "$FAKE_DOCKER_ENV" 2>/dev/null)" >> "$FAKE_DOCKER_LOG"
while [ -f "$FAKE_DOCKER_HOLD" ]; do sleep 0.05; done
case "$1" in
  inspect) echo "$FAKE_DOCKER_MOUNTS"; exit "${FAKE_DOCKER_INSPECT_RC:-0}" ;;
  pull) echo "pull says no" >&2; exit "${FAKE_DOCKER_PULL_RC:-0}" ;;
  compose) echo "up says no" >&2; exit "${FAKE_DOCKER_UP_RC:-0}" ;;
esac
exit 0
"""
HOST_DIR = "/srv/nephos-stack"  # where the deploy directory really is on the Docker host
ENV_BEFORE = b"# comment\r\nNEPHOS_DOMAIN=cloud.example.com\nNEPHOS_VERSION=1.0.0\nPOSTGRES_PASSWORD=p w=1  \nNO_NEWLINE=x"


class ReadyHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(self.server.code)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, *args):
        pass


class UpdaterTestCase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = self.tmp.name
        self.deploy, self.state, bindir = (os.path.join(root, n) for n in ("deploy", "state", "bin"))
        for d in (self.deploy, self.state, bindir):
            os.mkdir(d)
        self.log = os.path.join(root, "docker.log")
        self.hold = os.path.join(root, "hold")
        self.env_path = os.path.join(self.deploy, ".env")
        with open(self.env_path, "wb") as f:
            f.write(ENV_BEFORE)
        fake = os.path.join(bindir, "docker")
        with open(fake, "w") as f:
            f.write(FAKE_DOCKER)
        os.chmod(fake, os.stat(fake).st_mode | stat.S_IXUSR)
        token_file = os.path.join(root, "updater.token")
        with open(token_file, "w") as f:
            f.write(TOKEN + "\n")
        patcher = mock.patch.dict(os.environ, {
            "PATH": bindir + os.pathsep + os.environ["PATH"], "FAKE_DOCKER_LOG": self.log,
            "FAKE_DOCKER_ENV": self.env_path, "FAKE_DOCKER_HOLD": self.hold,
            "FAKE_DOCKER_MOUNTS": json.dumps([
                {"Type": "bind", "Source": "/var/run/docker.sock", "Destination": "/var/run/docker.sock"},
                {"Type": "bind", "Source": HOST_DIR, "Destination": self.deploy},
                {"Type": "volume", "Source": "/var/lib/docker/volumes/x/_data", "Destination": "/state"}]),
            "FAKE_DOCKER_PULL_RC": "0", "FAKE_DOCKER_UP_RC": "0"})
        patcher.start()
        quiet = mock.patch.object(updater.Handler, "log_message", lambda *args: None)
        quiet.start()
        self.addCleanup(quiet.stop)
        self.addCleanup(patcher.stop)
        self.ready = ThreadingHTTPServer(("127.0.0.1", 0), ReadyHandler)
        self.ready.code = 200
        self.start_server(self.ready)
        self.config = {
            "NEPHOS_UPDATER_TOKEN_FILE": token_file, "NEPHOS_UPDATER_DEPLOY_DIR": self.deploy,
            "NEPHOS_UPDATER_STATE_DIR": self.state, "NEPHOS_UPDATER_SELF": "abc123", "NEPHOS_UPDATER_BIND": "127.0.0.1", "NEPHOS_UPDATER_PORT": "0",
            "NEPHOS_UPDATER_READY_URL": "http://127.0.0.1:%d/readyz" % self.ready.server_address[1],
            "NEPHOS_UPDATER_READY_TIMEOUT_S": "1", "NEPHOS_UPDATER_POLL_INTERVAL_S": "0.1"}
        self.server = self.new_server()

    def start_server(self, server):
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)

    def new_server(self):
        server = updater.make_server(updater.Config(self.config))
        self.start_server(server)
        self.url = "http://127.0.0.1:%d" % server.server_address[1]
        return server

    def call(self, method, path, body=None, token=TOKEN, raw=None):
        data = raw if raw is not None else (None if body is None else json.dumps(body).encode())
        req = urllib.request.Request(self.url + path, data=data, method=method)
        if token is not None:
            req.add_header("Authorization", "Bearer " + token)
        try:
            with urllib.request.urlopen(req, timeout=5) as resp:
                return resp.status, json.loads(resp.read())
        except urllib.error.HTTPError as err:
            return err.code, json.loads(err.read())

    def post(self, version="1.2.3", **kw):
        return self.call("POST", "/v1/update", {"version": version}, **kw)

    def wait_done(self):
        deadline = time.time() + 10
        while time.time() < deadline:
            status = self.call("GET", "/v1/status")[1]
            if status["state"] != "updating":
                return status
            time.sleep(0.05)
        self.fail("update did not finish")

    def docker_calls(self):
        if not os.path.exists(self.log):
            return []
        with open(self.log) as f:
            return [line.rstrip("\n") for line in f if not line.startswith(("  env:", "inspect "))]

    def env_bytes(self):
        with open(self.env_path, "rb") as f:
            return f.read()


class AuthAndValidationTests(UpdaterTestCase):
    def test_missing_or_wrong_token_is_401(self):
        self.assertEqual(self.post(token=None)[0], 401)
        self.assertEqual(self.post(token="nope")[0], 401)
        self.assertEqual(self.call("GET", "/v1/status", token=None)[0], 401)
        self.assertEqual(self.call("GET", "/v1/status", token="nope")[0], 401)
        self.assertEqual(self.docker_calls(), [])

    def test_extra_key_is_400(self):
        code, _ = self.call("POST", "/v1/update", {"version": "1.2.3", "image": "evil/image:1"})
        self.assertEqual(code, 400)
        self.assertEqual(self.call("POST", "/v1/update", {"image": "x"})[0], 400)
        self.assertEqual(self.call("POST", "/v1/update", {})[0], 400)

    def test_bad_versions_are_400(self):
        for bad in ["latest", "1.2", "v1.2.3", "1.2.3\n", " 1.2.3", "1.2.3-", "1.2.3;rm -rf /", "1.2.3 && id",
                    "1.2.3$(id)", "1.2.3`id`", "1.2.3|cat", "1.2.3-rc/../x", "1.2.3-" + "a" * 200, "", 123, None]:
            with self.subTest(version=bad):
                self.assertEqual(self.post(bad)[0], 400)
        self.assertEqual(self.call("POST", "/v1/update", raw=b"not json")[0], 400)
        self.assertEqual(self.call("POST", "/v1/update", raw=b"[]")[0], 400)
        self.assertEqual(self.docker_calls(), [])
        self.assertEqual(self.env_bytes(), ENV_BEFORE)

    def test_unknown_path_is_404(self):
        self.assertEqual(self.call("GET", "/v1/other")[0], 404)
        self.assertEqual(self.call("POST", "/v1/status", {"version": "1.2.3"})[0], 404)

    def test_empty_or_missing_token_file_refuses_to_start(self):
        for content in (None, "", "  \n"):
            path = os.path.join(self.tmp.name, "other.token")
            if content is not None:
                with open(path, "w") as f:
                    f.write(content)
            with self.subTest(content=content), self.assertRaises(SystemExit):
                updater.make_server(updater.Config({**self.config, "NEPHOS_UPDATER_TOKEN_FILE": path}))


class HostPathTests(UpdaterTestCase):
    def mounts(self, mounts):
        os.environ["FAKE_DOCKER_MOUNTS"] = json.dumps(mounts)

    def test_inspect_asks_for_own_container_mounts(self):
        with open(self.log) as f:
            self.assertEqual(f.readline().rstrip("\n"), "inspect --format {{json .Mounts}} abc123")

    def test_every_compose_call_uses_the_host_path_and_inspect_runs_per_update(self):
        os.environ["FAKE_DOCKER_UP_RC"] = "1"  # up fails, so the rollback call runs too
        self.post()
        self.wait_done()
        ups = [c for c in self.docker_calls() if c.startswith("compose")]
        self.assertEqual(len(ups), 2)
        for call in ups:
            self.assertIn("--project-directory " + HOST_DIR + " -f " + self.deploy + "/compose.yaml", call)
        with open(self.log) as f:
            self.assertEqual(sum(l.startswith("inspect ") for l in f), 2)  # start-up + the update

    def test_missing_or_ambiguous_deploy_mount_refuses_to_start(self):
        other = {"Type": "bind", "Source": "/x", "Destination": "/other"}
        mine = {"Type": "bind", "Source": HOST_DIR, "Destination": self.deploy}
        for name, value in [("none", [other]), ("two", [mine, mine]), ("null", None), ("relative", [dict(mine, Source="rel")]),
                            ("junk", "not a list")]:
            self.mounts(value)
            with self.subTest(name), self.assertRaises(SystemExit):
                updater.make_server(updater.Config(self.config))
        os.environ["FAKE_DOCKER_MOUNTS"] = "not json"
        with self.assertRaises(SystemExit):
            updater.make_server(updater.Config(self.config))
        os.environ["FAKE_DOCKER_INSPECT_RC"] = "1"
        with self.assertRaises(SystemExit):
            updater.make_server(updater.Config(self.config))

    def test_no_self_id_refuses_to_start(self):
        with self.assertRaises(SystemExit):
            updater.make_server(updater.Config({**self.config, "NEPHOS_UPDATER_SELF": "", "HOSTNAME": ""}))

    def test_mount_lost_before_an_update_fails_it_without_changes(self):
        self.mounts([])
        self.post()
        status = self.wait_done()
        self.assertEqual(status["state"], "failed")
        self.assertIn("host path", status["reason"])
        self.assertEqual(self.env_bytes(), ENV_BEFORE)
        self.assertEqual(self.docker_calls(), [])


class UpdateFlowTests(UpdaterTestCase):
    def test_success_path(self):
        self.assertEqual(self.post("1.2.3-rc.1"), (202, {"state": "updating", "version": "1.2.3-rc.1"}))
        status = self.wait_done()
        self.assertEqual((status["state"], status["version"], status["previous"], status["reason"]),
                         ("succeeded", "1.2.3-rc.1", "1.0.0", None))
        self.assertTrue(status["updated_at"].endswith("Z"))
        calls = self.docker_calls()
        self.assertEqual(calls[0], "pull ghcr.io/suppakorn-tae/nephos:1.2.3-rc.1")
        self.assertEqual(calls[1], "pull ghcr.io/suppakorn-tae/nephos-web:1.2.3-rc.1")
        compose = ("compose -p nephos --project-directory %s -f %s/compose.yaml --env-file %s/.env up -d nephos nephos-web"
                   % (HOST_DIR, self.deploy, self.deploy))
        self.assertEqual(calls[2:], [compose])
        with open(self.log) as f:  # .env already held the new version when `up -d` ran
            self.assertIn("  env: NEPHOS_VERSION=1.2.3-rc.1", f.read().splitlines()[-1])
        self.assertEqual(self.env_bytes(), ENV_BEFORE.replace(b"NEPHOS_VERSION=1.0.0", b"NEPHOS_VERSION=1.2.3-rc.1"))
        self.assertEqual(os.listdir(self.deploy), [".env"])  # no temp file left

    def test_env_without_version_line_gets_one_and_default_previous_is_latest(self):
        with open(self.env_path, "wb") as f:
            f.write(b"A=1")
        self.post()
        self.assertEqual(self.wait_done()["previous"], "latest")
        self.assertEqual(self.env_bytes(), b"A=1\nNEPHOS_VERSION=1.2.3\n")

    def test_conflict_while_updating(self):
        open(self.hold, "w").close()
        self.assertEqual(self.post()[0], 202)
        self.assertEqual(self.post("1.2.4")[0], 409)
        self.assertEqual(self.call("GET", "/v1/status")[1]["state"], "updating")
        os.unlink(self.hold)
        self.assertEqual(self.wait_done()["state"], "succeeded")
        self.assertEqual(self.post("1.2.4")[0], 202)  # idle again after the first one finished
        self.wait_done()

    def test_never_ready_rolls_back(self):
        self.ready.code = 503
        self.post()
        status = self.wait_done()
        self.assertEqual((status["state"], status["previous"]), ("rolled_back", "1.0.0"))
        self.assertIn("/readyz not ready within 1 s", status["reason"])
        self.assertEqual(self.env_bytes(), ENV_BEFORE)
        ups = [c for c in self.docker_calls() if c.startswith("compose")]
        self.assertEqual(len(ups), 2)
        with open(self.log) as f:
            envs = [l for l in f.read().splitlines() if l.startswith("  env:")]
        self.assertEqual(envs[-1], "  env: NEPHOS_VERSION=1.0.0")

    def test_up_failure_rolls_back_and_failed_rollback_reports_both(self):
        os.environ["FAKE_DOCKER_UP_RC"] = "1"
        self.post()
        status = self.wait_done()
        self.assertEqual(status["state"], "failed")
        self.assertEqual(status["reason"].count("docker compose up failed"), 2)
        self.assertIn("rollback failed", status["reason"])
        self.assertLessEqual(len(status["reason"].encode()), 2048)
        self.assertEqual(self.env_bytes(), ENV_BEFORE)

    def test_pull_failure_changes_nothing(self):
        os.environ["FAKE_DOCKER_PULL_RC"] = "1"
        self.post()
        status = self.wait_done()
        self.assertEqual(status["state"], "failed")
        self.assertIn("docker pull ghcr.io/suppakorn-tae/nephos:1.2.3 failed", status["reason"])
        self.assertIn("pull says no", status["reason"])
        self.assertEqual(self.env_bytes(), ENV_BEFORE)
        self.assertEqual([c for c in self.docker_calls() if c.startswith("compose")], [])


class StatusPersistenceTests(UpdaterTestCase):
    def test_status_survives_a_restart(self):
        self.post()
        done = self.wait_done()
        self.assertEqual(done["state"], "succeeded")
        self.server = self.new_server()  # a second updater on the same state dir
        self.assertEqual(self.call("GET", "/v1/status")[1], done)

    def test_stale_updating_becomes_failed(self):
        with open(os.path.join(self.state, "status.json"), "w") as f:
            json.dump({"state": "updating", "version": "1.2.3", "previous": "1.0.0", "reason": None,
                       "updated_at": "2026-01-01T00:00:00Z"}, f)
        self.server = self.new_server()
        status = self.call("GET", "/v1/status")[1]
        self.assertEqual((status["state"], status["reason"]), ("failed", "updater restarted during the update"))
        self.assertEqual((status["version"], status["previous"]), ("1.2.3", "1.0.0"))
        with open(os.path.join(self.state, "status.json")) as f:  # and it is persisted
            self.assertEqual(json.load(f)["state"], "failed")
        self.assertEqual(self.post("1.2.4")[0], 202)  # no longer blocked
        self.wait_done()


if __name__ == "__main__":
    unittest.main()

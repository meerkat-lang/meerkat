"""Regression tests for run.py's dashboard peer ID discovery (issue #322)."""

import importlib.util
import os
import subprocess
import tempfile
import unittest
from unittest import mock

_HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("demo2_run", os.path.join(_HERE, "run.py"))
run = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(run)


class DashboardPeerIdTest(unittest.TestCase):
    def test_peer_id_is_read_from_listen_line(self):
        # A fresh dashboard.key yields a peer ID other than the one the demo
        # was originally written with; it must be taken from the server output.
        log = (
            "Using identity from demos/demo-2/dashboard.key\n"
            "Server listening at: /ip4/127.0.0.1/tcp/9240/p2p/12D3KooWFreshKeyPeerIdXXXXXXXXXXXXXXXXXXXXXXXXXXXX\n"
            "Browser clients connect at: /ip4/127.0.0.1/tcp/9241/ws/p2p/12D3KooWFreshKeyPeerIdXXXXXXXXXXXXXXXXXXXXXXXXXXXX\n"
        )
        self.assertEqual(
            run.peer_id_from_listen_log(log),
            "12D3KooWFreshKeyPeerIdXXXXXXXXXXXXXXXXXXXXXXXXXXXX",
        )

    def test_no_listen_line_gives_none(self):
        self.assertIsNone(run.peer_id_from_listen_log("Starting server...\n"))


class WaitForDashboardPeerIdTest(unittest.TestCase):
    LISTEN = (
        "Server listening at: /ip4/127.0.0.1/tcp/9240/p2p/12D3KooWNewSessionPeerIdXXXXXXXXXXXXXXXXXXXXXXXXX\n"
    )

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self._orig_glob = run.DASHBOARD_LOG_GLOB
        run.DASHBOARD_LOG_GLOB = os.path.join(self._tmp.name, "*.log")
        self.addCleanup(setattr, run, "DASHBOARD_LOG_GLOB", self._orig_glob)

    def _write(self, name, text):
        path = os.path.join(self._tmp.name, name)
        with open(path, "w", encoding="utf-8") as f:
            f.write(text)
        return path

    def test_finds_peer_id_in_new_log(self):
        self._write("dashboard_server.log", self.LISTEN)
        self.assertEqual(
            run.wait_for_dashboard_peer_id(set(), timeout=1.0),
            "12D3KooWNewSessionPeerIdXXXXXXXXXXXXXXXXXXXXXXXXX",
        )

    def test_ignores_logs_from_earlier_launches(self):
        old = self._write("old_dashboard_server.log", self.LISTEN.replace("NewSession", "OldSession"))
        self.assertIsNone(run.wait_for_dashboard_peer_id({old}, timeout=0.5))

    def test_reads_new_log_even_when_old_log_exists(self):
        old = self._write("old_dashboard_server.log", self.LISTEN.replace("NewSession", "OldSession"))
        self._write("new_dashboard_server.log", self.LISTEN)
        self.assertEqual(
            run.wait_for_dashboard_peer_id({old}, timeout=1.0),
            "12D3KooWNewSessionPeerIdXXXXXXXXXXXXXXXXXXXXXXXXX",
        )

    def test_log_without_listen_line_times_out(self):
        self._write("dashboard_server.log", "Starting server...\n")
        self.assertIsNone(run.wait_for_dashboard_peer_id(set(), timeout=0.5))

class BuildBeforeServerTest(unittest.TestCase):
    """On a fresh clone, mkn.py's first `cargo run` would compile meerkat while
    the dashboard's 10 s startup timeout runs (issue #351)."""

    class _MknStarted(Exception):
        pass

    def test_meerkat_is_built_before_mkn_starts(self):
        calls = []

        def fake_run(cmd, *args, **kwargs):
            calls.append(list(cmd))
            return subprocess.CompletedProcess(cmd, 0)

        def fake_popen(cmd, *args, **kwargs):
            calls.append(list(cmd))
            if "mkn.py" in cmd[1]:
                raise self._MknStarted()
            return mock.MagicMock()

        with mock.patch.object(run.subprocess, "run", fake_run), \
             mock.patch.object(run.subprocess, "Popen", fake_popen), \
             mock.patch.object(run, "kill_port"), \
             mock.patch.object(run.os.path, "exists", return_value=True), \
             mock.patch.object(run.atexit, "register"), \
             mock.patch.object(run.signal, "signal"):
            with self.assertRaises(self._MknStarted):
                run.main()

        build = ["cargo", "build", "-p", "meerkat"]
        self.assertIn(build, calls, "cargo build -p meerkat must run before mkn.py starts")
        mkn_index = next(i for i, c in enumerate(calls) if "mkn.py" in c[1])
        self.assertLess(calls.index(build), mkn_index, "cargo build -p meerkat must run before mkn.py starts")


if __name__ == "__main__":
    unittest.main()

"""Regression tests for run.py's dashboard peer ID discovery (issue #322)."""

import importlib.util
import os
import tempfile
import unittest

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


if __name__ == "__main__":
    unittest.main()

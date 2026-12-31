"""End-to-end headless browser test for the Meerkat WebAssembly client (#243).

Exercises the full browser workflow described in docs/web-client.md:
  1. Start a real Meerkat server running `meerkat/tests/s1.mkt` on OS-assigned
     TCP and WebSocket ports.
  2. Serve `meerkat-wasm/www` over HTTP on an OS-assigned loopback port.
  3. Open `index.html?addr=<ws_addr>&path=html_client.mkt` in headless Chromium
     via Playwright and wait for `#render` to show `z = 2`.
  4. Run `meerkat/tests/poke_s1.mkt` against the server's TCP address to
     increment `s1.x`.
  5. Wait for `#render` to re-render with `z = 4` via reactive push over the
     open WebSocket connection, with no uncaught browser errors. The client
     renders values the runtime pushes; nothing polls (#154).
  6. Open `client_button.mkt` in a second page and click its button: the
     click runs `s1.inc_x` on the server, and both pages re-render.
  7. Click twice in one JavaScript turn, so the second click is submitted
     while the first click's request to the server is still pending. Both
     actions commit, and once all three clicks have finished (the client's
     `data-clicks-*` counts), none failed.
  8. Load the button page again from its Load button: the new load takes
     over the page (`data-load`), stopping the first, and a click still runs
     its action once.
  9. Load `html_not_html.mkt`, whose `html` is not HTML, into the same page:
     the button page's view and controls are cleared, and the status screen
     shows why nothing renders, rather than spinning.
 10. Open `html_local_shadows_import.mkt`, which declares `s1` and imports
     it: the local service renders, as a native node prefers its own.

Prerequisites:
    cargo build --locked -p meerkat
    wasm-pack build --target web --out-dir www/pkg --dev meerkat-wasm
    pip install playwright

Run from the workspace root:
    python3 scripts/test_browser.py
    python3 -m unittest scripts/test_browser.py   # helper unit tests only
"""

from __future__ import annotations

import argparse
import functools
import http.server
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from urllib.parse import urlencode
from urllib.request import urlopen

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_MEERKAT_BIN = (
    REPO_ROOT / "target" / "debug" / ("meerkat.exe" if sys.platform == "win32" else "meerkat")
)
DEFAULT_WWW_DIR = REPO_ROOT / "meerkat-wasm" / "www"
S1_MKT = REPO_ROOT / "meerkat" / "tests" / "s1.mkt"
CLIENT_BUTTON_MKT = "client_button.mkt"
HTML_NOT_HTML_MKT = "html_not_html.mkt"
LOCAL_SHADOWS_IMPORT_MKT = "html_local_shadows_import.mkt"
POKE_S1_MKT = REPO_ROOT / "meerkat" / "tests" / "poke_s1.mkt"

SERVER_READY_LINE = "Server running, press Ctrl+C to stop..."
_TCP_ADDR_RE = re.compile(r"^Server listening at:\s+(\S+)\s*$")
_WS_ADDR_RE = re.compile(r"^Browser clients connect at:\s+(\S+)\s*$")


def parse_server_line(line: str, state: dict[str, object]) -> None:
    """Update `state` from a single line of Meerkat server output.

    Args:
        line: One line from the server's stdout/stderr.
        state: Mutable dict holding `tcp_addr`, `ws_addr`, and `ready`.
    """
    stripped = line.strip()
    tcp_match = _TCP_ADDR_RE.match(stripped)
    if tcp_match:
        state["tcp_addr"] = tcp_match.group(1)
        return
    ws_match = _WS_ADDR_RE.match(stripped)
    if ws_match:
        state["ws_addr"] = ws_match.group(1)
        return
    if SERVER_READY_LINE in stripped:
        state["ready"] = True


def build_client_url(base_url: str, ws_addr: str, path: str = "html_client.mkt") -> str:
    """Build the host-page URL with query parameters that trigger auto-connect."""
    query = urlencode({"addr": ws_addr, "path": path})
    return f"{base_url.rstrip('/')}/index.html?{query}"


def resolve_browser_channel(requested: str | None) -> str | None:
    """Pick the Playwright browser channel to launch.

    Args:
        requested: `"auto"`, `"chrome"`, another Playwright channel name, or
            `""`/`"none"`/`None` to use Playwright's bundled Chromium.

    Returns:
        Channel string to pass to `playwright.chromium.launch(channel=...)`, or
        `None` for bundled Chromium.
    """
    if requested is None or requested.lower() in ("", "none"):
        return None
    if requested.lower() == "auto":
        for binary in ("google-chrome", "google-chrome-stable"):
            if shutil.which(binary):
                return "chrome"
        return None
    return requested


def format_diagnostics(
    *,
    reason: str,
    console_logs: list[str],
    page_errors: list[str],
    failed_requests: list[str],
    server_log: str,
    render_text: str | None = None,
    out_text: str | None = None,
    poke_output: str | None = None,
) -> str:
    """Format browser and server diagnostics for a failed test run."""
    sections = [f"FAIL: {reason}"]
    if render_text is not None:
        sections.append(f"--- #render ---\n{render_text}")
    if out_text is not None:
        sections.append(f"--- #out ---\n{out_text}")
    if page_errors:
        sections.append("--- browser pageerror ---\n" + "\n".join(page_errors))
    if failed_requests:
        sections.append("--- browser requestfailed ---\n" + "\n".join(failed_requests))
    if console_logs:
        sections.append("--- browser console ---\n" + "\n".join(console_logs))
    else:
        sections.append("--- browser console ---\n(no console output)")
    if poke_output is not None:
        sections.append(f"--- poke_s1 output ---\n{poke_output}")
    sections.append(f"--- meerkat server log ---\n{server_log or '(no server output)'}")
    return "\n\n".join(sections)


def _decode_output(output: bytes | str | None) -> str | None:
    """Decode subprocess output (`TimeoutExpired.output` is `bytes` even with `text=True`)."""
    if isinstance(output, bytes):
        return output.decode("utf-8", errors="replace")
    return output


def _terminate_process(proc: subprocess.Popen[str]) -> None:
    """Stop `proc` (and its process group on POSIX) without leaving orphans."""
    if proc.poll() is not None:
        return
    if sys.platform == "win32":
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
    else:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            return
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait(timeout=5)


class MeerkatServer:
    """Context manager running `meerkat --server` on OS-assigned TCP/WS ports."""

    def __init__(self, meerkat_bin: Path, mkt_file: Path, startup_timeout: float = 15.0):
        self.meerkat_bin = meerkat_bin
        self.mkt_file = mkt_file
        self.startup_timeout = startup_timeout
        self.proc: subprocess.Popen[str] | None = None
        self.tcp_addr: str | None = None
        self.ws_addr: str | None = None
        self._lines: list[str] = []
        self._lock = threading.Lock()
        self._ready_event = threading.Event()
        self._reader: threading.Thread | None = None

    @property
    def log(self) -> str:
        with self._lock:
            return "".join(self._lines)

    def __enter__(self) -> MeerkatServer:
        kwargs: dict[str, object] = {}
        if sys.platform == "win32":
            kwargs["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP
        else:
            kwargs["start_new_session"] = True

        cmd = [
            str(self.meerkat_bin),
            "-f",
            str(self.mkt_file),
            "--server",
            "--local",
            "--port",
            "0",
            "--ws-port",
            "0",
        ]
        self.proc = subprocess.Popen(
            cmd,
            cwd=str(REPO_ROOT),
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            bufsize=1,
            **kwargs,
        )

        state: dict[str, object] = {"tcp_addr": None, "ws_addr": None, "ready": False}

        def _read_stdout() -> None:
            assert self.proc is not None and self.proc.stdout is not None
            for line in self.proc.stdout:
                with self._lock:
                    self._lines.append(line)
                parse_server_line(line, state)
                if state["tcp_addr"] and state["ws_addr"] and state["ready"]:
                    self.tcp_addr = str(state["tcp_addr"])
                    self.ws_addr = str(state["ws_addr"])
                    self._ready_event.set()
            # Wake waiter immediately if server exited before becoming ready.
            self._ready_event.set()

        try:
            self._reader = threading.Thread(target=_read_stdout, daemon=True)
            self._reader.start()

            if not self._ready_event.wait(timeout=self.startup_timeout):
                raise RuntimeError(
                    f"Timed out after {self.startup_timeout}s waiting for Meerkat server to start.\n"
                    f"{self.log}"
                )

            if not self.tcp_addr or not self.ws_addr or self.proc.poll() is not None:
                rc = self.proc.poll()
                raise RuntimeError(
                    f"Meerkat server exited before becoming ready (returncode={rc}).\n{self.log}"
                )
        except BaseException:
            self.__exit__(None, None, None)
            raise
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        if self.proc is not None:
            _terminate_process(self.proc)
        if self._reader is not None:
            self._reader.join(timeout=2)
        if self.proc is not None and self.proc.stdout is not None:
            self.proc.stdout.close()


class _WasmHTTPRequestHandler(http.server.SimpleHTTPRequestHandler):
    """Static handler with explicit MIME types for `.wasm` and `.js`."""

    extensions_map = {
        **http.server.SimpleHTTPRequestHandler.extensions_map,
        ".wasm": "application/wasm",
        ".js": "application/javascript",
        ".mjs": "application/javascript",
    }

    def __init__(self, *args, verbose: bool = False, **kwargs):
        self._verbose = verbose
        super().__init__(*args, **kwargs)

    def log_message(self, format: str, *args) -> None:  # noqa: A002
        if self._verbose:
            super().log_message(format, *args)


class StaticHttpServer:
    """Context manager serving a directory over loopback HTTP on an OS-assigned port."""

    def __init__(self, directory: Path, verbose: bool = False):
        self.directory = directory
        self.verbose = verbose
        self._httpd: http.server.ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self.base_url: str = ""

    def __enter__(self) -> StaticHttpServer:
        handler = functools.partial(
            _WasmHTTPRequestHandler,
            directory=str(self.directory),
            verbose=self.verbose,
        )
        self._httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        port = self._httpd.server_address[1]
        self.base_url = f"http://127.0.0.1:{port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        if self._httpd is not None:
            self._httpd.shutdown()
            self._httpd.server_close()
        if self._thread is not None:
            self._thread.join(timeout=2)


def run_browser_test(
    *,
    meerkat_bin: Path = DEFAULT_MEERKAT_BIN,
    www_dir: Path = DEFAULT_WWW_DIR,
    channel: str | None = "auto",
    timeout: float = 15.0,
    verbose: bool = False,
) -> bool:
    """Run the end-to-end headless browser test against a live Meerkat server.

    Returns:
        True if the initial render, the pushed update and both clicks succeeded cleanly,
        False otherwise (after printing full diagnostics).
    """
    if not meerkat_bin.is_file():
        print(
            f"ERROR: meerkat binary not found at {meerkat_bin}\n"
            "Build it first with: cargo build --locked -p meerkat",
            file=sys.stderr,
        )
        return False

    wasm_entry = www_dir / "pkg" / "meerkat_wasm.js"
    if not wasm_entry.is_file():
        print(
            f"ERROR: WebAssembly bundle not found at {wasm_entry}\n"
            "Build it first with: wasm-pack build --target web --out-dir www/pkg --dev meerkat-wasm",
            file=sys.stderr,
        )
        return False

    try:
        from playwright.sync_api import expect, sync_playwright
    except ImportError:
        print(
            "ERROR: Playwright for Python is not installed.\n"
            "Install it with: python3 -m pip install playwright",
            file=sys.stderr,
        )
        return False

    resolved_channel = resolve_browser_channel(channel)
    timeout_ms = int(timeout * 1000)
    console_logs: list[str] = []
    page_errors: list[str] = []
    failed_requests: list[str] = []
    poke_output: str | None = None
    render_text: str | None = None
    out_text: str | None = None
    start = time.monotonic()

    with MeerkatServer(meerkat_bin, S1_MKT, startup_timeout=timeout) as server:
        assert server.tcp_addr and server.ws_addr
        with StaticHttpServer(www_dir, verbose=verbose) as httpd:
            url = build_client_url(httpd.base_url, server.ws_addr, "html_client.mkt")
            if verbose:
                print(f"[browser] server TCP: {server.tcp_addr}")
                print(f"[browser] server WS:  {server.ws_addr}")
                print(f"[browser] page URL:   {url}")
                print(f"[browser] channel:    {resolved_channel or 'bundled chromium'}")

            with sync_playwright() as p:
                launch_kwargs: dict[str, object] = {"headless": True}
                if resolved_channel is not None:
                    launch_kwargs["channel"] = resolved_channel
                browser = None
                page = None
                button_page = None

                def observe(p) -> None:
                    p.on("console", lambda msg: console_logs.append(f"[{msg.type}] {msg.text}"))
                    p.on("pageerror", lambda err: page_errors.append(str(err)))
                    p.on(
                        "requestfailed",
                        lambda req: failed_requests.append(f"{req.method} {req.url}: {req.failure}"),
                    )

                try:
                    browser = p.chromium.launch(**launch_kwargs)
                    page = browser.new_page()
                    observe(page)

                    page.goto(url, wait_until="domcontentloaded", timeout=timeout_ms)
                    render = page.locator("#render")

                    # 1. Wait for initial render: s1.x=0 -> s1.y=1 -> s2.z=2.
                    expect(render).to_have_text("z = 2", timeout=timeout_ms)
                    if page_errors:
                        raise AssertionError(
                            f"Uncaught browser error(s) during initial render: {page_errors}"
                        )

                    # 2. Mutate s1.x via native client over TCP.
                    poke_cmd = [
                        str(meerkat_bin),
                        "-f",
                        str(POKE_S1_MKT),
                        "-i",
                        f"{server.tcp_addr}/s1",
                        "--local",
                    ]
                    try:
                        poke = subprocess.run(
                            poke_cmd,
                            cwd=str(REPO_ROOT),
                            stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT,
                            text=True,
                            timeout=timeout,
                        )
                    except subprocess.TimeoutExpired as exc:
                        poke_output = _decode_output(exc.output)
                        raise
                    poke_output = poke.stdout
                    if poke.returncode != 0:
                        raise RuntimeError(f"poke_s1 exited with status {poke.returncode}")

                    # 3. Wait for reactive push over WebSocket: s1.x=1 -> s1.y=2 -> s2.z=4.
                    expect(render).to_have_text("z = 4", timeout=timeout_ms)
                    if page_errors:
                        raise AssertionError(
                            f"Uncaught browser error(s) during reactive update: {page_errors}"
                        )

                    # 4. A click runs its handler's action on the server:
                    #    s1.x=2 -> z=6, pushed to both pages.
                    button_page = browser.new_page()
                    observe(button_page)
                    button_page.goto(
                        build_client_url(httpd.base_url, server.ws_addr, CLIENT_BUTTON_MKT),
                        wait_until="domcontentloaded",
                        timeout=timeout_ms,
                    )
                    button_render = button_page.locator("#render")
                    expect(button_render).to_contain_text("z = 4", timeout=timeout_ms)
                    button = button_page.locator("#render button")
                    button.click(timeout=timeout_ms)
                    expect(button_render).to_contain_text("z = 6", timeout=timeout_ms)
                    expect(render).to_have_text("z = 6", timeout=timeout_ms)

                    # 5. Two clicks in one JavaScript turn: the second is
                    #    submitted before the first's request to the server
                    #    can be answered. Both commit: s1.x=4 -> z=10.
                    button.evaluate("b => { b.click(); b.click(); }")
                    expect(button_render).to_contain_text("z = 10", timeout=timeout_ms)
                    expect(render).to_have_text("z = 10", timeout=timeout_ms)
                    # A pushed value can arrive before its action's commit
                    # is acknowledged: wait for every click to finish
                    body = button_page.locator("body")
                    expect(body).to_have_attribute("data-clicks-submitted", "3")
                    expect(body).to_have_attribute(
                        "data-clicks-finished", "3", timeout=timeout_ms
                    )
                    failed = body.get_attribute("data-clicks-failed")
                    if failed != "0":
                        button_out = button_page.locator("#out").text_content()
                        raise AssertionError(f"{failed} click(s) failed: {button_out}")
                    if page_errors:
                        raise AssertionError(f"Uncaught browser error(s) during clicks: {page_errors}")

                    # 6. Loading again replaces the first load, which stops:
                    #    one click is one action, s1.x=5 -> z=12
                    expect(body).to_have_attribute("data-load", "1")
                    button_page.evaluate("() => document.getElementById('go').click()")
                    expect(body).to_have_attribute("data-load", "2", timeout=timeout_ms)
                    expect(button_render).to_contain_text("z = 10", timeout=timeout_ms)
                    button.click(timeout=timeout_ms)
                    expect(button_render).to_contain_text("z = 12", timeout=timeout_ms)
                    expect(render).to_have_text("z = 12", timeout=timeout_ms)
                    expect(body).to_have_attribute(
                        "data-clicks-finished", "4", timeout=timeout_ms
                    )
                    failed = body.get_attribute("data-clicks-failed")
                    if failed != "0":
                        button_out = button_page.locator("#out").text_content()
                        raise AssertionError(f"{failed} click(s) failed after reload: {button_out}")

                    # #271: separate controls retain their own handlers. A
                    # changed handler, even with identical markup, is rebound.
                    controls = browser.new_page()
                    observe(controls)
                    controls.goto(build_client_url(httpd.base_url, server.ws_addr, "client_controls.mkt"))
                    expect(controls.locator("#count")).to_have_text("0", timeout=timeout_ms)
                    controls.locator("#add").click()
                    expect(controls.locator("#count")).to_have_text("1", timeout=timeout_ms)
                    controls.locator("#large").check()
                    expect(controls.locator("body")).to_have_attribute("data-clicks-finished", "2", timeout=timeout_ms)
                    expect(controls.locator("#large")).to_be_checked(timeout=timeout_ms)
                    controls.locator("#add").click()
                    expect(controls.locator("#count")).to_have_text("11", timeout=timeout_ms)
                    expect(controls.locator("body")).to_have_attribute("data-clicks-finished", "3", timeout=timeout_ms)
                    old_remote = int(controls.locator("#server").text_content())
                    controls.locator("#remote").click()
                    expect(controls.locator("#server")).to_have_text(str(old_remote + 1), timeout=timeout_ms)
                    expect(controls.locator("#count")).to_have_text("11")

                    # A text input survives its own reactive replacement,
                    # including focus, and interpolation cannot create markup.
                    expect(controls.locator("body")).to_have_attribute("data-clicks-finished", "4", timeout=timeout_ms)
                    field = controls.locator("#text")
                    field.focus()
                    for letter, expected in [("a", "a"), ("b", "ab"), ("c", "abc")]:
                        controls.keyboard.type(letter)
                        expect(controls.locator("#echo")).to_have_text(expected, timeout=timeout_ms)
                        expect(field).to_be_focused()
                    injected = '<button id="injected">not markup</button>&'
                    field.fill(injected)
                    expect(controls.locator("#echo")).to_have_text(injected, timeout=timeout_ms)
                    expect(controls.locator("#echo")).to_have_attribute("title", injected)
                    expect(controls.locator("#injected")).to_have_count(0)
                    expect(controls.locator("body")).to_have_attribute("data-clicks-finished", "8", timeout=timeout_ms)
                    controls.locator("#second").fill("second input")
                    controls.locator("#second").dispatch_event("change")
                    expect(controls.locator("#second-echo")).to_have_text("second input", timeout=timeout_ms)
                    expect(controls.locator("#echo")).to_have_text(injected)
                    expect(controls.locator("body")).to_have_attribute("data-clicks-finished", "9", timeout=timeout_ms)
                    expect(controls.locator("body")).to_have_attribute("data-clicks-failed", "0")
                    # Textareas preserve a mid-text caret across reactive updates.
                    area = controls.locator("#area")
                    area.focus()
                    area.evaluate("e => e.setSelectionRange(2, 2)")
                    for finished, letter, expected, caret in [(10, "X", "abXcd", 3), (11, "Y", "abXYcd", 4)]:
                        controls.keyboard.type(letter)
                        expect(controls.locator("body")).to_have_attribute("data-clicks-finished", str(finished), timeout=timeout_ms)
                        expect(area).to_have_value(expected, timeout=timeout_ms)
                        expect(area).to_be_focused()
                        assert area.evaluate("e => e.selectionStart") == caret
                    expect(controls.locator("body")).to_have_attribute("data-clicks-finished", "11", timeout=timeout_ms)

                    # Restoring selection queues a native select event. It must
                    # not run an action, while later user selections still do.
                    selectable = controls.locator("#selectable")
                    selectable.focus()
                    for count, selection_start, selection_end, direction in [(1, 1, 2, "forward"), (2, 0, 3, "backward")]:
                        selectable.evaluate("(e, range) => e.setSelectionRange(...range)", [selection_start, selection_end, direction])
                        expect(controls.locator("#selections")).to_have_text(str(count), timeout=timeout_ms)
                        expect(selectable).to_be_focused()
                        assert selectable.evaluate("e => [e.selectionStart, e.selectionEnd]") == [selection_start, selection_end]
                        assert selectable.evaluate("e => e.selectionDirection") == direction
                        controls.wait_for_timeout(150)
                        expect(controls.locator("#selections")).to_have_text(str(count))
                    expect(controls.locator("body")).to_have_attribute("data-clicks-finished", "13", timeout=timeout_ms)
                    expect(controls.locator("body")).to_have_attribute("data-clicks-submitted", "13")
                    expect(controls.locator("body")).to_have_attribute("data-clicks-failed", "0")
                    assert controls.locator("#icon").evaluate("e => e.namespaceURI") == "http://www.w3.org/2000/svg"
                    assert controls.locator("#dot").evaluate("e => e.getBBox().width") == 10
                    expect(controls.locator("#icon")).to_have_attribute("viewBox", "0 0 20 20")
                    assert controls.locator("#svg-html").evaluate("e => e.namespaceURI") == "http://www.w3.org/1999/xhtml"
                    controls.close()

                    # 7. Loading a file whose html is not HTML into the same
                    #    page: the earlier view and its controls go, and the
                    #    status screen says why nothing renders
                    button_page.evaluate(
                        """path => {
                            document.getElementById('path').value = path;
                            document.getElementById('go').click();
                        }""",
                        HTML_NOT_HTML_MKT,
                    )
                    expect(body).to_have_attribute("data-load", "3", timeout=timeout_ms)
                    expect(button_page.locator("#status-text")).to_contain_text(
                        "html is not HTML", timeout=timeout_ms
                    )
                    expect(button_page.locator("#status")).to_be_visible()
                    expect(button_page.locator("#status .spinner")).to_have_count(0)
                    expect(button_page.locator("#render button")).to_have_count(0)
                    if "html is not HTML" not in (button_page.locator("#out").text_content() or ""):
                        raise AssertionError("the summary overwrote the render diagnostic in #out")

                    # 8. A service the file declares is served by the
                    #    browser even if the file also imports that name
                    local_page = browser.new_page()
                    observe(local_page)
                    local_page.goto(
                        build_client_url(httpd.base_url, server.ws_addr, LOCAL_SHADOWS_IMPORT_MKT),
                        wait_until="domcontentloaded",
                        timeout=timeout_ms,
                    )
                    expect(local_page.locator("#render")).to_have_text(
                        "LOCAL UI", timeout=timeout_ms
                    )
                    if "import s1 ignored" not in (local_page.locator("#out").text_content() or ""):
                        raise AssertionError("the summary does not say the import was ignored")
                    local_page.close()
                except Exception as exc:
                    if page is not None:
                        try:
                            render_text = page.locator("#render").inner_text(timeout=1000)
                        except Exception:
                            render_text = None
                        try:
                            out_text = page.locator("#out").inner_text(timeout=1000)
                        except Exception:
                            out_text = None
                    if button_page is not None:
                        for name in ("render", "out"):
                            try:
                                text = button_page.locator(f"#{name}").inner_text(timeout=1000)
                            except Exception:
                                text = "(unavailable)"
                            out_text = f"{out_text}\n--- {CLIENT_BUTTON_MKT} #{name} ---\n{text}"
                    print(
                        format_diagnostics(
                            reason=str(exc),
                            console_logs=console_logs,
                            page_errors=page_errors,
                            failed_requests=failed_requests,
                            server_log=server.log,
                            render_text=render_text,
                            out_text=out_text,
                            poke_output=poke_output,
                        ),
                        file=sys.stderr,
                    )
                    return False
                finally:
                    if browser is not None:
                        browser.close()

    elapsed = time.monotonic() - start
    print(
        f"test browser_render_push_and_clicks ... ok "
        f"({elapsed:.2f}s, channel={resolved_channel or 'chromium'})"
    )
    return True


class BrowserTestHelpersUnit(unittest.TestCase):
    """Unit tests for URL/log helpers and static WASM HTTP serving."""

    def test_parse_server_line_extracts_addresses_and_ready(self) -> None:
        state: dict[str, object] = {"tcp_addr": None, "ws_addr": None, "ready": False}
        lines = [
            "Server listening at: /ip4/127.0.0.1/tcp/41234/p2p/12D3KooWExample\n",
            "Browser clients connect at: /ip4/127.0.0.1/tcp/41235/ws/p2p/12D3KooWExample\n",
            "Service URL: /ip4/127.0.0.1/tcp/41234/p2p/12D3KooWExample/s1\n",
            f"{SERVER_READY_LINE}\n",
        ]
        for line in lines:
            parse_server_line(line, state)
        self.assertEqual(state["tcp_addr"], "/ip4/127.0.0.1/tcp/41234/p2p/12D3KooWExample")
        self.assertEqual(state["ws_addr"], "/ip4/127.0.0.1/tcp/41235/ws/p2p/12D3KooWExample")
        self.assertTrue(state["ready"])

    def test_build_client_url_encodes_multiaddr(self) -> None:
        url = build_client_url(
            "http://127.0.0.1:8080",
            "/ip4/127.0.0.1/tcp/9001/ws/p2p/12D3KooWTest",
            "html_client.mkt",
        )
        self.assertEqual(
            url,
            "http://127.0.0.1:8080/index.html"
            "?addr=%2Fip4%2F127.0.0.1%2Ftcp%2F9001%2Fws%2Fp2p%2F12D3KooWTest"
            "&path=html_client.mkt",
        )

    def test_static_http_server_sets_wasm_mime_type(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "sample.wasm").write_bytes(b"\x00asm\x01\x00\x00\x00")
            with StaticHttpServer(root) as httpd:
                with urlopen(f"{httpd.base_url}/sample.wasm", timeout=5) as resp:
                    self.assertEqual(resp.status, 200)
                    self.assertEqual(resp.headers.get_content_type(), "application/wasm")
                    self.assertEqual(resp.read(), b"\x00asm\x01\x00\x00\x00")

    def test_format_diagnostics_includes_console_and_server_log(self) -> None:
        text = format_diagnostics(
            reason="timeout waiting for z = 2",
            console_logs=["[error] panicked at wasm"],
            page_errors=["RuntimeError: unreachable"],
            failed_requests=[],
            server_log="Server listening at: /ip4/127.0.0.1/tcp/1234/p2p/peer\n",
            render_text="",
            out_text="error: connect failed",
        )
        self.assertIn("timeout waiting for z = 2", text)
        self.assertIn("panicked at wasm", text)
        self.assertIn("RuntimeError: unreachable", text)
        self.assertIn("error: connect failed", text)
        self.assertIn("Server listening at:", text)

    def test_decode_output_handles_bytes_str_and_none(self) -> None:
        self.assertEqual(_decode_output(b"hello \xff"), "hello \ufffd")
        self.assertEqual(_decode_output("already str"), "already str")
        self.assertIsNone(_decode_output(None))

    @unittest.skipIf(sys.platform == "win32", "uses POSIX sh")
    def test_meerkat_server_cleans_up_child_on_startup_interrupt(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            script = Path(tmp) / "hang.sh"
            script.write_text("#!/bin/sh\nsleep 60\n", encoding="utf-8")
            script.chmod(0o755)
            server = MeerkatServer(script, S1_MKT, startup_timeout=5.0)
            server._ready_event.wait = lambda timeout=None: (_ for _ in ()).throw(  # type: ignore[method-assign]
                KeyboardInterrupt()
            )
            with self.assertRaises(KeyboardInterrupt):
                with server:
                    pass
            self.assertIsNotNone(server.proc)
            assert server.proc is not None
            self.assertIsNotNone(server.proc.poll())


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run Meerkat headless browser E2E test.")
    parser.add_argument(
        "--meerkat-bin",
        type=Path,
        default=DEFAULT_MEERKAT_BIN,
        help="Path to the compiled meerkat binary.",
    )
    parser.add_argument(
        "--www-dir",
        type=Path,
        default=DEFAULT_WWW_DIR,
        help="Directory containing index.html and pkg/meerkat_wasm.js.",
    )
    parser.add_argument(
        "--channel",
        default="auto",
        help="Playwright browser channel ('auto', 'chrome', or '' for bundled chromium).",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=15.0,
        help="Timeout in seconds for server startup, render, and reactive update.",
    )
    parser.add_argument("--verbose", action="store_true", help="Print server URLs and HTTP logs.")
    args = parser.parse_args(argv)

    ok = run_browser_test(
        meerkat_bin=args.meerkat_bin,
        www_dir=args.www_dir,
        channel=args.channel,
        timeout=args.timeout,
        verbose=args.verbose,
    )
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())

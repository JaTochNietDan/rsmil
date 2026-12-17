"""Measure the actual macOS presentation window through replay and reloads.

Run with mise exec -- python tests/macos_window.py /path/to/rsmil
"""
import ctypes as c
import os
from pathlib import Path
import plistlib
import queue
import signal
import subprocess
import sys
import tempfile
import threading
import time


def framework(name):
    return c.CDLL(f"/System/Library/Frameworks/{name}.framework/{name}")


def api(function, result, *args):
    function.argtypes = args
    function.restype = result
    return function


class Rect(c.Structure):
    _fields_ = [(key, c.c_double) for key in ("X", "Y", "Width", "Height")]


cg = framework("CoreGraphics")
cf = framework("CoreFoundation")
ptr = c.c_void_p
active_displays = api(cg.CGGetActiveDisplayList, c.c_int, c.c_uint, ptr, ptr)
main_display = api(cg.CGMainDisplayID, c.c_uint)
bounds = api(cg.CGDisplayBounds, Rect, c.c_uint)
windows = api(cg.CGWindowListCopyWindowInfo, ptr, c.c_uint, c.c_uint)
encode = api(cf.CFPropertyListCreateData, ptr, ptr, ptr, c.c_long, c.c_long, ptr)
size = api(cf.CFDataGetLength, c.c_long, ptr)
data = api(cf.CFDataGetBytePtr, ptr, ptr)
release = api(cf.CFRelease, None, ptr)


def screens():
    ids = (c.c_uint * 32)()
    count = c.c_uint()
    if active_displays(len(ids), ids, c.byref(count)):
        raise RuntimeError("Cannot enumerate active screens")
    # A virtual desktop can have a main screen with no active hardware displays.
    for screen in {main_display(), *ids[:count.value]}:
        rect = bounds(screen)
        yield {key: getattr(rect, key) for key, _ in Rect._fields_}


def presentation(pid):
    # WindowServer can report a scaled window even when NSWindow.frame
    # already matches the display. Read on-screen geometry without pixels.
    info = windows(1, 0)  # kCGWindowListOptionOnScreenOnly
    if not info:
        raise RuntimeError("A graphical session is required")
    try:
        blob = encode(None, info, 200, 0, None)  # binary property list
    finally:
        release(info)
    if not blob:
        raise RuntimeError("Cannot read window metadata")
    try:
        entries = plistlib.loads(c.string_at(data(blob), size(blob)))
    finally:
        release(blob)
    matches = [(w["kCGWindowNumber"], w["kCGWindowBounds"]) for w in entries
               if w["kCGWindowOwnerPID"] == pid and w["kCGWindowLayer"] == 0]
    assert len(matches) == 1, matches
    return matches[0]


def verify(player, playlist, fullscreen):
    xml = '<smil><body><brush color="navy" begin="400ms" dur="600ms"/></body></smil>'
    playlist.write_text(xml)
    cmd = [player, "--refresh-seconds", "0"]
    if fullscreen:
        cmd.append("--fullscreen")
    with subprocess.Popen([*cmd, playlist], stdin=subprocess.PIPE, stderr=subprocess.PIPE,
                          env=dict(os.environ, RSMIL_CONTROLLER="pipe"), text=True) as proc:
        events = queue.Queue()

        def read():
            for line in proc.stderr:
                events.put(line.strip())

        threading.Thread(target=read, daemon=True).start()
        original = None

        def wait(event):
            nonlocal original
            deadline = time.monotonic() + 6
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    raise RuntimeError(f"Exited while waiting for {event}")
                try:
                    line = events.get(timeout=0.05)
                except queue.Empty:
                    line = None
                if original is not None or line == "RSMIL_VISIBLE":
                    current = presentation(proc.pid)
                    if original is None:
                        original = current
                        if fullscreen:
                            assert current[1] in list(screens()), current
                    assert current == original, (current, original)
                if line == event:
                    return
            raise TimeoutError(event)

        def reload(content):
            playlist.write_text(content)
            proc.stdin.write("R")
            proc.stdin.flush()

        try:
            wait("RSMIL_VISIBLE")
            wait("RSMIL_IDLE")
            wait("RSMIL_VISIBLE")
            reload("<bad>")
            wait("RSMIL_STALE")
            reload(xml.replace("navy", "red"))
            wait("RSMIL_UPDATED")
            wait("RSMIL_VISIBLE")
            proc.send_signal(signal.SIGINT)
            status = proc.wait(timeout=4)
            assert status == 0, status
            print("Fullscreen" if fullscreen else "Windowed", original)
        finally:
            if proc.poll() is None:
                proc.kill()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        for fullscreen in (True, False):
            verify(Path(sys.argv[1]).resolve(), Path(directory) / "show.smil", fullscreen)

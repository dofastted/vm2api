#!/usr/bin/env python3
"""Local native Skydive WebRTC signaling proxy + macOS desktop test controller.

Exposes the exact same HTTP signaling contract as vm2api's Rust gateway:
  POST /realtime/sd
  POST /v1/realtime/sd
  POST /v1/skydive/sessions
  POST /skydive/sessions

Plus a built-in local browser WebRTC controller & macOS CoreGraphics executor:
  GET  /            -> Interactive Skydive WebRTC desktop UI (screen + mic + DataChannel)
  GET  /health      -> Health & macOS Accessibility trust status
  POST /local/exec  -> Execute native `computer.commands` on macOS via CoreGraphics

Usage:
  python3 scripts/skydive-local-proxy.py
  # A random API key is generated and printed once. Set SKYDIVE_PROXY_KEY to
  # choose it yourself. Then open http://127.0.0.1:8787/ and paste the key.

Security: listens on loopback only, rejects other Host / Origin values, sends no
CORS headers, and requires the key for every POST.
"""

from __future__ import annotations

import ctypes
import json
import os
import secrets
import subprocess
import sys
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

UPSTREAM_URL = os.environ.get("KIN_SKYDIVE_UPSTREAM_URL", "https://chatgpt.com/realtime/sd")
AUTH_PATH = os.path.expanduser(os.environ.get("CODEX_AUTH_PATH", "~/.codex/auth.json"))
API_KEY = os.environ.get("SKYDIVE_PROXY_KEY", "").strip()
HOST = os.environ.get("SKYDIVE_PROXY_HOST", "127.0.0.1")
PORT = int(os.environ.get("SKYDIVE_PROXY_PORT", "8787"))
LOOPBACK_HOSTS = ("127.0.0.1", "localhost")
USER_AGENT = "Freefall/0.5.0 (macos) SkydiveEvents/1"
MAX_BODY = 512 * 1024

ALLOWED_PATHS = {
    "/realtime/sd",
    "/v1/realtime/sd",
    "/v1/skydive/sessions",
    "/skydive/sessions",
}


# ---------------------------------------------------------------------------
# macOS CoreGraphics native mouse/keyboard executor (zero external deps)
# ---------------------------------------------------------------------------
class CGPoint(ctypes.Structure):
    _fields_ = [("x", ctypes.c_double), ("y", ctypes.c_double)]


class CGSize(ctypes.Structure):
    _fields_ = [("width", ctypes.c_double), ("height", ctypes.c_double)]


class CGRect(ctypes.Structure):
    _fields_ = [("origin", CGPoint), ("size", CGSize)]


_CG = None
_AS = None

if sys.platform == "darwin":
    try:
        _CG = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
        _CG.CGMainDisplayID.restype = ctypes.c_uint32
        _CG.CGDisplayBounds.argtypes = [ctypes.c_uint32]
        _CG.CGDisplayBounds.restype = CGRect
        _CG.CGEventCreateMouseEvent.argtypes = [
            ctypes.c_void_p,
            ctypes.c_uint32,
            CGPoint,
            ctypes.c_uint32,
        ]
        _CG.CGEventCreateMouseEvent.restype = ctypes.c_void_p
        _CG.CGEventCreateKeyboardEvent.argtypes = [
            ctypes.c_void_p,
            ctypes.c_uint16,
            ctypes.c_bool,
        ]
        _CG.CGEventCreateKeyboardEvent.restype = ctypes.c_void_p
        _CG.CGEventKeyboardSetUnicodeString.argtypes = [
            ctypes.c_void_p,
            ctypes.c_size_t,
            ctypes.POINTER(ctypes.c_uint16),
        ]
        _CG.CGEventSetIntegerValueField.argtypes = [
            ctypes.c_void_p,
            ctypes.c_uint32,
            ctypes.c_int64,
        ]
        _CG.CGEventSetFlags.argtypes = [ctypes.c_void_p, ctypes.c_uint64]
        _CG.CGEventCreateScrollWheelEvent.argtypes = [
            ctypes.c_void_p,
            ctypes.c_uint32,
            ctypes.c_uint32,
            ctypes.c_int32,
            ctypes.c_int32,
        ]
        _CG.CGEventCreateScrollWheelEvent.restype = ctypes.c_void_p
        _CG.CGEventPost.argtypes = [ctypes.c_uint32, ctypes.c_void_p]
        _CG.CFRelease.argtypes = [ctypes.c_void_p]
        _CG.CGEventSourceCreate.argtypes = [ctypes.c_int32]
        _CG.CGEventSourceCreate.restype = ctypes.c_void_p
        _CG.CGWarpMouseCursorPosition.argtypes = [CGPoint]
        _CG.CGWarpMouseCursorPosition.restype = ctypes.c_int32
        _CG.CGEventCreate.argtypes = [ctypes.c_void_p]
        _CG.CGEventCreate.restype = ctypes.c_void_p
        _CG.CGEventGetLocation.argtypes = [ctypes.c_void_p]
        _CG.CGEventGetLocation.restype = CGPoint

        _AS = ctypes.CDLL(
            "/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices"
        )
        _AS.AXIsProcessTrusted.restype = ctypes.c_bool
    except Exception:
        _CG = None
        _AS = None

# CoreGraphics constants
kCGHIDEventTap = 0
kCGSessionEventTap = 1
kCGEventSourceStatePrivate = -1
kCGEventLeftMouseDown = 1
kCGEventLeftMouseUp = 2
kCGEventRightMouseDown = 3
kCGEventRightMouseUp = 4
kCGEventMouseMoved = 5
kCGEventLeftMouseDragged = 6
kCGEventOtherMouseDown = 25
kCGEventOtherMouseUp = 26
kCGMouseButtonLeft = 0
kCGMouseButtonRight = 1
kCGMouseButtonCenter = 2
kCGMouseEventClickState = 1
kCGScrollEventUnitPixel = 0

MOD_FLAGS = {
    "shift": 1 << 17,
    "ctrl": 1 << 18,
    "control": 1 << 18,
    "option": 1 << 19,
    "alt": 1 << 19,
    "cmd": 1 << 20,
    "command": 1 << 20,
    "meta": 1 << 20,
    "super": 1 << 20,
    "fn": 1 << 23,
}

KEYCODES = {
    "a": 0, "s": 1, "d": 2, "f": 3, "h": 4, "g": 5, "z": 6, "x": 7, "c": 8, "v": 9,
    "b": 11, "q": 12, "w": 13, "e": 14, "r": 15, "y": 16, "t": 17,
    "1": 18, "2": 19, "3": 20, "4": 21, "6": 22, "5": 23, "=": 24, "9": 25, "7": 26,
    "-": 27, "8": 28, "0": 29, "]": 30, "o": 31, "u": 32, "[": 33, "i": 34, "p": 35,
    "return": 36, "enter": 36, "l": 37, "j": 38, "'": 39, "k": 40, ";": 41, "\\": 42,
    ",": 43, "/": 44, "n": 45, "m": 46, ".": 47, "tab": 48, "space": 49, " ": 49,
    "`": 50, "backspace": 51, "delete": 51, "escape": 53, "esc": 53,
    "f1": 122, "f2": 120, "f3": 99, "f4": 118, "f5": 96, "f6": 97,
    "f7": 98, "f8": 100, "f9": 101, "f10": 109, "f11": 103, "f12": 111,
    "home": 115, "pageup": 116, "page_up": 116, "forwarddelete": 117, "end": 119,
    "pagedown": 121, "page_down": 121,
    "left": 123, "arrowleft": 123, "right": 124, "arrowright": 124,
    "down": 125, "arrowdown": 125, "up": 126, "arrowup": 126,
}


def accessibility_trusted() -> bool:
    if _AS is None:
        return False
    try:
        return bool(_AS.AXIsProcessTrusted())
    except Exception:
        return False


def request_accessibility_prompt() -> bool:
    """Ask macOS TCC to prompt & open System Settings -> Privacy -> Accessibility."""
    if sys.platform != "darwin":
        return False
    try:
        # Open System Settings directly to Privacy & Security -> Accessibility
        subprocess.Popen(
            ["open", "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"]
        )
    except Exception:
        pass
    try:
        cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
        cf.CFDictionaryCreate.argtypes = [
            ctypes.c_void_p,
            ctypes.POINTER(ctypes.c_void_p),
            ctypes.POINTER(ctypes.c_void_p),
            ctypes.c_long,
            ctypes.c_void_p,
            ctypes.c_void_p,
        ]
        cf.CFDictionaryCreate.restype = ctypes.c_void_p
        cf.CFRelease.argtypes = [ctypes.c_void_p]
        k_prompt = ctypes.c_void_p.in_dll(_AS, "kAXTrustedCheckOptionPrompt")
        k_true = ctypes.c_void_p.in_dll(cf, "kCFBooleanTrue")
        keys = (ctypes.c_void_p * 1)(k_prompt.value)
        vals = (ctypes.c_void_p * 1)(k_true.value)
        opts = cf.CFDictionaryCreate(None, keys, vals, 1, None, None)
        _AS.AXIsProcessTrustedWithOptions.argtypes = [ctypes.c_void_p]
        _AS.AXIsProcessTrustedWithOptions.restype = ctypes.c_bool
        trusted = bool(_AS.AXIsProcessTrustedWithOptions(opts))
        if opts:
            cf.CFRelease(opts)
        return trusted
    except Exception:
        return accessibility_trusted()


def screen_size() -> tuple[float, float]:
    if _CG is None:
        return (1440.0, 900.0)
    bounds = _CG.CGDisplayBounds(_CG.CGMainDisplayID())
    return (float(bounds.size.width), float(bounds.size.height))


def map_point(x: float, y: float, vw: float, vh: float) -> CGPoint:
    sw, sh = screen_size()
    if vw > 0 and vh > 0:
        px = (float(x) / float(vw)) * sw
        py = (float(y) / float(vh)) * sh
    else:
        px, py = float(x), float(y)
    return CGPoint(max(0.0, min(sw - 1.0, px)), max(0.0, min(sh - 1.0, py)))


def post_mouse(ev_type: int, pt: CGPoint, button: int = kCGMouseButtonLeft, clicks: int = 0, flags: int = 0) -> None:
    ev = _CG.CGEventCreateMouseEvent(None, ev_type, pt, button)
    if clicks > 0:
        _CG.CGEventSetIntegerValueField(ev, kCGMouseEventClickState, clicks)
    if flags:
        _CG.CGEventSetFlags(ev, flags)
    _CG.CGEventPost(kCGHIDEventTap, ev)
    _CG.CFRelease(ev)


def mod_mask(modifiers: list[str] | None) -> int:
    mask = 0
    for m in modifiers or []:
        mask |= MOD_FLAGS.get(str(m).lower(), 0)
    return mask


MOD_KEYCODES = {
    MOD_FLAGS["cmd"]: 55,
    MOD_FLAGS["shift"]: 56,
    MOD_FLAGS["option"]: 58,
    MOD_FLAGS["ctrl"]: 59,
}


def press_keycode(code: int, flags: int = 0) -> None:
    src = _CG.CGEventSourceCreate(kCGEventSourceStatePrivate)
    try:
        active_mod_keys = [vk for bit, vk in MOD_KEYCODES.items() if (flags & bit)]
        cur_flags = 0
        for bit, vk in MOD_KEYCODES.items():
            if flags & bit:
                cur_flags |= bit
                mev = _CG.CGEventCreateKeyboardEvent(src, vk, True)
                _CG.CGEventSetFlags(mev, cur_flags)
                _CG.CGEventPost(kCGSessionEventTap, mev)
                _CG.CFRelease(mev)
                time.sleep(0.008)

        for down in (True, False):
            ev = _CG.CGEventCreateKeyboardEvent(src, code, down)
            _CG.CGEventSetFlags(ev, flags)
            _CG.CGEventPost(kCGSessionEventTap, ev)
            _CG.CFRelease(ev)
            time.sleep(0.012)

        for vk in reversed(active_mod_keys):
            mev = _CG.CGEventCreateKeyboardEvent(src, vk, False)
            _CG.CGEventSetFlags(mev, 0)
            _CG.CGEventPost(kCGSessionEventTap, mev)
            _CG.CFRelease(mev)
            time.sleep(0.006)
    finally:
        if src:
            _CG.CFRelease(src)


def type_unicode(text: str) -> None:
    src = _CG.CGEventSourceCreate(kCGEventSourceStatePrivate)
    try:
        for ch in text:
            if ch == "\n" or ch == "\r":
                press_keycode(KEYCODES["return"], 0)
                continue
            if ch == "\t":
                press_keycode(KEYCODES["tab"], 0)
                continue
            utf16 = ch.encode("utf-16-le")
            units = [int.from_bytes(utf16[i : i + 2], "little") for i in range(0, len(utf16), 2)]
            arr = (ctypes.c_uint16 * len(units))(*units)
            for down in (True, False):
                ev = _CG.CGEventCreateKeyboardEvent(src, 0, down)
                # Explicitly clear all modifier flags so hardware/previous Cmd state never leaks,
                # and post to kCGSessionEventTap so macOS preserves Unicode string without HID keycode-0 remap!
                _CG.CGEventSetFlags(ev, 0)
                _CG.CGEventKeyboardSetUnicodeString(ev, len(units), arr)
                _CG.CGEventPost(kCGSessionEventTap, ev)
                _CG.CFRelease(ev)
            time.sleep(0.012)
    finally:
        if src:
            _CG.CFRelease(src)


def to_num(val, default: float = 0.0) -> float:
    if val is None:
        return default
    if isinstance(val, (int, float)):
        return float(val)
    if isinstance(val, str):
        try:
            return float(val.strip())
        except ValueError:
            return default
    if isinstance(val, dict):
        for k in ("value", "absolute", "px", "pixels", "x", "y", "ms", "seconds", "amount"):
            if k in val and val[k] is not None:
                return to_num(val[k], default)
    return default


def parse_point_item(item) -> tuple[float, float] | None:
    if isinstance(item, (list, tuple)) and len(item) >= 2:
        return to_num(item[0]), to_num(item[1])
    if isinstance(item, dict):
        if "x" in item and "y" in item:
            return to_num(item["x"]), to_num(item["y"])
        if "point" in item:
            return parse_point_item(item["point"])
    if isinstance(item, str) and "," in item:
        parts = item.split(",", 1)
        return to_num(parts[0]), to_num(parts[1])
    return None


_HELD_MODIFIERS: set[str] = set()


def current_cursor_point() -> CGPoint:
    if _CG is not None:
        ev = _CG.CGEventCreate(None)
        if ev:
            pt = _CG.CGEventGetLocation(ev)
            _CG.CFRelease(ev)
            return pt
    return CGPoint(0.0, 0.0)


def extract_xy(cmd: dict) -> tuple[float, float] | None:
    if "x" in cmd and "y" in cmd and cmd["x"] is not None and cmd["y"] is not None:
        return to_num(cmd["x"]), to_num(cmd["y"])
    for key in ("position", "point", "pos", "coord", "coordinates", "target", "location"):
        if key in cmd and cmd[key] is not None:
            parsed = parse_point_item(cmd[key])
            if parsed is not None:
                return parsed
    pts = cmd.get("points") or cmd.get("path")
    if isinstance(pts, list) and pts:
        parsed = parse_point_item(pts[-1])
        if parsed is not None:
            return parsed
    return None


def resolve_move_point(cmd: dict, vw: float, vh: float) -> CGPoint:
    cur = current_cursor_point()
    sw, sh = screen_size()
    xv = cmd.get("x")
    yv = cmd.get("y")
    if isinstance(xv, dict) and "relative" in xv or isinstance(yv, dict) and "relative" in yv:
        dx = to_num(xv.get("relative") if isinstance(xv, dict) else xv, 0.0)
        dy = to_num(yv.get("relative") if isinstance(yv, dict) else yv, 0.0)
        if vw > 0 and vh > 0:
            dx = dx / vw * sw
            dy = dy / vh * sh
        return CGPoint(max(0.0, min(sw - 1.0, cur.x + dx)), max(0.0, min(sh - 1.0, cur.y + dy)))
    xy = extract_xy(cmd)
    if xy is not None:
        return map_point(xy[0], xy[1], vw, vh)
    return cur


def execute_macos_command(cmd: dict, vw: float, vh: float) -> tuple[bool, str]:
    ctype = str(cmd.get("type") or "")
    if ctype in ("computer.sleep", "computer.wait"):
        sec = cmd.get("seconds")
        ms = cmd.get("ms")
        dur = to_num(sec) if sec is not None else (to_num(ms) / 1000.0 if ms is not None else 0.1)
        time.sleep(max(0.0, min(dur, 5.0)))
        return True, f"waited {dur:.2f}s"

    if ctype in ("computer.ink", "computer.annotations.clear", "computer.hangup", "computer.stop"):
        if ctype in ("computer.hangup", "computer.stop"):
            _HELD_MODIFIERS.clear()
        return True, f"ack {ctype}"

    if ctype == "computer.hold":
        k = str(cmd.get("key") or cmd.get("character") or "").lower()
        if k in MOD_FLAGS:
            _HELD_MODIFIERS.add(k)
            return True, f"hold modifier {k} (held={sorted(_HELD_MODIFIERS)})"
        code = KEYCODES.get(k)
        if code is not None and _CG is not None:
            ev = _CG.CGEventCreateKeyboardEvent(None, code, True)
            flags = mod_mask(list(_HELD_MODIFIERS))
            if flags:
                _CG.CGEventSetFlags(ev, flags)
            _CG.CGEventPost(kCGHIDEventTap, ev)
            _CG.CFRelease(ev)
            return True, f"hold key {k}"
        return True, f"hold {k}"

    if ctype == "computer.release":
        k = str(cmd.get("key") or cmd.get("character") or "").lower()
        if not k:
            _HELD_MODIFIERS.clear()
            return True, "release all"
        if k in MOD_FLAGS:
            _HELD_MODIFIERS.discard(k)
            return True, f"release modifier {k} (held={sorted(_HELD_MODIFIERS)})"
        code = KEYCODES.get(k)
        if code is not None and _CG is not None:
            ev = _CG.CGEventCreateKeyboardEvent(None, code, False)
            _CG.CGEventPost(kCGHIDEventTap, ev)
            _CG.CFRelease(ev)
        return True, f"release {k}"

    if _CG is None:
        return False, "CoreGraphics unavailable"

    if ctype == "computer.move":
        pt = resolve_move_point(cmd, vw, vh)
        _CG.CGWarpMouseCursorPosition(pt)
        post_mouse(kCGEventMouseMoved, pt, kCGMouseButtonLeft, 0, mod_mask(list(_HELD_MODIFIERS)))
        return True, f"move ({pt.x:.0f},{pt.y:.0f})"

    if ctype == "computer.click":
        xy = extract_xy(cmd)
        pt = map_point(xy[0], xy[1], vw, vh) if xy is not None else current_cursor_point()
        btn_name = str(cmd.get("button") or "left").lower()
        clicks = int(cmd.get("clicks") or cmd.get("click_count") or 1)
        flags = mod_mask(list(_HELD_MODIFIERS) + list(cmd.get("modifiers") or []))
        if btn_name == "right":
            down_ev, up_ev, btn = kCGEventRightMouseDown, kCGEventRightMouseUp, kCGMouseButtonRight
        elif btn_name == "middle":
            down_ev, up_ev, btn = kCGEventOtherMouseDown, kCGEventOtherMouseUp, kCGMouseButtonCenter
        else:
            down_ev, up_ev, btn = kCGEventLeftMouseDown, kCGEventLeftMouseUp, kCGMouseButtonLeft
        if xy is not None:
            _CG.CGWarpMouseCursorPosition(pt)
            post_mouse(kCGEventMouseMoved, pt, btn, 0, flags)
            time.sleep(0.015)
        for i in range(1, max(1, clicks) + 1):
            post_mouse(down_ev, pt, btn, i, flags)
            time.sleep(0.02)
            post_mouse(up_ev, pt, btn, i, flags)
            time.sleep(0.02)
        return True, f"click {btn_name}x{clicks} ({pt.x:.0f},{pt.y:.0f})"

    if ctype == "computer.drag":
        path = cmd.get("path") or cmd.get("points") or []
        parsed_pts = [p for p in (parse_point_item(item) for item in path) if p is not None]
        if len(parsed_pts) >= 2:
            p0 = map_point(parsed_pts[0][0], parsed_pts[0][1], vw, vh)
            _CG.CGWarpMouseCursorPosition(p0)
            post_mouse(kCGEventLeftMouseDown, p0, kCGMouseButtonLeft, 1)
            time.sleep(0.02)
            pt = p0
            for px, py in parsed_pts[1:]:
                pt = map_point(px, py, vw, vh)
                post_mouse(kCGEventLeftMouseDragged, pt, kCGMouseButtonLeft, 1)
                time.sleep(0.015)
            post_mouse(kCGEventLeftMouseUp, pt, kCGMouseButtonLeft, 1)
            return True, f"drag {len(parsed_pts)} pts"
        sx, sy = to_num(cmd.get("start_x", cmd.get("x"))), to_num(cmd.get("start_y", cmd.get("y")))
        ex, ey = to_num(cmd.get("end_x"), sx), to_num(cmd.get("end_y"), sy)
        p0, p1 = map_point(sx, sy, vw, vh), map_point(ex, ey, vw, vh)
        _CG.CGWarpMouseCursorPosition(p0)
        post_mouse(kCGEventLeftMouseDown, p0, kCGMouseButtonLeft, 1)
        time.sleep(0.03)
        post_mouse(kCGEventLeftMouseDragged, p1, kCGMouseButtonLeft, 1)
        time.sleep(0.03)
        post_mouse(kCGEventLeftMouseUp, p1, kCGMouseButtonLeft, 1)
        return True, f"drag ({p0.x:.0f},{p0.y:.0f})->({p1.x:.0f},{p1.y:.0f})"

    if ctype == "computer.scroll":
        if ("x" in cmd and "y" in cmd) or "point" in cmd or "position" in cmd:
            x, y = extract_xy(cmd)
            pt = map_point(x, y, vw, vh)
            _CG.CGWarpMouseCursorPosition(pt)
            post_mouse(kCGEventMouseMoved, pt)
        dx = int(round(to_num(cmd.get("delta_x", cmd.get("dx", 0)))))
        dy = int(round(to_num(cmd.get("delta_y", cmd.get("dy", 0)))))
        ev = _CG.CGEventCreateScrollWheelEvent(None, kCGScrollEventUnitPixel, 2, dy, dx)
        _CG.CGEventPost(kCGHIDEventTap, ev)
        _CG.CFRelease(ev)
        return True, f"scroll ({dx},{dy})"

    if ctype == "computer.text":
        text = str(cmd.get("text") or "")
        type_unicode(text)
        return True, f"type {len(text)} chars"

    if ctype in ("computer.press", "computer.hotkey", "computer.key"):
        key = str(cmd.get("name") or cmd.get("key") or cmd.get("character") or cmd.get("hotkey") or "").lower()
        mods = list(_HELD_MODIFIERS) + list(cmd.get("modifiers") or [])
        if key == "spotlight":
            # Launch Spotlight.app directly so Cmd+Space IME conflicts never block Spotlight!
            subprocess.Popen(["open", "-a", "Spotlight"])
            time.sleep(0.18)
            return True, "spotlight (open -a Spotlight)"
        if key == "show_desktop":
            press_keycode(KEYCODES["f11"])
            return True, "show_desktop"
        if key == "space_left":
            press_keycode(KEYCODES["left"], MOD_FLAGS["ctrl"])
            return True, "space_left"
        if key == "space_right":
            press_keycode(KEYCODES["right"], MOD_FLAGS["ctrl"])
            return True, "space_right"
        code = KEYCODES.get(key)
        if code is not None:
            press_keycode(code, mod_mask(mods))
            return True, f"press {mods}+{key}"
        if len(key) == 1:
            type_unicode(key)
            return True, f"press char {key}"
        return False, f"unknown key {key}"

    if ctype == "computer.launch":
        app = str(cmd.get("app") or cmd.get("name") or "").strip()
        if app:
            subprocess.Popen(["open", "-a", app])
            return True, f"launch {app}"
        return False, "missing app name"

    return True, f"ignored {ctype}"


def load_codex_auth() -> tuple[str, str]:
    with open(AUTH_PATH, "r", encoding="utf-8") as f:
        data = json.load(f)
    tokens = data.get("tokens") or {}
    access = (tokens.get("access_token") or "").strip()
    account_id = (tokens.get("account_id") or "").strip()
    if not access:
        raise RuntimeError(f"No access_token found in {AUTH_PATH}")
    return access, account_id


INDEX_HTML = r"""<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Skydive 本地原生体验台 (vm2api Proxy)</title>
  <style>
    :root { color-scheme: dark; --bg:#0d1117; --card:#161b22; --border:#30363d; --fg:#e6edf3; --muted:#8b949e; --accent:#2f81f7; --ok:#3fb950; --err:#f85149; }
    * { box-sizing: border-box; }
    body { margin: 0; font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", sans-serif; background: var(--bg); color: var(--fg); padding: 20px; }
    .wrap { max-width: 960px; margin: 0 auto; display: grid; gap: 14px; }
    .card { background: var(--card); border: 1px solid var(--border); border-radius: 12px; padding: 16px; }
    h1 { margin: 0 0 6px; font-size: 20px; display: flex; align-items: center; gap: 10px; }
    .pill { font-size: 12px; padding: 2px 8px; border-radius: 999px; border: 1px solid var(--border); color: var(--muted); }
    .pill.ok { color: var(--ok); border-color: var(--ok); }
    .pill.err { color: var(--err); border-color: var(--err); }
    .row { display: flex; gap: 10px; flex-wrap: wrap; align-items: center; margin-top: 10px; }
    label { font-size: 12px; color: var(--muted); display: flex; flex-direction: column; gap: 4px; flex: 1; min-width: 180px; }
    input, select { background: #0d1117; border: 1px solid var(--border); color: var(--fg); border-radius: 8px; padding: 8px 10px; font-size: 13px; }
    button { background: var(--accent); color: #fff; border: 0; border-radius: 8px; padding: 9px 14px; font-size: 13px; font-weight: 600; cursor: pointer; }
    button.danger { background: var(--err); }
    button.secondary { background: #21262d; border: 1px solid var(--border); }
    button:disabled { opacity: 0.45; cursor: not-allowed; }
    .log { background: #090c10; border: 1px solid var(--border); border-radius: 8px; padding: 10px; height: 280px; overflow-y: auto; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px; line-height: 1.5; white-space: pre-wrap; }
    video { width: 100%; max-height: 240px; background: #000; border-radius: 8px; border: 1px solid var(--border); }
    .hint { font-size: 12px; color: var(--muted); line-height: 1.5; }
  </style>
</head>
<body>
<div class="wrap">
  <div class="card">
    <h1>
      OpenAI Skydive 本地原生体验台
      <span id="statusPill" class="pill">未连接</span>
      <span id="axPill" class="pill">检查辅助功能权限中…</span>
    </h1>
    <div class="hint">
      原生 WebRTC 实时流（浏览器录屏 H.264 + 麦克风 Opus + DataChannel <code>dcid=0</code>），经本地代理 <code>/realtime/sd</code> 鉴权转发到 OpenAI，收到 <code>computer.commands</code> 后通过本机 macOS CoreGraphics 实时操作键鼠。
    </div>
    <div class="row">
      <label>代理地址 (Signaling Endpoint)
        <input id="endpoint" value="/realtime/sd" />
      </label>
      <label>API Key (Bearer)
        <input id="apiKey" type="password" placeholder="终端启动时打印的 key" />
      </label>
      <label style="max-width:140px;">推理档位
        <select id="effort">
          <option value="low" selected>low (最快)</option>
          <option value="medium">medium</option>
          <option value="high">high</option>
        </select>
      </label>
    </div>
    <div class="row">
      <label style="flex:0 0 auto; flex-direction:row; align-items:center; gap:6px; color:var(--fg);">
        <input type="checkbox" id="enableMic" checked /> 开启麦克风语音
      </label>
      <label style="flex:0 0 auto; flex-direction:row; align-items:center; gap:6px; color:var(--fg);">
        <input type="checkbox" id="enableControl" checked /> 允许接管本机键鼠 (macOS)
      </label>
      <button id="btnConnect">连接并共享屏幕</button>
      <button id="btnStop" class="danger" disabled>断开 / 急停</button>
      <button id="btnAx" class="secondary">打开辅助功能授权</button>
      <button id="btnTestMouse" class="secondary">测试鼠标移动</button>
    </div>
  </div>

  <div class="card">
    <div class="row" style="margin-top:0;">
      <input id="promptInput" style="flex:1;" placeholder="连接后可直接说话，或在这里输入指令（例如：看看我屏幕现在打开了什么，帮我打开计算器）" />
      <button id="btnSend" class="secondary" disabled>发送文字指令</button>
    </div>
    <div class="row">
      <video id="preview" autoplay muted playsinline></video>
      <audio id="remoteAudio" autoplay></audio>
    </div>
  </div>

  <div class="card">
    <div style="display:flex; justify-content:space-between; align-items:center; margin-bottom:8px;">
      <strong style="font-size:13px;">实时协议日志 (WebRTC / DataChannel / computer.commands)</strong>
      <button id="btnClear" class="secondary" style="padding:4px 10px; font-size:12px;">清空</button>
    </div>
    <div id="log" class="log"></div>
  </div>
</div>

<script>
const $ = id => document.getElementById(id);
let pc = null, dc = null, displayStream = null, micStream = null, startTime = 0;
const seenCommands = new Set();

function log(msg) {
  const ts = new Date().toLocaleTimeString();
  $("log").textContent += `[${ts}] ${msg}\n`;
  $("log").scrollTop = $("log").scrollHeight;
}
function setStatus(text, cls = "") {
  $("statusPill").textContent = text;
  $("statusPill").className = "pill " + cls;
}
function evtId() {
  return "evt_" + crypto.randomUUID().replace(/-/g, "");
}

async function checkHealth() {
  try {
    const r = await fetch("/health").then(r => r.json());
    if (r.accessibility_trusted) {
      $("axPill").textContent = "辅助功能权限: 已授权 ✓";
      $("axPill").className = "pill ok";
    } else {
      $("axPill").textContent = "辅助功能权限: 未授权（仅可看屏对话，键鼠需在系统设置→隐私与安全性→辅助功能中勾选终端）";
      $("axPill").className = "pill err";
    }
  } catch (e) {
    $("axPill").textContent = "本地服务未就绪";
  }
}
checkHealth();

async function waitIceGathering(peer, timeoutMs = 3000) {
  if (peer.iceGatheringState === "complete") return;
  await new Promise(resolve => {
    const t = setTimeout(resolve, timeoutMs);
    peer.addEventListener("icegatheringstatechange", () => {
      if (peer.iceGatheringState === "complete") { clearTimeout(t); resolve(); }
    });
  });
}

async function disconnect() {
  try { dc && dc.close(); } catch {}
  try { pc && pc.close(); } catch {}
  if (displayStream) displayStream.getTracks().forEach(t => t.stop());
  if (micStream) micStream.getTracks().forEach(t => t.stop());
  pc = dc = displayStream = micStream = null;
  seenCommands.clear();
  $("preview").srcObject = null;
  $("btnConnect").disabled = false;
  $("btnStop").disabled = true;
  $("btnSend").disabled = true;
  setStatus("已断开");
  log("会话已断开");
}

async function handleCommands(ev) {
  const updates = Array.isArray(ev.updates) ? ev.updates : [];
  const ready = updates.filter(u => u && u.op === "ready" && u.command_id && !seenCommands.has(u.command_id));
  if (!ready.length) return;

  const videoTrack = displayStream && displayStream.getVideoTracks()[0];
  const settings = videoTrack ? videoTrack.getSettings() : {};
  const vw = settings.width || $("preview").videoWidth || 1440;
  const vh = settings.height || $("preview").videoHeight || 900;

  const results = [];
  for (const u of ready) {
    seenCommands.add(u.command_id);
    const cmd = u.command || {};
    log(`← 指令 ${u.command_id}: ${JSON.stringify(cmd)}`);

    let ok = true;
    if (cmd.type === "computer.hangup" || cmd.type === "computer.stop") {
      results.push({ command_id: u.command_id, status: "succeeded", timestamp: Math.round((performance.now() - startTime) * 1000) });
      sendAck(results);
      log("收到模型挂断指令，断开连接");
      setTimeout(disconnect, 200);
      return;
    }

    if ($("enableControl").checked) {
      try {
        const resp = await fetch("/local/exec", {
          method: "POST",
          headers: { "Content-Type": "application/json", "Authorization": "Bearer " + $("apiKey").value.trim() },
          body: JSON.stringify({ command: cmd, video_width: vw, video_height: vh })
        }).then(r => r.json());
        ok = !!resp.ok;
        log(`  执行结果: ${ok ? "OK" : "FAIL"} (${resp.detail || ""})`);
      } catch (e) {
        ok = false;
        log(`  执行异常: ${e}`);
      }
    } else {
      log("  (已关闭键鼠接管，跳过执行)");
    }

    const item = { command_id: u.command_id, status: ok ? "succeeded" : "failed", timestamp: Math.round((performance.now() - startTime) * 1000) };
    if (!ok) item.code = "execution_failed";
    results.push(item);
  }
  sendAck(results);
}

function sendAck(results) {
  if (!dc || dc.readyState !== "open") return;
  dc.send(JSON.stringify({
    event_id: evtId(),
    type: "computer.command.results",
    results,
    held_modifiers: []
  }));
}

function sendTextPrompt(text) {
  if (!dc || dc.readyState !== "open") return;
  const msg = {
    event_id: evtId(),
    type: "input.text.append",
    text,
    source: "typed",
    submission_id: crypto.randomUUID()
  };
  dc.send(JSON.stringify(msg));
  log(`→ 发送文字: ${text}`);
}

$("btnConnect").onclick = async () => {
  $("btnConnect").disabled = true;
  setStatus("请求屏幕权限…");
  try {
    displayStream = await navigator.mediaDevices.getDisplayMedia({
      video: { frameRate: { ideal: 10, max: 15 }, width: { max: 1920 }, height: { max: 1080 } },
      audio: false
    });
    $("preview").srcObject = displayStream;
    displayStream.getVideoTracks()[0].onended = () => disconnect();

    if ($("enableMic").checked) {
      try {
        micStream = await navigator.mediaDevices.getUserMedia({ audio: true });
      } catch (e) {
        log("麦克风未授权，将仅使用屏幕+文字模式: " + e.message);
      }
    }

    pc = new RTCPeerConnection({ iceServers: [] });
    pc.ontrack = (e) => {
      if (e.track.kind === "audio") {
        $("remoteAudio").srcObject = e.streams[0] || new MediaStream([e.track]);
        log("已接通 OpenAI 远端语音轨");
      }
    };
    pc.oniceconnectionstatechange = () => {
      log("ICE 状态: " + pc.iceConnectionState);
      if (pc.iceConnectionState === "connected" || pc.iceConnectionState === "completed") {
        setStatus("WebRTC 已连通", "ok");
      } else if (pc.iceConnectionState === "failed" || pc.iceConnectionState === "disconnected") {
        setStatus("ICE " + pc.iceConnectionState, "err");
      }
    };

    if (micStream) {
      micStream.getAudioTracks().forEach(t => pc.addTrack(t, micStream));
    } else {
      pc.addTransceiver("audio", { direction: "recvonly" });
    }
    displayStream.getVideoTracks().forEach(t => pc.addTrack(t, displayStream));

    dc = pc.createDataChannel("oai-events", { negotiated: true, id: 0, ordered: true });
    dc.onopen = () => {
      startTime = performance.now();
      $("btnSend").disabled = false;
      log("DataChannel (dcid=0) 已打开，等待 session.created…");
    };
    dc.onclose = () => log("DataChannel 已关闭");
    dc.onmessage = (e) => {
      let ev;
      try { ev = JSON.parse(e.data); } catch { return; }
      if (ev.type === "session.created") {
        setStatus("Skydive 运行中", "ok");
        log("✓ session.created! 现在可以直接说话或发文字指令。");
      } else if (ev.type === "computer.commands") {
        handleCommands(ev);
      } else if (ev.type === "error") {
        log("✗ 上游错误: " + JSON.stringify(ev));
        setStatus("上游报错", "err");
      } else if (ev.type && !ev.type.endsWith(".delta")) {
        log("← 事件: " + ev.type + (ev.text ? " " + ev.text : ""));
      }
    };

    const offer = await pc.createOffer();
    await pc.setLocalDescription(offer);
    setStatus("收集 ICE 候选中…");
    await waitIceGathering(pc, 3000);

    const vSettings = displayStream.getVideoTracks()[0].getSettings();
    const payload = {
      session: {
        type: "skydive",
        computer: {
          platform: "macos",
          command_extensions: ["hangup"],
          drawing: { supported: ["ink", "annotations.clear"] },
          reasoning_effort: $("effort").value,
          timing: { sleep_mode: "relative", client_monotonic: true, client_action_freshness: true }
        },
        context: `You are controlling a macOS desktop (${vSettings.width || 1440}x${vSettings.height || 900}). Respond in Chinese when the user speaks Chinese.`
      },
      transport: { type: "webrtc", dcid: 0, sdp: pc.localDescription.sdp }
    };

    setStatus("交换 SDP 信令中…");
    log("→ POST " + $("endpoint").value);
    const resp = await fetch($("endpoint").value, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        "Authorization": "Bearer " + $("apiKey").value.trim()
      },
      body: JSON.stringify(payload)
    });
    const text = await resp.text();
    if (!resp.ok) {
      throw new Error(`HTTP ${resp.status}: ${text.slice(0, 300)}`);
    }
    const data = JSON.parse(text);
    const answerSdp = data && data.transport && data.transport.sdp;
    if (!answerSdp) throw new Error("响应缺少 transport.sdp");
    log(`← 收到 HTTP ${resp.status} SDP Answer (${answerSdp.length} bytes)`);
    await pc.setRemoteDescription({ type: "answer", sdp: answerSdp });
    $("btnStop").disabled = false;
  } catch (e) {
    log("✗ 连接失败: " + e.message);
    setStatus("连接失败", "err");
    await disconnect();
  }
};

$("btnStop").onclick = disconnect;
$("btnClear").onclick = () => { $("log").textContent = ""; };
$("btnAx").onclick = async () => {
  const r = await fetch("/local/request-ax", {
    method: "POST",
    headers: { "Authorization": "Bearer " + $("apiKey").value.trim() }
  }).then(r => r.json());
  log("已触发 macOS 辅助功能设置，请勾选 Antigravity（或你启动脚本的终端），完成后点测试鼠标。当前授权=" + r.accessibility_trusted);
  setTimeout(checkHealth, 1500);
};
$("btnTestMouse").onclick = async () => {
  await checkHealth();
  const r = await fetch("/local/test-mouse", {
    method: "POST",
    headers: { "Authorization": "Bearer " + $("apiKey").value.trim() }
  }).then(r => r.json());
  log("鼠标测试: " + JSON.stringify(r));
};
$("btnSend").onclick = () => {
  const t = $("promptInput").value.trim();
  if (!t) return;
  sendTextPrompt(t);
  $("promptInput").value = "";
};
$("promptInput").addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !$("btnSend").disabled) $("btnSend").click();
});
</script>
</body>
</html>
"""


class SkydiveProxyHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt: str, *args) -> None:
        sys.stderr.write(f"[skydive-proxy] {self.address_string()} - {fmt % args}\n")

    def _send_bytes(self, status: int, content_type: str, raw: bytes) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def _send_json(self, status: int, body: bytes | dict) -> None:
        raw = body if isinstance(body, (bytes, bytearray)) else json.dumps(body).encode("utf-8")
        self._send_bytes(status, "application/json", raw)

    def _check_source(self) -> bool:
        """Reject DNS rebinding (foreign Host) and cross-site requests (foreign Origin)."""
        port = self.server.server_address[1]
        allowed = {f"{name}:{port}" for name in LOOPBACK_HOSTS}
        host = (self.headers.get("Host") or "").strip().lower()
        origin = self.headers.get("Origin")
        if host in allowed and (origin is None or origin.lower() in {f"http://{h}" for h in allowed}):
            return True
        # The request body stays unread, so this connection cannot be reused.
        self.close_connection = True
        self._send_json(403, {"error": {"code": "forbidden_origin", "message": "Forbidden host or origin"}})
        return False

    def do_OPTIONS(self) -> None:
        self.close_connection = True
        self._send_json(403, {"error": {"code": "forbidden_origin", "message": "Cross-origin requests are not allowed"}})

    def do_GET(self) -> None:
        if not self._check_source():
            return
        path = self.path.split("?", 1)[0]
        if path == "/" or path == "/index.html":
            html = INDEX_HTML.encode("utf-8")
            self._send_bytes(200, "text/html; charset=utf-8", html)
            return
        if path == "/v1/skydive/ice-servers":
            self._send_json(200, {"ice_servers": [], "ttl_seconds": 60, "heartbeat_interval_sec": 15})
            return
        if path == "/health":
            w, h = screen_size()
            self._send_json(
                200,
                {
                    "ok": True,
                    "service": "skydive-local-proxy",
                    "platform": sys.platform,
                    "screen": {"width": w, "height": h},
                    "accessibility_trusted": accessibility_trusted(),
                },
            )
            return
        self._send_json(404, {"error": {"code": "not_found", "message": "Not found"}})

    def _check_auth(self) -> bool:
        for hdr_name in ("Authorization", "X-OpenAI-Authorization", "x-api-key"):
            raw = (self.headers.get(hdr_name) or "").strip()
            if not raw:
                continue
            token = raw[7:].strip() if raw.lower().startswith("bearer ") else raw
            if API_KEY and secrets.compare_digest(token.encode(), API_KEY.encode()):
                return True
        sys.stderr.write(
            f"[skydive-auth] REJECTED path={self.path} hdr_keys={list(self.headers.keys())}\n"
        )
        # The request body stays unread, so this connection cannot be reused.
        self.close_connection = True
        self._send_json(
            401,
            {"error": {"code": "invalid_api_key", "message": "Invalid API key"}},
        )
        return False

    def do_POST(self) -> None:
        if not self._check_source():
            return
        path = self.path.split("?", 1)[0]

        if path.startswith("/v1/skydive/sessions/") and (path.endswith("/heartbeat") or path.endswith("/hangup")):
            if not self._check_auth():
                return
            self._send_json(200, {"ok": True, "status": "ended" if path.endswith("/hangup") else "active", "ice_servers": []})
            return

        if path == "/local/request-ax":
            if not self._check_auth():
                return
            trusted = request_accessibility_prompt()
            self._send_json(200, {"ok": True, "accessibility_trusted": trusted})
            return

        if path == "/local/test-mouse":
            if not self._check_auth():
                return
            trusted = accessibility_trusted()
            if not trusted:
                self._send_json(
                    200,
                    {
                        "ok": False,
                        "accessibility_trusted": False,
                        "detail": "未获得辅助功能权限，请在系统设置→隐私与安全性→辅助功能中勾选 Antigravity",
                    },
                )
                return
            sw, sh = screen_size()
            cx, cy = sw / 2.0, sh / 2.0
            for dx, dy in [(0, 0), (80, 0), (80, 80), (0, 80), (0, 0)]:
                post_mouse(kCGEventMouseMoved, CGPoint(cx + dx, cy + dy))
                time.sleep(0.06)
            self._send_json(200, {"ok": True, "accessibility_trusted": True, "detail": f"鼠标已在屏幕中心 ({cx:.0f},{cy:.0f}) 画了一个小方框"})
            return

        if path == "/local/exec":
            if not self._check_auth():
                return
            cmd = None
            try:
                length = int(self.headers.get("Content-Length") or "0")
                data = json.loads(self.rfile.read(length))
                cmd = data.get("command") or {}
                ok, detail = execute_macos_command(
                    cmd,
                    to_num(data.get("video_width")),
                    to_num(data.get("video_height")),
                )
                sys.stderr.write(f"[skydive-exec] cmd={json.dumps(cmd, ensure_ascii=False)} -> ok={ok} ({detail})\n")
                self._send_json(200, {"ok": ok, "detail": detail, "held_modifiers": sorted(_HELD_MODIFIERS)})
            except Exception as e:
                sys.stderr.write(f"[skydive-exec] ERROR cmd={json.dumps(cmd, ensure_ascii=False)} err={e!r}\n")
                self._send_json(500, {"ok": False, "detail": str(e)})
            return

        if path not in ALLOWED_PATHS:
            self._send_json(404, {"error": {"code": "not_found", "message": f"Unknown path {path}"}})
            return

        if not self._check_auth():
            return

        try:
            length = int(self.headers.get("Content-Length") or "0")
        except ValueError:
            self._send_json(400, {"error": {"code": "invalid_request_error", "message": "Invalid Content-Length"}})
            return
        if length <= 0 or length > MAX_BODY:
            self._send_json(400, {"error": {"code": "invalid_request_error", "message": "Invalid body size"}})
            return

        raw = self.rfile.read(length)
        try:
            payload = json.loads(raw)
        except Exception:
            self._send_json(400, {"error": {"code": "invalid_request_error", "message": "Body must be JSON"}})
            return

        if not isinstance(payload, dict):
            self._send_json(400, {"error": {"code": "invalid_request_error", "message": "Body must be JSON object"}})
            return
        sdp = ((payload.get("transport") or {}).get("sdp") or "").strip()
        if not sdp:
            self._send_json(400, {"error": {"code": "invalid_request_error", "message": "Missing transport.sdp"}})
            return
        session = payload.get("session")
        if not isinstance(session, dict):
            self._send_json(400, {"error": {"code": "invalid_request_error", "message": "Missing session object"}})
            return
        session.setdefault("type", "skydive")
        if session.get("type") != "skydive":
            self._send_json(400, {"error": {"code": "invalid_request_error", "message": "session.type must be skydive"}})
            return

        try:
            access, account_id = load_codex_auth()
        except Exception as e:
            self._send_json(503, {"error": {"code": "auth_unavailable", "message": str(e)}})
            return

        headers = {
            "Authorization": f"Bearer {access}",
            "Content-Type": "application/json",
            "Accept": "application/json",
            "User-Agent": USER_AGENT,
        }
        if account_id:
            headers["chatgpt-account-id"] = account_id
        # Forward X-Skydive-Preview if official Skydive.app sends it (never forward stale oai-client-version)
        if self.headers.get("X-Skydive-Preview"):
            headers["X-Skydive-Preview"] = self.headers.get("X-Skydive-Preview").strip()
        sys.stderr.write(
            f"[skydive-signal] path={path} in_hdrs={[k for k in self.headers.keys() if 'auth' not in k.lower()]} session_keys={list(session.keys())}\n"
        )

        req = urllib.request.Request(
            UPSTREAM_URL,
            data=json.dumps(payload).encode("utf-8"),
            method="POST",
            headers=headers,
        )
        try:
            with urllib.request.urlopen(req, timeout=25) as resp:
                resp_body = resp.read()
                self._send_json(resp.status, resp_body)
        except urllib.error.HTTPError as e:
            err_body = e.read()
            self._send_json(e.code, err_body or {"error": {"code": "upstream_error", "message": str(e)}})
        except Exception as e:
            self._send_json(502, {"error": {"code": "upstream_transport_error", "message": str(e)}})


def main() -> None:
    global API_KEY
    if HOST not in LOOPBACK_HOSTS:
        sys.exit(f"SKYDIVE_PROXY_HOST must be one of {', '.join(LOOPBACK_HOSTS)}; refusing {HOST!r}")
    if not API_KEY:
        API_KEY = secrets.token_urlsafe(32)
        print(f"Generated API key for this run: {API_KEY}", flush=True)
    server = ThreadingHTTPServer((HOST, PORT), SkydiveProxyHandler)
    print(f"Skydive local proxy + UI listening on http://{HOST}:{PORT}/ -> {UPSTREAM_URL}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()

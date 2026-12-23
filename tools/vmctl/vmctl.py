"""Drive a GH.OS.T test VM started by tools/run.ps1 (QEMU monitor on 4444, QMP on 4445).

    python tools/vmctl/vmctl.py shot out.png [scale] [x,y,w,h]   screenshot (PNG, optional crop)
    python tools/vmctl/vmctl.py type "text"                     type text (PS/2 or USB keyboard)
    python tools/vmctl/vmctl.py keys ret meta_l-s ...           press keys (QEMU key names)
    python tools/vmctl/vmctl.py click X Y [right|double]        absolute pointer click (screen pixels; set VMCTL_SCREEN=1360x768 for other modes)
    python tools/vmctl/vmctl.py drag X Y X2 Y2                  press, move there, let go
    python tools/vmctl/vmctl.py move X Y                        absolute pointer move
    python tools/vmctl/vmctl.py wheel X Y N                     scroll N notches (negative: up)
    python tools/vmctl/vmctl.py mouse DX DY                     relative mouse move
    python tools/vmctl/vmctl.py cmd "monitor command"           e.g. cmd quit
"""
import json
import os
import socket
import struct
import sys
import tempfile
import time
import zlib


def monitor(cmds, wait=0.15):
    s = socket.create_connection(("127.0.0.1", 4444), timeout=5)
    time.sleep(0.2)
    s.recv(65536)
    for c in cmds:
        s.sendall((c + "\n").encode())
        time.sleep(wait)
        try:
            s.recv(65536)
        except OSError:
            pass
    s.close()


def qmp(events):
    s = socket.create_connection(("127.0.0.1", 4445), timeout=5)
    f = s.makefile("rw")
    f.readline()

    def cmd(c, **a):
        f.write(json.dumps({"execute": c, "arguments": a} if a else {"execute": c}) + "\n")
        f.flush()
        while True:
            r = json.loads(f.readline())
            if "return" in r or "error" in r:
                return r

    cmd("qmp_capabilities")
    for ev in events:
        if ev == "sleep":
            time.sleep(0.06)
        else:
            cmd("input-send-event", events=ev)
    s.close()


def ppm_to_png(src, dst, scale=1, crop=None):
    d = open(src, "rb").read()
    fields, i = [], 2
    while len(fields) < 3:
        while d[i:i + 1].isspace():
            i += 1
        j = i
        while not d[j:j + 1].isspace():
            j += 1
        fields.append(int(d[i:j]))
        i = j
    w, h = fields[0], fields[1]
    px = d[i + 1:]
    if crop:
        cx, cy, cw, ch = crop
        px = b"".join(px[(cy + y) * w * 3 + cx * 3:(cy + y) * w * 3 + (cx + cw) * 3] for y in range(ch))
        w, h = cw, ch
    rows = []
    for y in range(0, h, scale):
        row = px[y * w * 3:(y + 1) * w * 3]
        if scale > 1:
            row = b"".join(row[x * 3:x * 3 + 3] for x in range(0, w, scale))
        rows.append(b"\0" + row)
    ow, oh = (w + scale - 1) // scale, (h + scale - 1) // scale

    def chunk(t, b):
        return struct.pack(">I", len(b)) + t + b + struct.pack(">I", zlib.crc32(t + b) & 0xFFFFFFFF)

    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", ow, oh, 8, 2, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(b"".join(rows), 6)) + chunk(b"IEND", b"")
    open(dst, "wb").write(png)


KEYMAP = {" ": "spc", "\n": "ret", "-": "minus", "=": "equal", ".": "dot", ",": "comma", "/": "slash",
          ";": "semicolon", "'": "apostrophe", "[": "bracket_left", "]": "bracket_right", "\\": "backslash",
          ":": "shift-semicolon", "_": "shift-minus", "~": "shift-grave_accent", "`": "grave_accent",
          "!": "shift-1", "@": "shift-2", "#": "shift-3", "$": "shift-4", "%": "shift-5", "^": "shift-6",
          "&": "shift-7", "*": "shift-8", "(": "shift-9", ")": "shift-0", "+": "shift-equal",
          "{": "shift-bracket_left", "}": "shift-bracket_right", "|": "shift-backslash",
          "\"": "shift-apostrophe", "<": "shift-comma", ">": "shift-dot", "?": "shift-slash"}


def keyname(ch):
    if ch in KEYMAP:
        return KEYMAP[ch]
    if ch.isupper():
        return "shift-" + ch.lower()
    return ch


def abs_events(x, y):
    sw, sh = (int(v) for v in os.environ.get("VMCTL_SCREEN", "1920x1080").split("x"))
    return [{"type": "abs", "data": {"axis": "x", "value": x * 0x7FFF // sw}},
            {"type": "abs", "data": {"axis": "y", "value": y * 0x7FFF // sh}}]


def button(b, down):
    return [{"type": "btn", "data": {"down": down, "button": b}}]


def main(a):
    op = a[0]
    if op == "shot":
        ppm = os.path.join(tempfile.gettempdir(), "ghost-shot.ppm")
        monitor([f"screendump {ppm}"], wait=0.8)
        scale = int(a[2]) if len(a) > 2 else 1
        crop = tuple(int(v) for v in a[3].split(",")) if len(a) > 3 else None
        ppm_to_png(ppm, a[1], scale, crop)
        print("saved", a[1])
    elif op == "type":
        monitor([f"sendkey {keyname(c)}" for c in a[1]], wait=0.08)
    elif op == "keys":
        monitor([f"sendkey {k}" for k in a[1:]], wait=0.15)
    elif op == "cmd":
        monitor([" ".join(a[1:])])
    elif op == "move":
        qmp([abs_events(int(a[1]), int(a[2]))])
    elif op == "click":
        b = "right" if len(a) > 3 and a[3] == "right" else "left"
        n = 2 if len(a) > 3 and a[3] == "double" else 1
        ev = [abs_events(int(a[1]), int(a[2])), "sleep"]
        for _ in range(n):
            ev += [button(b, True), "sleep", button(b, False), "sleep"]
        qmp(ev)
    elif op == "drag":
        x, y, x2, y2 = (int(v) for v in a[1:5])
        ev = [abs_events(x, y), "sleep", button("left", True), "sleep"]
        for k in range(1, 21):
            ev += [abs_events(x + (x2 - x) * k // 20, y + (y2 - y) * k // 20), "sleep"]
        qmp(ev + ["sleep", button("left", False)])
    elif op == "wheel":
        # wheel X Y N: N notches down (negative: up) with the pointer at X, Y
        n = int(a[3])
        b = "wheel-down" if n > 0 else "wheel-up"
        ev = [abs_events(int(a[1]), int(a[2])), "sleep"]
        for _ in range(abs(n)):
            ev += [button(b, True), button(b, False), "sleep"]
        qmp(ev)
    elif op == "mouse":
        dx, dy = int(a[1]), int(a[2])
        steps = max(1, max(abs(dx), abs(dy)) // 40)
        monitor([f"mouse_move {dx // steps} {dy // steps}" for _ in range(steps)], wait=0.03)
    else:
        print(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:] or ["help"])

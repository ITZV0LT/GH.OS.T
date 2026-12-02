#!/usr/bin/env python3
"""GH.OS.T Wi-Fi simulator bridge (runs in WSL / Linux as root).

Takes over the "air" of Linux's mac80211_hwsim virtual radios (like wmediumd does) and adds one
more radio: GH.OS.T running in QEMU, connected through a QEMU `-netdev stream` NIC. Frames between
the real hwsim radios (hostapd access points, wpa_supplicant clients) are relayed as usual, and
GH.OS.T sends and receives raw 802.11 frames on whatever channel it tunes to.

Pipe protocol (inside Ethernet frames with ethertype 0x88B5 on the QEMU stream NIC):
    [u8 type][u16 freq MHz][i8 signal dBm][u16 len][802.11 frame]
    type 1 = GH.OS.T transmits, 2 = GH.OS.T receives, 3 = GH.OS.T tunes to `freq` (no frame)

usage: bridge.py [--port 5555] [--verbose]
"""
import os, socket, struct, select, sys, time

NETLINK_GENERIC = 16
GENL_ID_CTRL = 0x10
CTRL_CMD_GETFAMILY = 3
CTRL_ATTR_FAMILY_ID = 1
CTRL_ATTR_FAMILY_NAME = 2

HWSIM_CMD_REGISTER = 1
HWSIM_CMD_FRAME = 2
HWSIM_CMD_TX_INFO_FRAME = 3

A_ADDR_RECEIVER = 1
A_ADDR_TRANSMITTER = 2
A_FRAME = 3
A_FLAGS = 4
A_RX_RATE = 5
A_SIGNAL = 6
A_TX_INFO = 7
A_COOKIE = 8
A_FREQ = 19
A_TX_INFO_FLAGS = 21

TX_CTL_NO_ACK = 2
TX_STAT_ACK = 4

ETHERTYPE = 0x88B5
PIPE_TX, PIPE_RX, PIPE_TUNE = 1, 2, 3

VERBOSE = "--verbose" in sys.argv


def log(*a):
    print(time.strftime("%H:%M:%S"), *a, flush=True)


def attr(t, data):
    ln = 4 + len(data)
    return struct.pack("=HH", ln, t) + data + b"\0" * ((4 - ln % 4) % 4)


def parse_attrs(b):
    out = {}
    i = 0
    while i + 4 <= len(b):
        ln, t = struct.unpack_from("=HH", b, i)
        if ln < 4:
            break
        out[t & 0x7FFF] = b[i + 4:i + ln]
        i += (ln + 3) & ~3
    return out


class Genl:
    def __init__(self):
        self.s = socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, NETLINK_GENERIC)
        self.s.bind((0, 0))
        self.s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 << 20)
        self.seq = 1
        self.sent = {}
        self.errors = {}
        self.family = self.resolve("MAC80211_HWSIM")

    def send(self, family, cmd, attrs=b"", flags=1):  # NLM_F_REQUEST
        payload = struct.pack("=BBH", cmd, 1, 0) + attrs
        hdr = struct.pack("=IHHII", 16 + len(payload), family, flags, self.seq, 0)
        self.sent[self.seq] = cmd
        self.sent.pop(self.seq - 4096, None)
        self.seq += 1
        self.s.send(hdr + payload)

    def recv(self):
        data = self.s.recv(1 << 17)
        msgs = []
        i = 0
        while i + 16 <= len(data):
            ln, typ, flags, seq, pid = struct.unpack_from("=IHHII", data, i)
            if ln < 16:
                break
            body = data[i + 16:i + ln]
            if typ == 2:  # NLMSG_ERROR
                err, oseq = struct.unpack_from("=i", body)[0], struct.unpack_from("=I", body, 12)[0]
                if err:
                    k = (self.sent.get(oseq), err)
                    self.errors[k] = self.errors.get(k, 0) + 1
                    if self.errors[k] in (1, 100, 1000):
                        log("netlink error %d for command %s (x%d)" % (err, k[0], self.errors[k]))
            elif typ >= 16:
                cmd = body[0]
                msgs.append((typ, cmd, parse_attrs(body[4:])))
            i += (ln + 3) & ~3
        return msgs

    def resolve(self, name):
        self.send(GENL_ID_CTRL, CTRL_CMD_GETFAMILY, attr(CTRL_ATTR_FAMILY_NAME, name.encode() + b"\0"))
        for typ, cmd, a in self.recv():
            if CTRL_ATTR_FAMILY_ID in a:
                return struct.unpack("=H", a[CTRL_ATTR_FAMILY_ID][:2])[0]
        raise SystemExit("mac80211_hwsim not loaded (run: modprobe mac80211_hwsim radios=2)")


def mac(b):
    return ":".join("%02x" % x for x in b)


class Bridge:
    def __init__(self, port):
        self.nl = Genl()
        self.nl.send(self.nl.family, HWSIM_CMD_REGISTER)
        log("registered as the hwsim medium (family %d)" % self.nl.family)
        self.radios = {}  # hwsim addr -> last freq
        self.srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.srv.bind(("0.0.0.0", port))
        self.srv.listen(1)
        self.gh = None
        self.gh_buf = b""
        self.gh_freq = 2412
        self.gh_eth = b"\xff" * 6
        log("waiting for GH.OS.T on tcp port %d" % port)

    # ---- hwsim side
    def deliver(self, to_addr, frame, freq, signal=-40):
        a = attr(A_ADDR_RECEIVER, to_addr) + attr(A_FRAME, frame) + attr(A_RX_RATE, struct.pack("=I", 1)) \
            + attr(A_SIGNAL, struct.pack("=i", signal)) + attr(A_FREQ, struct.pack("=I", freq))
        self.nl.send(self.nl.family, HWSIM_CMD_FRAME, a)

    def on_hwsim_frame(self, a):
        tx = a.get(A_ADDR_TRANSMITTER)
        frame = a.get(A_FRAME)
        if not tx or not frame:
            return
        flags = struct.unpack("=I", a[A_FLAGS][:4])[0] if A_FLAGS in a else 0
        freq = struct.unpack("=I", a[A_FREQ][:4])[0] if A_FREQ in a else 2412
        if tx not in self.radios:
            log("radio %s seen on %d MHz" % (mac(tx), freq))
        self.radios[tx] = freq
        # tx status: the simulated air never loses frames
        st = attr(A_ADDR_TRANSMITTER, tx) + attr(A_FLAGS, struct.pack("=I", flags | (0 if flags & TX_CTL_NO_ACK else TX_STAT_ACK))) \
            + attr(A_SIGNAL, struct.pack("=i", -40)) + attr(A_COOKIE, a.get(A_COOKIE, b"\0" * 8))
        if A_TX_INFO in a:
            st += attr(A_TX_INFO, a[A_TX_INFO])
        if A_TX_INFO_FLAGS in a:
            st += attr(A_TX_INFO_FLAGS, a[A_TX_INFO_FLAGS])
        self.nl.send(self.nl.family, HWSIM_CMD_TX_INFO_FRAME, st)
        # relay to the other hwsim radios (the kernel drops frames for radios on other channels)
        for r in self.radios:
            if r != tx:
                self.deliver(r, frame, freq)
        # and to GH.OS.T if it's listening on that channel
        if self.gh and freq == self.gh_freq:
            if VERBOSE:
                log("-> gh %d bytes fc=%02x%02x" % (len(frame), frame[0], frame[1]))
            self.pipe_send(PIPE_RX, freq, -40, frame)

    # ---- GH.OS.T side (QEMU stream netdev: 4-byte big-endian length + Ethernet frame)
    def pipe_send(self, typ, freq, signal, frame):
        payload = struct.pack(">BHbH", typ, freq, signal, len(frame)) + frame
        eth = self.gh_eth + b"\x02\x57\x49\x46\x49\xfe" + struct.pack(">H", ETHERTYPE) + payload
        eth += b"\0" * max(0, 60 - len(eth))
        try:
            self.gh.sendall(struct.pack(">I", len(eth)) + eth)
        except OSError:
            self.drop_gh()

    def on_gh_eth(self, eth):
        if len(eth) < 20 or struct.unpack(">H", eth[12:14])[0] != ETHERTYPE:
            return
        self.gh_eth = eth[6:12]
        typ, freq, sig, ln = struct.unpack(">BHbH", eth[14:20])
        frame = eth[20:20 + ln]
        if typ == PIPE_TUNE:
            if freq != self.gh_freq and VERBOSE:
                log("gh tuned to %d MHz" % freq)
            self.gh_freq = freq
        elif typ == PIPE_TX:
            self.gh_freq = freq
            if VERBOSE:
                log("<- gh %d bytes fc=%02x%02x" % (len(frame), frame[0], frame[1]))
            for r in self.radios:
                self.deliver(r, frame, freq)

    def drop_gh(self):
        if self.gh:
            log("GH.OS.T disconnected")
            self.gh.close()
        self.gh = None
        self.gh_buf = b""

    def run(self):
        while True:
            fds = [self.nl.s, self.srv] + ([self.gh] if self.gh else [])
            r, _, _ = select.select(fds, [], [], 1.0)
            if self.nl.s in r:
                for typ, cmd, a in self.nl.recv():
                    if typ == self.nl.family and cmd == HWSIM_CMD_FRAME:
                        self.on_hwsim_frame(a)
            if self.srv in r:
                c, addr = self.srv.accept()
                self.drop_gh()
                self.gh = c
                self.gh.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                log("GH.OS.T connected from %s" % (addr,))
            if self.gh and self.gh in r:
                d = self.gh.recv(1 << 16)
                if not d:
                    self.drop_gh()
                    continue
                self.gh_buf += d
                while len(self.gh_buf) >= 4:
                    ln = struct.unpack(">I", self.gh_buf[:4])[0]
                    if len(self.gh_buf) < 4 + ln:
                        break
                    self.on_gh_eth(self.gh_buf[4:4 + ln])
                    self.gh_buf = self.gh_buf[4 + ln:]


if __name__ == "__main__":
    port = int(sys.argv[sys.argv.index("--port") + 1]) if "--port" in sys.argv else 5555
    Bridge(port).run()

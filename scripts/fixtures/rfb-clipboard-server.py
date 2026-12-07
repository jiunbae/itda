#!/usr/bin/env python3
"""Minimal RFB 3.8 server (security None) for checking a real viewer's clipboard policy.

  serve <bind-host> <port> <log>   offer ServerCutText "ITDA-SRV-<n>" every 3 s and log each
                                   ClientCutText the viewer sends
  verify <log>                     check the last viewer session in the log against
                                   scripts/windows-vm-clipboard-check.ps1: text copied while
                                   sharing is on arrives, text copied while it is off or in
                                   View Only never does

Pairs with windows-vm-clipboard-check.ps1, which drives the native Windows viewer on the test VM.
"""
import socket, struct, sys, threading, time, zlib

W, H = 320, 200
PROVIDE = 1 << 28


def rx(c, n):
    b = b''
    while len(b) < n:
        d = c.recv(n - len(b))
        if not d:
            raise EOFError
        b += d
    return b


def serve(bind, port, path):
    out = open(path, 'a', buffering=1)

    def log(s):
        out.write(f"{time.time():.1f} {s}\n")

    def session(c, addr):
        log(f"connect {addr}")
        lock = threading.Lock()

        def send(b):
            with lock:
                c.sendall(b)

        try:
            c.sendall(b'RFB 003.008\n'); rx(c, 12)
            c.sendall(bytes([1, 1])); rx(c, 1); c.sendall(struct.pack('>I', 0)); rx(c, 1)
            name = b'itda-clip-test'
            c.sendall(struct.pack('>HHBBBBHHHBBB3xI', W, H, 32, 24, 0, 1, 255, 255, 255, 16, 8, 0, len(name)) + name)
        except (OSError, EOFError) as e:
            log(f"handshake failed {e!r}")
            return
        alive = [True]

        def markers():
            n = 0
            while alive[0]:
                time.sleep(3)
                n += 1
                t = f"ITDA-SRV-{n}".encode()
                try:
                    send(struct.pack('>B3xI', 3, len(t)) + t)
                except OSError:
                    return
                log(f"sent {t.decode()}")

        threading.Thread(target=markers, daemon=True).start()
        full = True
        try:
            while True:
                t = rx(c, 1)[0]
                if t == 0:
                    rx(c, 19)
                elif t == 2:
                    _, n = struct.unpack('>BH', rx(c, 3))
                    log(f"encodings {list(struct.unpack(f'>{n}i', rx(c, 4 * n)))}")
                elif t == 3:
                    inc, *_ = struct.unpack('>BHHHH', rx(c, 9))
                    if full or not inc:
                        px = bytes([0x40, 0x80, 0xc0, 0]) * (W * H)
                        send(struct.pack('>BxH', 0, 1) + struct.pack('>HHHHi', 0, 0, W, H, 0) + px)
                        full = False
                    else:
                        time.sleep(0.5)
                        send(struct.pack('>BxH', 0, 1) + struct.pack('>HHHHi', 0, 0, 1, 1, 0) + bytes(4))
                elif t == 4:
                    rx(c, 7)
                elif t == 5:
                    rx(c, 5)
                elif t == 6:
                    _, ln = struct.unpack('>3si', rx(c, 7))
                    if ln >= 0:
                        log(f"client-cut {rx(c, ln).decode('utf-8', 'replace')!r}")
                    else:
                        p = rx(c, -ln)
                        flags = struct.unpack('>I', p[:4])[0]
                        text = ''
                        if flags & PROVIDE:
                            try:
                                d = zlib.decompress(p[4:])
                                size = struct.unpack('>I', d[:4])[0]
                                text = repr(d[4:4 + size].rstrip(b'\0').decode('utf-8', 'replace'))
                            except (zlib.error, struct.error) as e:
                                text = f"undecodable {e}"
                        log(f"client-cut-ext {flags:#010x} {text}")
                else:
                    log(f"unknown message {t}")
                    break
        except (OSError, EOFError) as e:
            log(f"closed {e!r}")
        alive[0] = False
        c.close()

    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind((bind, port))
    s.listen(4)
    while True:
        c, a = s.accept()
        threading.Thread(target=session, args=(c, a), daemon=True).start()


def verify(path):
    lines = open(path, encoding='utf-8').read().splitlines()
    # Only the last viewer session counts: the last connection that got as far as SetEncodings
    # (reachability probes connect and drop), so an older run in the same log can't pass or fail it.
    last = max((i for i, l in enumerate(lines) if ' encodings ' in l), default=None)
    if last is None:
        print('FAIL no viewer session in the log')
        return 1
    start = max(i for i in range(last + 1) if ' connect ' in lines[i])
    sent = ' '.join(l for l in lines[start:] if ' client-cut' in l)
    want = ['ITDA-VM-ON', 'ITDA-VM-ON2']
    never = ['ITDA-VM-OFF', 'ITDA-VM-VIEWONLY']
    ok = True
    for t in want:
        hit = f"'{t}'" in sent
        print(f"{'PASS' if hit else 'FAIL'} viewer sent {t} while sharing was on")
        ok &= hit
    for t in never:
        hit = f"'{t}'" in sent
        print(f"{'FAIL' if hit else 'PASS'} viewer kept {t} to itself")
        ok &= not hit
    return 0 if ok else 1


if __name__ == '__main__':
    if len(sys.argv) == 5 and sys.argv[1] == 'serve':
        serve(sys.argv[2], int(sys.argv[3]), sys.argv[4])
    elif len(sys.argv) == 3 and sys.argv[1] == 'verify':
        sys.exit(verify(sys.argv[2]))
    else:
        sys.exit(__doc__)

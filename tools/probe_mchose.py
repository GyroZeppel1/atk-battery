"""Probe the 20-byte vendor collection on 3554:FA09 (MCHOSE A7 V2 PRO).

Our two known families expect 17/17 and 64/64 byte reports, so this device is
skipped by the normal probe. This tries a few plausible framings of the same
read-only battery query and prints whatever comes back, so the real layout can
be worked out from the replies instead of guessed.
"""

import sys

sys.path.insert(0, "tools")
import probe_hid as P  # noqa: E402

VID, PID = 0x3554, 0xFA09


def find_target():
    for path, vid, pid, caps, _ver in P.enumerate_hid():
        if (vid, pid) != (VID, PID):
            continue
        if caps.UsagePage == 0xFF02 and caps.InputReportByteLength == 20:
            return path
    return None


def build(cmd, total, check_pos):
    """cmd bytes at the front, zero fill, checksum so sum % 256 == 0x55."""
    buf = bytearray(total)
    buf[0] = 0x08
    buf[1] = cmd
    buf[check_pos] = (0x55 - (0x08 + cmd)) % 256
    return bytes(buf)


def attempt(ep, label, payload, in_len):
    ep.drain(in_len)
    if not ep.write(payload, timeout_ms=400):
        print(f"  {label:34} write failed")
        return None
    res = ep.read(in_len, timeout_ms=700)
    if res is None:
        print(f"  {label:34} no reply")
        return None
    print(f"  {label:34} reply {P.hexs(res)}")
    print(f"  {'':34} sum%256=0x{sum(res) % 256:02X}  bytes: "
          + " ".join(f"{b:02X}" for b in res))
    return res


def main():
    path = find_target()
    if not path:
        print("3554:FA09 20-byte collection not found")
        return
    print("path:", path)

    ep = P.Endpoint(path)
    try:
        print("\n-- same query, 20-byte frame, checksum at the end --")
        attempt(ep, "08 04 .. chk@19", build(0x04, 20, 19), 20)

        print("\n-- Compx 17-byte payload padded to 20 --")
        compx = build(0x04, 17, 16)
        attempt(ep, "compx17 + 3 zero bytes", compx + b"\x00\x00\x00", 20)

        print("\n-- checksum at 16, rest zero --")
        attempt(ep, "08 04 .. chk@16", build(0x04, 20, 16), 20)

        print("\n-- other command bytes, checksum at 19 --")
        for cmd in (0x01, 0x02, 0x03, 0x05, 0x06):
            attempt(ep, f"cmd 0x{cmd:02X} chk@19", build(cmd, 20, 19), 20)
    finally:
        ep.close()


if __name__ == "__main__":
    main()

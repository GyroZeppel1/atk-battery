"""List every device Windows registers as a Raw Input mouse, with VID/PID.

Unlike rawinput_probe.py this does not wait for mouse movement: it enumerates
the registered devices directly, so we can see which interfaces actually feed
WM_INPUT.
"""
import ctypes
from ctypes import wintypes

u32 = ctypes.windll.user32

RIM_TYPEMOUSE = 0
RIDI_DEVICENAME = 0x20000007
UINT_MAX = 0xFFFFFFFF


class RAWINPUTDEVICELIST(ctypes.Structure):
    _fields_ = [("hDevice", wintypes.HANDLE), ("dwType", wintypes.UINT)]


def get_device_list():
    count = wintypes.UINT(0)
    r = u32.GetRawInputDeviceList(None, ctypes.byref(count), ctypes.sizeof(RAWINPUTDEVICELIST))
    if r == UINT_MAX:
        raise ctypes.WinError()
    n = count.value
    print(f"  device count = {n}")
    if n == 0:
        return []
    buf = (RAWINPUTDEVICELIST * n)()
    count.value = n
    got = u32.GetRawInputDeviceList(buf, ctypes.byref(count), ctypes.sizeof(RAWINPUTDEVICELIST))
    if got == UINT_MAX:
        raise ctypes.WinError()
    print(f"  enumerated = {got}")
    return [(buf[i].hDevice, buf[i].dwType) for i in range(got)]


def device_name(handle):
    n = wintypes.UINT(0)
    u32.GetRawInputDeviceInfoW(handle, RIDI_DEVICENAME, None, ctypes.byref(n))
    if n.value == 0:
        return None
    out = ctypes.create_unicode_buffer(n.value)
    got = u32.GetRawInputDeviceInfoW(handle, RIDI_DEVICENAME, out, ctypes.byref(n))
    return out.value if got != UINT_MAX else None


def vid_pid(name):
    if not name:
        return None
    low = name.lower()
    i = low.find("vid_")
    j = low.find("pid_")
    if i < 0 or j < 0:
        return None
    return (low[i + 4:i + 8], low[j + 4:j + 8])


def main():
    print("registered Raw Input devices:")
    for handle, kind in get_device_list():
        name = device_name(handle)
        vp = vid_pid(name)
        tag = {0: "MOUSE", 1: "KEYBOARD", 2: "HID"}.get(kind, str(kind))
        if kind == RIM_TYPEMOUSE or (vp and vp[0] in ("373b", "3837", "3554")):
            print(f"  [{tag}] vid:pid={vp} h={handle}")
            print(f"       {name}")


if __name__ == "__main__":
    main()

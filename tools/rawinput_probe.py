"""Standalone Raw Input probe: does GetRawInputBuffer work on this machine?

Creates a real window, registers for mouse input, pumps messages for a few
seconds and prints every diagnostic that matters: the wParam value, whether
GetRawInputData accepts it, whether GetRawInputBuffer returns events, and
whether the device handle resolves to a name.
"""

import ctypes
import sys
import time
from ctypes import wintypes as wt

u32 = ctypes.WinDLL("user32")
k32 = ctypes.WinDLL("kernel32")


class GUID(ctypes.Structure):
    _fields_ = [("Data1", wt.DWORD), ("Data2", wt.WORD), ("Data3", wt.WORD),
                ("Data4", ctypes.c_ubyte * 8)]


class RAWINPUTDEVICE(ctypes.Structure):
    _fields_ = [("usUsagePage", wt.USHORT), ("usUsage", wt.USHORT),
                ("dwFlags", wt.DWORD), ("hwndTarget", wt.HWND)]


class RAWINPUTHEADER(ctypes.Structure):
    _fields_ = [("dwType", wt.DWORD), ("dwSize", wt.DWORD),
                ("hDevice", wt.HANDLE), ("wParam", ctypes.c_size_t)]


class WNDCLASSW(ctypes.Structure):
    _fields_ = [("style", wt.UINT), ("lpfnWndProc", ctypes.c_void_p),
                ("cbClsExtra", ctypes.c_int), ("cbWndExtra", ctypes.c_int),
                ("hInstance", wt.HINSTANCE), ("hIcon", wt.HANDLE),
                ("hCursor", wt.HANDLE), ("hbrBackground", wt.HANDLE),
                ("lpszMenuName", wt.LPCWSTR), ("lpszClassName", wt.LPCWSTR)]


class MSG(ctypes.Structure):
    _fields_ = [("hwnd", wt.HWND), ("message", wt.UINT), ("wParam", wt.WPARAM),
                ("lParam", wt.LPARAM), ("time", wt.DWORD),
                ("pt", wt.POINT)]


u32.RegisterRawInputDevices.argtypes = [ctypes.POINTER(RAWINPUTDEVICE), wt.UINT, wt.UINT]
u32.RegisterRawInputDevices.restype = wt.BOOL
u32.GetRawInputData.argtypes = [ctypes.c_ssize_t, wt.UINT, ctypes.c_void_p,
                                ctypes.POINTER(wt.UINT), wt.UINT]
u32.GetRawInputData.restype = wt.UINT
u32.GetRawInputBuffer.argtypes = [ctypes.c_void_p, ctypes.POINTER(wt.UINT), wt.UINT]
u32.GetRawInputBuffer.restype = wt.UINT
u32.GetRawInputDeviceInfoW.argtypes = [wt.HANDLE, wt.UINT, ctypes.c_void_p,
                                      ctypes.POINTER(wt.UINT)]
u32.GetRawInputDeviceInfoW.restype = wt.UINT
u32.DefWindowProcW.argtypes = [wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM]
u32.DefWindowProcW.restype = ctypes.c_ssize_t
u32.CreateWindowExW.restype = wt.HWND
u32.GetMessageW.argtypes = [ctypes.POINTER(MSG), wt.HWND, wt.UINT, wt.UINT]
u32.PeekMessageW.argtypes = [ctypes.POINTER(MSG), wt.HWND, wt.UINT, wt.UINT, wt.UINT]

RID_INPUT = 0x10000003
RIDI_DEVICENAME = 0x20000007
WM_INPUT = 0x00FF
RIDEV_INPUTSINK = 0x00000100
HDR = ctypes.sizeof(RAWINPUTHEADER)

stats = {"wm_input": 0, "data_ok": 0, "data_fail": 0, "buf_ok": 0, "buf_zero": 0,
         "buf_fail": 0, "names": set(), "wparams": set()}


def wndproc(hwnd, msg, wp, lp):
    if msg == WM_INPUT:
        stats["wm_input"] += 1
        stats["wparams"].add(wp)

        size = wt.UINT(0)
        probe = u32.GetRawInputData(ctypes.c_ssize_t(wp), RID_INPUT, None,
                                    ctypes.byref(size), HDR)
        if probe == 0xFFFFFFFF:
            stats["data_fail"] += 1
        else:
            stats["data_ok"] += 1

        buf = ctypes.create_string_buffer(4096)
        bsize = wt.UINT(4096)
        got = u32.GetRawInputBuffer(ctypes.cast(buf, ctypes.c_void_p),
                                    ctypes.byref(bsize), HDR)
        if got == 0xFFFFFFFF:
            stats["buf_fail"] += 1
        elif got == 0:
            stats["buf_zero"] += 1
        else:
            stats["buf_ok"] += 1
            off = 0
            total = bsize.value
            for _ in range(got):
                if off + HDR > total:
                    break
                hdr = RAWINPUTHEADER.from_buffer(buf, off)
                hdev = hdr.hDevice
                stats.setdefault("heads", []).append(
                    (hdr.dwType, hdr.dwSize, hdev, hdr.wParam))
                if hdev:
                    nlen = wt.UINT(0)
                    u32.GetRawInputDeviceInfoW(hdev, RIDI_DEVICENAME, None,
                                               ctypes.byref(nlen))
                    if nlen.value:
                        nb = ctypes.create_unicode_buffer(nlen.value)
                        if u32.GetRawInputDeviceInfoW(
                                hdev, RIDI_DEVICENAME,
                                ctypes.cast(nb, ctypes.c_void_p),
                                ctypes.byref(nlen)) != 0xFFFFFFFF:
                            stats["names"].add(nb.value.rstrip("\0"))
                if hdr.dwSize < HDR:
                    break
                off += hdr.dwSize
    return u32.DefWindowProcW(hwnd, msg, wp, lp)


WNDPROC = ctypes.WINFUNCTYPE(ctypes.c_ssize_t, wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM)
cb = WNDPROC(wndproc)

cls = WNDCLASSW()
cls.lpfnWndProc = ctypes.cast(cb, ctypes.c_void_p)
cls.hInstance = k32.GetModuleHandleW(None)
cls.lpszClassName = "RawProbeCls"
atom = u32.RegisterClassW(ctypes.byref(cls))
hwnd = u32.CreateWindowExW(0, "RawProbeCls", "probe", 0, 0, 0, 100, 100,
                           None, None, cls.hInstance, None)
print("window:", hwnd, "hdr size:", HDR)

rid = RAWINPUTDEVICE(0x01, 0x02, RIDEV_INPUTSINK, hwnd)
ok = u32.RegisterRawInputDevices(ctypes.byref(rid), 1, ctypes.sizeof(rid))
print("register:", ok)

deadline = time.time() + float(sys.argv[1] if len(sys.argv) > 1 else 12)
msg = MSG()
while time.time() < deadline:
    while u32.PeekMessageW(ctypes.byref(msg), None, 0, 0, 1):
        u32.TranslateMessage(ctypes.byref(msg))
        u32.DispatchMessageW(ctypes.byref(msg))
    time.sleep(0.01)

print("WM_INPUT events      :", stats["wm_input"])
print("GetRawInputData  ok/fail:", stats["data_ok"], "/", stats["data_fail"])
print("GetRawInputBuffer ok/zero/fail:", stats["buf_ok"], "/", stats["buf_zero"], "/", stats["buf_fail"])
print("wParam samples       :", sorted(stats["wparams"])[:8])
print("first event headers  :", stats.get("heads", [])[:4])
print("device names         :")
for n in sorted(stats["names"]):
    print("   ", n)

"""Verify Windows executable resources and the code-generated icon family."""
import ctypes
import json
import struct
import sys
from pathlib import Path
from PIL import Image


def require(condition: bool, message: str) -> None:
    if not condition:
        raise SystemExit(message)


if sys.platform != "win32":
    raise SystemExit("verify-product-icons.py requires Windows")

project = Path(__file__).resolve().parents[1]
assets = project / "apps/desktop/assets/icons"
expected = [16, 24, 32, 48, 64, 128, 256]
ico = (assets / "cshell.ico").read_bytes()
reserved, kind, count = struct.unpack_from("<HHH", ico)
require((reserved, kind) == (0, 1), f"unexpected ICO header: {(reserved, kind)}")
sizes = sorted(ico[6 + n * 16] or 256 for n in range(count))
require(sizes == expected, f"unexpected ICO sizes: {sizes}")
require(
    Image.open(assets / "cshell-64.png").convert("RGBA").tobytes()
    == (assets / "cshell-64.rgba").read_bytes(),
    "cshell-64.rgba does not match cshell-64.png",
)

kernel = ctypes.WinDLL("kernel32", use_last_error=True)
kernel.LoadLibraryExW.argtypes = [ctypes.c_wchar_p, ctypes.c_void_p, ctypes.c_uint]
kernel.LoadLibraryExW.restype = ctypes.c_void_p
kernel.FindResourceW.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p]
kernel.FindResourceW.restype = ctypes.c_void_p
kernel.LoadResource.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
kernel.LoadResource.restype = ctypes.c_void_p
kernel.LockResource.argtypes = [ctypes.c_void_p]
kernel.LockResource.restype = ctypes.c_void_p
kernel.SizeofResource.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
kernel.SizeofResource.restype = ctypes.c_uint
kernel.FreeLibrary.argtypes = [ctypes.c_void_p]

program = Path(sys.argv[1]) if len(sys.argv) > 1 else project / "target/debug/cshell-gui.exe"
module = kernel.LoadLibraryExW(str(program.resolve()), None, 2 | 32)
require(bool(module), f"LoadLibraryExW failed with error {ctypes.get_last_error()}")
try:
    resource = kernel.FindResourceW(module, 1, 14)  # GROUP_ICON
    require(bool(resource), "EXE lacks CShell icon resource")
    handle = kernel.LoadResource(module, resource)
    require(bool(handle), f"LoadResource failed with error {ctypes.get_last_error()}")
    pointer = kernel.LockResource(handle)
    size = kernel.SizeofResource(module, resource)
    require(bool(pointer) and size >= 6, "LockResource or SizeofResource failed for GROUP_ICON")
    data = ctypes.string_at(pointer, size)
    _, kind, count = struct.unpack_from("<HHH", data)
    require(kind == 1, f"unexpected GROUP_ICON type: {kind}")
    require(size >= 6 + count * 14, f"truncated GROUP_ICON resource: {size}")
    executable_sizes = sorted(data[6 + n * 14] or 256 for n in range(count))
    require(executable_sizes == expected, f"unexpected EXE icon sizes: {executable_sizes}")
    for n in range(count):
        icon_id = struct.unpack_from("<H", data, 6 + n * 14 + 12)[0]
        require(bool(kernel.FindResourceW(module, icon_id, 3)), f"missing icon image resource {icon_id}")
finally:
    kernel.FreeLibrary(module)
print(json.dumps({"program": str(program), "ico_sizes": sizes, "exe_icon_sizes": executable_sizes, "native_rgba_matches_png": True}))

"""Admin-only folders for elevated Windows runs (standard library ``ctypes`` only).

An elevated aiup must not run an installer from a folder a normal-rights
process can write to: that process could swap the file between the
download and the run. ``admin_only_dir`` creates a new folder whose
security descriptor is set in the same call, so there is no moment when
it has the inherited, user-writable ACL. Only Administrators and SYSTEM
get access, the owner is Administrators, and inheritance from the parent
is cut. ``system_temp`` is the Windows folder's ``Temp``, where normal users
may add their own folders but cannot rename or delete one made here.
"""

from __future__ import annotations

import ctypes
import os
import sys
from typing import Any, Optional

_WINDOWS = sys.platform == "win32"

# Owner and group Administrators; protected DACL: full access for
# Administrators (BA) and SYSTEM (SY), inherited by files and subfolders.
_ADMIN_ONLY_SDDL = "O:BAG:BAD:PAI(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"
_SDDL_REVISION_1 = 1
_ERROR_ALREADY_EXISTS = 183


def _apis() -> Optional[Any]:
    if not _WINDOWS:
        return None
    from ctypes import wintypes

    try:
        advapi32 = ctypes.WinDLL("advapi32", use_last_error=True)  # type: ignore[attr-defined]
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)  # type: ignore[attr-defined]
        convert = advapi32.ConvertStringSecurityDescriptorToSecurityDescriptorW
        convert.argtypes = (wintypes.LPCWSTR, wintypes.DWORD, ctypes.POINTER(wintypes.LPVOID),
                            ctypes.POINTER(wintypes.ULONG))
        convert.restype = wintypes.BOOL
        kernel32.CreateDirectoryW.argtypes = (wintypes.LPCWSTR, wintypes.LPVOID)
        kernel32.CreateDirectoryW.restype = wintypes.BOOL
        kernel32.LocalFree.argtypes = (wintypes.LPVOID,)
        kernel32.LocalFree.restype = wintypes.LPVOID
        kernel32.GetSystemWindowsDirectoryW.argtypes = (wintypes.LPWSTR, wintypes.UINT)
        kernel32.GetSystemWindowsDirectoryW.restype = wintypes.UINT
    except (OSError, AttributeError):
        return None
    return advapi32, kernel32


def admin_only_dir(path: str) -> None:
    """Create ``path`` (it must not exist) readable and writable by Administrators and SYSTEM only.

    Raises ``FileExistsError`` when it exists and ``OSError`` for any other
    failure, so the caller never falls back to a weaker folder.
    """
    apis = _apis()
    if apis is None:
        raise OSError("admin-only folders need Windows")
    advapi32, kernel32 = apis
    from ctypes import wintypes

    class _SecurityAttributes(ctypes.Structure):
        _fields_ = [("nLength", wintypes.DWORD), ("lpSecurityDescriptor", wintypes.LPVOID),
                    ("bInheritHandle", wintypes.BOOL)]

    descriptor = wintypes.LPVOID()
    if not advapi32.ConvertStringSecurityDescriptorToSecurityDescriptorW(
            _ADMIN_ONLY_SDDL, _SDDL_REVISION_1, ctypes.byref(descriptor), None):
        raise ctypes.WinError(ctypes.get_last_error())  # type: ignore[attr-defined]
    try:
        attributes = _SecurityAttributes(ctypes.sizeof(_SecurityAttributes), descriptor, False)
        if not kernel32.CreateDirectoryW(path, ctypes.byref(attributes)):
            code = ctypes.get_last_error()  # type: ignore[attr-defined]
            if code == _ERROR_ALREADY_EXISTS:
                raise FileExistsError(path)
            raise ctypes.WinError(code)  # type: ignore[attr-defined]
    finally:
        kernel32.LocalFree(descriptor)


def system_temp() -> str:
    """``<Windows folder>\\Temp`` from the system call, never from an environment variable."""
    apis = _apis()
    if apis is None:
        raise OSError("the system Temp folder is a Windows folder")
    _, kernel32 = apis
    buffer = ctypes.create_unicode_buffer(32768)
    length = kernel32.GetSystemWindowsDirectoryW(buffer, len(buffer))
    if not length or length >= len(buffer):
        raise OSError("could not read the Windows folder")
    folder = os.path.join(buffer.value, "Temp")
    if not os.path.isdir(folder) or os.path.islink(folder):
        raise OSError(folder + " is not a folder")
    return folder

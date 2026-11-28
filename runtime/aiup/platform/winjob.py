"""Windows Job Objects for step children (standard library ``ctypes`` only).

``contain(pid)`` puts a running child in a new job. ``Job.terminate`` ends
every process in it at once, including ones the child started and left
behind, which ``taskkill /T`` can miss once their parent has exited.

The job has ``KILL_ON_JOB_CLOSE`` while the step runs, so if aiup itself is
killed the installer goes with it. It also has ``BREAKAWAY_OK``, so an
installer that starts a process with ``CREATE_BREAKAWAY_FROM_JOB`` (some
setup programs and updaters do, and fail when refused) still works; such a
process is outside the job, and ``kill_tree`` is the backup that stops it. ``Job.release`` clears that limit before
the handle is closed, so a service a finished installer started on purpose
keeps running.

Everything here returns quietly when the call is refused (an old Windows,
a parent job that forbids nesting). Callers keep ``kill_tree`` as the backup.
"""

from __future__ import annotations

import ctypes
import sys
from typing import Any, Optional

_WINDOWS = sys.platform == "win32"

_KILL_ON_JOB_CLOSE = 0x00002000
# Lets a child leave the job when it asks to (CREATE_BREAKAWAY_FROM_JOB);
# kill_tree still stops such a process when the step is stopped.
_BREAKAWAY_OK = 0x00000800
_EXTENDED_LIMIT_INFORMATION = 9
_PROCESS_SET_QUOTA = 0x0100
_PROCESS_TERMINATE = 0x0001

_api: Optional[Any] = None


if _WINDOWS:
    from ctypes import wintypes

    class _IoCounters(ctypes.Structure):
        _fields_ = [(name, ctypes.c_ulonglong) for name in (
            "ReadOperationCount", "WriteOperationCount", "OtherOperationCount",
            "ReadTransferCount", "WriteTransferCount", "OtherTransferCount")]

    class _BasicLimits(ctypes.Structure):
        _fields_ = [
            ("PerProcessUserTimeLimit", ctypes.c_int64),
            ("PerJobUserTimeLimit", ctypes.c_int64),
            ("LimitFlags", wintypes.DWORD),
            ("MinimumWorkingSetSize", ctypes.c_size_t),
            ("MaximumWorkingSetSize", ctypes.c_size_t),
            ("ActiveProcessLimit", wintypes.DWORD),
            ("Affinity", ctypes.c_size_t),
            ("PriorityClass", wintypes.DWORD),
            ("SchedulingClass", wintypes.DWORD),
        ]

    class _ExtendedLimits(ctypes.Structure):
        _fields_ = [
            ("BasicLimitInformation", _BasicLimits),
            ("IoInfo", _IoCounters),
            ("ProcessMemoryLimit", ctypes.c_size_t),
            ("JobMemoryLimit", ctypes.c_size_t),
            ("PeakProcessMemoryUsed", ctypes.c_size_t),
            ("PeakJobMemoryUsed", ctypes.c_size_t),
        ]


def _kernel32() -> Optional[Any]:
    """kernel32 with the argument types set once, or None off Windows."""
    global _api
    if not _WINDOWS:
        return None
    if _api is not None:
        return _api
    from ctypes import wintypes

    try:
        k32 = ctypes.WinDLL("kernel32", use_last_error=True)  # type: ignore[attr-defined]
        handle = wintypes.HANDLE
        k32.CreateJobObjectW.argtypes = (wintypes.LPVOID, wintypes.LPCWSTR)
        k32.CreateJobObjectW.restype = handle
        k32.SetInformationJobObject.argtypes = (handle, ctypes.c_int, wintypes.LPVOID, wintypes.DWORD)
        k32.SetInformationJobObject.restype = wintypes.BOOL
        k32.AssignProcessToJobObject.argtypes = (handle, handle)
        k32.AssignProcessToJobObject.restype = wintypes.BOOL
        k32.TerminateJobObject.argtypes = (handle, wintypes.UINT)
        k32.TerminateJobObject.restype = wintypes.BOOL
        k32.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
        k32.OpenProcess.restype = handle
        k32.CloseHandle.argtypes = (handle,)
        k32.CloseHandle.restype = wintypes.BOOL
    except (OSError, AttributeError):
        return None
    _api = k32
    return k32


def _set_limits(api: Any, job: Any, flags: int) -> bool:
    info = _ExtendedLimits()
    info.BasicLimitInformation.LimitFlags = flags
    return bool(api.SetInformationJobObject(job, _EXTENDED_LIMIT_INFORMATION,
                                            ctypes.byref(info), ctypes.sizeof(info)))


class Job:
    """One job holding a step's process tree."""

    def __init__(self, api: Any, handle: Any) -> None:
        self._api = api
        self._handle = handle

    def terminate(self) -> None:
        """End every process in the job now. Never raises."""
        if self._handle:
            try:
                self._api.TerminateJobObject(self._handle, 1)
            except OSError:
                pass

    def release(self) -> None:
        """Close the job without ending what is left in it. Never raises."""
        if not self._handle:
            return
        try:
            _set_limits(self._api, self._handle, 0)
        except OSError:
            pass
        self.close()

    def close(self) -> None:
        """Close the handle (with KILL_ON_JOB_CLOSE still set, this ends the tree)."""
        handle, self._handle = self._handle, None
        if handle:
            try:
                self._api.CloseHandle(handle)
            except OSError:
                pass


def contain(pid: int) -> Optional[Job]:
    """Put process ``pid`` in a new kill-on-close job. None when that is not possible.

    The child was already started, so anything it spawned in the first
    moments may sit outside the job; ``kill_tree`` still covers those.
    """
    api = _kernel32()
    if api is None or pid <= 0:
        return None
    job = api.CreateJobObjectW(None, None)
    if not job:
        return None
    process = None
    try:
        if not _set_limits(api, job, _KILL_ON_JOB_CLOSE | _BREAKAWAY_OK):
            api.CloseHandle(job)
            return None
        process = api.OpenProcess(_PROCESS_SET_QUOTA | _PROCESS_TERMINATE, False, pid)
        if not process or not api.AssignProcessToJobObject(job, process):
            # Clear the limit first: closing must not end a process that got in.
            _set_limits(api, job, 0)
            api.CloseHandle(job)
            return None
    except OSError:
        return None
    finally:
        if process:
            api.CloseHandle(process)
    return Job(api, job)

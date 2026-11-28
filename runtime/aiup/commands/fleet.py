"""aiup fleet: run aiup on this computer and on other computers over SSH.

The fleet list is a plain text file with one SSH destination per line (an
alias from ~/.ssh/config, a host name, or user@host); ``#`` starts a comment.
It lives in the aiup config folder, or wherever AIUP_FLEET_FILE points. Every
computer keeps its own list, so nothing about anyone's machines is built in.

``aiup fleet`` always includes this computer, run locally, and every listed
host, run with ``ssh HOST aiup ...``. All of them run at the same time; each
output line starts with the computer's name, and each computer's full output
is also saved to a private log, cleaned of terminal codes and with secrets
hidden (see aiup.redact). SSH runs in batch mode with every kind of forwarding
off, so a host that would ask for a password or a new host key fails fast
instead of waiting. Remote hosts need aiup on the PATH their SSH sessions get.

``aiup fleet system`` runs ``aiup system`` everywhere, and ``aiup fleet
--system`` runs a plain update and then ``aiup system`` on each computer.
Typing either one is the approval, so fleet sends ``aiup system --yes``; sudo
still runs as ``sudo -n`` and never prompts. Fleet never reboots anything.

``aiup fleet discover`` is optional: when Tailscale is installed it lists the
online, untagged tailnet computers owned by the same Tailscale user as this one
(all of them with ``--all-owners``; a tagged computer has no owner to match),
asks each one for ``aiup version`` over SSH, and offers to add the ones that
answer.

macos/aiup has the same command in Bash (``fleet_main``); keep them in step.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path
from typing import IO, TYPE_CHECKING, Dict, List, Optional, Sequence, Set, Tuple

from aiup import paths
from aiup.errors import EXIT_FAILED, EXIT_INTERRUPTED, EXIT_OK, AiupError, UsageError
from aiup.redact import redact

if TYPE_CHECKING:
    from aiup.cli import Args

# Commands aiup fleet can run everywhere. Each is a fixed word, so nothing a
# person types is ever passed through a remote shell.
RUN_COMMANDS = ("update", "check", "plan", "doctor", "attention", "resume", "retry", "version", "system")
LIST_COMMANDS = ("list", "add", "remove", "discover")
FLEET_USAGE = ("aiup fleet [" + "|".join(RUN_COMMANDS) + "] | fleet --system | fleet list | "
               "fleet add HOST... | fleet remove HOST... | fleet discover [--add] [--all-owners]")

# The flags a fleet run passes on, as (Args attribute, flag).
PASS_FLAGS = (("dry_run", "--dry-run"), ("force", "--force"), ("show_unchanged", "--show-unchanged"),
              ("verbose", "--verbose"), ("refresh", "--refresh"))
# aiup system gets only these, plus --yes: typing `aiup fleet system` or
# `aiup fleet --system` is the approval, since nobody can answer on the far end.
SYSTEM_PASS_FLAGS = (("dry_run", "--dry-run"), ("verbose", "--verbose"))

# An SSH destination: letters, digits and . _ @ -, never starting with "-" (so
# it can never be read as an ssh option).
HOST_RE = re.compile(r"^[A-Za-z0-9_][A-Za-z0-9._@-]{0,252}$")
MAX_HOSTS = 64
# No agent, X11 or port forwarding and no local command, whatever ~/.ssh/config
# says, so a fleet host gets nothing from this computer but the aiup words. No
# shared connection either, since an open ControlMaster connection keeps the
# forwarding it was made with. -T asks for no remote terminal: with a forced
# one the remote aiup would think it is interactive and use plain sudo.
_SSH_COMMON = ("-n", "-T", "-o", "BatchMode=yes", "-o", "ForwardAgent=no", "-o", "ForwardX11=no",
               "-o", "ClearAllForwardings=yes", "-o", "PermitLocalCommand=no",
               "-o", "ControlMaster=no", "-o", "ControlPath=none",
               "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3")
SSH_OPTIONS = _SSH_COMMON + ("-o", "ConnectTimeout=15")
PROBE_OPTIONS = _SSH_COMMON + ("-o", "ConnectTimeout=8")
LOOPBACK = ("localhost", "127.0.0.1", "::1")
_ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b[@-_]")
# C0 controls but tab, DEL, C1 controls, and the bidi embedding, override and
# isolate controls that can make a line read differently from what it holds.
_CONTROL = re.compile("[\x00-\x08\x0b-\x1f\x7f-\x9f\u202a-\u202e\u2066-\u2069]")
_NOT_FOUND_WINDOWS = "is not recognized as an internal or external command"
# What `aiup version` prints: the release (YYYY.MM.DD-NN), maybe after "aiup ".
_VERSION_LINE = re.compile(r"^(?:aiup )?([0-9][0-9A-Za-z.+-]{0,39})$")

# Output caps. A line longer than MAX_LINE bytes is cut; a host's log stops at
# MAX_LOG bytes. A host whose raw output passes MAX_CAPTURE is stopped, so a
# runaway or hostile host can never fill the disk.
MAX_LINE = 8 * 1024
MAX_LOG = 16 * 1024 * 1024
MAX_CAPTURE = 64 * 1024 * 1024
# A long line is redacted over this many bytes past MAX_LINE before it is cut,
# so a token that crosses the cut is still hidden.
_REDACT_MARGIN = 1024
LINE_CUT = " [line cut, longer than 8 KiB]"
LOG_FULL = "[aiup fleet: this log reached 16 MiB; the rest is not saved]\n"

# Lines from a remote aiup that change its summary row.
_DEFERRED = ("run aiup in a terminal", "run aiup in a desktop terminal")
_SUDO_DEFERRED = "needs sudo; run aiup in a terminal"
_SYSTEM_NEEDS_AUTO = "aiup system needs a terminal"
# What an aiup from before --yes says to `aiup system --yes`.
_SYSTEM_TOO_OLD = "unknown option '--yes' for aiup system"
_NO_SYSTEM = "unknown command 'system'"
_REBOOT = "Reboot needed"


# ----- the fleet list --------------------------------------------------------------


def fleet_file(os_name: str, env: Optional[Dict[str, str]] = None) -> Path:
    """AIUP_FLEET_FILE, else ``fleet-hosts`` in the aiup config folder."""
    env = dict(os.environ) if env is None else env
    override = env.get("AIUP_FLEET_FILE", "")
    if override:
        return Path(override).expanduser().absolute()
    return paths.dirs_for(os_name, env).config / "fleet-hosts"


def log_dir(os_name: str) -> Path:
    """Where each computer's output from the newest fleet run is kept."""
    return paths.dirs_for(os_name, dict(os.environ)).state / "fleet"


def check_host(host: str) -> str:
    """The host, or a UsageError when it is not a plain SSH destination."""
    if not HOST_RE.match(host):
        raise UsageError("'{}' is not an SSH host name or alias (letters, digits and . _ @ - only)"
                         .format(host[:80]))
    return host


def _entry(line: str) -> str:
    """The host on one line of the fleet file, or "" for blanks and comments."""
    return line.split("#", 1)[0].strip()


def read_lines(path: Path) -> List[str]:
    """The fleet file's lines, or none when it does not exist yet."""
    paths.refuse_symlink(path)
    try:
        return path.read_text(encoding="utf-8").splitlines()
    except FileNotFoundError:
        return []
    except OSError as exc:
        raise AiupError("could not read " + str(path) + ": " + (exc.strerror or str(exc))) from exc


def read_hosts(path: Path) -> List[str]:
    """Hosts in file order, each once (case-insensitive), skipping bad lines with a warning."""
    hosts: List[str] = []
    seen: Set[str] = set()
    for number, line in enumerate(read_lines(path), 1):
        host = _entry(line)
        if not host:
            continue
        if not HOST_RE.match(host):
            sys.stderr.write("aiup: skipping line {} of {}: not an SSH host\n".format(number, path))
            continue
        if host.lower() not in seen:
            seen.add(host.lower())
            hosts.append(host)
    if len(hosts) > MAX_HOSTS:
        raise AiupError("the fleet list has more than {} hosts: {}".format(MAX_HOSTS, path))
    return hosts


def write_lines(path: Path, lines: Sequence[str]) -> None:
    """Replace the fleet file in one step."""
    paths.ensure_dir(path.parent)
    paths.refuse_symlink(path)
    temp = path.with_name("." + path.name + ".tmp-" + str(os.getpid()))
    try:
        temp.write_text("".join(line + "\n" for line in lines), encoding="utf-8")
        os.replace(str(temp), str(path))
    except OSError as exc:
        try:
            temp.unlink()
        except OSError:
            pass
        raise AiupError("could not write " + str(path) + ": " + (exc.strerror or str(exc))) from exc


def add_hosts(path: Path, new: Sequence[str]) -> List[str]:
    """Append hosts not already listed; returns the ones added."""
    lines = read_lines(path)
    known = {_entry(line).lower() for line in lines}
    added: List[str] = []
    for host in new:
        if host.lower() not in known:
            known.add(host.lower())
            added.append(host)
    if len(known - {""}) > MAX_HOSTS:
        raise AiupError("a fleet list holds at most {} hosts".format(MAX_HOSTS))
    if added:
        if not lines:
            lines = ["# aiup fleet: one SSH host or alias per line. This computer always runs too."]
        write_lines(path, lines + added)
    return added


def remove_hosts(path: Path, gone: Sequence[str]) -> List[str]:
    """Drop lines naming these hosts; returns the ones that were listed."""
    wanted = {host.lower() for host in gone}
    kept: List[str] = []
    removed: List[str] = []
    for line in read_lines(path):
        host = _entry(line)
        if host and host.lower() in wanted:
            removed.append(host)
        else:
            kept.append(line)
    if removed:
        write_lines(path, kept)
    return removed


# ----- which entry is this computer ------------------------------------------------


def _norm(name: str) -> str:
    """First DNS label, lowercase, letters and digits only (Work-Laptop.lan -> worklaptop)."""
    return re.sub(r"[^a-z0-9]", "", name.strip().rstrip(".").split(".")[0].lower())


def _looks_like_address(host: str) -> bool:
    return bool(re.match(r"^[0-9.]+$", host)) or ":" in host


def _quiet_output(argv: Sequence[str], timeout: float) -> Optional[str]:
    """A command's stdout, or None when it cannot run or fails."""
    try:
        done = subprocess.run(list(argv), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, timeout=timeout, check=False)
    except (OSError, subprocess.SubprocessError):
        return None
    if done.returncode != 0:
        return None
    return done.stdout.decode("utf-8", "replace")


def tailscale_command(os_name: str) -> Optional[str]:
    """The Tailscale CLI, from PATH or its usual install folder."""
    found = shutil.which("tailscale")
    if found:
        return found
    if os_name == "windows":
        base = os.environ.get("ProgramFiles", r"C:\Program Files")
        candidate = Path(base) / "Tailscale" / "tailscale.exe"
    elif os_name == "darwin":
        candidate = Path("/Applications/Tailscale.app/Contents/MacOS/Tailscale")
    else:
        return None
    return str(candidate) if candidate.is_file() else None


def tailscale_status(os_name: str) -> Optional[Dict[str, object]]:
    """``tailscale status --json``, or None without Tailscale or when it is not running."""
    command = tailscale_command(os_name)
    if command is None:
        return None
    text = _quiet_output([command, "status", "--json"], 15)
    if not text:
        return None
    try:
        data = json.loads(text)
    except ValueError:
        return None
    return data if isinstance(data, dict) else None


def self_names(os_name: str, status: Optional[Dict[str, object]]) -> Set[str]:
    """Normalized names this computer goes by."""
    names = {_norm(socket.gethostname())}
    if os_name == "windows":
        names.add(_norm(os.environ.get("COMPUTERNAME", "")))
    me = status.get("Self") if status else None
    if isinstance(me, dict):
        for key in ("DNSName", "HostName"):
            value = me.get(key)
            if isinstance(value, str):
                names.add(_norm(value))
    names.discard("")
    return names


def ssh_hostname(ssh: str, host: str) -> str:
    """The host name ssh would connect to for this destination (``ssh -G``)."""
    text = _quiet_output([ssh, "-G", host], 5) or ""
    for line in text.splitlines():
        if line.startswith("hostname "):
            return line.split(" ", 1)[1].strip()
    return ""


def is_self(entry: str, names: Set[str], ssh: Optional[str]) -> bool:
    """Whether a fleet entry names this computer."""
    host = entry.rsplit("@", 1)[-1]
    candidates = [host]
    if ssh is not None:
        resolved = ssh_hostname(ssh, host)
        if resolved:
            candidates.append(resolved)
    for candidate in candidates:
        if candidate.lower() in LOOPBACK:
            return True
        if not _looks_like_address(candidate) and _norm(candidate) in names:
            return True
    return False


# ----- running ---------------------------------------------------------------------


@dataclass
class Step:
    """One aiup command a computer runs: its first word, its words and the full argv."""

    word: str
    words: List[str]
    argv: List[str]


@dataclass
class Target:
    """One computer in a fleet run and the aiup commands it runs, in order."""

    label: str
    steps: List[Step]
    local: bool = False


@dataclass
class Outcome:
    """How one computer's run ended, and what its output said on the way."""

    target: Target
    code: int = EXIT_FAILED
    seconds: float = 0.0
    log: Optional[Path] = None
    failed_step: str = ""          # the word whose exit status is code
    step: str = ""                 # the word running now
    not_found: bool = False
    deferred: bool = False
    sudo_deferred: bool = False
    needs_auto: bool = False       # aiup system was not approved there
    too_old: bool = False          # that aiup's system has no --yes
    no_system: bool = False        # that aiup has no aiup system (macOS)
    reboot: bool = False
    flooded: bool = False
    log_file: Optional[IO[bytes]] = field(default=None, repr=False)
    log_bytes: int = 0
    log_full: bool = False
    process: Optional["subprocess.Popen[bytes]"] = field(default=None, repr=False)


def local_argv(words: Sequence[str]) -> List[str]:
    """This aiup, run again with the same Python and release."""
    python = os.environ.get("AIUP_PYTHON", "") or sys.executable
    runtime = os.environ.get("AIUP_ACTIVE_RUNTIME", "")
    if not runtime:
        runtime = str(Path(__file__).resolve().parent.parent.parent / "aiup_main.py")
    return [python, runtime] + list(words)


def _words(command: str, args: "Args") -> List[str]:
    """One aiup command line: the word (none for update) and the flags it may take."""
    words = [] if command == "update" else [command]
    for attr, flag in SYSTEM_PASS_FLAGS if command == "system" else PASS_FLAGS:
        if getattr(args, attr, False):
            words.append(flag)
    if command == "system":
        words.append("--yes")
    return words


def remote_runs(args: "Args") -> List[List[str]]:
    """The aiup command lines every computer runs, in order."""
    command = args.subcommand or "update"
    runs = [_words(command, args)]
    if getattr(args, "fleet_system", False) and command == "update":
        runs.append(_words("system", args))
    return runs


def _step(words: Sequence[str], argv: List[str]) -> Step:
    word = words[0] if words and not words[0].startswith("-") else "update"
    return Step(word=word, words=list(words), argv=argv)


def _clean(line: str) -> str:
    return _CONTROL.sub("", _ANSI.sub("", line))


def _safe_name(label: str) -> str:
    """A log file name for a computer. When the label had to change, a short hash
    of the exact label keeps user@desk and user_desk apart."""
    safe = re.sub(r"[^A-Za-z0-9._-]", "_", label)[:100] or "host"
    if safe != label:
        safe = safe[:91] + "-" + hashlib.sha256(label.encode("utf-8")).hexdigest()[:8]
    return safe


def _reason(exc: Exception) -> str:
    if isinstance(exc, OSError):
        return exc.strerror or str(exc)
    return str(exc)


class _Printer:
    """Writes prefixed lines from many threads without mixing them."""

    def __init__(self, width: int) -> None:
        self.width = width
        self.lock = threading.Lock()

    def line(self, label: str, text: str) -> None:
        with self.lock:
            try:
                sys.stdout.write("{:<{w}}  {}\n".format(label, text, w=self.width))
                sys.stdout.flush()
            except (OSError, ValueError, UnicodeEncodeError):
                pass


def _note(outcome: Outcome, text: str) -> None:
    """Remember what a line from aiup says about the run, for the summary."""
    if _NOT_FOUND_WINDOWS in text:
        outcome.not_found = True
    if any(marker in text for marker in _DEFERRED):
        outcome.deferred = True
    if _SUDO_DEFERRED in text:
        outcome.sudo_deferred = True
    if text.lstrip().startswith(_REBOOT):
        outcome.reboot = True
    if outcome.step == "system":
        if _SYSTEM_NEEDS_AUTO in text:
            outcome.needs_auto = True
        if _SYSTEM_TOO_OLD in text:
            outcome.too_old = True
        if _NO_SYSTEM in text:
            outcome.no_system = True


def _save(outcome: Outcome, text: str) -> None:
    """Add one line to the computer's log, up to MAX_LOG bytes and one marker line."""
    log = outcome.log_file
    if log is None or outcome.log_full:
        return
    data = (text + "\n").encode("utf-8", "replace")
    try:
        if outcome.log_bytes + len(data) > MAX_LOG:
            outcome.log_full = True
            log.write(LOG_FULL.encode("utf-8"))
        else:
            log.write(data)
            outcome.log_bytes += len(data)
    except (OSError, ValueError):
        outcome.log_full = True


def _put(outcome: Outcome, printer: _Printer, text: str) -> None:
    """Show one clean, redacted line after the computer's name and save it."""
    _note(outcome, text)
    printer.line(outcome.target.label, text)
    _save(outcome, text)


def _emit(outcome: Outcome, printer: _Printer, text: str) -> None:
    """Show one clean line after the computer's name and save it, secrets hidden."""
    _put(outcome, printer, redact(text))


def _show(outcome: Outcome, printer: _Printer, raw: bytes) -> None:
    """One line of output: cleaned and redacted, then cut to MAX_LINE bytes.

    Bytes that are not UTF-8 become U+FFFD. Redacting comes before the cut, over
    a slice a little longer than the cut, so a token the cut would split is
    still hidden.
    """
    piece = raw[:MAX_LINE + _REDACT_MARGIN]
    text = redact(_clean(piece.decode("utf-8", "replace").rstrip("\r\n")))
    data = text.encode("utf-8", "replace")
    cut = len(raw) > len(piece) or len(data) > MAX_LINE
    if len(data) > MAX_LINE:
        text = data[:MAX_LINE].decode("utf-8", "ignore")
    _put(outcome, printer, text + (LINE_CUT if cut else ""))


def _stop(process: "subprocess.Popen[bytes]", local: bool) -> None:
    """Kill a child. The local aiup goes with its whole process tree."""
    try:
        if local and os.name == "nt":
            taskkill = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32" / "taskkill.exe"
            subprocess.run([str(taskkill), "/T", "/F", "/PID", str(process.pid)], stdin=subprocess.DEVNULL,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30, check=False)
        elif local:
            os.killpg(process.pid, signal.SIGKILL)     # its own session: see _run_step
    except (OSError, subprocess.SubprocessError):
        pass
    try:
        process.kill()
    except OSError:
        pass


def _interrupt(outcome: Outcome) -> None:
    """Ctrl-C for one child: the local aiup and its group get SIGINT, as from the terminal."""
    process = outcome.process
    if process is None or process.poll() is not None:
        return
    try:
        if outcome.target.local and os.name != "nt":
            os.killpg(process.pid, signal.SIGINT)
        else:
            process.terminate()
    except OSError:
        pass


def _follow(outcome: Outcome, printer: _Printer, process: "subprocess.Popen[bytes]",
            reader: IO[bytes]) -> None:
    """Print the capture as the child writes it, until the child exits and it is read out."""
    pending = b""
    skipping = False           # inside a line that was already cut
    exited = False
    while True:
        if not exited and os.fstat(reader.fileno()).st_size > MAX_CAPTURE:
            outcome.flooded = True
            _stop(process, outcome.target.local)
            _emit(outcome, printer, "aiup fleet: stopped this computer's run, it wrote more than 64 MiB")
            return
        chunk = reader.read(65536)
        if chunk:
            lines = (pending + chunk).split(b"\n")
            pending = lines.pop()
            for raw in lines:
                if skipping:
                    skipping = False       # the end of the cut line
                    continue
                _show(outcome, printer, raw)
            if len(pending) > MAX_LINE + _REDACT_MARGIN:
                if not skipping:
                    _show(outcome, printer, pending)
                    skipping = True
                pending = b""
        elif exited:
            break
        elif process.poll() is not None:
            exited = True
        else:
            time.sleep(0.2)
    if pending and not skipping:
        _show(outcome, printer, pending)


def _open_private(path: Path) -> IO[bytes]:
    """Open a log for writing, readable only by this user, never through a symbolic link."""
    paths.refuse_symlink(path)
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_BINARY", 0)
    handle = os.open(str(path), flags, 0o600)
    try:
        if os.name != "nt":
            os.fchmod(handle, 0o600)       # a log left from an older run may be wider
        return os.fdopen(handle, "wb")
    except OSError:
        os.close(handle)
        raise


def _private_logs(logs: Path) -> None:
    """Create the fleet log folder, make it private, and drop old capture files."""
    paths.ensure_dir(logs)
    if os.name != "nt":
        try:
            if logs.stat().st_mode & 0o077:
                os.chmod(str(logs), 0o700)
        except OSError:
            pass
    for old in logs.glob(".capture-*.tmp"):
        # Left behind by a run that was killed; a capture in use is younger.
        try:
            if not old.is_symlink() and time.time() - old.stat().st_mtime > 3600:
                old.unlink()
        except OSError:
            pass


def _open_capture(logs: Path) -> Tuple[Path, IO[bytes], IO[bytes]]:
    """A private capture file in the log folder, open for the child and for reading."""
    handle, name = tempfile.mkstemp(prefix=".capture-", suffix=".tmp", dir=str(logs))
    capture = Path(name)
    try:
        writer = os.fdopen(handle, "wb")
    except OSError:
        os.close(handle)
        capture.unlink()
        raise
    try:
        reader = open(name, "rb")
    except OSError:
        writer.close()
        capture.unlink()
        raise
    return capture, writer, reader


# Held while a child starts and while Ctrl-C stops them, so none starts after.
_SPAWN = threading.Lock()


def _run_step(outcome: Outcome, printer: _Printer, logs: Path, step: Step, stop: threading.Event) -> int:
    """Run one aiup command for a computer and follow its output; returns its exit status."""
    # The child writes to a private capture file, never to a pipe: Windows
    # ssh.exe does not exit while its output is a pipe this process made. The
    # capture is read back line by line into the clean log, then deleted.
    try:
        capture, writer, reader = _open_capture(logs)
    except OSError as exc:
        _emit(outcome, printer, "could not open a capture file: " + _reason(exc))
        return EXIT_FAILED
    try:
        with writer, reader:
            with _SPAWN:
                if stop.is_set():
                    return EXIT_INTERRUPTED
                # On macOS and Linux the local aiup gets its own session, so a
                # flood stop can end its whole process tree. Like the remote
                # runs it then has no terminal: a prompt on /dev/tty fails
                # instead of waiting, and Ctrl-C reaches it through _interrupt.
                own_session = outcome.target.local and os.name != "nt"
                try:
                    process = subprocess.Popen(step.argv, stdin=subprocess.DEVNULL, stdout=writer,
                                               stderr=subprocess.STDOUT, start_new_session=own_session)
                except OSError as exc:
                    _emit(outcome, printer, "could not start: " + _reason(exc))
                    return 127
                outcome.process = process
            writer.close()
            _follow(outcome, printer, process, reader)
        return process.wait()
    finally:
        try:
            capture.unlink()
        except OSError:
            pass


def _run_one(outcome: Outcome, printer: _Printer, logs: Path, stop: threading.Event) -> None:
    target = outcome.target
    start = time.monotonic()
    log_path = logs / (_safe_name(target.label) + ".log")
    try:
        outcome.log_file = _open_private(log_path)
    except (OSError, AiupError) as exc:
        printer.line(target.label, "could not open its log: " + _reason(exc))
        outcome.code = EXIT_FAILED
        return
    outcome.log = log_path
    final, failed = EXIT_OK, ""
    try:
        for index, step in enumerate(target.steps):
            if index:
                _emit(outcome, printer, "aiup fleet: now `{}`".format(" ".join(["aiup"] + step.words)))
            outcome.step = step.word
            code = _run_step(outcome, printer, logs, step, stop)
            if step.word == "system" and code == 2 and outcome.no_system:
                code = EXIT_OK             # macOS has no aiup system: nothing to do there
            if code != EXIT_OK and final == EXIT_OK:
                final, failed = code, step.word
            # A later step runs after a failed one, but not when the computer
            # could not be reached, has no aiup, or the run was stopped.
            if (code in (127, 255, EXIT_INTERRUPTED) or code < 0 or outcome.not_found
                    or outcome.flooded or stop.is_set()):
                break
    finally:
        if outcome.log_file is not None:
            try:
                outcome.log_file.close()
            except OSError:
                pass
            outcome.log_file = None
    outcome.code, outcome.failed_step = final, failed
    outcome.seconds = time.monotonic() - start


def _duration(seconds: float) -> str:
    whole = int(seconds + 0.5)
    if whole < 60:
        return "{}s".format(whole)
    return "{}m{:02d}s".format(whole // 60, whole % 60)


def _describe(outcome: Outcome) -> str:
    code = outcome.code
    if code == 0:
        if outcome.no_system and [s.word for s in outcome.target.steps] == ["system"]:
            return "skipped: no aiup system"
        if outcome.sudo_deferred:
            return "deferred: sudo password"
        if outcome.deferred:
            return "done, some deferred"
        if outcome.no_system:
            return "done, no aiup system"
        return "done"
    if outcome.flooded:
        return "stopped: too much output"
    if not outcome.target.local and code == 255:
        return "could not connect over SSH"
    if code == 127 or outcome.not_found:
        return "aiup not found on its PATH"
    if code == EXIT_INTERRUPTED:
        return "stopped"
    if outcome.failed_step == "system" and outcome.too_old:
        return "aiup too old for fleet system"
    if outcome.failed_step == "system" and outcome.needs_auto:
        return "needs settings system auto"
    return "something failed (exit {})".format(code)


def run_targets(targets: Sequence[Target], logs: Path) -> List[Outcome]:
    """Run every target at once, streaming prefixed output.

    Ctrl-C stops the local run and every ssh. With no terminal on the other
    end, a remote aiup may keep going until it next writes or finishes.
    """
    _private_logs(logs)
    width = max(len(t.label) for t in targets)
    printer = _Printer(width)
    stop = threading.Event()
    outcomes = [Outcome(target=t) for t in targets]
    threads = [threading.Thread(target=_run_one, args=(o, printer, logs, stop), daemon=True) for o in outcomes]
    for thread in threads:
        thread.start()
    try:
        for thread in threads:
            while thread.is_alive():
                thread.join(0.2)
    except KeyboardInterrupt:
        with _SPAWN:
            stop.set()
            for outcome in outcomes:
                _interrupt(outcome)
        raise
    return outcomes


def build_targets(os_name: str, hosts: Sequence[str], runs: Sequence[Sequence[str]],
                  ssh: Optional[str]) -> Tuple[List[Target], List[str]]:
    """This computer first, then each listed host that is not this computer."""
    names = self_names(os_name, tailscale_status(os_name))
    local_label = ""
    remote: List[str] = []
    for host in hosts:
        if is_self(host, names, ssh):
            local_label = local_label or host
        else:
            remote.append(host)
    if not local_label:
        local_label = socket.gethostname().split(".")[0].lower() or "this-computer"
    targets = [Target(label=local_label, steps=[_step(w, local_argv(w)) for w in runs], local=True)]
    if remote and ssh is None:
        raise AiupError("ssh is not on PATH, so aiup fleet cannot reach the other computers")
    for host in remote:
        steps = [_step(w, [str(ssh)] + list(SSH_OPTIONS) + [host, "aiup"] + list(w)) for w in runs]
        targets.append(Target(label=host, steps=steps))
    return targets, remote


def _summary(outcomes: Sequence[Outcome], logs: Path) -> int:
    width = max(len(o.target.label) for o in outcomes)
    good = sum(1 for o in outcomes if o.code == 0)
    out = sys.stdout
    out.write("\naiup fleet: {} computer{}, {} done, {} not\n".format(
        len(outcomes), "" if len(outcomes) == 1 else "s", good, len(outcomes) - good))
    for outcome in outcomes:
        note = "  reboot needed" if outcome.reboot else ""
        note += " (this computer)" if outcome.target.local else ""
        out.write("  {:<{w}}  {:<28} {:>7}{}\n".format(outcome.target.label, _describe(outcome),
                                                      _duration(outcome.seconds), note, w=width))
    out.write("Full output for each computer: {}\n".format(logs))
    if any(o.code == 255 and not o.target.local for o in outcomes):
        out.write("A host that could not connect needs key-based SSH that works with "
                  "`ssh HOST aiup version` (no password or host-key prompt).\n")
    if any(o.code != 0 and o.failed_step == "system" and o.too_old for o in outcomes):
        out.write("A computer that says \"aiup too old for fleet system\" has an aiup from before "
                  "fleet system. Update aiup on that computer, or run aiup system there.\n")
    if any(o.code != 0 and o.failed_step == "system" and o.needs_auto and not o.too_old for o in outcomes):
        out.write("A computer that says \"needs settings system auto\" has an older aiup. "
                  "Update aiup there, or run aiup system on that computer.\n")
    if any(o.reboot for o in outcomes):
        out.write("aiup fleet never restarts a computer. Restart the ones that need it when it suits you.\n")
    out.flush()
    return EXIT_OK if good == len(outcomes) else EXIT_FAILED


def run_fleet(args: "Args", os_name: str) -> int:
    """aiup fleet [COMMAND]: run on this computer and every listed host."""
    path = fleet_file(os_name)
    hosts = read_hosts(path)
    ssh = shutil.which("ssh")
    runs = remote_runs(args)
    targets, remote = build_targets(os_name, hosts, runs, ssh)
    if not remote:
        sys.stdout.write("aiup fleet: no other computers are listed in {}\n"
                         "Add some with aiup fleet add HOST..., or aiup fleet discover with Tailscale. "
                         "Running here only.\n\n".format(path))
    logs = log_dir(os_name)
    shown = ", then ".join("`" + " ".join(["aiup"] + words) + "`" for words in runs)
    sys.stdout.write("aiup fleet: running {} on {}\n".format(
        shown, ", ".join(t.label for t in targets)))
    sys.stdout.flush()
    outcomes = run_targets(targets, logs)
    return _summary(outcomes, logs)


# ----- list, add, remove -----------------------------------------------------------


def list_hosts(os_name: str) -> int:
    path = fleet_file(os_name)
    hosts = read_hosts(path)
    ssh = shutil.which("ssh")
    names = self_names(os_name, tailscale_status(os_name))
    out = sys.stdout
    out.write("Fleet list: {}\n".format(path))
    if not hosts:
        out.write("  (empty) aiup fleet runs on this computer only.\n"
                  "  Add hosts with aiup fleet add HOST..., or aiup fleet discover with Tailscale.\n")
        return EXIT_OK
    for host in hosts:
        out.write("  {}{}\n".format(host, "  (this computer)" if is_self(host, names, ssh) else ""))
    return EXIT_OK


def add_command(os_name: str, words: Sequence[str]) -> int:
    hosts = [check_host(word) for word in words]
    path = fleet_file(os_name)
    added = add_hosts(path, hosts)
    for host in hosts:
        sys.stdout.write("{} {}\n".format("added" if host in added else "already listed:", host))
    if added:
        sys.stdout.write("Saved in {}. Check each with: ssh HOST aiup version\n".format(path))
    return EXIT_OK


def remove_command(os_name: str, words: Sequence[str]) -> int:
    hosts = [check_host(word) for word in words]
    removed = {host.lower() for host in remove_hosts(fleet_file(os_name), hosts)}
    status = EXIT_OK
    for host in hosts:
        if host.lower() in removed:
            sys.stdout.write("removed {}\n".format(host))
        else:
            sys.stdout.write("not listed: {}\n".format(host))
            status = EXIT_FAILED
    return status


# ----- discover --------------------------------------------------------------------


# What may show of a Tailscale owner's login name.
_OWNER_DROP = re.compile(r"[^A-Za-z0-9._@+-]")


@dataclass
class Peer:
    """An online tailnet computer and what it said over SSH."""

    short: str
    fqdn: str
    os: str
    owner: str = ""         # the owner's Tailscale login
    answer: str = ""        # the host name that answered, short or full
    version: str = ""
    replied: bool = False   # aiup version exited 0 there


def _owner_login(status: Dict[str, object], user_id: object) -> str:
    users = status.get("User")
    user = users.get(str(user_id)) if isinstance(users, dict) else None
    login = user.get("LoginName") if isinstance(user, dict) else None
    if not isinstance(login, str):
        return "unknown"
    return _OWNER_DROP.sub("", _clean(login))[:64] or "unknown"


def _tagged(node: object) -> bool:
    """Whether a tailnet node has Tailscale tags (tagged nodes have no person as owner)."""
    return isinstance(node, dict) and bool(node.get("Tags"))


def self_tagged(status: Dict[str, object]) -> bool:
    """Whether this computer has Tailscale tags, so it has no owner to match."""
    return _tagged(status.get("Self"))


def tailnet_peers(status: Dict[str, object], all_owners: bool = False) -> Tuple[List[Peer], int]:
    """Online Linux, macOS and Windows peers, by name, and how many were left out.

    Only peers owned by the same Tailscale user as this computer, not shared in
    from another tailnet and without tags, count unless all_owners is set. A
    tagged computer matches no owner, so then only all_owners lists anything.
    """
    found: List[Peer] = []
    left_out = 0
    me = status.get("Self")
    my_user = me.get("UserID") if isinstance(me, dict) and not _tagged(me) else None
    raw = status.get("Peer")
    values = raw.values() if isinstance(raw, dict) else []
    for peer in values:
        if not isinstance(peer, dict) or not peer.get("Online"):
            continue
        system = str(peer.get("OS", ""))
        if system.lower() not in ("linux", "macos", "windows"):
            continue
        user_id = peer.get("UserID")
        mine = (my_user is not None and user_id == my_user and not peer.get("ShareeNode")
                and not _tagged(peer))
        if not mine and not all_owners:
            left_out += 1
            continue
        fqdn = str(peer.get("DNSName", "")).rstrip(".")
        short = fqdn.split(".")[0] if fqdn else str(peer.get("HostName", ""))
        short = short.lower()
        if HOST_RE.match(short):
            found.append(Peer(short=short, fqdn=fqdn if HOST_RE.match(fqdn) else "", os=system,
                              owner=_owner_login(status, user_id)))
    return sorted(found, key=lambda p: p.short), left_out


def _probe(ssh: str, peer: Peer) -> Peer:
    """Ask the peer for aiup version, by short name and then by full name."""
    for name in (peer.short, peer.fqdn):
        if not name:
            continue
        # A temporary file, not a pipe: see _run_step.
        try:
            with tempfile.TemporaryFile() as out:
                done = subprocess.run([ssh] + list(PROBE_OPTIONS) + [name, "aiup", "version"],
                                      stdin=subprocess.DEVNULL, stdout=out,
                                      stderr=subprocess.DEVNULL, timeout=60, check=False)
                out.seek(0)
                text = out.read(65536).decode("utf-8", "replace")
        except (OSError, subprocess.SubprocessError):
            continue
        if done.returncode == 255:
            continue
        lines = [_clean(x).strip() for x in text.splitlines()]
        lines = [x for x in lines if x]
        peer.answer = name
        peer.replied = done.returncode == 0
        match = _VERSION_LINE.match(lines[-1]) if peer.replied and lines else None
        if match:
            peer.version = match.group(1)
        return peer
    return peer


def _peer_state(peer: Peer) -> str:
    if peer.version:
        return "aiup " + peer.version
    if peer.replied:
        return "answered, no aiup version"
    if peer.answer:
        return "SSH works, no aiup"
    return "SSH did not connect"


def discover(os_name: str, add_all: bool, all_owners: bool = False) -> int:
    status = tailscale_status(os_name)
    if status is None:
        raise AiupError("aiup fleet discover needs Tailscale installed and running. Without it, "
                        "add hosts by name: aiup fleet add HOST...")
    ssh = shutil.which("ssh")
    if ssh is None:
        raise AiupError("ssh is not on PATH")
    peers, left_out = tailnet_peers(status, all_owners)
    if left_out and not all_owners and self_tagged(status):
        sys.stdout.write("This computer has Tailscale tags, so it has no owner to match and every "
                         "other computer was left out ({}). aiup fleet discover --all-owners lists "
                         "them.\n".format(left_out))
    elif left_out:
        sys.stdout.write("Left out {} tailnet computer{} owned by someone else, shared with you or "
                         "tagged. aiup fleet discover --all-owners lists them too.\n".format(
                             left_out, "" if left_out == 1 else "s"))
    if not peers:
        sys.stdout.write("No other Linux, macOS or Windows computers{} are online on this tailnet.\n"
                         .format("" if all_owners else " of yours"))
        return EXIT_OK
    sys.stdout.write("Asking {} tailnet computer{} for `aiup version` over SSH...\n".format(
        len(peers), "" if len(peers) == 1 else "s"))
    sys.stdout.flush()
    with ThreadPoolExecutor(max_workers=min(8, len(peers))) as pool:
        peers = list(pool.map(lambda p: _probe(ssh, p), peers))
    path = fleet_file(os_name)
    listed = {h.lower() for h in read_hosts(path)}
    width = max(len(p.short) for p in peers)
    owner_width = max(len(p.owner) for p in peers)
    addable: List[str] = []
    for peer in peers:
        state = _peer_state(peer)
        is_listed = peer.short in listed or (peer.fqdn and peer.fqdn.lower() in listed)
        if is_listed:
            state += ", listed"
        elif peer.version:
            addable.append(peer.answer)
        owner = "  {:<{ow}}".format(peer.owner, ow=owner_width) if all_owners else ""
        sys.stdout.write("  {:<{w}}  {:<8}{} {}\n".format(peer.short, peer.os, owner, state, w=width))
    if not addable:
        sys.stdout.write("Nothing new to add.\n")
        return EXIT_OK
    if not add_all:
        if not (sys.stdin.isatty() and sys.stdout.isatty()):
            sys.stdout.write("Add them with aiup fleet discover --add, or aiup fleet add {}\n"
                             .format(" ".join(addable)))
            return EXIT_OK
        try:
            answer = input("Add {} to the fleet list? [y/N] ".format(", ".join(addable)))
        except EOFError:
            answer = ""
        if answer.strip().lower() not in ("y", "yes"):
            sys.stdout.write("Nothing changed.\n")
            return EXIT_OK
    added = add_hosts(path, addable)
    sys.stdout.write("Added {} to {}\n".format(", ".join(added) or "nothing", path))
    return EXIT_OK


# ----- entry -----------------------------------------------------------------------


def run(args: "Args", ctx: object = None) -> int:
    """Dispatch aiup fleet's subcommands."""
    os_name = args.os_name
    sub = args.subcommand or "update"
    if sub == "list":
        return list_hosts(os_name)
    if sub == "add":
        return add_command(os_name, args.words)
    if sub == "remove":
        return remove_command(os_name, args.words)
    if sub == "discover":
        return discover(os_name, args.fleet_add, getattr(args, "fleet_all_owners", False))
    return run_fleet(args, os_name)

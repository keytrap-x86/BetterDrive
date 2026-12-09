"""BetterDrive extension for GNOME Files (Nautilus) via nautilus-python.

Provides a BetterDrive context submenu and non-blocking sync status emblems
(cloud-only, cached, syncing) by querying BetterDrive's per-user Unix socket.
Never opens or reads file contents, and fails softly when optional Python GI
bindings are unavailable.
"""

import json
import os
import shutil
import socket
import subprocess
import tempfile
import time

try:
    import gi

    try:
        gi.require_version("Nautilus", "4.0")
    except ValueError:
        gi.require_version("Nautilus", "3.0")
    from gi.repository import GObject, Nautilus
except Exception:
    GObject = None
    Nautilus = None

_EMBLEMS = {
    "cloud": "emblem-downloads",
    "cached": "emblem-default",
    "syncing": "emblem-synchronizing",
}

_ACTIONS = [
    ("Share", "--share", False),
    ("Copy link", "--copy-link", False),
    ("Manage access", "--manage-access", False),
    ("View online", "--view-online", False),
    ("Version history", "--version-history", True),
    ("Free up space", "--free-file", True),
]

_SOCKET_TIMEOUT = 0.1
_RETRY_BACKOFF = 5.0
_last_connect_failure = 0.0


def _socket_path():
    runtime = os.environ.get("XDG_RUNTIME_DIR")
    if runtime:
        return os.path.join(runtime, "betterdrive.sock")
    data_home = os.environ.get("XDG_DATA_HOME") or os.path.join(
        os.path.expanduser("~"), ".local", "share"
    )
    candidate = os.path.join(data_home, "BetterDrive", "betterdrive.sock")
    if os.path.exists(candidate):
        return candidate
    user = "".join(
        c for c in os.environ.get("USER", "user") if c.isalnum() or c in "-_"
    ) or "user"
    return os.path.join(tempfile.gettempdir(), f"betterdrive-{user}", "betterdrive.sock")


def _app_binary():
    local_bin = os.path.join(os.path.expanduser("~"), ".local", "bin", "betterdrive-app")
    if os.path.isfile(local_bin) and os.access(local_bin, os.X_OK):
        return local_bin
    return shutil.which("betterdrive-app") or "betterdrive-app"


def query_status(path):
    """Query non-hydrating sync status from BetterDrive's Unix socket."""
    global _last_connect_failure
    if not path:
        return "none"
    now = time.monotonic()
    if _last_connect_failure and (now - _last_connect_failure) < _RETRY_BACKOFF:
        return "none"
    sock_path = _socket_path()
    if not os.path.exists(sock_path):
        _last_connect_failure = now
        return "none"
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(_SOCKET_TIMEOUT)
            sock.connect(sock_path)
            payload = (json.dumps({"op": "status", "path": path}) + "\n").encode("utf-8")
            sock.sendall(payload)
            chunks = []
            total = 0
            while total < 8192:
                data = sock.recv(1024)
                if not data:
                    break
                nl = data.find(b"\n")
                if nl != -1:
                    chunks.append(data[:nl])
                    break
                chunks.append(data)
                total += len(data)
        reply = json.loads(b"".join(chunks).decode("utf-8"))
        _last_connect_failure = 0.0
        return reply.get("ok", {}).get("status", "none")
    except Exception:
        _last_connect_failure = now
        return "none"


def _run_action(flag, path):
    try:
        subprocess.Popen(
            [_app_binary(), flag, path],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
    except Exception:
        pass


def _local_path(file_info):
    try:
        if file_info.get_uri_scheme() != "file":
            return None
        location = file_info.get_location()
        return location.get_path() if location is not None else None
    except Exception:
        return None


if GObject is not None and Nautilus is not None:

    class BetterDriveNautilusExtension(
        GObject.GObject, Nautilus.MenuProvider, Nautilus.InfoProvider
    ):
        def update_file_info(self, file_info):
            try:
                path = _local_path(file_info)
                if not path:
                    return
                status = query_status(path)
                emblem = _EMBLEMS.get(status)
                if emblem:
                    file_info.add_emblem(emblem)
            except Exception:
                pass

        def get_file_items(self, *args):
            try:
                files = args[-1] if args else []
                if len(files) != 1:
                    return []
                file_info = files[0]
                path = _local_path(file_info)
                if not path:
                    return []
                status = query_status(path)
                if status == "none":
                    return []

                is_dir = False
                try:
                    is_dir = bool(file_info.is_directory())
                except Exception:
                    pass

                top = Nautilus.MenuItem(
                    name="BetterDrive::Submenu",
                    label="BetterDrive",
                    tip="BetterDrive actions",
                )
                submenu = Nautilus.Menu()
                top.set_submenu(submenu)

                for idx, (label, flag, files_only) in enumerate(_ACTIONS):
                    if is_dir and files_only:
                        continue
                    item = Nautilus.MenuItem(
                        name=f"BetterDrive::Action{idx}",
                        label=label,
                        tip=label,
                    )
                    item.connect(
                        "activate",
                        lambda _menu, f=flag, p=path: _run_action(f, p),
                    )
                    submenu.append_item(item)

                return [top]
            except Exception:
                return []

#!/usr/bin/env python3
"""Exercise a disposable Windows Session 0 Vanora service from a real desktop.

Run fixture from the unlocked desktop as its ordinary user. Run verify from an
administrator console against a dedicated SCM service that runs the unpacked
Vanora with OpenAI Responses pointed at http://127.0.0.1:<provider-port>/v1 and
credentials set to vanora-local-desktop-smoke. Configure the service workspace's
test desktop with windowsPipe matching the fixture's name, SID and session ID.
Before verify, start the disposable service with its unique service SID enabled.
An SCM-aware wrapper starts the unpacked 'vanora serve' as its session 0 child.
The operator provisions the service settings, owner token, and workspace.
When verify prints the focus prompt, bring the fixture to the foreground and
leave it there until the check completes.
Verify terminates the attested Vanora runtime during a native key hold.
Use an isolated VM and Python with Tk support. Run each mode with --help for
its arguments.
"""

import argparse
import csv
import ctypes
import errno
from hashlib import sha256
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import threading
import time
from urllib.parse import urlencode
from urllib.request import ProxyHandler, Request, build_opener
from uuid import uuid4

sys.dont_write_bytecode = True

from installed_provider_smoke import (
    ProviderHandler, Smoke, input_images, require, responses_event_stream, tool_output, tool_result,
    verify_png,
)


# The desktop app records these events independently of the service and bridge.
HOLD_MS = 8000
SWATCHES = ("#e03054", "#34d759", "#3271e2", "#efbc2d")
CLIENT_ACCESS = 0x00120083
PIPE_DENIAL = {5, 109, 232, 233}
FOREGROUND_REQUEST = "foreground-request"
FOREGROUND_READY = "foreground-ready"


def session_id(pid):
    result = ctypes.c_ulong()
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    if not kernel.ProcessIdToSessionId(pid, ctypes.byref(result)):
        raise ctypes.WinError(ctypes.get_last_error())
    return result.value


def run_probe(pipe_name):
    import msvcrt
    from ctypes import wintypes

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    create = kernel.CreateFileW
    create.argtypes = (wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p,
                       wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE)
    create.restype = wintypes.HANDLE
    path = rf"\\.\pipe\Vanora.ComputerUse-v1.{pipe_name}"
    deadline = time.monotonic() + 3
    while True:
        handle = create(path, CLIENT_ACCESS, 0, None, 3, 0x00110000, None)
        if handle != ctypes.c_void_p(-1).value:
            break
        code = ctypes.get_last_error()
        if code in PIPE_DENIAL:
            return
        if code != 2 or time.monotonic() >= deadline:
            raise ctypes.WinError(code)
        time.sleep(0.05)

    try:
        flags = os.O_RDWR | os.O_BINARY
        with os.fdopen(msvcrt.open_osfhandle(handle, flags), "r+b", buffering=0) as connection:
            connection.write(b'{"id":1,"command":{"type":"hello","version":7}}\n')
            head = connection.read(1)
    except OSError as error:
        if getattr(error, "winerror", None) in PIPE_DENIAL or error.errno == errno.EPIPE:
            return
        raise
    require(not head, "The ordinary interactive principal received desktop protocol bytes")


def write_json(path, value):
    with path.open("x", encoding="utf-8") as output:
        json.dump(value, output, indent=2)
        output.write("\n")


def run_fixture(args):
    import tkinter
    from ctypes import wintypes

    binary = args.vanora.resolve(strict=True)
    args.evidence_dir.mkdir(parents=True, exist_ok=True)
    identity = (args.evidence_dir / "interactive.json").resolve()
    events = args.evidence_dir / "native-key-events.jsonl"
    stop = args.evidence_dir / "close-fixture"
    focus_request = args.evidence_dir / FOREGROUND_REQUEST
    focus_ready = args.evidence_dir / FOREGROUND_READY
    require(not any(path.exists() for path in [identity, events, stop, focus_request, focus_ready]),
            "Use a fresh evidence directory")
    desktop_session = session_id(os.getpid())
    require(desktop_session != 0, "Run fixture from the unlocked Windows desktop")
    sid_row = subprocess.check_output(
        ["whoami.exe", "/user", "/fo", "csv", "/nh"], text=True, timeout=5
    )
    _, user_sid = next(csv.reader(sid_row.strip().splitlines()))
    title = f"Vanora service bridge smoke {uuid4()}"

    with (args.evidence_dir / "interactive-helper.log").open("xb") as log:
        listener = subprocess.Popen(
            [str(binary), "computer-use", "listen", "--name", args.pipe_name,
             "--runtime-sid", args.runtime_sid, "--runtime-session", "0", "--allow-control"],
            stdin=subprocess.DEVNULL, stdout=log, stderr=log,
        )
        try:
            # The probe is bounded even when a regression leaves a pipe open.
            subprocess.run(
                [sys.executable, str(Path(__file__).resolve()), "probe", "--pipe-name", args.pipe_name],
                stdin=subprocess.DEVNULL, timeout=7, check=True,
            )
            require(listener.poll() is None, "The installed desktop listener exited")
            window = tkinter.Tk()
            window.title(title)
            window.resizable(False, False)
            canvas = tkinter.Canvas(window, width=420, height=320, highlightthickness=0)
            canvas.pack()
            for index, color in enumerate(SWATCHES):
                x, y = (index % 2) * 210, (index // 2) * 160
                canvas.create_rectangle(x, y, x + 210, y + 160, fill=color, width=0)
            pressed = False
            user32 = ctypes.WinDLL("user32", use_last_error=True)
            user32.GetAncestor.argtypes = (wintypes.HWND, wintypes.UINT)
            user32.GetAncestor.restype = wintypes.HWND
            user32.GetForegroundWindow.argtypes = ()
            user32.GetForegroundWindow.restype = wintypes.HWND
            with events.open("x", encoding="utf-8") as key_log:
                def on_key(event):
                    nonlocal pressed
                    down = event.type == tkinter.EventType.KeyPress
                    if pressed != down:
                        pressed = down
                        key_log.write(json.dumps({"key": "f2-down" if down else "f2-up",
                                                  "monotonicNs": time.monotonic_ns()}) + "\n")
                        key_log.flush()

                def poll():
                    if stop.exists() or listener.poll() is not None:
                        window.destroy()
                        return
                    if focus_request.is_file():
                        foreground = user32.GetForegroundWindow() == hwnd
                        if foreground and not focus_ready.is_file():
                            focus_ready.touch(exist_ok=False)
                        elif not foreground:
                            focus_ready.unlink(missing_ok=True)
                    window.after(100, poll)

                window.bind("<KeyPress-F2>", on_key)
                window.bind("<KeyRelease-F2>", on_key)
                window.update()
                # Tk's window ID can refer to its client child window.
                hwnd = user32.GetAncestor(window.winfo_id(), 2)  # GA_ROOT
                require(hwnd, "Could not identify the fixture's native top-level window")
                canvas.focus_force()
                write_json(identity, {
                    "helperPid": listener.pid, "helperSession": session_id(listener.pid),
                    "fixturePid": os.getpid(), "fixtureSession": desktop_session,
                    "helperSid": user_sid, "runtimeSid": args.runtime_sid, "pipeName": args.pipe_name,
                    "title": title, "ordinaryPeerDenied": True,
                })
                print(f"Leave {title!r} visible and focused for the service check.", flush=True)
                window.after(100, poll)
                window.mainloop()
        finally:
            if listener.poll() is None:
                listener.terminate()
                listener.wait(timeout=5)
            focus_ready.unlink(missing_ok=True)


class BridgeSmoke(Smoke):
    def __init__(self, environment, window, focus_ready):
        super().__init__(environment, window)
        self.focus_ready = focus_ready
        self.launch_error = None

    def response(self, request):
        action = self.respond(request)
        tool = "process" if self.turn == 4 else "computer_use"
        return responses_event_stream(self.turn, action, tool)

    def respond(self, request):
        # The provider fixture's first turn verifies the schema of the exact runtime.
        if self.turn == 0:
            return {**super().respond(request), "access": "control"}
        self.turn += 1
        items = request["input"]
        if self.turn == 5:
            text, images = tool_output(items, 4)
            prefix = "tool error: "
            require(isinstance(text, str) and text.startswith(prefix) and not images,
                    "The registered desktop launch did not return a structured error")
            self.launch_error = json.loads(text.removeprefix(prefix))["error"]["code"]
            require(self.launch_error == "capability_unavailable",
                    "The service did not report that the registered desktop lacks a launcher")
            require(self.focus_ready.is_file(), "The fixture lost foreground before the F2 hold")
            return {"action": "act", "desktopSessionId": self.lease, "frameId": self.frame["frameId"],
                    "actions": [{"type": "keypress", "key": "F2", "holdMs": HOLD_MS}],
                    "observeAfter": False}
        result, images = tool_result(items, self.turn - 1)
        if self.turn == 2:
            session = result["session"]
            require(session["state"] == "active" and session["access"] == "control"
                    and session["scope"]["kind"] == "test_desktop",
                    "The service did not open the configured interactive test desktop")
            self.lease = session["desktopSessionId"]
            return {"action": "targets", "desktopSessionId": self.lease}
        if self.turn == 3:
            matches = [target for target in result["targets"]
                       if target["title"] == self.window and target["kind"] == "window"]
            require(len(matches) == 1, "Service did not see the exact interactive fixture window")
            self.target = matches[0]
            return {"action": "select", "desktopSessionId": self.lease, "targetId": self.target["id"]}
        if self.turn == 4:
            session = result["session"]
            require(session["desktopSessionId"] == self.lease and session["target"] == self.target,
                    "The service did not select the interactive fixture window")
            require(session["capabilities"]["keyboard"], "The listener did not grant keyboard control")
            require(len(images) == 1 and list(input_images(items)) == images,
                    "The service model did not receive exactly the selected frame")
            self.frame = result["frame"]
            self.png = verify_png(images[0], self.frame)
            require(375 <= self.frame["width"] <= 1000 and 280 <= self.frame["height"] <= 1000,
                    "The captured frame does not have the expected fixture window bounds")
            require(any(tool.get("name") == "process" for tool in request["tools"]),
                    "The model did not receive the process tool")
            return {"action": "start", "desktopSessionId": self.lease,
                    "command": "echo Vanora desktop launch fixture"}
        raise ValueError("The service stayed connected after the native F2 hold began")


def process_attestation(name, info):
    script = r"""
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$ErrorActionPreference = 'Stop'
$service = Get-CimInstance Win32_Service | Where-Object Name -CEQ $env:VANORA_BRIDGE_SERVICE
if ($null -eq $service -or $service.State -ne 'Running') { throw 'The specified SCM service is not running' }
$account = [Security.Principal.NTAccount]::new("NT SERVICE\$($service.Name)")
$serviceSid = $account.Translate([Security.Principal.SecurityIdentifier]).Value
$helper = Get-CimInstance Win32_Process -Filter "ProcessId = $([int]$env:VANORA_BRIDGE_HELPER_PID)"
$helperOwner = Invoke-CimMethod -InputObject $helper -MethodName GetOwnerSid
if ($helperOwner.ReturnValue -ne 0) { throw 'Could not verify the interactive helper SID' }
$processes = @(Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,SessionId,ExecutablePath,CreationDate)
[pscustomobject]@{ servicePid = $service.ProcessId; serviceSid = $serviceSid; helperSid = $helperOwner.Sid; processes = $processes } | ConvertTo-Json -Depth 3 -Compress
"""
    result = subprocess.check_output(
        ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", script], timeout=15,
        encoding="utf-8", env={**os.environ, "VANORA_BRIDGE_SERVICE": name,
                               "VANORA_BRIDGE_HELPER_PID": str(info["helperPid"])},
    )
    data = json.loads(result)
    rows = {row["ProcessId"]: row for row in data["processes"]}
    service_pid = data["servicePid"]
    require(data["serviceSid"] == info["runtimeSid"], "The pipe allowlist does not match this SCM service SID")
    require(data["helperSid"] == info["helperSid"], "The on-disk fixture did not identify the live helper SID")
    require(rows[service_pid]["SessionId"] == 0, "SCM service did not run in session 0")
    helper = rows[info["helperPid"]]
    require(helper["SessionId"] != 0 and helper["SessionId"] == info["helperSession"]
            and helper["SessionId"] == rows[info["fixturePid"]]["SessionId"],
            "The helper and native fixture must share the same interactive session")
    descendants = {service_pid}
    while True:
        next_generation = {pid for pid, row in rows.items() if row["ParentProcessId"] in descendants}
        if next_generation <= descendants:
            break
        descendants.update(next_generation)
    return service_pid, [rows[pid] for pid in descendants], helper


def verify_runtime_command(pid, kernel):
    script = r"""
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$ErrorActionPreference = 'Stop'
(Get-CimInstance Win32_Process -Filter "ProcessId = $([int]$env:VANORA_BRIDGE_PID)").CommandLine
"""
    command = subprocess.check_output(
        ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", script], timeout=10,
        encoding="utf-8", env={**os.environ, "VANORA_BRIDGE_PID": str(pid)},
    ).strip()
    # Windows interprets command line quoting differently from POSIX shlex.
    shell = ctypes.WinDLL("shell32", use_last_error=True)
    shell.CommandLineToArgvW.argtypes = (ctypes.c_wchar_p, ctypes.POINTER(ctypes.c_int))
    shell.CommandLineToArgvW.restype = ctypes.POINTER(ctypes.c_wchar_p)
    count = ctypes.c_int()
    arguments = shell.CommandLineToArgvW(command, ctypes.byref(count))
    if not arguments:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        require(count.value >= 2 and arguments[1] == "serve",
                "The attested runtime did not run the normal installed 'vanora serve' entry point")
    finally:
        kernel.LocalFree.argtypes = (ctypes.c_void_p,)
        kernel.LocalFree(ctypes.cast(arguments, ctypes.c_void_p))


def verify_swatches(screenshot):
    script = r"""
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$bitmap = [System.Drawing.Bitmap]::new($env:VANORA_BRIDGE_SMOKE_FRAME)
try {
    $targets = @('#e03054', '#34d759', '#3271e2', '#efbc2d')
    for ($index = 0; $index -lt $targets.Count; $index++) {
        $x = [int]($bitmap.Width * $(if ($index % 2) { .75 } else { .25 }))
        $y = [int]($bitmap.Height * $(if ($index -gt 1) { .75 } else { .25 }))
        $actual = $bitmap.GetPixel($x, $y)
        $expected = [System.Drawing.ColorTranslator]::FromHtml($targets[$index])
        if ([Math]::Abs($actual.R - $expected.R) -gt 5 -or
            [Math]::Abs($actual.G - $expected.G) -gt 5 -or
            [Math]::Abs($actual.B - $expected.B) -gt 5) {
            throw "The selected desktop capture does not show native fixture swatch $index"
        }
    }
} finally {
    $bitmap.Dispose()
}
"""
    subprocess.run(
        ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", script],
        env={**os.environ, "VANORA_BRIDGE_SMOKE_FRAME": str(screenshot)}, timeout=15, check=True,
    )


def wait_for(predicate, seconds, message):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.03)
    raise ValueError(message)


def wait_for_foreground(directory, title):
    ready = directory / FOREGROUND_READY
    require(not ready.exists(), "The foreground ready marker is stale")
    (directory / FOREGROUND_REQUEST).touch(exist_ok=False)
    print(f"Bring {title!r} to the foreground and leave it there for the service check.", flush=True)
    wait_for(ready.is_file, 30, "The interactive fixture did not confirm foreground focus")


def key_events(path):
    complete, _, _partial = path.read_text(encoding="utf-8").rpartition("\n")
    return [json.loads(line) for line in complete.splitlines()]


def run_verify(args):
    directory = args.evidence_dir.resolve()
    info = json.loads((directory / "interactive.json").read_text(encoding="utf-8"))
    require(info["ordinaryPeerDenied"], "The ordinary user pipe identity was not denied")
    require(args.terminate_disposable_runtime, "Confirm the dedicated service runtime can be forcibly stopped")
    binary = args.vanora.resolve(strict=True)
    token = args.token_file.read_text(encoding="utf-8").strip()
    require(token, "The service owner token file is empty")
    events = directory / "native-key-events.jsonl"
    require(not key_events(events), "The native key fixture has already been exercised")

    svc_pid, processes, helper = process_attestation(args.service_name, info)
    require(Path(helper["ExecutablePath"]).samefile(binary),
            "The desktop helper is not the passed installed executable")
    runtimes = [row for row in processes if row["SessionId"] == 0 and row["ExecutablePath"]
                and Path(row["ExecutablePath"]).is_file() and Path(row["ExecutablePath"]).samefile(binary)]
    require(len(runtimes) == 1, "Expected one exact installed Vanora runtime under the SCM service")
    runtime_pid = runtimes[0]["ProcessId"]
    PROCESS_TERMINATE, PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZE = 1, 0x1000, 0x00100000
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.OpenProcess.argtypes = (ctypes.c_ulong, ctypes.c_int, ctypes.c_ulong)
    kernel.OpenProcess.restype = ctypes.c_void_p
    kernel.QueryFullProcessImageNameW.argtypes = (
        ctypes.c_void_p, ctypes.c_ulong, ctypes.c_wchar_p, ctypes.POINTER(ctypes.c_ulong),
    )
    kernel.TerminateProcess.argtypes = (ctypes.c_void_p, ctypes.c_uint)
    kernel.CloseHandle.argtypes = (ctypes.c_void_p,)
    kernel.WaitForSingleObject.argtypes = (ctypes.c_void_p, ctypes.c_uint)
    runtime_handle = kernel.OpenProcess(
        PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, False, runtime_pid,
    )
    if not runtime_handle:
        raise ctypes.WinError(ctypes.get_last_error())

    local = build_opener(ProxyHandler({}))
    endpoint = f"http://127.0.0.1:{args.server_port}"

    def request(method, path, body=None):
        encoded = json.dumps(body).encode() if body is not None else None
        headers = {"Authorization": f"Bearer {token}", "Content-Type": "application/json"}
        with local.open(Request(endpoint + path, encoded, headers, method=method), timeout=5) as response:
            return json.load(response)

    smoke = BridgeSmoke(args.environment, info["title"], directory / FOREGROUND_READY)
    task = str(uuid4())
    try:
        # Check the opened process object before sending any request that would
        # lead to termination. Later actions hold this handle rather than a PID.
        image = ctypes.create_unicode_buffer(32768)
        size = ctypes.c_ulong(len(image))
        if not kernel.QueryFullProcessImageNameW(runtime_handle, 0, image, ctypes.byref(size)):
            raise ctypes.WinError(ctypes.get_last_error())
        second_service, second_processes, _ = process_attestation(args.service_name, info)
        require(Path(image.value).samefile(binary) and second_service == svc_pid
                and runtimes[0] in second_processes,
                "The service runtime identity changed after opening its process handle")
        verify_runtime_command(runtime_pid, kernel)

        workspace = args.workspace.resolve(strict=True)
        with ThreadingHTTPServer(("127.0.0.1", args.provider_port), ProviderHandler) as server:
            server.smoke = smoke
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            attempted_task = False
            try:
                version = request("GET", "/v2/host-task-version?" + urlencode({"workspace": str(workspace)}))
                wait_for_foreground(directory, info["title"])
                attempted_task = True
                request("PUT", f"/v2/host-tasks/{task}", {
                    "sourceSessionId": str(uuid4()), "sourceHost": "windows-service-bridge-smoke",
                    "workspace": str(workspace), "workingDirectory": "",
                    "task": "Exercise the visible isolated desktop fixture.",
                    "version": version, "trustWorkspace": False,
                })

                def held():
                    require(smoke.failure is None, smoke.failure)
                    keys = key_events(events)
                    require(not keys or keys[0]["key"] == "f2-down", "Unexpected native F2 event sequence")
                    return keys[0]["monotonicNs"] if keys else None

                began = wait_for(held, 25, "The interactive fixture did not receive the service's F2 down")
                require(smoke.turn == 5 and smoke.png is not None and smoke.launch_error is not None,
                        "The service screenshot and launch check must precede F2")
                require((time.monotonic_ns() - began) < 1_500_000_000,
                        "The fixture reported F2 too late to verify disconnect cleanup")
                if not kernel.TerminateProcess(runtime_handle, 1):
                    raise ctypes.WinError(ctypes.get_last_error())
                require(kernel.WaitForSingleObject(runtime_handle, 2000) == 0,
                        "The disposable service runtime did not exit")
                wait_for(lambda: len(key_events(events)) >= 2, 3, "No native F2 up after service disconnect")
                keys = key_events(events)
                require([event["key"] for event in keys] == ["f2-down", "f2-up"],
                        "The native fixture did not report exactly one F2 down/up pair")
                elapsed = (keys[1]["monotonicNs"] - began) / 1_000_000
                require(0 < elapsed < HOLD_MS / 2, f"F2 was released too late ({elapsed:.0f} ms)")
                require(session_id(info["helperPid"]) == info["helperSession"],
                        "The interactive listener disappeared with the disposable service")
            finally:
                # A failure before the forced exit can leave the real task
                # running. Let its grant settle before closing the fixture.
                if attempted_task and kernel.WaitForSingleObject(runtime_handle, 0) != 0:
                    try:
                        path = f"/v2/host-tasks/{task}"
                        request("DELETE", path)
                        wait_for(lambda: request("GET", path)["status"] in
                                 ("cancelled", "completed", "failed", "interrupted"),
                                 10, "The running desktop fixture task did not settle")
                    except (OSError, ValueError, KeyError) as error:
                        print(f"Task cleanup did not settle: {error}", file=sys.stderr)
                        time.sleep(HOLD_MS / 1000)
                server.shutdown()
                thread.join()
    finally:
        kernel.CloseHandle(runtime_handle)
        (directory / "close-fixture").touch(exist_ok=True)

    with binary.open("rb") as executable:
        digest = sha256()
        for chunk in iter(lambda: executable.read(1024 * 1024), b""):
            digest.update(chunk)
    screenshot = directory / "service-target.png"
    with screenshot.open("xb") as output:
        output.write(smoke.png)
    verify_swatches(screenshot)
    write_json(directory / "service-bridge-receipt.json", {
        **info, "binarySha256": digest.hexdigest(), "servicePid": svc_pid,
        "runtimePid": runtime_pid, "runtimeSession": 0, "taskId": task,
        "frame": smoke.frame, "pngSha256": sha256(smoke.png).hexdigest(),
        "desktopLaunchError": smoke.launch_error, "keyReleasedMs": elapsed,
    })
    print(f"Windows service bridge verified. Evidence saved in {directory}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    roles = parser.add_subparsers(dest="role", required=True)
    fixture = roles.add_parser("fixture", help="Start the listener and native window as the interactive user")
    verify = roles.add_parser("verify", help="Check the exact Windows SCM runtime from an elevated console")
    probe = roles.add_parser("probe")
    for role in [fixture, probe]:
        role.add_argument("--pipe-name", required=True)
    for role in [fixture, verify]:
        role.add_argument("--vanora", type=Path, required=True)
        role.add_argument("--evidence-dir", type=Path, required=True)
    fixture.add_argument("--runtime-sid", required=True)
    verify.add_argument("--service-name", required=True)
    verify.add_argument("--workspace", type=Path, required=True)
    verify.add_argument("--environment", required=True)
    verify.add_argument("--server-port", type=int, required=True)
    verify.add_argument("--provider-port", type=int, required=True)
    verify.add_argument("--token-file", type=Path, required=True)
    verify.add_argument("--terminate-disposable-runtime", action="store_true")
    args = parser.parse_args()
    try:
        require(sys.platform == "win32", "Run this smoke test on native Windows")
        if args.role in ("fixture", "probe"):
            require(re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", args.pipe_name), "Invalid local pipe name")
        if args.role == "fixture":
            run_fixture(args)
        elif args.role == "verify":
            run_verify(args)
        else:
            run_probe(args.pipe_name)
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"Windows service bridge smoke failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

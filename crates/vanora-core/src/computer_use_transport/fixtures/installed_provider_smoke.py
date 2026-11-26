#!/usr/bin/env python3
"""Verify native desktop observation and optional input through an unpacked Vanora."""

import argparse
import base64
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib


MODEL = "gpt-4o-mini"
FIXTURE_KEY = "vanora-local-desktop-smoke"
COMPLETED = "The installed Computer Use provider smoke passed."
CAPTURE_LIMIT = 1536
REQUEST_LIMIT = 24 * 1024 * 1024
CONFIG_PATH_ENV = "VANORA_COMPUTER_USE_CONFIG"
EPHEMERAL_ENVIRONMENT = "installed-provider-smoke"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def configured_helper(binary, workspace, environment):
    override = os.getenv(CONFIG_PATH_ENV)
    if override is not None:
        config_path = Path(override)
        require(config_path.is_absolute(), f"{CONFIG_PATH_ENV} must be an absolute path")
    else:
        home = os.getenv("HOME") or os.getenv("USERPROFILE")
        require(home, "Cannot locate the Vanora user configuration directory")
        config_path = Path(home) / ".vanora" / "computer-use.json"
    config = json.loads(config_path.read_text(encoding="utf-8"))
    desktop = config.get("testDesktops", {}).get(environment)
    require(isinstance(desktop, dict), f"No configured test desktop named {environment!r}")
    helper = Path(desktop.get("helper", ""))
    require(
        helper.is_absolute() and helper.is_file() and helper.samefile(binary),
        "The configured environment must use the passed installed Vanora as its helper",
    )
    arguments = desktop.get("args", [])
    require(
        arguments[:1] == ["computer-use"] and arguments[-1:] == ["helper"],
        "The installed helper arguments must start with 'computer-use' and end with 'helper'",
    )
    configured_workspace = Path(desktop.get("workspace", ""))
    require(
        configured_workspace.is_absolute() and configured_workspace.is_dir()
        and configured_workspace.samefile(workspace),
        "The test desktop configuration must name the passed workspace",
    )


@contextmanager
def desktop_configuration(args, binary):
    if not args.ephemeral:
        workspace = args.workspace.resolve(strict=True)
        require(workspace.is_dir(), "Pass the configured test desktop workspace")
        configured_helper(binary, workspace, args.environment)
        yield workspace, args.environment, None
        return

    with tempfile.TemporaryDirectory(prefix="vanora-provider-smoke-") as directory:
        root = Path(directory).resolve(strict=True)
        workspace = root / "workspace"
        workspace.mkdir()
        config_path = root / "computer-use.json"
        helper_args = ["computer-use"]
        if args.display is not None:
            helper_args.extend(["--display", args.display])
        helper_args.append("helper")
        config = {"testDesktops": {EPHEMERAL_ENVIRONMENT: {
            "helper": str(binary),
            "args": helper_args,
            "workspace": str(workspace),
            "control": args.verify_input,
        }}}
        config_path.write_text(json.dumps(config), encoding="utf-8")
        yield workspace, EPHEMERAL_ENVIRONMENT, config_path


def input_records(path):
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines(keepends=True)
            if line.endswith("\n")]


@contextmanager
def smoke_window(args, workspace):
    if not args.verify_input:
        yield args.window, None
        return

    title = f"Vanora input smoke {workspace.parent.name}"
    events = workspace.parent / "input-events.jsonl"
    log_path = workspace.parent / "input-fixture.log"
    fixture = Path(__file__).resolve().with_name("installed_input_fixture.py")
    env = os.environ.copy()
    if args.display is not None:
        env["DISPLAY"] = args.display
    with log_path.open("wb") as log:
        process = subprocess.Popen(
            [sys.executable, str(fixture), "--window", title, "--events", str(events)],
            cwd=workspace, stdin=subprocess.DEVNULL, stdout=log, stderr=log, env=env,
        )
        try:
            deadline = time.monotonic() + 20
            while not any(event["event"] == "ready" for event in input_records(events)):
                if process.poll() is not None:
                    error = log_path.read_text(encoding="utf-8", errors="replace").strip()
                    raise ValueError(f"Native input fixture exited: {error}")
                require(time.monotonic() < deadline, f"Focus the native input fixture window {title!r}")
                time.sleep(0.05)
            yield title, events
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def responses_event_stream(turn, action, tool="computer_use"):
    response = {"id": f"resp_desktop_smoke_{turn}", "model": MODEL}
    events = [{"type": "response.created", "response": response}]
    if action is None:
        events += [
            {"type": "response.output_item.added", "output_index": 0,
             "item": {"type": "message", "id": "msg_desktop_smoke"}},
            {"type": "response.output_text.delta", "output_index": 0,
             "content_index": 0, "delta": COMPLETED},
        ]
    else:
        call = {"type": "function_call", "name": tool,
                "id": f"fc_{turn}", "call_id": f"call_{turn}"}
        arguments = json.dumps(action)
        events += [
            {"type": "response.output_item.added", "output_index": 0,
             "item": {**call, "arguments": ""}},
            {"type": "response.function_call_arguments.delta", "output_index": 0,
             "delta": arguments},
            {"type": "response.output_item.done", "output_index": 0,
             "item": {**call, "arguments": arguments}},
        ]
    events.append({
        "type": "response.completed",
        "response": {**response, "status": "completed",
                     "usage": {"input_tokens": 20, "output_tokens": 10, "total_tokens": 30}},
    })
    return "".join(f"data: {json.dumps(event)}\n\n" for event in events).encode("utf-8")


def input_images(value):
    if isinstance(value, dict):
        if value.get("type") == "input_image":
            yield value.get("image_url")
        for item in value.values():
            yield from input_images(item)
    elif isinstance(value, list):
        for item in value:
            yield from input_images(item)


def tool_output(items, call):
    outputs = [item["output"] for item in items
               if item.get("type") == "function_call_output" and item.get("call_id") == f"call_{call}"]
    require(len(outputs) == 1, f"Expected one result from tool call {call}")
    output = outputs[0]
    if isinstance(output, list):
        texts = [block["text"] for block in output if block.get("type") == "input_text"]
        require(len(texts) == 1, f"Expected one text block in tool call {call}")
        output = texts[0]
    return output, list(input_images(outputs))


def tool_result(items, call):
    output, images = tool_output(items, call)
    try:
        result = json.loads(output)
    except (TypeError, ValueError) as error:
        raise ValueError(f"Computer Use call {call} returned invalid metadata") from error
    require(result.get("type") != "error", f"Computer Use call {call} failed: {result.get('error')}")
    return result, images


def verify_png(url, metadata):
    prefix = "data:image/png;base64,"
    require(isinstance(url, str) and url.startswith(prefix), "Model image is not an inline PNG")
    png = base64.b64decode(url[len(prefix):], validate=True)
    require(png.startswith(b"\x89PNG\r\n\x1a\n"), "Model image has an invalid PNG signature")
    offset = 8
    size = None
    image_data = False
    while offset + 12 <= len(png):
        length, chunk = struct.unpack_from(">I4s", png, offset)
        end = offset + 8 + length
        require(end + 4 <= len(png), "Model image has a truncated PNG chunk")
        crc, = struct.unpack_from(">I", png, end)
        require(zlib.crc32(png[offset + 4:end]) == crc, "Model image has an invalid PNG chunk CRC")
        if offset == 8:
            require(chunk == b"IHDR" and length == 13, "Model image lacks a valid PNG header")
            size = struct.unpack_from(">II", png, offset + 8)
        if chunk == b"IDAT" and length:
            image_data = True
        offset = end + 4
        if chunk == b"IEND":
            require(length == 0 and offset == len(png) and image_data, "Model PNG is incomplete")
            break
    else:
        raise ValueError("Model image lacks a PNG end marker")

    width, height = size
    require(
        1 <= width <= CAPTURE_LIMIT and 1 <= height <= CAPTURE_LIMIT,
        f"PNG dimensions {width}×{height} are outside the Computer Use capture limit",
    )
    require(
        size == (metadata.get("width"), metadata.get("height"))
        and metadata.get("mimeType") == "image/png" and metadata.get("frameId"),
        "PNG dimensions or type do not match the Computer Use frame metadata",
    )
    return png


class Smoke:
    def __init__(self, environment, window):
        self.environment = environment
        self.window = window
        self.turn = 0
        self.lease = None
        self.target = None
        self.frame = None
        self.png = None
        self.failure = None
        self.blocked_catalog_calls = 0
        self.lock = threading.Lock()

    def response(self, request):
        action = self.respond(request)
        return responses_event_stream(self.turn, action)

    def respond(self, request):
        self.turn += 1
        require(request.get("model") == MODEL, "Vanora requested an unexpected fixture model")
        items = request["input"]
        if self.turn == 1:
            tools = [tool for tool in request["tools"] if tool.get("name") == "computer_use"]
            require(len(tools) == 1, "The model did not receive the Computer Use tool")
            branches = tools[0]["parameters"]["oneOf"]
            opened = next(branch["properties"] for branch in branches
                          if branch["properties"]["action"]["const"] == "open")
            environments = [
                branch["properties"]["environmentId"]["enum"]
                for branch in opened["source"]["oneOf"]
                if branch["properties"]["kind"]["const"] == "test_desktop"
            ]
            require(any(self.environment in values for values in environments),
                    "The model was not offered the requested test desktop")
            require(not list(input_images(items)), "The initial model request already carried an image")
            return {"action": "open", "source": {"kind": "test_desktop", "environmentId": self.environment},
                    "access": "observe", "purpose": "Verify the visible native test window"}

        result, images = tool_result(items, self.turn - 1)
        if self.turn == 2:
            session = result["session"]
            require(session["state"] == "active" and session["access"] == "observe"
                    and session["scope"]["kind"] == "test_desktop",
                    "The configured graphical test desktop did not open for observation")
            self.lease = session["desktopSessionId"]
            return {"action": "targets", "desktopSessionId": self.lease}
        if self.turn == 3:
            matches = [target for target in result["targets"]
                       if target["title"] == self.window and target["kind"] == "window"]
            require(len(matches) == 1, f"Expected exactly one native window titled {self.window!r}")
            self.target = matches[0]
            return {"action": "select", "desktopSessionId": self.lease, "targetId": self.target["id"]}
        if self.turn == 4:
            session = result["session"]
            require(session["desktopSessionId"] == self.lease and session["target"] == self.target,
                    "The selected frame does not belong to the requested native window")
            require(len(images) == 1 and list(input_images(items)) == images,
                    "The model input must contain only the newly selected frame")
            self.frame = result["frame"]
            self.png = verify_png(images[0], self.frame)
            return {"action": "close", "desktopSessionId": self.lease}
        require(self.turn == 5, "Received an unexpected extra Responses request")
        session = result["session"]
        require(session["desktopSessionId"] == self.lease and session["state"] == "closed",
                "The original desktop grant did not close")
        require(not list(input_images(items)), "A desktop image remained in model input after close")
        return None


class ProviderHandler(BaseHTTPRequestHandler):
    def do_CONNECT(self):
        # Reqwest's startup catalog refresh uses the subprocess's HTTP proxy.
        if self.path == "pi.dev:443":
            with self.server.smoke.lock:
                self.server.smoke.blocked_catalog_calls += 1
        self.send_error(403, "This local provider does not forward network traffic")

    def do_POST(self):
        smoke = self.server.smoke
        try:
            require(self.path == "/v1/responses", "Unexpected provider endpoint")
            require(self.headers.get("Authorization") == f"Bearer {FIXTURE_KEY}",
                    "Vanora did not use the local fixture credential")
            length = int(self.headers["Content-Length"])
            require(0 < length <= REQUEST_LIMIT, "Unexpected Responses request size")
            request = json.loads(self.rfile.read(length))
            with smoke.lock:
                body = smoke.response(request)
        except (ValueError, TypeError, KeyError, StopIteration) as error:
            with smoke.lock:
                if smoke.failure is None:
                    smoke.failure = f"Responses request {smoke.turn}: {error}"
            self.send_error(400, "Desktop provider verification failed")
            return

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_arguments):
        pass


def run(args):
    binary = args.vanora.resolve(strict=True)
    require(binary.is_file(), "Pass the unpacked Vanora executable")
    args.evidence_dir.mkdir(parents=True, exist_ok=True)
    screenshot = args.evidence_dir / "provider-frame.png"
    receipt = args.evidence_dir / "provider-receipt.json"
    artifacts = [screenshot, receipt]
    if args.verify_input:
        after = args.evidence_dir / "provider-after.png"
        input_evidence = args.evidence_dir / "native-input-events.jsonl"
        artifacts.extend([after, input_evidence])
    require(not any(path.exists() for path in artifacts), "Provider evidence files already exist")

    with (
        desktop_configuration(args, binary) as (workspace, environment, config_override),
        smoke_window(args, workspace) as (window, event_path),
        ThreadingHTTPServer(("127.0.0.1", 0), ProviderHandler) as server,
    ):
        if args.verify_input:
            from installed_input_smoke import InputSmoke
            smoke = InputSmoke(environment, window)
        else:
            smoke = Smoke(environment, window)
        server.smoke = smoke
        port = server.server_address[1]
        endpoint = f"http://127.0.0.1:{port}"
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            # These settings affect only the child and let the fixture deny the catalog refresh.
            child_env = os.environ.copy()
            for key in list(child_env):
                if key.lower() in {"http_proxy", "https_proxy", "all_proxy", "no_proxy"}:
                    del child_env[key]
            # Use the helper bundle shipped beside the unpacked macOS executable.
            child_env.pop("VANORA_MACOS_DESKTOP_HELPER", None)
            if config_override is not None:
                child_env[CONFIG_PATH_ENV] = str(config_override)
            child_env.update(HTTP_PROXY=endpoint, HTTPS_PROXY=endpoint,
                             ALL_PROXY=endpoint, NO_PROXY="127.0.0.1")
            permission_args = (["--sandbox-mode", "workspace-write"] if args.verify_input
                               else ["--permission-preset", "read-only"])
            completed = subprocess.run(
                [str(binary), "--print", "--no-session", "--no-context-files", "--no-prompt-templates",
                 "--no-plugins", "--no-skills", "--tool-dir", str(workspace),
                 *permission_args, "--approval-policy", "never",
                 "--provider", "openai", "--api", "openai-responses", "--model", MODEL,
                 "--api-key", FIXTURE_KEY, "--base-url", f"{endpoint}/v1",
                 "Run the configured test desktop's input smoke." if args.verify_input
                 else "Run the configured test desktop's observation smoke."],
                cwd=workspace, stdin=subprocess.DEVNULL, capture_output=True,
                env=child_env, timeout=60, encoding="utf-8", errors="replace", check=False,
            )
        finally:
            server.shutdown()
            thread.join()
        native_events = input_records(event_path) if event_path is not None else []

    require(smoke.failure is None, smoke.failure)
    require(completed.returncode == 0 and COMPLETED in completed.stdout,
            f"Installed Vanora did not complete the provider smoke (exit {completed.returncode})\n"
            f"{completed.stderr.strip()[-2000:]}\n{completed.stdout.strip()[-1000:]}")
    if args.verify_input:
        from installed_input_fixture import EXPECTED_EVENTS, EXPECTED_TEXT
        require(smoke.closed and smoke.png is not None and smoke.after_png is not None,
                "Provider did not finish and close the native input scenario")
        require(tuple(event["event"] for event in native_events) == EXPECTED_EVENTS,
                f"Unexpected native input events: {native_events}")
        require(next(event for event in native_events if event["event"] == "text")["text"] == EXPECTED_TEXT,
                "The native input fixture did not receive the expected text")
    else:
        require(smoke.turn == 5 and smoke.png is not None, "Provider did not complete all five requests")

    with binary.open("rb") as executable:
        digest = hashlib.sha256()
        for chunk in iter(lambda: executable.read(1024 * 1024), b""):
            digest.update(chunk)
    result = {"binary": str(binary), "binarySha256": digest.hexdigest(), "environment": environment,
              "window": window, "frame": smoke.frame, "pngSha256": hashlib.sha256(smoke.png).hexdigest(),
              "providerRequests": smoke.turn, "modelImagesAfterClose": 0,
              "blockedCatalogRequests": smoke.blocked_catalog_calls}
    if args.verify_input:
        result.update(completedActions=smoke.completed_actions, actionPoints=smoke.action_points,
                      afterFrame=smoke.after_frame, afterPngSha256=hashlib.sha256(smoke.after_png).hexdigest(),
                      nativeInputEvents=[event["event"] for event in native_events])
        with after.open("xb") as output:
            output.write(smoke.after_png)
        with input_evidence.open("x", encoding="utf-8") as output:
            for event in native_events:
                output.write(json.dumps(event) + "\n")
    with screenshot.open("xb") as output:
        output.write(smoke.png)
    with receipt.open("x", encoding="utf-8") as output:
        json.dump(result, output, indent=2)
        output.write("\n")
    if args.verify_input:
        print(f"Provider verified native input, observed the repaint, and closed the grant.\n{receipt}")
    else:
        print(f"Provider accepted the installed native screenshot and dropped it after close.\n{receipt}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--vanora", type=Path, required=True, help="Unpacked Vanora executable")
    parser.add_argument("--ephemeral", action="store_true", help="Use an isolated temporary test desktop configuration")
    parser.add_argument("--workspace", type=Path, help="Configured workspace")
    parser.add_argument("--environment", help="Configured test desktop ID")
    parser.add_argument("--display", help="Private X11 display in ephemeral mode, such as :91")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--window", help="Exact visible native window title for observation")
    mode.add_argument("--verify-input", action="store_true", help="Launch and control a native Tk test window")
    parser.add_argument("--evidence-dir", type=Path, required=True, help="Directory for the PNG and receipt")
    args = parser.parse_args()
    if args.verify_input and not args.ephemeral:
        parser.error("--verify-input requires --ephemeral and an isolated graphical test login")
    if args.ephemeral:
        if args.workspace is not None or args.environment is not None:
            parser.error("--ephemeral cannot be combined with --workspace or --environment")
        if not args.vanora.is_absolute():
            parser.error("--ephemeral requires an absolute --vanora path")
    elif args.workspace is None or args.environment is None:
        parser.error("pass both --workspace and --environment, or use --ephemeral")
    if args.display is not None:
        if not args.ephemeral or sys.platform != "linux":
            parser.error("--display is only available in ephemeral mode on Linux")
        if not re.fullmatch(r":[0-9]+", args.display):
            parser.error("--display must be a local X11 display number, such as :91")
    try:
        run(args)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"Installed desktop provider smoke failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    sys.exit(main())

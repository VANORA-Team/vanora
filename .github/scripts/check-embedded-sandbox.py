"""Exercise a Linux single-file Agent using its public JSONL RPC interface."""

import argparse
import json
import os
from pathlib import Path
from queue import Queue
import shlex
import subprocess
import tempfile
from threading import Thread


def run_bash(agent, workspace, env, mode, command, fixture):
    with tempfile.TemporaryFile(mode="w+t", dir=fixture) as log:
        with subprocess.Popen(
            [agent, "--mode", "rpc", "--provider", "openai", "--model", "gpt-4o",
             "--api-key", "offline-test-fixture", "--base-url", "http://127.0.0.1:9/v1",
             "--no-session", "--no-plugins", "--tool-dir", workspace,
             "--approval-policy", "never", "--sandbox-mode", mode],
            cwd=workspace, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=log, text=True,
        ) as child:
            lines = Queue()

            def receive():
                for line in child.stdout:
                    lines.put(line)
                lines.put(None)

            reader = Thread(target=receive, daemon=True)
            reader.start()
            try:
                child.stdin.write(json.dumps({"type": "bash", "id": "probe", "command": command}) + "\n")
                child.stdin.flush()
                while True:
                    line = lines.get(timeout=45)
                    if line is None:
                        raise RuntimeError(f"RPC exited before responding ({child.poll()})")
                    try:
                        record = json.loads(line)
                    except json.JSONDecodeError:
                        continue
                    if record.get("type") == "response" and record.get("id") == "probe":
                        return record
            except Exception:
                log.seek(0)
                print(log.read())
                raise
            finally:
                child.stdin.close()
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
                reader.join()


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("agent", type=Path)
    ap.add_argument("workspace", type=Path)
    ap.add_argument("fixture", type=Path, help="fresh scratch directory outside the workspace")
    args = ap.parse_args()
    agent, workspace, fixture = (path.resolve(strict=True) for path in (args.agent, args.workspace, args.fixture))
    if agent.is_relative_to(workspace) or list(agent.parent.iterdir()) != [agent]:
        raise ValueError("put only the Agent in a dedicated directory outside the writable workspace")
    if fixture.is_relative_to(workspace):
        raise ValueError("host fixture must not be in the workspace")
    state = fixture / "state"
    env = {key: os.environ[key] for key in ("PATH", "LANG", "LC_ALL") if key in os.environ}
    env.update(HOME=str(fixture / "home"), XDG_STATE_HOME=str(state),
               XDG_CONFIG_HOME=str(fixture / "config"), VANORA_AGENT_DIR=str(fixture / "agent"))
    Path(env["HOME"]).mkdir()
    external_root = fixture / "host-read-root"
    external_root.mkdir()
    outside = external_root / "outside.txt"
    outside.write_text("host-only\n", encoding="utf-8")
    # /home is hidden by default. Use the primary Agent settings to expose
    # only the outside fixture read-only, even with legacy settings present.
    primary = Path(env["HOME"]) / ".vanora" / "sandbox.json"
    primary.parent.mkdir()
    primary.write_text(json.dumps({"toolRoots": [str(external_root)]}), encoding="utf-8")
    legacy = Path(env["VANORA_AGENT_DIR"]) / "sandbox.json"
    legacy.parent.mkdir()
    legacy.write_text('{"toolRoots": []}', encoding="utf-8")

    status = subprocess.run([agent, "sandbox", "status", "--workspace", workspace],
                            cwd=workspace, env=env, capture_output=True, text=True, timeout=40)
    embedded = any(line.split() == ["Runtime", "embedded"] for line in status.stdout.splitlines())
    if status.returncode or not embedded or state.exists():
        raise RuntimeError(f"readiness must use the embedded runtime without opening it:\n{status.stdout}{status.stderr}")

    with tempfile.TemporaryDirectory(prefix=".sandbox-distribution-", dir=workspace) as directory:
        inside = Path(directory) / "inside.txt"
        # Assert the original outside file is visible, not just replaced by a
        # sandbox-private mount that happens to be empty.
        check = f"test \"$(cat -- {shlex.quote(str(outside))})\" = host-only || exit 20; "
        inside_write = f"printf sandbox-ok > {shlex.quote(str(inside))}"
        outside_write = f"printf unexpected > {shlex.quote(str(outside))}"
        command = f"{check}{inside_write} || exit 21; if ({outside_write}) 2>/dev/null; then exit 22; fi"
        result = run_bash(agent, workspace, env, "workspace-write", command, fixture)
        if not result.get("success") or result["data"].get("exitCode") != 0:
            raise RuntimeError(f"workspace-write probe failed: {result}")
        if inside.read_text(encoding="utf-8") != "sandbox-ok" or outside.read_text(encoding="utf-8") != "host-only\n":
            raise RuntimeError("workspace-write did not preserve the host boundary")
        if not state.is_dir():
            raise RuntimeError("running the sandbox did not initialize its managed state")

        command = f"if ({inside_write}) 2>/dev/null; then exit 23; fi; printf read-only-ok"
        stale_override = dict(env, VANORA_SANDBOX_RUNNER=str(fixture / "missing-runner"))
        result = run_bash(agent, workspace, stale_override, "read-only", command, fixture)
        if (not result.get("success") or result["data"].get("exitCode") != 0
                or result["data"].get("output") != "read-only-ok"):
            raise RuntimeError(f"read-only probe failed: {result}")

        unsafe_state = Path(directory) / "state"
        sentinel = Path(directory) / "unexpected"
        result = run_bash(agent, workspace, dict(env, XDG_STATE_HOME=str(unsafe_state)),
                          "workspace-write", f"echo unexpected > {shlex.quote(str(sentinel))}", fixture)
        if (result.get("success") or "sandbox state folder" not in json.dumps(result)
                or sentinel.exists() or unsafe_state.exists()):
            raise RuntimeError(f"unsafe runtime placement did not fail closed: {result}")

    print("Embedded sandbox: side-effect-free status, scoped writes, read-only and startup refusal verified")


if __name__ == "__main__":
    main()

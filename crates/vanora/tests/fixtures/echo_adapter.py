"""Simulated stdio channel for the IM integration tests."""

import json
import os
import sys
import time


def send(record_type, **fields):
    print(json.dumps({"type": record_type, **fields}), flush=True)


def run():
    send(
        "hello",
        protocol=1,
        channel="echo",
        instance=os.environ.get("ECHO_INSTANCE", "echo"),
        capabilities={
            "text": {"max_len": 4096},
            "edit": {"supported": True},
            "delete": {"supported": True},
            "typing": True,
            "buttons": {
                "supported": True,
                "max_rows": 3,
                "max_per_row": 2,
                "callback_data_max_bytes": 64,
            },
        },
    )
    hello = json.loads(sys.stdin.buffer.readline())
    if hello["type"] != "hello_ok" or hello["protocol"] != 1:
        raise ValueError("expected a version 1 hello_ok record")

    sender = {"id": "echo-user", "name": "Echo"}
    send(
        "message",
        event_id="echo-ready",
        chat={"id": "echo-chat", "kind": "dm", "title": "Echo"},
        sender=sender,
        text=os.environ.get("ECHO_GREETING", "echo adapter ready"),
        timestamp_ms=int(time.time() * 1000),
    )

    log = os.environ.get("ECHO_LOG")
    posts = 0
    for line in sys.stdin.buffer:
        action = json.loads(line)
        if log:
            with open(log, "ab") as stream:
                stream.write(line)

        kind = action["type"]
        if kind == "post":
            document = action["document"]
            if document["markdown"] == "__exit__":
                return
            posts += 1
            message_id = f"echo-{posts}"
            send("reply", reply_to=action["id"], ok=True, message_id=message_id)
            buttons = (button for row in document.get("buttons", []) for button in row)
            button = next(buttons, None)
            if button is not None:
                send(
                    "action",
                    event_id=f"echo-action-{posts}",
                    action_id=button["value"],
                    value=button["value"],
                    chat=action["chat"],
                    sender=sender,
                    message_id=message_id,
                    timestamp_ms=int(time.time() * 1000),
                )
        elif kind == "edit":
            send("reply", reply_to=action["id"], ok=True, message_id=action["message_id"])
        elif kind in ("delete", "typing", "answer_action"):
            send("reply", reply_to=action["id"], ok=True)
        else:
            raise ValueError(f"unexpected action {kind}")


if __name__ == "__main__":
    run()

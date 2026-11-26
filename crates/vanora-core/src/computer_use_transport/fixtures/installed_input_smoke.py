"""Drive the native input fixture exclusively from model-visible Computer Use frames."""

import struct
import time
import zlib

from installed_input_fixture import DONE_COLOR, EXPECTED_TEXT, INPUT_MARKERS
from installed_provider_smoke import CAPTURE_LIMIT, MODEL, Smoke, input_images, require, tool_result, verify_png


MAX_REPAINT_OBSERVES = 2


def paeth(left, up, top_left):
    estimate = left + up - top_left
    left_distance = abs(estimate - left)
    up_distance = abs(estimate - up)
    diagonal_distance = abs(estimate - top_left)
    if left_distance <= up_distance and left_distance <= diagonal_distance:
        return left
    if up_distance <= diagonal_distance:
        return up
    return top_left


def png_rows(png):
    """Decode the non-interlaced RGB and RGBA PNG format emitted by Vanora."""
    width, height, depth, color, compression, filtering, interlace = struct.unpack_from(
        ">IIBBBBB", png, 16
    )
    require(1 <= width <= CAPTURE_LIMIT and 1 <= height <= CAPTURE_LIMIT,
            "Input fixture PNG exceeds the capture limits")
    require(depth == 8 and color in (2, 6) and (compression, filtering, interlace) == (0, 0, 0),
            "Input fixture requires a non-interlaced RGB or RGBA PNG")
    pixels = 3 if color == 2 else 4
    stride = width * pixels
    expected = height * (1 + stride)
    compressed = []
    offset = 8
    while offset + 12 <= len(png):
        length, kind = struct.unpack_from(">I4s", png, offset)
        if kind == b"IDAT":
            compressed.append(memoryview(png)[offset + 8:offset + 8 + length])
        offset += 12 + length
    inflater = zlib.decompressobj()
    try:
        scanlines = inflater.decompress(b"".join(compressed), expected + 1)
    except zlib.error as error:
        raise ValueError("Input fixture PNG contains invalid compressed pixels") from error
    require(len(scanlines) == expected and inflater.eof and not inflater.unused_data,
            "Input fixture PNG has invalid scanline data")

    rows = []
    previous = bytes(stride)
    for offset in range(0, expected, stride + 1):
        method = scanlines[offset]
        require(method <= 4, f"Invalid PNG scanline filter {method}")
        row = bytearray(scanlines[offset + 1:offset + 1 + stride])
        if method:
            for index, residual in enumerate(row):
                left = row[index - pixels] if index >= pixels else 0
                up = previous[index]
                if method == 1:
                    predictor = left
                elif method == 2:
                    predictor = up
                elif method == 3:
                    predictor = (left + up) // 2
                else:
                    top_left = previous[index - pixels] if index >= pixels else 0
                    predictor = paeth(left, up, top_left)
                row[index] = (residual + predictor) & 255
        rows.append(row)
        previous = row
    return pixels, rows


def marker_centers(png, markers):
    pixels, rows = png_rows(png)
    centers = {}
    for name, rgb in markers.items():
        swatch = bytes(rgb) + (b"\xff" if pixels == 4 else b"")
        top = bottom = None
        left = len(rows[0])
        right = 0
        for y, row in enumerate(rows):
            start = row.find(swatch)
            while start >= 0 and start % pixels:
                start = row.find(swatch, start + 1)
            if start < 0:
                continue
            end = row.rfind(swatch)
            while end % pixels:
                end = row.rfind(swatch, 0, end + pixels - 1)
            top = y if top is None else top
            bottom = y
            left = min(left, start // pixels)
            right = max(right, end // pixels)
        if top is None or right - left < 5 or bottom - top < 5:
            continue
        # The fixture places controls and labels over the center of their background swatches.
        inset_x = max((right - left) // 8, 1)
        inset_y = max((bottom - top) // 8, 1)
        if all(rows[y][x * pixels:(x + 2) * pixels] == swatch * 2
               for x in (left + inset_x, right - inset_x - 1)
               for y in (top + inset_y, bottom - inset_y)):
            centers[name] = {"x": (left + right) // 2, "y": (top + bottom) // 2}
    return centers


class InputSmoke(Smoke):
    def __init__(self, environment, window):
        super().__init__(environment, window)
        self.action_points = None
        self.actions = None
        self.completed_actions = 0
        self.after_frame = None
        self.after_png = None
        self.closed = False
        self.frame_ids = set()

    def respond(self, request):
        if self.turn == 0:
            return {**super().respond(request), "access": "control",
                    "purpose": "Verify native input in the dedicated fixture window"}

        self.turn += 1
        require(not self.closed, "Received an unexpected request after the input fixture closed")
        require(request.get("model") == MODEL, "Vanora requested an unexpected fixture model")
        items = request["input"]
        result, images = tool_result(items, self.turn - 1)
        if self.turn == 2:
            session = result["session"]
            require(session["state"] == "active" and session["access"] == "control"
                    and session["scope"]["kind"] == "test_desktop",
                    "The configured graphical test desktop did not open for control")
            capabilities = session["capabilities"]
            require(all(capabilities.get(name) for name in ("pointer", "keyboard", "text")),
                    "The test desktop must permit native pointer, keyboard, and text input")
            self.lease = session["desktopSessionId"]
            return self.action("targets")
        if self.turn == 3:
            targets = [target for target in result["targets"]
                       if target["title"] == self.window and target["kind"] == "window"]
            require(len(targets) == 1, f"Expected exactly one visible fixture window titled {self.window!r}")
            self.target = targets[0]
            return self.action("select", targetId=self.target["id"])

        if self.after_frame is not None:
            session = result["session"]
            require(session["desktopSessionId"] == self.lease and session["state"] == "closed",
                    "The input fixture desktop grant did not close")
            require(not list(input_images(items)), "A desktop image remained in model input after close")
            self.closed = True
            return None

        require(len(images) == 1 and list(input_images(items)) == images,
                "The model input must contain only the latest fixture frame")
        if self.turn == 4:
            session = result["session"]
            require(session["desktopSessionId"] == self.lease and session["target"] == self.target,
                    "The selected frame does not belong to the fixture window")
            self.frame = result["frame"]
            self.png = verify_png(images[0], self.frame)
            self.frame_ids.add(self.frame["frameId"])
            centers = marker_centers(self.png, {**INPUT_MARKERS, "done": DONE_COLOR})
            require("done" not in centers, "The fixture was already complete before input")
            require(centers.keys() == INPUT_MARKERS.keys(),
                    f"Selected fixture frame is missing input markers: {sorted(INPUT_MARKERS.keys() - centers.keys())}")
            self.action_points = centers
            click, start, end, wheel, text = (centers[name] for name in
                                              ("click", "drag_start", "drag_end", "wheel", "text"))
            middle = {axis: (start[axis] + end[axis]) // 2 for axis in ("x", "y")}
            self.actions = [
                {"type": "click", **click},
                {"type": "drag", "path": [start, middle, end]},
                {"type": "move", **wheel},
                {"type": "scroll", **wheel, "deltaX": 0, "deltaY": 1},
                {"type": "click", **text},
                {"type": "keypress", "key": "F5"},
                {"type": "type", "method": "keyboard", "text": EXPECTED_TEXT},
            ]
            return self.action("act", frameId=self.frame["frameId"], actions=self.actions, observeAfter=True)

        if self.turn == 5:
            act = result["result"]
            require(act.get("outcome") == "completed" and act.get("delivery") == "sent"
                    and act.get("observation") == "fresh" and act.get("completedActions") == len(self.actions),
                    f"Native input batch did not complete with a fresh observation: {act}")
            self.completed_actions = act["completedActions"]
            frame = act["frame"]
        else:
            require(result.get("type") == "observation", "Expected an explicit repaint observation")
            frame = result["frame"]
        png = verify_png(images[0], frame)
        require(frame["frameId"] not in self.frame_ids, "The input fixture image reused an earlier frame ID")
        self.frame_ids.add(frame["frameId"])
        if marker_centers(png, {"done": DONE_COLOR}):
            self.after_frame, self.after_png = frame, png
            return self.action("close")
        require(self.turn < 5 + MAX_REPAINT_OBSERVES,
                "The native fixture did not paint its completion marker after the input batch")
        time.sleep(0.05)
        return self.action("observe")

    def action(self, kind, **arguments):
        return {"action": kind, "desktopSessionId": self.lease, **arguments}

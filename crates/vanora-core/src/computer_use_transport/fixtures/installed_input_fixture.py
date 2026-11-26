#!/usr/bin/env python3
"""Record model-directed native input in a small Tk graphical test fixture."""

import argparse
import json
from pathlib import Path


INPUT_MARKERS = {
    "click": (224, 48, 84),
    "drag_start": (52, 215, 89),
    "drag_end": (50, 113, 226),
    "wheel": (239, 188, 45),
    "text": (193, 87, 222),
}
DONE_COLOR = (32, 218, 231)
EXPECTED_TEXT = "Vanora input 42"
EXPECTED_EVENTS = ("ready", "click", "drag_start", "drag_end", "scroll", "keypress", "text", "done")

REGIONS = {
    "click": (36, 42, 190, 166),
    "drag_start": (243, 42, 397, 166),
    "drag_end": (450, 42, 604, 166),
    "wheel": (36, 210, 190, 330),
    "text": (243, 210, 604, 330),
}
LABELS = {
    "click": "Click",
    "drag_start": "Drag from here",
    "drag_end": "Drop here",
    "wheel": "Scroll down",
}


def color(rgb):
    return "#{:02x}{:02x}{:02x}".format(*rgb)


class InputFixture:
    def __init__(self, title, events):
        import tkinter as tk

        self.events = events
        self.window = tk.Tk()
        self.window.title(title)
        self.window.geometry("640x420")
        self.window.resizable(False, False)
        self.canvas = tk.Canvas(self.window, bg="#141b25", highlightthickness=0, takefocus=True)
        self.canvas.pack(fill="both", expand=True)
        for name, region in REGIONS.items():
            self.canvas.create_rectangle(*region, fill=color(INPUT_MARKERS[name]), width=0)
        for name, label in LABELS.items():
            left, top, right, bottom = REGIONS[name]
            self.canvas.create_text((left + right) // 2, (top + bottom) // 2,
                                    text=label, fill="#141b25", font=("TkDefaultFont", 13, "bold"))

        self.text = tk.StringVar()
        self.editor = tk.Entry(self.canvas, textvariable=self.text, font=("TkDefaultFont", 15))
        left, top, right, bottom = REGIONS["text"]
        self.canvas.create_window((left + right) // 2, (top + bottom) // 2,
                                  window=self.editor, width=270, height=40)
        self.canvas.create_text((left + right) // 2, top + 18, text="Text entry",
                                fill="#141b25", font=("TkDefaultFont", 13, "bold"))

        self.expected = None
        self.pressed = None
        self.drag_moved = False
        self.editor_clicked = False
        self.canvas.bind("<ButtonPress-1>", self.button_down)
        self.canvas.bind("<ButtonRelease-1>", self.button_up)
        self.canvas.bind("<B1-Motion>", self.drag)
        self.canvas.bind("<MouseWheel>", self.wheel)
        self.canvas.bind("<Button-5>", self.wheel)
        self.editor.bind("<ButtonRelease-1>", self.click_editor)
        self.editor.bind("<F5>", self.keypress)
        self.text.trace_add("write", self.text_changed)
        self.window.update_idletasks()
        self.window.lift()
        self.canvas.focus_force()
        self.window.after_idle(self.ready)

    def record(self, event, **details):
        self.events.write(json.dumps({"event": event, **details}) + "\n")
        self.events.flush()

    def ready(self):
        if self.canvas.winfo_viewable() and self.canvas.focus_displayof() is self.canvas:
            self.expected = "click"
            self.record("ready")
        else:
            self.window.after(40, self.ready)

    def hit(self, marker, event):
        x = event.x_root - self.canvas.winfo_rootx()
        y = event.y_root - self.canvas.winfo_rooty()
        left, top, right, bottom = REGIONS[marker]
        return left <= x < right and top <= y < bottom

    def button_down(self, event):
        self.pressed = None
        if self.expected == "click" and self.hit("click", event):
            self.pressed = "click"
        elif self.expected == "drag_start" and self.hit("drag_start", event):
            self.pressed = "drag_start"
            self.expected = "drag_end"
            self.record("drag_start")

    def drag(self, event):
        if self.pressed == "drag_start" and not self.hit("drag_start", event):
            self.drag_moved = True

    def button_up(self, event):
        if self.pressed == "click" and self.hit("click", event):
            self.expected = "drag_start"
            self.record("click")
        elif self.pressed == "drag_start" and self.drag_moved and self.hit("drag_end", event):
            self.expected = "scroll"
            self.record("drag_end")
        self.pressed = None

    def wheel(self, event):
        if self.expected == "scroll" and (event.num == 5 or event.delta < 0) and self.hit("wheel", event):
            self.expected = "keypress"
            self.record("scroll")

    def click_editor(self, _event):
        if self.expected == "keypress":
            self.editor_clicked = True
            self.editor.focus_set()

    def keypress(self, _event):
        if self.expected == "keypress" and self.editor_clicked:
            self.expected = "text"
            self.record("keypress", key="F5")

    def text_changed(self, *_arguments):
        if self.expected == "text" and self.text.get() == EXPECTED_TEXT:
            self.expected = "done"
            self.record("text", text=EXPECTED_TEXT)
            self.canvas.create_rectangle(243, 354, 604, 398, fill=color(DONE_COLOR), width=0)
            self.canvas.create_text(423, 376, text="Native input verified",
                                    fill="#141b25", font=("TkDefaultFont", 13, "bold"))
            self.window.update_idletasks()
            self.record("done")

    def run(self):
        self.window.mainloop()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--window", required=True, help="Exact unique title of the native window")
    parser.add_argument("--events", type=Path, required=True, help="New JSONL event log")
    args = parser.parse_args()
    with args.events.open("x", encoding="utf-8", newline="\n") as events:
        InputFixture(args.window, events).run()


if __name__ == "__main__":
    main()

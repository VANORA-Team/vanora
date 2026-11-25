import json

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gtk


def activate(app):
    window = Gtk.ApplicationWindow(application=app, decorated=False)
    content = Gtk.Box(css_classes=["drag-fixture"])
    label = Gtk.Label(label="Vanora Wayland drag fixture")
    label.set_hexpand(True)
    content.append(label)
    window.set_child(content)

    provider = Gtk.CssProvider()
    provider.load_from_data(b".drag-fixture { background-color: #32a876; color: black; }")
    Gtk.StyleContext.add_provider_for_display(
        window.get_display(), provider, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION
    )

    def dragged(gesture, offset_x, offset_y):
        ok, x, y = gesture.get_start_point()
        if ok:
            print(json.dumps([
                content.get_width(), content.get_height(), x, y, x + offset_x, y + offset_y,
            ]), flush=True)

    drag = Gtk.GestureDrag.new()
    drag.set_button(1)
    drag.connect("drag-end", dragged)
    content.add_controller(drag)
    window.connect("map", lambda *_: print("ready", flush=True))
    window.fullscreen()
    window.present()


app = Gtk.Application()
app.connect("activate", activate)
app.run(None)

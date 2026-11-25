import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gtk


def activate(app):
    window = Gtk.ApplicationWindow(
        application=app,
        css_classes=["preview-fixture"],
        title="Vanora Terminal Preview Fixture",
    )
    window.set_default_size(720, 480)

    grid = Gtk.Grid(
        column_homogeneous=True,
        row_homogeneous=True,
        column_spacing=16,
        row_spacing=16,
        margin_top=16,
        margin_bottom=16,
        margin_start=16,
        margin_end=16,
    )
    colors = ("#e03054", "#34d759", "#3271e2", "#efbc2d")
    rules = [".preview-fixture { background-color: #101820; }"]
    for index, color in enumerate(colors):
        name = f"swatch-{index}"
        swatch = Gtk.Box(css_classes=[name], hexpand=True, vexpand=True)
        grid.attach(swatch, index % 2, index // 2, 1, 1)
        rules.append(f".{name} {{ background-color: {color}; }}")

    provider = Gtk.CssProvider()
    provider.load_from_data("\n".join(rules).encode())
    Gtk.StyleContext.add_provider_for_display(
        window.get_display(), provider, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION
    )
    window.set_child(grid)
    window.connect("map", lambda *_: print("ready", flush=True))
    window.present()


app = Gtk.Application()
app.connect("activate", activate)
app.run(None)

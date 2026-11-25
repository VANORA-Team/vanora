import os
import sys

import dbus
import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
gi.require_version("GdkX11", "3.0")

bus = dbus.SessionBus()
launcher = bus.get_object("org.a11y.Bus", "/org/a11y/bus")
address = str(launcher.GetAddress(dbus_interface="org.a11y.Bus", timeout=4))
os.environ["AT_SPI_BUS_ADDRESS"] = address

from gi.repository import Gdk, GdkX11, GLib, Gtk


def window_at(x, label):
    window = Gtk.Window(title="Vanora duplicate window title")
    window.set_default_size(130, 105)
    window.move(x, 22)
    layout = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    button = Gtk.Button(label=label)
    clicks = 0

    def clicked(widget):
        nonlocal clicks
        clicks += 1
        widget.set_label(f"clicked {clicks}")

    button.connect("clicked", clicked)
    layout.pack_start(button, False, False, 0)
    password = Gtk.Entry()
    password.set_width_chars(8)
    password.set_visibility(False)
    password.set_text("fixture-password-must-not-appear")
    password.get_accessible().set_name("fixture-private-password-label")
    layout.pack_start(password, False, False, 0)
    window.add(layout)
    window.show_all()
    window.move(x, 22)
    return window


selected = window_at(12, "selected AT-SPI control")
other = window_at(170, "sibling AT-SPI control")


def ready():
    Gdk.Display.get_default().sync()
    xid = GdkX11.X11Window.get_xid(selected.get_window())
    print(f"vanora-atspi-ready {xid}\t{address}", flush=True)
    return False


def stop(*_):
    Gtk.main_quit()
    return False


GLib.timeout_add(350, ready)
GLib.timeout_add_seconds(15, stop)
GLib.io_add_watch(sys.stdin.fileno(), GLib.PRIORITY_DEFAULT, GLib.IO_IN | GLib.IO_HUP, stop)
Gtk.main()

"""A stand-in desktop for host-checks.sh: notifications, the portal, and NetworkManager on a private bus.

Every call is one line in the log file. The title of a notification tells it what to do next.
"""

import sys

from gi.repository import Gio, GLib

XML = """
<node>
  <interface name="org.freedesktop.Notifications">
    <method name="GetCapabilities"><arg type="as" direction="out"/></method>
    <method name="Notify"><arg type="s" direction="in"/><arg type="u" direction="in"/><arg type="s" direction="in"/>
      <arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="as" direction="in"/>
      <arg type="a{sv}" direction="in"/><arg type="i" direction="in"/><arg type="u" direction="out"/></method>
    <method name="CloseNotification"><arg type="u" direction="in"/></method>
  </interface>
  <interface name="org.freedesktop.portal.Settings">
    <method name="Read"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
  </interface>
  <interface name="org.freedesktop.portal.FileChooser">
    <method name="OpenFile"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="a{sv}" direction="in"/>
      <arg type="o" direction="out"/></method>
    <method name="SaveFile"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="a{sv}" direction="in"/>
      <arg type="o" direction="out"/></method>
  </interface>
  <interface name="org.freedesktop.NetworkManager">
    <property name="Metered" type="u" access="read"/>
  </interface>
</node>
"""

log = open(sys.argv[1], "a", buffering=1, encoding="utf-8")
bus = Gio.bus_get_sync(Gio.BusType.SESSION)
node = Gio.DBusNodeInfo.new_for_xml(XML)
last_id = 0
failures = 0

NOTIFY = ("/org/freedesktop/Notifications", "org.freedesktop.Notifications")
SETTINGS = ("/org/freedesktop/portal/desktop", "org.freedesktop.portal.Settings")


def emit(where, name, value, to=None):
    bus.emit_signal(to, where[0], where[1], name, value)


def change_settings():
    for space, key, value in [
        ("org.freedesktop.appearance", "color-scheme", GLib.Variant("u", 2)),
        ("org.gnome.desktop.interface", "enable-animations", GLib.Variant("b", False)),
        ("org.gnome.desktop.interface", "other", GLib.Variant("s", "x")),
    ]:
        emit(SETTINGS, "SettingChanged", GLib.Variant("(ssv)", (space, key, value)))
    changed = GLib.Variant("(sa{sv}as)", ("org.freedesktop.NetworkManager", {"Metered": GLib.Variant("u", 3)}, []))
    emit(("/org/freedesktop/NetworkManager", "org.freedesktop.DBus.Properties"), "PropertiesChanged", changed)


def notify(sender, args, call):
    global last_id, failures
    app, replaces, _icon, title, body, actions, hints, _limit = args
    log.write(f"notify {app} {replaces} [{title}] [{body}] {','.join(actions)} {hints.get('image-path')} {hints['urgency']}\n")
    if title == "fail" and failures < 1:
        failures += 1
        return call.return_dbus_error("org.example.No", "no")
    # "forgets" gives a new number for a replace, as some servers do.
    if replaces and title != "forgets":
        number = replaces
    else:
        last_id += 1
        number = last_id
    call.return_value(GLib.Variant("(u)", (number,)))
    if title == "click":
        emit(NOTIFY, "ActionInvoked", GLib.Variant("(us)", (number + 1000, "default")))
        emit(NOTIFY, "ActionInvoked", GLib.Variant("(us)", (number, "default")))
    if title == "change":
        change_settings()
    if title == "gone":
        emit(NOTIFY, "NotificationClosed", GLib.Variant("(uu)", (number, 2)))


def choose(sender, method, args, call):
    parent, title, options = args
    path = f"/org/freedesktop/portal/desktop/request/{sender[1:].replace('.', '_')}/{options['handle_token']}"
    log.write(f"{method} [{parent}] [{title}] {options.get('multiple')} {options.get('current_name')} {options.get('filters')}\n")
    if title == "fail":
        return call.return_dbus_error("org.example.No", "no")
    if title == "old portal":
        path += "_other"
    uris = ["file:///tmp/a%20b.png", "file:///tmp/%C3%A9.mp4"] if method == "OpenFile" else ["file:///tmp/" + options["current_name"]]
    response = (1, {}) if title == "cancel" else (0, {"uris": GLib.Variant("as", uris)})
    answer = GLib.Variant("(ua{sv})", response)

    def respond():
        emit((path, "org.freedesktop.portal.Request"), "Response", answer, sender)
        return False

    if title == "fast":
        respond()
    elif title != "open":
        GLib.timeout_add(50, respond)
    call.return_value(GLib.Variant("(o)", (path,)))


def on_call(_bus, sender, _path, _interface, method, args, call):
    args = args.unpack()
    if method == "GetCapabilities":
        call.return_value(GLib.Variant("(as)", (["body", "body-markup"],)))
    elif method == "Notify":
        notify(sender, args, call)
    elif method == "CloseNotification":
        log.write(f"close {args[0]}\n")
        call.return_value(None)
        emit(NOTIFY, "NotificationClosed", GLib.Variant("(uu)", (args[0], 3)))
    elif method == "Read" and args == ("org.freedesktop.appearance", "color-scheme"):
        call.return_value(GLib.Variant("(v)", (GLib.Variant("v", GLib.Variant("u", 1)),)))
    elif method == "Read":
        call.return_dbus_error("org.freedesktop.portal.Error.NotFound", "no such setting")
    else:
        choose(sender, method, args, call)


def on_get(*_args):
    return GLib.Variant("u", 4)


paths = {
    "org.freedesktop.Notifications": "/org/freedesktop/Notifications",
    "org.freedesktop.portal.Settings": "/org/freedesktop/portal/desktop",
    "org.freedesktop.portal.FileChooser": "/org/freedesktop/portal/desktop",
    "org.freedesktop.NetworkManager": "/org/freedesktop/NetworkManager",
}
for interface in node.interfaces:
    bus.register_object(paths[interface.name], interface, on_call, on_get, None)
for name in ["org.freedesktop.Notifications", "org.freedesktop.portal.Desktop", "org.freedesktop.NetworkManager"]:
    Gio.bus_own_name_on_connection(bus, name, Gio.BusNameOwnerFlags.NONE, None, None)


def on_count(_bus, _sender, path, _interface, _signal, args):
    log.write(f"count {path} {args.unpack()}\n")


bus.signal_subscribe(None, "com.canonical.Unity.LauncherEntry", "Update", None, None, Gio.DBusSignalFlags.NONE, on_count)
bus.flush_sync()
log.write("ready\n")
GLib.MainLoop().run()

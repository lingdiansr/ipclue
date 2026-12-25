#!/usr/bin/env python3
"""Probe the xdg-desktop-portal Location interface from host or Flatpak."""

import os
import sys

import gi

gi.require_version("GLib", "2.0")
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

PORTAL_BUS = "org.freedesktop.portal.Desktop"
PORTAL_PATH = "/org/freedesktop/portal/desktop"
LOCATION_IFACE = "org.freedesktop.portal.Location"
REQUEST_IFACE = "org.freedesktop.portal.Request"


def sender_token(unique_name: str) -> str:
    name = unique_name[1:] if unique_name.startswith(":") else unique_name
    return name.replace(".", "_")


def fail(message: str) -> int:
    print(f"portal_probe: {message}", file=sys.stderr, flush=True)
    return 1


def main() -> int:
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    if bus is None:
        return fail("cannot connect to the session bus")
    sandboxed = "yes" if os.path.exists("/.flatpak-info") else "no"
    print(f"sandboxed={sandboxed}", flush=True)

    pid = os.getpid()
    session_token = f"ipclue_e2e_{pid}_session"
    handle_token = f"ipclue_e2e_{pid}_start"
    unique_name = bus.get_unique_name()
    if not unique_name:
        return fail("session bus connection has no unique name")
    request_path = f"{PORTAL_PATH}/request/{sender_token(unique_name)}/{handle_token}"

    state = {"session": None, "response": None, "location": None, "error": None}
    loop = GLib.MainLoop()

    def maybe_quit() -> None:
        if state["response"] is None:
            return
        if state["response"] != 0 or state["location"] is not None:
            loop.quit()

    def on_location(_conn, _sender, _path, _iface, _signal, params):
        try:
            session_handle, location = params.unpack()
        except Exception as exc:
            state["error"] = f"cannot parse LocationUpdated: {exc}"
            loop.quit()
            return
        if state["session"] is not None and session_handle != state["session"]:
            return
        state["location"] = location
        maybe_quit()

    def on_response(_conn, _sender, _path, _iface, _signal, params):
        try:
            response, _results = params.unpack()
        except Exception as exc:
            state["error"] = f"cannot parse Response: {exc}"
            loop.quit()
            return
        state["response"] = response
        if response == 0:

            def location_timeout():
                if state["location"] is None:
                    state["error"] = "timed out waiting for LocationUpdated"
                    loop.quit()
                return False

            GLib.timeout_add_seconds(30, location_timeout)
        maybe_quit()

    location_sub = bus.signal_subscribe(
        None,
        LOCATION_IFACE,
        "LocationUpdated",
        PORTAL_PATH,
        None,
        Gio.DBusSignalFlags.NONE,
        on_location,
    )
    response_sub = None
    try:
        reply = bus.call_sync(
            PORTAL_BUS,
            PORTAL_PATH,
            LOCATION_IFACE,
            "CreateSession",
            GLib.Variant(
                "(a{sv})",
                (
                    {
                        "session_handle_token": GLib.Variant("s", session_token),
                        "accuracy": GLib.Variant("u", 2),
                        "distance-threshold": GLib.Variant("u", 0),
                        "time-threshold": GLib.Variant("u", 0),
                    },
                ),
            ),
            GLib.VariantType("(o)"),
            Gio.DBusCallFlags.NONE,
            30000,
            None,
        )
        session_handle = reply.unpack()[0]
        state["session"] = session_handle

        response_sub = bus.signal_subscribe(
            None,
            REQUEST_IFACE,
            "Response",
            request_path,
            None,
            Gio.DBusSignalFlags.NONE,
            on_response,
        )
        start_reply = bus.call_sync(
            PORTAL_BUS,
            PORTAL_PATH,
            LOCATION_IFACE,
            "Start",
            GLib.Variant(
                "(osa{sv})",
                (
                    session_handle,
                    "",
                    {"handle_token": GLib.Variant("s", handle_token)},
                ),
            ),
            GLib.VariantType("(o)"),
            Gio.DBusCallFlags.NONE,
            30000,
            None,
        )
        returned_request_path = start_reply.unpack()[0]
        if returned_request_path != request_path:
            return fail(
                f"request path mismatch: expected {request_path}, got {returned_request_path}"
            )

        def response_timeout():
            state["error"] = "timed out waiting for Response"
            loop.quit()
            return False

        response_timeout_id = GLib.timeout_add_seconds(120, response_timeout)
        loop.run()
        GLib.source_remove(response_timeout_id)
    finally:
        bus.signal_unsubscribe(location_sub)
        if response_sub is not None:
            bus.signal_unsubscribe(response_sub)

    if state["error"] is not None:
        return fail(state["error"])
    response = state["response"]
    if response is None:
        return fail("no Response received")
    if response != 0:
        print(f"response={response}", flush=True)
        return fail(f"portal refused the location session (response={response})")
    location = state["location"]
    if location is None:
        return fail("no LocationUpdated received")
    missing = [
        key for key in ("Latitude", "Longitude", "Accuracy") if key not in location
    ]
    if missing:
        return fail(f"location vardict missing {', '.join(missing)}")
    print("response=0", flush=True)
    print(f"session={state['session']}", flush=True)
    print(f"Latitude={location['Latitude']}", flush=True)
    print(f"Longitude={location['Longitude']}", flush=True)
    print(f"Accuracy={location['Accuracy']}", flush=True)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as exc:
        print(f"portal_probe: unexpected error: {exc}", file=sys.stderr, flush=True)
        sys.exit(1)

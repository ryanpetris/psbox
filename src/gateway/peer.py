"""D-Bus clients and portal used by the two_private_buses Rust test."""

import os
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path
from subprocess import PIPE, Popen

import dbus
import dbus.lowlevel as wire
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib


PORTAL = "org.freedesktop.portal.Desktop"
DESKTOP = "/org/freedesktop/portal/desktop"
REQUEST = "org.freedesktop.portal.Request"
OPEN_URI = "org.freedesktop.portal.OpenURI"
FILE_CHOOSER = "org.freedesktop.portal.FileChooser"
SCREENSHOT = "org.freedesktop.portal.Screenshot"
NOTIFICATIONS = "org.freedesktop.Notifications"
TALK = "org.example.GatewayTalk"


@contextmanager
def bus(directory, name):
    socket = str(directory / name)
    template = Path(__file__).parents[1] / "assets/session-bus.conf"
    config = directory / (name + ".conf")
    config.write_text(template.read_text().replace("@SOCKET@", socket)
                      .replace("@SERVICES@", str(directory / "services"))
                      .replace("@HOME_SERVICES@", str(directory / "services")))
    with Popen(["dbus-daemon", "--nofork", "--print-address=1", "--config-file", config],
               stdout=PIPE, text=True) as daemon:
        try:
            assert daemon.stdout.readline().startswith("unix:path=" + socket + ",")
            yield daemon
        finally:
            daemon.terminate()


def connect(socket):
    conn = dbus.bus.BusConnection("unix:path=" + str(socket))
    conn.set_exit_on_disconnect(False)
    return conn


def wait_for(check, label):
    end = time.monotonic() + 8
    context = GLib.MainContext.default()
    while not check():
        if time.monotonic() >= end:
            raise AssertionError(f"timed out waiting for {label}")
        if not context.iteration(False):
            time.sleep(0.001)


def take(queue, label):
    wait_for(lambda: queue, label)
    return queue.pop(0)


def fd_with(contents):
    with tempfile.TemporaryFile() as file:
        file.write(contents)
        file.seek(0)
        return dbus.types.UnixFd(file)


def contents(fd):
    with os.fdopen(fd.take(), "rb") as file:
        return file.read()


def path_for(unique, token):
    return DESKTOP + "/request/" + unique[1:].replace(".", "_") + "/" + token


def own(connection, name, flags=0):
    result = connection.request_name(name, flags | dbus.bus.NAME_FLAG_DO_NOT_QUEUE)
    assert result == dbus.bus.REQUEST_NAME_REPLY_PRIMARY_OWNER, (name, result)


def reply(service, call, signature="", *args):
    message = wire.MethodReturnMessage(call)
    if signature:
        message.append(*args, signature=signature)
    service.send_message(message)


def respond(portal, dest, token, results):
    message = wire.SignalMessage(path_for(dest, token), REQUEST, "Response")
    message.set_destination(dest)
    message.append(0, results, signature="ua{sv}")
    portal.send_message(message)


def run(directory, daemon):
    host = connect(directory / "host")
    first = connect(directory / "private")
    second = connect(directory / "private")
    own(host, PORTAL, dbus.bus.NAME_FLAG_ALLOW_REPLACEMENT)
    own(host, TALK)
    talk_owner = second.get_name_owner(TALK)
    arrivals = []
    responses = {}
    signals = []

    def host_filter(connection, message):
        if message.get_type() == wire.MESSAGE_TYPE_METHOD_CALL:
            arrivals.append((connection, message))
            return wire.HANDLER_RESULT_HANDLED
        return wire.HANDLER_RESULT_NOT_YET_HANDLED

    def signal_filter(_, message):
        if message.get_type() == wire.MESSAGE_TYPE_SIGNAL and message.get_interface() == REQUEST:
            signals.append(message)
        return wire.HANDLER_RESULT_NOT_YET_HANDLED

    host.add_message_filter(host_filter)
    first.add_message_filter(signal_filter)

    def call(client, label, dest, path, iface, member, signature="", *args):
        message = wire.MethodCallMessage(dest, path, iface, member)
        if signature:
            message.append(*args, signature=signature)

        def received(reply):
            responses[label] = reply

        client.send_message_with_reply(message, received, 12)

    def receive(label, error=None, sender=None):
        wait_for(lambda: label in responses, label)
        message = responses.pop(label)
        if error:
            assert message.get_type() == wire.MESSAGE_TYPE_ERROR and message.get_error_name() == error
        else:
            assert message.get_type() == wire.MESSAGE_TYPE_METHOD_RETURN, (
                message.get_error_name(), message.get_args_list()
            )
        if sender is not None:
            assert message.get_sender() == sender
        return message.get_args_list()

    def arrival(service, member):
        connection, msg = take(arrivals, member)
        assert connection == service and msg.get_member() == member, (connection, msg.get_member(), member)
        return msg

    def registration(service):
        message = arrival(service, "Register")
        assert (message.get_path(), message.get_interface()) == (DESKTOP, "org.freedesktop.host.portal.Registry")
        assert message.get_args_list() == ["org.example.GatewayTest", {}]
        return message

    def transfer(client, label, destination=TALK):
        call(client, label, destination, "/test", TALK, "Transfer", "sh", label, fd_with(label.encode()))

    def request(client, service, sender, token, member="OpenFile"):
        options = {"handle_token": token}
        if member == "OpenFile":
            call(client, token, PORTAL, DESKTOP, FILE_CHOOSER, member, "ssa{sv}", "", "Choose", options)
        else:
            call(client, token, PORTAL, DESKTOP, SCREENSHOT, member, "sa{sv}", "", options)
        message = arrival(service, member)
        assert (message.get_sender(), message.get_destination()) == (sender, service.get_unique_name())
        reply(service, message, "o", path_for(sender, token))
        path = path_for(client.get_unique_name(), token)
        assert receive(token) == [path]
        return path

    def ended(client, *paths):
        wait_for(lambda: len(signals) >= len(paths), "terminal Responses")
        assert sorted(signal.get_path() for signal in signals) == sorted(paths)
        for signal in signals:
            assert signal.get_destination() == client.get_unique_name()
            assert signal.get_member() == "Response"
            assert signal.get_args_list() == [2, {}]
        signals.clear()

    calls = []
    senders = {}
    for client, label, destination in [(first, "one", TALK), (first, "two", talk_owner), (second, "three", TALK)]:
        transfer(client, label, destination)
        if client not in senders:
            register = registration(host)
            senders[client] = register.get_sender()
            reply(host, register)
        message = arrival(host, "Transfer")
        assert message.get_sender() == senders[client]
        value, fd = message.get_args_list()
        assert value == label and contents(fd) == label.encode()
        calls.append((label, message))

    first_host, second_host = senders[first], senders[second]
    assert first_host != second_host
    for label, message in reversed(calls):
        reply(host, message, "h", fd_with(("out " + label).encode()))
        fd, = receive(label, sender=talk_owner)
        assert contents(fd) == ("out " + label).encode()

    private_name = first.get_unique_name()
    private_path = request(first, host, first_host, "file")
    assert private_path != path_for(first_host, "file")
    call(first, "close_after_selection", PORTAL, private_path, REQUEST, "Close")
    close = arrival(host, "Close")
    assert close.get_path() == path_for(first_host, "file")
    respond(host, first_host, "file", {"uris": dbus.Array(["file:///host/selected%20file"], signature="s")})
    unknown_method = "org.freedesktop.DBus.Error.UnknownMethod"
    host.send_message(wire.ErrorMessage(close, unknown_method, "request already ended"))
    signal = take(signals, "chooser Response")
    assert (signal.get_destination(), signal.get_path()) == (private_name, private_path)
    assert signal.get_member() == "Response"
    assert signal.get_args_list() == [0, {"uris": ["file:///sandbox/selected%20file"]}]
    receive("close_after_selection", unknown_method)

    color_path = request(first, host, first_host, "picked", "PickColor")
    rgb = dbus.Struct((0.25, 0.5, 0.75), signature="ddd")
    respond(host, first_host, "picked", {"color": rgb})
    signal = take(signals, "PickColor Response")
    assert (signal.get_destination(), signal.get_path()) == (private_name, color_path)
    assert signal.get_member() == "Response" and signal.get_signature() == "ua{sv}"
    assert signal.get_args_list() == [0, {"color": rgb}]

    closed_path = request(first, host, first_host, "closed_file")
    call(first, "close_file", PORTAL, closed_path, REQUEST, "Close")
    close = arrival(host, "Close")
    assert close.get_path() == path_for(first_host, "closed_file")
    reply(host, close)
    receive("close_file")

    closed_path = request(first, host, first_host, "closed_screenshot", "Screenshot")
    close = wire.MethodCallMessage(PORTAL, closed_path, REQUEST, "Close")
    close.set_no_reply(True)
    first.send_message(close)
    close = arrival(host, "Close")
    assert close.get_path() == path_for(first_host, "closed_screenshot") and not close.get_no_reply()
    reply(host, close)

    file_path = request(first, host, first_host, "replaced_file")
    screenshot_path = request(first, host, first_host, "replaced_screenshot", "Screenshot")
    color_path = request(first, host, first_host, "replaced_color", "PickColor")
    call(first, "close_failed", PORTAL, screenshot_path, REQUEST, "Close")
    host.send_message(wire.ErrorMessage(arrival(host, "Close"), unknown_method, "close failed"))
    receive("close_failed", unknown_method)

    portal_owner = first.get_name_owner(PORTAL)
    call(first, "unavailable", NOTIFICATIONS, "/org/freedesktop/Notifications", NOTIFICATIONS, "GetCapabilities")
    receive("unavailable", "org.freedesktop.DBus.Error.ServiceUnknown", portal_owner)
    own(host, NOTIFICATIONS)

    call(first, "late", PORTAL, DESKTOP, FILE_CHOOSER, "OpenFile",
         "ssa{sv}", "", "Choose", {"handle_token": "late"})
    late = arrival(host, "OpenFile")
    call(first, "cancelled", PORTAL, DESKTOP, OPEN_URI, "OpenURI", "ssa{sv}",
         "", "https://example.org/cancelled", {"handle_token": "cancelled"})
    cancelled = arrival(host, "OpenURI")

    departing = connect(directory / "private")
    departing_name = departing.get_unique_name()
    call(departing, "delayed", PORTAL, DESKTOP, OPEN_URI, "OpenURI", "ssa{sv}",
         "", "https://example.org/delayed", {"handle_token": "delayed"})
    reply(host, registration(host))
    delayed = arrival(host, "OpenURI")
    departing_host = delayed.get_sender()

    replacement = connect(directory / "host")
    replacement.add_message_filter(host_filter)
    own(replacement, PORTAL, dbus.bus.NAME_FLAG_REPLACE_EXISTING)

    def notification_barrier(client):
        # Notifications share the gateway's private portal connection and bypass portal registration.
        call(client, "notify", NOTIFICATIONS, "/org/freedesktop/Notifications", NOTIFICATIONS, "GetCapabilities")
        reply(host, arrival(host, "GetCapabilities"), "as", [])
        assert receive("notify") == [[]]

    # A host reply received after NameOwnerChanged lets the gateway observe the new owner.
    notification_barrier(first)
    ended(first, file_path, screenshot_path, color_path)
    reply(host, late, "o", path_for(first_host, "late"))
    receive("late", "org.freedesktop.DBus.Error.Failed", portal_owner)
    cancelled_error = "org.freedesktop.portal.Error.Cancelled"
    host.send_message(wire.ErrorMessage(cancelled, cancelled_error, "cancelled"))
    assert receive("cancelled", cancelled_error, portal_owner) == ["cancelled"]
    tokens = ("first", "last")
    for token in tokens:
        call(first, token, PORTAL, DESKTOP, OPEN_URI, "OpenURI", "ssa{sv}",
             "", "https://example.org/" + token, {"handle_token": token})
    register = registration(replacement)
    assert register.get_sender() == first_host
    notification_barrier(first)
    reply(replacement, register)
    for token in tokens:
        opened = arrival(replacement, "OpenURI")
        assert (opened.get_sender(), opened.get_destination()) == (first_host, replacement.get_unique_name())
        assert opened.get_args_list()[2]["handle_token"] == token
        reply(replacement, opened, "o", path_for(first_host, token))
        assert receive(token) == [path_for(private_name, token)]

    respond(replacement, first_host, "first", {})
    assert take(signals, "first OpenURI Response").get_path() == path_for(private_name, "first")
    first.close()
    wait_for(lambda: not second.name_has_owner(private_name), "client departure")
    departing.close()
    wait_for(lambda: not second.name_has_owner(departing_name), "delayed caller's departure")
    call(second, "departing_file", PORTAL, DESKTOP, FILE_CHOOSER, "OpenFile",
         "ssa{sv}", "", "Choose", {"handle_token": "departing_file"})
    reply(replacement, registration(replacement))
    chooser = arrival(replacement, "OpenFile")
    assert chooser.get_sender() == second_host
    reply(replacement, chooser, "o", path_for(second_host, "departing_file"))
    assert receive("departing_file") == [path_for(second.get_unique_name(), "departing_file")]
    request(second, replacement, second_host, "departing_color", "PickColor")
    # The gateway observes the OpenURI callers' departures before this one.
    second.close()
    wait_for(lambda: not host.name_has_owner(second_host), "chooser client's host connection to close")
    assert host.name_has_owner(departing_host)
    reply(host, delayed, "o", path_for(departing_host, "delayed"))
    wait_for(lambda: not host.name_has_owner(departing_host), "delayed caller's host connection to close")
    assert host.name_has_owner(first_host)
    respond(replacement, first_host, "last", {})
    wait_for(lambda: not host.name_has_owner(first_host), "host connection to close")

    third = connect(directory / "private")
    third.add_message_filter(signal_filter)
    transfer(third, "unfinished")
    register = registration(replacement)
    third_host = register.get_sender()
    reply(replacement, register)
    assert arrival(host, "Transfer").get_sender() == third_host
    file_path = request(third, replacement, third_host, "disconnected_file")
    screenshot_path = request(third, replacement, third_host, "disconnected_screenshot", "Screenshot")
    color_path = request(third, replacement, third_host, "disconnected_color", "PickColor")
    daemon.terminate()
    receive("unfinished", "org.freedesktop.DBus.Error.NoReply", talk_owner)
    ended(third, file_path, screenshot_path, color_path)


if __name__ == "__main__":
    DBusGMainLoop(set_as_default=True)
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="psbox-gateway-") as tmp:
        directory = Path(tmp)
        for source in ("local", "system"):
            (directory / "services" / source).mkdir(parents=True)
        with bus(directory, "host") as daemon, bus(directory, "private"):
            print(tmp, flush=True)
            if sys.stdin.readline() == "ready\n":
                run(directory, daemon)

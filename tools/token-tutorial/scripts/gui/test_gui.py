"""Offline lost-session checks; no live app input or screenshots."""

import importlib.util
from pathlib import Path
from types import SimpleNamespace

import pytest


@pytest.fixture
def module():
    spec = importlib.util.spec_from_file_location(
        "tutorial_gui_test", Path(__file__).with_name("gui.py")
    )
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class Node:
    name = ""

    def __init__(self, *, bus=":1.target", children=(), frame=False):
        self.name = "" if frame else "dash-evo-tool"
        self.app = SimpleNamespace(bus_name=bus)
        self.children = children
        self.frame = frame

    def __iter__(self):
        return iter(self.children)

    def queryComponent(self):
        if not self.frame:
            raise NotImplementedError()
        return SimpleNamespace(getExtents=lambda _: (0, 0, 1920, 1080))

    def getRoleName(self):
        return "frame"

    def get_process_id(self):
        return 4242


def fake_gui(module, tmp_path, apps):
    gui = module.Gui.__new__(module.Gui)
    gui.spi = SimpleNamespace(
        Registry=SimpleNamespace(getDesktop=lambda _: apps), DESKTOP_COORDS=0
    )
    gui.app_bus_name = ":1.target"
    gui.evidence = tmp_path
    return gui


@pytest.mark.parametrize("apps", [[], [Node(bus=":1.other")], [Node()]])
def test_lost_or_unreadable_app_does_not_satisfy_absence(module, tmp_path, apps):
    gui = fake_gui(module, tmp_path, apps)
    with pytest.raises(RuntimeError):
        gui.wait({"name": "Success"}, timeout=1, absent=True)


@pytest.mark.parametrize("apps", [[], [Node(bus=":1.other")], [Node()]])
def test_lost_or_unreadable_app_cannot_be_screenshotted(
    module, tmp_path, monkeypatch, apps
):
    gui = fake_gui(module, tmp_path, apps)
    calls = []
    monkeypatch.setattr(module, "command", lambda *args: calls.append(args))
    with pytest.raises(RuntimeError):
        gui.screenshot("missing-app")
    assert calls == []


def test_real_absence_with_readable_app_is_allowed(module, tmp_path):
    gui = fake_gui(module, tmp_path, [Node(children=[Node(frame=True)])])
    assert gui.wait({"name": "Gone"}, timeout=1, absent=True) is None


def test_readable_app_allows_screenshot(module, tmp_path, monkeypatch):
    gui = fake_gui(module, tmp_path, [Node(children=[Node(frame=True)])])
    calls = []
    monkeypatch.setattr(module, "command", lambda *args: calls.append(args))
    assert gui.screenshot("present-app") == tmp_path / "present-app.png"
    assert len(calls) == 1


def session(tmp_path, **changes):
    import json
    import os

    data = {
        "display": ":100",
        "dbus": "unix:path=/synthetic/bus",
        "xauthority": "/synthetic/xauthority",
        "app_pid": os.getpid(),
        "window_id": "12345",
        "atspi_bus_name": ":1.target",
        "atspi_host_pid": 4242,
    }
    data.update(changes)
    path = tmp_path / "session.json"
    path.write_text(json.dumps({k: v for k, v in data.items() if v is not None}))
    return path


@pytest.fixture
def desktop(module, monkeypatch):
    import os
    import sys

    calls, apps = [], [Node(children=[Node(frame=True)])]
    monkeypatch.setitem(
        sys.modules,
        "pyatspi",
        SimpleNamespace(Registry=SimpleNamespace(getDesktop=lambda _: apps)),
    )
    for name in ("DISPLAY", "DBUS_SESSION_BUS_ADDRESS", "XAUTHORITY"):
        monkeypatch.setenv(name, os.environ.get(name, ""))
    for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
        monkeypatch.delenv(name, raising=False)

    def command(*args):
        calls.append(args)
        return str(os.getpid()) if args[1] == "getwindowpid" else ""

    monkeypatch.setattr(module, "command", command)
    return calls, apps


@pytest.mark.parametrize(
    "missing", ["window_id", "atspi_bus_name", "app_pid", "xauthority"]
)
def test_incomplete_session_manifest_is_refused_before_input(
    module, tmp_path, desktop, missing
):
    with pytest.raises(RuntimeError, match="incomplete"):
        module.Gui(tmp_path, session(tmp_path, **{missing: None}))
    assert desktop[0] == []


def test_window_of_another_process_is_never_activated(
    module, tmp_path, desktop, monkeypatch
):
    calls, _ = desktop
    monkeypatch.setattr(module, "command", lambda *args: calls.append(args) or "1")
    with pytest.raises(RuntimeError, match="window"):
        module.Gui(tmp_path, session(tmp_path))
    assert not any("windowactivate" in call for call in calls)


def test_registration_of_another_process_is_never_used(module, tmp_path, desktop):
    calls, _ = desktop
    with pytest.raises(RuntimeError, match="accessibility"):
        module.Gui(tmp_path, session(tmp_path, atspi_host_pid=1))
    assert not any("windowactivate" in call for call in calls)


def test_verified_session_activates_only_the_recorded_window(module, tmp_path, desktop):
    calls, _ = desktop
    module.Gui(tmp_path, session(tmp_path))
    assert ("xdotool", "windowactivate", "--sync", "12345") in calls
    assert module.os.environ["XAUTHORITY"] == "/synthetic/xauthority"
    assert not any("search" in call for call in calls)


class Element:
    def __init__(self, name, role, children=()):
        self.name, self.role, self.children = name, role, list(children)

    def __iter__(self):
        return iter(self.children)

    def queryComponent(self):
        return SimpleNamespace(getExtents=lambda _: (10, 10, 200, 40))

    def getRoleName(self):
        return self.role


def screen(*elements):
    return Node(children=[Element("", "frame", elements)])


@pytest.mark.parametrize(
    "element",
    [Element("", "password text"), Element("Enter the wallet password", "label")],
)
def test_credential_prompt_blocks_screenshots(module, tmp_path, monkeypatch, element):
    gui = fake_gui(module, tmp_path, [screen(element)])
    calls = []
    monkeypatch.setattr(module, "command", lambda *args: calls.append(args))
    with pytest.raises(RuntimeError, match="Sensitive"):
        gui.screenshot("prompt")
    assert calls == []


class Recorder:
    started = []

    def __init__(self, args, **_):
        self.path = Path(args[-1])
        self.path.write_bytes(b"synthetic frames")
        self.returncode = None
        Recorder.started.append(self.path)

    def poll(self):
        return self.returncode

    def send_signal(self, _):
        self.returncode = 255

    def wait(self, timeout=None):
        return self.returncode


@pytest.fixture
def recording(module, tmp_path, monkeypatch):
    Recorder.started = []
    tree = screen(Element("Ready", "label"))
    gui = fake_gui(module, tmp_path, [tree])
    gui.display = ":100"
    monkeypatch.setattr(module, "command", lambda *args: None)
    monkeypatch.setattr(module.subprocess, "Popen", Recorder)
    return gui, tree, tmp_path / "captures" / "03.mkv"


@pytest.mark.parametrize("role", ["text", "entry"])
@pytest.mark.parametrize("label", ["Recovery phrase", "Private key", "Wallet password"])
def test_recording_refuses_visible_credential_input(module, recording, role, label):
    gui, tree, output = recording
    output.parent.mkdir()
    tree.children[0].children.append(Element(label, role))
    spec = {"steps": [{"action": "wait", "target": {"name": "Ready"}}]}

    with pytest.raises(module.SensitiveScreen, match="Sensitive form detected"):
        gui.scene(spec, output)

    assert Recorder.started == []


def test_recorded_scene_cannot_click_into_a_credential_prompt(recording):
    gui, _, output = recording
    output.parent.mkdir()
    spec = {"steps": [{"action": "click", "target": {"name": "Unlock Wallet"}}]}
    with pytest.raises(ValueError, match="credential"):
        gui.scene(spec, output)
    assert Recorder.started == []


def test_prompt_during_hold_stops_and_discards_the_clip(module, recording, monkeypatch):
    gui, tree, output = recording
    output.parent.mkdir()
    monkeypatch.setattr(
        module.time,
        "sleep",
        lambda _: tree.children[0].children.append(Element("", "password text")),
    )
    with pytest.raises(RuntimeError, match="Sensitive"):
        gui.scene({"steps": [{"action": "hold", "seconds": 2}]}, output)
    assert not output.exists()
    assert not any(path.exists() for path in Recorder.started)


def test_clip_appears_at_its_path_only_after_a_verified_scene(recording):
    gui, _, output = recording
    output.parent.mkdir()
    gui.scene({"steps": [{"action": "wait", "target": {"name": "Ready"}}]}, output)
    assert Recorder.started and Recorder.started[0] != output
    assert output.read_bytes() == b"synthetic frames"
    assert not Recorder.started[0].exists()


def test_interrupted_clip_stays_out_of_the_media_inputs(recording):
    gui, _, output = recording
    output.parent.mkdir()
    with pytest.raises(ValueError):
        gui.scene({"steps": [{"action": "unknown"}]}, output)
    assert not output.exists()
    assert Recorder.started[0].exists()
    assert Recorder.started[0].name == "03.incomplete.mkv"


class Uninspectable(Element):
    def __init__(self, role=None):
        super().__init__("", role or "")
        self.role_readable = role is not None

    def queryComponent(self):
        raise RuntimeError("component query failed")

    def getRoleName(self):
        if not self.role_readable:
            raise RuntimeError("role query failed")
        return self.role


@pytest.mark.parametrize("element", [Uninspectable("password text"), Uninspectable()])
def test_uninspectable_node_counts_as_sensitive(module, tmp_path, monkeypatch, element):
    gui = fake_gui(module, tmp_path, [screen(element)])
    calls = []
    monkeypatch.setattr(module, "command", lambda *args: calls.append(args))
    with pytest.raises(RuntimeError, match="Sensitive"):
        gui.screenshot("uninspectable")
    assert calls == []


def test_prompt_seen_after_capture_stops_discards_the_clip(
    module, recording, monkeypatch
):
    gui, tree, output = recording
    output.parent.mkdir()

    class LatePrompt(Recorder):
        def send_signal(self, signal):
            # The click's dialog reaches the accessibility tree only at stop time.
            tree.children[0].children.append(Element("", "password text"))
            super().send_signal(signal)

    monkeypatch.setattr(module.subprocess, "Popen", LatePrompt)
    with pytest.raises(RuntimeError, match="Sensitive"):
        gui.scene({"steps": [{"action": "wait", "target": {"name": "Ready"}}]}, output)
    assert not output.exists()
    assert not any(path.exists() for path in Recorder.started)


class StalledRecorder(Recorder):
    killed = False

    def send_signal(self, _):
        pass

    def wait(self, timeout=None):
        import subprocess

        if self.returncode is None and timeout is not None:
            raise subprocess.TimeoutExpired("ffmpeg", timeout)
        return self.returncode

    def kill(self):
        StalledRecorder.killed = True
        self.returncode = -9


@pytest.mark.parametrize("prompt", [True, False])
def test_stalled_recorder_is_killed_and_its_clip_deleted(
    module, recording, monkeypatch, prompt
):
    gui, tree, output = recording
    output.parent.mkdir()
    StalledRecorder.killed = False
    monkeypatch.setattr(module.subprocess, "Popen", StalledRecorder)
    if prompt:
        monkeypatch.setattr(
            module.time,
            "sleep",
            lambda _: tree.children[0].children.append(Element("", "password text")),
        )
    with pytest.raises(RuntimeError):
        gui.scene({"steps": [{"action": "hold", "seconds": 1}]}, output)
    assert StalledRecorder.killed
    assert not output.exists()
    assert not any(path.exists() for path in Recorder.started)


@pytest.mark.parametrize("command", [["list"], ["wait", "abandon", "--timeout", "1"]])
def test_inspection_never_prints_labels_of_a_credential_screen(
    module, tmp_path, monkeypatch, capsys, command
):
    seed_screen = screen(
        Element("3. Write down the passphrase on a piece of paper.", "heading"),
        Element("abandon", "label"),
    )
    gui = fake_gui(module, tmp_path, [seed_screen])
    monkeypatch.setattr(module, "Gui", lambda *_: gui)
    monkeypatch.setattr("sys.argv", ["gui.py", *command])
    with pytest.raises(RuntimeError, match="Sensitive"):
        module.main()
    assert "abandon" not in capsys.readouterr().out


@pytest.mark.parametrize("late", [False, True])
def test_accessibility_loss_discards_recording(module, recording, monkeypatch, late):
    gui, _, output = recording
    output.parent.mkdir()
    original = gui.scan

    def guard():
        if Recorder.started and (not late or recorder_stopped[0]):
            raise RuntimeError("accessibility lost")
        return original()

    recorder_stopped = [False]

    class LostRegistration(Recorder):
        def send_signal(self, signal):
            recorder_stopped[0] = True
            super().send_signal(signal)

    monkeypatch.setattr(module.subprocess, "Popen", LostRegistration)
    monkeypatch.setattr(gui, "scan", guard)
    with pytest.raises(RuntimeError, match="Accessibility inspection failed"):
        gui.scene({"steps": [{"action": "hold", "seconds": 0}]}, output)
    assert not output.exists()
    assert not any(path.exists() for path in Recorder.started)


def test_ambiguous_scene_error_preserves_incomplete_clip(recording):
    gui, tree, output = recording
    output.parent.mkdir()
    tree.children[0].children.append(Element("Ready", "label"))
    with pytest.raises(RuntimeError, match="Ambiguous"):
        gui.scene({"steps": [{"action": "wait", "target": {"name": "Ready"}}]}, output)
    assert not output.exists()
    assert Recorder.started[0].read_bytes() == b"synthetic frames"


@pytest.mark.parametrize("label", ["Wallet password", "Recovery phrase", "Private key"])
def test_unreadable_credential_label_is_refused(module, tmp_path, label):
    element = Uninspectable("label")
    element.name = label
    gui = fake_gui(module, tmp_path, [screen(element)])
    with pytest.raises(module.SensitiveScreen):
        gui.guard()


@pytest.mark.parametrize("state", ["prompt", "lost", "safe"])
def test_scene_error_checks_after_stop_preserving_original(
    module, recording, monkeypatch, state
):
    gui, tree, output = recording
    output.parent.mkdir()
    error = TimeoutError("scene timed out")
    checked = []
    original_scan = gui.scan

    class FinalState(Recorder):
        def send_signal(self, signal):
            super().send_signal(signal)
            if state == "prompt":
                tree.children[0].children.append(Element("", "password text"))

    def scan():
        if Recorder.started:
            checked.append(True)
            if state == "lost":
                raise RuntimeError("accessibility lost")
        return original_scan()

    def fail(*args):
        raise error

    monkeypatch.setattr(module.subprocess, "Popen", FinalState)
    monkeypatch.setattr(gui, "scan", scan)
    monkeypatch.setattr(gui, "wait", fail)
    with pytest.raises(TimeoutError) as caught:
        gui.scene({"steps": [{"action": "wait", "target": {"name": "Ready"}}]}, output)
    assert caught.value is error
    assert checked
    assert not output.exists()
    assert Recorder.started[0].exists() == (state == "safe")

#!/usr/bin/env python3
"""Isolated end-to-end smoke check for a compiled DeskBox (phonebox-agent) binary."""

import argparse
import json
import os
import pathlib
import re
import ssl
import subprocess
import tempfile
import time
import urllib.error
import urllib.request


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("executable", help="Path to phonebox-agent binary")
    parser.add_argument("--version", default="0.10.4")
    parser.add_argument("--port", type=int, default=18765)
    args = parser.parse_args()

    exe = pathlib.Path(args.executable).resolve()
    exe.chmod(exe.stat().st_mode | 0o111)

    install_dir = subprocess.check_output([str(exe), "--print-install-dir"], text=True).strip()
    assert install_dir.endswith("PhoneBox/app"), f"Unexpected install dir: {install_dir}"

    base = f"http://127.0.0.1:{args.port}"
    with tempfile.TemporaryDirectory(prefix="deskbox-smoke-") as work:
        cfg_path = pathlib.Path(work) / "config.json"
        cfg_path.write_text(
            json.dumps(
                {
                    "deviceSerial": "__smoke_no_device__",
                    "updates": {"auto": False},
                    "lan": {"enabled": False},
                    "claude": {"phoneApprovals": False},
                    "pages": [{"template": "home"}],
                    "rules": [],
                    "shortcuts": [{"id": "smoke-art", "label": "Art", "cmd": "builtin:lock"}],
                    "steam": {"enabled": False, "apiKey": "smoke-steam-key"},
                    "mqtt": {
                        "enabled": False,
                        "host": "broker.invalid",
                        "username": "smoke-mqtt-user",
                        "password": "smoke-mqtt-password",
                        "subscriptions": [{"topic": "smoke/secret-topic/+", "key": "smoke-key"}],
                        "actions": [
                            {
                                "id": "smoke-door",
                                "kind": "button",
                                "topic": "smoke/secret-action",
                                "payload": "smoke-secret-payload",
                            }
                        ],
                    },
                }
            )
        )

        with tempfile.TemporaryFile(mode="w+b") as log:
            proc = subprocess.Popen(
                [str(exe), "--config", str(cfg_path), "--port", str(args.port), "--no-menu-bar"],
                stdout=log,
                stderr=log,
            )

            def get_json(path: str):
                with urllib.request.urlopen(base + path, timeout=3) as resp:
                    return json.loads(resp.read().decode("utf-8"))

            def req_status(path: str, method: str = "GET", data=None, ctype=None):
                headers = {"Content-Type": ctype} if ctype else {}
                req = urllib.request.Request(base + path, data=data, method=method, headers=headers)
                try:
                    with urllib.request.urlopen(req, timeout=3) as r:
                        return r.status, r.headers.get("Content-Type", "")
                except urllib.error.HTTPError as err:
                    return err.code, ""

            try:
                deadline = time.monotonic() + 30
                state = None
                while time.monotonic() < deadline:
                    if proc.poll() is not None:
                        raise AssertionError("Agent exited before readiness")
                    try:
                        state = get_json("/api/state")
                        pc = state.get("pc") or {}
                        if pc.get("cpu") is not None and pc.get("ramTotalGb", 0) > 0:
                            break
                    except (OSError, ValueError):
                        pass
                    time.sleep(0.25)
                assert state and (state.get("pc") or {}).get("ramTotalGb", 0) > 0, "State readiness timeout"

                info = get_json("/api/info")
                assert info["version"] == args.version, f"Version mismatch: {info}"
                assert info["os"] == "macos", f"OS mismatch: {info}"

                catalog = get_json("/api/catalog")
                assert {"stack", "codexbar"} <= {w["type"] for w in catalog["widgets"]}
                with urllib.request.urlopen(base + "/panel/widgets/stack.js", timeout=3) as r:
                    assert b"W.stack" in r.read()

                # Local security gates
                try:
                    urllib.request.urlopen(
                        urllib.request.Request(
                            base + "/api/settings", headers={"Origin": "https://foreign.example"}
                        ),
                        timeout=3,
                    )
                    raise AssertionError("Foreign Origin accepted")
                except urllib.error.HTTPError as err:
                    assert err.code == 403

                assert req_status("/api/bridge/clipboard", "POST", b"{}", "application/json")[0] == 403

                # Extract USB TLS port and verify 401/403 enforcement
                usb_port = None
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline:
                    log.seek(0)
                    match = re.search(rb"phone USB port (\d+)", log.read())
                    if match:
                        usb_port = int(match.group(1))
                        break
                    time.sleep(0.2)
                assert usb_port is not None, "USB port missing in log"

                usb = f"https://127.0.0.1:{usb_port}"
                tls = ssl.create_default_context()
                tls.check_hostname = False
                tls.verify_mode = ssl.CERT_NONE

                def usb_status(path: str, method: str = "GET", headers=None):
                    req = urllib.request.Request(
                        usb + path,
                        method=method,
                        headers=headers or {},
                        data=b"{}" if method == "POST" else None,
                    )
                    try:
                        with urllib.request.urlopen(req, timeout=3, context=tls) as r:
                            return r.status
                    except urllib.error.HTTPError as err:
                        return err.code

                assert usb_status("/api/state") == 401
                assert usb_status("/api/state", headers={"Authorization": "Bearer " + "A" * 43}) == 401
                assert usb_status("/api/settings", headers={"Origin": "https://foreign.example"}) == 403

                # Secret redaction & MQTT off status
                settings_raw = urllib.request.urlopen(base + "/api/settings", timeout=3).read()
                settings_json = json.loads(settings_raw.decode("utf-8"))
                assert b"smoke-mqtt-password" not in settings_raw
                assert settings_json["mqtt"]["passwordSet"] is True
                assert b"smoke-steam-key" not in settings_raw

                phone_cfg = json.dumps(get_json("/api/config")).encode("utf-8")
                assert b"smoke-mqtt-password" not in phone_cfg
                assert b"smoke-mqtt-user" not in phone_cfg
                assert get_json("/api/mqtt/status") == {
                    "state": "off",
                    "lastMessageAt": None,
                    "errorKind": None,
                }

                # Self-closing SVG shortcut icon upload + read + delete
                art = "/api/shortcuts/icon?id=smoke-art&upload=true"
                assert req_status(art)[0] == 404
                assert (
                    req_status(
                        "/api/settings/shortcut-icon?id=smoke-art",
                        "POST",
                        b'<svg xmlns="http://www.w3.org/2000/svg"/>',
                        "image/svg+xml",
                    )[0]
                    == 200
                )
                assert req_status(art) == (200, "image/svg+xml")
                assert req_status("/api/settings/shortcut-icon?id=smoke-art", "DELETE")[0] == 200
                assert req_status(art)[0] == 404

                print(
                    json.dumps(
                        {
                            "ok": True,
                            "version": info["version"],
                            "os": info["os"],
                            "widgets": len(catalog["widgets"]),
                        }
                    )
                )
            except BaseException:
                log.seek(0)
                print(log.read().decode("utf-8", errors="replace"))
                raise
            finally:
                proc.terminate()
                try:
                    proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)


if __name__ == "__main__":
    main()

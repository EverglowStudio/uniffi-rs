"""Exercise archive, command and ArkUI boundaries without requiring DevEco."""
import io
import json
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace

import harmony
import run


class HarmonyTests(unittest.TestCase):
    def test_har_uses_generated_package_name_and_requires_local_arm64(self):
        with tempfile.TemporaryDirectory() as directory:
            har = Path(directory) / "renamed.har"
            for abi, location in [("arm64-v8a", "file:./types"), ("x86_64", "file:./types"),
                                  ("arm64-v8a", "1.0.0")]:
                manifest = dict(name="@group/example", dependencies={"libexample.so": location})
                with tarfile.open(har, "w:gz") as archive:
                    data = json.dumps(manifest).encode()
                    info = tarfile.TarInfo("package/oh-package.json5")
                    info.size = len(data)
                    archive.addfile(info, io.BytesIO(data))
                    archive.addfile(tarfile.TarInfo(f"package/libs/{abi}/libexample.so"))
                if abi == "arm64-v8a" and location.startswith("file:"):
                    self.assertEqual(harmony.package_name(har), "@group/example")
                else:
                    with self.assertRaisesRegex(ValueError, "standalone UniFFI HAR"):
                        harmony.package_name(har)

    def test_reject_nonlocal_devices_before_invoking_hdc(self):
        for device in ["", "emulator-5554", "192.0.2.1:5555", "127.0.0.1:5555 extra"]:
            with self.subTest(device=device), self.assertRaisesRegex(ValueError, "local HarmonyOS emulator"):
                harmony.run(SimpleNamespace(device=device), None, None)

    def test_zero_exit_status_is_insufficient(self):
        with self.assertRaisesRegex(RuntimeError, "screen is locked"):
            harmony.command(sys.executable, "-c", "print('screen is locked')", expect="start ability successfully.")

    def test_report_must_belong_to_this_visible_foreground_window(self):
        label = dict(attributes=dict(type="Text", id="uniffi-report", text="closed=true\nPASS"), children=[])
        window = dict(attributes=dict(bundleName="example", focused="true", visible="true"), children=[label])
        layout = dict(attributes={}, children=[label, window])
        self.assertEqual(run.check(harmony.report(layout, "example")), ["closed=true", "PASS"])
        self.assertIsNone(harmony.report(layout, "other"))
        for key in ["visible", "focused"]:
            window["attributes"][key] = "false"
            self.assertIsNone(harmony.report(layout, "example"))
            window["attributes"][key] = "true"
        label["attributes"]["text"] = "FAIL: runExample threw RangeError"
        with self.assertRaisesRegex(RuntimeError, "RangeError"):
            run.check(harmony.report(layout, "example"))


if __name__ == "__main__":
    unittest.main()

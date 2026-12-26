import json
from pathlib import Path
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import patch

import build
import run


class AppleLinkTests(unittest.TestCase):
    def test_cargo_native_libraries_are_scoped_to_the_selected_archive(self):
        flags = "-framework VideoToolbox -liconv -lc++ -framework AudioToolbox -liconv"
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder).resolve()
            manifest = root / "Cargo.toml"
            archive = root / "libexample.a"
            archive.touch()
            args = SimpleNamespace(platform="ios", manifest_path=manifest, features="", no_default_features=False)

            def note(path, libs):
                return {"reason": "compiler-message", "manifest_path": str(path),
                        "message": {"level": "note", "message": "native-static-libs: " + libs}}

            artifact = {"reason": "compiler-artifact", "manifest_path": str(manifest), "filenames": [str(archive)]}
            for copies in (0, 1, 2):
                events = [note(root / "other/Cargo.toml", "-lother"), artifact] + [note(manifest, flags)] * copies
                output = "\n".join(map(json.dumps, events))
                result = build.subprocess.CompletedProcess([], 0, stdout=output)
                with self.subTest(copies=copies), patch.object(build.subprocess, "run", return_value=result) as cargo:
                    if copies == 1:
                        self.assertEqual(build.build(args), (archive, ["--native-static-libs=" + flags]))
                        self.assertIn("--print=native-static-libs", cargo.call_args.args[0])
                    else:
                        with self.assertRaisesRegex(RuntimeError, "native-static-libs"):
                            build.build(args)

    def test_android_keeps_a_shared_library_without_apple_link_options(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder).resolve()
            archive = root / "libexample.so"
            archive.touch()
            args = SimpleNamespace(platform="android", manifest_path=root / "Cargo.toml",
                                   features="", no_default_features=False)
            event = {"reason": "compiler-artifact", "manifest_path": str(args.manifest_path),
                     "filenames": [str(archive)]}
            result = build.subprocess.CompletedProcess([], 0, stdout=json.dumps(event))
            with patch.object(build, "android_env"), patch.object(build.subprocess, "run", return_value=result) as cargo:
                self.assertEqual(build.build(args), (archive, []))
                self.assertNotIn("--print=native-static-libs", cargo.call_args.args[0])

    def test_swift_preserves_link_order_and_rejects_other_driver_options(self):
        flags = "-framework CoreMedia -lSystem -lbz2 -lc++ -lSystem"
        self.assertEqual(run.swift_link_flags(flags), flags.split())
        self.assertEqual(run.swift_link_flags(""), [])
        for invalid in ("-framework", "-framework -o", "-l", "-o Output", "-Xlinker @response", "-framework ../foo"):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                run.swift_link_flags(invalid)

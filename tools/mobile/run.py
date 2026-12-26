"""Build and exercise one generated UniFFI consumer on an explicit simulator."""
import argparse
import hashlib
import json
import os
import plistlib
import re
import subprocess
import tempfile
import time
import uuid
from pathlib import Path
from xml.etree import ElementTree
from zipfile import BadZipFile, ZipFile

import harmony

HERE = Path(__file__).resolve().parent


def command(*args, timeout=60, check=True):
    result = subprocess.run(args, check=check, stdout=subprocess.PIPE, text=True, timeout=timeout)
    return result.stdout.strip() if not result.returncode else ""


def one(pattern):
    matches = list(pattern)
    if len(matches) != 1:
        raise ValueError(f"Expected one module map, found {len(matches)}")
    return matches[0]


def check(report):
    lines = report.splitlines()
    if len(lines) < 2 or lines[-1] != "PASS":
        raise RuntimeError(f"Example failed: {report}")
    return lines


def swift_link_flags(value):
    # Keep rustc's link order, including repeated libraries. Only accept
    # native libraries and Apple framework names, never arbitrary driver flags.
    flags = value.split()
    words = iter(flags)
    for word in words:
        if word == "-framework":
            if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", next(words, "")):
                raise ValueError("Expected an Apple framework name")
        elif not re.fullmatch(r"-l[A-Za-z0-9_][A-Za-z0-9_+.-]*", word):
            raise ValueError("Unexpected native-static-libs option")
    return flags


def ios(args, root, bundle):
    sim = ("xcrun", "simctl")
    device = str(uuid.UUID(args.device)).upper()
    command(*sim, "bootstatus", device)
    sdk = command("xcrun", "--sdk", "iphonesimulator", "--show-sdk-path")
    app = root / "Example.app"
    app.mkdir()
    module = one(args.bindings.rglob("*.modulemap"))
    command("xcrun", "--sdk", "iphonesimulator", "swiftc", "-parse-as-library", "-swift-version", "6",
            "-strict-concurrency=complete", "-sdk", sdk, "-target", "arm64-apple-ios17.0-simulator",
            "-Xcc", f"-fmodule-map-file={module}", *sorted(args.bindings.rglob("*.swift")),
            HERE / "ExampleApp.swift", args.example, args.library, *swift_link_flags(args.native_static_libs),
            "-o", app / "Example", timeout=300)
    (app / "Info.plist").write_bytes(plistlib.dumps(dict(
        CFBundleIdentifier=bundle, CFBundleExecutable="Example", CFBundleName="Example",
        CFBundlePackageType="APPL", CFBundleShortVersionString="1.0", CFBundleVersion="1",
        CFBundleSupportedPlatforms=["iPhoneSimulator"], MinimumOSVersion="17.0",
        UIDeviceFamily=[1, 2], LSRequiresIPhoneOS=True, UILaunchScreen={},
    )))
    command("codesign", "--sign", "-", "--timestamp=none", app)
    command(*sim, "install", device, app)
    try:
        data = Path(command(*sim, "get_app_container", device, bundle, "data"))
        report = data / "Documents/report.txt"
        command(*sim, "launch", device, bundle)
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            if report.exists():
                return check(report.read_text(encoding="utf-8"))
            time.sleep(0.2)
        raise TimeoutError("No iOS example result")
    finally:
        command(*sim, "uninstall", device, bundle)


def check_android_archives():
    required = {
        "JNA_AAR": {"classes.jar", "jni/arm64-v8a/libjnidispatch.so"},
        "COROUTINES_JAR": {"kotlinx/coroutines/Job.class"},
    }
    for name, entries in required.items():
        try:
            path = Path(os.environ[name]).resolve(strict=True)
            with ZipFile(path) as archive:
                missing = entries.difference(archive.namelist())
        except (KeyError, OSError, BadZipFile) as error:
            raise ValueError(f"Set {name} to a readable archive, see tools/mobile/README.md") from error
        if missing:
            raise ValueError(f"Wrong {name} variant, missing {', '.join(sorted(missing))}")
        os.environ[name] = str(path)


def android(args, root, package):
    if not re.fullmatch(r"emulator-[0-9]+", args.device):
        raise ValueError("Specify the serial of a running ARM64 Android emulator")
    check_android_archives()
    adb = ("adb", "-s", args.device)
    if command(*adb, "shell", "getprop", "ro.product.cpu.abi") != "arm64-v8a":
        raise ValueError("An arm64-v8a emulator is required")
    subprocess.run(["bash", HERE / "build-android.sh", args.bindings, args.library, args.example, package],
                   cwd=root, check=True, timeout=360)
    command(*adb, "install", root / "example.apk")
    try:
        command(*adb, "shell", "am", "start", "-W", "-n", package + "/uniffi.example.MainActivity")
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            report = command(*adb, "shell", "run-as", package,
                             "sh -c 'if test -f files/report.txt; then cat files/report.txt; fi'", check=False)
            if report:
                lines = check(report)
                xml = command(*adb, "shell", "-tt", "uiautomator", "dump", "--compressed", "/dev/tty",
                              check=False)
                start, end = xml.find("<hierarchy"), xml.rfind("</hierarchy>")
                if 0 <= start < end:
                    view = ElementTree.fromstring(xml[start:end + len("</hierarchy>")])
                    if any(n.get("package") == package and n.get("text", "").splitlines() == lines
                           for n in view.iter("node")):
                        return lines
            time.sleep(0.2)
        raise TimeoutError("Missing Android example result or matching foreground view")
    finally:
        command(*adb, "uninstall", package)


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def binding_digest(root, platform):
    extensions = {".kt"} if platform == "android" else {".swift", ".h", ".modulemap"}
    files = {str(p.relative_to(root)): digest(p)
             for p in sorted(root.rglob("*")) if p.suffix in extensions and p.is_file()}
    if not files:
        raise ValueError(f"No {platform} bindings found")
    return hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    platforms = parser.add_subparsers(dest="platform", required=True)
    for platform, suffixes in {"android": (".so", ".kt"), "ios": (".a", ".swift"),
                               "harmony": (".har", ".ets")}.items():
        target = platforms.add_parser(platform)
        target.set_defaults(suffixes=suffixes)
        target.add_argument("--device", required=True)
        if platform == "ios":
            target.add_argument("--native-static-libs", default="", help="rustc native-static-libs output")
        files = ["library", "example"] if platform == "harmony" else ["library", "example", "bindings"]
        for name in files:
            target.add_argument("--" + name, type=lambda value: Path(value).resolve(strict=True), required=True)
    args = parser.parse_args()
    if not args.library.is_file() or not args.example.is_file() or (
            args.library.suffix, args.example.suffix) != args.suffixes:
        parser.error(f"Expected a {args.suffixes[0]} library and a {args.suffixes[1]} example")
    inputs = dict(platform=args.platform, example=args.example.name, example_sha256=digest(args.example),
                  library_sha256=digest(args.library))
    app = "org.uniffi.example.x" + uuid.uuid4().hex
    with tempfile.TemporaryDirectory(prefix="uniffi-example-") as tmp:
        if args.platform == "harmony":
            report, device = harmony.run(args, Path(tmp), app)
            lines = check(report)
            inputs.update(**device, bundle=app, report_sha256=hashlib.sha256(report.encode()).hexdigest())
        else:
            if not args.bindings.is_dir():
                parser.error("Expected a bindings directory")
            inputs.update(bindings_sha256=binding_digest(args.bindings, args.platform))
            run = ios if args.platform == "ios" else android
            lines = run(args, Path(tmp), app)
    print(json.dumps(dict(**inputs, results=lines), ensure_ascii=False))


if __name__ == "__main__":
    main()

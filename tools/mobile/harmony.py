"""Build an unsigned HarmonyOS example and read its ArkUI result on an emulator."""
import json
import re
import shutil
import subprocess
import tarfile
import time
from pathlib import Path


def package_name(library):
    try:
        with tarfile.open(library) as archive:
            member = archive.getmember("package/oh-package.json5")
            if not member.isfile():
                raise ValueError("Missing package manifest")
            manifest = json.load(archive.extractfile(member))
            name = manifest["name"]
            if not isinstance(name, str) or not name:
                raise ValueError("Missing package name")
            deps = manifest.get("dependencies", {})
            if not isinstance(deps, dict) or any(not str(value).startswith("file:./") for value in deps.values()):
                raise ValueError("Expected only bundled dependencies")
            if not any(p.startswith("package/libs/arm64-v8a/") and p.endswith(".so")
                       for p in archive.getnames()):
                raise ValueError("Missing ARM64 shared library")
            return name
    except (KeyError, tarfile.TarError, TypeError, ValueError) as error:
        raise ValueError(f"Expected a standalone UniFFI HAR: {error}") from error


def command(*args, cwd=None, timeout=60, expect=None):
    result = subprocess.run(args, cwd=cwd, timeout=timeout, text=True, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT)
    output = result.stdout.strip()
    # hdc also reports install, launch and uninstall failures with exit code zero.
    if result.returncode or (expect and expect not in output):
        raise RuntimeError(f"{args[0]} failed: {output}")
    return output


def build(library, example, root, bundle):
    package = package_name(library)
    shutil.copytree(Path(__file__).with_name("harmony"), root, dirs_exist_ok=True)
    shutil.copyfile(library, root / "sdk.har")
    shutil.copyfile(example, root / "entry/src/main/ets/Example.ets")
    app = dict(bundleName=bundle, vendor="UniFFI", versionCode=1, versionName="1.0.0",
               icon="$media:app_icon", label="$string:app_name")
    (root / "AppScope/app.json5").write_text(json.dumps(dict(app=app)))
    entry = dict(name="entry", version="1.0.0", dependencies={package: "file:../sdk.har"})
    (root / "entry/oh-package.json5").write_text(json.dumps(entry))
    command("ohpm", "install", "--all", "--cache", root / ".ohpm-cache", cwd=root)
    command("hvigorw", "assembleHap", "--mode", "module", "-p", "module=entry@default",
            "-p", "product=default", "-p", "buildMode=debug", "--no-daemon", "--no-incremental",
            cwd=root, timeout=300)
    return root / "entry/build/default/outputs/default/entry-default-unsigned.hap"


def report(node, bundle, inside=False):
    attrs = node["attributes"]
    if "bundleName" in attrs:
        inside = attrs["bundleName"] == bundle and attrs.get("focused") == "true"
    if attrs.get("visible") == "false":
        return None
    if inside and attrs.get("type") == "Text" and attrs.get("id") == "uniffi-report":
        return attrs["text"]
    for child in node["children"]:
        text = report(child, bundle, inside)
        if text:
            return text
    return None


def read_report(hdc, bundle):
    path = f"/data/local/tmp/{bundle}.json"
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        # Scope the accessibility query to this app and remove only our own snapshot.
        output = command(*hdc, "shell", f"trap 'rm -f {path}' EXIT; "
                         f"uitest dumpLayout -b {bundle} -p {path} && cat {path}",
                         expect=f"DumpLayout saved to:{path}")
        tree = json.loads(output.partition("\n")[2])
        text = report(tree, bundle)
        if text:
            return text
        time.sleep(0.2)
    raise TimeoutError(f"No visible ArkUI example report for {bundle}")


def run(args, root, bundle):
    if (not re.fullmatch(r"127\.0\.0\.1:[0-9]+", args.device)
            or args.device not in command("hdc", "list", "targets").splitlines()):
        raise ValueError("Specify an already connected local HarmonyOS emulator from hdc list targets")
    hdc = ("hdc", "-t", args.device)
    get = (*hdc, "shell", "param", "get")
    model = command(*get, "const.product.model")
    abi = command(*get, "const.product.cpu.abilist")
    if model != "emulator" or abi != "arm64-v8a":
        raise ValueError("An ARM64 HarmonyOS emulator is required")
    api = command(*get, "const.ohos.apiversion")
    if not api.isdecimal() or int(api) < 20:
        raise ValueError("HarmonyOS API 20 or newer is required")
    version = command(*get, "const.product.software.version")
    hap = build(args.library, args.example, root, bundle)
    if bundle in command(*hdc, "shell", "bm", "dump", "-n", bundle):
        raise RuntimeError(f"Refusing to replace existing bundle {bundle}")
    command(*hdc, "install", hap, expect="msg:install bundle successfully.")
    try:
        command(*hdc, "shell", "aa", "start", "-a", "EntryAbility", "-b", bundle,
                expect="start ability successfully.")
        return read_report(hdc, bundle), dict(device=args.device, os_version=version, abi=abi, api_level=int(api))
    finally:
        command(*hdc, "uninstall", bundle, expect="msg:uninstall bundle successfully.")

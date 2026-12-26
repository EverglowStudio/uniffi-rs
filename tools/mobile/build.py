"""Build the Rust library and generate bindings for one mobile example, then run it."""
import argparse
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile


def android_env(env):
    system = {"Darwin": "darwin-x86_64", "Linux": "linux-x86_64"}[platform.system()]
    tools = Path(env["ANDROID_NDK_HOME"]) / "toolchains/llvm/prebuilt" / system / "bin"
    cc = tools / "aarch64-linux-android23-clang"
    if not cc.is_file():
        raise FileNotFoundError(cc)
    alignment = "link-arg=-Wl,-z,max-page-size=16384"
    if "CARGO_ENCODED_RUSTFLAGS" in env:
        key, sep = "CARGO_ENCODED_RUSTFLAGS", "\x1f"
    else:
        key, sep = ("RUSTFLAGS" if "RUSTFLAGS" in env else "CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS"), " "
    if alignment not in env.get(key, ""):
        env[key] = sep.join(filter(None, (env.get(key), "-C", alignment)))
    env.update(CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=str(cc),
               CC_aarch64_linux_android=str(cc), CXX_aarch64_linux_android=str(cc) + "++",
               AR_aarch64_linux_android=str(tools / "llvm-ar"),
               RANLIB_aarch64_linux_android=str(tools / "llvm-ranlib"))


def build(args):
    env = os.environ.copy()
    android = args.platform == "android"
    if android:
        android_env(env)
    else:
        env.setdefault("IPHONEOS_DEPLOYMENT_TARGET", "17.0")
    target = "aarch64-linux-android" if android else "aarch64-apple-ios-sim"
    command = ["cargo", "rustc", "--locked", "--lib", "--manifest-path", args.manifest_path,
               "--target", target, "--message-format=json"]
    if args.features:
        command += ["--features", args.features]
    if args.no_default_features:
        command += ["--no-default-features"]
    command += ["--crate-type", "cdylib" if android else "staticlib"]
    if not android:
        command += ["--", "--print=native-static-libs"]
    result = subprocess.run(command, stdout=subprocess.PIPE, text=True, env=env)
    files, link = [], []
    for line in result.stdout.splitlines():
        if not line.startswith("{"):
            continue
        event = json.loads(line)
        reason = event.get("reason")
        if reason == "compiler-message":
            diagnostic = event["message"]
            if diagnostic["level"] != "note" and diagnostic.get("rendered"):
                sys.stderr.write(diagnostic["rendered"])
        if reason not in ("compiler-message", "compiler-artifact") or (
                Path(event["manifest_path"]).resolve() != args.manifest_path):
            continue
        if reason == "compiler-artifact":
            files.extend(Path(f) for f in event["filenames"] if f.endswith(".so" if android else ".a"))
        elif not android and diagnostic["level"] == "note":
            prefix = "native-static-libs: "
            if diagnostic["message"].startswith(prefix):
                link.append("--native-static-libs=" + diagnostic["message"][len(prefix):])
    result.check_returncode()
    if len(files) != 1 or not files[0].is_file():
        raise RuntimeError(f"Expected one mobile library for {args.manifest_path}, found {files}")
    if not android and len(link) != 1:
        raise RuntimeError(f"Expected one native-static-libs report for {args.manifest_path}")
    return files[0], link


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("platform", choices=["android", "ios"])
    parser.add_argument("--device", required=True)
    for name in ("manifest-path", "generator", "example"):
        parser.add_argument("--" + name, type=lambda p: Path(p).resolve(strict=True), required=True)
    parser.add_argument("--features", help="Comma-separated Cargo features for this library")
    parser.add_argument("--no-default-features", action="store_true")
    args = parser.parse_args()
    library, link = build(args)
    lang = "kotlin" if args.platform == "android" else "swift"
    with tempfile.TemporaryDirectory() as bindings:
        subprocess.run([args.generator, "generate", "-l", lang, "--metadata-no-deps", "--no-format",
                        "--out-dir", bindings, library], cwd=args.manifest_path.parent, check=True)
        subprocess.run([sys.executable, "-B", Path(__file__).with_name("run.py"), args.platform,
                        "--device", args.device, "--bindings", bindings, "--library", library,
                        "--example", args.example, *link], check=True)


if __name__ == "__main__":
    main()

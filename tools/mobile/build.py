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
               "--target", target, "--message-format=json-render-diagnostics"]
    if args.features:
        command += ["--features", args.features]
    if args.no_default_features:
        command += ["--no-default-features"]
    command += ["--crate-type", "cdylib" if android else "staticlib"]
    output = subprocess.check_output(command, text=True, env=env)
    files = [Path(f) for line in output.splitlines() if line.startswith("{")
             for m in [json.loads(line)] if m.get("reason") == "compiler-artifact"
             and Path(m["manifest_path"]).resolve() == args.manifest_path
             for f in m["filenames"] if f.endswith(".so" if android else ".a")]
    if len(files) != 1 or not files[0].is_file():
        raise RuntimeError(f"Expected one mobile library for {args.manifest_path}, found {files}")
    return files[0]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("platform", choices=["android", "ios"])
    parser.add_argument("--device", required=True)
    for name in ("manifest-path", "generator", "example"):
        parser.add_argument("--" + name, type=lambda p: Path(p).resolve(strict=True), required=True)
    parser.add_argument("--features", help="Comma-separated Cargo features for this library")
    parser.add_argument("--no-default-features", action="store_true")
    args = parser.parse_args()
    library = build(args)
    lang = "kotlin" if args.platform == "android" else "swift"
    with tempfile.TemporaryDirectory() as bindings:
        subprocess.run([args.generator, "generate", "-l", lang, "--metadata-no-deps", "--no-format",
                        "--manifest-path", args.manifest_path, "--out-dir", bindings, library], check=True)
        subprocess.run([sys.executable, "-B", Path(__file__).with_name("run.py"), args.platform,
                        "--device", args.device, "--bindings", bindings, "--library", library,
                        "--example", args.example], check=True)


if __name__ == "__main__":
    main()

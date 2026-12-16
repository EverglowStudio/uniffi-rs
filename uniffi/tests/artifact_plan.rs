/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

#![cfg(feature = "cli-javascript")]

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

fn fixture() -> tempfile::TempDir {
    let exe = std::env::current_exe().unwrap();
    let temp = tempfile::tempdir_in(exe.parent().unwrap().parent().unwrap()).unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("core/src")).unwrap();
    fs::create_dir_all(root.join("core/extra/src")).unwrap();
    fs::write(
        root.join("core/extra/Cargo.toml"),
        "[package]\nname = \"plan-extra\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(root.join("core/extra/src/lib.rs"), "").unwrap();
    fs::create_dir(root.join("support")).unwrap();
    fs::write(root.join("support/types.js"), "export const version = 1;").unwrap();
    fs::write(
        root.join("core/Cargo.toml"),
        format!(
            r#"
        [package]
        name = "planning-core"
        version = "0.1.0"
        edition = "2021"
        [workspace]
        [lib]
        name = "plan_ffi"
        crate-type = ["lib", "cdylib", "staticlib"]
        [features]
        exported = []
        more = ["dep:plan-extra"]
        [dependencies]
        plan-extra = {{ path = "extra", optional = true }}
        uniffi = {{ path = {:?}, default-features = false, features = ["macro-scaffolding", "wasm-unstable-single-threaded"] }}
        [target.'cfg(target_arch = "wasm32")'.dependencies]
        wasm-bindgen = "=0.2.126"
    "#,
            env!("CARGO_MANIFEST_DIR")
        ),
    )
    .unwrap();
    fs::write(
        root.join("core/src/lib.rs"),
        r#"
        uniffi::setup_scaffolding!();
        #[cfg(feature = "exported")]
        #[uniffi::export]
        pub fn add_two(n: u32) -> u32 { n + 2 }
        #[cfg(target_arch = "wasm32")]
        #[wasm_bindgen::prelude::wasm_bindgen]
        pub fn from_platform() -> u32 { 17 }
    "#,
    )
    .unwrap();
    fs::write(
        root.join("config.toml"),
        r#"
        [crates.plan_ffi.bindings.javascript]
        wasmPlatformExports = ["from_platform"]
        [crates.plan_ffi.bindings.swift]
        module_name = "Planned"
    "#,
    )
    .unwrap();
    temp
}

fn cli(root: &Path, action: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_uniffi-bindgen"));
    command
        .current_dir(root.join("core"))
        .args([
            "artifacts",
            action,
            "--manifest-path",
            "Cargo.toml",
            "--no-format",
            "--cargo-feature",
            "exported",
            "--crate",
            "plan_ffi",
            "--config",
        ])
        .arg(root.join("config.toml"))
        .args(["--managed-layout", "--package-dir"])
        .arg(root.join("package"))
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR");
    command
}

// The caller and child workspaces deliberately expose the same library name.
fn native_artifacts(root: &Path) -> Command {
    fs::write(
        root.join("Cargo.toml"),
        r#"
        [workspace]
        [package]
        name = "caller"
        version = "0.1.0"
        edition = "2021"
        [lib]
        name = "plan_ffi"
        path = "caller.rs"
    "#,
    )
    .unwrap();
    fs::write(root.join("caller.rs"), "").unwrap();
    fs::write(
        root.join("uniffi.toml"),
        "[bindings.swift]\nmodule_name = 'Caller'\n[bindings.kotlin]\npackage_name = 'caller.sample'",
    )
    .unwrap();
    fs::write(
        root.join("core/uniffi.toml"),
        r#"
        [bindings.swift]
        module_name = "Selected"
        ffi_module_filename = "Bridge"
        [bindings.kotlin]
        package_name = "selected.sample"
    "#,
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_uniffi-bindgen"));
    command
        .current_dir(root)
        .args([
            "artifacts",
            "build",
            "--manifest-path",
            "core/Cargo.toml",
            "--no-format",
            "--cargo-feature",
            "exported",
            "--managed-layout",
            "--package-dir",
            "package",
        ])
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_TARGET_DIR", root.join("cache/native"))
        .env_remove("CARGO_BUILD_BUILD_DIR");
    command
}

fn wasm(root: &Path, action: &str) -> Command {
    let mut command = cli(root, action);
    command
        .args(["--target", "wasm", "--wasm-target-dir"])
        .arg(root.join("cache"))
        .arg("--javascript-support-dir")
        .arg(root.join("support"));
    command
}

fn success(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn checkpoint(command: &mut Command) -> (Child, Vec<u8>) {
    let mut child = command
        .arg("--plan-json")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = Vec::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_until(b'\n', &mut line)
        .unwrap();
    if line.is_empty() {
        panic!(
            "no plan: {}",
            String::from_utf8_lossy(&child.wait_with_output().unwrap().stderr)
        );
    }
    (child, line)
}

fn resume(mut child: Child) -> Output {
    child.stdin.take().unwrap().write_all(b"build\n").unwrap();
    child.wait_with_output().unwrap()
}

fn library(root: &Path) -> PathBuf {
    root.join("cache/core/debug").join(format!(
        "{}plan_ffi{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ))
}

fn check_published_graph(plan: &Value, mut published: Value) {
    let root = published["resolve"]["root"].clone();
    let expected = &plan["host_metadata"];
    let packages = published["packages"].as_array_mut().unwrap();
    let planned = expected["packages"].as_array().unwrap();
    assert_eq!(packages.len(), planned.len());
    for package in packages {
        if package["id"] == root {
            package["id"] = expected["resolve"]["root"].clone();
            package["manifest_path"] = plan["host_manifest_path"].clone();
        }
        let recorded = planned.iter().find(|p| p["id"] == package["id"]).unwrap();
        for field in ["name", "source", "version", "manifest_path"] {
            assert_eq!(package[field], recorded[field]);
        }
    }
    let nodes = published["resolve"]["nodes"].as_array_mut().unwrap();
    let planned = expected["resolve"]["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), planned.len());
    for node in nodes {
        if node["id"] == root {
            node["id"] = expected["resolve"]["root"].clone();
        }
        for edge in node["deps"].as_array_mut().unwrap() {
            let kinds = edge["dep_kinds"].as_array_mut().unwrap();
            kinds.sort_by_cached_key(Value::to_string);
            kinds.dedup();
        }
        assert!(
            planned.contains(node),
            "unexpected published dependency node {node}"
        );
    }
}

#[test]
fn preview_requires_a_compiled_library_and_a_managed_wasm_target() {
    let temp = fixture();
    for command in [
        wasm(temp.path(), "plan").arg("--json"),
        cli(temp.path(), "plan").args(["--target", "node", "--json", "--library-path", "bogus"]),
    ] {
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!temp.path().join("package").exists());
        assert!(!temp.path().join("cache").exists());
    }
}

#[test]
#[ignore = "requires the wasm32-unknown-unknown Rust target and Node"]
fn preview_and_build_share_the_resolved_wasm_host() {
    let temp = fixture();
    let root = temp.path();
    let public = root.join("package");
    let (child, bytes) = checkpoint(&mut wasm(root, "build"));
    let plan: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(!public.exists());
    assert!(!root.join("cache/host").exists());
    assert_eq!(
        plan["host_feature_args"],
        json!(["--features", "plan_ffi/exported"])
    );
    assert_eq!(plan["wasm_platform_exports"], json!(["from_platform"]));
    let graph = &plan["host_metadata"];
    assert!(!graph["packages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["name"] == "plan-extra"));
    let id = &graph["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "planning-core")
        .unwrap()["id"];
    let core = graph["resolve"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| &n["id"] == id)
        .unwrap();
    assert_eq!(core["features"], json!(["exported"]));

    // Relocate the metadata input. Neither preview nor the continuation
    // should need to recreate the original native compiler output.
    let original = library(root);
    let native = root.join(original.file_name().unwrap());
    fs::rename(&original, &native).unwrap();
    let mut preview = wasm(root, "plan");
    preview.arg("--json").arg("--library-path").arg(&native);
    assert!(
        success(preview.output().unwrap()) == bytes,
        "preview differed from the build checkpoint"
    );
    assert!(!public.exists());
    assert!(!original.exists());
    assert!(success(resume(child)).is_empty());
    assert!(!original.exists());

    let manifest = public.join(plan["host_manifest_path"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(&manifest).unwrap(),
        plan["host_manifest"]
    );
    assert_eq!(
        fs::read_to_string(manifest.with_file_name("Cargo.lock")).unwrap(),
        plan["host_lock"]
    );
    let actual = success(
        Command::new("cargo")
            .args([
                "metadata",
                "--format-version",
                "1",
                "--locked",
                "--filter-platform",
                "wasm32-unknown-unknown",
            ])
            .args(
                plan["host_feature_args"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap()),
            )
            .arg("--manifest-path")
            .arg(&manifest)
            .output()
            .unwrap(),
    );
    check_published_graph(&plan, serde_json::from_slice(&actual).unwrap());
    assert_eq!(
        fs::read(public.join("src/ffi/support/types.js")).unwrap(),
        fs::read(root.join("support/types.js")).unwrap()
    );
    assert!(!public.join("target").exists());
    let artifact = public.join(plan["artifact"].as_str().unwrap());
    success(
        Command::new("node")
            .current_dir(&public)
            .args([
                "--input-type=module",
                "-e",
                r#"
        import assert from "node:assert/strict";
        import {readFileSync} from "node:fs";
        import {plan_ffi} from "./src/index.web.js";
        import {initialize, close, getWasmExports} from "./src/ffi/browser/platform.js";
        await initialize({ module_or_path: readFileSync(process.argv[1]) });
        assert.equal(plan_ffi.addTwo(40), 42);
        assert.equal(getWasmExports().from_platform(), 17);
        await close();
    "#,
            ])
            .arg(&artifact)
            .output()
            .unwrap(),
    );

    let previous = fs::read(&artifact).unwrap();
    // A fresh publication could contain byte-identical Wasm, but would
    // replace the entire managed directory and lose this file.
    let previous_generation = public.join("previous-generation");
    fs::write(&previous_generation, b"keep").unwrap();
    let mut reuse = wasm(root, "build");
    reuse.arg("--library-path").arg(&native);
    let (child, next) = checkpoint(&mut reuse);
    assert!(bytes == next, "a fresh stage changed the plan");
    fs::write(root.join("config.toml"), "[defaults.bindings.javascript]\n").unwrap();
    let rejected = resume(child);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("plan input changed"));
    assert_eq!(previous, fs::read(&artifact).unwrap());
    let changed: Value = serde_json::from_slice(&success(preview.output().unwrap())).unwrap();
    assert_eq!(changed["wasm_platform_exports"], json!([]));
    let expanded: Value = serde_json::from_slice(&success(
        preview
            .args(["--cargo-feature", "more", "--release"])
            .output()
            .unwrap(),
    ))
    .unwrap();
    assert_eq!(expanded["profile"], "release");
    assert!(expanded["host_metadata"]["packages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["name"] == "plan-extra"));

    // The global config resolves crate roots relative to its own directory,
    // independently of the core's manifest and the CLI working directory.
    let redirected = root.join("redirected/uniffi.toml");
    fs::create_dir(redirected.parent().unwrap()).unwrap();
    fs::write(
        root.join("config.toml"),
        "[crate-roots]\nplan_ffi = 'redirected'\n",
    )
    .unwrap();
    fs::write(
        &redirected,
        "[bindings.javascript]\nwasmPlatformExports = ['from_platform']\n",
    )
    .unwrap();
    let (child, bytes) = checkpoint(wasm(root, "build").arg("--library-path").arg(&native));
    let redirected_plan: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        redirected_plan["wasm_platform_exports"],
        json!(["from_platform"])
    );
    fs::write(&redirected, "[bindings.javascript]\n").unwrap();
    let rejected = resume(child);
    assert!(!rejected.status.success());
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        stderr.contains("plan input changed") && stderr.contains(redirected.to_str().unwrap()),
        "{stderr}"
    );
    assert_eq!(previous, fs::read(&artifact).unwrap());
    assert_eq!(fs::read(&previous_generation).unwrap(), b"keep");

    let mut with_extra = wasm(root, "build");
    with_extra
        .arg("--library-path")
        .arg(&native)
        .args(["--cargo-feature", "more"]);
    let (child, _) = checkpoint(&mut with_extra);
    let extra = root.join("core/extra/Cargo.toml");
    let contents = fs::read_to_string(&extra).unwrap();
    fs::write(&extra, format!("{contents}\n[features]\ndefault = []\n")).unwrap();
    let rejected = resume(child);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr)
        .contains(Path::new("extra").join("Cargo.toml").to_str().unwrap()));
    fs::write(&extra, contents).unwrap();

    let (child, _) = checkpoint(wasm(root, "build").arg("--library-path").arg(&native));
    let saved = root.join("saved-library");
    fs::rename(&native, &saved).unwrap();
    fs::write(&native, b"changed metadata source").unwrap();
    let rejected = resume(child);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("plan input changed"));
    fs::remove_file(&native).unwrap();
    fs::rename(&saved, &native).unwrap();
    assert_eq!(previous, fs::read(&artifact).unwrap());

    let mut support_change = wasm(root, "build");
    support_change.arg("--library-path").arg(&native);
    let (child, _) = checkpoint(&mut support_change);
    fs::write(root.join("support/types.js"), "export const version = 2;").unwrap();
    let rejected = resume(child);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("support sources changed"));
    let aborted = reuse.stdin(Stdio::null()).output().unwrap();
    assert!(!aborted.status.success());
    assert!(String::from_utf8_lossy(&aborted.stderr).contains("build cancelled"));
    assert_eq!(
        fs::read_to_string(public.join("src/ffi/support/types.js")).unwrap(),
        "export const version = 1;"
    );

    // Leave the previously built cdylib in the cache, then build a crate
    // that only emits an rlib. The stale cdylib must never supply metadata.
    fs::write(
        root.join("core/Cargo.toml"),
        r#"
        [package]
        name = "planning-core"
        version = "0.1.0"
        edition = "2021"
        [workspace]
        [lib]
        name = "plan_ffi"
        [features]
        exported = []
    "#,
    )
    .unwrap();
    fs::write(root.join("core/src/lib.rs"), "pub fn not_a_cdylib() {}").unwrap();
    fs::rename(&native, &original).unwrap();
    assert!(original.is_file());
    let stale = wasm(root, "build").arg("--plan-json").output().unwrap();
    assert!(!stale.status.success());
    assert!(stale.stdout.is_empty());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("Cargo did not emit one"));
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
#[ignore = "requires Xcode and the Apple Silicon macOS Rust target"]
fn native_xcframework_uses_the_selected_swift_module_and_header() {
    let temp = fixture();
    let root = temp.path();
    success(
        native_artifacts(root)
            .args([
                "--target",
                "apple",
                "--apple-target",
                "aarch64-apple-darwin",
            ])
            .output()
            .unwrap(),
    );
    let package = root.join("package/artifacts/apple");
    let framework = package.join("plan_ffi.xcframework/macos-arm64/SelectedFFI.framework");
    assert!(framework.join("Headers/Bridge.h").is_file());
    let map = fs::read_to_string(framework.join("Modules/module.modulemap")).unwrap();
    assert!(map.contains("framework module SelectedFFI"));
    assert!(map.contains("header \"Bridge.h\""));
    let manifest = fs::read_to_string(package.join("Package.swift")).unwrap();
    assert!(manifest.contains("name: \"SelectedFFI\""));
    assert!(manifest.contains("dependencies: [\"SelectedFFI\"]"));
    assert!(package
        .join("Sources/PlanningCoreApple/Selected.swift")
        .is_file());

    let consumer = root.join("consumer");
    fs::create_dir_all(consumer.join("Sources/Check")).unwrap();
    fs::write(
        consumer.join("Package.swift"),
        r#"// swift-tools-version: 6.0
import PackageDescription
let package = Package(
    name: "Consumer",
    platforms: [.macOS(.v15)],
    dependencies: [.package(path: "../package/artifacts/apple")],
    targets: [.executableTarget(name: "Check", dependencies: [
        .product(name: "PlanningCoreApple", package: "apple")
    ])]
)
"#,
    )
    .unwrap();
    fs::write(
        consumer.join("Sources/Check/main.swift"),
        "import PlanningCoreApple\nprecondition(addTwo(n: 40) == 42)\n",
    )
    .unwrap();
    success(
        Command::new("swift")
            .current_dir(consumer)
            .args(["run", "--disable-sandbox", "-j", "2", "Check"])
            .output()
            .unwrap(),
    );
}

#[test]
#[ignore = "requires the ARM64 Android Rust target and Android NDK"]
fn native_aar_uses_the_selected_kotlin_package() {
    use std::io::Read;

    let temp = fixture();
    let root = temp.path();
    let aar = "package/artifacts/android/bindings.aar";
    let mut command = native_artifacts(root);
    command.args([
        "--target",
        "android",
        "--android-abi",
        "arm64-v8a",
        "--android-aar-out",
        aar,
    ]);
    let check = |command: &mut Command, package: &str| {
        success(command.output().unwrap());
        let mut archive = zip::ZipArchive::new(fs::File::open(root.join(aar)).unwrap()).unwrap();
        assert!(
            archive
                .by_name("jni/arm64-v8a/libplan_ffi.so")
                .unwrap()
                .size()
                > 0
        );
        let mut read = |path: &str| {
            let mut text = String::new();
            archive
                .by_name(path)
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            text
        };
        let source = format!("kotlin/{}/plan_ffi.kt", package.replace('.', "/"));
        assert!(read(&source).contains(&format!("package {package}")));
        assert!(read("AndroidManifest.xml").contains(&format!("package=\"{package}\"")));
        assert_eq!(
            read("proguard.txt"),
            format!("-keep class {package}.** {{ *; }}\n")
        );
    };
    check(&mut command, "selected.sample");
    fs::write(
        root.join("config.toml"),
        "[crates.plan_ffi.bindings.kotlin]\npackage_name = 'global.sample'",
    )
    .unwrap();
    check(command.args(["--config", "config.toml"]), "global.sample");
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires Xcode and the native macOS Rust target"]
fn apple_staticlib_links_with_the_configured_swift_module() {
    let temp = fixture();
    let root = temp.path();
    let mut build = cli(root, "build");
    build.env("CARGO_TARGET_DIR", root.join("cache/apple"));
    build.args(["--target", "apple", "--apple-staticlib"]);
    success(build.output().unwrap());
    let output = root.join("package/artifacts/apple");
    for file in [
        "libplan_ffi.a",
        "Planned.swift",
        "PlannedFFI.h",
        "PlannedFFI.modulemap",
    ] {
        assert!(output.join(file).is_file(), "missing {file}");
    }
    assert!(!output.join("Package.swift").exists());
    fs::write(
        root.join("main.swift"),
        "precondition(addTwo(n: 40) == 42)\n",
    )
    .unwrap();
    success(
        Command::new("xcrun")
            .current_dir(root)
            .args([
                "swiftc",
                "-j",
                "2",
                "-I",
                "package/artifacts/apple",
                "-Xcc",
                "-fmodule-map-file=package/artifacts/apple/PlannedFFI.modulemap",
                "package/artifacts/apple/Planned.swift",
                "main.swift",
                "package/artifacts/apple/libplan_ffi.a",
                "-module-cache-path",
                "cache",
                "-o",
                "consumer",
            ])
            .output()
            .unwrap(),
    );
    success(Command::new(root.join("consumer")).output().unwrap());

    let config = root.join("config.toml");
    let original = fs::read(&config).unwrap();
    let previous = fs::read(output.join("Planned.swift")).unwrap();
    let outside =
        ["existing.swift", "existing.h", "existing.modulemap"].map(|name| root.join(name));
    for file in &outside {
        fs::write(file, b"untouched").unwrap();
    }
    for settings in [
        "module_name = 'Planned'\nffi_module_filename = '../../../existing'",
        "module_name = '../../../existing'\nffi_module_filename = 'Safe'",
        "module_name = 'Planned'\nffi_module_name = '../../../existing'",
        &format!(
            "ffi_module_filename = '{}'",
            root.join("existing").display()
        ),
    ] {
        fs::write(
            &config,
            format!("[crates.plan_ffi.bindings.swift]\n{settings}\n"),
        )
        .unwrap();
        let rejected = build.output().unwrap();
        for file in &outside {
            assert!(
                fs::read(file).unwrap() == b"untouched",
                "{}",
                file.display()
            );
        }
        assert!(!rejected.status.success(), "{settings}");
        let stderr = String::from_utf8_lossy(&rejected.stderr);
        assert!(stderr.contains("Swift output filename"), "{stderr}");
        assert_eq!(previous, fs::read(output.join("Planned.swift")).unwrap());
        assert!(output.join("PlannedFFI.h").is_file());
        assert!(output.join("PlannedFFI.modulemap").is_file());
    }
    fs::write(config, original).unwrap();

    let rejected = build
        .args(["--apple-target", "aarch64-apple-ios"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("native macOS"));
    assert!(output.join("libplan_ffi.a").is_file());
}

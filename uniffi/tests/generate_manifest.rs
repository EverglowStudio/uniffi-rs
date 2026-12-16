/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

#![cfg(all(feature = "cli", feature = "cargo-metadata"))]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

// Two independent workspaces expose the same library with different bindings.
const MANIFEST: &str = r#"
    [workspace]
    [package]
    name = "binding-probe"
    version = "0.1.0"
    edition = "2021"
    [lib]
    name = "probe"
"#;

fn fixture() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for dir in [root.to_owned(), root.join("child")] {
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("Cargo.toml"), MANIFEST).unwrap();
        fs::write(dir.join("src/lib.rs"), "").unwrap();
    }
    fs::write(
        root.join("uniffi.toml"),
        "[bindings.swift]\nmodule_name = 'Caller'",
    )
    .unwrap();
    fs::write(
        root.join("child/uniffi.toml"),
        r#"
        [bindings.swift]
        module_name = "Selected"
        [bindings.kotlin]
        package_name = "selected.probe"
        [bindings.lifecycle]
        close_methods = { Resource = "finish" }
        "#,
    )
    .unwrap();
    temp
}

fn generate(root: &Path, out: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_uniffi-bindgen"))
        .current_dir(root)
        .env("CARGO_NET_OFFLINE", "true")
        .args(["generate", "--no-format", "--out-dir", out])
        .args(args)
        .output()
        .unwrap()
}

fn assert_success(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn manifest_selects_crate_config_without_rebasing_cli_paths() {
    let temp = fixture();
    let root = temp.path();
    fs::write(
        root.join("child/src/probe.udl"),
        "namespace probe { u32 answer(); };\ninterface Resource { constructor(); [Async] void finish(); };",
    ).unwrap();
    fs::write(
        root.join("global.toml"),
        "[defaults.bindings.swift]\nffi_module_filename = 'Bridge'",
    )
    .unwrap();
    assert_success(generate(
        root,
        "explicit",
        &[
            "--manifest-path",
            "child/Cargo.toml",
            "--metadata-no-deps",
            "--config",
            "global.toml",
            "--language",
            "swift",
            "--language",
            "kotlin",
            "child/src/probe.udl",
        ],
    ));
    assert!(root.join("explicit/Selected.swift").is_file());
    assert!(root.join("explicit/Bridge.h").is_file());
    assert!(root.join("explicit/selected/probe/probe.kt").is_file());

    assert_success(generate(
        root,
        "implicit",
        &["--language", "swift", "child/src/probe.udl"],
    ));
    assert!(root.join("implicit/Caller.swift").is_file());
}

#[cfg(feature = "cli-javascript")]
#[test]
fn javascript_and_swift_use_the_selected_workspace_and_features() {
    let temp = fixture();
    let child = temp.path().join("child");
    // Only metadata is needed for source parsing and host generation.
    fs::create_dir_all(child.join("uniffi/src")).unwrap();
    fs::write(child.join("uniffi/src/lib.rs"), "").unwrap();
    fs::write(
        child.join("uniffi/Cargo.toml"),
        "[package]\nname = 'uniffi'\nversion = '0.1.0'\nedition = '2021'",
    )
    .unwrap();
    fs::write(
        child.join("Cargo.toml"),
        format!(
            "{MANIFEST}\n[features]\nscoped = []\n[dependencies]\nuniffi = {{ path = 'uniffi' }}"
        ),
    )
    .unwrap();
    fs::write(
        child.join("src/lib.rs"),
        r#"
        uniffi::setup_scaffolding!();
        #[cfg(feature = "scoped")]
        #[derive(uniffi::Object)]
        pub struct Resource;
        #[cfg(feature = "scoped")]
        #[uniffi::export]
        impl Resource {
            pub async fn finish(&self) {}
        }
        "#,
    )
    .unwrap();
    let root = temp.path();
    let js = [
        "--manifest-path",
        "child/Cargo.toml",
        "--language",
        "javascript",
        "--flavor",
        "napi",
        "src:probe",
    ];
    let mut mixed = js.to_vec();
    mixed.extend(["--language", "swift", "--features", "scoped"]);
    assert_success(generate(root, "mixed", &mixed));
    assert!(root.join("mixed/Selected.swift").is_file());
    assert!(root.join("mixed/components/probe/index.js").is_file());

    // Without the feature, the selected lifecycle method is unavailable.
    let output = generate(root, "js", &js);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("Resource.finish"),
        "{stderr}"
    );
}

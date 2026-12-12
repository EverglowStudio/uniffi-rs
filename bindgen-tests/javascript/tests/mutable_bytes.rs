//! Writable byte views through real compiled metadata, generated hosts and JS.
#[path = "support/shared.rs"]
mod shared;
mod support;

use camino::Utf8Path;
use shared::{cdylib_filename, run_cargo_build, which_node};
use std::fs;
use support::*;

fn build(directory: &Utf8Path, kind: &str, flags: &[&str]) -> Utf8PathBuf {
    let target = shared_cargo_target_dir(kind);
    let output = run_cargo_build(&directory.join("Cargo.toml"), flags, &target).unwrap();
    assert!(
        output.status.success(),
        "{kind}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    target
}

#[test]
fn synchronous_writable_byte_views() {
    let _lock = shared_cargo_target_lock("mutable-bytes");
    let root = shared_cargo_target_dir("mutable-bytes");
    let fixture = root.join("fixture");
    fs::create_dir_all(fixture.join("src")).unwrap();
    fs::write(
        fixture.join("Cargo.toml"),
        format!(
            r#"[package]
name = "mutable-bytes"
version = "0.0.0"
edition = "2021"
[lib]
crate-type = ["lib", "cdylib"]
[dependencies]
uniffi = {{ path = {:?}, features = ["wasm-unstable-single-threaded"] }}
[workspace]
"#,
            workspace_root().join("uniffi").as_str()
        ),
    )
    .unwrap();
    fs::write(
        fixture.join("src/lib.rs"),
        include_str!("support/mutable_bytes/lib.rs"),
    )
    .unwrap();
    let target = build(&fixture, "mutable-bytes-fixture", &[]);
    let generated = root.join("generated");
    let loader = BindgenLoader::new(BindgenPaths::default(), GlobalConfig::default());
    let options = GenerateJsOptions {
        source: target.join("debug").join(cdylib_filename("mutable-bytes")),
        out_dir: generated.clone(),
        package_root: generated.clone(),
        artifact_dir: None,
        config_override: None,
        crate_filter: None,
        metadata_no_deps: true,
        host_crates: uniffi_bindgen_javascript::HostCrateOptions {
            manifest_path: fixture.join("Cargo.toml"),
            host_crates_dir: generated.join("native/hosts"),
            logical_host_crates_dir: None,
        },
        flavors: vec![FlavorTarget::Napi, FlavorTarget::Wasm],
    };
    for flavor in [FlavorTarget::Electron, FlavorTarget::Harmony] {
        let error = generate_package(
            &loader,
            GenerateJsOptions {
                flavors: vec![flavor],
                ..options.clone()
            },
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("mutable byte write-back"),
            "{flavor:?}: {error:#}"
        );
    }

    let package = generate_package(&loader, options).unwrap();
    let bump = package
        .normalized
        .api
        .operations
        .iter()
        .find(|op| op.source_key.name() == "bump")
        .unwrap()
        .id
        .index();
    fs::write(
        generated.join("consumer.mjs"),
        include_str!("support/mutable_bytes/consumer.mjs"),
    )
    .unwrap();
    for (entry, kind, spec, flags) in [
        ("node", "native", package.node_host_spec().unwrap(), &[][..]),
        (
            "browser",
            "wasm",
            package.wasm_host_spec().unwrap(),
            &["--target", "wasm32-unknown-unknown"][..],
        ),
    ] {
        let _lock = shared_cargo_target_lock(kind);
        let target = build(&generated.join(&spec.crate_root), kind, flags);
        let artifact = generated.join(&spec.native_artifact);
        let name = &spec.lib_target;
        if entry == "node" {
            fs::copy(target.join("debug").join(cdylib_filename(name)), artifact).unwrap();
        } else {
            package
                .emit_wasm_post_link(
                    &target.join(format!("wasm32-unknown-unknown/debug/{name}.wasm")),
                    name,
                    WasmPostLinkTarget::Node,
                    artifact.parent().unwrap(),
                )
                .unwrap();
        }
        let output = Command::new(which_node())
            .current_dir(&generated)
            .args(["consumer.mjs", entry, &bump.to_string()])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{entry}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        println!("{entry}: {}", String::from_utf8_lossy(&output.stdout));
    }
}

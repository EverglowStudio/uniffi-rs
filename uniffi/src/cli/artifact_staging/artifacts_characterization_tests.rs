/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::super::artifact_staging::engine::*;
use super::*;

fn empty_build_args() -> BuildArgs {
    BuildArgs {
        manifest_path: Utf8PathBuf::from("/repo/crates/core/Cargo.toml"),
        out_dir: Some(Utf8PathBuf::from("/repo/generated")),
        target: vec![ArtifactTargetArg::Wasm],
        library_path: None,
        source: None,
        host_crates_dir: None,
        package_root: None,
        logical_host_crates_dir: None,
        artifact_dir: None,
        managed_layout: false,
        package_dir: None,
        release: false,
        cargo_features: Vec::new(),
        cargo_bin: "cargo".to_string(),
        no_format: false,
        config: None,
        javascript_support_dir: None,
        crate_name: None,
        metadata_no_deps: false,
        wasm_bindgen_out_dir: None,
        wasm_bindgen_target: WasmBindgenTargetArg::Web,
        napi_target_dir: None,
        wasm_target_dir: None,
        wasm_core_target_dir: None,
        #[cfg(feature = "cli-ohos")]
        ohos_dist_dir: None,
        #[cfg(feature = "cli-ohos")]
        ohos_package_name: None,
        #[cfg(feature = "cli-ohos")]
        ohos_module_name: None,
        #[cfg(feature = "cli-ohos")]
        ohos_package_version: None,
        #[cfg(feature = "cli-ohos")]
        ohos_author: None,
        #[cfg(feature = "cli-ohos")]
        ohos_license: None,
        #[cfg(feature = "cli-ohos")]
        ohos_description: None,
        #[cfg(feature = "cli-ohos")]
        ohos_compatible_sdk_version: None,
        #[cfg(feature = "cli-ohos")]
        ohos_target_sdk_version: None,
        #[cfg(feature = "cli-ohos")]
        ohos_compatible_sdk_type: None,
        #[cfg(feature = "cli-ohos")]
        ohos_device_types: Vec::new(),
        #[cfg(feature = "cli-ohos")]
        ohos_package_kind: super::super::ohos::PackageKind::Har,
        #[cfg(feature = "cli-ohos")]
        ohos_integrated_hsp: false,
        #[cfg(feature = "cli-ohos")]
        ohos_hsp_bundle_name: None,
        #[cfg(feature = "cli-ohos")]
        ohos_har_out: None,
        #[cfg(feature = "cli-ohos")]
        ohos_runtime_hsp_out: None,
        #[cfg(feature = "cli-ohos")]
        ohos_interface_har_out: None,
        #[cfg(feature = "cli-ohos")]
        ohos_tgz_out: None,
        #[cfg(feature = "cli-ohos")]
        ohos_hvigorw: None,
        #[cfg(feature = "cli-ohos")]
        ohos_ohpm: None,
        #[cfg(feature = "cli-ohos")]
        ohos_deveco_sdk_home: None,
        #[cfg(feature = "cli-ohos")]
        ohos_no_har: false,
        #[cfg(feature = "cli-ohos")]
        ohos_arch: Vec::new(),
        #[cfg(feature = "cli-ohos")]
        ohos_target_dir: None,
        #[cfg(feature = "cli-ohos")]
        ohos_static: false,
        #[cfg(feature = "cli-ohos")]
        ohos_skip_libs: false,
        #[cfg(feature = "cli-ohos")]
        ohos_skip_check: false,
        #[cfg(feature = "cli-ohos")]
        ohos_zigbuild: false,
        #[cfg(feature = "cli-ohos")]
        ohos_bisheng: false,
        #[cfg(feature = "cli-ohos")]
        ohos_package: None,
        #[cfg(feature = "cli-ohos")]
        ohos_skip_napi_check: false,
        #[cfg(feature = "cli-ohos")]
        ohos_soname: None,
        #[cfg(feature = "cli-ohos")]
        ohos_cargo_args: Vec::new(),
        apple_target: Vec::new(),
        apple_staticlib: false,
        apple_xcframework_out: None,
        apple_swift_out: None,
        apple_framework_name: None,
        android_abi: Vec::new(),
        android_api: 23,
        android_ndk_home: None,
        android_jni_libs_out: None,
        android_kotlin_out: None,
        android_package_name: None,
        android_aar_out: None,
    }
}

fn write_test_manifest(package_dir: &Utf8Path) -> Utf8PathBuf {
    std::fs::create_dir_all(package_dir.join("src")).unwrap();
    std::fs::write(package_dir.join("src/lib.rs"), "pub fn marker() {}\n").unwrap();
    let manifest = package_dir.join("Cargo.toml");
    std::fs::write(
        &manifest,
        "[workspace]\n[package]\nname = \"uni-core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nname = \"uni_core\"\n",
    )
    .unwrap();
    manifest
}

fn test_cargo_metadata(target_directory: Utf8PathBuf) -> CargoPackageMetadata {
    CargoPackageMetadata {
        target_directory,
        package_name: "uni-core".to_string(),
        lib_target_name: "uni_core".to_string(),
    }
}

fn assert_no_staging_residue(parent: &Utf8Path, public_name: &str) {
    let prefix = format!(".{public_name}.staging-");
    let residue = std::fs::read_dir(parent)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with(&prefix))
        .collect::<Vec<_>>();
    assert!(residue.is_empty(), "staging residue remains: {residue:?}");
}

fn publish_fixture(public: &Utf8Path, file: &str, contents: &[u8]) {
    let stage = ManagedPackageStage::begin(public).unwrap();
    assert_eq!(stage.root().parent(), public.parent());
    assert_eq!(
        std::fs::read(stage.root().join(MANAGED_PACKAGE_MARKER_NAME)).unwrap(),
        MANAGED_PACKAGE_MARKER_CONTENT
    );
    std::fs::write(stage.root().join(file), contents).unwrap();
    stage.publish().unwrap();
}

#[test]
fn managed_stage_publishes_fresh_root_with_fixed_marker() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let public = parent.join("package");

    publish_fixture(&public, "fresh.txt", b"fresh\n");

    assert_eq!(std::fs::read(public.join("fresh.txt")).unwrap(), b"fresh\n");
    assert_eq!(
        std::fs::read(public.join(MANAGED_PACKAGE_MARKER_NAME)).unwrap(),
        b"uniffi-managed-package\n"
    );
    assert_no_staging_residue(parent, "package");
}

#[test]
fn managed_stage_marked_repeat_replaces_the_entire_generation() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let public = parent.join("package");
    publish_fixture(&public, "old-only.txt", b"old\n");

    let stage = ManagedPackageStage::begin(&public).unwrap();
    assert!(
        !stage.root().join("old-only.txt").exists(),
        "a new generation must never seed files from the public root"
    );
    std::fs::create_dir_all(stage.root().join("src")).unwrap();
    std::fs::write(stage.root().join("src/index.web.js"), "new\n").unwrap();
    stage.publish().unwrap();

    assert!(!public.join("old-only.txt").exists());
    assert_eq!(
        std::fs::read_to_string(public.join("src/index.web.js")).unwrap(),
        "new\n"
    );
    assert_no_staging_residue(parent, "package");
}

#[test]
fn managed_stage_refuses_nonempty_unowned_or_wrongly_marked_roots() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();

    let unowned = parent.join("unowned");
    std::fs::create_dir(&unowned).unwrap();
    std::fs::write(unowned.join("user.txt"), b"keep\n").unwrap();
    let error = ManagedPackageStage::begin(&unowned).err().unwrap();
    assert!(format!("{error:#}").contains("lacks ownership marker"));
    assert_eq!(std::fs::read(unowned.join("user.txt")).unwrap(), b"keep\n");

    let wrong = parent.join("wrong");
    std::fs::create_dir(&wrong).unwrap();
    std::fs::write(wrong.join(MANAGED_PACKAGE_MARKER_NAME), b"wrong\n").unwrap();
    let error = ManagedPackageStage::begin(&wrong).err().unwrap();
    assert!(format!("{error:#}").contains("unexpected content"));
    assert_eq!(
        std::fs::read(wrong.join(MANAGED_PACKAGE_MARKER_NAME)).unwrap(),
        b"wrong\n"
    );
}

#[cfg(unix)]
#[test]
fn managed_stage_refuses_symlinked_ownership_marker() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let public = parent.join("package");
    std::fs::create_dir(&public).unwrap();
    std::fs::write(parent.join("marker"), MANAGED_PACKAGE_MARKER_CONTENT).unwrap();
    std::os::unix::fs::symlink(
        parent.join("marker"),
        public.join(MANAGED_PACKAGE_MARKER_NAME),
    )
    .unwrap();

    let error = ManagedPackageStage::begin(&public).err().unwrap();
    assert!(format!("{error:#}").contains("regular non-symlink file"));
}

#[test]
fn managed_stage_build_failure_preserves_public_generation() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let public = parent.join("package");
    publish_fixture(&public, "generation.txt", b"old\n");

    {
        let stage = ManagedPackageStage::begin(&public).unwrap();
        std::fs::write(stage.root().join("generation.txt"), b"partial\n").unwrap();
        // Returning from a managed build before publish drops the sibling
        // staging directory and never mutates the public generation.
        drop(stage);
    }

    assert_eq!(
        std::fs::read(public.join("generation.txt")).unwrap(),
        b"old\n"
    );
    assert_no_staging_residue(parent, "package");
}

#[test]
fn managed_stage_replaces_an_empty_unmarked_root() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let public = parent.join("package");
    std::fs::create_dir(&public).unwrap();

    publish_fixture(&public, "generated.txt", b"generated\n");
    assert_eq!(
        std::fs::read(public.join("generated.txt")).unwrap(),
        b"generated\n"
    );
}

#[test]
fn managed_entrypoint_output_is_deterministic() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let render = |root: Utf8PathBuf| {
        let layout = ManagedLayout {
            source_root: root.join("src/ffi"),
            artifact_root: root.join("artifacts"),
            host_crates_root: root.join("native/hosts"),
            package_dir: root.clone(),
        };
        layout.emit_web_entrypoint().unwrap();
        layout.emit_mini_program_entrypoint().unwrap();
        layout.emit_node_entrypoint().unwrap();
        layout.emit_electron_entrypoint().unwrap();
        [
            "src/index.web.js",
            "src/index.mini-program.js",
            "src/index.mini-program.d.ts",
            "src/index.node.js",
            "src/index.electron.js",
        ]
        .map(|path| std::fs::read(root.join(path)).unwrap())
    };

    let first = render(parent.join("one"));
    let second = render(parent.join("two"));
    assert_eq!(first, second);
    assert!(String::from_utf8(first[0].clone())
        .unwrap()
        .contains("export * from \"./ffi/browser/index.js\";"));
}

#[test]
fn managed_layout_derives_paths_without_creating_the_public_root() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let manifest = write_test_manifest(&parent.join("crate"));
    let package = parent.join("package");
    let mut args = empty_build_args();
    args.manifest_path = manifest;
    args.out_dir = None;
    args.managed_layout = true;
    args.package_dir = Some(package.clone());
    args.target = vec![ArtifactTargetArg::Wasm, ArtifactTargetArg::Node];
    let targets = expand_targets(&args.target).unwrap();

    let layout = ManagedLayout::apply(&mut args, &targets).unwrap().unwrap();
    assert_eq!(layout.package_dir, package);
    assert_eq!(
        args.out_dir.as_deref(),
        Some(package.join("src/ffi").as_path())
    );
    assert_eq!(
        args.host_crates_dir.as_deref(),
        Some(package.join("native/hosts").as_path())
    );
    assert_eq!(args.package_root.as_deref(), Some(package.as_path()));
    assert!(!package.exists());
}

#[test]
fn managed_android_aar_override_is_rebased_below_the_private_stage() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let manifest = write_test_manifest(&parent.join("crate"));
    let package = parent.join("package");
    let public_aar = package.join("custom/android/uni-core.aar");
    let mut args = empty_build_args();
    args.manifest_path = manifest;
    args.out_dir = None;
    args.managed_layout = true;
    args.package_dir = Some(package.clone());
    args.target = vec![ArtifactTargetArg::Android];
    args.android_aar_out = Some(public_aar.clone());
    let targets = expand_targets(&args.target).unwrap();

    let layout = ManagedLayout::apply(&mut args, &targets).unwrap().unwrap();
    assert_eq!(args.android_aar_out.as_deref(), Some(public_aar.as_path()));
    let stage = ManagedPackageStage::begin(&package).unwrap();
    let private = managed_private_args(&stage, &layout, &args, &targets).unwrap();
    assert_eq!(
        private.android_aar_out.as_deref(),
        Some(stage.root().join("custom/android/uni-core.aar").as_path())
    );
    drop(stage);
    assert!(!package.exists());
    assert_no_staging_residue(parent, "package");
}

#[test]
fn managed_layout_keeps_explicit_cargo_caches_outside_the_staging_package() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let manifest = write_test_manifest(&parent.join("crate"));
    let package = parent.join("package");
    let cache = parent.join("cargo-cache");
    let mut args = empty_build_args();
    args.manifest_path = manifest;
    args.out_dir = None;
    args.managed_layout = true;
    args.package_dir = Some(package.clone());
    args.target = vec![ArtifactTargetArg::Wasm, ArtifactTargetArg::Node];
    args.napi_target_dir = Some(cache.join("napi"));
    args.wasm_target_dir = Some(cache.join("wasm"));
    let targets = expand_targets(&args.target).unwrap();

    let layout = ManagedLayout::apply(&mut args, &targets).unwrap().unwrap();
    let stage = ManagedPackageStage::begin(&package).unwrap();
    let private = managed_private_args(&stage, &layout, &args, &targets).unwrap();
    let resolved_cache = canonicalize_invocation_output(&cache).unwrap();
    assert_eq!(private.napi_target_dir, Some(resolved_cache.join("napi")));
    assert_eq!(
        private.wasm_core_target_dir,
        Some(resolved_cache.join("wasm/core"))
    );
    assert_eq!(
        private.wasm_target_dir,
        Some(resolved_cache.join("wasm/host"))
    );
    assert!(!private.napi_target_dir.unwrap().starts_with(stage.root()));
    assert!(!private.wasm_target_dir.unwrap().starts_with(stage.root()));

    drop(stage);
    assert!(!package.exists());
    assert_no_staging_residue(parent, "package");
}

#[cfg(unix)]
#[test]
fn managed_wasm_rejects_aliased_cache_children_before_core_compilation() {
    let temp = tempfile::tempdir().unwrap();
    let root = Utf8Path::from_path(temp.path()).unwrap();
    let package = root.join("package");
    publish_fixture(&package, "generation.txt", b"previous");
    for name in ["core", "host"] {
        let cache = root.join(format!("{name}-cache"));
        std::fs::create_dir(&cache).unwrap();
        symlink(&package, cache.join(name)).unwrap();
        let mut args = empty_build_args();
        args.manifest_path = write_test_manifest(&root.join("crate"));
        args.out_dir = None;
        args.managed_layout = true;
        args.package_dir = Some(package.clone());
        args.wasm_target_dir = Some(cache);
        let error = build(args).unwrap_err();
        assert!(error.to_string().contains("symlink"), "{error:#}");
        assert_eq!(
            std::fs::read(package.join("generation.txt")).unwrap(),
            b"previous"
        );
        assert_no_staging_residue(root, "package");
    }
}

#[cfg(feature = "cli-ohos")]
#[test]
fn managed_layout_keeps_explicit_ohos_cargo_cache_outside_the_staging_package() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let manifest = write_test_manifest(&parent.join("crate"));
    let package = parent.join("package");
    let cache = parent.join("cargo-cache/ohos");
    let mut args = empty_build_args();
    args.manifest_path = manifest;
    args.out_dir = None;
    args.managed_layout = true;
    args.package_dir = Some(package.clone());
    args.target = vec![ArtifactTargetArg::Harmony];
    args.ohos_no_har = true;
    args.ohos_target_dir = Some(cache.clone());
    let targets = expand_targets(&args.target).unwrap();

    let layout = ManagedLayout::apply(&mut args, &targets).unwrap().unwrap();
    let stage = ManagedPackageStage::begin(&package).unwrap();
    let private = managed_private_args(&stage, &layout, &args, &targets).unwrap();
    assert_eq!(
        private.ohos_target_dir,
        Some(canonicalize_invocation_output(&cache).unwrap())
    );
    assert!(!private.ohos_target_dir.unwrap().starts_with(stage.root()));

    drop(stage);
    assert!(!package.exists());
    assert_no_staging_residue(parent, "package");
}

#[test]
fn managed_layout_rejects_cargo_cache_overlapping_the_public_package() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let manifest = write_test_manifest(&parent.join("crate"));
    let package = parent.join("package");
    publish_fixture(&package, "generation.txt", b"old generation\n");

    for cache in [
        package.join("target"),
        package.clone(),
        parent.to_path_buf(),
    ] {
        let mut args = empty_build_args();
        args.manifest_path = manifest.clone();
        args.out_dir = None;
        args.managed_layout = true;
        args.package_dir = Some(package.clone());
        args.target = vec![ArtifactTargetArg::Wasm];
        args.wasm_target_dir = Some(cache);
        let targets = expand_targets(&args.target).unwrap();
        let layout = ManagedLayout::apply(&mut args, &targets).unwrap().unwrap();
        let stage = ManagedPackageStage::begin(&package).unwrap();

        let error = match managed_private_args(&stage, &layout, &args, &targets) {
            Ok(_) => panic!("overlapping managed Cargo cache unexpectedly accepted"),
            Err(error) => error,
        };
        assert!(
            format!("{error:#}").contains("must be disjoint"),
            "unexpected overlap error: {error:#}"
        );
        drop(stage);
        assert_eq!(
            std::fs::read(package.join("generation.txt")).unwrap(),
            b"old generation\n"
        );
        assert_no_staging_residue(parent, "package");
    }
}

#[test]
fn managed_android_aar_escape_fails_before_staging_and_preserves_external_files() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let manifest = write_test_manifest(&parent.join("crate"));
    let package = parent.join("package");
    publish_fixture(&package, "generation.txt", b"old generation\n");

    for (label, override_path) in [
        ("dotdot", package.join("../outside-dotdot.aar")),
        ("absolute", parent.join("outside-absolute.aar")),
    ] {
        let outside = parent.join(format!("outside-{label}.aar"));
        std::fs::write(&outside, format!("{label} sentinel\n")).unwrap();
        let before = std::fs::read(&outside).unwrap();
        let mut args = empty_build_args();
        args.manifest_path = manifest.clone();
        args.out_dir = None;
        args.managed_layout = true;
        args.package_dir = Some(package.clone());
        args.target = vec![ArtifactTargetArg::Android];
        args.android_aar_out = Some(override_path);

        let error = build(args).unwrap_err();
        assert!(
            format!("{error:#}").contains("managed Android AAR output"),
            "unexpected {label} escape error: {error:#}"
        );
        assert_eq!(std::fs::read(&outside).unwrap(), before);
        assert_eq!(
            std::fs::read(package.join("generation.txt")).unwrap(),
            b"old generation\n"
        );
        assert_eq!(
            std::fs::read(package.join(MANAGED_PACKAGE_MARKER_NAME)).unwrap(),
            MANAGED_PACKAGE_MARKER_CONTENT
        );
        assert_no_staging_residue(parent, "package");
    }
}

#[cfg(feature = "cli-ohos")]
#[test]
fn expands_all_js_targets() {
    assert_eq!(
        expand_targets(&[ArtifactTargetArg::AllJs]).unwrap(),
        ExpandedTargets {
            wasm: true,
            mini_program: true,
            node: true,
            electron: true,
            harmony: true,
            apple: false,
            android: false,
        }
    );
}

#[cfg(not(feature = "cli-ohos"))]
#[test]
fn expands_all_js_targets() {
    assert_eq!(
        expand_targets(&[ArtifactTargetArg::AllJs]).unwrap(),
        ExpandedTargets {
            wasm: true,
            mini_program: true,
            node: true,
            electron: true,
            apple: false,
            android: false,
        }
    );
}

#[cfg(feature = "cli-ohos")]
#[test]
fn expands_all_targets() {
    assert_eq!(
        expand_targets(&[ArtifactTargetArg::All]).unwrap(),
        ExpandedTargets {
            wasm: true,
            mini_program: true,
            node: true,
            electron: true,
            harmony: true,
            apple: true,
            android: true,
        }
    );
}

#[cfg(not(feature = "cli-ohos"))]
#[test]
fn expands_all_targets() {
    assert_eq!(
        expand_targets(&[ArtifactTargetArg::All]).unwrap(),
        ExpandedTargets {
            wasm: true,
            mini_program: true,
            node: true,
            electron: true,
            apple: true,
            android: true,
        }
    );
}

#[test]
fn expands_node_electron_as_one_napi_group() {
    assert_eq!(
        expand_targets(&[ArtifactTargetArg::Node, ArtifactTargetArg::Electron]).unwrap(),
        ExpandedTargets {
            node: true,
            electron: true,
            ..ExpandedTargets::default()
        }
    );
}

#[test]
fn rejects_empty_target_list() {
    assert!(expand_targets(&[]).is_err());
}

#[test]
fn managed_native_only_targets_skip_javascript_package_preparation() {
    for target in [ArtifactTargetArg::Apple, ArtifactTargetArg::Android] {
        let targets = expand_targets(&[target]).unwrap();
        assert!(
            !targets.requires_javascript_package(),
            "managed {target:?} invocation must not prepare a JavaScript package"
        );
    }
    let targets = expand_targets(&[ArtifactTargetArg::Apple, ArtifactTargetArg::Android]).unwrap();
    assert!(!targets.requires_javascript_package());
}

#[test]
fn mixed_targets_require_javascript_package_preparation() {
    for targets in [
        vec![ArtifactTargetArg::Wasm, ArtifactTargetArg::Node],
        vec![ArtifactTargetArg::All],
    ] {
        assert!(expand_targets(&targets)
            .unwrap()
            .requires_javascript_package());
    }
}

#[test]
fn managed_javascript_builders_fail_closed_without_prepared_package() {
    let args = empty_build_args();
    for targets in [
        ExpandedTargets {
            wasm: true,
            ..ExpandedTargets::default()
        },
        ExpandedTargets {
            node: true,
            ..ExpandedTargets::default()
        },
    ] {
        let error = build_private_target_set(&args, &targets, None, false).unwrap_err();
        assert!(
            format!("{error:#}").contains("no prepared JavaScript package"),
            "JavaScript builder did not fail closed: {error:#}"
        );
    }
}

#[test]
fn managed_apple_only_skips_javascript_preparation_before_native_failure() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let manifest = write_test_manifest(&parent.join("crate"));
    let package = parent.join("apple-package");
    publish_fixture(&package, "generation.txt", b"old generation\n");

    let mut args = empty_build_args();
    args.manifest_path = manifest;
    args.out_dir = None;
    args.managed_layout = true;
    args.package_dir = Some(package.clone());
    args.target = vec![ArtifactTargetArg::Apple];
    args.cargo_bin = parent.join("missing-cargo").to_string();

    let error = build(args).unwrap_err();
    let rendered = format!("{error:#}");
    assert!(!rendered.contains("JavaScript package preparation requires"));
    assert!(rendered.contains("building private managed Apple target"));
    assert_eq!(
        std::fs::read(package.join("generation.txt")).unwrap(),
        b"old generation\n"
    );
    assert_no_staging_residue(parent, "apple-package");
}

#[test]
fn managed_android_only_skips_javascript_preparation_before_native_failure() {
    let temp = tempfile::tempdir().unwrap();
    let parent = Utf8Path::from_path(temp.path()).unwrap();
    let manifest = write_test_manifest(&parent.join("crate"));
    let package = parent.join("android-package");
    publish_fixture(&package, "generation.txt", b"old generation\n");
    let ndk = parent.join("ndk");
    let prebuilt = ndk.join("toolchains/llvm/prebuilt/darwin-x86_64");
    std::fs::create_dir_all(prebuilt.join("bin")).unwrap();
    std::fs::write(
        prebuilt.join("bin/aarch64-linux-android23-clang"),
        b"fake clang\n",
    )
    .unwrap();

    let mut args = empty_build_args();
    args.manifest_path = manifest;
    args.out_dir = None;
    args.managed_layout = true;
    args.package_dir = Some(package.clone());
    args.target = vec![ArtifactTargetArg::Android];
    args.android_abi = vec!["arm64-v8a".to_string()];
    args.android_ndk_home = Some(ndk);
    args.cargo_bin = parent.join("missing-cargo").to_string();

    let error = build(args).unwrap_err();
    let rendered = format!("{error:#}");
    assert!(!rendered.contains("JavaScript package preparation requires"));
    assert!(rendered.contains("building private managed Android target"));
    assert_eq!(
        std::fs::read(package.join("generation.txt")).unwrap(),
        b"old generation\n"
    );
    assert_no_staging_residue(parent, "android-package");
}

#[test]
fn native_artifact_bindings_use_the_selected_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let root = Utf8Path::from_path(temp.path()).unwrap();
    let mut args = empty_build_args();
    args.manifest_path = write_test_manifest(root);
    args.no_format = true;
    args.metadata_no_deps = true;
    let source = root.join("src/core.udl");
    std::fs::write(
        &source,
        "namespace sample {};\ninterface Resource { [Async] void finish(); };",
    )
    .unwrap();
    let config = root.join("uniffi.toml");
    std::fs::write(
        &config,
        r#"
        [bindings.swift]
        module_name = "Selected"
        [bindings.kotlin]
        package_name = "selected.sample"
        [bindings.lifecycle]
        close_methods = { Resource = "finish" }
        "#,
    )
    .unwrap();
    let out = root.join("generated");
    let swift = || generate_apple_bindings(&args, source.clone(), out.clone());
    let kotlin = || generate_android_bindings(&args, "uni_core", source.clone(), out.clone());
    swift().unwrap();
    assert_eq!(kotlin().unwrap()["uni_core"], "selected.sample");
    assert!(out.join("Selected.swift").is_file());
    assert!(out.join("selected/sample/sample.kt").is_file());

    std::fs::write(
        &config,
        "[bindings.lifecycle]\nclose_methods = { Resource = 'missing' }",
    )
    .unwrap();
    for error in [swift().unwrap_err(), kotlin().unwrap_err()] {
        assert!(
            format!("{error:#}").contains("Resource.missing"),
            "{error:#}"
        );
    }
    std::fs::remove_file(config).unwrap();
    assert_eq!(kotlin().unwrap()["uni_core"], "uniffi.sample");
}

fn native_component_fixture(root: &Utf8Path) -> BuildArgs {
    let write = |file: &str, text: &str| {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    // Source parsing needs Cargo package metadata but does not build the crates.
    write(
        "uniffi/Cargo.toml",
        "[package]\nname = 'uniffi'\nversion = '0.1.0'",
    );
    write("uniffi/src/lib.rs", "");
    write(
        "Cargo.toml",
        r#"
        [workspace]
        [package]
        name = "primary"
        version = "0.1.0"
        edition = "2021"
        [lib]
        name = "uni_core"
        [dependencies]
        uniffi = { path = "uniffi" }
        helpers = { path = "helpers" }
        "#,
    );
    write(
        "src/lib.rs",
        r#"
        uniffi::setup_scaffolding!();
        #[derive(uniffi::Object)]
        pub struct Resource;
        #[uniffi::export]
        impl Resource {
            pub async fn finish(&self) {}
        }
        "#,
    );
    write(
        "helpers/Cargo.toml",
        "[package]\nname = 'helpers'\nversion = '0.1.0'\n[dependencies]\nuniffi = { path = '../uniffi' }",
    );
    write(
        "helpers/src/lib.rs",
        "uniffi::setup_scaffolding!();\n#[uniffi::export]\npub fn count() -> u32 { 42 }",
    );
    write(
        "settings/global.toml",
        r#"
        [crate-roots]
        uni_core = "moved"
        [crates.uni_core.bindings.kotlin]
        package_name = "configured.main"
        [crates.helpers.bindings.kotlin]
        package_name = "configured.helpers"
        "#,
    );
    write(
        "settings/moved/uniffi.toml",
        "[bindings.lifecycle]\nclose_methods = { Resource = 'finish' }",
    );
    let mut args = empty_build_args();
    args.manifest_path = root.join("Cargo.toml");
    args.config = Some(root.join("settings/global.toml"));
    args.no_format = true;
    args.metadata_no_deps = true;
    args
}

#[test]
fn android_package_override_preserves_other_crates_and_relative_config() {
    let temp = tempfile::tempdir().unwrap();
    let root = Utf8Path::from_path(temp.path()).unwrap();
    let mut args = native_component_fixture(root);
    let jni = root.join("jni");
    std::fs::create_dir(&jni).unwrap();
    let generate = |args: &BuildArgs, out: &str| -> Result<()> {
        let kotlin = root.join(out);
        let primary_crate = args.crate_name.as_deref().unwrap_or("uni_core");
        let packages =
            generate_android_bindings(args, primary_crate, "src:uni_core".into(), kotlin.clone())?;
        create_android_aar(
            &root.join(format!("{out}.aar")),
            &root.join(format!("{out}-aar")),
            &jni,
            &kotlin,
            primary_crate,
            &packages,
        )
    };
    let check = |out: &str, manifest_package: &str, keep: &[&str]| {
        let staging = root.join(format!("{out}-aar"));
        assert_eq!(
            std::fs::read_to_string(staging.join("AndroidManifest.xml")).unwrap(),
            android_manifest(manifest_package),
        );
        let rules = std::fs::read_to_string(staging.join("proguard.txt")).unwrap();
        let expected = keep
            .iter()
            .map(|name| format!("-keep class {name}.** {{ *; }}\n"))
            .collect::<String>();
        assert_eq!(rules, expected);
    };
    generate(&args, "default").unwrap();
    assert!(root.join("default/configured/main/uni_core.kt").is_file());
    check(
        "default",
        "configured.main",
        &["configured.helpers", "configured.main"],
    );

    args.android_package_name = Some("app.overridden".into());
    generate(&args, "all").unwrap();
    assert!(root.join("all/app/overridden/uni_core.kt").is_file());
    assert!(root.join("all/configured/helpers/helpers.kt").is_file());
    check(
        "all",
        "app.overridden",
        &["app.overridden", "configured.helpers"],
    );
    args.crate_name = Some("helpers".into());
    generate(&args, "one").unwrap();
    assert!(root.join("one/app/overridden/helpers.kt").is_file());
    assert!(!root.join("one/configured/main/uni_core.kt").exists());
    check("one", "app.overridden", &["app.overridden"]);

    args.crate_name = None;
    args.android_package_name = Some("configured.helpers".into());
    generate(&args, "shared").unwrap();
    check("shared", "configured.helpers", &["configured.helpers"]);

    std::fs::write(
        root.join("settings/moved/uniffi.toml"),
        "[bindings.lifecycle]\nclose_methods = { Resource = 'missing' }",
    )
    .unwrap();
    let error = generate(&args, "bad-lifecycle").unwrap_err();
    assert!(
        format!("{error:#}").contains("Resource.missing"),
        "{error:#}"
    );
}

#[test]
fn android_package_override_rejects_invalid_path_components() {
    let temp = tempfile::tempdir().unwrap();
    let root = Utf8Path::from_path(temp.path()).unwrap();
    let mut args = empty_build_args();
    args.manifest_path = write_test_manifest(root);
    args.metadata_no_deps = true;
    args.no_format = true;
    let source = root.join("src/sample.udl");
    std::fs::write(&source, "namespace sample { u32 count(); };").unwrap();
    let outside = root.join("outside");
    for name in [outside.as_str(), "a..b", "a/b", "a\\b", "a\"b", "a\nb"] {
        args.android_package_name = Some(name.into());
        let error = generate_android_bindings(&args, "uni_core", source.clone(), root.join("out"))
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("Invalid Kotlin package name"),
            "{error:#}"
        );
    }
    assert!(!outside.exists());
}

#[test]
fn apple_helpers_derive_package_contract_names() {
    let meta = test_cargo_metadata(Utf8PathBuf::from("/repo/target"));
    assert_eq!(apple_package_product_name(&meta), "UniCoreApple");
    assert_eq!(
        upper_camel_case_identifier("hello-world_core"),
        "HelloWorldCore"
    );
}

#[test]
fn xcframework_uses_the_generated_ffi_module_and_headers() {
    let temp = tempfile::tempdir().unwrap();
    let root = Utf8Path::from_path(temp.path()).unwrap();
    let mut args = native_component_fixture(root);
    args.apple_xcframework_out = Some(root.join("uni_core.xcframework"));
    let meta = test_cargo_metadata(root.join("target"));
    let generate = |args: &BuildArgs, name: &str| {
        let swift = root.join(name);
        let (options, paths) = native_binding_options(
            args,
            TargetLanguage::Swift,
            "src:uni_core".into(),
            swift.clone(),
        );
        let bindings =
            generate_swift_framework_bindings(options, paths, &meta.lib_target_name).unwrap();
        let headers = swift.join("headers");
        stage_swift_headers(&swift, &headers, &bindings).unwrap();
        let framework = swift.join(format!("{}.framework", bindings.module_name));
        copy_apple_framework_headers(&headers, &framework, &bindings).unwrap();
        let map = std::fs::read_to_string(framework.join("Modules/module.modulemap")).unwrap();
        let flat = std::fs::read_to_string(headers.join("module.modulemap")).unwrap();
        assert_eq!(map, format!("framework {flat}"));
        let names = ApplePackageNames {
            product: apple_package_product_name(&meta),
            binary_target: bindings.module_name,
        };
        let manifest = apple_package_manifest_source(&names, args).unwrap();
        assert!(manifest.contains(&format!("dependencies: [\"{}\"]", names.binary_target)));
        (framework, map)
    };
    let (framework, map) = generate(&args, "default");
    assert!(map.contains("framework module uni_coreFFI"));
    assert!(map.contains("header \"uni_coreFFI.h\""));
    assert!(map.contains("header \"helpersFFI.h\""));
    assert!(framework.join("Headers/helpersFFI.h").is_file());
    assert!(std::fs::read_to_string(root.join("default/helpers.swift"))
        .unwrap()
        .contains("import uni_coreFFI"));

    std::fs::write(
        args.config.as_ref().unwrap(),
        "[crates.uni_core.bindings.swift]\nmodule_name = 'Selected'\nffi_module_filename = 'Bridge'",
    )
    .unwrap();
    let (framework, map) = generate(&args, "renamed");
    assert!(framework.ends_with("SelectedFFI.framework"));
    assert!(framework.join("Headers/Bridge.h").is_file());
    assert!(map.contains("framework module SelectedFFI"));
    assert!(map.contains("header \"Bridge.h\""));
    assert!(map.contains("header \"helpersFFI.h\""));

    std::fs::write(
        args.config.as_ref().unwrap(),
        r#"
        [defaults.bindings.swift]
        ffi_module_name = "Shared"
        [crates.uni_core.bindings.swift]
        module_name = "Selected"
        ffi_module_filename = "Bridge"
        [crates.helpers.bindings.swift]
        ffi_module_filename = "Support"
        link_frameworks = ["CoreBluetooth"]
        "#,
    )
    .unwrap();
    let (framework, map) = generate(&args, "shared");
    assert!(framework.ends_with("Shared.framework"));
    assert!(framework.join("Headers/Bridge.h").is_file());
    assert!(framework.join("Headers/Support.h").is_file());
    assert!(map.contains("header \"Bridge.h\""));
    assert!(map.contains("header \"Support.h\""));
    assert!(map.contains("link framework \"CoreBluetooth\""));
    assert_eq!(map.matches("module Shared").count(), 1);
    assert!(std::fs::read_to_string(root.join("shared/Selected.swift"))
        .unwrap()
        .contains("import Shared"));

    args.crate_name = Some("helpers".into());
    let (framework, map) = generate(&args, "one");
    assert!(framework.join("Headers/Support.h").is_file());
    assert!(!map.contains("Bridge.h"));
    assert!(!framework.join("Headers/Bridge.h").exists());
}

#[test]
fn xcframework_validates_the_ffi_module_even_with_a_separate_filename() {
    let temp = tempfile::tempdir().unwrap();
    let root = Utf8Path::from_path(temp.path()).unwrap();
    let mut args = native_component_fixture(root);
    args.crate_name = Some("uni_core".into());
    std::fs::write(
        args.config.as_ref().unwrap(),
        "[crates.uni_core.bindings.swift]\nffi_module_name = '../Outside'\nffi_module_filename = 'Bridge'",
    )
    .unwrap();
    let (options, paths) = native_binding_options(
        &args,
        TargetLanguage::Swift,
        "src:uni_core".into(),
        root.join("out"),
    );
    let error = generate_swift_framework_bindings(options, paths, "uni_core").unwrap_err();
    assert!(format!("{error:#}").contains("Swift output filename"));
    assert!(!root.join("out/Bridge.h").exists());
}

#[test]
fn computes_apple_cdylib_path() {
    let meta = test_cargo_metadata(Utf8PathBuf::from("/repo/target"));
    assert_eq!(
        apple_cdylib_path(&meta, "aarch64-apple-ios", "release"),
        Utf8PathBuf::from("/repo/target/aarch64-apple-ios/release/libuni_core.dylib")
    );
}

#[test]
fn tvos_device_and_simulator_are_separate_from_ios() {
    let mut args = empty_build_args();
    assert!(!apple_package_platform_lines(&args).contains(".tvOS("));
    for (target, slice, sdk, platform) in [
        ("aarch64-apple-tvos", "tvos-arm64", "appletvos", "AppleTVOS"),
        (
            "aarch64-apple-tvos-sim",
            "tvos-arm64-simulator",
            "appletvsimulator",
            "AppleTVSimulator",
        ),
    ] {
        assert_eq!(apple_slice_name(target).unwrap(), slice);
        assert_eq!(apple_sdk_name(target).unwrap(), sdk);
        assert_eq!(apple_supported_platform_name(target).unwrap(), platform);
        let mut cargo = Command::new("cargo");
        add_apple_deployment_env(&mut cargo, target);
        let deployment = apple_min_os(target).unwrap();
        assert!(cargo.get_envs().any(|(name, value)| {
            name == "TVOS_DEPLOYMENT_TARGET" && value == Some(std::ffi::OsStr::new(&deployment))
        }));
        args.apple_target.push(target.to_owned());
    }
    let platforms = apple_package_platform_lines(&args);
    assert_eq!(platforms.matches(".tvOS(").count(), 1);
    assert!(platforms.contains(&format!(".tvOS(\"{}\")", tvos_deployment_target())));
    assert!(!platforms.contains(".iOS("));
    args.apple_target.push("aarch64-apple-ios-sim".into());
    args.apple_target.push("aarch64-apple-ios-macabi".into());
    let platforms = apple_package_platform_lines(&args);
    for platform in [".tvOS(", ".iOS(", ".macCatalyst("] {
        assert_eq!(platforms.matches(platform).count(), 1);
    }
}

#[test]
fn catalyst_has_distinct_slice_and_native_sdk() {
    let target = "aarch64-apple-ios-macabi";
    assert_eq!(apple_slice_name(target).unwrap(), "ios-arm64-maccatalyst");
    assert_ne!(
        apple_slice_name(target).unwrap(),
        apple_slice_name("aarch64-apple-ios-sim").unwrap()
    );
    assert_eq!(apple_sdk_name(target).unwrap(), "macosx");
    assert_eq!(apple_supported_platform_name(target).unwrap(), "MacOSX");
    let mut args = empty_build_args();
    args.apple_target = vec![target.to_owned()];
    let platforms = apple_package_platform_lines(&args);
    assert!(platforms.contains(".macCatalyst("));
    assert!(!platforms.contains(".iOS("));
    assert!(!platforms.contains(".macOS("));
}

#[cfg(unix)]
#[test]
fn catalyst_framework_uses_versioned_macos_layout() {
    let directory = tempfile::tempdir().unwrap();
    let framework = Utf8PathBuf::from_path_buf(directory.path().join("Probe.framework")).unwrap();
    let (binary, info, _) =
        create_apple_framework_layout("aarch64-apple-ios-macabi", &framework, "Probe").unwrap();
    assert_eq!(binary, framework.join("Versions/A/Probe"));
    assert_eq!(info, framework.join("Versions/A/Resources/Info.plist"));
    assert_eq!(
        std::fs::read_link(framework.join("Versions/Current")).unwrap(),
        std::path::PathBuf::from("A")
    );
    assert!(framework.join("Headers").is_dir());
    assert!(framework.join("Modules").is_dir());
}

#[test]
fn renders_xcodebuild_create_xcframework_args() {
    let args = xcodebuild_create_xcframework_args(
        &[
            Utf8PathBuf::from("/target/device/uni_coreFFI.framework"),
            Utf8PathBuf::from("/target/sim/uni_coreFFI.framework"),
        ],
        Utf8Path::new("/out/uni_core.xcframework"),
    );
    assert_eq!(
        args,
        vec![
            "-create-xcframework",
            "-framework",
            "/target/device/uni_coreFFI.framework",
            "-framework",
            "/target/sim/uni_coreFFI.framework",
            "-output",
            "/out/uni_core.xcframework",
        ]
    );
}

#[test]
fn maps_android_abi() {
    assert_eq!(
        android_abi("arm64-v8a").unwrap(),
        AndroidAbi {
            abi: "arm64-v8a",
            rust_target: "aarch64-linux-android",
            clang_prefix: "aarch64-linux-android",
        }
    );
    assert_eq!(
        android_abi("armeabi-v7a").unwrap().clang_prefix,
        "armv7a-linux-androideabi"
    );
    assert!(android_abi("mips").is_err());
}

#[test]
fn computes_android_linker_env() {
    assert_eq!(
        android_linker_env("aarch64-linux-android"),
        "CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER"
    );
}

#[test]
fn computes_android_sharedlib_path() {
    let meta = test_cargo_metadata(Utf8PathBuf::from("/repo/target"));
    assert_eq!(
        android_sharedlib_path(&meta, "aarch64-linux-android", "debug"),
        Utf8PathBuf::from("/repo/target/aarch64-linux-android/debug/libuni_core.so")
    );
}

#[test]
fn renders_android_manifest() {
    assert!(android_manifest("com.example.core").contains("package=\"com.example.core\""));
}

#[test]
fn managed_stage_does_not_publish_a_plan_or_journal() {
    let temp = tempfile::tempdir().unwrap();
    let public = Utf8Path::from_path(temp.path()).unwrap().join("package");
    publish_fixture(&public, "generated.txt", b"data");
    let mut paths = std::fs::read_dir(&public)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    paths.sort();
    assert_eq!(paths, [MANAGED_PACKAGE_MARKER_NAME, "generated.txt"]);
}

#[test]
fn artifacts_cli_rejects_external_tool_flags() {
    for flag in [
        "--wasm-bindgen-dir",
        "--ohos-rs-dir",
        "--wasm-bindgen-bin",
        "--ohrs-bin",
    ] {
        let error = ArtifactsArgs::augment_args(clap::Command::new("artifacts"))
            .try_get_matches_from([
                "artifacts",
                "build",
                "--manifest-path",
                "Cargo.toml",
                flag,
                "tool",
            ])
            .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
    }
}

#[test]
fn plan_and_build_require_explicit_json_modes() {
    let cli = || ArtifactsArgs::augment_args(clap::Command::new("artifacts"));
    let preview =
        cli().try_get_matches_from(["artifacts", "plan", "--manifest-path", "Cargo.toml"]);
    assert_eq!(
        preview.unwrap_err().kind(),
        clap::error::ErrorKind::MissingRequiredArgument
    );
    let command = cli()
        .try_get_matches_from(["artifacts", "build", "--manifest-path", "Cargo.toml"])
        .unwrap();
    assert!(!command
        .subcommand_matches("build")
        .unwrap()
        .get_flag("plan_json"));
}

#[test]
fn javascript_support_is_validated_and_copied_into_the_source_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = Utf8Path::from_path(temp.path()).unwrap();
    let source = root.join("consumer-support");
    std::fs::create_dir_all(source.join("nested")).unwrap();
    std::fs::write(source.join("email.js"), "export const email = true;\n").unwrap();
    std::fs::write(
        source.join("nested/email.d.ts"),
        "export declare const email: boolean;\n",
    )
    .unwrap();

    let package = root.join("package");
    let mut args = empty_build_args();
    args.out_dir = Some(package.join("src/ffi"));
    args.package_root = Some(package.clone());
    args.javascript_support_dir = Some(source.clone());
    install_javascript_support(&args).unwrap();

    assert_eq!(
        std::fs::read_to_string(package.join("src/ffi/support/email.js")).unwrap(),
        "export const email = true;\n"
    );
    assert!(package.join("src/ffi/support/nested/email.d.ts").is_file());

    std::fs::write(source.join("invalid.bin"), [0xff, 0xfe]).unwrap();
    let error = install_javascript_support(&args).unwrap_err().to_string();
    assert!(error.contains("not UTF-8 text"), "{error}");
    assert_eq!(
        std::fs::read_to_string(package.join("src/ffi/support/email.js")).unwrap(),
        "export const email = true;\n",
        "validation failure must leave the previously copied support tree unchanged"
    );
}

#[cfg(feature = "cli-ohos")]
#[test]
fn artifacts_cli_wires_harmony_har_options() {
    let command = ArtifactsArgs::augment_args(clap::Command::new("artifacts"));
    let build = command.find_subcommand("build").unwrap();
    for required in [
        "ohos-package-name",
        "ohos-package-type",
        "ohos-integrated-hsp",
        "ohos-runtime-hsp-out",
        "ohos-interface-har-out",
        "ohos-no-har",
    ] {
        assert!(build
            .get_arguments()
            .any(|argument| argument.get_long() == Some(required)));
    }
}

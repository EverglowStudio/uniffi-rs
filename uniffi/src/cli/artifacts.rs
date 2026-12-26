/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::javascript::{
    build_core_library, build_library, build_napi_prepared, build_wasm_prepared,
    cargo_build_command, emit_mini_program_wasm_runtime, generate_js, BuildNapiArgs, BuildWasmArgs,
    NapiBuildFlavorArg, WasmBindgenTargetArg,
};
#[cfg(feature = "cli-ohos")]
use super::javascript::{build_ohos_deferred_prepared, build_ohos_prepared, BuildOhosArgs};
use anyhow::{bail, Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_metadata::MetadataCommand;
use clap::{Args, Subcommand, ValueEnum};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Seek, Write};
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::process::Command;
use uniffi_bindgen::{
    bindings::{
        generate_kotlin_bindings, generate_swift_framework_bindings, generate_with_bindgen_paths,
        GenerateOptions, SwiftFrameworkBindings, TargetLanguage,
    },
    BindgenPaths,
};
use uniffi_bindgen_javascript::{package::GeneratedPackage, FlavorTarget, HostCrateOptions};

use super::artifact_staging::*;

mod wasm_plan;

#[derive(Args)]
pub(crate) struct ArtifactsArgs {
    #[clap(subcommand)]
    pub command: ArtifactsCommands,
}

#[derive(Subcommand)]
pub(crate) enum ArtifactsCommands {
    /// Inspect a managed Wasm host without compiling or publishing it.
    ///
    /// Requires --target wasm --managed-layout --library-path <compiled-library>.
    /// Use artifacts build --plan-json to inspect and build in the same process.
    Plan {
        /// Write one JSON object to stdout.
        #[clap(long, required = true)]
        json: bool,
        #[clap(flatten)]
        args: BuildArgs,
    },
    /// Build final UniFFI consumer artifacts.
    Build {
        /// Print the managed Wasm plan and wait for a "build" line on stdin before compiling the host.
        #[clap(long)]
        plan_json: bool,
        #[clap(flatten)]
        args: BuildArgs,
    },
}

#[derive(Clone, Args)]
pub(crate) struct BuildArgs {
    /// Root package Cargo manifest.
    #[clap(long = "manifest-path")]
    manifest_path: Utf8PathBuf,

    /// Directory in which to write generated files. Required unless --managed-layout is used.
    #[clap(long, short)]
    out_dir: Option<Utf8PathBuf>,

    /// Artifact target(s) to build.
    #[clap(long = "target", value_enum)]
    target: Vec<ArtifactTargetArg>,

    /// Read metadata from a compiled library. Skips native compilation for a Wasm-only build.
    #[clap(long = "library-path", conflicts_with = "source")]
    library_path: Option<Utf8PathBuf>,

    /// Optional UDL or source input passed directly to the generator.
    #[clap(long)]
    source: Option<Utf8PathBuf>,

    /// Directory (default `<out-dir>/native/hosts`, or `<package-dir>/native/hosts`
    /// in managed mode) in which to emit generated host crates.
    #[clap(long = "host-crates-dir")]
    host_crates_dir: Option<Utf8PathBuf>,

    /// Invocation package root. All generated source, native and host files
    /// must remain below this directory.
    #[clap(skip)]
    package_root: Option<Utf8PathBuf>,

    #[clap(skip)]
    logical_host_crates_dir: Option<Utf8PathBuf>,

    /// Directory for built non-source artifacts. With it, wasm-bindgen output
    /// defaults to `<artifact-dir>/browser/pkg` and a composite Node/Electron
    /// addon to `<artifact-dir>/node/<host-stem>.node`; otherwise wasm uses
    /// `<out-dir>/browser/pkg`.
    #[clap(long = "artifact-dir")]
    artifact_dir: Option<Utf8PathBuf>,

    /// Opt in to a package-oriented artifact layout rooted at --package-dir.
    #[clap(long = "managed-layout")]
    managed_layout: bool,

    /// Package root used by --managed-layout. Defaults to the current working directory.
    #[clap(long = "package-dir")]
    package_dir: Option<Utf8PathBuf>,

    /// Build the root package and generated host crates in release mode.
    #[clap(long)]
    release: bool,

    /// Cargo features enabled on the root package and its generated hosts.
    /// May be repeated or comma-separated.
    #[clap(long = "cargo-feature", value_delimiter = ',')]
    cargo_features: Vec<String>,

    /// Override the `cargo` binary to invoke.
    #[clap(long = "cargo-bin", default_value = "cargo")]
    cargo_bin: String,

    /// Do not try to format generated bindings.
    #[clap(long, short)]
    no_format: bool,

    /// Global UniFFI config file with [defaults], [crates.<name>] or [crate-roots].
    #[clap(long, short)]
    config: Option<Utf8PathBuf>,

    /// Directory of consumer-owned JavaScript/TypeScript support sources used
    /// by configured custom types. Its contents are copied into the generated
    /// source root as `support/` before any target is built.
    #[clap(long = "javascript-support-dir")]
    javascript_support_dir: Option<Utf8PathBuf>,

    /// Optional crate filter passed through to generators.
    #[clap(long = "crate")]
    crate_name: Option<String>,

    /// Whether we should exclude dependencies when running cargo metadata.
    #[clap(long)]
    metadata_no_deps: bool,

    /// Where to write the wasm-bindgen output tree. Defaults to
    /// `<artifact-dir>/browser/pkg` when --artifact-dir is set, otherwise `<out-dir>/browser/pkg`.
    #[clap(long = "wasm-bindgen-out-dir")]
    wasm_bindgen_out_dir: Option<Utf8PathBuf>,

    /// wasm-bindgen output target.
    #[clap(long = "wasm-bindgen-target", value_enum, default_value = "web")]
    wasm_bindgen_target: WasmBindgenTargetArg,

    /// Cargo target directory for the generated N-API host build.
    #[clap(long = "napi-target-dir")]
    napi_target_dir: Option<Utf8PathBuf>,

    /// Cargo target directory for the generated wasm host build. In managed
    /// mode this is an external cache root with `core` and `host` children.
    #[clap(long = "wasm-target-dir")]
    wasm_target_dir: Option<Utf8PathBuf>,

    /// Invocation-private Cargo target directory for the root-package wasm build.
    #[clap(skip)]
    wasm_core_target_dir: Option<Utf8PathBuf>,

    /// Output directory for built OHOS dist artifacts (intermediate native output).
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-dist-dir")]
    pub(super) ohos_dist_dir: Option<Utf8PathBuf>,

    /// OHPM package name for generated Harmony package metadata (HAR or HSP;
    /// supports scoped names like `@scope/name`).
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-package-name")]
    pub(super) ohos_package_name: Option<String>,

    /// Harmony module name override.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-module-name")]
    ohos_module_name: Option<String>,

    /// Semantic version override for generated Harmony package metadata.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-package-version")]
    ohos_package_version: Option<String>,

    /// Author override for generated Harmony package metadata.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-author")]
    ohos_author: Option<String>,

    /// SPDX license override for generated Harmony package metadata.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-license")]
    ohos_license: Option<String>,

    /// Description override for generated Harmony package metadata.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-description")]
    ohos_description: Option<String>,

    /// Minimum compatible Harmony/OpenHarmony SDK version. Must be explicit for final HAR/HSP packaging.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-compatible-sdk-version")]
    ohos_compatible_sdk_version: Option<String>,

    /// Target Harmony/OpenHarmony SDK version. Defaults to the resolved compile SDK.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-target-sdk-version")]
    ohos_target_sdk_version: Option<String>,

    /// Compatible SDK type, such as HarmonyOS or OpenHarmony.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-compatible-sdk-type")]
    ohos_compatible_sdk_type: Option<String>,

    /// Supported Harmony device type. May be repeated or comma-separated.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-device-type", value_delimiter = ',')]
    ohos_device_types: Vec<String>,

    /// Final Harmony package kind. HAR is the default; choose HSP explicitly.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-package-type", value_enum, default_value = "har")]
    pub(super) ohos_package_kind: super::ohos::PackageKind,

    /// Build an app-independent integrated HSP.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-integrated-hsp")]
    pub(super) ohos_integrated_hsp: bool,

    /// Host application bundleName for a non-integrated HSP.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-hsp-bundle-name")]
    ohos_hsp_bundle_name: Option<String>,

    /// Output `.har` path. Defaults to `<artifact-root>/<package>.har`.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-har-out")]
    pub(super) ohos_har_out: Option<Utf8PathBuf>,

    /// Standalone runtime HSP extracted from the release tgz.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-runtime-hsp-out")]
    pub(super) ohos_runtime_hsp_out: Option<Utf8PathBuf>,

    /// Standalone Interface HAR extracted from the release tgz.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-interface-har-out")]
    pub(super) ohos_interface_har_out: Option<Utf8PathBuf>,

    /// Original release tgz emitted by Hvigor assembleHsp.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-tgz-out")]
    pub(super) ohos_tgz_out: Option<Utf8PathBuf>,

    /// Hvigor wrapper used to build the final compiled HAR.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-hvigorw")]
    ohos_hvigorw: Option<String>,

    /// OHPM executable used to resolve and prepublish the final Harmony package.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-ohpm")]
    ohos_ohpm: Option<String>,

    /// DevEco SDK root used by the generated Hvigor project.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-deveco-sdk-home")]
    ohos_deveco_sdk_home: Option<Utf8PathBuf>,

    /// Skip final HAR packaging and keep only `dist/` intermediate outputs.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-no-har")]
    pub(super) ohos_no_har: bool,

    /// OHOS architecture alias for the built-in OHOS builder. Defaults to `aarch` and `x64`.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-arch")]
    ohos_arch: Vec<String>,

    /// Cargo target directory for the generated OHOS host build. In managed
    /// mode this may be an external Cargo cache outside the package root.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-target-dir")]
    ohos_target_dir: Option<Utf8PathBuf>,

    /// Copy OHOS static `.a` libraries in addition to shared `.so` artifacts.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-static")]
    ohos_static: bool,

    /// Skip copying OHOS native libraries; still generate TypeScript declarations.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-skip-libs")]
    pub(super) ohos_skip_libs: bool,

    /// Skip OHOS napi package version checks.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-skip-check")]
    ohos_skip_check: bool,

    /// Use `cargo zigbuild` for OHOS host builds.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-zigbuild")]
    ohos_zigbuild: bool,

    /// Use HarmonyOS BiSheng toolchain paths for OHOS host builds.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-bisheng")]
    ohos_bisheng: bool,

    /// Package to build when the generated OHOS manifest is a workspace root.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-package")]
    ohos_package: Option<String>,

    /// Skip the check that candidate OHOS packages depend on napi-derive-ohos.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-skip-napi-check")]
    ohos_skip_napi_check: bool,

    /// SONAME linker value for the generated OHOS shared library.
    #[cfg(feature = "cli-ohos")]
    #[clap(long = "ohos-soname")]
    ohos_soname: Option<String>,

    /// Additional cargo args passed to the OHOS host cargo build after `--`.
    #[cfg(feature = "cli-ohos")]
    #[clap(last = true)]
    ohos_cargo_args: Vec<String>,

    /// Apple Rust target triple. Defaults to iOS device and Apple Silicon simulator
    /// for XCFrameworks or the native macOS target for --apple-staticlib.
    #[clap(long = "apple-target")]
    apple_target: Vec<String>,

    /// Publish a native macOS static library, Swift sources, headers and module maps
    /// together under artifacts/apple in a managed Apple package.
    #[clap(long, requires = "managed_layout", conflicts_with_all = ["apple_xcframework_out", "apple_framework_name", "apple_swift_out", "source", "library_path"])]
    apple_staticlib: bool,

    /// Output `.xcframework` path for `--target apple`.
    #[clap(long = "apple-xcframework-out")]
    apple_xcframework_out: Option<Utf8PathBuf>,

    /// Optional directory in which to copy generated Swift sources.
    #[clap(long = "apple-swift-out")]
    apple_swift_out: Option<Utf8PathBuf>,

    /// Optional XCFramework name. Defaults to the output path stem.
    #[clap(long = "apple-framework-name")]
    apple_framework_name: Option<String>,

    /// Android ABI. Defaults to arm64-v8a and x86_64.
    #[clap(long = "android-abi")]
    android_abi: Vec<String>,

    /// Android API level used for NDK clang wrappers.
    #[clap(long = "android-api", default_value_t = 23)]
    android_api: u32,

    /// Android NDK home. Falls back to ANDROID_NDK_HOME or latest ANDROID_SDK_ROOT/ndk/*.
    #[clap(long = "android-ndk-home")]
    android_ndk_home: Option<Utf8PathBuf>,

    /// jniLibs output directory for `--target android`.
    #[clap(long = "android-jni-libs-out")]
    android_jni_libs_out: Option<Utf8PathBuf>,

    /// Optional directory in which to copy generated Kotlin sources.
    #[clap(long = "android-kotlin-out")]
    android_kotlin_out: Option<Utf8PathBuf>,

    /// Kotlin package for the crate selected by --crate or the root library.
    #[clap(long = "android-package-name")]
    android_package_name: Option<String>,

    /// Optional AAR output path for the Android target.
    #[clap(long = "android-aar-out")]
    android_aar_out: Option<Utf8PathBuf>,
}

#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Debug, ValueEnum)]
pub(crate) enum ArtifactTargetArg {
    Wasm,
    #[clap(name = "mini-program")]
    MiniProgram,
    Node,
    Electron,
    #[cfg(feature = "cli-ohos")]
    Harmony,
    Apple,
    Android,
    #[clap(name = "all-js")]
    AllJs,
    All,
}

#[derive(Clone, Default, Debug, Eq, PartialEq)]
struct ExpandedTargets {
    wasm: bool,
    mini_program: bool,
    node: bool,
    electron: bool,
    #[cfg(feature = "cli-ohos")]
    harmony: bool,
    apple: bool,
    android: bool,
}

impl ExpandedTargets {
    fn requires_javascript_package(&self) -> bool {
        #[cfg(feature = "cli-ohos")]
        {
            self.wasm || self.mini_program || self.node || self.electron || self.harmony
        }
        #[cfg(not(feature = "cli-ohos"))]
        {
            self.wasm || self.mini_program || self.node || self.electron
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct ManagedLayout {
    package_dir: Utf8PathBuf,
    source_root: Utf8PathBuf,
    pub(super) artifact_root: Utf8PathBuf,
    host_crates_root: Utf8PathBuf,
}

fn normalize_managed_public_output(
    package_dir: &Utf8Path,
    output: &Utf8Path,
    label: &str,
) -> Result<Utf8PathBuf> {
    if output
        .components()
        .any(|component| matches!(component.as_str(), "." | ".."))
    {
        bail!("managed {label} must not contain `.` or `..` path components: {output}");
    }

    let package_dir = resolve_cwd_path(package_dir)?;
    let output = resolve_cwd_path(output)?;
    let resolved_package = canonicalize_invocation_output(&package_dir)?;
    let resolved_output = canonicalize_invocation_output(&output)?;
    let relative = resolved_output
        .strip_prefix(&resolved_package)
        .with_context(|| {
            format!("managed {label} must remain inside package root {package_dir}: {output}")
        })?;
    if relative.as_str().is_empty() {
        bail!("managed {label} must name an output below package root {package_dir}");
    }
    // Carry only the resolved, package-relative suffix into managed staging;
    // never rebase the caller's original path spelling.
    Ok(package_dir.join(relative))
}

impl ManagedLayout {
    fn apply(args: &mut BuildArgs, targets: &ExpandedTargets) -> Result<Option<Self>> {
        if args.apple_staticlib {
            if !args.managed_layout || args.target != [ArtifactTargetArg::Apple] {
                bail!("--apple-staticlib requires --managed-layout with only --target apple");
            }
            let host = format!("{}-apple-darwin", std::env::consts::ARCH);
            if !cfg!(target_os = "macos")
                || (!args.apple_target.is_empty() && args.apple_target != [host])
            {
                bail!("--apple-staticlib supports only the native macOS target");
            }
        }
        if !args.managed_layout {
            if args.package_dir.is_some() {
                bail!("--package-dir requires --managed-layout");
            }
            if args.out_dir.is_none() {
                bail!("--out-dir <dir> is required unless --managed-layout is used");
            }
            return Ok(None);
        }
        if args.out_dir.is_some() {
            bail!("--managed-layout derives --out-dir; omit --out-dir");
        }
        if args.host_crates_dir.is_some() {
            bail!("--managed-layout derives --host-crates-dir; omit --host-crates-dir");
        }
        if args.artifact_dir.is_some() {
            bail!("--managed-layout derives --artifact-dir; omit --artifact-dir");
        }
        if args.wasm_bindgen_out_dir.is_some() {
            bail!("--managed-layout derives --wasm-bindgen-out-dir; omit --wasm-bindgen-out-dir");
        }
        #[cfg(feature = "cli-ohos")]
        if args.ohos_dist_dir.is_some() {
            bail!("--managed-layout derives --ohos-dist-dir; omit --ohos-dist-dir");
        }
        #[cfg(feature = "cli-ohos")]
        if args.ohos_har_out.is_some() {
            bail!("--managed-layout derives --ohos-har-out; omit --ohos-har-out");
        }
        #[cfg(feature = "cli-ohos")]
        if args.ohos_runtime_hsp_out.is_some() {
            bail!("--managed-layout derives --ohos-runtime-hsp-out; omit --ohos-runtime-hsp-out");
        }
        #[cfg(feature = "cli-ohos")]
        if args.ohos_interface_har_out.is_some() {
            bail!(
                "--managed-layout derives --ohos-interface-har-out; omit --ohos-interface-har-out"
            );
        }
        #[cfg(feature = "cli-ohos")]
        if args.ohos_tgz_out.is_some() {
            bail!("--managed-layout derives --ohos-tgz-out; omit --ohos-tgz-out");
        }
        if args.apple_xcframework_out.is_some() {
            bail!("--managed-layout derives --apple-xcframework-out; omit --apple-xcframework-out");
        }
        if args.apple_swift_out.is_some() {
            bail!("--managed-layout writes Swift sources under src/ffi; omit --apple-swift-out");
        }
        if args.android_jni_libs_out.is_some() {
            bail!("--managed-layout derives --android-jni-libs-out; omit --android-jni-libs-out");
        }
        if args.android_kotlin_out.is_some() {
            bail!(
                "--managed-layout writes Kotlin sources under src/ffi; omit --android-kotlin-out"
            );
        }

        let package_dir = resolve_cwd_path(
            args.package_dir
                .as_deref()
                .unwrap_or_else(|| Utf8Path::new(".")),
        )?;
        if let Some(android_aar_out) = args.android_aar_out.take() {
            args.android_aar_out = Some(normalize_managed_public_output(
                &package_dir,
                &android_aar_out,
                "Android AAR output",
            )?);
        }
        let meta = cargo_package_metadata(&args.manifest_path)?;
        let source_root = package_dir.join("src/ffi");
        let artifact_root = package_dir.join("artifacts");
        let host_crates_root = package_dir.join("native/hosts");

        args.out_dir = Some(source_root.clone());
        args.host_crates_dir = Some(host_crates_root.clone());
        args.package_root = Some(package_dir.clone());
        args.artifact_dir = Some(artifact_root.clone());
        #[cfg(feature = "cli-ohos")]
        if targets.harmony {
            args.ohos_dist_dir = Some(artifact_root.join("harmony/dist"));
            if !args.ohos_no_har {
                let harmony_package = args
                    .ohos_package_name
                    .clone()
                    .unwrap_or_else(|| format!("{}-ohos", meta.package_name));
                args.ohos_package_name = Some(harmony_package.clone());
                let stem = harmony_archive_stem(&harmony_package)?;
                match args.ohos_package_kind {
                    super::ohos::PackageKind::Har => {
                        args.ohos_har_out =
                            Some(artifact_root.join("harmony").join(format!("{stem}.har")));
                    }
                    super::ohos::PackageKind::Hsp => {
                        args.ohos_runtime_hsp_out =
                            Some(artifact_root.join("harmony").join(format!("{stem}.hsp")));
                        args.ohos_interface_har_out = Some(
                            artifact_root
                                .join("harmony")
                                .join(format!("{stem}-interface.har")),
                        );
                        args.ohos_tgz_out =
                            Some(artifact_root.join("harmony").join(format!("{stem}.tgz")));
                    }
                }
            }
        }
        if targets.apple && !args.apple_staticlib {
            args.apple_xcframework_out = Some(
                artifact_root
                    .join("apple")
                    .join(format!("{}.xcframework", meta.lib_target_name)),
            );
        }
        if targets.android {
            args.android_jni_libs_out = Some(artifact_root.join("android/jniLibs"));
        }

        Ok(Some(Self {
            package_dir,
            source_root,
            artifact_root,
            host_crates_root,
        }))
    }

    fn rebased(&self, to: &Utf8Path) -> Result<Self> {
        let rebase = |path: &Utf8Path| -> Result<Utf8PathBuf> {
            Ok(to
                .join(path.strip_prefix(&self.package_dir).with_context(|| {
                    format!("managed layout path escaped package root: {path}")
                })?))
        };
        Ok(Self {
            package_dir: to.to_path_buf(),
            source_root: rebase(&self.source_root)?,
            artifact_root: rebase(&self.artifact_root)?,
            host_crates_root: rebase(&self.host_crates_root)?,
        })
    }

    fn emit_supporting_files(
        &self,
        targets: &ExpandedTargets,
        args: &BuildArgs,
        apple_package: Option<&ApplePackageNames>,
    ) -> Result<()> {
        if targets.wasm {
            self.emit_web_entrypoint()?;
        }
        if targets.mini_program {
            self.emit_mini_program_entrypoint()?;
        }
        if targets.node {
            self.emit_node_entrypoint()?;
        }
        if targets.electron {
            self.emit_electron_entrypoint()?;
        }
        if let Some(names) = apple_package {
            self.emit_apple_package(names, args)?;
        }
        self.emit_gitignore()?;
        Ok(())
    }

    fn emit_web_entrypoint(&self) -> Result<()> {
        self.write_entrypoint(
            &self.package_dir.join("src/index.web.js"),
            &self.source_root.join("browser/index.js"),
            "web",
        )
    }

    fn emit_mini_program_entrypoint(&self) -> Result<()> {
        self.write_entrypoint(
            &self.package_dir.join("src/index.mini-program.js"),
            &self.source_root.join("browser/index.mini-program.js"),
            "mini-program",
        )?;
        self.write_entrypoint(
            &self.package_dir.join("src/index.mini-program.d.ts"),
            &self.source_root.join("browser/index.mini-program.js"),
            "mini-program declarations",
        )
    }

    fn emit_node_entrypoint(&self) -> Result<()> {
        self.write_entrypoint(
            &self.package_dir.join("src/index.node.js"),
            &self.source_root.join("node/index.js"),
            "node",
        )
    }

    fn emit_electron_entrypoint(&self) -> Result<()> {
        self.write_entrypoint(
            &self.package_dir.join("src/index.electron.js"),
            &self.source_root.join("electron/index.js"),
            "electron",
        )
    }

    fn write_entrypoint(
        &self,
        entrypoint: &Utf8Path,
        runtime_entry: &Utf8Path,
        label: &str,
    ) -> Result<()> {
        let parent = entrypoint
            .parent()
            .with_context(|| format!("managed {label} entrypoint has no parent: {entrypoint}"))?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating managed {label} entrypoint dir {parent}"))?;
        let runtime_spec = module_specifier(parent, runtime_entry)?;
        let source = format!(
            "// AUTOGENERATED by uniffi_bindgen_javascript (managed {label} entrypoint).\n\
             // Do not edit by hand.\n\
             \n\
             export * from \"{runtime_spec}\";\n",
        );
        std::fs::write(entrypoint, source)
            .with_context(|| format!("writing managed {label} entrypoint {entrypoint}"))?;
        Ok(())
    }

    fn emit_gitignore(&self) -> Result<()> {
        let gitignore = self.package_dir.join(".gitignore");
        let contents = "\
# UniFFI generated build artifacts\n\
/target/\n\
/cache/\n\
/dist/\n\
/artifacts/**/target/\n\
/artifacts/**/cache/\n\
/artifacts/**/dist/\n\
node_modules/\n\
*.node\n\
*.wasm\n\
*.har\n\
*.hsp\n\
*.tgz\n\
*.xcframework\n\
*.so\n\
*.dylib\n\
*.dll\n\
*.a\n";
        std::fs::write(&gitignore, contents)
            .with_context(|| format!("writing managed .gitignore {gitignore}"))
    }

    fn emit_apple_package(&self, names: &ApplePackageNames, args: &BuildArgs) -> Result<()> {
        let package_root = self.artifact_root.join("apple");
        std::fs::create_dir_all(&package_root)
            .with_context(|| format!("creating Apple artifact root {package_root}"))?;

        let package_name = &names.product;
        let source_dir = package_root.join("Sources").join(package_name);
        std::fs::create_dir_all(&source_dir)
            .with_context(|| format!("creating Apple package source dir {source_dir}"))?;
        let support_file = source_dir.join(format!("{package_name}.swift"));
        std::fs::write(
            &support_file,
            format!(
                "// AUTOGENERATED by uniffi_bindgen_javascript (managed Apple package support).\n\
                 // Do not edit by hand.\n\
                 \n\
                 public enum {package_name}Package {{}}\n"
            ),
        )
        .with_context(|| format!("writing Apple package support source {support_file}"))?;

        let generated_swift_root = self.source_root.join("swift");
        if generated_swift_root.exists() {
            copy_swift_sources(&generated_swift_root, &source_dir)?;
        }
        let package_swift = package_root.join("Package.swift");
        std::fs::write(&package_swift, apple_package_manifest_source(names, args)?)
            .with_context(|| format!("writing Apple package manifest {package_swift}"))?;
        Ok(())
    }
}

fn managed_private_args(
    stage: &ManagedPackageStage,
    layout: &ManagedLayout,
    public: &BuildArgs,
    targets: &ExpandedTargets,
) -> Result<BuildArgs> {
    let mut private = public.clone();
    let rebase = |path: &Utf8Path| -> Result<Utf8PathBuf> {
        Ok(stage.root().join(
            path.strip_prefix(&layout.package_dir)
                .with_context(|| format!("managed output escaped package root: {path}"))?,
        ))
    };
    private.out_dir = public.out_dir.as_deref().map(rebase).transpose()?;
    private.host_crates_dir = public.host_crates_dir.as_deref().map(rebase).transpose()?;
    private.package_root = Some(stage.root().to_path_buf());
    private.artifact_dir = public.artifact_dir.as_deref().map(rebase).transpose()?;
    private.wasm_bindgen_out_dir = public
        .wasm_bindgen_out_dir
        .as_deref()
        .map(rebase)
        .transpose()?;
    #[cfg(feature = "cli-ohos")]
    {
        private.ohos_dist_dir = public.ohos_dist_dir.as_deref().map(rebase).transpose()?;
        private.ohos_har_out = public.ohos_har_out.as_deref().map(rebase).transpose()?;
        private.ohos_runtime_hsp_out = public
            .ohos_runtime_hsp_out
            .as_deref()
            .map(rebase)
            .transpose()?;
        private.ohos_interface_har_out = public
            .ohos_interface_har_out
            .as_deref()
            .map(rebase)
            .transpose()?;
        private.ohos_tgz_out = public.ohos_tgz_out.as_deref().map(rebase).transpose()?;
    }
    private.apple_xcframework_out = public
        .apple_xcframework_out
        .as_deref()
        .map(rebase)
        .transpose()?;
    private.apple_swift_out = public.apple_swift_out.as_deref().map(rebase).transpose()?;
    private.android_jni_libs_out = public
        .android_jni_libs_out
        .as_deref()
        .map(rebase)
        .transpose()?;
    private.android_kotlin_out = public
        .android_kotlin_out
        .as_deref()
        .map(rebase)
        .transpose()?;
    private.android_aar_out = public.android_aar_out.as_deref().map(rebase).transpose()?;
    private.package_dir = Some(stage.root().to_path_buf());
    let build_root = stage.root().join("target");
    private.napi_target_dir = if targets.node || targets.electron {
        Some(managed_external_cache_dir(
            public.napi_target_dir.as_deref(),
            build_root.join("napi"),
            &layout.package_dir,
            "N-API",
        )?)
    } else {
        None
    };
    if targets.wasm || targets.mini_program {
        if let Some(cache_root) = public.wasm_target_dir.as_deref() {
            let cache_root = managed_external_cache_dir(
                Some(cache_root),
                build_root.join("wasm"),
                &layout.package_dir,
                "Wasm",
            )?;
            // Check both cache children before the initial native build can
            // write through an alias into the previously published package.
            private.wasm_core_target_dir = Some(super::javascript::wasm_preflight_nofollow(
                &cache_root.join("core"),
            )?);
            private.wasm_target_dir = Some(super::javascript::wasm_preflight_nofollow(
                &cache_root.join("host"),
            )?);
        } else {
            private.wasm_core_target_dir = Some(build_root.join("wasm/core"));
            private.wasm_target_dir = Some(build_root.join("wasm/host"));
        }
    } else {
        private.wasm_core_target_dir = None;
        private.wasm_target_dir = None;
    }
    #[cfg(feature = "cli-ohos")]
    {
        private.ohos_target_dir = if targets.harmony {
            Some(managed_external_cache_dir(
                public.ohos_target_dir.as_deref(),
                build_root.join("ohos"),
                &layout.package_dir,
                "OHOS",
            )?)
        } else {
            None
        };
    }
    // Generated host manifests are rendered once in the staging tree.  Their
    // dependency paths must point at the eventual package-relative host root,
    // never at the invocation-private staging directory.
    private.logical_host_crates_dir = Some(layout.host_crates_root.clone());
    private.managed_layout = false;
    Ok(private)
}

/// Managed outputs are staged as one package, but Cargo's ordinary target
/// cache is not a public package output.  Honour an explicit cache directory
/// only when it is disjoint from the managed root; otherwise a failed build
/// could mutate the currently published package before staging completes.
fn managed_external_cache_dir(
    explicit: Option<&Utf8Path>,
    fallback: Utf8PathBuf,
    package_dir: &Utf8Path,
    label: &str,
) -> Result<Utf8PathBuf> {
    let Some(explicit) = explicit else {
        return Ok(fallback);
    };
    let cache = canonicalize_invocation_output(explicit)
        .with_context(|| format!("resolving managed {label} Cargo cache {explicit}"))?;
    let package = canonicalize_invocation_output(package_dir)
        .with_context(|| format!("resolving managed package root {package_dir}"))?;
    if cache == package || cache.starts_with(&package) || package.starts_with(&cache) {
        bail!(
            "managed {label} Cargo cache must be disjoint from the managed package root: \
             cache={cache}, package={package}"
        );
    }
    Ok(cache)
}

#[cfg(feature = "cli-ohos")]
struct InvocationMirror {
    _workspace: super::artifact_staging::TemporaryWorkspace,
    root: Utf8PathBuf,
    build_root: Utf8PathBuf,
}

#[cfg(feature = "cli-ohos")]
impl InvocationMirror {
    fn new() -> Result<Self> {
        let workspace =
            super::artifact_staging::TemporaryWorkspace::create("uniffi-artifacts-invocation")
                .context("creating invocation-private artifact mirror")?;
        let root = workspace.mirror_root().to_path_buf();
        let build_root = workspace.build_root().to_path_buf();
        Ok(Self {
            _workspace: workspace,
            root,
            build_root,
        })
    }

    fn map(&self, path: &Utf8Path) -> Result<Utf8PathBuf> {
        let path = canonicalize_invocation_output(path)?;
        let mut mapped = self.root.clone();
        for component in path.components() {
            let value = component.as_str();
            if value.is_empty() || value == "/" || value == "\\" {
                continue;
            }
            let mut encoded = String::with_capacity(value.len() * 2 + 24);
            encoded.push('c');
            encoded.push_str(&value.len().to_string());
            encoded.push('-');
            for byte in value.as_bytes() {
                use std::fmt::Write as _;
                write!(&mut encoded, "{byte:02x}").expect("writing to String cannot fail");
            }
            mapped.push(encoded);
        }
        Ok(mapped)
    }
}
#[cfg(feature = "cli-ohos")]
pub(in crate::cli) fn harmony_archive_stem(package_name: &str) -> Result<String> {
    super::ohos::validate_oh_package_name(package_name)?;
    Ok(package_name.trim_start_matches('@').replace('/', "-"))
}

pub(crate) fn run(args: ArtifactsArgs) -> Result<()> {
    match args.command {
        ArtifactsCommands::Plan { args, .. } => wasm_plan::run(args, wasm_plan::Action::Preview),
        ArtifactsCommands::Build {
            args,
            plan_json: true,
        } => wasm_plan::run(args, wasm_plan::Action::Build),
        ArtifactsCommands::Build {
            args,
            plan_json: false,
        } => build(args),
    }
}

#[cfg(feature = "cli-ohos")]
fn ensure_explicit_generated_hsp_outputs(
    args: &mut BuildArgs,
) -> Result<super::artifact_staging::HspOutputPaths> {
    let meta = cargo_package_metadata(&args.manifest_path)?;
    let generated_host_package =
        uniffi_bindgen_javascript::host_crates::composite_host_package_name(&meta.package_name);
    let host_root = resolve_cwd_path(&args.host_crates_dir())?;
    let dist = args
        .ohos_dist_dir
        .clone()
        .or_else(|| {
            args.artifact_dir
                .as_ref()
                .map(|root| root.join("ohos/dist"))
        })
        .unwrap_or_else(|| host_root.join("ohos/dist"));
    let logical_artifact_root = dist.parent().unwrap_or(dist.as_path()).to_path_buf();
    let requested_runtime = args.ohos_runtime_hsp_out.clone();
    let requested_interface = args.ohos_interface_har_out.clone();
    let requested_tgz = args.ohos_tgz_out.clone();
    let outputs =
        super::ohos::planned_generated_hsp_outputs(super::ohos::GeneratedHspOutputPreflight {
            dist_dir: &dist,
            generated_host_package_name: &generated_host_package,
            package_name: args.ohos_package_name.as_deref(),
            runtime_hsp_out: args.ohos_runtime_hsp_out.as_deref(),
            interface_har_out: args.ohos_interface_har_out.as_deref(),
            tgz_out: args.ohos_tgz_out.as_deref(),
        })?;
    // Keep the logical public spelling in BuildArgs so managed/public output paths
    // stay relative to a package reached through a symlinked ancestor (for
    // example macOS `/var` -> `/private/var`). The output plan returned from
    // this function remains fully canonicalized for alias checks and
    // publication.
    args.ohos_dist_dir = Some(dist);
    args.ohos_runtime_hsp_out = Some(requested_runtime.unwrap_or_else(|| {
        logical_artifact_root.join(
            outputs
                .runtime_hsp
                .file_name()
                .expect("planned HSP runtime output has a file name"),
        )
    }));
    args.ohos_interface_har_out = Some(requested_interface.unwrap_or_else(|| {
        logical_artifact_root.join(
            outputs
                .interface_har
                .file_name()
                .expect("planned HSP Interface HAR output has a file name"),
        )
    }));
    args.ohos_tgz_out = Some(requested_tgz.unwrap_or_else(|| {
        logical_artifact_root.join(
            outputs
                .tgz
                .file_name()
                .expect("planned HSP tgz output has a file name"),
        )
    }));
    Ok(outputs)
}

#[cfg(feature = "cli-ohos")]
fn invocation_output_specs(
    args: &BuildArgs,
    targets: &ExpandedTargets,
) -> Result<Vec<super::artifact_staging::InvocationOutputSpec>> {
    let mut outputs = Vec::new();
    let mut add = |label: &str, path: Utf8PathBuf, is_directory: bool| {
        outputs.push(super::artifact_staging::InvocationOutputSpec {
            label: label.to_string(),
            path,
            is_directory,
        });
    };
    let out_dir = resolve_cwd_path(&args.out_dir()?)?;
    add("generated source root", out_dir.clone(), true);
    let host_root = resolve_cwd_path(&args.host_crates_dir())?;
    let mut add_host = |kind: &str, build_script: bool| {
        let root = host_root.join(kind);
        add(
            &format!("{kind} host Cargo manifest"),
            root.join("Cargo.toml"),
            false,
        );
        add(
            &format!("{kind} host Cargo lock"),
            root.join("Cargo.lock"),
            false,
        );
        if build_script {
            add(
                &format!("{kind} host build script"),
                root.join("build.rs"),
                false,
            );
        }
        add(&format!("{kind} host source"), root.join("src"), true);
    };
    if targets.wasm || targets.mini_program {
        add_host("wasm", false);
    }
    if targets.node || targets.electron {
        add_host("napi", true);
    }
    #[cfg(feature = "cli-ohos")]
    if targets.harmony {
        add_host("ohos", true);
    }
    let package_root = resolve_cwd_path(&args.package_root())?;
    let mut add_native = |name: &str| {
        add(
            &format!("{name} native engine adapter"),
            package_root.join(format!("native/{name}.rs")),
            false,
        );
    };
    if targets.wasm || targets.mini_program {
        add_native("wasm");
    }
    if targets.node || targets.electron {
        add_native("node");
    }
    #[cfg(feature = "cli-ohos")]
    if targets.harmony {
        add_native("ohos");
    }

    let covered_by_out = |path: &Utf8Path| -> Result<bool> {
        let path = canonicalize_invocation_output(path)?;
        Ok(path == out_dir || path.starts_with(&out_dir))
    };
    if targets.wasm {
        let path = args.wasm_bindgen_out_dir()?;
        if !covered_by_out(&path)? {
            add("wasm-bindgen package", path, true);
        }
    }
    if targets.mini_program {
        let path = args.mini_program_out_dir()?;
        if !covered_by_out(&path)? {
            add("Mini Program artifact", path, true);
        }
    }
    if let Some(artifact_root) = &args.artifact_dir {
        if targets.node {
            let path = artifact_root.join("node");
            if !covered_by_out(&path)? {
                add("Node addon artifact", path, true);
            }
        }
        if targets.electron {
            let path = artifact_root.join("electron");
            if !covered_by_out(&path)? {
                add("Electron addon artifact", path, true);
            }
        }
    }

    if targets.apple {
        add(
            "Apple XCFramework",
            args.apple_xcframework_out
                .clone()
                .context("--target apple requires --apple-xcframework-out")?,
            true,
        );
        if let Some(path) = &args.apple_swift_out {
            if !covered_by_out(path)? {
                add("Apple Swift output", path.clone(), true);
            }
        }
    }
    if targets.android {
        add(
            "Android jniLibs",
            args.android_jni_libs_out
                .clone()
                .context("--target android requires --android-jni-libs-out")?,
            true,
        );
        if let Some(path) = &args.android_kotlin_out {
            if !covered_by_out(path)? {
                add("Android Kotlin output", path.clone(), true);
            }
        }
        if let Some(path) = &args.android_aar_out {
            add("Android AAR", path.clone(), false);
        }
    }
    Ok(outputs)
}

#[cfg(feature = "cli-ohos")]
fn mirror_build_args(
    public: &BuildArgs,
    mirror: &InvocationMirror,
    targets: &ExpandedTargets,
) -> Result<BuildArgs> {
    let mut private = public.clone();
    let public_host = resolve_cwd_path(&public.host_crates_dir())?;
    private.logical_host_crates_dir = Some(public_host.clone());
    private.package_root = Some(mirror.root.clone());
    private.out_dir = Some(mirror.map(&public.out_dir()?)?);
    private.host_crates_dir = Some(mirror.map(&public_host)?);
    private.artifact_dir = public
        .artifact_dir
        .as_deref()
        .map(|path| mirror.map(path))
        .transpose()?;
    private.wasm_bindgen_out_dir = public
        .wasm_bindgen_out_dir
        .as_deref()
        .map(|path| mirror.map(path))
        .transpose()?;
    private.napi_target_dir =
        (targets.node || targets.electron).then(|| mirror.build_root.join("napi"));
    let consumes_wasm = targets.wasm || targets.mini_program;
    private.wasm_core_target_dir = consumes_wasm.then(|| mirror.build_root.join("wasm/core"));
    private.wasm_target_dir = consumes_wasm.then(|| mirror.build_root.join("wasm/host"));
    #[cfg(feature = "cli-ohos")]
    {
        private.ohos_target_dir = targets.harmony.then(|| mirror.build_root.join("ohos"));
    }
    private.apple_xcframework_out = public
        .apple_xcframework_out
        .as_deref()
        .map(|path| mirror.map(path))
        .transpose()?;
    private.apple_swift_out = public
        .apple_swift_out
        .as_deref()
        .map(|path| mirror.map(path))
        .transpose()?;
    private.android_jni_libs_out = public
        .android_jni_libs_out
        .as_deref()
        .map(|path| mirror.map(path))
        .transpose()?;
    private.android_kotlin_out = public
        .android_kotlin_out
        .as_deref()
        .map(|path| mirror.map(path))
        .transpose()?;
    private.android_aar_out = public
        .android_aar_out
        .as_deref()
        .map(|path| mirror.map(path))
        .transpose()?;
    private.package_dir = public
        .package_dir
        .as_deref()
        .map(|path| mirror.map(path))
        .transpose()?;
    #[cfg(feature = "cli-ohos")]
    {
        // HSP destinations intentionally remain the public immutable plan. The
        // OHOS builder returns deferred staged outputs and does not mutate them.
        private.ohos_dist_dir = public.ohos_dist_dir.clone();
        private.ohos_runtime_hsp_out = public.ohos_runtime_hsp_out.clone();
        private.ohos_interface_har_out = public.ohos_interface_har_out.clone();
        private.ohos_tgz_out = public.ohos_tgz_out.clone();
    }
    private.managed_layout = false;
    Ok(private)
}

#[cfg(feature = "cli-ohos")]
fn private_output_sources(
    public: &BuildArgs,
    private: &BuildArgs,
    destinations: &[super::artifact_staging::InvocationOutputSpec],
) -> Result<Vec<Utf8PathBuf>> {
    let mut roots = Vec::<(Utf8PathBuf, Utf8PathBuf)>::new();
    let mut add = |public: Option<Utf8PathBuf>, private: Option<Utf8PathBuf>| -> Result<()> {
        if let (Some(public), Some(private)) = (public, private) {
            roots.push((canonicalize_invocation_output(&public)?, private));
        }
        Ok(())
    };
    let public_out = public.out_dir()?;
    let private_out = private.out_dir()?;
    let public_package_root = public.package_root();
    let private_package_root = private.package_root();
    if public_package_root == public_out {
        // Direct invocations use the source directory as their package root;
        // the mirrored invocation has a larger root containing native files.
        add(Some(public_package_root), Some(private_package_root))?;
    } else {
        add(Some(public_out), Some(private_out.clone()))?;
        if private_package_root != private_out {
            add(Some(public_package_root), Some(private_package_root))?;
        }
    }
    add(
        Some(resolve_cwd_path(&public.host_crates_dir())?),
        Some(resolve_cwd_path(&private.host_crates_dir())?),
    )?;
    add(public.artifact_dir.clone(), private.artifact_dir.clone())?;
    add(
        public.wasm_bindgen_out_dir.clone(),
        private.wasm_bindgen_out_dir.clone(),
    )?;
    add(
        public.apple_xcframework_out.clone(),
        private.apple_xcframework_out.clone(),
    )?;
    add(
        public.apple_swift_out.clone(),
        private.apple_swift_out.clone(),
    )?;
    add(
        public.android_jni_libs_out.clone(),
        private.android_jni_libs_out.clone(),
    )?;
    add(
        public.android_kotlin_out.clone(),
        private.android_kotlin_out.clone(),
    )?;
    add(
        public.android_aar_out.clone(),
        private.android_aar_out.clone(),
    )?;
    add(public.package_dir.clone(), private.package_dir.clone())?;
    roots.sort_by(|(left, _), (right, _)| {
        right
            .components()
            .count()
            .cmp(&left.components().count())
            .then_with(|| right.cmp(left))
    });

    let mut sources = Vec::with_capacity(destinations.len());
    for destination in destinations {
        let destination_path = canonicalize_invocation_output(&destination.path)?;
        let (public_root, private_root) = roots
            .iter()
            .find(|(public_root, _)| destination_path.starts_with(public_root))
            .with_context(|| {
                format!(
                    "complete artifact destination has no private-root mapping: {} ({})",
                    destination.path, destination.label
                )
            })?;
        sources.push(private_root.join(destination_path.strip_prefix(public_root)?));
    }
    for (index, left) in sources.iter().enumerate() {
        let left_compare = if cfg!(any(target_os = "macos", target_os = "windows")) {
            Utf8PathBuf::from(left.as_str().to_lowercase())
        } else {
            left.clone()
        };
        for right in sources.iter().skip(index + 1) {
            let right_compare = if cfg!(any(target_os = "macos", target_os = "windows")) {
                Utf8PathBuf::from(right.as_str().to_lowercase())
            } else {
                right.clone()
            };
            if left_compare == right_compare
                || left_compare.starts_with(&right_compare)
                || right_compare.starts_with(&left_compare)
            {
                bail!("private artifact source mapping aliases or overlaps: {left} vs {right}");
            }
        }
    }
    Ok(sources)
}

#[cfg(feature = "cli-ohos")]
fn build_multi_target_hsp(mut public_args: BuildArgs, targets: ExpandedTargets) -> Result<()> {
    super::ohos::preflight_hsp_arches(&public_args.ohos_arch)
        .context("validating Harmony HSP architectures before publication planning")?;
    ensure_explicit_generated_hsp_outputs(&mut public_args)?;
    let specs = invocation_output_specs(&public_args, &targets)?;
    let mirror = InvocationMirror::new()?;
    (|| -> Result<()> {
        let private_args = mirror_build_args(&public_args, &mirror, &targets)?;
        let package = prepare_javascript_package(&private_args, &targets)
            .context("preparing one JavaScript package for the HSP invocation")?;
        let prepared_hsp = build_ohos_deferred_prepared(private_args.to_ohos_args()?, &package)
            .context("building deferred Harmony HSP participant")?;

        if targets.apple {
            build_apple(&private_args).context("building private Apple artifact target")?;
        }
        if targets.android {
            build_android(&private_args).context("building private Android artifact target")?;
        }
        if targets.wasm || targets.mini_program {
            build_wasm_prepared(private_args.to_wasm_args()?, &package, false)
                .context("building private wasm artifact target")?;
        }
        if targets.mini_program {
            let meta = cargo_package_metadata(&private_args.manifest_path)?;
            let wasm_stem = uniffi_bindgen_javascript::host_crates::composite_host_lib_target(
                &meta.package_name,
            );
            emit_mini_program_wasm_runtime(
                &private_args.out_dir()?,
                &private_args.wasm_bindgen_out_dir()?,
                &private_args.mini_program_out_dir()?,
                &wasm_stem,
            )
            .context("emitting private Mini Program wasm runtime")?;
        }
        let mut napi_flavors = Vec::new();
        if targets.node {
            napi_flavors.push(NapiBuildFlavorArg::Napi);
        }
        if targets.electron {
            napi_flavors.push(NapiBuildFlavorArg::Electron);
        }
        if !napi_flavors.is_empty() {
            build_napi_prepared(private_args.to_napi_args(napi_flavors)?, &package)
                .context("building private N-API artifact target")?;
        }
        let generic_sources = private_output_sources(&public_args, &private_args, &specs)?;
        let generic_outputs = generic_sources
            .iter()
            .zip(&specs)
            .map(|(source, destination)| {
                (
                    source.as_path(),
                    destination.path.as_path(),
                    destination.is_directory,
                )
            })
            .collect::<Vec<_>>();
        publish_simple_output_set(generic_outputs)
            .context("publishing ordinary staged artifact outputs")?;
        prepared_hsp
            .commit()
            .context("publishing ordinary staged Harmony HSP outputs")
    })()
}

/// Prepare the complete JavaScript package once for a coordinated artifact
/// invocation.  The target builders below only consume the files produced by
/// this call; they must not run the generator again.
fn prepare_javascript_package(
    args: &BuildArgs,
    targets: &ExpandedTargets,
) -> Result<GeneratedPackage> {
    let mut flavors = Vec::new();
    if targets.wasm || targets.mini_program {
        flavors.push(FlavorTarget::Wasm);
    }
    if targets.node {
        flavors.push(FlavorTarget::Napi);
    }
    if targets.electron {
        flavors.push(FlavorTarget::Electron);
    }
    #[cfg(feature = "cli-ohos")]
    if targets.harmony {
        flavors.push(FlavorTarget::Harmony);
    }
    if flavors.is_empty() {
        bail!("JavaScript package preparation requires at least one target flavor");
    }

    let manifest_path = args.manifest_path.clone();
    let generation_source =
        if let Some(source) = args.source.as_ref().or(args.library_path.as_ref()) {
            source.clone()
        } else {
            build_core_library(
                &manifest_path,
                &args.cargo_bin,
                &args.cargo_features,
                args.release,
                args.wasm_core_target_dir.as_ref(),
            )?
        };

    let package = generate_js(
        &manifest_path,
        &args.cargo_features,
        generation_source,
        args.out_dir()?,
        args.package_root(),
        args.config.clone(),
        args.crate_name.clone(),
        args.metadata_no_deps,
        args.no_format,
        HostCrateOptions {
            manifest_path: manifest_path.clone(),
            host_crates_dir: args.host_crates_dir(),
            logical_host_crates_dir: args.logical_host_crates_dir.clone(),
        },
        flavors,
        args.artifact_dir.clone(),
    )?;
    install_javascript_support(args)?;
    Ok(package)
}

#[derive(Debug, PartialEq)]
struct SupportSourceEntry {
    relative: Utf8PathBuf,
    bytes: Option<Vec<u8>>,
}

/// Copy consumer-owned custom-type helpers into the invocation's source root.
/// The complete source tree is validated before replacing the staged copy, so
/// a malformed file cannot leave a half-updated managed package.  Managed
/// publication still performs the final whole-directory swap.
fn install_javascript_support(args: &BuildArgs) -> Result<()> {
    let Some(configured_source) = args.javascript_support_dir.as_deref() else {
        return Ok(());
    };
    let source = resolve_cwd_path(configured_source)?
        .canonicalize_utf8()
        .with_context(|| {
            format!("canonicalizing JavaScript support directory {configured_source}")
        })?;
    let source_metadata = std::fs::symlink_metadata(&source)
        .with_context(|| format!("reading JavaScript support directory {source}"))?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_dir() {
        bail!("JavaScript support source must be a real directory: {source}");
    }

    let destination = args.out_dir()?.join("support");
    let destination_resolved = canonicalize_invocation_output(&destination)?;
    if source == destination_resolved
        || source.starts_with(&destination_resolved)
        || destination_resolved.starts_with(&source)
    {
        bail!(
            "JavaScript support source and generated destination must not overlap: {source} vs {destination_resolved}"
        );
    }

    let mut entries = Vec::new();
    collect_javascript_support(&source, &source, &mut entries)?;
    entries.sort_by(|left, right| left.relative.cmp(&right.relative));

    match std::fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            bail!(
                "generated JavaScript support destination must be a real directory: {destination}"
            )
        }
        Ok(_) => std::fs::remove_dir_all(&destination)
            .with_context(|| format!("replacing generated JavaScript support {destination}"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading generated JavaScript support {destination}"))
        }
    }
    std::fs::create_dir_all(&destination)
        .with_context(|| format!("creating generated JavaScript support {destination}"))?;
    for entry in entries {
        let output = destination.join(&entry.relative);
        if let Some(bytes) = entry.bytes {
            let parent = output
                .parent()
                .with_context(|| format!("JavaScript support file has no parent: {output}"))?;
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating JavaScript support parent {parent}"))?;
            std::fs::write(&output, bytes)
                .with_context(|| format!("writing generated JavaScript support file {output}"))?;
        } else {
            std::fs::create_dir_all(&output).with_context(|| {
                format!("creating generated JavaScript support directory {output}")
            })?;
        }
    }
    Ok(())
}

fn collect_javascript_support(
    root: &Utf8Path,
    directory: &Utf8Path,
    entries: &mut Vec<SupportSourceEntry>,
) -> Result<()> {
    let mut children = std::fs::read_dir(directory)
        .with_context(|| format!("reading JavaScript support directory {directory}"))?
        .collect::<std::io::Result<Vec<_>>>()?;
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        let path = Utf8PathBuf::from_path_buf(child.path()).map_err(|path| {
            anyhow::anyhow!("JavaScript support path is not UTF-8: {}", path.display())
        })?;
        let relative = path
            .strip_prefix(root)
            .with_context(|| format!("JavaScript support path escaped its root: {path}"))?
            .to_path_buf();
        let metadata = std::fs::symlink_metadata(&path)
            .with_context(|| format!("reading JavaScript support entry {path}"))?;
        if metadata.file_type().is_symlink() {
            bail!("JavaScript support does not accept symlinks: {path}");
        }
        if metadata.is_dir() {
            entries.push(SupportSourceEntry {
                relative,
                bytes: None,
            });
            collect_javascript_support(root, &path, entries)?;
        } else if metadata.is_file() {
            let bytes = std::fs::read(&path)
                .with_context(|| format!("reading JavaScript support source {path}"))?;
            std::str::from_utf8(&bytes)
                .with_context(|| format!("JavaScript support source is not UTF-8 text: {path}"))?;
            entries.push(SupportSourceEntry {
                relative,
                bytes: Some(bytes),
            });
        } else {
            bail!("JavaScript support contains a non-file entry: {path}");
        }
    }
    Ok(())
}

fn build_private_target_set(
    args: &BuildArgs,
    targets: &ExpandedTargets,
    package: Option<&GeneratedPackage>,
    wasm_locked: bool,
) -> Result<Option<ApplePackageNames>> {
    #[cfg(feature = "cli-ohos")]
    let hsp_first = targets.harmony && args.ohos_package_kind == super::ohos::PackageKind::Hsp;
    #[cfg(feature = "cli-ohos")]
    if hsp_first {
        let package =
            package.context("Harmony artifact invocation has no prepared JavaScript package")?;
        build_ohos_deferred_prepared(args.to_ohos_args()?, package)
            .context("building private managed Harmony HSP outputs")?
            .commit_private()
            .context("publishing private managed Harmony HSP outputs")?;
    }
    let apple_package = if targets.apple {
        build_apple(args).context("building private managed Apple target")?
    } else {
        None
    };
    if targets.android {
        build_android(args).context("building private managed Android target")?;
    }
    if targets.wasm || targets.mini_program {
        let package =
            package.context("wasm artifact invocation has no prepared JavaScript package")?;
        build_wasm_prepared(args.to_wasm_args()?, package, wasm_locked)
            .context("building private managed wasm target")?;
    }
    if targets.mini_program {
        let meta = cargo_package_metadata(&args.manifest_path)?;
        let wasm_stem =
            uniffi_bindgen_javascript::host_crates::composite_host_lib_target(&meta.package_name);
        emit_mini_program_wasm_runtime(
            &args.out_dir()?,
            &args.wasm_bindgen_out_dir()?,
            &args.mini_program_out_dir()?,
            &wasm_stem,
        )?;
    }
    let mut flavors = Vec::new();
    if targets.node {
        flavors.push(NapiBuildFlavorArg::Napi);
    }
    if targets.electron {
        flavors.push(NapiBuildFlavorArg::Electron);
    }
    if !flavors.is_empty() {
        let package =
            package.context("N-API artifact invocation has no prepared JavaScript package")?;
        build_napi_prepared(args.to_napi_args(flavors)?, package)
            .context("building private managed N-API target")?;
    }
    #[cfg(feature = "cli-ohos")]
    if targets.harmony && !hsp_first {
        let package =
            package.context("Harmony artifact invocation has no prepared JavaScript package")?;
        build_ohos_prepared(args.to_ohos_args()?, package)
            .context("building private managed Harmony target")?;
    }
    Ok(apple_package)
}

fn build_managed_package(
    public_args: BuildArgs,
    targets: ExpandedTargets,
    layout: ManagedLayout,
    plan_action: Option<wasm_plan::Action>,
) -> Result<()> {
    let stage = ManagedPackageStage::begin(&layout.package_dir)?;
    let private_layout = layout.rebased(stage.root())?;
    let private_args = managed_private_args(&stage, &layout, &public_args, &targets)?;
    let package = if targets.requires_javascript_package() {
        Some(
            prepare_javascript_package(&private_args, &targets)
                .context("preparing one managed JavaScript package")?,
        )
    } else {
        None
    };
    let plan = if let Some(action) = plan_action {
        let package = package
            .as_ref()
            .context("Wasm planning requires a generated package")?;
        let plan = wasm_plan::Plan::prepare(&private_args, &layout, package, action)?;
        plan.emit()?;
        if action == wasm_plan::Action::Preview {
            return Ok(());
        }
        plan.await_build(&private_args, package)?;
        Some((plan, package))
    } else {
        None
    };
    let apple_package =
        build_private_target_set(&private_args, &targets, package.as_ref(), plan.is_some())?;
    if let Some((plan, package)) = plan {
        plan.verify(&private_args, package)?;
    }
    private_layout
        .emit_supporting_files(&targets, &private_args, apple_package.as_ref())
        .context("emitting managed package entrypoints and support files")?;
    let build_root = stage.root().join("target");
    match std::fs::symlink_metadata(&build_root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            bail!("managed build scratch must be a real directory: {build_root}")
        }
        Ok(_) => std::fs::remove_dir_all(&build_root)
            .with_context(|| format!("cleaning managed build scratch {build_root}"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading managed build scratch {build_root}"))
        }
    }
    stage.publish()
}

fn build(mut args: BuildArgs) -> Result<()> {
    let targets = expand_targets(&args.target)?;
    if targets.mini_program && args.wasm_bindgen_target != WasmBindgenTargetArg::Web {
        bail!("--target mini-program requires --wasm-bindgen-target web");
    }
    let managed_layout = ManagedLayout::apply(&mut args, &targets)?;
    validate_package_root_paths(&args)?;
    // Reject deterministic Android toolchain errors before creating the
    // sibling managed staging directory. Managed output containment is
    // validated by `ManagedLayout::apply` before this toolchain probe.
    // `build_android` repeats the checks at the point of use.
    if args.managed_layout && targets.android {
        preflight_android_toolchain(&args)
            .context("preflighting Android toolchain before target generation")?;
    }
    #[cfg(feature = "cli-ohos")]
    if targets.harmony {
        super::ohos::preflight_hsp_frontend(super::ohos::HspFrontendPreflight {
            package_kind: args.ohos_package_kind,
            integrated_hsp: args.ohos_integrated_hsp,
            hsp_bundle_name: args.ohos_hsp_bundle_name.as_deref(),
            has_har_output: args.ohos_har_out.is_some(),
            has_hsp_output: args.ohos_runtime_hsp_out.is_some()
                || args.ohos_interface_har_out.is_some()
                || args.ohos_tgz_out.is_some(),
            no_har: args.ohos_no_har,
            skip_libs: args.ohos_skip_libs,
            compatible_sdk_version: args.ohos_compatible_sdk_version.as_deref(),
            target_sdk_version: args.ohos_target_sdk_version.as_deref(),
            compatible_sdk_type: args.ohos_compatible_sdk_type.as_deref(),
            bisheng: args.ohos_bisheng,
            hvigorw: args.ohos_hvigorw.as_deref(),
            ohpm: args.ohos_ohpm.as_deref(),
            deveco_sdk_home: args.ohos_deveco_sdk_home.as_deref(),
        })
        .context("preflighting Harmony HSP before target generation")?;
    }
    if let Some(layout) = managed_layout {
        return build_managed_package(args, targets, layout, None);
    }
    #[cfg(feature = "cli-ohos")]
    if targets.harmony && args.ohos_package_kind == super::ohos::PackageKind::Hsp {
        return build_multi_target_hsp(args, targets);
    }
    (|| -> Result<()> {
        let javascript_package = if targets.requires_javascript_package() {
            Some(
                prepare_javascript_package(&args, &targets)
                    .context("preparing one JavaScript package for the artifact invocation")?,
            )
        } else {
            None
        };
        if targets.apple {
            build_apple(&args).context("building Apple artifact target")?;
        }
        if targets.android {
            build_android(&args).context("building Android artifact target")?;
        }
        if targets.wasm || targets.mini_program {
            build_wasm_prepared(
                args.to_wasm_args()?,
                javascript_package
                    .as_ref()
                    .context("wasm artifact invocation has no prepared JavaScript package")?,
                false,
            )
            .context("building wasm artifact target")?;
        }
        if targets.mini_program {
            let meta = cargo_package_metadata(&args.manifest_path)?;
            let wasm_stem = uniffi_bindgen_javascript::host_crates::composite_host_lib_target(
                &meta.package_name,
            );
            emit_mini_program_wasm_runtime(
                &args.out_dir()?,
                &args.wasm_bindgen_out_dir()?,
                &args.mini_program_out_dir()?,
                &wasm_stem,
            )
            .context("emitting Mini Program wasm runtime")?;
        }
        let mut napi_flavors = Vec::new();
        if targets.node {
            napi_flavors.push(NapiBuildFlavorArg::Napi);
        }
        if targets.electron {
            napi_flavors.push(NapiBuildFlavorArg::Electron);
        }
        if !napi_flavors.is_empty() {
            build_napi_prepared(
                args.to_napi_args(napi_flavors)?,
                javascript_package
                    .as_ref()
                    .context("N-API artifact invocation has no prepared JavaScript package")?,
            )
            .context("building N-API artifact target")?;
        }
        #[cfg(feature = "cli-ohos")]
        if targets.harmony {
            build_ohos_prepared(
                args.to_ohos_args()?,
                javascript_package
                    .as_ref()
                    .context("Harmony artifact invocation has no prepared JavaScript package")?,
            )
            .context("building Harmony/OpenHarmony artifact target")?;
        }

        Ok(())
    })()
}

fn validate_package_root_paths(args: &BuildArgs) -> Result<()> {
    let root = canonicalize_invocation_output(&args.package_root())?;
    let mut outputs = vec![
        ("host crates", Some(args.host_crates_dir())),
        ("artifact", args.artifact_dir.clone()),
        ("wasm-bindgen", args.wasm_bindgen_out_dir.clone()),
        ("Apple XCFramework", args.apple_xcframework_out.clone()),
        ("Apple Swift", args.apple_swift_out.clone()),
        ("Android JNI", args.android_jni_libs_out.clone()),
        ("Android Kotlin", args.android_kotlin_out.clone()),
        ("Android AAR", args.android_aar_out.clone()),
    ];
    #[cfg(feature = "cli-ohos")]
    outputs.extend([
        ("OHOS dist", args.ohos_dist_dir.clone()),
        ("OHOS HAR", args.ohos_har_out.clone()),
        ("OHOS runtime HSP", args.ohos_runtime_hsp_out.clone()),
        ("OHOS interface HAR", args.ohos_interface_har_out.clone()),
        ("OHOS tgz", args.ohos_tgz_out.clone()),
    ]);
    for (label, path) in outputs
        .drain(..)
        .filter_map(|(label, path)| path.map(|p| (label, p)))
    {
        let path = canonicalize_invocation_output(&path)?;
        if path == root || !path.starts_with(&root) {
            bail!("{label} output {path} must remain below package root {root}");
        }
    }
    Ok(())
}

fn build_android(args: &BuildArgs) -> Result<()> {
    let jni_libs_out = args
        .android_jni_libs_out
        .clone()
        .ok_or_else(|| anyhow::anyhow!("--target android requires --android-jni-libs-out <dir>"))?;
    let ndk_home = resolve_android_ndk_home(args)?;
    let prebuilt = android_llvm_prebuilt_dir(&ndk_home)?;
    let abis = android_abis(args)?;
    let meta = cargo_package_metadata(&args.manifest_path)?;
    let profile = if args.release { "release" } else { "debug" };

    let mut host_build = Command::new(&args.cargo_bin);
    host_build
        .arg("build")
        .arg("--manifest-path")
        .arg(args.manifest_path.as_str());
    if args.release {
        host_build.arg("--release");
    }
    add_cargo_feature_args(&mut host_build, args);
    run_command(&args.cargo_bin, &mut host_build, "cargo")?;

    for abi in &abis {
        let mut rustup = Command::new("rustup");
        rustup.arg("target").arg("add").arg(abi.rust_target);
        run_command("rustup", &mut rustup, "rustup")?;

        let clang = android_clang_path(&prebuilt, abi, args.android_api);
        if !clang.exists() {
            bail!(
                "Android NDK clang not found at {}. Check --android-ndk-home/ANDROID_NDK_HOME and --android-api",
                clang
            );
        }

        let mut cargo = Command::new(&args.cargo_bin);
        cargo
            .arg("build")
            .arg("--manifest-path")
            .arg(args.manifest_path.as_str())
            .arg("--target")
            .arg(abi.rust_target)
            .env(android_linker_env(abi.rust_target), clang.as_str());
        if args.release {
            cargo.arg("--release");
        }
        add_cargo_feature_args(&mut cargo, args);
        run_command(&args.cargo_bin, &mut cargo, "cargo")?;

        let lib = android_sharedlib_path(&meta, abi.rust_target, profile);
        if !lib.exists() {
            bail!("Android shared library not found at {}", lib);
        }
        let out_dir = jni_libs_out.join(abi.abi);
        std::fs::create_dir_all(&out_dir)
            .with_context(|| format!("creating Android jniLibs dir {out_dir}"))?;
        let dest = out_dir.join(format!("lib{}.so", meta.lib_target_name));
        std::fs::copy(&lib, &dest)
            .with_context(|| format!("copying Android shared library {lib} to {dest}"))?;
    }

    let generation_source = if let Some(source) = &args.source {
        source.clone()
    } else {
        args.library_path
            .clone()
            .unwrap_or_else(|| host_cdylib_path(&meta, args.release))
    };
    if !generation_source.exists() {
        bail!(
            "Kotlin generation source not found at {}. Pass --library-path or --source to override",
            generation_source
        );
    }

    let out_dir = args.out_dir()?;
    let kotlin_bindings_dir = out_dir.join("kotlin");
    std::fs::create_dir_all(&kotlin_bindings_dir)
        .with_context(|| format!("creating Kotlin output dir {kotlin_bindings_dir}"))?;
    let primary_crate = args.crate_name.as_deref().unwrap_or(&meta.lib_target_name);
    let packages = generate_android_bindings(
        args,
        primary_crate,
        generation_source,
        kotlin_bindings_dir.clone(),
    )?;

    if let Some(kotlin_out) = &args.android_kotlin_out {
        copy_dir_contents(&kotlin_bindings_dir, kotlin_out)?;
    }

    if let Some(aar_out) = &args.android_aar_out {
        create_android_aar(
            aar_out,
            &out_dir.join("android/aar-root"),
            &jni_libs_out,
            &kotlin_bindings_dir,
            primary_crate,
            &packages,
        )?;
    }

    Ok(())
}

fn preflight_android_toolchain(args: &BuildArgs) -> Result<()> {
    let ndk_home = resolve_android_ndk_home(args)?;
    let prebuilt = android_llvm_prebuilt_dir(&ndk_home)?;
    for abi in android_abis(args)? {
        let clang = android_clang_path(&prebuilt, &abi, args.android_api);
        if !clang.exists() {
            bail!(
                "Android NDK clang not found at {}. Check --android-ndk-home/ANDROID_NDK_HOME and --android-api",
                clang
            );
        }
    }
    Ok(())
}

fn native_binding_options(
    args: &BuildArgs,
    language: TargetLanguage,
    source: Utf8PathBuf,
    out_dir: Utf8PathBuf,
) -> (GenerateOptions, BindgenPaths) {
    (
        GenerateOptions {
            languages: vec![language],
            out_dir,
            source,
            config_override: args.config.clone(),
            crate_filter: args.crate_name.clone(),
            metadata_no_deps: args.metadata_no_deps,
            format: !args.no_format,
            features: args.cargo_features.clone(),
            ..GenerateOptions::default()
        },
        BindgenPaths::default().with_cargo_manifest_path(Some(args.manifest_path.clone())),
    )
}

fn generate_android_bindings(
    args: &BuildArgs,
    primary_crate: &str,
    source: Utf8PathBuf,
    out_dir: Utf8PathBuf,
) -> Result<BTreeMap<String, String>> {
    let (options, paths) = native_binding_options(args, TargetLanguage::Kotlin, source, out_dir);
    let package = args
        .android_package_name
        .as_deref()
        .map(|name| (primary_crate, name));
    generate_kotlin_bindings(options, paths, package)
}

fn generate_apple_bindings(
    args: &BuildArgs,
    source: Utf8PathBuf,
    out_dir: Utf8PathBuf,
) -> Result<()> {
    let (options, paths) = native_binding_options(args, TargetLanguage::Swift, source, out_dir);
    generate_with_bindgen_paths(options, paths)
}

#[derive(Debug)]
struct ApplePackageNames {
    product: String,
    binary_target: String,
}

fn build_apple(args: &BuildArgs) -> Result<Option<ApplePackageNames>> {
    if args.apple_staticlib {
        let mut cargo = cargo_build_command(
            &args.cargo_bin,
            &args.manifest_path,
            &[],
            args.release,
            None,
        );
        cargo
            .arg("--target")
            .arg(format!("{}-apple-darwin", std::env::consts::ARCH));
        add_cargo_feature_args(&mut cargo, args);
        let archive = build_library(&mut cargo, &args.manifest_path, "a")?;
        let output = args
            .artifact_dir
            .as_ref()
            .context("missing managed artifact root")?
            .join("apple");
        let name = archive.file_name().context("missing archive name")?;
        std::fs::create_dir_all(&output)?;
        let staged = output.join(name);
        std::fs::copy(&archive, &staged)?;
        // Extract metadata from the actual archive that the consumer links.
        generate_apple_bindings(args, staged, output)?;
        return Ok(None);
    }
    let xcframework_out = args
        .apple_xcframework_out
        .clone()
        .ok_or_else(|| anyhow::anyhow!("--target apple requires --apple-xcframework-out <path>"))?;
    let targets = apple_targets(args);
    for target in &targets {
        apple_slice_name(target)?;
    }
    let meta = cargo_package_metadata(&args.manifest_path)?;
    let profile = if args.release { "release" } else { "debug" };

    let mut host_build = Command::new(&args.cargo_bin);
    host_build
        .arg("build")
        .arg("--manifest-path")
        .arg(args.manifest_path.as_str());
    if args.release {
        host_build.arg("--release");
    }
    add_cargo_feature_args(&mut host_build, args);
    run_command(&args.cargo_bin, &mut host_build, "cargo")?;

    for target in &targets {
        let mut rustup = Command::new("rustup");
        rustup.arg("target").arg("add").arg(target);
        run_command("rustup", &mut rustup, "rustup")?;

        let mut cargo = Command::new(&args.cargo_bin);
        cargo
            .arg("build")
            .arg("--manifest-path")
            .arg(args.manifest_path.as_str())
            .arg("--target")
            .arg(target);
        add_apple_deployment_env(&mut cargo, target);
        if args.release {
            cargo.arg("--release");
        }
        add_cargo_feature_args(&mut cargo, args);
        run_command(&args.cargo_bin, &mut cargo, "cargo")?;
    }

    let generation_source = if let Some(source) = &args.source {
        source.clone()
    } else {
        args.library_path
            .clone()
            .unwrap_or_else(|| host_cdylib_path(&meta, args.release))
    };
    if !generation_source.exists() {
        bail!(
            "Swift generation source not found at {}. Pass --library-path or --source to override",
            generation_source
        );
    }

    let out_dir = args.out_dir()?;
    let swift_bindings_dir = out_dir.join("swift");
    let (options, paths) = native_binding_options(
        args,
        TargetLanguage::Swift,
        generation_source,
        swift_bindings_dir.clone(),
    );
    let bindings = generate_swift_framework_bindings(options, paths, &meta.lib_target_name)?;

    let headers_dir = out_dir.join("apple/headers");
    stage_swift_headers(&swift_bindings_dir, &headers_dir, &bindings)?;

    if let Some(swift_out) = &args.apple_swift_out {
        copy_swift_sources(&swift_bindings_dir, swift_out)?;
    }

    if let Some(parent) = xcframework_out.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating XCFramework parent dir {parent}"))?;
    }
    let framework_build_root = xcframework_out
        .parent()
        .unwrap_or_else(|| Utf8Path::new("."))
        .join(".framework-build");
    if super::artifact_staging::path_entry_exists(&framework_build_root)? {
        bail!(
            "fresh Apple framework build path unexpectedly exists without its creation-time witness: {framework_build_root}"
        );
    }
    std::fs::create_dir_all(&framework_build_root)
        .with_context(|| format!("creating framework build dir {framework_build_root}"))?;
    if super::artifact_staging::path_entry_exists(&xcframework_out)? {
        bail!("Apple XCFramework output was not cleared by its staging step: {xcframework_out}");
    }

    let metallibs_required = targets
        .iter()
        .map(|target| apple_metallib_path(&meta, target, profile).exists())
        .any(|exists| exists);
    let frameworks: Vec<_> = targets
        .iter()
        .map(|target| {
            stage_apple_framework_slice(
                &meta,
                target,
                profile,
                &headers_dir,
                &framework_build_root,
                &bindings,
                metallibs_required,
            )
        })
        .collect::<Result<_>>()?;
    let mut xcodebuild = Command::new("xcodebuild");
    xcodebuild.args(xcodebuild_create_xcframework_args(
        &frameworks,
        &xcframework_out,
    ));
    let build_result = run_command("xcodebuild", &mut xcodebuild, "xcodebuild");
    if let Err(error) = build_result {
        return Err(error).with_context(|| {
            format!(
                "Apple tool output is preserved after failure at invocation-private build path {framework_build_root}"
            )
        });
    }
    std::fs::remove_dir_all(&framework_build_root)
        .with_context(|| format!("cleaning Apple framework build {framework_build_root}"))?;

    if let Some(expected_name) = &args.apple_framework_name {
        let actual = xcframework_out
            .file_stem()
            .unwrap_or_default()
            .trim_end_matches(".xcframework");
        if actual != expected_name {
            eprintln!(
                "warning: --apple-framework-name `{expected_name}` does not match output name `{actual}`"
            );
        }
    }

    Ok(Some(ApplePackageNames {
        product: apple_package_product_name(&meta),
        binary_target: bindings.module_name,
    }))
}

fn stage_apple_framework_slice(
    meta: &CargoPackageMetadata,
    target: &str,
    profile: &str,
    headers_dir: &Utf8Path,
    framework_build_root: &Utf8Path,
    bindings: &SwiftFrameworkBindings,
    metallibs_required: bool,
) -> Result<Utf8PathBuf> {
    let framework_name = &bindings.module_name;
    let slice = apple_slice_name(target)?;
    let framework_dir = framework_build_root
        .join(slice)
        .join(format!("{framework_name}.framework"));
    if super::artifact_staging::path_entry_exists(&framework_dir)? {
        bail!(
            "fresh Apple framework slice path unexpectedly exists without its creation-time witness: {framework_dir}"
        );
    }

    let dylib_src = apple_cdylib_path(meta, target, profile);
    if !dylib_src.exists() {
        bail!("expected staged Apple dylib for {target} at {dylib_src}");
    }

    let metallib_src = apple_metallib_path(meta, target, profile);
    if metallibs_required && !metallib_src.exists() {
        bail!("expected staged mlx.metallib for {target} at {metallib_src}");
    }

    let (framework_bin, info_plist, metallib_dest) =
        create_apple_framework_layout(target, &framework_dir, framework_name)?;
    std::fs::copy(&dylib_src, &framework_bin)
        .with_context(|| format!("copying Apple dylib {dylib_src} into {framework_bin}"))?;
    rewrite_apple_framework_install_name(target, framework_name, &framework_bin)?;
    if metallib_src.exists() {
        let metallib_dest = metallib_dest.expect("metallib destination present");
        std::fs::copy(&metallib_src, &metallib_dest).with_context(|| {
            format!("copying Apple metallib {metallib_src} into framework slice {metallib_dest}")
        })?;
    }
    copy_apple_framework_headers(headers_dir, &framework_dir, bindings)?;
    write_apple_framework_info_plist(target, framework_name, &info_plist)?;

    Ok(framework_dir)
}

fn add_cargo_feature_args(command: &mut Command, args: &BuildArgs) {
    if !args.cargo_features.is_empty() {
        command.arg("--features").arg(args.cargo_features.join(","));
    }
}

fn expand_targets(targets: &[ArtifactTargetArg]) -> Result<ExpandedTargets> {
    if targets.is_empty() {
        bail!("at least one --target is required");
    }

    let mut expanded = ExpandedTargets::default();
    for target in targets {
        match target {
            ArtifactTargetArg::Wasm => expanded.wasm = true,
            ArtifactTargetArg::MiniProgram => expanded.mini_program = true,
            ArtifactTargetArg::Node => expanded.node = true,
            ArtifactTargetArg::Electron => expanded.electron = true,
            #[cfg(feature = "cli-ohos")]
            ArtifactTargetArg::Harmony => expanded.harmony = true,
            ArtifactTargetArg::Apple => expanded.apple = true,
            ArtifactTargetArg::Android => expanded.android = true,
            ArtifactTargetArg::AllJs => {
                expanded.wasm = true;
                expanded.mini_program = true;
                expanded.node = true;
                expanded.electron = true;
                #[cfg(feature = "cli-ohos")]
                {
                    expanded.harmony = true;
                }
            }
            ArtifactTargetArg::All => {
                expanded.wasm = true;
                expanded.mini_program = true;
                expanded.node = true;
                expanded.electron = true;
                #[cfg(feature = "cli-ohos")]
                {
                    expanded.harmony = true;
                }
                expanded.apple = true;
                expanded.android = true;
            }
        }
    }
    Ok(expanded)
}

impl BuildArgs {
    fn out_dir(&self) -> Result<Utf8PathBuf> {
        self.out_dir.clone().ok_or_else(|| {
            anyhow::anyhow!("--out-dir <dir> is required unless --managed-layout is used")
        })
    }

    fn host_crates_dir(&self) -> Utf8PathBuf {
        self.host_crates_dir.clone().unwrap_or_else(|| {
            self.out_dir()
                .expect("out_dir is validated")
                .join("native/hosts")
        })
    }

    fn package_root(&self) -> Utf8PathBuf {
        self.package_root
            .clone()
            .unwrap_or_else(|| self.out_dir().expect("out_dir is validated"))
    }

    fn wasm_bindgen_out_dir(&self) -> Result<Utf8PathBuf> {
        Ok(self
            .wasm_bindgen_out_dir
            .clone()
            .or_else(|| {
                self.artifact_dir
                    .as_ref()
                    .map(|dir| dir.join("browser/pkg"))
            })
            .unwrap_or_else(|| {
                self.out_dir()
                    .expect("out_dir is validated")
                    .join("browser/pkg")
            }))
    }

    fn mini_program_out_dir(&self) -> Result<Utf8PathBuf> {
        Ok(self
            .artifact_dir
            .as_ref()
            .map(|dir| dir.join("mini-program"))
            .unwrap_or_else(|| {
                self.out_dir()
                    .expect("out_dir is validated")
                    .join("mini-program")
            }))
    }

    fn to_wasm_args(&self) -> Result<BuildWasmArgs> {
        Ok(BuildWasmArgs {
            manifest_path: self.manifest_path.clone(),
            out_dir: self.out_dir()?,
            library_path: self.library_path.clone(),
            source: self.source.clone(),
            host_crates_dir: self.host_crates_dir(),
            package_root: self.package_root(),
            logical_host_crates_dir: self.logical_host_crates_dir.clone(),
            artifact_dir: self.artifact_dir.clone(),
            wasm_bindgen_out_dir: self.wasm_bindgen_out_dir.clone(),
            wasm_bindgen_target: self.wasm_bindgen_target,
            cargo_bin: self.cargo_bin.clone(),
            core_target_dir: self.wasm_core_target_dir.clone(),
            target_dir: self.wasm_target_dir.clone(),
            release: self.release,
            cargo_features: self.cargo_features.clone(),
            no_format: self.no_format,
            config: self.config.clone(),
            crate_name: self.crate_name.clone(),
            metadata_no_deps: self.metadata_no_deps,
        })
    }

    fn to_napi_args(&self, flavor: Vec<NapiBuildFlavorArg>) -> Result<BuildNapiArgs> {
        Ok(BuildNapiArgs {
            manifest_path: self.manifest_path.clone(),
            out_dir: self.out_dir()?,
            library_path: self.library_path.clone(),
            source: self.source.clone(),
            host_crates_dir: self.host_crates_dir(),
            package_root: self.package_root(),
            logical_host_crates_dir: self.logical_host_crates_dir.clone(),
            artifact_dir: self.artifact_dir.clone(),
            flavor,
            cargo_bin: self.cargo_bin.clone(),
            target_dir: self.napi_target_dir.clone(),
            release: self.release,
            cargo_features: self.cargo_features.clone(),
            no_format: self.no_format,
            config: self.config.clone(),
            crate_name: self.crate_name.clone(),
            metadata_no_deps: self.metadata_no_deps,
        })
    }

    #[cfg(feature = "cli-ohos")]
    fn to_ohos_args(&self) -> Result<BuildOhosArgs> {
        Ok(BuildOhosArgs {
            manifest_path: self.manifest_path.clone(),
            out_dir: self.out_dir()?,
            library_path: self.library_path.clone(),
            source: self.source.clone(),
            host_crates_dir: self.host_crates_dir(),
            package_root: self.package_root(),
            logical_host_crates_dir: self.logical_host_crates_dir.clone(),
            ohos_host_manifest_path: None,
            artifact_dir: self.artifact_dir.clone(),
            dist_dir: self.ohos_dist_dir.clone(),
            package_name: self.ohos_package_name.clone(),
            module_name: self.ohos_module_name.clone(),
            package_version: self.ohos_package_version.clone(),
            author: self.ohos_author.clone(),
            license: self.ohos_license.clone(),
            description: self.ohos_description.clone(),
            compatible_sdk_version: self.ohos_compatible_sdk_version.clone(),
            target_sdk_version: self.ohos_target_sdk_version.clone(),
            compatible_sdk_type: self.ohos_compatible_sdk_type.clone(),
            device_types: self.ohos_device_types.clone(),
            package_kind: self.ohos_package_kind,
            integrated_hsp: self.ohos_integrated_hsp,
            hsp_bundle_name: self.ohos_hsp_bundle_name.clone(),
            har_out: self.ohos_har_out.clone(),
            runtime_hsp_out: self.ohos_runtime_hsp_out.clone(),
            interface_har_out: self.ohos_interface_har_out.clone(),
            tgz_out: self.ohos_tgz_out.clone(),
            hvigorw: self.ohos_hvigorw.clone(),
            ohpm: self.ohos_ohpm.clone(),
            deveco_sdk_home: self.ohos_deveco_sdk_home.clone(),
            no_har: self.ohos_no_har,
            arch: self.ohos_arch.clone(),
            cargo_bin: self.cargo_bin.clone(),
            target_dir: self.ohos_target_dir.clone(),
            cargo_features: self.cargo_features.clone(),
            release: self.release,
            copy_static: self.ohos_static,
            skip_libs: self.ohos_skip_libs,
            skip_check: self.ohos_skip_check,
            zigbuild: self.ohos_zigbuild,
            bisheng: self.ohos_bisheng,
            package: self.ohos_package.clone(),
            skip_napi_check: self.ohos_skip_napi_check,
            soname: self.ohos_soname.clone(),
            no_format: self.no_format,
            config: self.config.clone(),
            crate_name: self.crate_name.clone(),
            metadata_no_deps: self.metadata_no_deps,
            cargo_args: self.ohos_cargo_args.clone(),
        })
    }
}

fn apple_targets(args: &BuildArgs) -> Vec<String> {
    if args.apple_target.is_empty() {
        vec![
            "aarch64-apple-ios".to_string(),
            "aarch64-apple-ios-sim".to_string(),
        ]
    } else {
        args.apple_target.clone()
    }
}

fn add_apple_deployment_env(command: &mut Command, target: &str) {
    if matches!(target, "aarch64-apple-tvos" | "aarch64-apple-tvos-sim") {
        command.env("TVOS_DEPLOYMENT_TARGET", tvos_deployment_target());
    } else if target.contains("apple-ios-sim") {
        let value = std::env::var("IPHONESIMULATOR_DEPLOYMENT_TARGET")
            .or_else(|_| std::env::var("IPHONEOS_DEPLOYMENT_TARGET"))
            .unwrap_or_else(|_| "16.0".to_string());
        command.env("IPHONESIMULATOR_DEPLOYMENT_TARGET", value);
    } else if target.contains("apple-ios") {
        let value =
            std::env::var("IPHONEOS_DEPLOYMENT_TARGET").unwrap_or_else(|_| "16.0".to_string());
        command.env("IPHONEOS_DEPLOYMENT_TARGET", value);
    }
}

fn tvos_deployment_target() -> String {
    std::env::var("TVOS_DEPLOYMENT_TARGET").unwrap_or_else(|_| "16.0".to_string())
}

fn apple_slice_name(target: &str) -> Result<&'static str> {
    match target {
        "aarch64-apple-darwin" => Ok("macos-arm64"),
        "aarch64-apple-ios" => Ok("ios-arm64"),
        "aarch64-apple-ios-sim" => Ok("ios-arm64-simulator"),
        "aarch64-apple-tvos" => Ok("tvos-arm64"),
        "aarch64-apple-tvos-sim" => Ok("tvos-arm64-simulator"),
        "aarch64-apple-ios-macabi" => Ok("ios-arm64-maccatalyst"),
        _ => bail!("unsupported Apple target `{target}`"),
    }
}

fn apple_sdk_name(target: &str) -> Result<&'static str> {
    match target {
        "aarch64-apple-darwin" | "aarch64-apple-ios-macabi" => Ok("macosx"),
        "aarch64-apple-ios" => Ok("iphoneos"),
        "aarch64-apple-ios-sim" => Ok("iphonesimulator"),
        "aarch64-apple-tvos" => Ok("appletvos"),
        "aarch64-apple-tvos-sim" => Ok("appletvsimulator"),
        _ => bail!("unsupported Apple target `{target}`"),
    }
}

fn apple_sdk_platform_name(target: &str) -> Result<&'static str> {
    apple_sdk_name(target)
}

fn apple_supported_platform_name(target: &str) -> Result<&'static str> {
    match target {
        "aarch64-apple-darwin" | "aarch64-apple-ios-macabi" => Ok("MacOSX"),
        "aarch64-apple-ios" => Ok("iPhoneOS"),
        "aarch64-apple-ios-sim" => Ok("iPhoneSimulator"),
        "aarch64-apple-tvos" => Ok("AppleTVOS"),
        "aarch64-apple-tvos-sim" => Ok("AppleTVSimulator"),
        _ => bail!("unsupported Apple target `{target}`"),
    }
}

fn apple_min_os(target: &str) -> Result<String> {
    Ok(match target {
        "aarch64-apple-darwin" | "aarch64-apple-ios-macabi" => {
            std::env::var("MACOSX_DEPLOYMENT_TARGET").unwrap_or_else(|_| "15.0".to_string())
        }
        "aarch64-apple-tvos" | "aarch64-apple-tvos-sim" => tvos_deployment_target(),
        "aarch64-apple-ios" | "aarch64-apple-ios-sim" => {
            std::env::var("IPHONEOS_DEPLOYMENT_TARGET")
                .or_else(|_| std::env::var("IPHONESIMULATOR_DEPLOYMENT_TARGET"))
                .unwrap_or_else(|_| "16.0".to_string())
        }
        _ => bail!("unsupported Apple target `{target}`"),
    })
}

fn apple_cdylib_path(meta: &CargoPackageMetadata, target: &str, profile: &str) -> Utf8PathBuf {
    meta.target_directory
        .join(target)
        .join(profile)
        .join(format!("lib{}.dylib", meta.lib_target_name))
}

fn apple_metallib_path(meta: &CargoPackageMetadata, target: &str, profile: &str) -> Utf8PathBuf {
    meta.target_directory
        .join(target)
        .join(profile)
        .join("mlx.metallib")
}

fn create_apple_framework_layout(
    target: &str,
    framework_dir: &Utf8Path,
    framework_name: &str,
) -> Result<(Utf8PathBuf, Utf8PathBuf, Option<Utf8PathBuf>)> {
    let framework_binary = framework_dir.join(framework_name);
    if matches!(target, "aarch64-apple-darwin" | "aarch64-apple-ios-macabi") {
        let versions_dir = framework_dir.join("Versions");
        let current_dir = versions_dir.join("Current");
        let version_a_dir = versions_dir.join("A");
        let resources_dir = version_a_dir.join("Resources");
        std::fs::create_dir_all(&resources_dir)
            .with_context(|| format!("creating macOS framework resources dir {resources_dir}"))?;
        std::fs::create_dir_all(version_a_dir.join("Headers")).with_context(|| {
            format!(
                "creating macOS framework headers dir {}",
                version_a_dir.join("Headers")
            )
        })?;
        std::fs::create_dir_all(version_a_dir.join("Modules")).with_context(|| {
            format!(
                "creating macOS framework modules dir {}",
                version_a_dir.join("Modules")
            )
        })?;
        create_symlink("A", &current_dir)
            .with_context(|| format!("creating framework symlink {current_dir} -> A"))?;
        create_symlink(
            format!("Versions/Current/{framework_name}"),
            &framework_binary,
        )
        .with_context(|| format!("creating framework binary symlink {framework_binary}"))?;
        create_symlink("Versions/Current/Headers", &framework_dir.join("Headers")).with_context(
            || {
                format!(
                    "creating framework headers symlink {}",
                    framework_dir.join("Headers")
                )
            },
        )?;
        create_symlink(
            "Versions/Current/Resources",
            &framework_dir.join("Resources"),
        )
        .with_context(|| {
            format!(
                "creating framework resources symlink {}",
                framework_dir.join("Resources")
            )
        })?;
        create_symlink("Versions/Current/Modules", &framework_dir.join("Modules")).with_context(
            || {
                format!(
                    "creating framework modules symlink {}",
                    framework_dir.join("Modules")
                )
            },
        )?;
        Ok((
            version_a_dir.join(framework_name),
            resources_dir.join("Info.plist"),
            Some(resources_dir.join("default.metallib")),
        ))
    } else {
        std::fs::create_dir_all(framework_dir.join("Headers")).with_context(|| {
            format!(
                "creating iOS framework headers dir {}",
                framework_dir.join("Headers")
            )
        })?;
        std::fs::create_dir_all(framework_dir.join("Modules")).with_context(|| {
            format!(
                "creating iOS framework modules dir {}",
                framework_dir.join("Modules")
            )
        })?;
        Ok((
            framework_binary,
            framework_dir.join("Info.plist"),
            Some(framework_dir.join("mlx.metallib")),
        ))
    }
}

fn copy_apple_framework_headers(
    headers_dir: &Utf8Path,
    framework_dir: &Utf8Path,
    bindings: &SwiftFrameworkBindings,
) -> Result<()> {
    let (dest_headers_dir, dest_modules_dir) = if framework_dir.join("Versions/A").exists() {
        (
            framework_dir.join("Versions/A/Headers"),
            framework_dir.join("Versions/A/Modules"),
        )
    } else {
        (framework_dir.join("Headers"), framework_dir.join("Modules"))
    };
    std::fs::create_dir_all(&dest_headers_dir)
        .with_context(|| format!("creating framework headers dir {dest_headers_dir}"))?;
    std::fs::create_dir_all(&dest_modules_dir)
        .with_context(|| format!("creating framework modules dir {dest_modules_dir}"))?;

    copy_swift_headers(headers_dir, &dest_headers_dir, bindings)?;
    std::fs::write(
        dest_modules_dir.join("module.modulemap"),
        bindings.modulemap(true)?,
    )
    .with_context(|| format!("writing Apple framework modulemap in {dest_modules_dir}"))?;
    Ok(())
}

fn rewrite_apple_framework_install_name(
    target: &str,
    framework_name: &str,
    framework_bin: &Utf8Path,
) -> Result<()> {
    let install_name = if matches!(target, "aarch64-apple-darwin" | "aarch64-apple-ios-macabi") {
        format!("@rpath/{framework_name}.framework/Versions/A/{framework_name}")
    } else {
        format!("@rpath/{framework_name}.framework/{framework_name}")
    };
    let mut command = Command::new("install_name_tool");
    command
        .arg("-id")
        .arg(&install_name)
        .arg(framework_bin.as_str());
    run_command("install_name_tool", &mut command, "install_name_tool")
}

fn write_apple_framework_info_plist(
    target: &str,
    framework_name: &str,
    info_plist: &Utf8Path,
) -> Result<()> {
    let min_os = apple_min_os(target)?;
    let sdk_name = apple_sdk_name(target)?;
    let supported_platform = apple_supported_platform_name(target)?;
    let platform_name = apple_sdk_platform_name(target)?;
    let platform_version = command_stdout(
        "xcrun",
        &["--sdk", sdk_name, "--show-sdk-platform-version"],
        "xcrun",
    )?;
    let sdk_build = command_stdout(
        "xcrun",
        &["--sdk", sdk_name, "--show-sdk-build-version"],
        "xcrun",
    )?;
    let xcode_build = command_stdout("xcodebuild", &["-version"], "xcodebuild")?
        .lines()
        .find_map(|line| line.strip_prefix("Build version "))
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("unable to determine Xcode build version"))?;
    let xcode_marketing = command_stdout("xcodebuild", &["-version"], "xcodebuild")?
        .lines()
        .find_map(|line| line.strip_prefix("Xcode "))
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("unable to determine Xcode version"))?;
    let host_build =
        command_stdout("sw_vers", &["-buildVersion"], "sw_vers").context("reading host build")?;
    let xcode_numeric = apple_xcode_numeric_version(&xcode_marketing)?;
    let extra_keys = match target {
        "aarch64-apple-darwin" | "aarch64-apple-ios-macabi" => {
            format!("  <key>LSMinimumSystemVersion</key>\n  <string>{min_os}</string>\n")
        }
        "aarch64-apple-ios"
        | "aarch64-apple-ios-sim"
        | "aarch64-apple-tvos"
        | "aarch64-apple-tvos-sim" => {
            let family = if target.contains("apple-tvos") {
                "    <integer>3</integer>"
            } else {
                "    <integer>1</integer>\n    <integer>2</integer>"
            };
            let capabilities = if target.ends_with("-sim") {
                ""
            } else {
                "  <key>UIRequiredDeviceCapabilities</key>\n  <array>\n    <string>arm64</string>\n  </array>\n"
            };
            format!(
                "  <key>MinimumOSVersion</key>\n  <string>{min_os}</string>\n  <key>UIDeviceFamily</key>\n  <array>\n{family}\n  </array>\n{capabilities}"
            )
        }
        _ => bail!("unsupported Apple target `{target}`"),
    };
    let bundle_id = format!(
        "org.mozilla.uniffi.{}.{}",
        apple_bundle_identifier_component(framework_name),
        apple_bundle_identifier_component(platform_name)
    );

    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \x20\x20<key>BuildMachineOSBuild</key>\n\
         \x20\x20<string>{host_build}</string>\n\
         \x20\x20<key>CFBundleDevelopmentRegion</key>\n\
         \x20\x20<string>en</string>\n\
         \x20\x20<key>CFBundleExecutable</key>\n\
         \x20\x20<string>{framework_name}</string>\n\
         \x20\x20<key>CFBundleIdentifier</key>\n\
         \x20\x20<string>{bundle_id}</string>\n\
         \x20\x20<key>CFBundleInfoDictionaryVersion</key>\n\
         \x20\x20<string>6.0</string>\n\
         \x20\x20<key>CFBundleName</key>\n\
         \x20\x20<string>{framework_name}</string>\n\
         \x20\x20<key>CFBundlePackageType</key>\n\
         \x20\x20<string>FMWK</string>\n\
         \x20\x20<key>CFBundleSupportedPlatforms</key>\n\
         \x20\x20<array>\n\
         \x20\x20\x20\x20<string>{supported_platform}</string>\n\
         \x20\x20</array>\n\
         \x20\x20<key>CFBundleVersion</key>\n\
         \x20\x20<string>1</string>\n\
         \x20\x20<key>DTCompiler</key>\n\
         \x20\x20<string>com.apple.compilers.llvm.clang.1_0</string>\n\
         \x20\x20<key>DTPlatformBuild</key>\n\
         \x20\x20<string>{sdk_build}</string>\n\
         \x20\x20<key>DTPlatformName</key>\n\
         \x20\x20<string>{platform_name}</string>\n\
         \x20\x20<key>DTPlatformVersion</key>\n\
         \x20\x20<string>{platform_version}</string>\n\
         \x20\x20<key>DTSDKBuild</key>\n\
         \x20\x20<string>{sdk_build}</string>\n\
         \x20\x20<key>DTSDKName</key>\n\
         \x20\x20<string>{platform_name}{platform_version}</string>\n\
         \x20\x20<key>DTXcode</key>\n\
         \x20\x20<string>{xcode_numeric}</string>\n\
         \x20\x20<key>DTXcodeBuild</key>\n\
         \x20\x20<string>{xcode_build}</string>\n\
         {extra_keys}\
         </dict>\n\
         </plist>\n"
    );
    std::fs::write(info_plist, plist)
        .with_context(|| format!("writing Apple framework Info.plist at {info_plist}"))?;
    Ok(())
}

fn apple_xcode_numeric_version(version: &str) -> Result<String> {
    let mut parts = version.split('.');
    let major = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing Xcode major version"))?
        .parse::<u32>()
        .with_context(|| format!("parsing Xcode major version from `{version}`"))?;
    let minor = parts
        .next()
        .unwrap_or("0")
        .parse::<u32>()
        .with_context(|| format!("parsing Xcode minor version from `{version}`"))?;
    Ok(format!("{major}{minor:02}"))
}

fn apple_bundle_identifier_component(value: &str) -> String {
    let lowered: String = value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    if lowered.is_empty() {
        "artifact".to_string()
    } else {
        lowered
    }
}

#[cfg(unix)]
fn create_symlink(target: impl AsRef<std::path::Path>, link: &Utf8Path) -> Result<()> {
    symlink(target.as_ref(), link.as_std_path())
        .with_context(|| format!("creating symlink {}", link))
}

#[cfg(not(unix))]
fn create_symlink(_target: impl AsRef<std::path::Path>, link: &Utf8Path) -> Result<()> {
    bail!("Apple framework symlink creation is only supported on unix hosts: {link}");
}

fn command_stdout(binary: &str, args: &[&str], tool_name: &str) -> Result<String> {
    let mut command = Command::new(binary);
    command.args(args);
    let rendered = format!("{command:?}");
    let output = command
        .output()
        .with_context(|| format!("{tool_name} invocation failed while spawning `{binary}`"))?;
    if !output.status.success() {
        bail!(
            "{tool_name} command failed: {rendered}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn copy_swift_headers(
    source: &Utf8Path,
    destination: &Utf8Path,
    bindings: &SwiftFrameworkBindings,
) -> Result<()> {
    for name in &bindings.header_filenames {
        std::fs::copy(source.join(name), destination.join(name)).with_context(|| {
            format!("copying Swift FFI header {name} from {source} to {destination}")
        })?;
    }
    Ok(())
}

fn stage_swift_headers(
    swift_bindings_dir: &Utf8Path,
    headers_dir: &Utf8Path,
    bindings: &SwiftFrameworkBindings,
) -> Result<()> {
    if headers_dir.exists() {
        bail!(
            "fresh Apple header staging path unexpectedly exists without its creation-time witness: {headers_dir}"
        );
    }
    std::fs::create_dir_all(headers_dir)
        .with_context(|| format!("creating headers dir {headers_dir}"))?;

    copy_swift_headers(swift_bindings_dir, headers_dir, bindings)?;
    std::fs::write(
        headers_dir.join("module.modulemap"),
        bindings.modulemap(false)?,
    )
    .with_context(|| format!("writing module.modulemap in {headers_dir}"))?;
    Ok(())
}

fn copy_swift_sources(swift_bindings_dir: &Utf8Path, swift_out: &Utf8Path) -> Result<()> {
    std::fs::create_dir_all(swift_out)
        .with_context(|| format!("creating Swift source output dir {swift_out}"))?;
    for entry in std::fs::read_dir(swift_bindings_dir)
        .with_context(|| format!("reading Swift bindings dir {swift_bindings_dir}"))?
    {
        let entry = entry?;
        let path = Utf8PathBuf::from_path_buf(entry.path())
            .map_err(|p| anyhow::anyhow!("Swift output path is not utf8: {}", p.display()))?;
        if path.extension() == Some("swift") {
            let Some(name) = path.file_name() else {
                continue;
            };
            std::fs::copy(&path, swift_out.join(name))
                .with_context(|| format!("copying Swift source {path}"))?;
        }
    }
    Ok(())
}

fn apple_package_product_name(meta: &CargoPackageMetadata) -> String {
    format!("{}Apple", upper_camel_case_identifier(&meta.package_name))
}

fn apple_package_manifest_source(names: &ApplePackageNames, args: &BuildArgs) -> Result<String> {
    let package_name = &names.product;
    let binary_target = &names.binary_target;
    let xcframework_name = args
        .apple_xcframework_out
        .as_ref()
        .and_then(|path| path.file_name())
        .context("missing Apple XCFramework filename")?;
    let platforms = apple_package_platform_lines(args);

    Ok(format!(
        "// swift-tools-version: 6.0\n\
         import PackageDescription\n\
         \n\
         let package = Package(\n\
         \x20\x20\x20\x20name: \"{package_name}\",\n\
         \x20\x20\x20\x20platforms: [\n\
         {platforms}\n\
         \x20\x20\x20\x20],\n\
         \x20\x20\x20\x20products: [\n\
         \x20\x20\x20\x20\x20\x20\x20\x20.library(\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20name: \"{package_name}\",\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20targets: [\"{package_name}\"]\n\
         \x20\x20\x20\x20\x20\x20\x20\x20),\n\
         \x20\x20\x20\x20],\n\
         \x20\x20\x20\x20targets: [\n\
         \x20\x20\x20\x20\x20\x20\x20\x20.binaryTarget(\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20name: \"{binary_target}\",\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20path: \"{xcframework_name}\"\n\
         \x20\x20\x20\x20\x20\x20\x20\x20),\n\
         \x20\x20\x20\x20\x20\x20\x20\x20.target(\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20name: \"{package_name}\",\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20dependencies: [\"{binary_target}\"],\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20path: \"Sources/{package_name}\"\n\
         \x20\x20\x20\x20\x20\x20\x20\x20),\n\
         \x20\x20\x20\x20],\n\
         \x20\x20\x20\x20swiftLanguageModes: [.v6]\n\
         )\n"
    ))
}

fn apple_package_platform_lines(args: &BuildArgs) -> String {
    let targets = apple_targets(args);
    let mut lines = Vec::new();
    if targets.iter().any(|target| {
        matches!(
            target.as_str(),
            "aarch64-apple-ios" | "aarch64-apple-ios-sim"
        )
    }) {
        let deployment = std::env::var("IPHONEOS_DEPLOYMENT_TARGET")
            .or_else(|_| std::env::var("IPHONESIMULATOR_DEPLOYMENT_TARGET"))
            .unwrap_or_else(|_| "16.0".to_string());
        lines.push(format!("        .iOS(\"{deployment}\"),"));
    }
    if targets.iter().any(|target| {
        matches!(
            target.as_str(),
            "aarch64-apple-tvos" | "aarch64-apple-tvos-sim"
        )
    }) {
        let deployment = tvos_deployment_target();
        lines.push(format!("        .tvOS(\"{deployment}\"),"));
    }
    if targets
        .iter()
        .any(|target| target == "aarch64-apple-ios-macabi")
    {
        let deployment =
            std::env::var("IPHONEOS_DEPLOYMENT_TARGET").unwrap_or_else(|_| "16.0".to_string());
        lines.push(format!("        .macCatalyst(\"{deployment}\"),"));
    }
    if targets
        .iter()
        .any(|target| target == "aarch64-apple-darwin")
    {
        let deployment =
            std::env::var("MACOSX_DEPLOYMENT_TARGET").unwrap_or_else(|_| "15.0".to_string());
        lines.push(format!("        .macOS(\"{deployment}\"),"));
    }
    if lines.is_empty() {
        lines.push("        .iOS(\"16.0\"),".to_string());
    }
    lines.join("\n")
}

fn upper_camel_case_identifier(value: &str) -> String {
    let mut output = String::new();
    for segment in value
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|segment| !segment.is_empty())
    {
        let mut chars = segment.chars();
        if let Some(first) = chars.next() {
            output.extend(first.to_uppercase());
            output.push_str(chars.as_str());
        }
    }
    if output.is_empty() {
        "UniFfi".to_string()
    } else {
        output
    }
}

fn run_command(binary: &str, command: &mut Command, tool_name: &str) -> Result<()> {
    let rendered = format!("{command:?}");
    let output = command
        .output()
        .with_context(|| format!("{tool_name} invocation failed while spawning `{binary}`"))?;
    if !output.status.success() {
        bail!(
            "{tool_name} command failed: {rendered}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
    Ok(())
}

fn resolve_cwd_path(path: &Utf8Path) -> Result<Utf8PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(Utf8PathBuf::from_path_buf(std::env::current_dir()?)
            .map_err(|p| anyhow::anyhow!("cwd is not utf8: {}", p.display()))?
            .join(path))
    }
}

fn module_specifier(from_dir: &Utf8Path, to: &Utf8Path) -> Result<String> {
    let rel = relative_path_from_dir(from_dir, to)
        .to_string()
        .replace('\\', "/");
    let rel = if rel.is_empty() {
        ".".to_string()
    } else if rel.starts_with('.') {
        rel
    } else {
        format!("./{rel}")
    };
    Ok(rel.replace('"', "\\\""))
}

fn relative_path_from_dir(from_dir: &Utf8Path, to: &Utf8Path) -> Utf8PathBuf {
    let from: Vec<&str> = from_dir.components().map(|c| c.as_str()).collect();
    let to_vec: Vec<&str> = to.components().map(|c| c.as_str()).collect();
    let mut i = 0;
    while i < from.len() && i < to_vec.len() && from[i] == to_vec[i] {
        i += 1;
    }
    let mut result = Utf8PathBuf::new();
    for _ in i..from.len() {
        result.push("..");
    }
    for c in &to_vec[i..] {
        result.push(c);
    }
    result
}

#[derive(Debug)]
struct CargoPackageMetadata {
    target_directory: Utf8PathBuf,
    package_name: String,
    lib_target_name: String,
}

fn cargo_package_metadata(manifest_path: &Utf8Path) -> Result<CargoPackageMetadata> {
    let metadata = MetadataCommand::new()
        .manifest_path(manifest_path.as_std_path())
        .exec()
        .with_context(|| format!("running cargo metadata for {manifest_path}"))?;
    let package = metadata
        .root_package()
        .with_context(|| format!("no root package found for manifest {manifest_path}"))?;
    let lib_target = package
        .targets
        .iter()
        .find(|target| {
            target.is_lib() || target.is_rlib() || target.is_cdylib() || target.is_staticlib()
        })
        .with_context(|| format!("package {} has no library target", package.name))?;
    Ok(CargoPackageMetadata {
        target_directory: Utf8PathBuf::from_path_buf(
            metadata.target_directory.clone().into_std_path_buf(),
        )
        .map_err(|p| anyhow::anyhow!("cargo metadata target dir is not utf8: {}", p.display()))?,
        package_name: package.name.to_string(),
        lib_target_name: lib_target.name.clone(),
    })
}

fn host_cdylib_path(meta: &CargoPackageMetadata, release: bool) -> Utf8PathBuf {
    host_cdylib_path_in(meta, &meta.target_directory, release)
}

fn host_cdylib_path_in(
    meta: &CargoPackageMetadata,
    target_directory: &Utf8Path,
    release: bool,
) -> Utf8PathBuf {
    target_directory
        .join(if release { "release" } else { "debug" })
        .join(host_cdylib_filename(&meta.lib_target_name))
}

fn host_cdylib_filename(lib_target_name: &str) -> String {
    if cfg!(target_os = "windows") {
        format!("{lib_target_name}.dll")
    } else if cfg!(target_os = "macos") {
        format!("lib{lib_target_name}.dylib")
    } else {
        format!("lib{lib_target_name}.so")
    }
}

fn xcodebuild_create_xcframework_args(
    frameworks: &[Utf8PathBuf],
    output: &Utf8Path,
) -> Vec<String> {
    let mut args = vec!["-create-xcframework".to_string()];
    for framework in frameworks {
        args.push("-framework".to_string());
        args.push(framework.to_string());
    }
    args.push("-output".to_string());
    args.push(output.to_string());
    args
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct AndroidAbi {
    abi: &'static str,
    rust_target: &'static str,
    clang_prefix: &'static str,
}

fn android_abis(args: &BuildArgs) -> Result<Vec<AndroidAbi>> {
    let requested = if args.android_abi.is_empty() {
        vec!["arm64-v8a".to_string(), "x86_64".to_string()]
    } else {
        args.android_abi.clone()
    };
    requested
        .iter()
        .map(|abi| android_abi(abi))
        .collect::<Result<Vec<_>>>()
}

fn android_abi(abi: &str) -> Result<AndroidAbi> {
    match abi {
        "arm64-v8a" | "aarch64-linux-android" => Ok(AndroidAbi {
            abi: "arm64-v8a",
            rust_target: "aarch64-linux-android",
            clang_prefix: "aarch64-linux-android",
        }),
        "x86_64" | "x86_64-linux-android" => Ok(AndroidAbi {
            abi: "x86_64",
            rust_target: "x86_64-linux-android",
            clang_prefix: "x86_64-linux-android",
        }),
        "armeabi-v7a" | "armv7-linux-androideabi" => Ok(AndroidAbi {
            abi: "armeabi-v7a",
            rust_target: "armv7-linux-androideabi",
            clang_prefix: "armv7a-linux-androideabi",
        }),
        "x86" | "i686-linux-android" => Ok(AndroidAbi {
            abi: "x86",
            rust_target: "i686-linux-android",
            clang_prefix: "i686-linux-android",
        }),
        _ => bail!(
            "unsupported Android ABI `{abi}`; expected arm64-v8a, x86_64, armeabi-v7a, or x86"
        ),
    }
}

fn resolve_android_ndk_home(args: &BuildArgs) -> Result<Utf8PathBuf> {
    if let Some(path) = &args.android_ndk_home {
        return Ok(path.clone());
    }
    if let Ok(path) = std::env::var("ANDROID_NDK_HOME") {
        if !path.is_empty() {
            return Utf8PathBuf::from_path_buf(path.into())
                .map_err(|p| anyhow::anyhow!("ANDROID_NDK_HOME is not utf8: {}", p.display()));
        }
    }
    if let Ok(sdk_root) = std::env::var("ANDROID_SDK_ROOT") {
        let ndk_root = Utf8PathBuf::from_path_buf(sdk_root.into())
            .map_err(|p| anyhow::anyhow!("ANDROID_SDK_ROOT is not utf8: {}", p.display()))?
            .join("ndk");
        if let Some(latest) = latest_child_dir(&ndk_root)? {
            return Ok(latest);
        }
    }
    bail!(
        "Android NDK not found. Pass --android-ndk-home, set ANDROID_NDK_HOME, or set ANDROID_SDK_ROOT with an ndk/<version> directory"
    )
}

fn latest_child_dir(root: &Utf8Path) -> Result<Option<Utf8PathBuf>> {
    if !root.exists() {
        return Ok(None);
    }
    let mut dirs = Vec::new();
    for entry in std::fs::read_dir(root).with_context(|| format!("reading {root}"))? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            let path = Utf8PathBuf::from_path_buf(entry.path())
                .map_err(|p| anyhow::anyhow!("NDK path is not utf8: {}", p.display()))?;
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs.pop())
}

fn android_llvm_prebuilt_dir(ndk_home: &Utf8Path) -> Result<Utf8PathBuf> {
    let host_candidates: &[&str] = if cfg!(target_os = "macos") {
        &["darwin-x86_64", "darwin-aarch64"]
    } else if cfg!(target_os = "linux") {
        &["linux-x86_64"]
    } else if cfg!(target_os = "windows") {
        &["windows-x86_64"]
    } else {
        &[]
    };
    for host in host_candidates {
        let path = ndk_home.join("toolchains/llvm/prebuilt").join(host);
        if path.exists() {
            return Ok(path);
        }
    }
    bail!(
        "Android NDK LLVM prebuilt directory not found under {}",
        ndk_home.join("toolchains/llvm/prebuilt")
    )
}

fn android_clang_path(prebuilt: &Utf8Path, abi: &AndroidAbi, api: u32) -> Utf8PathBuf {
    prebuilt.join("bin").join(format!(
        "{}{}-clang{}",
        abi.clang_prefix,
        api,
        std::env::consts::EXE_SUFFIX
    ))
}

fn android_linker_env(rust_target: &str) -> String {
    format!(
        "CARGO_TARGET_{}_LINKER",
        rust_target.replace('-', "_").to_ascii_uppercase()
    )
}

fn android_sharedlib_path(meta: &CargoPackageMetadata, target: &str, profile: &str) -> Utf8PathBuf {
    meta.target_directory
        .join(target)
        .join(profile)
        .join(format!("lib{}.so", meta.lib_target_name))
}

fn copy_dir_contents(from: &Utf8Path, to: &Utf8Path) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("creating directory {to}"))?;
    copy_dir_contents_inner(from, to)
}

fn copy_dir_contents_inner(from: &Utf8Path, to: &Utf8Path) -> Result<()> {
    for entry in std::fs::read_dir(from).with_context(|| format!("reading {from}"))? {
        let entry = entry?;
        let path = Utf8PathBuf::from_path_buf(entry.path())
            .map_err(|p| anyhow::anyhow!("path is not utf8: {}", p.display()))?;
        let name = path
            .file_name()
            .with_context(|| format!("path has no file name: {path}"))?;
        let dest = to.join(name);
        if entry.file_type()?.is_dir() {
            std::fs::create_dir_all(&dest).with_context(|| format!("creating {dest}"))?;
            copy_dir_contents_inner(&path, &dest)?;
        } else {
            std::fs::copy(&path, &dest).with_context(|| format!("copying {path} to {dest}"))?;
        }
    }
    Ok(())
}

fn create_android_aar(
    aar_out: &Utf8Path,
    staging_dir: &Utf8Path,
    jni_libs_dir: &Utf8Path,
    kotlin_dir: &Utf8Path,
    primary_crate: &str,
    packages: &BTreeMap<String, String>,
) -> Result<()> {
    let package_names = packages.values().collect::<BTreeSet<_>>();
    let package_name = packages
        .get(primary_crate)
        .or_else(|| {
            package_names
                .first()
                .copied()
                .filter(|_| package_names.len() == 1)
        })
        .with_context(|| {
            format!("Cannot determine the Android package for crate {primary_crate}")
        })?;
    if super::artifact_staging::path_entry_exists(staging_dir)? {
        bail!(
            "fresh Android AAR staging path unexpectedly exists without its creation-time witness: {staging_dir}"
        );
    }
    std::fs::create_dir_all(staging_dir)
        .with_context(|| format!("creating AAR staging dir {staging_dir}"))?;
    copy_dir_contents(jni_libs_dir, &staging_dir.join("jni"))?;
    copy_dir_contents(kotlin_dir, &staging_dir.join("kotlin"))?;
    std::fs::write(
        staging_dir.join("AndroidManifest.xml"),
        android_manifest(package_name),
    )
    .with_context(|| format!("writing AndroidManifest.xml in {staging_dir}"))?;
    std::fs::write(staging_dir.join("R.txt"), "")
        .with_context(|| format!("writing R.txt in {staging_dir}"))?;
    let rules = package_names
        .into_iter()
        .map(|name| format!("-keep class {name}.** {{ *; }}\n"))
        .collect::<String>();
    std::fs::write(staging_dir.join("proguard.txt"), rules)
        .with_context(|| format!("writing proguard.txt in {staging_dir}"))?;

    if let Some(parent) = aar_out.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating AAR output parent dir {parent}"))?;
    }
    let file = std::fs::File::create(aar_out).with_context(|| format!("creating {aar_out}"))?;
    let mut zip = zip::ZipWriter::new(file);
    add_dir_to_zip(&mut zip, staging_dir, staging_dir)?;
    zip.finish()
        .with_context(|| format!("finishing AAR archive {aar_out}"))?;
    Ok(())
}

fn android_manifest(package_name: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\" package=\"{package_name}\" />\n"
    )
}

fn add_dir_to_zip<W: Write + Seek>(
    zip: &mut zip::ZipWriter<W>,
    dir: &Utf8Path,
    root: &Utf8Path,
) -> Result<()> {
    let options = zip::write::FileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o644);
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {dir}"))? {
        let entry = entry?;
        let path = Utf8PathBuf::from_path_buf(entry.path())
            .map_err(|p| anyhow::anyhow!("AAR staging path is not utf8: {}", p.display()))?;
        let rel = path
            .strip_prefix(root)
            .with_context(|| format!("computing relative AAR path for {path}"))?
            .to_string()
            .replace('\\', "/");
        if entry.file_type()?.is_dir() {
            zip.add_directory(format!("{rel}/"), options)
                .with_context(|| format!("adding AAR directory {rel}"))?;
            add_dir_to_zip(zip, &path, root)?;
        } else {
            zip.start_file(&rel, options)
                .with_context(|| format!("adding AAR file {rel}"))?;
            let mut file = std::fs::File::open(&path).with_context(|| format!("opening {path}"))?;
            std::io::copy(&mut file, zip).with_context(|| format!("zipping {path}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "artifact_staging/artifacts_characterization_tests.rs"]
mod tests;

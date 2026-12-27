/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! # Swift bindings backend for UniFFI
//!
//! This module generates Swift bindings from a [`crate::ComponentInterface`] definition,
//! using Swift's builtin support for loading C header files.
//!
//! Conceptually, the generated bindings are split into two Swift modules, one for the low-level
//! C FFI layer and one for the higher-level Swift bindings. For a UniFFI component named "example"
//! we generate:
//!
//!   * A C header file `exampleFFI.h` declaring the low-level structs and functions for calling
//!     into Rust, along with a corresponding `exampleFFI.modulemap` to expose them to Swift.
//!
//!   * A Swift source file `example.swift` that imports the `exampleFFI` module and wraps it
//!     to provide the higher-level Swift API.
//!
//! Most of the concepts in a [`crate::ComponentInterface`] have an obvious counterpart in Swift,
//! with the details documented in inline comments where appropriate.
//!
//! To handle lifting/lowering/serializing types across the FFI boundary, the Swift code
//! defines a `protocol ViaFfi` that is analogous to the `uniffi::ViaFfi` Rust trait.
//! Each type that can traverse the FFI conforms to the `ViaFfi` protocol, which specifies:
//!
//!  * The corresponding low-level type.
//!  * How to lift from and lower into into that type.
//!  * How to read from and write into a byte buffer.
//!

use crate::{
    bindings::GenerateOptions,
    interface::{apply_exclusions, rename},
    BindgenLoader, BindgenPaths, Component, ComponentInterface, GlobalConfig,
};
use anyhow::{bail, Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use fs_err as fs;
use std::collections::{BTreeSet, HashMap};
use std::process::Command;

mod gen_swift;
use gen_swift::{
    generate_bindings_with_stream_runtime, generate_header, generate_modulemap,
    generate_swift_with_stream_runtime, Config,
};

#[cfg(feature = "bindgen-tests")]
pub mod test;

/// The Swift bindings generated from a [`crate::ComponentInterface`].
///
struct Bindings {
    /// The contents of the generated `.swift` file, as a string.
    library: String,
    /// The contents of the generated `.h` file, as a string.
    header: String,
    /// The contents of the generated `.modulemap` file, as a string.
    modulemap: Option<String>,
}

/// Generate Swift bindings
///
/// Returns the components generated
pub fn generate(
    loader: &BindgenLoader,
    options: GenerateOptions,
) -> Result<Vec<Component<Config>>> {
    let mut components = load_components(loader, &options)?;
    write_component_bindings(
        &mut components,
        options.crate_filter.as_deref(),
        &options.out_dir,
        options.format,
    )?;
    Ok(components)
}

fn load_components(
    loader: &BindgenLoader,
    options: &GenerateOptions,
) -> Result<Vec<Component<Config>>> {
    let metadata = loader.load_metadata(&options.source)?;
    if let Some(crate_filter) = &options.crate_filter {
        if !metadata.contains_key(crate_filter) {
            bail!("No UniFFI metadata found for crate {crate_filter}");
        }
    }
    let cis = loader.load_cis(&options.source, metadata)?;
    let mut components = loader.load_components(cis, parse_config)?;
    apply_renames(&mut components);
    for c in components.iter_mut() {
        // Call derive_ffi_functions after `apply_renames`
        c.ci.derive_ffi_funcs()?;
    }

    Ok(components)
}

/// The single C module imported by the Swift sources in an XCFramework package.
#[derive(Debug)]
pub struct SwiftFrameworkBindings {
    /// FFI module name used by the framework binary and all generated Swift imports.
    pub module_name: String,
    /// Header filenames relative to the Swift output directory.
    pub header_filenames: Vec<String>,
    link_frameworks: Vec<String>,
}

impl SwiftFrameworkBindings {
    /// Render the module map for a flat headers directory or a framework slice.
    pub fn modulemap(&self, xcframework: bool) -> Result<String> {
        generate_modulemap(
            self.module_name.clone(),
            self.header_filenames.clone(),
            xcframework,
            self.link_frameworks.clone(),
        )
    }
}

/// Generate Swift sources for a single framework containing all selected components.
/// The crate filter, or otherwise the root crate, selects the shared FFI module name.
pub fn generate_swift_framework_bindings(
    options: GenerateOptions,
    paths: BindgenPaths,
    root_crate: &str,
) -> Result<SwiftFrameworkBindings> {
    let loader = super::binding_loader(&options, paths)?;
    let mut components = load_components(&loader, &options)?;
    if let Some(filter) = &options.crate_filter {
        components.retain(|c| c.ci.crate_name() == filter);
    }

    let primary = options.crate_filter.as_deref().unwrap_or(root_crate);
    let module_name = components
        .iter()
        .find(|c| c.ci.crate_name() == primary)
        .or_else(|| {
            // A wrapper library can expose only dependency components.
            components.first().filter(|first| {
                components
                    .iter()
                    .all(|c| c.config.ffi_module_name() == first.config.ffi_module_name())
            })
        })
        .with_context(|| format!("Cannot determine the Swift FFI module for crate {primary}"))?
        .config
        .ffi_module_name();
    // The module name also becomes the framework directory and binary name,
    // even if the component uses an independent ffi_module_filename.
    validate_output_filename(&module_name)?;
    let mut headers = BTreeSet::new();
    let mut frameworks = BTreeSet::new();
    for component in &mut components {
        let config = &mut component.config;
        if !headers.insert(config.header_filename()) {
            bail!(
                "Duplicate Swift framework header {}",
                config.header_filename()
            );
        }
        frameworks.extend(config.link_frameworks());
        config.use_shared_ffi_module(&module_name);
    }
    write_component_bindings(&mut components, None, &options.out_dir, options.format)?;
    Ok(SwiftFrameworkBindings {
        module_name,
        header_filenames: headers.into_iter().collect(),
        link_frameworks: frameworks.into_iter().collect(),
    })
}

/// Write all Swift component bindings destined for a single generated source set.
///
/// Output stream functions in that set share one public `UniFfiStream` runtime, even when
/// multiple components contain streams. The generated Swift sources are compiled together by the
/// Swift runner and are normally added to one Swift target by consumers.
fn write_component_bindings(
    components: &mut [Component<Config>],
    crate_filter: Option<&str>,
    out_dir: &Utf8Path,
    format: bool,
) -> Result<()> {
    let stream_runtime_emitter = stream_runtime_emitter_index(components, crate_filter);

    for (component_index, Component { ci, config, .. }) in components.iter_mut().enumerate() {
        if let Some(crate_filter) = crate_filter {
            if ci.crate_name() != crate_filter {
                continue;
            }
        }
        let include_stream_runtime = stream_runtime_emitter == Some(component_index);
        let Bindings {
            header,
            library,
            modulemap,
        } = generate_bindings_with_stream_runtime(config, ci, include_stream_runtime)?;

        let source_file = out_dir.join(config.swift_filename());
        fs::write(&source_file, library)?;

        let header_file = out_dir.join(config.header_filename());
        fs::write(header_file, header)?;

        if let Some(modulemap) = modulemap {
            let modulemap_file = out_dir.join(config.modulemap_filename());
            fs::write(modulemap_file, modulemap)?;
        }

        if format {
            let commands_to_try = [
                // Available in Xcode 16.
                vec!["xcrun", "swift-format"],
                // The official swift-format command name.
                vec!["swift-format"],
                // Shortcut for the swift-format command.
                vec!["swift", "format"],
                vec!["swiftformat"],
            ];

            let successful_output = commands_to_try.into_iter().find_map(|command| {
                Command::new(command[0])
                    .args(&command[1..])
                    .arg(source_file.as_str())
                    .output()
                    .ok()
            });
            if successful_output.is_none() {
                println!(
                    "Warning: Unable to auto-format {} using swift-format. Please make sure it is installed.",
                    source_file.as_str()
                );
            }
        }
    }
    Ok(())
}

/// Select the single output-stream runtime emitter for a generated Swift source set.
fn stream_runtime_emitter_index(
    components: &[Component<Config>],
    crate_filter: Option<&str>,
) -> Option<usize> {
    components.iter().position(|component| {
        (component.ci.has_stream_fns() || component.ci.has_input_stream_fns())
            && crate_filter.is_none_or(|crate_filter| component.ci.crate_name() == crate_filter)
    })
}

/// Generate Swift bindings (specialized version)
///
/// This is used by the uniffi-bindgen-swift command, which supports Swift-specific options.
///
/// In the future, we may want to replace the generalized `uniffi-bindgen` with a set of
/// specialized `uniffi-bindgen-[language]` commands.
pub fn generate_swift_bindings(options: SwiftBindingsOptions) -> Result<()> {
    #[cfg(not(feature = "cargo-metadata"))]
    let mut paths = BindgenPaths::default();

    #[cfg(feature = "cargo-metadata")]
    let mut paths = BindgenPaths::default();

    let global_config = if let Some(ref path) = options.config {
        let (config, crate_roots_layer) = GlobalConfig::from_file(path)?;
        if let Some(layer) = crate_roots_layer {
            paths.add_layer(layer);
        }
        config
    } else {
        GlobalConfig::default()
    };

    // TODO: input cargo features and the target from the CLI and use that to build
    // `CargoMetadataOptions`
    #[cfg(feature = "cargo-metadata")]
    paths.add_cargo_metadata_layer(crate::CargoMetadataOptions {
        no_deps: options.metadata_no_deps,
        ..crate::CargoMetadataOptions::default()
    })?;

    fs::create_dir_all(&options.out_dir)?;

    let loader = BindgenLoader::new(paths, global_config);
    let metadata = loader.load_metadata(&options.source)?;
    let cis = loader.load_cis(&options.source, metadata)?;
    let mut components = loader.load_components(cis, parse_config)?;
    apply_renames(&mut components);
    // Call derive_ffi_funcs after apply_renames()
    for Component { ci, .. } in components.iter_mut() {
        ci.derive_ffi_funcs()?;
    }

    let source_basename = loader.source_basename(&options.source);
    let modulemap_filename = options
        .modulemap_filename
        .unwrap_or_else(|| format!("{source_basename}.modulemap"));
    if options.generate_modulemap {
        validate_output_filename(&modulemap_filename)?;
    }

    let stream_runtime_emitter = stream_runtime_emitter_index(&components, None);
    for (component_index, Component { ci, config }) in components.iter().enumerate() {
        if options.generate_swift_sources {
            let source_file = options.out_dir.join(config.swift_filename());
            fs::write(
                &source_file,
                generate_swift_with_stream_runtime(
                    config,
                    ci,
                    stream_runtime_emitter == Some(component_index),
                )?,
            )?;
        }

        if options.generate_headers {
            let header_file = options.out_dir.join(config.header_filename());
            fs::write(header_file, generate_header(config, ci)?)?;
        }
    }

    if options.generate_modulemap {
        let module_name = options
            .module_name
            .unwrap_or_else(|| source_basename.to_string());
        let mut header_filenames: Vec<_> = components
            .iter()
            .map(|Component { config, .. }| config.header_filename())
            .collect();
        header_filenames.sort();
        let modulemap_source = generate_modulemap(
            module_name,
            header_filenames,
            options.xcframework,
            options.link_frameworks,
        )?;
        let modulemap_path = options.out_dir.join(modulemap_filename);
        fs::write(modulemap_path, modulemap_source)?;
    }

    Ok(())
}

fn validate_output_filename(name: &str) -> Result<()> {
    if Utf8Path::new(name).file_name() != Some(name) || name.contains(['\\', '\0']) {
        bail!("Swift output filename must be a single normal path component: {name:?}");
    }
    Ok(())
}

fn parse_config(ci: &ComponentInterface, root_toml: toml::Value) -> Result<Config> {
    let mut config: Config = match root_toml.get("bindings").and_then(|b| b.get("swift")) {
        Some(v) => v.clone().try_into()?,
        None => Default::default(),
    };
    let lifecycle = crate::LifecycleConfig::from_root_toml(&root_toml)?;
    config.lifecycle_closes = lifecycle.close_ffi_functions(ci)?;
    for object in ci.object_definitions() {
        let has_close = lifecycle.close_method(object.name()).is_some();
        for method in object.methods() {
            let ffi_name = method.ffi_func().name();
            if has_close {
                config.lifecycle_methods.insert(ffi_name.to_owned());
            }
            if lifecycle.is_cleanup(object.name(), method.name()) {
                config.lifecycle_cleanups.insert(ffi_name.to_owned());
            }
        }
    }
    config
        .module_name
        .get_or_insert_with(|| ci.namespace().into());
    // Resolve and check every component before either Swift writer starts.
    validate_output_filename(&config.swift_filename())?;
    validate_output_filename(&config.header_filename())?;
    validate_output_filename(&config.modulemap_filename())?;
    Ok(config)
}

#[derive(Debug, Default)]
pub struct SwiftBindingsOptions {
    pub generate_swift_sources: bool,
    pub generate_headers: bool,
    pub generate_modulemap: bool,
    pub source: Utf8PathBuf,
    pub out_dir: Utf8PathBuf,
    pub xcframework: bool,
    pub module_name: Option<String>,
    pub modulemap_filename: Option<String>,
    pub metadata_no_deps: bool,
    pub link_frameworks: Vec<String>,
    pub config: Option<Utf8PathBuf>,
}

// A helper for renaming items.
fn apply_renames(components: &mut Vec<Component<Config>>) {
    // Remove excluded items, this happens before renaming
    for c in components.iter_mut() {
        apply_exclusions(&mut c.ci, &c.config.exclude);
    }

    let mut module_renames = HashMap::new();
    // Collect all rename configurations from all components, keyed by module_path
    for c in components.iter() {
        if !c.config.rename.is_empty() {
            let module_path = c.ci.crate_name().to_string();
            module_renames.insert(module_path, c.config.rename.clone());
        }
    }

    // Apply rename configurations to all components
    if !module_renames.is_empty() {
        for c in &mut *components {
            rename(&mut c.ci, &module_renames);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn lifecycle_close_survives_language_renames() {
        let ci = ComponentInterface::from_webidl(
            "namespace lifecycle_rename {}; interface Client { [Async] void close(); };",
            "lifecycle_rename",
        )
        .unwrap();
        let root = toml::from_str(
            r#"
            [bindings.lifecycle]
            close_methods = { Client = "close" }
            [bindings.swift.rename]
            Client = "RenamedClient"
            "Client.close" = "finish"
        "#,
        )
        .unwrap();
        let config = parse_config(&ci, root).unwrap();
        let mut components = vec![Component { ci, config }];
        apply_renames(&mut components);
        let component = &mut components[0];
        component.ci.derive_ffi_funcs().unwrap();
        let source = gen_swift::generate_bindings(&component.config, &component.ci)
            .unwrap()
            .library;
        assert!(source.contains("open func finish() async throws"));
        assert!(source.contains("uniffiCloseTask = task"));
    }

    #[test]
    fn closed_parent_sync_child_accessors_stay_nonthrowing_and_typecheck() {
        let mut ci = ComponentInterface::from_webidl(
            r#"
            namespace closed_child {};
            [Error] enum ChildError { "Failed" };
            interface Grandchild {
                [Async] u32 ping();
            };
            interface Child {
                Grandchild nested();
                [Throws=ChildError] u32 sync_ping();
                [Async] u32 ping();
            };
            interface Client {
                Child auth();
                [Async] void close();
            };
            "#,
            "closed_child",
        )
        .unwrap();
        let mut stream_method = MetadataGroup {
            namespace: NamespaceMetadata {
                crate_name: "closed_child".into(),
                name: "closed_child".into(),
            },
            namespace_docstring: None,
            items: BTreeSet::new(),
        };
        stream_method.add_item(Metadata::Method(uniffi_meta::MethodMetadata {
            module_path: "closed_child".into(),
            self_name: "Child".into(),
            name: "events".into(),
            orig_name: None,
            is_async: false,
            rust_async: false,
            rust_return_is_result: false,
            rust_stream_item_is_result: false,
            inputs: vec![],
            return_type: Some(Type::Stream {
                item_type: Box::new(Type::UInt32),
                error_type: None,
                is_send: true,
            }),
            throws: None,
            takes_self_by_arc: false,
            checksum: None,
            docstring: None,
        }));
        ci.add_metadata(stream_method).unwrap();
        ci.derive_ffi_funcs().unwrap();
        let root = toml::from_str(
            r#"
            [bindings.lifecycle]
            close_methods = { Client = "close" }
            [bindings.swift]
            module_name = "ClosedChild"
        "#,
        )
        .unwrap();
        let config = parse_config(&ci, root).unwrap();
        let tempdir = tempfile::tempdir().unwrap();
        let out_dir = Utf8PathBuf::from_path_buf(tempdir.path().to_path_buf()).unwrap();
        let mut components = vec![Component { ci, config }];
        write_component_bindings(&mut components, None, &out_dir, false).unwrap();

        let source = std::fs::read_to_string(out_dir.join("ClosedChild.swift")).unwrap();
        // Sync child accessors and child stream factories keep their nonthrowing signatures
        // and defer closed checks to actual FFI calls instead of trapping with `try!`.
        assert!(source.contains("open func auth() -> Child {"));
        assert!(source.contains("open func nested() -> Grandchild {"));
        assert!(source.contains("open func events() -> UniFfiStream<UInt32> {"));
        assert!(
            source.contains("guard let uniffiHandle = try! self.uniffiCloneHandleIfOpen() else {")
        );
        assert!(source.contains("return try! FfiConverterTypeChild_lift(0)"));
        assert!(source.contains("return try! FfiConverterTypeGrandchild_lift(0)"));

        let usage_path = out_dir.join("UseClosedChild.swift");
        std::fs::write(
            &usage_path,
            r#"
private func useClosedChild(client: Client) async throws {
    let auth: Child = client.auth()
    let nested: Grandchild = auth.nested()
    let stream: UniFfiStream<UInt32> = auth.events()
    _ = try auth.syncPing()
    _ = try await auth.ping()
    _ = try await nested.ping()
    try await client.close()
    _ = stream
}
"#,
        )
        .unwrap();

        let output = Command::new("swiftc")
            .arg("-emit-sil")
            .arg("-parse-as-library")
            .arg("-whole-module-optimization")
            .arg("-o")
            .arg(out_dir.join("closed_child.sil"))
            .arg("-module-name")
            .arg("ClosedChildTest")
            .arg("-swift-version")
            .arg("6")
            .arg("-strict-concurrency=complete")
            .arg("-warnings-as-errors")
            .arg("-I")
            .arg(&out_dir)
            .arg("-Xcc")
            .arg(format!(
                "-fmodule-map-file={}",
                out_dir.join("ClosedChildFFI.modulemap")
            ))
            .arg(out_dir.join("ClosedChild.swift"))
            .arg(&usage_path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "swiftc closed-child typecheck failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    use super::*;
    use camino::Utf8PathBuf;
    use std::{collections::BTreeSet, process::Command};
    use uniffi_meta::{
        EnumMetadata, EnumShape, FnMetadata, Metadata, MetadataGroup, NamespaceMetadata, Type,
        VariantMetadata,
    };

    fn output_stream_component(
        module_path: &str,
        function_name: &str,
        error_name: &str,
    ) -> ComponentInterface {
        let mut items = BTreeSet::new();
        let stream_error_type = Type::Enum {
            module_path: module_path.to_owned(),
            name: error_name.to_owned(),
        };
        items.insert(Metadata::Enum(EnumMetadata {
            module_path: module_path.to_owned(),
            name: error_name.to_owned(),
            orig_name: None,
            rust_path: None,
            discr_type: None,
            shape: EnumShape::Error { flat: true },
            remote: false,
            variants: vec![VariantMetadata {
                name: "boom".to_owned(),
                orig_name: None,
                discr: None,
                fields: vec![],
                docstring: None,
            }],
            non_exhaustive: false,
            docstring: None,
        }));
        items.insert(Metadata::Func(FnMetadata {
            module_path: module_path.to_owned(),
            name: function_name.to_owned(),
            orig_name: None,
            is_async: false,
            rust_async: false,
            rust_return_is_result: false,
            rust_stream_item_is_result: true,
            inputs: vec![],
            return_type: Some(Type::Stream {
                item_type: Box::new(Type::UInt32),
                error_type: Some(Box::new(stream_error_type)),
                is_send: true,
            }),
            throws: None,
            checksum: None,
            docstring: None,
        }));
        let mut ci = ComponentInterface::from_metadata(MetadataGroup {
            namespace: NamespaceMetadata {
                crate_name: module_path.to_owned(),
                name: module_path.to_owned(),
            },
            namespace_docstring: None,
            items,
        })
        .unwrap();
        ci.derive_ffi_funcs().unwrap();
        ci
    }

    fn config_with_module_name(module_name: &str) -> Config {
        let mut config = Config::default();
        config.module_name = Some(module_name.to_owned());
        config
    }

    // Only the second component has a lifecycle owner. Its methods must use
    // the stream runtime emitted in the first component's Swift source file.
    fn managed_stream_component() -> Component<Config> {
        let module = "second_component";
        let mut ci = output_stream_component(module, "second_stream", "SecondStreamError");
        let mut owner = uniffi_udl::parse_udl(
            "namespace second_component {}; interface Observer { [Async] void close(); };",
            module,
        )
        .unwrap();
        owner.add_item(Metadata::Method(uniffi_meta::MethodMetadata {
            module_path: module.into(),
            self_name: "Observer".into(),
            name: "observe".into(),
            orig_name: None,
            is_async: false,
            rust_async: false,
            rust_return_is_result: false,
            rust_stream_item_is_result: false,
            inputs: vec![],
            return_type: Some(Type::Stream {
                item_type: Box::new(Type::UInt32),
                error_type: None,
                is_send: true,
            }),
            throws: None,
            takes_self_by_arc: false,
            checksum: None,
            docstring: None,
        }));
        ci.add_metadata(owner).unwrap();
        ci.derive_ffi_funcs().unwrap();
        let root = toml::from_str(
            r#"
            [bindings.lifecycle]
            close_methods = { Observer = "close" }
            [bindings.swift]
            module_name = "SecondComponent"
        "#,
        )
        .unwrap();
        let config = parse_config(&ci, root).unwrap();
        Component { ci, config }
    }

    #[test]
    fn swift_stream_multi_component_generation_emits_shared_runtime_once_and_typechecks() {
        let tempdir = tempfile::tempdir().unwrap();
        let out_dir = Utf8PathBuf::from_path_buf(tempdir.path().to_path_buf()).unwrap();
        let mut components = vec![
            Component {
                ci: output_stream_component("first_component", "first_stream", "FirstStreamError"),
                config: config_with_module_name("FirstComponent"),
            },
            managed_stream_component(),
        ];

        write_component_bindings(&mut components, None, &out_dir, false).unwrap();

        let swiftc_version = Command::new("swiftc")
            .arg("--version")
            .output()
            .expect("swiftc is required for the multi-component stream typecheck");
        assert!(
            swiftc_version.status.success(),
            "swiftc --version failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&swiftc_version.stdout),
            String::from_utf8_lossy(&swiftc_version.stderr)
        );

        let modulemap_path = out_dir.join("combined.modulemap");
        let modulemap = [
            "FirstComponentFFI.modulemap",
            "SecondComponentFFI.modulemap",
        ]
        .into_iter()
        .map(|filename| std::fs::read_to_string(out_dir.join(filename)).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(&modulemap_path, modulemap).unwrap();

        let usage_path = out_dir.join("UseBothStreams.swift");
        std::fs::write(
            &usage_path,
            r#"
private func useBothStreamComponents(owner: any ObserverProtocol) async throws {
    let first: UniFfiStream<UInt32> = firstStream()
    let second: UniFfiStream<UInt32> = secondStream()
    let managed: UniFfiStream<UInt32> = try owner.observe()
    try await owner.close()
    _ = (first, second, managed)
}
"#,
        )
        .unwrap();

        let output = Command::new("swiftc")
            .arg("-emit-sil")
            .arg("-parse-as-library")
            .arg("-whole-module-optimization")
            .arg("-o")
            .arg(out_dir.join("bindings.sil"))
            .arg("-module-name")
            .arg("CombinedStreams")
            .arg("-swift-version")
            .arg("6")
            .arg("-strict-concurrency=complete")
            .arg("-warnings-as-errors")
            .arg("-I")
            .arg(&out_dir)
            .arg("-Xcc")
            .arg(format!("-fmodule-map-file={modulemap_path}"))
            .arg(out_dir.join("FirstComponent.swift"))
            .arg(out_dir.join("SecondComponent.swift"))
            .arg(&usage_path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "swiftc multi-component typecheck failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

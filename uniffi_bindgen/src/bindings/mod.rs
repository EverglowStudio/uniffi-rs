/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Generate foreign language bindings for a uniffi component.
//!
//! This module contains all the code for generating foreign language bindings,
//! along with some helpers for executing foreign language scripts or tests.

use std::fs;

use anyhow::{bail, Result};
use camino::Utf8PathBuf;

use crate::{BindgenLoader, BindgenPaths, GlobalConfig};
mod kotlin;
pub mod python;
mod ruby;
mod swift;
pub use kotlin::generate_kotlin_bindings;
pub use swift::{
    generate_swift_bindings, generate_swift_framework_bindings, SwiftBindingsOptions,
    SwiftFrameworkBindings,
};

#[cfg(feature = "bindgen-tests")]
pub use self::{
    kotlin::test as kotlin_test, python::test as python_test, ruby::test as ruby_test,
    swift::test as swift_test,
};

#[cfg(feature = "bindgen-tests")]
/// Mode for the `run_script` function defined for each language
#[derive(Clone, Debug)]
pub struct RunScriptOptions {
    pub show_compiler_messages: bool,
}

#[cfg(feature = "bindgen-tests")]
impl Default for RunScriptOptions {
    fn default() -> Self {
        Self {
            show_compiler_messages: true,
        }
    }
}

/// Generate bindings
///
/// This implements the default uniffi-bindgen command
pub fn generate(options: GenerateOptions) -> Result<()> {
    generate_with_bindgen_paths(options, BindgenPaths::default())
}

/// Generate bindings with custom bindgen paths.
pub fn generate_with_bindgen_paths(options: GenerateOptions, paths: BindgenPaths) -> Result<()> {
    generate_with_kotlin_package_override(options, paths, None)
}

fn binding_loader(options: &GenerateOptions, mut paths: BindgenPaths) -> Result<BindgenLoader> {
    let global_config = if let Some(path) = &options.config_override {
        let (config, crate_roots_layer) = GlobalConfig::from_file(path)?;
        if let Some(layer) = crate_roots_layer {
            paths.add_layer(layer);
        }
        config
    } else {
        GlobalConfig::default()
    };

    #[cfg(feature = "cargo-metadata")]
    paths.add_cargo_metadata_layer(crate::CargoMetadataOptions {
        no_deps: options.metadata_no_deps,
        all_features: options.all_features,
        no_default_features: options.no_default_features,
        features: options.features.clone(),
    })?;

    fs::create_dir_all(&options.out_dir)?;

    Ok(BindgenLoader::new(paths, global_config).with_target(options.target.clone()))
}

/// Generate bindings with an optional Kotlin package override for one Rust crate.
/// The override takes precedence over the crate and global configuration.
pub fn generate_with_kotlin_package_override(
    options: GenerateOptions,
    paths: BindgenPaths,
    kotlin_package: Option<(&str, &str)>,
) -> Result<()> {
    let loader = binding_loader(&options, paths)?;
    for language in options.languages.iter() {
        match language {
            TargetLanguage::Swift => {
                swift::generate(&loader, options.clone())?;
            }
            TargetLanguage::Kotlin => {
                kotlin::generate(&loader, options.clone(), kotlin_package)?;
            }
            TargetLanguage::Python => {
                python::generate(&loader, options.clone())?;
            }
            TargetLanguage::Ruby => {
                ruby::generate(&loader, options.clone())?;
            }
            TargetLanguage::Javascript => {
                bail!(
                    "TargetLanguage::Javascript is dispatched by the CLI layer, \
                     not by uniffi_bindgen::bindings::generate. \
                     Call `uniffi_bindgen_javascript::generate` directly."
                );
            }
        }
    }
    Ok(())
}

#[derive(Clone, Default)]
pub struct GenerateOptions {
    /// Languages to generate bindings for
    pub languages: Vec<TargetLanguage>,
    /// Path to the UDL, library file, or "src" to generate using Rust sources
    pub source: Utf8PathBuf,
    /// Features to enable when generating from Rust sources
    pub features: Vec<String>,
    /// Enable all features when generated from Rust sources
    pub all_features: bool,
    /// Don't auto-enable default features when generated from Rust sources
    pub no_default_features: bool,
    /// Target triple to use when generating from Rust sources
    pub target: Option<String>,
    /// Directory to write generated files.
    pub out_dir: Utf8PathBuf,
    /// Path to the config file to use, if None bindings generators will load
    /// `[crate-root]/uniffi.toml`
    pub config_override: Option<Utf8PathBuf>,
    /// Run the generated code through a source code formatter
    pub format: bool,
    /// Limit binding generate to a single crate
    pub crate_filter: Option<String>,
    /// Exclude dependencies when running "cargo metadata".
    /// This will mean external types may not be resolved if they are implemented in crates
    /// outside of this workspace.
    /// This can be used in environments when all types are in the namespace and fetching
    /// all sub-dependencies causes obscure platform specific problems.
    pub metadata_no_deps: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum TargetLanguage {
    Kotlin,
    Python,
    Ruby,
    Swift,
    /// First-class JavaScript/TypeScript target (multi-flavor: wasm + napi,
    /// with Electron preload/renderer). Implemented in the standalone
    /// `uniffi_bindgen_javascript` crate; the dispatch is done by the CLI
    /// layer rather than `generate_with_bindgen_paths` to avoid a circular
    /// dependency between `uniffi_bindgen` and the JS bindgen crate.
    Javascript,
}

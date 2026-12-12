/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Expose the prepared package at the boundary between native metadata
//! extraction and host compilation. The package never crosses processes.

use super::*;
use crate::cli::javascript::{host_feature_args, WASM_TARGET};
use serde_json::{json, Value};
use std::{fs, io};
use uniffi_bindgen::GlobalConfig;
use uniffi_bindgen_javascript::package::HostBuildSpec;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Action {
    Preview,
    Build,
}

pub(super) fn run(mut args: BuildArgs, action: Action) -> Result<()> {
    if args.target != [ArtifactTargetArg::Wasm] || !args.managed_layout {
        bail!("host plans require --managed-layout and a single --target wasm");
    }
    if args.source.is_some()
        || (action == Action::Preview && args.library_path.is_none())
        || args
            .library_path
            .as_ref()
            .is_some_and(|p| p.extension() == Some("udl") || p.as_str().starts_with("src:"))
    {
        bail!("use --library-path with a compiled library to preview a Wasm plan; --source is unsupported");
    }
    if matches!(
        args.wasm_bindgen_target,
        WasmBindgenTargetArg::NoModules | WasmBindgenTargetArg::Deno
    ) {
        bail!("unsupported Wasm post-link target");
    }
    let targets = expand_targets(&args.target)?;
    let layout = ManagedLayout::apply(&mut args, &targets)?.context("missing managed layout")?;
    validate_package_root_paths(&args)?;
    build_managed_package(args, targets, layout, Some(action))
}

type InputSnapshot = Vec<(Utf8PathBuf, Option<Vec<u8>>)>;

pub(super) struct Plan {
    json: Value,
    inputs: InputSnapshot,
}

impl Plan {
    pub(super) fn prepare(
        args: &BuildArgs,
        layout: &ManagedLayout,
        package: &GeneratedPackage,
        action: Action,
    ) -> Result<Self> {
        let spec = package.wasm_host_spec().context("missing Wasm host")?;
        let manifest = spec.crate_root.join("Cargo.toml");
        let host = args.package_root().join(&spec.crate_root);
        let metadata = host_metadata(args, spec, false)?;
        // A read-only preview has no continuation. Avoid reading a potentially
        // large explicit native library a second time just to discard it.
        let inputs = match action {
            Action::Build => snapshot_inputs(args, &metadata)?,
            Action::Preview => Vec::new(),
        };
        let json = json!({
            "schema_version": 1,
            "target": "wasm",
            "rust_target": WASM_TARGET,
            "profile": if args.release { "release" } else { "debug" },
            "package_dir": layout.package_dir,
            "manifest_path": args.manifest_path.canonicalize_utf8()?,
            "cargo_features": args.cargo_features,
            "config": args.config,
            "crate": args.crate_name,
            "metadata_no_deps": args.metadata_no_deps,
            "javascript_support_dir": args.javascript_support_dir,
            "wasm_bindgen_target": args.wasm_bindgen_target.to_possible_value().unwrap().get_name(),
            "wasm_platform_exports": package.normalized.api.resolved_config.wasm_platform_exports,
            "host_manifest_path": manifest,
            "host_manifest": fs::read_to_string(host.join("Cargo.toml"))?,
            "host_lock": fs::read_to_string(host.join("Cargo.lock"))?,
            "host_feature_args": host_feature_args(spec, &args.cargo_features),
            "host_metadata": metadata,
            "artifact": spec.native_artifact,
        });
        Ok(Self { json, inputs })
    }

    pub(super) fn emit(&self) -> Result<()> {
        let mut stdout = io::stdout().lock();
        serde_json::to_writer(&mut stdout, &self.json)?;
        writeln!(stdout)?;
        stdout.flush()?;
        Ok(())
    }

    pub(super) fn await_build(&self, args: &BuildArgs, package: &GeneratedPackage) -> Result<()> {
        let mut response = String::new();
        io::stdin().read_line(&mut response)?;
        if !matches!(response.as_str(), "build\n" | "build\r\n") {
            bail!("Wasm build cancelled: expected 'build' on stdin after the plan");
        }
        self.verify_inputs(args, package)
    }

    fn verify_inputs(&self, args: &BuildArgs, package: &GeneratedPackage) -> Result<()> {
        for (path, bytes) in &self.inputs {
            if &read_optional(path)? != bytes {
                bail!("Wasm plan input changed: {path}");
            }
        }
        if let Some(source) = &args.javascript_support_dir {
            let mut original = Vec::new();
            let mut staged = Vec::new();
            let destination = args.out_dir()?.join("support");
            collect_javascript_support(source, source, &mut original)?;
            collect_javascript_support(&destination, &destination, &mut staged)?;
            if original != staged {
                bail!("Wasm plan support sources changed: {source}");
            }
        }
        let root = args.package_root();
        for file in &package.files {
            if fs::read(root.join(&file.path))? != file.bytes {
                bail!("staged Wasm plan file changed: {}", file.path);
            }
        }
        let spec = package.wasm_host_spec().context("missing Wasm host")?;
        let lock = fs::read_to_string(root.join(&spec.crate_root).join("Cargo.lock"))?;
        if self.json["host_lock"] != lock {
            bail!("staged Wasm host lock changed");
        }
        Ok(())
    }

    pub(super) fn verify(&self, args: &BuildArgs, package: &GeneratedPackage) -> Result<()> {
        self.verify_inputs(args, package)?;
        let spec = package.wasm_host_spec().context("missing Wasm host")?;
        if host_metadata(args, spec, true)? != self.json["host_metadata"] {
            bail!("Wasm dependency graph changed during the build");
        }
        if fs::metadata(args.package_root().join(&spec.native_artifact))?.len() == 0 {
            bail!("Wasm post-link produced an empty artifact");
        }
        Ok(())
    }
}

fn snapshot_inputs(args: &BuildArgs, metadata: &Value) -> Result<InputSnapshot> {
    let mut inputs = Vec::new();
    for path in args.config.iter().chain(&args.library_path) {
        inputs.push((path.clone(), Some(fs::read(path)?)));
    }
    // Explicit crate roots take precedence over Cargo's manifest directories.
    if let Some(config) = &args.config {
        if let (_, Some(roots)) = GlobalConfig::from_file(config)? {
            for (name, path) in roots.config_paths() {
                if args
                    .crate_name
                    .as_deref()
                    .is_none_or(|filter| filter == name)
                {
                    inputs.push((path.clone(), read_optional(&path)?));
                }
            }
        }
    }
    for dependency in metadata["packages"]
        .as_array()
        .context("missing host packages")?
    {
        if dependency["source"].is_null() && dependency["id"] != HOST_ID {
            let manifest = Utf8Path::new(
                dependency["manifest_path"]
                    .as_str()
                    .context("missing dependency manifest")?,
            );
            inputs.push((manifest.to_owned(), Some(fs::read(manifest)?)));
            let config = manifest.with_file_name("uniffi.toml");
            inputs.push((config.clone(), read_optional(&config)?));
        }
    }
    Ok(inputs)
}

fn read_optional(path: &Utf8Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading Wasm plan input {path}")),
    }
}

const HOST_ID: &str = "<generated-host>";

fn host_metadata(args: &BuildArgs, spec: &HostBuildSpec, locked: bool) -> Result<Value> {
    let manifest = args
        .package_root()
        .join(&spec.crate_root)
        .join("Cargo.toml");
    let mut command = MetadataCommand::new()
        .cargo_path(&args.cargo_bin)
        .manifest_path(manifest)
        .cargo_command();
    command
        .args(["--filter-platform", WASM_TARGET])
        .args(host_feature_args(spec, &args.cargo_features));
    if locked {
        command.arg("--locked");
    }
    let output = command
        .output()
        .context("running Wasm host cargo metadata")?;
    if !output.status.success() {
        bail!(
            "resolving Wasm host failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    canonical_graph(serde_json::from_slice(&output.stdout)?, &spec.crate_root)
}

// Keep Cargo's format-1 node shape (including null normal dependency kinds).
// Only the generated workspace has a random path. Retain all dependency IDs,
// aliases, target predicates and resolved features for receipt comparisons.
fn canonical_graph(mut data: Value, host: &Utf8Path) -> Result<Value> {
    let root = data["resolve"]["root"]
        .as_str()
        .context("no Cargo resolve root")?
        .to_owned();
    let mut packages = Vec::new();
    for package in data["packages"].as_array().context("no Cargo packages")? {
        let mut item = json!({
            "id": package["id"], "name": package["name"], "version": package["version"],
            "manifest_path": package["manifest_path"], "source": package["source"],
        });
        if item["id"] == root {
            item["id"] = json!(HOST_ID);
            item["manifest_path"] = json!(host.join("Cargo.toml"));
        }
        packages.push(item);
    }
    packages.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let nodes = data["resolve"]["nodes"]
        .as_array_mut()
        .context("no Cargo resolve nodes")?;
    for node in nodes.iter_mut() {
        if node["id"] == root {
            node["id"] = json!(HOST_ID);
        }
        for dep in node["deps"]
            .as_array_mut()
            .context("no Cargo dependency edges")?
        {
            let kinds = dep["dep_kinds"]
                .as_array_mut()
                .context("no Cargo dependency kinds")?;
            kinds.sort_by_cached_key(Value::to_string);
            kinds.dedup();
        }
    }
    nodes.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(json!({"packages": packages, "resolve": {"root": HOST_ID, "nodes": nodes}}))
}

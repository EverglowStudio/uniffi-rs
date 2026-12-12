/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use std::{
    collections::HashSet,
    process::Command,
    sync::{Arc, OnceLock},
};

use syn::{
    parse::ParseStream, punctuated::Punctuated, spanned::Spanned, Attribute, Expr, Lit, LitBool,
    Meta, Token,
};

use crate::Triple;

/// Compilation environment for one crate. The compiler's target configuration is shared
/// across the crates in a parser, while Cargo features belong to each individual crate.
#[derive(Clone)]
pub struct CompileEnv {
    target: Triple,
    target_cfg: Arc<OnceLock<anyhow::Result<HashSet<String>>>>,
    features: Vec<String>,
}

impl CompileEnv {
    pub fn new(target: Triple, features: Vec<String>) -> Self {
        Self {
            target,
            target_cfg: Default::default(),
            features,
        }
    }

    pub(crate) fn with_features(&self, features: Vec<String>) -> Self {
        Self {
            features,
            ..self.clone()
        }
    }

    #[cfg(test)]
    pub fn new_for_test() -> Self {
        Self::new(Triple::unknown(), vec![])
    }

    /// Actual target architecture, independent of optional runtime features.
    pub fn is_wasm(&self) -> bool {
        matches!(
            self.target.architecture,
            target_lexicon::Architecture::Wasm32 | target_lexicon::Architecture::Wasm64
        )
    }

    /// Mirrors the canonical stream transport's cfg in uniffi_core.
    pub fn stream_transport_is_send(&self) -> bool {
        !(self.target.architecture == target_lexicon::Architecture::Wasm32
            && self
                .features
                .iter()
                .any(|f| f == "wasm-unstable-single-threaded"))
    }

    pub fn should_parse_item(&self, attrs: &[Attribute]) -> syn::Result<bool> {
        if !attrs
            .iter()
            .any(|a| a.path().is_ident("cfg") || a.path().is_ident("cfg_attr"))
        {
            return Ok(true);
        }
        self.parse_attrs(attrs).map(|metas| metas.is_some())
    }

    /// Expand active `cfg_attr`s recursively, including those that introduce another `cfg`.
    pub fn parse_attrs(&self, attrs: &[Attribute]) -> syn::Result<Option<Vec<Meta>>> {
        let mut metas = vec![];
        let mut enabled = true;
        for attr in attrs {
            enabled &= self.apply_attr(&attr.meta, &mut metas)?;
        }
        Ok(enabled.then_some(metas))
    }

    fn apply_attr(&self, meta: &Meta, metas: &mut Vec<Meta>) -> syn::Result<bool> {
        if meta.path().is_ident("cfg") {
            return meta
                .require_list()?
                .parse_args_with(|input: ParseStream| self.single_predicate(input));
        }
        if meta.path().is_ident("cfg_attr") {
            let (enabled, attrs) = meta.require_list()?.parse_args_with(|input: ParseStream| {
                let enabled = self.predicate(input)?;
                input.parse::<Token![,]>()?;
                Ok((
                    enabled,
                    Punctuated::<Meta, Token![,]>::parse_terminated(input)?,
                ))
            })?;
            if enabled {
                let mut keep = true;
                for child in attrs {
                    keep &= self.apply_attr(&child, metas)?;
                }
                return Ok(keep);
            }
        } else {
            metas.push(meta.clone());
        }
        Ok(true)
    }

    fn single_predicate(&self, input: ParseStream<'_>) -> syn::Result<bool> {
        let enabled = self.predicate(input)?;
        input.parse::<Option<Token![,]>>()?;
        Ok(enabled)
    }

    fn predicate(&self, input: ParseStream<'_>) -> syn::Result<bool> {
        if input.peek(LitBool) {
            return Ok(input.parse::<LitBool>()?.value);
        }
        let meta: Meta = input.parse()?;
        let key = meta.path().require_ident()?.to_string();
        match key.as_str() {
            "all" | "any" => meta
                .require_list()?
                .parse_args_with(|children: ParseStream| {
                    let all = key == "all";
                    let mut matched = all;
                    while !children.is_empty() {
                        // Inspect every branch so an unsupported predicate cannot be hidden by
                        // short-circuiting.
                        let child = self.predicate(children)?;
                        matched = if all {
                            matched && child
                        } else {
                            matched || child
                        };
                        if !children.is_empty() {
                            children.parse::<Token![,]>()?;
                        }
                    }
                    Ok(matched)
                }),
            "not" => meta.require_list()?.parse_args_with(|child: ParseStream| {
                self.single_predicate(child).map(|enabled| !enabled)
            }),
            "feature" => Ok(self.features.contains(&parse_meta_str(&meta)?)),
            "test" | "doc" | "doctest" if matches!(meta, Meta::Path(_)) => Ok(false),
            "unix" | "windows" if matches!(meta, Meta::Path(_)) => {
                Ok(self.target_cfg(&meta)?.contains(&key))
            }
            "target_abi"
            | "target_arch"
            | "target_endian"
            | "target_env"
            | "target_family"
            | "target_feature"
            | "target_has_atomic"
            | "target_has_atomic_primitive_alignment"
            | "target_os"
            | "target_pointer_width"
            | "target_vendor" => {
                let value = parse_meta_str(&meta)?;
                Ok(self
                    .target_cfg(&meta)?
                    .contains(&format!("{key}={value:?}")))
            }
            _ => Err(syn::Error::new(
                meta.span(),
                format!("unsupported cfg predicate `{key}`"),
            )),
        }
    }

    // LLVM triple components do not necessarily match Rust cfg values (e.g. darwin vs macos,
    // or i686 vs x86). Ask the same compiler Cargo uses, without compiling a target artifact.
    fn target_cfg(&self, meta: &Meta) -> syn::Result<&HashSet<String>> {
        self.target_cfg
            .get_or_init(|| rustc_cfg(&self.target))
            .as_ref()
            .map_err(|e| {
                syn::Error::new(
                    meta.span(),
                    format!("rustc --print cfg failed for {}: {e}", self.target),
                )
            })
    }
}

fn rustc_cfg(target: &Triple) -> anyhow::Result<HashSet<String>> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(rustc)
        .args(["--print", "cfg", "--target", &target.to_string()])
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cfg = String::from_utf8(output.stdout)?;
    anyhow::ensure!(
        cfg.lines().any(|line| line.starts_with("target_arch=")),
        "missing target_arch"
    );
    Ok(cfg.lines().map(str::to_owned).collect())
}

pub(crate) fn parse_meta_str(meta: &Meta) -> syn::Result<String> {
    match &meta.require_name_value()?.value {
        Expr::Lit(e) => match &e.lit {
            Lit::Str(s) => Ok(s.value()),
            l => Err(syn::Error::new(l.span(), "expected string literal")),
        },
        v => Err(syn::Error::new(v.span(), "expected string literal")),
    }
}

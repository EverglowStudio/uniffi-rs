/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use camino::{Utf8Path, Utf8PathBuf};
use syn::{ext::IdentExt, Ident, Meta};
use uniffi_meta::{Metadata, MetadataGroup};

use crate::{
    attrs::extract_docstring,
    compile_env::parse_meta_str,
    files::{read_to_string, FileId},
    macros, parse_use,
    paths::LookupCache,
    CompileEnv, Error,
    ErrorKind::*,
    Ir, Item, RPath, Result, TraitImpl, Visibility,
};

#[derive(Debug)]
pub struct Module {
    pub source: FileId,
    pub vis: Visibility,
    pub crate_root: Utf8PathBuf,
    // Names of all ancestor modules, excluding the crate root, plus this module.
    pub module_names: Vec<String>,
    pub ident: Ident,
    pub docstring: Option<String>,
    pub items: Vec<Item>,
    pub id: usize,
    pub udl_name: Option<String>,
    pub metadata_from_udl: Vec<uniffi_meta::Metadata>,
}

// In foo.rs, #[path] is relative to the containing directory but conventional
// children live under foo/. Crate roots, mod.rs and #[path] files use one directory.
struct ModuleDirs<'a> {
    explicit: &'a Utf8Path,
    conventional: &'a Utf8Path,
}

impl ModuleDirs<'_> {
    fn explicit_path(&self, metas: &[Meta]) -> syn::Result<Option<Utf8PathBuf>> {
        let mut paths = metas.iter().filter(|m| m.path().is_ident("path"));
        let Some(meta) = paths.next() else {
            return Ok(None);
        };
        if let Some(duplicate) = paths.next() {
            return Err(syn::Error::new_spanned(
                duplicate,
                "multiple active `path` attributes",
            ));
        }
        Ok(Some(self.explicit.join(parse_meta_str(meta)?)))
    }
}

impl Module {
    pub fn new_crate_root(ident: Ident, file_path: &Utf8Path, env: &CompileEnv) -> Result<Self> {
        let crate_root = file_path
            .parent()
            .ok_or_else(|| Error::new_without_location(InvalidPath(file_path.to_path_buf())))?;
        let (file_id, content) = read_to_string(file_path)?;
        let file = parse_file(file_id, content)?;
        let mut module = Self::empty(
            ident,
            file_id,
            Visibility::Public,
            vec![],
            crate_root.to_owned(),
        )?;
        let dirs = ModuleDirs {
            explicit: crate_root,
            conventional: crate_root,
        };
        module.add_file(file, env, &dirs, &mut vec![canonical_path(file_path)?])?;
        Ok(module)
    }

    pub fn empty(
        ident: Ident,
        source: FileId,
        vis: Visibility,
        module_names: Vec<String>,
        crate_root: Utf8PathBuf,
    ) -> Result<Self> {
        static ID_GENERATOR: AtomicUsize = AtomicUsize::new(0);

        Ok(Self {
            source,
            vis,
            crate_root,
            module_names,
            ident,
            docstring: None,
            items: vec![],
            id: ID_GENERATOR.fetch_add(1, Ordering::Relaxed),
            udl_name: None,
            metadata_from_udl: vec![],
        })
    }

    fn add_file(
        &mut self,
        file: syn::File,
        env: &CompileEnv,
        dirs: &ModuleDirs<'_>,
        ancestors: &mut Vec<PathBuf>,
    ) -> Result<()> {
        if let Some(metas) = env
            .parse_attrs(&file.attrs)
            .map_err(|e| Error::new_syn(self.source, e))?
        {
            self.add_items(metas, file.items, env, dirs, ancestors)?;
        }
        Ok(())
    }

    fn add_items(
        &mut self,
        metas: Vec<Meta>,
        syn_items: Vec<syn::Item>,
        env: &CompileEnv,
        dirs: &ModuleDirs<'_>,
        ancestors: &mut Vec<PathBuf>,
    ) -> Result<()> {
        for meta in metas {
            extract_docstring(&mut self.docstring, &meta);
        }
        for item in syn_items {
            if let syn::Item::Mod(submod) = item {
                let Some(metas) = env
                    .parse_attrs(&submod.attrs)
                    .map_err(|e| Error::new_syn(self.source, e))?
                else {
                    continue;
                };
                let child = self.new_child(submod, metas, env, dirs, ancestors)?;
                self.items.push(Item::Module(child));
            } else {
                self.parse_non_module_item(item, env)
                    .map_err(|e| Error::new_syn(self.source, e))?;
            }
        }
        Ok(())
    }

    fn new_child(
        &self,
        submod: syn::ItemMod,
        metas: Vec<Meta>,
        env: &CompileEnv,
        dirs: &ModuleDirs<'_>,
        ancestors: &mut Vec<PathBuf>,
    ) -> Result<Self> {
        let explicit = dirs
            .explicit_path(&metas)
            .map_err(|e| Error::new_syn(self.source, e))?;
        let ident = submod.ident;
        let mut names = self.module_names.clone();
        names.push(ident.to_string());
        let conventional = dirs.conventional.join(ident.unraw().to_string());
        let vis = submod.vis.into();
        if let Some((_, items)) = submod.content {
            let dir = explicit.unwrap_or(conventional);
            let dirs = ModuleDirs {
                explicit: &dir,
                conventional: &dir,
            };
            let mut child = Self::empty(ident, self.source, vis, names, self.crate_root.clone())?;
            child.add_items(metas, items, env, &dirs, ancestors)?;
            return Ok(child);
        }

        let path = if let Some(path) = &explicit {
            path.clone()
        } else {
            let flat = conventional.with_extension("rs");
            let nested = conventional.join("mod.rs");
            match (flat.exists(), nested.exists()) {
                (true, false) => flat,
                (false, true) => nested,
                (false, false) => {
                    return Err(Error::new(
                        self.source,
                        ident.span(),
                        SynError(format!(
                            "module file not found: expected {flat} or {nested}"
                        )),
                    ))
                }
                (true, true) => {
                    return Err(Error::new(
                        self.source,
                        ident.span(),
                        SynError(format!("ambiguous module files: {flat} and {nested}")),
                    ))
                }
            }
        };
        let canonical = canonical_path(&path)?;
        if ancestors.contains(&canonical) {
            return Err(Error::new(self.source, ident.span(), CycleDetected));
        }
        let (file_id, content) = read_to_string(&path)?;
        let file = parse_file(file_id, content)?;
        let parent = path
            .parent()
            .ok_or_else(|| Error::new_without_location(InvalidPath(path.clone())))?;
        let dirs = ModuleDirs {
            explicit: parent,
            conventional: if explicit.is_some() {
                parent
            } else {
                &conventional
            },
        };
        let mut child = Self::empty(ident, file_id, vis, names, self.crate_root.clone())?;
        ancestors.push(canonical);
        child.add_file(file, env, &dirs, ancestors)?;
        ancestors.pop();
        Ok(child)
    }

    pub fn remove_unresolved_items(&mut self) -> Vec<syn::Item> {
        let mut unparsed = vec![];
        self.items = std::mem::take(&mut self.items)
            .into_iter()
            .filter_map(|item| match item {
                Item::Unresolved(i) => {
                    unparsed.push(i);
                    None
                }
                _ => Some(item),
            })
            .collect();
        unparsed
    }

    fn parse_non_module_item(&mut self, item: syn::Item, env: &CompileEnv) -> syn::Result<()> {
        // These items participate in name resolution even without a UniFFI attribute.
        // Exclude inactive definitions before they can shadow an active type or import.
        let attrs: &[syn::Attribute] = match &item {
            syn::Item::Struct(i) => &i.attrs,
            syn::Item::Enum(i) => &i.attrs,
            syn::Item::Impl(i) => &i.attrs,
            syn::Item::Macro(i) => &i.attrs,
            syn::Item::Type(i) => &i.attrs,
            syn::Item::Use(i) => &i.attrs,
            _ => &[],
        };
        if !env.should_parse_item(attrs)? {
            return Ok(());
        }
        match item {
            syn::Item::Fn(_)
            | syn::Item::Struct(_)
            | syn::Item::Enum(_)
            | syn::Item::Trait(_)
            | syn::Item::Impl(_) => self.items.push(Item::Unresolved(item)),
            syn::Item::Macro(ref item_macro) => {
                if let Some(udl_name) = macros::parse_include_scaffolding(&item_macro.mac)? {
                    self.udl_name = Some(udl_name.value());
                } else {
                    self.items.push(Item::Unresolved(item));
                }
            }
            syn::Item::Type(ty) => self.items.push(Item::Type(ty)),
            syn::Item::Use(use_) => self.items.extend(parse_use(use_)?),
            _ => (),
        }
        Ok(())
    }

    pub fn lookup_udl_item(&self, ident: &Ident) -> Option<&Item> {
        let ident = ident.unraw();
        self.items.iter().find(|i| match i {
            Item::Udl(ty) => match ty.name() {
                Some(n) => ident == n,
                None => false,
            },
            _ => false,
        })
    }

    pub fn create_metadata<'ir>(
        &'ir self,
        ir: &'ir Ir,
        cache: &mut LookupCache<'ir>,
        module_path: &mut RPath<'ir>,
        metadata: &mut MetadataGroup,
    ) -> Result<()> {
        for item in self.items.iter() {
            match item {
                Item::Fn(f) => {
                    let meta = f.fn_metadata(ir, cache, module_path.append_child(item))?;
                    metadata.items.extend(f.attrs.callback_metadata(
                        module_path,
                        uniffi_meta::CallbackOperationKind::Function,
                        None,
                        &meta.name,
                    ));
                    metadata.items.insert(meta.into());
                }
                Item::Record(rec) => {
                    let meta = rec.record_metadata(ir, cache, module_path.append_child(item))?;
                    metadata.items.extend(
                        rec.attrs
                            .utraits
                            .uniffi_trait_method_metadata(
                                module_path,
                                uniffi_meta::Type::Record {
                                    module_path: meta.module_path.clone(),
                                    name: meta.name.clone(),
                                },
                            )?
                            .into_iter()
                            .map(Metadata::from),
                    );
                    metadata.items.insert(meta.into());
                }
                Item::Enum(en) => {
                    let meta = en.enum_metadata(ir, cache, module_path.append_child(item))?;
                    metadata.items.extend(
                        en.attrs
                            .utraits
                            .uniffi_trait_method_metadata(
                                module_path,
                                uniffi_meta::Type::Enum {
                                    module_path: meta.module_path.clone(),
                                    name: meta.name.clone(),
                                },
                            )?
                            .into_iter()
                            .map(Metadata::from),
                    );
                    metadata.items.insert(meta.into());
                }
                Item::Object(o) => {
                    let meta = o.obj_metadata(ir, cache, module_path.append_child(item))?;
                    if o.attrs.local {
                        metadata.items.insert(uniffi_meta::MethodMetadata {
                            module_path: meta.module_path.clone(),
                            self_name: meta.name.clone(),
                            name: "close".into(),
                            orig_name: None,
                            is_async: true,
                            rust_async: true,
                            rust_return_is_result: false,
                            rust_stream_item_is_result: false,
                            takes_self_by_arc: false,
                            inputs: vec![],
                            return_type: None,
                            throws: None,
                            checksum: None,
                            docstring: Some("Cancel this local object's calls and wait for owner cleanup and destruction.".into()),
                        }.into());
                    }
                    metadata.items.extend(
                        o.attrs
                            .utraits
                            .uniffi_trait_method_metadata(
                                module_path,
                                uniffi_meta::Type::Object {
                                    module_path: meta.module_path.clone(),
                                    name: meta.name.clone(),
                                    imp: meta.imp,
                                },
                            )?
                            .into_iter()
                            .map(Metadata::from),
                    );
                    metadata.items.insert(meta.into());
                }
                Item::Impl(imp) => {
                    metadata
                        .items
                        .extend(imp.impl_metadata(ir, cache, module_path)?)
                }
                Item::Trait(tr) => {
                    metadata.items.extend(tr.trait_metadata(
                        ir,
                        cache,
                        module_path.append_child(item),
                    )?);
                }
                Item::CustomType(custom_type) => {
                    metadata.items.insert(
                        custom_type
                            .custom_type_metadata(ir, cache, module_path.append_child(item))?
                            .into(),
                    );
                }
                Item::Module(submod) => {
                    module_path.push(item);
                    submod.create_metadata(ir, cache, module_path, metadata)?;
                    module_path.pop();
                }
                Item::UnresolvedImpl(imp) => {
                    if let Ok(Some(TraitImpl::FromUnexpectedUniffiCallbackError { ty })) =
                        module_path.resolve_trait_impl(ir, cache, imp)
                    {
                        metadata.items.insert(
                            uniffi_meta::FromUnexpectedCallbackErrorImplMetadata { ty: ty.clone() }
                                .into(),
                        );
                    }
                }
                _ => (),
            }
        }
        metadata.items.extend(self.metadata_from_udl.clone());
        Ok(())
    }
}

fn canonical_path(path: &Utf8Path) -> Result<PathBuf> {
    path.canonicalize()
        .map_err(|e| Error::new_without_location(ReadError(path.to_path_buf(), e.to_string())))
}

fn parse_file(file_id: FileId, content: &str) -> Result<syn::File> {
    syn::parse_file(content).map_err(|e| Error::new(file_id, e.span(), SynError(e.to_string())))
}

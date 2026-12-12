/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use syn::{punctuated::Punctuated, Attribute, FnArg, ItemFn, LitStr, Meta, Signature, Token};
use uniffi_meta::{
    CallbackContract, CallbackOperationKind, CallbackUseSiteMetadata, CallbackValuePath, Metadata,
};

use crate::{
    attrs::{
        callbacks::parse_callback, extract_docstring, meta_is_uniffi_export,
        meta_matches_uniffi_attr, DefaultMap,
    },
    paths::LookupCache,
    CompileEnv, Ir, RPath,
};

/// Free functions, methods (including trait methods), and constructors all use the
/// proc macro's `ExportFnArgs` grammar.
#[derive(Clone, Default)]
pub struct CallableAttributes {
    pub defaults: DefaultMap,
    pub name: Option<String>,
    pub docstring: Option<String>,
    pub async_runtime: Option<LitStr>,
    pub(crate) constructor: bool,
    callbacks: Vec<(CallbackValuePath, CallbackContract)>,
}

impl CallableAttributes {
    pub fn parse_function<'ir>(
        ir: &'ir Ir,
        cache: &mut LookupCache<'ir>,
        module_path: &RPath<'ir>,
        env: &CompileEnv,
        function: &ItemFn,
    ) -> syn::Result<Option<Self>> {
        let Some(metas) = env.parse_attrs(&function.attrs)? else {
            return Ok(None);
        };
        let mut parsed = Self::default();
        let mut exported = false;
        for meta in metas {
            if meta_is_uniffi_export(module_path, ir, cache, &meta) {
                check_parameters(env, &function.sig)?;
                parsed.parse_args(&meta, &function.sig)?;
                exported = true;
            } else {
                extract_docstring(&mut parsed.docstring, &meta);
            }
        }
        Ok(exported.then_some(parsed))
    }

    pub fn parse_member(
        env: &CompileEnv,
        attrs: &[Attribute],
        sig: &Signature,
    ) -> syn::Result<Option<Self>> {
        if !env.should_parse_item(attrs)? {
            return Ok(None);
        }
        check_parameters(env, sig)?;
        let mut parsed = Self::default();
        for attr in attrs {
            if attr.path().is_ident("cfg_attr") {
                // The enclosing export macro sees raw member attributes. Its
                // ExportedImplFnAttributes recognizes only bare paths in cfg_attr,
                // never arguments such as method(name = ..., callback(...)).
                if let Ok(nested) =
                    attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                {
                    for meta in nested {
                        if matches!(meta, Meta::Path(_)) {
                            parsed.member_attr(&meta, sig)?;
                        }
                    }
                }
            } else {
                parsed.member_attr(&attr.meta, sig)?;
            }
        }
        // Members of an exported impl or trait are methods unless marked as constructors.
        Ok(Some(parsed))
    }

    fn member_attr(&mut self, meta: &Meta, sig: &Signature) -> syn::Result<()> {
        let constructor = meta_matches_uniffi_attr(meta, "constructor");
        if constructor || meta_matches_uniffi_attr(meta, "method") {
            if self.constructor {
                return Err(syn::Error::new_spanned(
                    meta,
                    "conflicting constructor/method attributes",
                ));
            }
            // Like ExportedImplFnAttributes, use the arguments of the last marker.
            *self = Self {
                constructor,
                docstring: self.docstring.take(),
                ..Self::default()
            };
            self.parse_args(meta, sig)?;
        } else {
            extract_docstring(&mut self.docstring, meta);
        }
        Ok(())
    }

    fn parse_args(&mut self, attr: &Meta, sig: &Signature) -> syn::Result<()> {
        let Meta::List(list) = attr else {
            return Ok(());
        };
        list.parse_nested_meta(|meta| {
            if meta.path.is_ident("default") {
                self.defaults.parse(meta)
            } else if meta.path.is_ident("name") {
                self.name = Some(meta.value()?.parse::<LitStr>()?.value());
                Ok(())
            } else if meta.path.is_ident("async_runtime") {
                self.async_runtime = Some(meta.value()?.parse()?);
                Ok(())
            } else if meta.path.is_ident("callback") {
                let (path, contract) = parse_callback(&meta, sig)?;
                if self.callbacks.iter().any(|(p, _)| p == &path) {
                    return Err(meta.error(format!("duplicate callback contract path `{path}`")));
                }
                self.callbacks.push((path, contract));
                Ok(())
            } else {
                Err(meta.error("Invalid attribute"))
            }
        })
    }

    pub(crate) fn callback_metadata<'a>(
        &'a self,
        module_path: &'a RPath<'_>,
        operation_kind: CallbackOperationKind,
        owner: Option<&'a str>,
        operation_name: &'a str,
    ) -> impl Iterator<Item = Metadata> + 'a {
        self.callbacks.iter().map(move |(path, contract)| {
            CallbackUseSiteMetadata {
                module_path: module_path.path_string(),
                operation_kind,
                owner: owner.map(str::to_owned),
                operation_name: operation_name.to_owned(),
                path: path.clone(),
                contract: *contract,
            }
            .into()
        })
    }
}

// The export macro counts parameters before nested cfg expansion. Silently removing
// one here would change all subsequent callback argument indices.
fn check_parameters(env: &CompileEnv, sig: &Signature) -> syn::Result<()> {
    for arg in &sig.inputs {
        let attrs = match arg {
            FnArg::Receiver(receiver) => &receiver.attrs,
            FnArg::Typed(arg) => &arg.attrs,
        };
        if !env.should_parse_item(attrs)? {
            return Err(syn::Error::new_spanned(
                arg,
                "conditional omission of exported parameters is unsupported",
            ));
        }
    }
    Ok(())
}

/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use syn::{meta::ParseNestedMeta, Ident, LitStr, Signature};
use uniffi_meta::{
    CallbackContract, CallbackReentrancy, CallbackRetention, CallbackThreading, CallbackValuePath,
    CallbackValuePathSegment as Segment,
};

// Mirror uniffi_macros::fnsig::callback_metadata_items. Resolving a path to a callback
// type is a separate frontend step, just as it is for metadata read from a library.
pub(super) fn parse_callback(
    meta: &ParseNestedMeta<'_>,
    sig: &Signature,
) -> syn::Result<(CallbackValuePath, CallbackContract)> {
    let mut path = None;
    let mut retention = None;
    let mut threading = None;
    let mut reentrancy = None;
    meta.parse_nested_meta(|field| {
        let input = field.value()?;
        let value = if input.peek(LitStr) {
            input.parse::<LitStr>()?.value()
        } else {
            input.parse::<Ident>()?.to_string()
        };
        match field.path.require_ident()?.to_string().as_str() {
            "path" => path = Some(parse_path(&field, &value, sig)?),
            "retention" => {
                retention = Some(match value.as_str() {
                    "scoped" => CallbackRetention::Scoped,
                    "retained" => CallbackRetention::Retained,
                    _ => return Err(field.error(format!("invalid callback retention `{value}`"))),
                })
            }
            "threading" => {
                threading = Some(match value.as_str() {
                    "calling_thread" => CallbackThreading::CallingThread,
                    "may_cross_thread" => CallbackThreading::MayCrossThread,
                    _ => return Err(field.error(format!("invalid callback threading `{value}`"))),
                })
            }
            "reentrancy" => {
                reentrancy = Some(match value.as_str() {
                    "forbidden" => CallbackReentrancy::Forbidden,
                    "allowed" => CallbackReentrancy::Allowed,
                    _ => return Err(field.error(format!("invalid callback reentrancy `{value}`"))),
                })
            }
            _ => return Err(field.error("unknown callback contract field")),
        }
        Ok(())
    })?;
    let missing = |field| meta.error(format!("callback contract requires `{field}`"));
    Ok((
        path.ok_or_else(|| missing("path"))?,
        CallbackContract {
            retention: retention.ok_or_else(|| missing("retention"))?,
            threading: threading.ok_or_else(|| missing("threading"))?,
            reentrancy: reentrancy.ok_or_else(|| missing("reentrancy"))?,
        },
    ))
}

fn parse_path(
    field: &ParseNestedMeta<'_>,
    path: &str,
    sig: &Signature,
) -> syn::Result<CallbackValuePath> {
    if path.is_empty() {
        return Err(field.error("callback contract path is empty"));
    }
    let mut segments = vec![];
    for segment in path.split('.') {
        let parsed = match segment {
            "return" => Segment::Return,
            "item" => Segment::SequenceItem,
            "set-item" => Segment::SetItem,
            "key" => Segment::MapKey,
            "value" => Segment::MapValue,
            _ => match segment.strip_suffix(']').and_then(|s| s.split_once('[')) {
                Some(("argument", index)) => Segment::Argument(index.parse().map_err(|_| {
                    field.error(format!("invalid callback argument index `{index}`"))
                })?),
                Some((kind @ ("field" | "variant"), name)) => {
                    if name.is_empty() || name.len() > u8::MAX as usize {
                        return Err(
                            field.error("callback contract path names must contain 1 to 255 bytes")
                        );
                    }
                    if kind == "field" {
                        Segment::Field(name.to_owned())
                    } else {
                        Segment::Variant(name.to_owned())
                    }
                }
                _ => {
                    return Err(field.error(format!(
                        "invalid callback contract path segment `{segment}`"
                    )))
                }
            },
        };
        segments.push(parsed);
    }
    if segments.len() > u8::MAX as usize {
        return Err(field.error("callback contract paths are limited to 255 segments"));
    }
    match segments[0] {
        Segment::Argument(index) => {
            let arg_count = sig.inputs.len() - usize::from(sig.receiver().is_some());
            if index as usize >= arg_count {
                return Err(field.error(format!(
                    "callback contract argument index {index} is out of range"
                )));
            }
        }
        Segment::Return => {}
        _ => {
            return Err(
                field.error("callback contract path must start with `argument[index]` or `return`")
            )
        }
    }
    Ok(CallbackValuePath(segments))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{attrs::CallableAttributes, CompileEnv};
    use quote::quote;
    use syn::parse_quote;

    fn member(args: proc_macro2::TokenStream) -> syn::Result<CallableAttributes> {
        let attr = parse_quote!(#[uniffi::method(#args)]);
        let sig = parse_quote!(fn run(&self, reply: Arc<dyn Reply>));
        Ok(CallableAttributes::parse_member(&CompileEnv::new_for_test(), &[attr], &sig)?.unwrap())
    }

    #[test]
    fn rejects_incomplete_or_invalid_contracts() {
        let contract = quote!(
            path = "argument[0]",
            retention = scoped,
            threading = calling_thread,
            reentrancy = forbidden
        );
        for (args, expected) in [
            (
                quote!(callback(#contract, lifetime = scoped)),
                "unknown callback contract field",
            ),
            (
                quote!(callback(path = "argument[0]")),
                "requires `retention`",
            ),
            (quote!(callback(retention = scoped)), "requires `path`"),
            (
                quote!(callback(retention = borrowed)),
                "invalid callback retention",
            ),
            (
                quote!(callback(threading = any)),
                "invalid callback threading",
            ),
            (
                quote!(callback(reentrancy = "never")),
                "invalid callback reentrancy",
            ),
            (
                quote!(callback(#contract), callback(#contract)),
                "duplicate callback contract path",
            ),
        ] {
            let err = member(args).err().expect("expected a diagnostic");
            assert!(err.to_string().contains(expected), "{err}");
        }
        for (path, expected) in [
            ("", "path is empty"),
            ("field[reply]", "must start with"),
            ("argument[1]", "index 1 is out of range"),
            ("argument[-1]", "invalid callback argument index"),
            ("return.field[]", "1 to 255 bytes"),
            (
                "argument[0].other",
                "invalid callback contract path segment",
            ),
            (
                &format!("return{}", ".item".repeat(255)),
                "limited to 255 segments",
            ),
        ] {
            let contract = quote!(callback(
                path = #path, retention = retained, threading = may_cross_thread, reentrancy = allowed
            ));
            let err = member(contract).err().expect("expected a diagnostic");
            assert!(err.to_string().contains(expected), "{path}: {err}");
        }
    }

    #[test]
    fn conditional_parameters_cannot_silently_shift_callback_indices() {
        for (predicate, expected) in [
            (quote!(custom_predicate), "custom_predicate"),
            (quote!(feature = "inactive"), "conditional omission"),
        ] {
            let sig =
                parse_quote!(fn run(&self, #[cfg(#predicate)] ticket: u64, reply: Arc<dyn Reply>));
            let err = CallableAttributes::parse_member(&CompileEnv::new_for_test(), &[], &sig)
                .err()
                .expect("expected a diagnostic");
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[test]
    fn preserves_structured_segments_and_source_names() {
        let args = quote!(callback(
            path = "argument[0].field[handlers].variant[Ready].item.set-item.key.value",
            retention = scoped,
            threading = calling_thread,
            reentrancy = forbidden
        ));
        let attr: syn::MetaList = parse_quote!(method(#args));
        let sig = parse_quote!(fn run(&self, handlers: Handlers));
        attr.parse_nested_meta(|meta| {
            let (path, _) = parse_callback(&meta, &sig)?;
            assert_eq!(
                path,
                CallbackValuePath(vec![
                    Segment::Argument(0),
                    Segment::Field("handlers".into()),
                    Segment::Variant("Ready".into()),
                    Segment::SequenceItem,
                    Segment::SetItem,
                    Segment::MapKey,
                    Segment::MapValue,
                ])
            );
            Ok(())
        })
        .unwrap();
    }
}

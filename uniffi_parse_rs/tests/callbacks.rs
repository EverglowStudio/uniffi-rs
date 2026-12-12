/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use std::collections::BTreeSet;
use uniffi_meta::{read_metadata, Metadata};
use uniffi_parse_rs::{CompileEnv, Ir, Item, Module, Triple};

#[test]
fn logger_matches_compiled_fixture() {
    // This fixture exports its API from a private #[cfg(test)] module. Load that module
    // explicitly, exposing only the declarations required for the callback.
    let env = CompileEnv::new(Triple::host(), vec![]);
    let mut ir = Ir::new();
    ir.add_crate_root(
        "uniffi_fixture_metadata",
        "../fixtures/metadata/src/lib.rs".as_ref(),
        env.clone(),
    )
    .unwrap();
    let mut tests = Module::new_crate_root(
        syn::parse_quote!(tests),
        "../fixtures/metadata/src/tests.rs".as_ref(),
        &env,
    )
    .unwrap();
    tests.items.retain(|item| match item {
        Item::Unresolved(syn::Item::Fn(f)) => f.sig.ident == "use_logger",
        Item::Unresolved(syn::Item::Trait(t)) => t.ident == "Logger",
        _ => false,
    });
    ir.crate_roots_mut()
        .next()
        .unwrap()
        .items
        .push(Item::Module(tests));
    ir.resolve_items().unwrap();
    let items = ir
        .into_metadata_group_map()
        .unwrap()
        .remove("uniffi_fixture_metadata")
        .unwrap()
        .items;

    // Snapshots of the four UNIFFI_META_UNIFFI_FIXTURE_METADATA_* statics
    // emitted by the fork for fixtures/metadata/src/tests.rs. Decode the real
    // wire format, clearing only the checksums unavailable to source parsing.
    let statics: &[&[u8]] = &[
        // CALLBACK_INTERFACE_LOGGER
        b"\x09\x1euniffi_fixture_metadata::tests\x06Logger\x00\x00",
        // METHOD_LOGGER_LOG
        b"\x0a\x1euniffi_fixture_metadata::tests\x06Logger\x00\x00\x00\x00\x03log\x00\x00\x00\x00\x01\x07message\x0b\x00\x00\x00\xff\x00\x00",
        // FUNC_USE_LOGGER
        b"\x00\x1euniffi_fixture_metadata::tests\x0ause_logger\x00\x00\x00\x00\x01\x06logger\x15\x1euniffi_fixture_metadata::tests\x06Logger\x00\x00\x00\xff\x00\x00",
        // CALLBACK_USE_SITE_USE_LOGGER_CALLBACK_0
        b"\x10\x1euniffi_fixture_metadata::tests\x00\x00\x0ause_logger\x01\x00\x00\x00\x00\x00\x01\x00\x00",
    ];
    let compiled: BTreeSet<_> = statics
        .iter()
        .map(|bytes| {
            let mut item = read_metadata(bytes).unwrap();
            match &mut item {
                Metadata::TraitMethod(m) => m.checksum = None,
                Metadata::Func(f) => f.checksum = None,
                _ => (),
            }
            item
        })
        .collect();
    assert_eq!(items, compiled);
}

#[test]
fn contracts_use_exported_names_and_exclude_the_method_receiver() {
    use uniffi_meta::{
        CallbackContract, CallbackOperationKind::*, CallbackReentrancy::*, CallbackRetention::*,
        CallbackThreading::*, CallbackUseSiteMetadata, CallbackValuePath as Path,
        CallbackValuePathSegment::SequenceItem,
    };

    let retained = CallbackContract {
        retention: Retained,
        threading: MayCrossThread,
        reentrancy: Allowed,
    };
    let scoped = CallbackContract {
        retention: Scoped,
        threading: CallingThread,
        reentrancy: Forbidden,
    };
    let site =
        |operation_kind, owner: Option<&str>, name: &str, path, contract| CallbackUseSiteMetadata {
            module_path: "callbacks".into(),
            operation_kind,
            owner: owner.map(str::to_owned),
            operation_name: name.to_owned(),
            path,
            contract,
        };
    for (target, unix) in [
        ("aarch64-apple-darwin", true),
        ("wasm32-unknown-unknown", false),
    ] {
        let mut parser = uniffi_parse_rs::Parser::new(target).unwrap();
        parser
            .add_crate_root("callbacks", "src/test_src/callbacks.rs".as_ref(), vec![])
            .unwrap();
        let items = parser
            .into_uniffi_meta()
            .unwrap()
            .remove("callbacks")
            .unwrap()
            .items;
        let mut expected = BTreeSet::from([
            site(
                Constructor,
                Some("Bridge"),
                "open",
                Path::argument(0),
                scoped,
            ),
            site(
                Method,
                Some("Bridge"),
                "callback",
                Path::argument(2),
                retained,
            ),
            site(
                CallbackMethod,
                Some("Handler"),
                "handle",
                Path::argument(0),
                retained,
            ),
        ]);
        if unix {
            expected.insert(site(
                Function,
                None,
                "roundtrip",
                Path::argument(0).then(SequenceItem),
                scoped,
            ));
            expected.insert(site(
                Function,
                None,
                "roundtrip",
                Path::return_value().then(SequenceItem),
                retained,
            ));
        }
        assert!(items.iter().any(|m| matches!(m, Metadata::Method(m)
            if m.name == "callback" && m.self_name == "Bridge" && m.inputs[2].name == "reply")));
        assert!(items.iter().any(|m| matches!(m, Metadata::Method(m)
            if m.name == "conditional" && m.self_name == "Bridge")));
        assert_eq!(
            items
                .iter()
                .any(|m| matches!(m, Metadata::Func(f) if f.name == "roundtrip")),
            unix
        );
        let contracts = items
            .into_iter()
            .filter_map(|m| match m {
                Metadata::CallbackUseSite(site) => Some(site),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(contracts, expected);
    }
}

/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use std::collections::BTreeSet;
use uniffi_meta::{read_metadata, Metadata, Type};
use uniffi_parse_rs::{CompileEnv, Parser};

#[test]
fn platform_and_per_crate_features_gate_exports_and_type_resolution() {
    for (target, platform, unix, windows, desktop) in [
        ("aarch64-apple-darwin", Some("darwin"), true, false, true),
        ("x86_64-unknown-linux-gnu", None, true, false, true),
        (
            "aarch64-apple-ios-macabi",
            Some("catalyst"),
            true,
            false,
            false,
        ),
        ("i686-pc-windows-msvc", Some("win32"), false, true, false),
        ("wasm32-unknown-unknown", Some("wasm"), false, false, false),
    ] {
        let mut parser = Parser::new(target).unwrap();
        for (name, features) in [
            ("base", vec![]),
            ("with_api", vec!["api".into()]),
            ("desktop", vec!["desktop".into()]),
        ] {
            let root = parser
                .add_crate_root(name, "src/test_src/platform.rs".as_ref(), features)
                .unwrap();
            assert!(root.udl_name.is_none());
        }
        for (name, group) in parser.into_uniffi_meta().unwrap() {
            let context = format!("{target} {name}");
            if name == "desktop" && !desktop {
                assert!(group.items.is_empty(), "{context}");
                continue;
            }
            let mut expected = BTreeSet::from(["response"]);
            expected.extend(platform);
            if unix {
                expected.insert("posix_only");
                if name == "with_api" {
                    expected.insert("native");
                }
            }
            if !windows || name != "with_api" {
                expected.insert("portable");
            }
            let mut functions = BTreeSet::new();
            let mut records = vec![];
            for item in &group.items {
                match item {
                    Metadata::Func(f) => {
                        functions.insert(f.name.as_str());
                        if f.name == "response" {
                            assert_eq!(
                                f.inputs[0].ty,
                                if unix { Type::UInt64 } else { Type::UInt16 },
                                "{context}"
                            );
                            assert_eq!(
                                f.return_type,
                                Some(Type::Record {
                                    module_path: name.clone(),
                                    name: "Response".into()
                                }),
                                "{context}"
                            );
                        }
                    }
                    Metadata::Record(r) => {
                        records.push(r.name.as_str());
                        assert_eq!(
                            r.fields[0].ty,
                            if windows { Type::UInt16 } else { Type::UInt32 },
                            "{context}"
                        );
                        assert_eq!(
                            r.fields.iter().any(|f| f.name == "native"),
                            unix,
                            "{context}"
                        );
                    }
                    other => panic!("{context}: unexpected {other:?}"),
                }
            }
            assert_eq!(records, ["Response"], "{context}");
            assert_eq!(functions, expected, "{context}");
        }
    }
}

#[test]
fn unsupported_and_malformed_predicates_report_errors() {
    let env = CompileEnv::new("aarch64-apple-darwin".parse().unwrap(), vec![]);
    for (attr, expected) in [
        (syn::parse_quote!(#[cfg(custom_flag)]), "custom_flag"),
        (
            syn::parse_quote!(#[cfg(not(custom_key = "a"))]),
            "custom_key",
        ),
        (
            syn::parse_quote!(#[cfg(any(unix, target_unknown = "a"))]),
            "target_unknown",
        ),
        (
            syn::parse_quote!(#[cfg(all(windows, custom_flag))]),
            "custom_flag",
        ),
        (
            syn::parse_quote!(#[cfg_attr(unix, cfg_attr(custom_flag, uniffi::export))]),
            "custom_flag",
        ),
        (
            syn::parse_quote!(#[cfg(debug_assertions)]),
            "debug_assertions",
        ),
        (
            syn::parse_quote!(#[cfg(feature = true)]),
            "expected string literal",
        ),
    ] {
        let err = env.parse_attrs(&[attr]).unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
    }
    assert!(env
        .parse_attrs(&[
            syn::parse_quote!(#[cfg(windows)]),
            syn::parse_quote!(#[cfg(unsupported_flag)])
        ])
        .unwrap_err()
        .to_string()
        .contains("unsupported_flag"));
    assert!(env
        .parse_attrs(&[syn::parse_quote!(#[cfg(not(unix, windows))])])
        .is_err());
    assert!(env
        .should_parse_item(&[syn::parse_quote!(#[cfg(all(true, not(false,), all(), not(any())),)])])
        .unwrap());
}

#[test]
fn unknown_compiler_target_is_not_a_negative_match() {
    let env = CompileEnv::new(uniffi_parse_rs::Triple::unknown(), vec![]);
    let error = env
        .parse_attrs(&[syn::parse_quote!(#[cfg(not(unix))])])
        .unwrap_err();
    assert!(
        error.to_string().contains("rustc --print cfg failed"),
        "{error}"
    );
}

#[test]
fn macro_generated_types_need_compiled_metadata() {
    let mut parser = Parser::new_for_host_target();
    parser
        .add_crate_root("unexpanded", "src/test_src/unexpanded.rs".as_ref(), vec![])
        .unwrap();
    let error = parser.into_uniffi_meta().unwrap_err().to_string();
    assert!(
        error.contains("Unknown item") && error.contains("Generated"),
        "{error}"
    );
}

#[test]
fn module_paths_select_the_target_file_and_preserve_logical_names() {
    for (target, unix) in [
        ("aarch64-apple-darwin", true),
        ("x86_64-unknown-linux-gnu", true),
        ("i686-pc-windows-msvc", false),
        ("wasm32-unknown-unknown", false),
    ] {
        let mut parser = Parser::new(target).unwrap();
        parser
            .add_crate_root(
                "module_paths",
                "src/test_src/module_paths/lib.rs".as_ref(),
                vec![],
            )
            .unwrap();
        let items = parser
            .into_uniffi_meta()
            .unwrap()
            .remove("module_paths")
            .unwrap()
            .items;
        // Decode the UNIFFI_META_MODULE_PATHS_FUNC_{NATIVE,PORTABLE} statics from
        // this fixture built for aarch64-apple-darwin and wasm32-unknown-unknown.
        let bytes: &[u8] = if unix {
            b"\x00\x3amodule_paths::platform::host::inline::interface::functions\x06native\x00\x00\x00\x00\x01\x05value\x03\x00\x00\x00\x03\x00\x00"
        } else {
            b"\x00\x16module_paths::platform\x08portable\x00\x00\x00\x00\x01\x05value\x01\x00\x00\x00\x01\x00\x00"
        };
        let Metadata::Func(mut expected) = read_metadata(bytes).unwrap() else {
            unreachable!();
        };
        expected.checksum = None;
        assert_eq!(
            items,
            BTreeSet::from([Metadata::Func(expected)]),
            "{target}"
        );
    }
}

#[test]
fn invalid_active_module_paths_never_fall_back_to_the_default_file() {
    for (feature, expected) in [
        ("missing", "missing.rs"),
        ("missing_default", "absent.rs"),
        ("duplicate", "multiple active `path` attributes"),
        ("nonliteral", "expected string literal"),
        ("cycle", "Cycle detected"),
    ] {
        let mut parser = Parser::new("aarch64-apple-darwin").unwrap();
        let err = parser
            .add_crate_root(
                "module_paths",
                "src/test_src/module_paths/invalid.rs".as_ref(),
                vec![feature.into()],
            )
            .unwrap_err();
        assert!(err.to_string().contains(expected), "{feature}: {err}");
    }
}

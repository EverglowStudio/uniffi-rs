/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Shared, source-name lifecycle declarations. Validate before language renaming.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::{interface::Type, ComponentInterface, Method};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LifecycleConfig {
    pub close_methods: BTreeMap<String, String>,
    /// Swift must deliver the result of each of these async calls, even on cancellation.
    #[serde(default)]
    pub cleanup_methods: BTreeSet<String>,
    pub owned_methods: BTreeSet<String>,
    pub cached_methods: BTreeSet<String>,
}

impl LifecycleConfig {
    pub fn from_root_toml(root: &toml::Value) -> Result<Self> {
        match root
            .get("bindings")
            .and_then(|bindings| bindings.get("lifecycle"))
        {
            Some(value) => value
                .clone()
                .try_into()
                .context("invalid [bindings.lifecycle]"),
            None => Ok(Self::default()),
        }
    }

    pub fn close_method(&self, object: &str) -> Option<&str> {
        self.close_methods.get(object).map(String::as_str)
    }

    pub fn is_cleanup(&self, object: &str, method: &str) -> bool {
        self.cleanup_methods.contains(&format!("{object}.{method}"))
    }

    pub fn is_owned(&self, object: &str, method: &str) -> bool {
        self.owned_methods.contains(&format!("{object}.{method}"))
    }

    pub fn is_cached(&self, object: &str, method: &str) -> bool {
        self.cached_methods.contains(&format!("{object}.{method}"))
    }

    pub fn validate(&self, ci: &ComponentInterface) -> Result<()> {
        let mut reporting_objects = BTreeSet::new();
        for (object, method) in &self.close_methods {
            let name = format!("{object}.{method}");
            let method = Self::resolve_method(ci, &name)?;
            if !method.is_async() || !method.arguments().is_empty() {
                bail!("lifecycle close method {name} must be async and take no arguments");
            }
            // A cached result must be safe to share after the wrapper has released its handle.
            if method.return_type().is_some_and(|ty| {
                ci.item_contains_object_references(ty)
                    || ty.iter_types().any(|ty| {
                        matches!(
                            ty,
                            Type::Stream { .. }
                                | Type::InputStream { .. }
                                | Type::CallbackInterface { .. }
                        )
                    })
            }) {
                bail!("lifecycle close method {name} must return unit or a data value");
            }
            if method.return_type().is_some() {
                reporting_objects.insert(object.as_str());
            }
        }
        for name in &self.cleanup_methods {
            if !Self::resolve_method(ci, name)?.is_async() {
                bail!("lifecycle cleanup method {name} must be async");
            }
        }
        for name in &self.owned_methods {
            let method = Self::resolve_method(ci, name)?;
            let Some(ty @ Type::Object { name: child, .. }) = method.return_type() else {
                bail!("lifecycle owned method {name} must return an object");
            };
            if !ci.is_external(ty) && reporting_objects.contains(child.as_str()) {
                bail!("lifecycle owned method {name} returns {child} with a close report. Close this resource independently");
            }
        }
        for name in &self.cached_methods {
            if !self.owned_methods.contains(name) {
                bail!("lifecycle cached method {name} must also be an owned method");
            }
            let method = Self::resolve_method(ci, name)?;
            if method.is_async() || !method.arguments().is_empty() {
                bail!("lifecycle cached method {name} must be synchronous and take no arguments");
            }
        }
        Ok(())
    }

    /// The JNI generator uses the initial pipeline IR instead of ComponentInterface.
    /// Run this before its general pipeline applies exclusions or language renames.
    pub fn validate_initial(&self, namespace: &crate::pipeline::initial::Namespace) -> Result<()> {
        use crate::pipeline::initial::{Method, Namespace, Type, TypeDefinition};
        use uniffi_pipeline::Node;

        // The initial IR stores named types separately from the fields that use them.
        fn contains_resource(
            node: &impl Node,
            namespace: &Namespace,
            visited: &mut BTreeSet<String>,
        ) -> bool {
            node.has_descendant(|ty: &Type| match ty {
                Type::Stream { .. }
                | Type::InputStream { .. }
                | Type::Interface { .. }
                | Type::CallbackInterface { .. } => true,
                Type::Record { name, .. } | Type::Enum { name, .. }
                    if ty.namespace() == Some(&namespace.name) && visited.insert(name.clone()) =>
                {
                    namespace.type_definitions.iter().any(|def| match def {
                        TypeDefinition::Record(r) if &r.name == name => {
                            contains_resource(&r.fields, namespace, visited)
                        }
                        TypeDefinition::Enum(e) if &e.name == name => {
                            contains_resource(&e.variants, namespace, visited)
                        }
                        _ => false,
                    })
                }
                _ => false,
            })
        }

        let resolve = |name: &str| -> Result<&Method> {
            let (object, method) = name.split_once('.').context("expected Object.method")?;
            namespace
                .type_definitions
                .iter()
                .find_map(|definition| {
                    let TypeDefinition::Interface(interface) = definition else {
                        return None;
                    };
                    (interface.name == object)
                        .then(|| interface.methods.iter().find(|m| m.name == method))
                        .flatten()
                })
                .with_context(|| format!("unknown lifecycle method {name}"))
        };
        let mut reporting_objects = BTreeSet::new();
        for (object, method) in &self.close_methods {
            let name = format!("{object}.{method}");
            let method = resolve(&name)?;
            if !method.is_async || !method.inputs.is_empty() {
                bail!("lifecycle close method {name} must be async and take no arguments");
            }
            if contains_resource(&method.return_type, namespace, &mut BTreeSet::new()) {
                bail!("lifecycle close method {name} must return unit or a data value");
            }
            if method.return_type.is_some() {
                reporting_objects.insert(object.as_str());
            }
        }
        for name in &self.cleanup_methods {
            if !resolve(name)?.is_async {
                bail!("lifecycle cleanup method {name} must be async");
            }
        }
        for name in &self.owned_methods {
            let Some(Type::Interface {
                name: child,
                namespace: ns,
                ..
            }) = &resolve(name)?.return_type
            else {
                bail!("lifecycle owned method {name} must return an object");
            };
            if ns == &namespace.name && reporting_objects.contains(child.as_str()) {
                bail!("lifecycle owned method {name} returns {child} with a close report. Close this resource independently");
            }
        }
        for name in &self.cached_methods {
            if !self.owned_methods.contains(name) {
                bail!("lifecycle cached method {name} must also be an owned method");
            }
            let method = resolve(name)?;
            if method.is_async || !method.inputs.is_empty() {
                bail!("lifecycle cached method {name} must be synchronous and take no arguments");
            }
        }
        Ok(())
    }

    fn resolve_method<'a>(ci: &'a ComponentInterface, name: &str) -> Result<&'a Method> {
        let (object, method) = name.split_once('.').with_context(|| {
            format!("lifecycle method {name} must use the source Object.method name")
        })?;
        ci.get_object_definition(object)
            .and_then(|object| {
                object
                    .methods()
                    .into_iter()
                    .find(|candidate| candidate.name() == method)
            })
            .with_context(|| format!("unknown lifecycle method {name}"))
    }

    /// Resolve once before renaming; FFI symbols survive language name changes.
    pub fn close_ffi_functions(&self, ci: &ComponentInterface) -> Result<BTreeSet<String>> {
        self.validate(ci)?;
        self.close_methods
            .iter()
            .map(|(object, method)| {
                Ok(Self::resolve_method(ci, &format!("{object}.{method}"))?
                    .ffi_func()
                    .name()
                    .to_owned())
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UDL: &str = r#"
            namespace lifecycle_test {};
            interface Service {
                [Async, Throws=CloseError] void close();
                [Async, Throws=CloseError] Report finish();
            };
            dictionary Report { boolean acknowledged; };
            dictionary Resource { Service service; };
            enum Outcome { "Drained", "Failed" };
            [Error] enum CloseError { "Failed" };
            interface Client {
                [Async, Throws=CloseError] void close();
                void sync_close();
                [Async] void close_arg(u32 value);
                [Async] u32 close_value();
                [Async, Throws=CloseError] Report close_report();
                [Async] Outcome close_outcome();
                [Async] Resource close_resource();
                Service service();
                Service lookup(u32 value);
                [Async] Service async_service();
            };
        "#;

    fn interfaces() -> (ComponentInterface, crate::pipeline::initial::Namespace) {
        let ci = ComponentInterface::from_webidl(UDL, "lifecycle_test").unwrap();
        let group = uniffi_udl::parse_udl(UDL, "lifecycle_test").unwrap();
        let mut converter = crate::pipeline::initial::UniffiMetaConverter::default();
        converter
            .add_metadata_item(uniffi_meta::Metadata::Namespace(group.namespace))
            .unwrap();
        for item in group.items {
            converter.add_metadata_item(item).unwrap();
        }
        let mut root = converter.try_into_initial_ir().unwrap();
        (ci, root.namespaces.shift_remove("lifecycle_test").unwrap())
    }

    #[test]
    fn parses_and_validates_shared_source_contract() {
        let config = LifecycleConfig::from_root_toml(
            &toml::from_str(
                r#"
            [bindings.lifecycle]
            close_methods = { Client = "close" }
            cleanup_methods = ["Client.async_service", "Client.close_arg"]
            owned_methods = ["Client.service", "Client.lookup"]
            cached_methods = ["Client.service"]
        "#,
            )
            .unwrap(),
        )
        .unwrap();
        let (ci, namespace) = interfaces();
        config.validate(&ci).unwrap();
        config.validate_initial(&namespace).unwrap();
        assert_eq!(config.close_method("Client"), Some("close"));
        assert!(config.is_cleanup("Client", "async_service"));
        assert!(config.is_cleanup("Client", "close_arg"));
        assert!(config.is_owned("Client", "lookup"));
        assert!(config.is_cached("Client", "service"));
        assert_eq!(config.close_ffi_functions(&ci).unwrap().len(), 1);
    }

    #[test]
    fn owned_children_with_their_own_close_reports_must_close_independently() {
        let (ci, namespace) = interfaces();
        let mut config = LifecycleConfig {
            close_methods: [
                ("Client".into(), "close_report".into()),
                ("Service".into(), "finish".into()),
            ]
            .into(),
            ..Default::default()
        };
        config.validate(&ci).unwrap();
        config.validate_initial(&namespace).unwrap();
        for name in ["Client.service", "Client.async_service"] {
            config.owned_methods = [name.into()].into();
            for error in [
                config.validate(&ci).unwrap_err(),
                config.validate_initial(&namespace).unwrap_err(),
            ] {
                let message = error.to_string();
                assert!(
                    message.contains(name) && message.contains("independently"),
                    "{message}"
                );
            }
        }
        config
            .close_methods
            .insert("Service".into(), "close".into());
        config.validate(&ci).unwrap();
        config.validate_initial(&namespace).unwrap();
    }

    #[test]
    fn accepts_close_reports_and_rejects_invalid_lifecycle_methods() {
        let (ci, namespace) = interfaces();
        for method in ["close_value", "close_report", "close_outcome"] {
            let config = LifecycleConfig {
                close_methods: [("Client".into(), method.into())].into(),
                ..Default::default()
            };
            config.validate(&ci).unwrap();
            config.validate_initial(&namespace).unwrap();
        }
        for method in [
            "sync_close",
            "close_arg",
            "async_service",
            "close_resource",
            "missing",
        ] {
            let config = LifecycleConfig {
                close_methods: [("Client".into(), method.into())].into(),
                ..Default::default()
            };
            assert!(config.validate(&ci).is_err(), "{method}");
            assert!(config.validate_initial(&namespace).is_err(), "{method}");
        }
        for name in ["Client.sync_close", "Client.missing", "close"] {
            let config = LifecycleConfig {
                cleanup_methods: [name.into()].into(),
                ..Default::default()
            };
            assert!(config.validate(&ci).is_err(), "{name}");
            assert!(config.validate_initial(&namespace).is_err(), "{name}");
        }
        for method in ["lookup", "async_service"] {
            let name = format!("Client.{method}");
            let config = LifecycleConfig {
                owned_methods: [name.clone()].into(),
                cached_methods: [name].into(),
                ..Default::default()
            };
            assert!(config.validate(&ci).is_err(), "{method}");
        }
        let unowned_cache = LifecycleConfig {
            cached_methods: ["Client.service".into()].into(),
            ..Default::default()
        };
        assert!(unowned_cache.validate(&ci).is_err());
        let non_object = LifecycleConfig {
            owned_methods: ["Client.close_value".into()].into(),
            ..Default::default()
        };
        assert!(non_object.validate(&ci).is_err());
    }

    #[test]
    fn absent_table_defaults_but_unknown_keys_fail() {
        let empty = toml::Value::Table(Default::default());
        let defaults = toml::from_str("[bindings.lifecycle]\nclose_methods = {}").unwrap();
        assert!(LifecycleConfig::from_root_toml(&defaults)
            .unwrap()
            .cleanup_methods
            .is_empty());
        assert!(LifecycleConfig::from_root_toml(&empty)
            .unwrap()
            .close_methods
            .is_empty());
        let typo = toml::from_str("[bindings.lifecycle]\nclose_method = {}\n").unwrap();
        assert!(LifecycleConfig::from_root_toml(&typo).is_err());
    }
}

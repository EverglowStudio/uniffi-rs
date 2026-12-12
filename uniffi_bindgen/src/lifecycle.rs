/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Shared, source-name lifecycle declarations. Validate before language renaming.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::interface::{AsType, Type};
use crate::pipeline::initial;
use crate::{ComponentInterface, Method};

// Only serialized fields travel in a cached report. Methods and constructors
// on a data type may legitimately use resources. An unresolved definition
// cannot establish that a report is safe to cache.
fn contains_resource(
    ci: &ComponentInterface,
    ty: &Type,
    visited: &mut BTreeSet<(String, String)>,
) -> bool {
    match ty {
        Type::Object { .. }
        | Type::CallbackInterface { .. }
        | Type::InputStream { .. }
        | Type::Stream { .. } => true,
        Type::Box { inner_type }
        | Type::Optional { inner_type }
        | Type::Sequence { inner_type }
        | Type::Set { inner_type }
        | Type::Custom {
            builtin: inner_type,
            ..
        } => contains_resource(ci, inner_type, visited),
        Type::Map {
            key_type,
            value_type,
        } => contains_resource(ci, key_type, visited) || contains_resource(ci, value_type, visited),
        Type::Record { name, .. } | Type::Enum { name, .. } => {
            let owner = ty.crate_name().unwrap();
            if !visited.insert((owner.to_owned(), name.clone())) {
                return false;
            }
            let component = if owner == ci.crate_name() {
                ci
            } else if let Some(component) = ci.find_component_interface(owner) {
                component
            } else {
                return true;
            };
            let check =
                |field: &crate::interface::Field| contains_resource(ci, &field.as_type(), visited);
            match ty {
                Type::Record { .. } => component
                    .get_record_definition(name)
                    .is_none_or(|rec| rec.fields().iter().any(check)),
                _ => component
                    .get_enum_definition(name)
                    .is_none_or(|en| en.variants().iter().flat_map(|v| v.fields()).any(check)),
            }
        }
        _ => false,
    }
}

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
            if method
                .return_type()
                .is_some_and(|ty| contains_resource(ci, ty, &mut BTreeSet::new()))
            {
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
    pub fn validate_initial(
        &self,
        root: &initial::Root,
        namespace: &initial::Namespace,
    ) -> Result<()> {
        use initial::{Method, Type, TypeDefinition};
        use uniffi_pipeline::Node;

        // The initial IR stores named types separately from the fields that use them.
        fn contains_resource(
            node: &impl Node,
            root: &initial::Root,
            visited: &mut BTreeSet<(String, String)>,
        ) -> bool {
            node.has_descendant(|ty: &Type| match ty {
                Type::Stream { .. }
                | Type::InputStream { .. }
                | Type::Interface { .. }
                | Type::CallbackInterface { .. } => true,
                Type::Record {
                    namespace, name, ..
                }
                | Type::Enum {
                    namespace, name, ..
                } if visited.insert((namespace.clone(), name.clone())) => {
                    let definition = root
                        .namespaces
                        .get(namespace)
                        .and_then(|ns| ns.type_definitions.iter().find(|def| def.name() == name));
                    match definition {
                        Some(TypeDefinition::Record(r)) => {
                            contains_resource(&r.fields, root, visited)
                        }
                        Some(TypeDefinition::Enum(e)) => {
                            contains_resource(&e.variants, root, visited)
                        }
                        _ => true,
                    }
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
            if contains_resource(&method.return_type, root, &mut BTreeSet::new()) {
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

    fn interfaces() -> (ComponentInterface, initial::Root) {
        let ci = ComponentInterface::from_webidl(UDL, "lifecycle_test").unwrap();
        let group = uniffi_udl::parse_udl(UDL, "lifecycle_test").unwrap();
        let mut converter = initial::UniffiMetaConverter::default();
        converter
            .add_metadata_item(uniffi_meta::Metadata::Namespace(group.namespace))
            .unwrap();
        for item in group.items {
            converter.add_metadata_item(item).unwrap();
        }
        (ci, converter.try_into_initial_ir().unwrap())
    }

    #[test]
    fn close_reports_check_boxed_and_external_fields_but_not_method_signatures() {
        use uniffi_meta::Metadata;
        let mut group = uniffi_udl::parse_udl(UDL, "lifecycle_test").unwrap();
        let external = uniffi_udl::parse_udl(
            "namespace reports {}; interface Lease {}; dictionary Report { Lease lease; }; dictionary Plain { boolean ok; };",
            "reports_crate",
        ).unwrap();
        let template = group
            .items
            .iter()
            .find_map(|item| match item {
                Metadata::Method(m) if m.name == "close_report" => Some(m.clone()),
                _ => None,
            })
            .unwrap();
        let object = Type::Object {
            module_path: "lifecycle_test".into(),
            name: "Client".into(),
            imp: uniffi_meta::ObjectImpl::Struct,
        };
        let mut helper = template.clone();
        helper.self_name = "Report".into();
        helper.name = "inspect".into();
        helper.inputs.push(uniffi_meta::FnParamMetadata::simple(
            "client",
            object.clone(),
        ));
        helper.return_type = None;
        group.add_item(Metadata::Method(helper));
        let report = |name: &str| Type::Record {
            module_path: "reports_crate".into(),
            name: name.into(),
        };
        for (method, ty) in [
            ("boxed", object),
            ("external", report("Report")),
            ("plain", report("Plain")),
        ] {
            let mut method_meta = template.clone();
            method_meta.name = method.into();
            method_meta.return_type = Some(Type::Box {
                inner_type: Box::new(ty),
            });
            group.add_item(Metadata::Method(method_meta));
        }
        let mut converter = initial::UniffiMetaConverter::default();
        for component in [&group, &external] {
            converter
                .add_metadata_item(Metadata::Namespace(component.namespace.clone()))
                .unwrap();
            for item in &component.items {
                converter.add_metadata_item(item.clone()).unwrap();
            }
        }
        let root = converter.try_into_initial_ir().unwrap();
        let mut ci = ComponentInterface::from_metadata(group).unwrap();
        ci.set_all_component_interfaces(vec![ComponentInterface::from_metadata(external).unwrap()]);
        for (method, valid) in [
            ("boxed", false),
            ("external", false),
            ("plain", true),
            ("close_report", true),
        ] {
            let config = LifecycleConfig {
                close_methods: [("Client".into(), method.into())].into(),
                ..Default::default()
            };
            for result in [
                config.validate(&ci),
                config.validate_initial(&root, &root.namespaces["lifecycle_test"]),
            ] {
                assert_eq!(result.is_ok(), valid, "{method}: {result:?}");
                if let Err(err) = result {
                    assert!(err.to_string().contains("data value"));
                }
            }
        }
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
        let (ci, root) = interfaces();
        let namespace = &root.namespaces["lifecycle_test"];
        config.validate(&ci).unwrap();
        config.validate_initial(&root, namespace).unwrap();
        assert_eq!(config.close_method("Client"), Some("close"));
        assert!(config.is_cleanup("Client", "async_service"));
        assert!(config.is_cleanup("Client", "close_arg"));
        assert!(config.is_owned("Client", "lookup"));
        assert!(config.is_cached("Client", "service"));
        assert_eq!(config.close_ffi_functions(&ci).unwrap().len(), 1);
    }

    #[test]
    fn owned_children_with_their_own_close_reports_must_close_independently() {
        let (ci, root) = interfaces();
        let namespace = &root.namespaces["lifecycle_test"];
        let mut config = LifecycleConfig {
            close_methods: [
                ("Client".into(), "close_report".into()),
                ("Service".into(), "finish".into()),
            ]
            .into(),
            ..Default::default()
        };
        config.validate(&ci).unwrap();
        config.validate_initial(&root, namespace).unwrap();
        for name in ["Client.service", "Client.async_service"] {
            config.owned_methods = [name.into()].into();
            for error in [
                config.validate(&ci).unwrap_err(),
                config.validate_initial(&root, namespace).unwrap_err(),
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
        config.validate_initial(&root, namespace).unwrap();
    }

    #[test]
    fn accepts_close_reports_and_rejects_invalid_lifecycle_methods() {
        let (ci, root) = interfaces();
        let namespace = &root.namespaces["lifecycle_test"];
        for method in ["close_value", "close_report", "close_outcome"] {
            let config = LifecycleConfig {
                close_methods: [("Client".into(), method.into())].into(),
                ..Default::default()
            };
            config.validate(&ci).unwrap();
            config.validate_initial(&root, namespace).unwrap();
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
            assert!(
                config.validate_initial(&root, namespace).is_err(),
                "{method}"
            );
        }
        for name in ["Client.sync_close", "Client.missing", "close"] {
            let config = LifecycleConfig {
                cleanup_methods: [name.into()].into(),
                ..Default::default()
            };
            assert!(config.validate(&ci).is_err(), "{name}");
            assert!(config.validate_initial(&root, namespace).is_err(), "{name}");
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

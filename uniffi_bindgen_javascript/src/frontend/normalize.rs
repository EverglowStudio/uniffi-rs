//! The one ComponentInterface -> canonical JavaScript normalization pass.
//!
//! This module is intentionally the only place in the JavaScript bindgen
//! that walks a `ComponentInterface`.  It produces owned values from
//! [`super::ir`]; renderers and engine adapters must not import the UniFFI
//! interface types again.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use heck::ToLowerCamelCase;
use uniffi_bindgen::{
    interface::{
        AsType, Callable, ComponentInterface, DefaultValue, Enum, ObjectImpl, TraitKind, Type,
    },
    Component,
};
use uniffi_js_abi::{
    assign_component_ids, assign_operation_ids, assign_type_ids, ArgumentDefinition, AsyncKind,
    Capability, CapabilitySet, ComponentDefinition, ComponentKey, EnumVariant, FieldDefinition,
    IdentifiedComponent, IdentifiedOperation, IdentifiedType, NamedTypeKind, ObjectKind,
    OperationDefinition, OperationKind, OperationOwner, OperationSignature, OperationSourceKey,
    Ownership, PublicTarget, ReceiverDefinition, TypeDefinition, TypeSourceKey, ValueType,
};
use uniffi_js_engine_schema::{
    callback_type_for_path, enumerate_stream_use_sites, BridgePlan, BridgePlanInput,
    CallbackContract, CallbackUseSite, ClosePolicy, EngineCapabilities, EngineKind,
    PlannedOperation, StreamDirection, StreamUseSite, ValuePath, ValuePathSegment,
};
use uniffi_meta::{CallbackOperationKind, CallbackUseSiteMetadata, CallbackValuePathSegment};

use super::ir::{
    ConversionRecipe, EnginePlan, EngineRustBridgePlan, HostPlan, JsApiIr, JsArgument, JsComponent,
    JsCustomTypeConfig, JsDefaultValue, JsField, JsOperation, JsReceiver, JsType, JsTypeKind,
    JsVariant, LayoutPlan, NormalizedPackage, ResolvedJsConfig, RustArgumentBinding,
    RustBridgePlan, RustCallTarget, RustCarrier, RustEnumVariant, RustNamedTypeKind,
    RustNamedTypePlan, RustObjectKind, RustOperationPlan, RustPath, RustReceiverBinding,
    RustRecordField, RustResourceHook, RustReturnBinding, RustStreamResourceGroup, RustTupleField,
    RustType, RustValueBinding, RustVariantPayload, UNIFIED_TARGET_UNIVERSE,
};
use crate::{CustomTypeConfig, JsConfig};

/// Errors raised before any renderer or writer is called.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FrontendError {
    EmptyPackage,
    DuplicateComponentNamespace(String),
    DuplicateCrateRoot {
        root: String,
        first_component: String,
        second_component: String,
    },
    NoBuildTargets,
    DuplicateBuildTarget(PublicTarget),
    UnknownTypeOwner(String),
    UnsupportedType(String),
    InvalidMetadata(String),
    Contract(String),
}

impl fmt::Display for FrontendError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPackage => formatter.write_str("JavaScript package has no components"),
            Self::DuplicateComponentNamespace(namespace) => {
                write!(formatter, "duplicate component namespace {namespace:?}")
            }
            Self::DuplicateCrateRoot {
                root,
                first_component,
                second_component,
            } => write!(
                formatter,
                "normalized crate root {root:?} is shared by components {first_component:?} and {second_component:?}"
            ),
            Self::NoBuildTargets => formatter.write_str("at least one JavaScript build target is required"),
            Self::DuplicateBuildTarget(target) => {
                write!(formatter, "duplicate JavaScript build target {target:?}")
            }
            Self::UnknownTypeOwner(ty) => write!(formatter, "cannot resolve owner of type {ty}"),
            Self::UnsupportedType(ty) => write!(formatter, "unsupported JavaScript type {ty}"),
            Self::InvalidMetadata(message) => formatter.write_str(message),
            Self::Contract(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for FrontendError {}

/// Owned component/config input for the canonical pass.  The references are
/// used only while normalizing; no interface or config value is retained in
/// [`NormalizedPackage`].
pub struct BindingInput<'a> {
    pub components: &'a [Component<JsConfig>],
    pub build_targets: Vec<PublicTarget>,
    /// Canonical lifecycle policy propagated into the one [`BridgePlan`].
    pub close_policy: ClosePolicy,
}

impl<'a> BindingInput<'a> {
    pub fn new(components: &'a [Component<JsConfig>]) -> Self {
        Self {
            components,
            build_targets: UNIFIED_TARGET_UNIVERSE.to_vec(),
            close_policy: ClosePolicy::default(),
        }
    }

    pub fn with_build_targets(mut self, targets: impl IntoIterator<Item = PublicTarget>) -> Self {
        self.build_targets = targets.into_iter().collect();
        self
    }

    /// Set an explicit lifecycle policy.  This is intentionally a builder
    /// method so production callers still use the one 5-second default while
    /// tests can exercise a short deadline without introducing another DTO.
    pub fn with_close_policy(mut self, close_policy: ClosePolicy) -> Self {
        self.close_policy = close_policy;
        self
    }
}

/// Prepare the parser-facing component list for the single canonical
/// normalization pass.
///
/// This is the only production entry point that selects a crate, derives FFI
/// functions, and imposes the stable namespace/crate ordering.  Once it
/// returns, package/host/engine renderers receive [`NormalizedPackage`] and
/// never inspect a `ComponentInterface` themselves.  Build targets are
/// computed by the caller from the requested flavor set and are passed into
/// the same normalization call, so an engine plan is never produced for an
/// unrequested target.
pub fn prepare_components(
    components: &mut Vec<Component<JsConfig>>,
    crate_filter: Option<&str>,
    build_targets: impl IntoIterator<Item = PublicTarget>,
) -> Result<NormalizedPackage, FrontendError> {
    if let Some(crate_filter) = crate_filter {
        components.retain(|component| component.ci.crate_name() == crate_filter);
    }
    if components.is_empty() {
        return Err(FrontendError::EmptyPackage);
    }
    for component in components.iter_mut() {
        component
            .ci
            .derive_ffi_funcs()
            .map_err(|error| FrontendError::Contract(error.to_string()))?;
    }
    components.sort_by_key(|component| {
        (
            component.ci.namespace().to_owned(),
            component.ci.crate_name().to_owned(),
        )
    });
    normalize(BindingInput::new(components).with_build_targets(build_targets))
}

/// Normalize all selected components exactly once.
pub fn normalize(input: BindingInput<'_>) -> Result<NormalizedPackage, FrontendError> {
    if input.components.is_empty() {
        return Err(FrontendError::EmptyPackage);
    }

    let mut components = input.components.iter().collect::<Vec<_>>();
    components.sort_by_key(|component| {
        (
            component.ci.namespace().to_owned(),
            component.ci.crate_name().to_owned(),
        )
    });

    let mut component_definitions = Vec::with_capacity(components.len());
    let mut component_keys = BTreeMap::<String, ComponentKey>::new();
    let mut crate_owners = BTreeMap::<String, ComponentKey>::new();
    for component in &components {
        component
            .config
            .lifecycle
            .validate(&component.ci)
            .map_err(|error| FrontendError::Contract(error.to_string()))?;
        let source_key = ComponentKey::new(component.ci.namespace().to_owned())
            .map_err(|error| FrontendError::Contract(error.to_string()))?;
        if component_keys
            .insert(component.ci.namespace().to_owned(), source_key.clone())
            .is_some()
        {
            return Err(FrontendError::DuplicateComponentNamespace(
                component.ci.namespace().to_owned(),
            ));
        }
        let crate_root = crate_root(component.ci.crate_name());
        if let Some(previous) = crate_owners.insert(crate_root.clone(), source_key.clone()) {
            if previous != source_key {
                return Err(FrontendError::DuplicateCrateRoot {
                    root: crate_root,
                    first_component: previous.namespace().to_owned(),
                    second_component: source_key.namespace().to_owned(),
                });
            }
        }
        component_definitions.push(
            ComponentDefinition::new(source_key, component.ci.namespace().to_owned())
                .map_err(|error| FrontendError::Contract(error.to_string()))?,
        );
    }
    let identified_components = assign_component_ids(component_definitions)
        .map_err(|error| FrontendError::Contract(error.to_string()))?;
    let component_id_by_key = identified_components
        .iter()
        .map(|component| (component.definition.source_key.clone(), component.id))
        .collect::<BTreeMap<_, _>>();

    let (type_definitions, js_type_extras) = collect_type_definitions(&components, &crate_owners)?;
    let identified_types = assign_type_ids(type_definitions)
        .map_err(|error| FrontendError::Contract(error.to_string()))?;
    let type_id_by_key = identified_types
        .iter()
        .map(|ty| (ty.definition.source_key.clone(), ty.id))
        .collect::<BTreeMap<_, _>>();

    let (operation_defs, operation_extras) =
        collect_operation_definitions(&components, &crate_owners)?;
    let identified_operations = assign_operation_ids(operation_defs)
        .map_err(|error| FrontendError::Contract(error.to_string()))?;
    let mut js_components = identified_components
        .iter()
        .map(|component| JsComponent {
            id: component.id,
            source_key: component.definition.source_key.clone(),
            public_namespace: component.definition.public_namespace.clone(),
        })
        .collect::<Vec<_>>();
    js_components.sort_by_key(|component| component.id);

    let js_types = identified_types
        .iter()
        .map(|ty| {
            let extra = js_type_extras
                .get(&ty.definition.source_key)
                .expect("type extras are collected with every definition");
            JsType {
                id: ty.id,
                source_key: ty.definition.source_key.clone(),
                public_name: ty.definition.public_name.clone(),
                kind: extra.kind.clone(),
            }
        })
        .collect::<Vec<_>>();

    let js_operations = identified_operations
        .iter()
        .map(|operation| {
            let definition = &operation.definition;
            let component_id = component_id_by_key
                .get(definition.source_key.component())
                .copied()
                .expect("operation component was collected");
            // Constructors are owned by their object/value type, but they do
            // not receive an instance at the Rust call boundary.  Only
            // methods have a canonical receiver; synthetic stream operations
            // install their explicit handle receiver later in the Rust plan.
            let receiver = if definition.source_key.kind() == OperationKind::Method {
                match definition.source_key.owner() {
                    OperationOwner::Object(owner) | OperationOwner::Value(owner) => {
                        Some(JsReceiver {
                            object_type: *type_id_by_key
                                .get(owner)
                                .expect("object operation owner was collected"),
                        })
                    }
                    _ => None,
                }
            } else {
                None
            };
            JsOperation {
                id: operation.id,
                source_key: definition.source_key.clone(),
                component_id,
                public_name: definition.public_name.clone(),
                debug_name: definition.debug_name.clone(),
                kind: definition.source_key.kind(),
                arguments: definition
                    .signature
                    .arguments
                    .iter()
                    .map(|argument| JsArgument {
                        public_name: argument.public_name.clone(),
                        ownership: argument.ownership,
                        ty: argument.ty.clone(),
                        default: argument.default.clone(),
                    })
                    .collect(),
                return_type: definition.signature.return_type.clone(),
                async_kind: definition.signature.async_kind,
                throws: definition.signature.throws.clone(),
                receiver,
                callback_method_id: definition.callback_method_id,
            }
        })
        .collect::<Vec<_>>();

    let callback_use_sites = collect_callback_metadata(
        &components,
        &js_operations,
        &identified_operations,
        &identified_types,
        &js_type_extras,
        &crate_owners,
    )?;
    let stream_use_sites = enumerate_stream_use_sites(&identified_operations, &identified_types)
        .map_err(|report| FrontendError::Contract(report.to_string()))?;

    let bridge_input = build_bridge_input(
        &identified_components,
        &identified_types,
        &identified_operations,
        callback_use_sites.clone(),
        stream_use_sites.clone(),
        input.close_policy,
    );
    let bridge = BridgePlan::build(bridge_input)
        .map_err(|report| FrontendError::Contract(report.to_string()))?;

    let required_capabilities = bridge
        .operations()
        .iter()
        .flat_map(|operation| operation.required_capabilities.iter())
        .collect::<CapabilitySet>();
    let target_universe = UNIFIED_TARGET_UNIVERSE.to_vec();
    let mut build_targets = input.build_targets;
    build_targets.sort();
    if build_targets.is_empty() {
        return Err(FrontendError::NoBuildTargets);
    }
    for pair in build_targets.windows(2) {
        if pair[0] == pair[1] {
            return Err(FrontendError::DuplicateBuildTarget(pair[0]));
        }
    }
    if build_targets
        .iter()
        .any(|target| !target_universe.contains(target))
    {
        return Err(FrontendError::Contract(
            "requested build target is outside the fixed JavaScript target universe".to_owned(),
        ));
    }
    let mut resolved_config = resolve_config(&components, &crate_owners, &type_id_by_key);
    for operation in &js_operations {
        let OperationOwner::Object(owner) = operation.source_key.owner() else {
            continue;
        };
        if operation.kind != OperationKind::Method {
            continue;
        }
        let component = components
            .iter()
            .find(|component| component.ci.namespace() == owner.component().namespace())
            .expect("operation component");
        let config = &component.config.lifecycle;
        let method = operation.source_key.name();
        if config.close_method(owner.name()) == Some(method) {
            resolved_config
                .lifecycle
                .close_methods
                .insert(type_id_by_key[owner], operation.id);
        }
        if config.is_cleanup(owner.name(), method) {
            resolved_config
                .lifecycle
                .cleanup_methods
                .insert(operation.id);
        }
        if config.is_owned(owner.name(), method) {
            resolved_config.lifecycle.owned_methods.insert(operation.id);
        }
        if config.is_cached(owner.name(), method) {
            resolved_config
                .lifecycle
                .cached_methods
                .insert(operation.id);
        }
    }
    // An external child's policy is only known after all component configs
    // are resolved. An owned child joins the parent close without a report.
    let policy = &resolved_config.lifecycle;
    for id in &policy.owned_methods {
        let method = &js_operations[id.index() as usize];
        let Some(ValueType::Named(child)) = &method.return_type else {
            continue;
        };
        if let Some(close) = policy.close_methods.get(&type_id_by_key[child]) {
            if js_operations[close.index() as usize].return_type.is_some() {
                return Err(FrontendError::Contract(format!(
                    "lifecycle owned method {} returns {child} with a close report. Close this resource independently",
                    method.source_key
                )));
            }
        }
    }
    let api = JsApiIr {
        target_universe,
        resolved_config,
        components: js_components,
        types: js_types,
        operations: js_operations,
        required_capabilities,
    };
    let rust = build_rust_bridge_plan(
        &api,
        &type_id_by_key,
        &js_type_extras,
        &operation_extras,
        bridge.callbacks(),
        &stream_use_sites,
        &build_targets,
    )?;
    let engines = build_targets
        .iter()
        .copied()
        .map(engine_for_target)
        .map(|engine| {
            let plan = rust.engines.get(&engine).ok_or_else(|| {
                FrontendError::Contract(format!(
                    "selected engine {engine:?} has no Rust bridge operation plan"
                ))
            })?;
            Ok(EnginePlan {
                engine,
                operation_ids: plan
                    .operations
                    .iter()
                    .map(|operation| operation.operation_id)
                    .collect(),
            })
        })
        .collect::<Result<Vec<_>, FrontendError>>()?;
    let host = HostPlan {
        component_ids: api
            .components
            .iter()
            .map(|component| component.id)
            .collect(),
    };
    Ok(NormalizedPackage {
        api,
        bridge,
        rust,
        build_targets,
        layout: LayoutPlan { files: Vec::new() },
        host,
        engines,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TypeExtra {
    implemented_traits: Vec<TypeSourceKey>,
    kind: JsTypeKind,
    source_kind: SourceTypeKind,
    rust_path: RustPath,
    /// The explicit custom marker path, populated only for custom types.
    /// This is constructed while source metadata is available so no
    /// downstream consumer needs to infer it from `rust_path`.
    tag_path: Option<RustPath>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SourceField {
    public_name: String,
    rust_name: String,
    ty: ValueType,
    rust_type: Type,
    default: Option<JsDefaultValue>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SourceVariantShape {
    Named,
    Tuple,
    Unit,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SourceVariant {
    public_name: String,
    rust_name: String,
    fields: Vec<SourceField>,
    shape: SourceVariantShape,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum SourceTypeKind {
    Record {
        fields: Vec<SourceField>,
    },
    Enum {
        variants: Vec<SourceVariant>,
    },
    Error {
        variants: Vec<SourceVariant>,
    },
    Custom {
        builtin: ValueType,
        rust_builtin: Type,
    },
    Object {
        kind: ObjectKind,
        rust_kind: RustObjectKind,
    },
    Callback,
}

fn collect_type_definitions(
    components: &[&Component<JsConfig>],
    crate_owners: &BTreeMap<String, ComponentKey>,
) -> Result<(Vec<TypeDefinition>, BTreeMap<TypeSourceKey, TypeExtra>), FrontendError> {
    let mut definitions = Vec::new();
    let mut extras = BTreeMap::new();
    for component in components {
        let component_key =
            owner_key_for_module(&component.ci, component.ci.crate_name(), crate_owners)?;
        for record in component.ci.record_definitions() {
            let key = TypeSourceKey::new(component_key.clone(), record.name().to_owned())
                .map_err(|error| FrontendError::Contract(error.to_string()))?;
            let fields = record
                .fields()
                .iter()
                .map(|field| {
                    Ok(SourceField {
                        // Keep explicit UniFFI names verbatim.  Unrenamed
                        // Rust/UDL fields retain the established JavaScript
                        // lower-camel projection.
                        public_name: if field.name() == field.rust_name() {
                            field.name().to_lower_camel_case()
                        } else {
                            field.name().to_owned()
                        },
                        rust_name: field.rust_name().to_owned(),
                        ty: convert_type(&field.as_type(), crate_owners)?,
                        rust_type: field.as_type(),
                        default: field.default_value().map(convert_default),
                    })
                })
                .collect::<Result<Vec<_>, FrontendError>>()?;
            let bridge_fields = fields
                .iter()
                .map(|field| {
                    FieldDefinition::new(field.public_name.clone(), field.ty.clone())
                        .map_err(|error| FrontendError::Contract(error.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()?;
            definitions.push(
                TypeDefinition::new(
                    key.clone(),
                    record.name().to_owned(),
                    NamedTypeKind::Record {
                        fields: bridge_fields,
                    },
                )
                .map_err(|error| FrontendError::Contract(error.to_string()))?,
            );
            extras.insert(
                key,
                TypeExtra {
                    implemented_traits: Vec::new(),
                    kind: JsTypeKind::Record {
                        fields: fields.iter().map(public_field).collect(),
                    },
                    source_kind: SourceTypeKind::Record { fields },
                    rust_path: record_rust_path(record, &component.ci),
                    tag_path: None,
                },
            );
        }
        for enum_ in component.ci.enum_definitions() {
            let key = TypeSourceKey::new(component_key.clone(), enum_.name().to_owned())
                .map_err(|error| FrontendError::Contract(error.to_string()))?;
            let variants = enum_
                .variants()
                .iter()
                .map(|variant| convert_variant(variant, crate_owners))
                .collect::<Result<Vec<_>, _>>()?;
            let bridge_variants = variants
                .iter()
                .map(convert_bridge_variant)
                .collect::<Result<Vec<_>, _>>()?;
            let kind = if component.ci.is_name_used_as_error(enum_.name()) {
                NamedTypeKind::Error {
                    variants: bridge_variants,
                }
            } else {
                NamedTypeKind::Enum {
                    variants: bridge_variants,
                }
            };
            definitions.push(
                TypeDefinition::new(key.clone(), enum_.name().to_owned(), kind)
                    .map_err(|error| FrontendError::Contract(error.to_string()))?,
            );
            extras.insert(
                key,
                TypeExtra {
                    implemented_traits: Vec::new(),
                    kind: if component.ci.is_name_used_as_error(enum_.name()) {
                        JsTypeKind::Error {
                            variants: variants.iter().map(public_variant).collect(),
                        }
                    } else {
                        JsTypeKind::Enum {
                            variants: variants.iter().map(public_variant).collect(),
                        }
                    },
                    source_kind: if component.ci.is_name_used_as_error(enum_.name()) {
                        SourceTypeKind::Error { variants }
                    } else {
                        SourceTypeKind::Enum { variants }
                    },
                    rust_path: enum_rust_path(enum_, &component.ci),
                    tag_path: None,
                },
            );
        }
        for object in component.ci.object_definitions() {
            let key = TypeSourceKey::new(component_key.clone(), object.name().to_owned())
                .map_err(|error| FrontendError::Contract(error.to_string()))?;
            let object_kind = abi_object_kind(object.imp());
            definitions.push(
                TypeDefinition::new(
                    key.clone(),
                    object.name().to_owned(),
                    NamedTypeKind::Object { kind: object_kind },
                )
                .map_err(|error| FrontendError::Contract(error.to_string()))?,
            );
            extras.insert(
                key,
                TypeExtra {
                    implemented_traits: object
                        .trait_impls()
                        .into_iter()
                        .map(|implementation| {
                            source_key_for_type(&implementation.trait_ty, crate_owners)
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                    kind: JsTypeKind::Object { kind: object_kind },
                    source_kind: SourceTypeKind::Object {
                        kind: object_kind,
                        rust_kind: rust_object_kind(object.imp()),
                    },
                    rust_path: RustPath::from_module_path(
                        object
                            .as_type()
                            .module_path()
                            .unwrap_or(component.ci.crate_name()),
                        &rust_object_item_name(object),
                    ),
                    tag_path: None,
                },
            );
        }
        for callback in component.ci.callback_interface_definitions() {
            let key = TypeSourceKey::new(component_key.clone(), callback.name().to_owned())
                .map_err(|error| FrontendError::Contract(error.to_string()))?;
            definitions.push(
                TypeDefinition::new(
                    key.clone(),
                    callback.name().to_owned(),
                    NamedTypeKind::Callback,
                )
                .map_err(|error| FrontendError::Contract(error.to_string()))?,
            );
            extras.insert(
                key,
                TypeExtra {
                    implemented_traits: Vec::new(),
                    kind: JsTypeKind::Callback,
                    source_kind: SourceTypeKind::Callback,
                    rust_path: RustPath::from_module_path(callback.module_path(), callback.name()),
                    tag_path: None,
                },
            );
        }
        for custom in component.ci.custom_type_definitions() {
            let key = TypeSourceKey::new(component_key.clone(), custom.name.to_owned())
                .map_err(|error| FrontendError::Contract(error.to_string()))?;
            let builtin = convert_type(&custom.builtin, crate_owners)?;
            let config =
                custom_type_config(component.config.custom_type(&custom.name), &custom.name);
            let rust_path = RustPath::from_module_path(&custom.module_path, &custom.name);
            let tag_path = custom_tag_path(&custom.module_path)?;
            definitions.push(
                TypeDefinition::new(
                    key.clone(),
                    config.public_type_name.clone(),
                    NamedTypeKind::Custom {
                        builtin: builtin.clone(),
                    },
                )
                .map_err(|error| FrontendError::Contract(error.to_string()))?,
            );
            extras.insert(
                key,
                TypeExtra {
                    implemented_traits: Vec::new(),
                    kind: JsTypeKind::Custom {
                        builtin: builtin.clone(),
                        config: config.clone(),
                    },
                    source_kind: SourceTypeKind::Custom {
                        builtin,
                        rust_builtin: custom.builtin.clone(),
                    },
                    rust_path,
                    tag_path: Some(tag_path),
                },
            );
        }
    }
    Ok((definitions, extras))
}

fn public_field(field: &SourceField) -> JsField {
    JsField {
        public_name: field.public_name.clone(),
        ty: field.ty.clone(),
        default: field.default.clone(),
    }
}

fn public_variant(variant: &SourceVariant) -> JsVariant {
    JsVariant {
        public_name: variant.public_name.clone(),
        fields: variant.fields.iter().map(public_field).collect(),
    }
}

fn record_rust_path(
    record: &uniffi_bindgen::interface::Record,
    ci: &ComponentInterface,
) -> RustPath {
    match record.rust_path() {
        Some(path) => RustPath::from_relative_path(ci.crate_name(), path),
        None => RustPath::from_module_path(
            record.as_type().module_path().unwrap_or(ci.crate_name()),
            record.rust_name(),
        ),
    }
}

fn enum_rust_path(enum_: &Enum, ci: &ComponentInterface) -> RustPath {
    match enum_.rust_path() {
        Some(path) => RustPath::from_relative_path(ci.crate_name(), path),
        None => RustPath::from_module_path(&enum_module_path(enum_), enum_.rust_name()),
    }
}

/// Construct the marker type used by custom conversions from the source
/// module path while the `ComponentInterface` is still available.  The
/// marker lives at the component crate root regardless of the custom type's
/// nested public module, so it must not be derived by splitting `rust_path`
/// in an engine adapter.
fn custom_tag_path(module_path: &str) -> Result<RustPath, FrontendError> {
    let segments = module_path.split("::").collect::<Vec<_>>();
    if module_path.is_empty() || segments.iter().any(|segment| segment.is_empty()) {
        return Err(FrontendError::Contract(format!(
            "custom Rust type module path {module_path:?} is missing a complete crate path"
        )));
    }
    let crate_segment = crate_root(module_path);
    if crate_segment.is_empty() {
        return Err(FrontendError::Contract(format!(
            "custom Rust type module path {module_path:?} is missing a crate root"
        )));
    }
    let path = RustPath::new([crate_segment, "UniFfiTag".to_owned()]);
    if path.segments.len() != 2 || path.segments[1] != "UniFfiTag" {
        return Err(FrontendError::Contract(format!(
            "custom Rust type module path {module_path:?} produced an invalid UniFfiTag path"
        )));
    }
    Ok(path)
}

fn rust_object_kind(implementation: &ObjectImpl) -> RustObjectKind {
    match implementation {
        ObjectImpl::Struct => RustObjectKind::Struct,
        ObjectImpl::LocalStruct => RustObjectKind::LocalStruct,
        ObjectImpl::Trait(TraitKind::RustOnly) => RustObjectKind::TraitRustOnly,
        ObjectImpl::Trait(TraitKind::Both) => RustObjectKind::TraitBoth,
        ObjectImpl::Trait(TraitKind::ForeignOnly) => RustObjectKind::TraitForeignOnly,
    }
}

/// `Object::rust_name` is intended for Rust type syntax and therefore prefixes
/// trait objects with `dyn`.  A bridge path identifies the underlying core
/// item, so keep the raw identifier as a path segment and represent the trait
/// object distinction separately in [`RustObjectKind`].
fn rust_object_item_name(object: &uniffi_bindgen::interface::Object) -> String {
    let name = object.rust_name();
    name.strip_prefix("dyn ").unwrap_or(&name).to_owned()
}

fn abi_object_kind(implementation: &ObjectImpl) -> ObjectKind {
    match implementation {
        ObjectImpl::Struct | ObjectImpl::LocalStruct => ObjectKind::Struct,
        ObjectImpl::Trait(TraitKind::RustOnly) => ObjectKind::TraitRustOnly,
        ObjectImpl::Trait(TraitKind::Both) => ObjectKind::TraitBoth,
        ObjectImpl::Trait(TraitKind::ForeignOnly) => ObjectKind::TraitForeignOnly,
    }
}

#[derive(Clone)]
struct OperationExtra {
    rust_async: bool,
    rust_return_is_result: bool,
    rust_stream_item_is_result: bool,
    module_path: RustPath,
    type_path: Option<RustPath>,
    object_kind: Option<RustObjectKind>,
    /// Source Rust item name used by the structured core call target.
    item_name: String,
    argument_rust_names: Vec<String>,
    argument_types: Vec<Type>,
    return_type: Option<Type>,
    receiver_ownership: Option<Ownership>,
}

fn collect_operation_definitions(
    components: &[&Component<JsConfig>],
    crate_owners: &BTreeMap<String, ComponentKey>,
) -> Result<
    (
        Vec<OperationDefinition>,
        BTreeMap<OperationSourceKey, OperationExtra>,
    ),
    FrontendError,
> {
    let mut definitions = Vec::new();
    let mut extras = BTreeMap::new();
    let mut push = |result: Result<(OperationDefinition, OperationExtra), FrontendError>| {
        let (definition, extra) = result?;
        extras.insert(definition.source_key.clone(), extra);
        definitions.push(definition);
        Ok::<(), FrontendError>(())
    };
    for component in components {
        let component_key =
            owner_key_for_module(&component.ci, component.ci.crate_name(), crate_owners)?;
        let module_path = RustPath::from_module_path(component.ci.crate_name(), "");
        for function in component.ci.function_definitions() {
            let kind = if matches!(function.return_type(), Some(Type::Stream { .. })) {
                OperationKind::OutputStreamStart
            } else {
                OperationKind::Function
            };
            push(operation_definition(
                &component.ci,
                &component_key,
                OperationOwner::Namespace,
                kind,
                function.name(),
                function,
                None,
                None,
                module_path.clone(),
                None,
                crate_owners,
            ))?;
        }
        for object in component.ci.object_definitions() {
            let owner = TypeSourceKey::new(component_key.clone(), object.name().to_owned())
                .map_err(|error| FrontendError::Contract(error.to_string()))?;
            let type_path = RustPath::from_module_path(
                object
                    .as_type()
                    .module_path()
                    .unwrap_or(component.ci.crate_name()),
                &rust_object_item_name(object),
            );
            let object_kind = rust_object_kind(object.imp());
            for constructor in object.constructors() {
                push(operation_definition(
                    &component.ci,
                    &component_key,
                    OperationOwner::Object(owner.clone()),
                    OperationKind::Constructor,
                    constructor.name(),
                    constructor,
                    None,
                    None,
                    module_path.clone(),
                    Some((type_path.clone(), object_kind)),
                    crate_owners,
                ))?;
            }
            let callback_methods = matches!(
                object.imp(),
                ObjectImpl::Trait(TraitKind::Both | TraitKind::ForeignOnly)
            );
            for (method_index, method) in object.methods().iter().enumerate() {
                if !callback_methods || matches!(object.imp(), ObjectImpl::Trait(TraitKind::Both)) {
                    push(operation_definition(
                        &component.ci,
                        &component_key,
                        OperationOwner::Object(owner.clone()),
                        OperationKind::Method,
                        method.name(),
                        method,
                        Some(if method.takes_self_by_arc() {
                            Ownership::Owned
                        } else {
                            Ownership::Borrowed
                        }),
                        None,
                        module_path.clone(),
                        Some((type_path.clone(), object_kind)),
                        crate_owners,
                    ))?;
                }
                if callback_methods {
                    let mut callback_operation = operation_definition(
                        &component.ci,
                        &component_key,
                        OperationOwner::Callback(owner.clone()),
                        OperationKind::CallbackMethod,
                        method.name(),
                        method,
                        None,
                        Some(method_index as u32),
                        module_path.clone(),
                        Some((type_path.clone(), object_kind)),
                        crate_owners,
                    )?;
                    let callback_symbol = object
                        .vtable_methods()
                        .get(method_index)
                        .map(|(callback, _)| callback.name().to_owned())
                        .unwrap_or_else(|| {
                            format!("{}__callback", callback_operation.0.private_symbol)
                        });
                    // The vtable callback is a distinct host slot even though
                    // it is derived from the same source method.  Keep its
                    // canonical symbol separate from the Object::Method FFI
                    // export so schema symbol validation cannot merge the two
                    // directions.
                    callback_operation.0.private_symbol = format!(
                        "{}::{}",
                        crate_root(component.ci.crate_name()),
                        callback_symbol
                    );
                    push(Ok(callback_operation))?;
                }
            }
            let trait_methods = object.uniffi_trait_methods();
            for method in [
                trait_methods.debug_fmt.as_ref(),
                trait_methods.display_fmt.as_ref(),
                trait_methods.eq_eq.as_ref(),
                trait_methods.eq_ne.as_ref(),
                trait_methods.hash_hash.as_ref(),
                trait_methods.ord_cmp.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                push(operation_definition(
                    &component.ci,
                    &component_key,
                    OperationOwner::Object(owner.clone()),
                    OperationKind::Method,
                    method.name(),
                    method,
                    Some(if method.takes_self_by_arc() {
                        Ownership::Owned
                    } else {
                        Ownership::Borrowed
                    }),
                    None,
                    module_path.clone(),
                    Some((type_path.clone(), object_kind)),
                    crate_owners,
                ))?;
            }
        }
        for record in component.ci.record_definitions() {
            let owner = TypeSourceKey::new(component_key.clone(), record.name().to_owned())
                .map_err(|error| FrontendError::Contract(error.to_string()))?;
            let type_path = record_rust_path(record, &component.ci);
            for constructor in record.constructors() {
                push(operation_definition(
                    &component.ci,
                    &component_key,
                    OperationOwner::Value(owner.clone()),
                    OperationKind::Constructor,
                    constructor.name(),
                    constructor,
                    None,
                    None,
                    module_path.clone(),
                    Some((type_path.clone(), RustObjectKind::Struct)),
                    crate_owners,
                ))?;
            }
            for method in record.methods() {
                push(operation_definition(
                    &component.ci,
                    &component_key,
                    OperationOwner::Value(owner.clone()),
                    OperationKind::Method,
                    method.name(),
                    method,
                    Some(if method.takes_self_by_arc() {
                        Ownership::Owned
                    } else {
                        Ownership::Borrowed
                    }),
                    None,
                    module_path.clone(),
                    Some((type_path.clone(), RustObjectKind::Struct)),
                    crate_owners,
                ))?;
            }
        }
        for enum_ in component.ci.enum_definitions() {
            let owner = TypeSourceKey::new(component_key.clone(), enum_.name().to_owned())
                .map_err(|error| FrontendError::Contract(error.to_string()))?;
            let type_path = enum_rust_path(enum_, &component.ci);
            for constructor in enum_.constructors() {
                push(operation_definition(
                    &component.ci,
                    &component_key,
                    OperationOwner::Value(owner.clone()),
                    OperationKind::Constructor,
                    constructor.name(),
                    constructor,
                    None,
                    None,
                    module_path.clone(),
                    Some((type_path.clone(), RustObjectKind::Struct)),
                    crate_owners,
                ))?;
            }
            for method in enum_.methods() {
                push(operation_definition(
                    &component.ci,
                    &component_key,
                    OperationOwner::Value(owner.clone()),
                    OperationKind::Method,
                    method.name(),
                    method,
                    Some(if method.takes_self_by_arc() {
                        Ownership::Owned
                    } else {
                        Ownership::Borrowed
                    }),
                    None,
                    module_path.clone(),
                    Some((type_path.clone(), RustObjectKind::Struct)),
                    crate_owners,
                ))?;
            }
        }
        for callback in component.ci.callback_interface_definitions() {
            let owner = TypeSourceKey::new(component_key.clone(), callback.name().to_owned())
                .map_err(|error| FrontendError::Contract(error.to_string()))?;
            let type_path = RustPath::from_module_path(callback.module_path(), callback.name());
            for (method_id, method) in callback.methods().into_iter().enumerate() {
                push(operation_definition(
                    &component.ci,
                    &component_key,
                    OperationOwner::Callback(owner.clone()),
                    OperationKind::CallbackMethod,
                    method.name(),
                    method,
                    None,
                    Some(method_id as u32),
                    module_path.clone(),
                    Some((type_path.clone(), RustObjectKind::TraitBoth)),
                    crate_owners,
                ))?;
            }
        }
    }
    Ok((definitions, extras))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Projects one callable with its source, receiver, callback and Rust target metadata"
)]
fn operation_definition(
    ci: &ComponentInterface,
    component_key: &ComponentKey,
    owner: OperationOwner,
    kind: OperationKind,
    name: &str,
    callable: &dyn Callable,
    receiver_ownership: Option<Ownership>,
    callback_method_id: Option<u32>,
    _module_path: RustPath,
    type_target: Option<(RustPath, RustObjectKind)>,
    crate_owners: &BTreeMap<String, ComponentKey>,
) -> Result<(OperationDefinition, OperationExtra), FrontendError> {
    let source_key =
        OperationSourceKey::new(component_key.clone(), owner.clone(), kind, name.to_owned())
            .map_err(|error| FrontendError::Contract(error.to_string()))?;
    let callable_arguments = callable.arguments();
    let argument_types = callable_arguments
        .iter()
        .map(|argument| argument.as_type())
        .collect();
    let argument_rust_names = callable_arguments
        .iter()
        .map(|argument| argument.name().to_owned())
        .collect::<Vec<_>>();
    let arguments = callable_arguments
        .into_iter()
        .map(|argument| {
            let definition = ArgumentDefinition::new(
                argument.name().to_lower_camel_case(),
                convert_type(&argument.as_type(), crate_owners)?,
                if argument.is_borrowed_bytes_mut() {
                    if callable.rust_async() {
                        return Err(FrontendError::InvalidMetadata(format!(
                            "async Rust callable {source_key} cannot take a [ByMutRef] argument"
                        )));
                    }
                    Ownership::BorrowedMut
                } else if argument.is_borrowed() {
                    Ownership::Borrowed
                } else {
                    Ownership::Owned
                },
            )
            .map_err(|error| FrontendError::Contract(error.to_string()))?;
            Ok::<_, FrontendError>(match argument.default_value() {
                Some(default) => definition.with_default(convert_default(default)),
                None => definition,
            })
        })
        .collect::<Result<Vec<_>, FrontendError>>()?;
    let return_type = callable
        .return_type()
        .map(|ty| convert_type(ty, crate_owners))
        .transpose()?;
    let throws = callable
        .throws_type()
        .map(|ty| source_key_for_type(ty, crate_owners))
        .transpose()?;
    let private_symbol = callable.ffi_func().name().to_owned();
    let module_path =
        RustPath::from_module_path(callable.module_path().unwrap_or(ci.crate_name()), "");
    let debug_name = format!("{}.{name}", ci.namespace());
    let public_name = if kind == OperationKind::Constructor && name == "new" {
        "new".to_owned()
    } else {
        name.to_lower_camel_case()
    };
    let mut definition = OperationDefinition::new(
        source_key,
        public_name,
        debug_name,
        private_symbol.clone(),
        OperationSignature {
            arguments,
            return_type,
            async_kind: if callable.is_async() {
                AsyncKind::Async
            } else {
                AsyncKind::Sync
            },
            throws,
        },
    )
    .map_err(|error| FrontendError::Contract(error.to_string()))?;
    if let Some(ownership) = receiver_ownership {
        definition = definition.with_receiver(ReceiverDefinition { ownership });
    }
    if let Some(method_id) = callback_method_id {
        definition = definition.with_callback_method_id(method_id);
    }
    Ok((
        definition,
        OperationExtra {
            rust_async: callable.rust_async(),
            rust_return_is_result: callable.rust_return_is_result(),
            rust_stream_item_is_result: callable.rust_stream_item_is_result(),
            module_path,
            type_path: type_target.as_ref().map(|(path, _)| path.clone()),
            object_kind: type_target.map(|(_, kind)| kind),
            item_name: callable.rust_name().to_owned(),
            argument_rust_names,
            argument_types,
            return_type: callable.return_type().cloned(),
            receiver_ownership,
        },
    ))
}

fn collect_callback_metadata(
    components: &[&Component<JsConfig>],
    js_operations: &[JsOperation],
    operations: &[IdentifiedOperation],
    types: &[IdentifiedType],
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
    crate_owners: &BTreeMap<String, ComponentKey>,
) -> Result<Vec<CallbackUseSite>, FrontendError> {
    let mut contracts = Vec::new();
    for component in components {
        for metadata in component.ci.callback_use_sites() {
            let component_key = crate_owners
                .get(&crate_root(&metadata.module_path))
                .cloned()
                .ok_or_else(|| FrontendError::InvalidMetadata(metadata.module_path.clone()))?;
            for (kind, owner) in
                metadata_operation_owners(metadata, &component_key, type_extras, js_operations)?
            {
                let source_key = OperationSourceKey::new(
                    component_key.clone(),
                    owner,
                    kind,
                    metadata.operation_name.clone(),
                )
                .map_err(|error| FrontendError::InvalidMetadata(error.to_string()))?;
                let operation = operations
                    .iter()
                    .find(|operation| operation.definition.source_key == source_key)
                    .ok_or_else(|| {
                        FrontendError::InvalidMetadata(format!(
                            "callback contract references unknown operation {source_key}"
                        ))
                    })?;
                let js_operation = js_operations
                    .iter()
                    .find(|candidate| candidate.id == operation.id)
                    .ok_or_else(|| FrontendError::InvalidMetadata(source_key.to_string()))?;
                let path = map_callback_path(js_operation, &metadata.path, type_extras)?;
                let callback_type =
                    callback_type_for_path(operation, &path, types).ok_or_else(|| {
                        FrontendError::InvalidMetadata(format!(
                            "callback contract path {} does not resolve to a callback in {}",
                            metadata.path, source_key
                        ))
                    })?;
                contracts.push(CallbackUseSite {
                    operation_id: operation.id,
                    callback_type,
                    path,
                    contract: CallbackContract {
                        retention: match metadata.contract.retention {
                            uniffi_meta::CallbackRetention::Scoped => {
                                uniffi_js_engine_schema::CallbackRetention::Scoped
                            }
                            uniffi_meta::CallbackRetention::Retained => {
                                uniffi_js_engine_schema::CallbackRetention::Retained
                            }
                        },
                        threading: match metadata.contract.threading {
                            uniffi_meta::CallbackThreading::CallingThread => {
                                uniffi_js_engine_schema::CallbackThreading::CallingThread
                            }
                            uniffi_meta::CallbackThreading::MayCrossThread => {
                                uniffi_js_engine_schema::CallbackThreading::MayCrossThread
                            }
                        },
                        reentrancy: match metadata.contract.reentrancy {
                            uniffi_meta::CallbackReentrancy::Forbidden => {
                                uniffi_js_engine_schema::CallbackReentrancy::Forbidden
                            }
                            uniffi_meta::CallbackReentrancy::Allowed => {
                                uniffi_js_engine_schema::CallbackReentrancy::Allowed
                            }
                        },
                    },
                });
            }
        }
    }
    contracts.sort_by_key(|contract| (contract.operation_id, contract.path.clone()));
    Ok(contracts)
}

fn metadata_operation_owners(
    metadata: &CallbackUseSiteMetadata,
    component_key: &ComponentKey,
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
    js_operations: &[JsOperation],
) -> Result<Vec<(OperationKind, OperationOwner)>, FrontendError> {
    Ok(match metadata.operation_kind {
        CallbackOperationKind::Function => {
            let kind = js_operations
                .iter()
                .find(|operation| {
                    operation.source_key.component() == component_key
                        && operation.source_key.owner() == &OperationOwner::Namespace
                        && operation.source_key.name() == metadata.operation_name
                })
                .filter(|operation| {
                    matches!(&operation.return_type, Some(ValueType::OutputStream { .. }))
                })
                .map(|_| OperationKind::OutputStreamStart)
                .unwrap_or(OperationKind::Function);
            vec![(kind, OperationOwner::Namespace)]
        }
        CallbackOperationKind::Constructor | CallbackOperationKind::Method => {
            let owner_name = metadata.owner.as_deref().ok_or_else(|| {
                FrontendError::InvalidMetadata(format!(
                    "callback contract for {} is missing its owner",
                    metadata.operation_name
                ))
            })?;
            let owner = TypeSourceKey::new(component_key.clone(), owner_name.to_owned())
                .map_err(|error| FrontendError::InvalidMetadata(error.to_string()))?;
            if metadata.operation_kind == CallbackOperationKind::Constructor {
                vec![(OperationKind::Constructor, OperationOwner::Object(owner))]
            } else if matches!(
                type_extras.get(&owner).map(|extra| &extra.kind),
                Some(JsTypeKind::Object {
                    kind: ObjectKind::TraitBoth | ObjectKind::TraitForeignOnly,
                })
            ) {
                if matches!(
                    type_extras.get(&owner).map(|extra| &extra.kind),
                    Some(JsTypeKind::Object {
                        kind: ObjectKind::TraitBoth,
                    })
                ) {
                    // A Both trait has two canonical directions.  The same
                    // source contract validates both operation legs.
                    vec![
                        (OperationKind::Method, OperationOwner::Object(owner.clone())),
                        (
                            OperationKind::CallbackMethod,
                            OperationOwner::Callback(owner),
                        ),
                    ]
                } else {
                    // ForeignOnly has no JS -> Rust method leg.
                    vec![(
                        OperationKind::CallbackMethod,
                        OperationOwner::Callback(owner),
                    )]
                }
            } else {
                vec![(OperationKind::Method, OperationOwner::Object(owner))]
            }
        }
        CallbackOperationKind::CallbackMethod => {
            let owner_name = metadata.owner.as_deref().ok_or_else(|| {
                FrontendError::InvalidMetadata(format!(
                    "callback contract for {} is missing its owner",
                    metadata.operation_name
                ))
            })?;
            let owner = TypeSourceKey::new(component_key.clone(), owner_name.to_owned())
                .map_err(|error| FrontendError::InvalidMetadata(error.to_string()))?;
            vec![(
                OperationKind::CallbackMethod,
                OperationOwner::Callback(owner),
            )]
        }
    })
}

fn map_callback_path(
    operation: &JsOperation,
    metadata_path: &uniffi_meta::CallbackValuePath,
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
) -> Result<ValuePath, FrontendError> {
    let segments = metadata_path.segments();
    let (mut value, mut index, mut path) = match segments.first() {
        Some(CallbackValuePathSegment::Argument(argument_index)) => {
            let argument = operation
                .arguments
                .get(*argument_index as usize)
                .ok_or_else(|| {
                    FrontendError::InvalidMetadata(format!(
                        "callback contract path {} references missing argument",
                        metadata_path
                    ))
                })?;
            (
                argument.ty.clone(),
                1usize,
                ValuePath::argument(*argument_index),
            )
        }
        Some(CallbackValuePathSegment::Return) => (
            operation.return_type.clone().ok_or_else(|| {
                FrontendError::InvalidMetadata(format!(
                    "callback contract path {} references a missing return",
                    metadata_path
                ))
            })?,
            1usize,
            ValuePath::return_value(),
        ),
        _ => {
            return Err(FrontendError::InvalidMetadata(format!(
                "callback contract path {} must start at argument or return",
                metadata_path
            )))
        }
    };
    while index < segments.len() {
        let (next, canonical_segments, consumed) =
            map_callback_path_segment(&value, &segments[index..], type_extras, metadata_path)?;
        value = next;
        for segment in canonical_segments {
            path = path.then(segment);
        }
        index += consumed;
    }
    Ok(path)
}

fn map_callback_path_segment(
    value: &ValueType,
    segments: &[CallbackValuePathSegment],
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
    full_path: &uniffi_meta::CallbackValuePath,
) -> Result<(ValueType, Vec<ValuePathSegment>, usize), FrontendError> {
    let segment = segments.first().ok_or_else(|| {
        FrontendError::InvalidMetadata(format!("empty callback path {full_path}"))
    })?;
    match (value, segment) {
        (ValueType::Optional(inner), _) => {
            map_callback_path_segment(inner, segments, type_extras, full_path)
        }
        (ValueType::Sequence(inner), CallbackValuePathSegment::SequenceItem)
        | (ValueType::InputStream { item: inner, .. }, CallbackValuePathSegment::SequenceItem)
        | (ValueType::OutputStream { item: inner, .. }, CallbackValuePathSegment::SequenceItem) => {
            Ok(((*inner.clone()), vec![ValuePathSegment::SequenceItem], 1))
        }
        (ValueType::Set(inner), CallbackValuePathSegment::SetItem) => {
            Ok(((*inner.clone()), vec![ValuePathSegment::SetItem], 1))
        }
        (ValueType::Map(key, _), CallbackValuePathSegment::MapKey) => {
            Ok(((*key.clone()), vec![ValuePathSegment::MapKey], 1))
        }
        (ValueType::Map(_, value), CallbackValuePathSegment::MapValue) => {
            Ok(((*value.clone()), vec![ValuePathSegment::MapValue], 1))
        }
        (ValueType::Named(key), CallbackValuePathSegment::Field(name)) => {
            let ty = type_extras
                .get(key)
                .ok_or_else(|| FrontendError::InvalidMetadata(key.to_string()))?;
            let fields = match &ty.source_kind {
                SourceTypeKind::Record { fields } => fields,
                SourceTypeKind::Custom { builtin, .. } => {
                    return map_callback_path_segment(builtin, segments, type_extras, full_path)
                }
                _ => {
                    return Err(FrontendError::InvalidMetadata(format!(
                        "field {name:?} is not present at {full_path}"
                    )))
                }
            };
            let field = fields
                .iter()
                .find(|field| field.rust_name == *name)
                .ok_or_else(|| FrontendError::InvalidMetadata(format!("unknown field {name:?}")))?;
            Ok((
                field.ty.clone(),
                vec![ValuePathSegment::Field(field.public_name.clone())],
                1,
            ))
        }
        (ValueType::Named(key), CallbackValuePathSegment::Variant(name)) => {
            let ty = type_extras
                .get(key)
                .ok_or_else(|| FrontendError::InvalidMetadata(key.to_string()))?;
            let variants = match &ty.source_kind {
                SourceTypeKind::Enum { variants } | SourceTypeKind::Error { variants } => variants,
                SourceTypeKind::Custom { builtin, .. } => {
                    return map_callback_path_segment(builtin, segments, type_extras, full_path)
                }
                _ => {
                    return Err(FrontendError::InvalidMetadata(format!(
                        "variant {name:?} is not present at {full_path}"
                    )))
                }
            };
            let variant = variants
                .iter()
                .find(|variant| variant.rust_name == *name)
                .ok_or_else(|| {
                    FrontendError::InvalidMetadata(format!("unknown variant {name:?}"))
                })?;
            // A variant only changes the lookup context.  The following field
            // segment resolves against the variant in the next call.
            let field = segments.get(1).and_then(|segment| match segment {
                CallbackValuePathSegment::Field(name) => {
                    variant.fields.iter().find(|field| field.rust_name == *name)
                }
                _ => None,
            });
            let field = field.ok_or_else(|| {
                FrontendError::InvalidMetadata(format!(
                    "variant {name:?} must be followed by a field"
                ))
            })?;
            Ok((
                field.ty.clone(),
                vec![
                    ValuePathSegment::Variant(variant.public_name.clone()),
                    ValuePathSegment::Field(field.public_name.clone()),
                ],
                2,
            ))
        }
        _ => Err(FrontendError::InvalidMetadata(format!(
            "callback path segment {segment:?} does not match value at {full_path}"
        ))),
    }
}

fn build_bridge_input(
    components: &[IdentifiedComponent],
    types: &[IdentifiedType],
    operations: &[IdentifiedOperation],
    callbacks: Vec<CallbackUseSite>,
    streams: Vec<StreamUseSite>,
    close_policy: ClosePolicy,
) -> BridgePlanInput {
    let full_capabilities = [
        Capability::Primitive,
        Capability::String,
        Capability::Bytes,
        Capability::BigInt,
        Capability::Optional,
        Capability::Sequence,
        Capability::Map,
        Capability::Set,
        Capability::Record,
        Capability::Enum,
        Capability::DeclaredError,
        Capability::ObjectLease,
        Capability::SyncCall,
        Capability::AsyncCall,
        Capability::Callback,
        Capability::RetainedCallback,
        Capability::AsyncCallback,
        Capability::FallibleCallback,
        Capability::CallbackReentrancy,
        Capability::CrossThreadCallback,
        Capability::InputStream,
        Capability::OutputStream,
    ];
    let targets = [
        EngineKind::Napi,
        EngineKind::WasmBindgen,
        EngineKind::OhosNapi,
    ]
    .into_iter()
    .map(|engine| EngineCapabilities::new(engine, full_capabilities))
    .collect();
    BridgePlanInput {
        components: components.to_vec(),
        types: types.to_vec(),
        operations: operations
            .iter()
            .cloned()
            .map(PlannedOperation::new)
            .collect(),
        callbacks,
        streams,
        targets,
        close_policy,
    }
}

fn build_rust_bridge_plan(
    api: &JsApiIr,
    type_ids: &BTreeMap<TypeSourceKey, uniffi_js_abi::TypeId>,
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
    operation_extras: &BTreeMap<OperationSourceKey, OperationExtra>,
    callbacks: &[CallbackUseSite],
    streams: &[StreamUseSite],
    build_targets: &[PublicTarget],
) -> Result<RustBridgePlan, FrontendError> {
    let named_types = build_named_type_plans(api, type_ids, type_extras)?;
    let mut operations = Vec::with_capacity(api.operations.len());
    let mut synthetic_operations = Vec::new();
    let mut next_synthetic_id = api
        .operations
        .iter()
        .map(|operation| operation.id.index())
        .max()
        .map(|id| id.saturating_add(1))
        .unwrap_or(0);
    for operation in &api.operations {
        let receiver = operation.receiver.as_ref().map(|receiver| {
            let is_object = matches!(operation.source_key.owner(), OperationOwner::Object(_));
            RustReceiverBinding {
                rust_type: if is_object {
                    RustType::Scalar(uniffi_js_abi::ScalarType::U64)
                } else {
                    type_extras
                        .get(match operation.source_key.owner() {
                            OperationOwner::Value(key) => key,
                            OperationOwner::Object(key) => key,
                            _ => unreachable!("receiver only exists for value/object owners"),
                        })
                        .map(|extra| RustType::Path(extra.rust_path.clone()))
                        .unwrap_or(RustType::Unit)
                },
                carrier: if is_object {
                    RustCarrier::OpaqueHandle
                } else {
                    RustCarrier::LocalAdapter
                },
                ownership: operation_extras
                    .get(&operation.source_key)
                    .and_then(|extra| extra.receiver_ownership)
                    .unwrap_or(Ownership::Borrowed),
                conversion: if is_object {
                    ConversionRecipe::Object(receiver.object_type)
                } else {
                    match api
                        .types
                        .iter()
                        .find(|ty| ty.id == receiver.object_type)
                        .map(|ty| &ty.kind)
                    {
                        Some(JsTypeKind::Record { .. }) => {
                            ConversionRecipe::Record(receiver.object_type)
                        }
                        Some(JsTypeKind::Enum { .. }) => {
                            ConversionRecipe::Enum(receiver.object_type)
                        }
                        Some(JsTypeKind::Error { .. }) => {
                            ConversionRecipe::Error(receiver.object_type)
                        }
                        _ => ConversionRecipe::Identity,
                    }
                },
            }
        });
        let extra = operation_extras.get(&operation.source_key).ok_or_else(|| {
            FrontendError::Contract(format!(
                "missing Rust operation extra {}",
                operation.source_key
            ))
        })?;
        if extra.argument_rust_names.len() != operation.arguments.len()
            || extra.argument_types.len() != operation.arguments.len()
        {
            return Err(FrontendError::Contract(format!(
                "Rust argument metadata length mismatch for {}",
                operation.source_key
            )));
        }
        let callback_role = matches!(operation.source_key.owner(), OperationOwner::Callback(_))
            || callbacks
                .iter()
                .any(|contract| contract.operation_id == operation.id);
        let arguments = operation
            .arguments
            .iter()
            .enumerate()
            .map(|(index, argument)| {
                let (mut rust_type, carrier, conversion) =
                    rust_binding_for_type(&argument.ty, api, type_ids, type_extras, callback_role)?;
                preserve_rust_boxes(&extra.argument_types[index], &mut rust_type)?;
                Ok(RustArgumentBinding {
                    public_name: argument.public_name.clone(),
                    rust_name: extra.argument_rust_names[index].clone(),
                    rust_type,
                    carrier,
                    ownership: argument.ownership,
                    conversion,
                })
            })
            .collect::<Result<Vec<_>, FrontendError>>()?;
        let return_value = operation
            .return_type
            .as_ref()
            .map(|ty| {
                let (mut rust_type, carrier, conversion) =
                    rust_binding_for_type(ty, api, type_ids, type_extras, callback_role)?;
                let source = extra.return_type.as_ref().ok_or_else(|| {
                    FrontendError::Contract("missing Rust return type metadata".to_owned())
                })?;
                preserve_rust_boxes(source, &mut rust_type)?;
                Ok(RustReturnBinding {
                    rust_type,
                    carrier,
                    ownership: Ownership::Owned,
                    conversion,
                })
            })
            .transpose()?;
        let throws = operation
            .throws
            .as_ref()
            .and_then(|key| type_ids.get(key).copied());
        let mut resource_hooks = Vec::new();
        if operation.receiver.is_some() {
            resource_hooks.push(RustResourceHook::AcquireObject);
        }
        let mut stream_resources = Vec::new();
        for stream in streams
            .iter()
            .filter(|stream| stream.operation_id == operation.id)
        {
            let js_operation = api
                .operations
                .iter()
                .find(|candidate| candidate.id == operation.id)
                .ok_or_else(|| {
                    FrontendError::Contract(format!(
                        "missing JavaScript operation for stream operation={} path={}",
                        operation.source_key, stream.path
                    ))
                })?;
            let stream_type = uniffi_js_engine_schema::value_type_for_path(
                js_operation,
                &stream.path,
                &api.types,
            )
            .ok_or_else(|| {
                FrontendError::Contract(format!(
                    "stream path does not resolve to a value for operation={} path={}",
                    operation.source_key, stream.path
                ))
            })?;
            let (item_type, error_type, is_send, direction) = match stream_type {
                ValueType::InputStream {
                    item,
                    error,
                    is_send,
                } => (*item, error, is_send, StreamDirection::Input),
                ValueType::OutputStream {
                    item,
                    error,
                    is_send,
                } => (*item, error, is_send, StreamDirection::Output),
                _ => {
                    return Err(FrontendError::Contract(format!(
                        "stream path does not resolve to an input/output stream for operation={} path={}",
                        operation.source_key, stream.path
                    )))
                }
            };
            if direction != stream.contract.direction {
                return Err(FrontendError::Contract(format!(
                    "stream direction mismatch for operation={} path={}",
                    operation.source_key, stream.path
                )));
            }
            let mut item = rust_value_binding_for_value_type(
                &item_type,
                api,
                type_ids,
                type_extras,
                callback_role,
            )?;
            let mut error = rust_stream_error_binding(
                error_type.as_deref(),
                api,
                type_ids,
                type_extras,
                callback_role,
            )?;
            let segments = stream.path.segments();
            let root = match segments.first() {
                Some(ValuePathSegment::Argument(index)) => {
                    arguments
                        .get(*index as usize)
                        .map(|binding| RustValueBinding {
                            rust_type: binding.rust_type.clone(),
                            carrier: binding.carrier,
                            conversion: binding.conversion.clone(),
                        })
                }
                Some(ValuePathSegment::Return) => {
                    return_value.as_ref().map(|binding| RustValueBinding {
                        rust_type: binding.rust_type.clone(),
                        carrier: binding.carrier,
                        conversion: binding.conversion.clone(),
                    })
                }
                _ => None,
            };
            let source_stream = root
                .as_ref()
                .and_then(|binding| rust_type_at_path(binding, &segments[1..], &named_types));
            match source_stream {
                Some(
                    RustType::Stream {
                        item: item_type,
                        error: error_type,
                        ..
                    }
                    | RustType::InputStream {
                        item: item_type,
                        error: error_type,
                        ..
                    },
                ) => {
                    item.rust_type = *item_type;
                    error.rust_type = *error_type;
                }
                _ => {
                    return Err(FrontendError::Contract(
                        "stream Rust type path does not resolve".to_owned(),
                    ))
                }
            }
            let hooks = match stream.contract.direction {
                StreamDirection::Input => vec![
                    RustResourceHook::StartInputStream,
                    RustResourceHook::PullInputStream,
                    RustResourceHook::CancelInputStream,
                    RustResourceHook::CloseInputStream,
                ],
                StreamDirection::Output => vec![
                    RustResourceHook::StartOutputStream,
                    RustResourceHook::PullOutputStream,
                    RustResourceHook::CancelOutputStream,
                    RustResourceHook::CloseOutputStream,
                ],
            };
            resource_hooks.extend(hooks.iter().copied());
            let slot_kinds = match stream.contract.direction {
                StreamDirection::Input => [
                    (
                        OperationKind::InputStreamPull,
                        RustResourceHook::PullInputStream,
                    ),
                    (
                        OperationKind::InputStreamCancel,
                        RustResourceHook::CancelInputStream,
                    ),
                ]
                .into_iter()
                .collect::<Vec<_>>(),
                StreamDirection::Output => [
                    (
                        OperationKind::OutputStreamNext,
                        RustResourceHook::PullOutputStream,
                    ),
                    (
                        OperationKind::OutputStreamCancel,
                        RustResourceHook::CancelOutputStream,
                    ),
                ]
                .into_iter()
                .collect::<Vec<_>>(),
            };
            let mut slot_operation_ids = BTreeMap::new();
            if stream.contract.direction == StreamDirection::Output
                && stream.path.segments() == [ValuePathSegment::Return]
            {
                slot_operation_ids.insert(OperationKind::OutputStreamStart, operation.id);
            }
            for (kind, hook) in slot_kinds {
                let operation_id = uniffi_js_abi::OperationId::new(next_synthetic_id);
                next_synthetic_id = next_synthetic_id.saturating_add(1);
                let slot_name = format!(
                    "{}__stream_{}_{}",
                    operation.source_key.name(),
                    stream.id.index(),
                    stream_operation_suffix(kind)
                );
                let source_key = OperationSourceKey::new(
                    operation.source_key.component().clone(),
                    operation.source_key.owner().clone(),
                    kind,
                    slot_name,
                )
                .map_err(|error| FrontendError::Contract(error.to_string()))?;
                slot_operation_ids.insert(kind, operation_id);
                synthetic_operations.push(RustOperationPlan {
                    operation_id,
                    source_key,
                    component_id: operation.component_id,
                    owner: operation.source_key.owner().clone(),
                    kind,
                    async_kind: AsyncKind::Async,
                    rust_async: true,
                    rust_return_is_result: false,
                    rust_stream_item_is_result: false,
                    callback_method_id: None,
                    call_target: RustCallTarget::StreamHook {
                        parent: operation.id,
                        use_site_id: stream.id,
                        hook,
                    },
                    receiver: Some(stream_handle_binding(stream.contract.direction)),
                    arguments: Vec::new(),
                    return_value: if matches!(
                        kind,
                        OperationKind::InputStreamCancel | OperationKind::OutputStreamCancel
                    ) {
                        None
                    } else {
                        Some(stream_step_return_binding(&item, &error))
                    },
                    throws: None,
                    resource_hooks: vec![hook],
                    stream_resources: Vec::new(),
                });
            }
            stream_resources.push(RustStreamResourceGroup {
                id: stream.id,
                path: stream.path.clone(),
                direction: stream.contract.direction,
                item,
                error,
                is_send,
                hooks,
                slot_operation_ids,
            });
        }
        resource_hooks.sort();
        resource_hooks.dedup();
        let call_target = match (operation.source_key.owner(), operation.kind) {
            (OperationOwner::Namespace, OperationKind::Function)
            | (OperationOwner::Namespace, OperationKind::OutputStreamStart) => {
                RustCallTarget::FreeFunction {
                    module: extra.module_path.clone(),
                    item: extra.item_name.clone(),
                }
            }
            (OperationOwner::Object(_), OperationKind::Constructor)
            | (OperationOwner::Value(_), OperationKind::Constructor) => {
                RustCallTarget::Constructor {
                    object: extra.type_path.clone().ok_or_else(|| {
                        FrontendError::Contract("constructor missing Rust type path".to_owned())
                    })?,
                    object_kind: extra.object_kind.unwrap_or(RustObjectKind::Struct),
                    item: extra.item_name.clone(),
                }
            }
            (OperationOwner::Object(_), OperationKind::Method)
            | (OperationOwner::Value(_), OperationKind::Method) => RustCallTarget::Method {
                object: extra.type_path.clone().ok_or_else(|| {
                    FrontendError::Contract("method missing Rust type path".to_owned())
                })?,
                object_kind: extra.object_kind.unwrap_or(RustObjectKind::Struct),
                callback_method_id: operation.callback_method_id,
                item: extra.item_name.clone(),
            },
            (OperationOwner::Callback(owner), OperationKind::CallbackMethod) => {
                let callback_type = *type_ids
                    .get(owner)
                    .ok_or_else(|| FrontendError::UnknownTypeOwner(owner.to_string()))?;
                RustCallTarget::CallbackMethod {
                    callback: extra.type_path.clone().ok_or_else(|| {
                        FrontendError::Contract("callback method missing Rust type path".to_owned())
                    })?,
                    callback_type,
                    method_id: operation.callback_method_id.ok_or_else(|| {
                        FrontendError::Contract("callback method missing method ID".to_owned())
                    })?,
                    item: extra.item_name.clone(),
                }
            }
            _ => {
                return Err(FrontendError::Contract(format!(
                    "unsupported Rust operation target {}",
                    operation.source_key
                )))
            }
        };
        operations.push(RustOperationPlan {
            operation_id: operation.id,
            source_key: operation.source_key.clone(),
            component_id: operation.component_id,
            owner: operation.source_key.owner().clone(),
            kind: operation.kind,
            async_kind: operation.async_kind,
            rust_async: extra.rust_async,
            rust_return_is_result: extra.rust_return_is_result,
            rust_stream_item_is_result: extra.rust_stream_item_is_result,
            callback_method_id: operation.callback_method_id,
            call_target,
            receiver,
            arguments,
            return_value,
            throws,
            resource_hooks,
            stream_resources,
        });
    }
    operations.extend(synthetic_operations);
    operations.sort_by_key(|operation| operation.operation_id);
    for (expected, operation) in operations.iter().enumerate() {
        if operation.operation_id.index() != expected as u32 {
            return Err(FrontendError::Contract(
                "Rust operation plan IDs must remain dense after stream slots are synthesized"
                    .to_owned(),
            ));
        }
    }
    let engines = build_targets
        .iter()
        .copied()
        .map(engine_for_target)
        .map(|engine| {
            (
                engine,
                EngineRustBridgePlan {
                    engine,
                    operations: operations.clone(),
                },
            )
        })
        .collect();
    Ok(RustBridgePlan {
        engines,
        named_types,
    })
}

/// Project the source-side [`TypeExtra`] table into the one Rust lowering
/// table consumed by every engine.  This is intentionally kept in the
/// frontend: it is the only place allowed to inspect `ComponentInterface`
/// and source metadata.  Once this function returns, adapters need only the
/// owned `RustBridgePlan`.
fn build_named_type_plans(
    api: &JsApiIr,
    type_ids: &BTreeMap<TypeSourceKey, uniffi_js_abi::TypeId>,
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
) -> Result<Vec<RustNamedTypePlan>, FrontendError> {
    validate_custom_bindings_acyclic(api, type_extras)?;
    let mut plans = Vec::with_capacity(api.types.len());

    for (index, ty) in api.types.iter().enumerate() {
        let expected_id = uniffi_js_abi::TypeId::new(index as u32);
        if ty.id != expected_id {
            return Err(FrontendError::Contract(format!(
                "named Rust type IDs must be dense: expected {}, found {} for {}",
                expected_id.index(),
                ty.id.index(),
                ty.source_key
            )));
        }
        let extra = type_extras.get(&ty.source_key).ok_or_else(|| {
            FrontendError::Contract(format!(
                "missing TypeExtra for named Rust type {}",
                ty.source_key
            ))
        })?;
        validate_rust_path(&ty.source_key, &extra.rust_path)?;
        validate_public_source_shape(ty, extra)?;
        let kind = build_named_type_kind(ty, extra, api, type_ids, type_extras)?;
        plans.push(RustNamedTypePlan {
            id: ty.id,
            rust_path: extra.rust_path.clone(),
            implemented_traits: extra
                .implemented_traits
                .iter()
                .map(|key| {
                    type_extras
                        .get(key)
                        .map(|extra| extra.rust_path.clone())
                        .ok_or_else(|| FrontendError::UnknownTypeOwner(key.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()?,
            kind,
        });
    }
    Ok(plans)
}

fn validate_custom_bindings_acyclic(
    api: &JsApiIr,
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
) -> Result<(), FrontendError> {
    for ty in &api.types {
        let Some(SourceTypeKind::Custom { builtin, .. }) = type_extras
            .get(&ty.source_key)
            .map(|extra| &extra.source_kind)
        else {
            continue;
        };
        let mut visiting = BTreeSet::new();
        validate_custom_value_acyclic(builtin, type_extras, &mut visiting, &ty.source_key)?;
    }
    Ok(())
}

fn validate_custom_value_acyclic(
    value: &ValueType,
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
    visiting: &mut BTreeSet<TypeSourceKey>,
    owner: &TypeSourceKey,
) -> Result<(), FrontendError> {
    match value {
        ValueType::Named(key) => {
            let Some(extra) = type_extras.get(key) else {
                return Err(FrontendError::UnknownTypeOwner(key.to_string()));
            };
            let SourceTypeKind::Custom { builtin, .. } = &extra.source_kind else {
                return Ok(());
            };
            if !visiting.insert(key.clone()) {
                return Err(FrontendError::Contract(format!(
                    "custom Rust type {} has a recursive builtin binding through {}",
                    owner, key
                )));
            }
            let result = validate_custom_value_acyclic(builtin, type_extras, visiting, owner);
            visiting.remove(key);
            result
        }
        ValueType::Optional(inner)
        | ValueType::Sequence(inner)
        | ValueType::Set(inner)
        | ValueType::InputStream { item: inner, .. }
        | ValueType::OutputStream { item: inner, .. } => {
            validate_custom_value_acyclic(inner, type_extras, visiting, owner)
        }
        ValueType::Map(key, value) => {
            validate_custom_value_acyclic(key, type_extras, visiting, owner)?;
            validate_custom_value_acyclic(value, type_extras, visiting, owner)
        }
        ValueType::Scalar(_) | ValueType::Timestamp | ValueType::Duration => Ok(()),
    }
}

fn validate_rust_path(key: &TypeSourceKey, path: &RustPath) -> Result<(), FrontendError> {
    if path.segments.is_empty() || path.segments.iter().any(String::is_empty) {
        return Err(FrontendError::Contract(format!(
            "named Rust type {} is missing a complete Rust path",
            key
        )));
    }
    Ok(())
}

fn validate_public_source_shape(ty: &JsType, extra: &TypeExtra) -> Result<(), FrontendError> {
    let mismatch = || {
        FrontendError::Contract(format!(
            "Rust named type shape does not match public graph for {}",
            ty.source_key
        ))
    };
    match (&ty.kind, &extra.kind, &extra.source_kind) {
        (
            JsTypeKind::Record {
                fields: public_fields,
            },
            JsTypeKind::Record {
                fields: extra_fields,
            },
            SourceTypeKind::Record {
                fields: source_fields,
            },
        ) => {
            if public_fields.len() != source_fields.len()
                || extra_fields.len() != source_fields.len()
                || public_fields
                    .iter()
                    .zip(source_fields)
                    .any(|(public, source)| {
                        public.public_name != source.public_name || public.ty != source.ty
                    })
            {
                return Err(mismatch());
            }
        }
        (
            JsTypeKind::Enum {
                variants: public_variants,
            },
            JsTypeKind::Enum {
                variants: extra_variants,
            },
            SourceTypeKind::Enum {
                variants: source_variants,
            },
        )
        | (
            JsTypeKind::Error {
                variants: public_variants,
            },
            JsTypeKind::Error {
                variants: extra_variants,
            },
            SourceTypeKind::Error {
                variants: source_variants,
            },
        ) => {
            validate_public_variants(public_variants, extra_variants, source_variants)?;
        }
        (
            JsTypeKind::Custom {
                builtin: public_builtin,
                ..
            },
            JsTypeKind::Custom {
                builtin: extra_builtin,
                ..
            },
            SourceTypeKind::Custom {
                builtin: source_builtin,
                ..
            },
        ) if public_builtin == source_builtin && extra_builtin == source_builtin => {}
        (
            JsTypeKind::Object { kind: public_kind },
            JsTypeKind::Object { kind: extra_kind },
            SourceTypeKind::Object {
                kind: source_kind, ..
            },
        ) if public_kind == extra_kind && public_kind == source_kind => {}
        (JsTypeKind::Callback, JsTypeKind::Callback, SourceTypeKind::Callback) => {}
        _ => return Err(mismatch()),
    }
    Ok(())
}

fn validate_public_variants(
    public_variants: &[JsVariant],
    extra_variants: &[JsVariant],
    source_variants: &[SourceVariant],
) -> Result<(), FrontendError> {
    if public_variants.len() != source_variants.len()
        || extra_variants.len() != source_variants.len()
    {
        return Err(FrontendError::Contract(
            "named Rust enum/error variant shape does not match public graph".to_owned(),
        ));
    }
    for ((public, extra), source) in public_variants
        .iter()
        .zip(extra_variants)
        .zip(source_variants)
    {
        if public.public_name != source.public_name
            || extra.public_name != source.public_name
            || public.fields.len() != source.fields.len()
            || extra.fields.len() != source.fields.len()
        {
            return Err(FrontendError::Contract(
                "named Rust enum/error variant shape does not match public graph".to_owned(),
            ));
        }
        for ((public_field, extra_field), source_field) in
            public.fields.iter().zip(&extra.fields).zip(&source.fields)
        {
            if public_field.public_name != source_field.public_name
                || public_field.ty != source_field.ty
                || extra_field.public_name != source_field.public_name
                || extra_field.ty != source_field.ty
            {
                return Err(FrontendError::Contract(
                    "named Rust enum/error field shape does not match public graph".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

fn build_named_type_kind(
    ty: &JsType,
    extra: &TypeExtra,
    api: &JsApiIr,
    type_ids: &BTreeMap<TypeSourceKey, uniffi_js_abi::TypeId>,
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
) -> Result<RustNamedTypeKind, FrontendError> {
    match &extra.source_kind {
        SourceTypeKind::Record { fields } => Ok(RustNamedTypeKind::Record {
            fields: build_named_fields(
                fields,
                api,
                type_ids,
                type_extras,
                &format!("record {}", ty.source_key),
            )?,
        }),
        SourceTypeKind::Enum { variants } => Ok(RustNamedTypeKind::Enum {
            variants: build_enum_variants(
                variants,
                api,
                type_ids,
                type_extras,
                &format!("enum {}", ty.source_key),
            )?,
        }),
        SourceTypeKind::Error { variants } => Ok(RustNamedTypeKind::Error {
            variants: build_enum_variants(
                variants,
                api,
                type_ids,
                type_extras,
                &format!("error {}", ty.source_key),
            )?,
        }),
        SourceTypeKind::Custom {
            builtin,
            rust_builtin,
        } => {
            let mut inner =
                rust_value_binding_for_value_type(builtin, api, type_ids, type_extras, false)?;
            preserve_rust_boxes(rust_builtin, &mut inner.rust_type)?;
            let tag_path = extra.tag_path.clone().ok_or_else(|| {
                FrontendError::Contract(format!(
                    "custom Rust type {} is missing its normalized UniFfiTag path",
                    ty.source_key
                ))
            })?;
            validate_custom_tag_path(&ty.source_key, &tag_path)?;
            let id = ty.id;
            Ok(RustNamedTypeKind::Custom {
                tag_path,
                conversion: ConversionRecipe::Custom(id, Box::new(inner.conversion.clone())),
                inner,
            })
        }
        SourceTypeKind::Object { rust_kind, .. } => {
            Ok(RustNamedTypeKind::Object { kind: *rust_kind })
        }
        SourceTypeKind::Callback => Ok(RustNamedTypeKind::Callback),
    }
}

fn validate_custom_tag_path(key: &TypeSourceKey, path: &RustPath) -> Result<(), FrontendError> {
    if path.segments.len() != 2 || path.segments[0].is_empty() || path.segments[1] != "UniFfiTag" {
        return Err(FrontendError::Contract(format!(
            "custom Rust type {} has an invalid normalized UniFfiTag path",
            key
        )));
    }
    Ok(())
}

fn build_named_fields(
    fields: &[SourceField],
    api: &JsApiIr,
    type_ids: &BTreeMap<TypeSourceKey, uniffi_js_abi::TypeId>,
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
    scope: &str,
) -> Result<Vec<RustRecordField>, FrontendError> {
    let mut public_names = BTreeMap::<String, u32>::new();
    let mut rust_names = BTreeMap::<String, u32>::new();
    fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let order = u32::try_from(index)
                .map_err(|_| FrontendError::Contract(format!("{scope} has too many fields")))?;
            if field.public_name.is_empty() || field.rust_name.is_empty() {
                return Err(FrontendError::Contract(format!(
                    "{scope} field at declaration order {order} is missing public or Rust name"
                )));
            }
            if let Some(previous) = public_names.insert(field.public_name.clone(), order) {
                return Err(FrontendError::Contract(format!(
                    "duplicate public field name {:?} in {scope} (orders {previous} and {order})",
                    field.public_name
                )));
            }
            if let Some(previous) = rust_names.insert(field.rust_name.clone(), order) {
                return Err(FrontendError::Contract(format!(
                    "duplicate Rust field name {:?} in {scope} (orders {previous} and {order})",
                    field.rust_name
                )));
            }
            Ok(RustRecordField {
                public_name: field.public_name.clone(),
                rust_name: field.rust_name.clone(),
                declaration_order: order,
                binding: rust_field_binding(field, api, type_ids, type_extras)?,
            })
        })
        .collect()
}

fn build_enum_variants(
    variants: &[SourceVariant],
    api: &JsApiIr,
    type_ids: &BTreeMap<TypeSourceKey, uniffi_js_abi::TypeId>,
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
    scope: &str,
) -> Result<Vec<RustEnumVariant>, FrontendError> {
    let mut public_names = BTreeMap::<String, u32>::new();
    let mut rust_names = BTreeMap::<String, u32>::new();
    variants
        .iter()
        .enumerate()
        .map(|(index, variant)| {
            let order = u32::try_from(index)
                .map_err(|_| FrontendError::Contract(format!("{scope} has too many variants")))?;
            if variant.public_name.is_empty() || variant.rust_name.is_empty() {
                return Err(FrontendError::Contract(format!(
                    "{scope} variant at declaration order {order} is missing public or Rust name"
                )));
            }
            if let Some(previous) = public_names.insert(variant.public_name.clone(), order) {
                return Err(FrontendError::Contract(format!(
                    "duplicate public variant name {:?} in {scope} (orders {previous} and {order})",
                    variant.public_name
                )));
            }
            if let Some(previous) = rust_names.insert(variant.rust_name.clone(), order) {
                return Err(FrontendError::Contract(format!(
                    "duplicate Rust variant name {:?} in {scope} (orders {previous} and {order})",
                    variant.rust_name
                )));
            }
            let payload = match variant.shape {
                SourceVariantShape::Unit => {
                    if !variant.fields.is_empty() {
                        return Err(FrontendError::Contract(format!(
                            "{scope} variant {:?} is unit but has fields",
                            variant.public_name
                        )));
                    }
                    RustVariantPayload::Unit
                }
                SourceVariantShape::Named => RustVariantPayload::Named(build_named_fields(
                    &variant.fields,
                    api,
                    type_ids,
                    type_extras,
                    &format!("{scope} variant {}", variant.public_name),
                )?),
                SourceVariantShape::Tuple => {
                    let mut public_names = BTreeSet::new();
                    RustVariantPayload::Tuple(
                        variant
                            .fields
                            .iter()
                            .enumerate()
                            .map(|(field_index, field)| {
                            let declaration_order = u32::try_from(field_index).map_err(|_| {
                                FrontendError::Contract(format!(
                                    "{scope} variant {:?} has too many tuple fields",
                                    variant.public_name
                                ))
                            })?;
                            if field.public_name.is_empty()
                                || !public_names.insert(field.public_name.clone())
                            {
                                return Err(FrontendError::Contract(format!(
                                    "{scope} variant {:?} has an invalid tuple public field name at declaration order {declaration_order}",
                                    variant.public_name
                                )));
                            }
                            Ok(RustTupleField {
                                public_name: field.public_name.clone(),
                                declaration_order,
                                binding: rust_field_binding(field, api, type_ids, type_extras)?,
                            })
                            })
                            .collect::<Result<Vec<_>, FrontendError>>()?,
                    )
                }
            };
            Ok(RustEnumVariant {
                public_name: variant.public_name.clone(),
                rust_name: variant.rust_name.clone(),
                declaration_order: order,
                payload,
            })
        })
        .collect()
}

fn rust_type_at_path(
    binding: &RustValueBinding,
    path: &[ValuePathSegment],
    named_types: &[RustNamedTypePlan],
) -> Option<RustType> {
    if let Some(inner) = binding.unboxed() {
        return rust_type_at_path(&inner, path, named_types);
    }
    let descend = |ty: &RustType, conversion: &ConversionRecipe, rest: &[ValuePathSegment]| {
        rust_type_at_path(
            &RustValueBinding {
                rust_type: ty.clone(),
                carrier: binding.carrier,
                conversion: conversion.clone(),
            },
            rest,
            named_types,
        )
    };
    if let (RustType::Option(inner), ConversionRecipe::Optional(conversion)) =
        (&binding.rust_type, &binding.conversion)
    {
        return descend(inner, conversion, path);
    }
    if let ConversionRecipe::Custom(id, _) = &binding.conversion {
        if let RustNamedTypeKind::Custom { inner, .. } = &named_types.get(id.index() as usize)?.kind
        {
            return rust_type_at_path(inner, path, named_types);
        }
    }
    if path.is_empty() {
        return Some(binding.rust_type.clone());
    }
    match (&binding.rust_type, &binding.conversion, &path[0]) {
        (
            RustType::Sequence(inner),
            ConversionRecipe::Sequence(conversion),
            ValuePathSegment::SequenceItem,
        )
        | (RustType::Set(inner), ConversionRecipe::Set(conversion), ValuePathSegment::SetItem) => {
            descend(inner, conversion, &path[1..])
        }
        (RustType::Map(key, _), ConversionRecipe::Map(conversion, _), ValuePathSegment::MapKey) => {
            descend(key, conversion, &path[1..])
        }
        (
            RustType::Map(_, value),
            ConversionRecipe::Map(_, conversion),
            ValuePathSegment::MapValue,
        ) => descend(value, conversion, &path[1..]),
        (
            RustType::Stream { item, .. },
            ConversionRecipe::OutputStream {
                item: conversion, ..
            },
            ValuePathSegment::SequenceItem,
        )
        | (
            RustType::InputStream { item, .. },
            ConversionRecipe::InputStream {
                item: conversion, ..
            },
            ValuePathSegment::SequenceItem,
        ) => descend(item, conversion, &path[1..]),
        (_, ConversionRecipe::Record(id), ValuePathSegment::Field(name)) => {
            let RustNamedTypeKind::Record { fields } = &named_types.get(id.index() as usize)?.kind
            else {
                return None;
            };
            let field = fields.iter().find(|field| field.public_name == *name)?;
            rust_type_at_path(&field.binding, &path[1..], named_types)
        }
        (
            _,
            ConversionRecipe::Enum(id) | ConversionRecipe::Error(id),
            ValuePathSegment::Variant(name),
        ) => {
            let (RustNamedTypeKind::Enum { variants } | RustNamedTypeKind::Error { variants }) =
                &named_types.get(id.index() as usize)?.kind
            else {
                return None;
            };
            let variant = variants
                .iter()
                .find(|variant| variant.public_name == *name)?;
            let ValuePathSegment::Field(field_name) = path.get(1)? else {
                return None;
            };
            let field = match &variant.payload {
                RustVariantPayload::Named(fields) => {
                    &fields
                        .iter()
                        .find(|field| field.public_name == *field_name)?
                        .binding
                }
                RustVariantPayload::Tuple(fields) => {
                    &fields
                        .iter()
                        .find(|field| field.public_name == *field_name)?
                        .binding
                }
                RustVariantPayload::Unit => return None,
            };
            rust_type_at_path(field, &path[2..], named_types)
        }
        _ => None,
    }
}

fn rust_field_binding(
    field: &SourceField,
    api: &JsApiIr,
    type_ids: &BTreeMap<TypeSourceKey, uniffi_js_abi::TypeId>,
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
) -> Result<RustValueBinding, FrontendError> {
    let mut binding =
        rust_value_binding_for_value_type(&field.ty, api, type_ids, type_extras, false)?;
    preserve_rust_boxes(&field.rust_type, &mut binding.rust_type)?;
    Ok(binding)
}

/// The public graph deliberately treats Box<T> as T. Reapply allocation
/// layers from source metadata only to the typed Rust plan, before dropping
/// the parser-facing input. This also preserves boxes inside containers.
fn preserve_rust_boxes(source: &Type, rust: &mut RustType) -> Result<(), FrontendError> {
    match (source, &mut *rust) {
        (Type::Box { inner_type }, _) => {
            preserve_rust_boxes(inner_type, rust)?;
            *rust = RustType::Boxed(Box::new(std::mem::replace(rust, RustType::Unit)));
        }
        (Type::Optional { inner_type }, RustType::Option(inner))
        | (Type::Sequence { inner_type }, RustType::Sequence(inner))
        | (Type::Set { inner_type }, RustType::Set(inner)) => {
            preserve_rust_boxes(inner_type, inner)?;
        }
        (
            Type::Map {
                key_type,
                value_type,
            },
            RustType::Map(key, value),
        ) => {
            preserve_rust_boxes(key_type, key)?;
            preserve_rust_boxes(value_type, value)?;
        }
        (
            Type::Stream {
                item_type,
                error_type,
                ..
            },
            RustType::Stream { item, error, .. },
        )
        | (
            Type::InputStream {
                item_type,
                error_type,
                ..
            },
            RustType::InputStream { item, error, .. },
        ) => {
            preserve_rust_boxes(item_type, item)?;
            if let Some(source_error) = error_type {
                preserve_rust_boxes(source_error, error)?;
            }
        }
        // Vec<u8> is the canonical bytes scalar, not a sequence carrier.
        (Type::Sequence { inner_type }, RustType::Scalar(uniffi_js_abi::ScalarType::Bytes))
            if **inner_type == Type::UInt8 => {}
        (
            Type::Optional { .. }
            | Type::Sequence { .. }
            | Type::Map { .. }
            | Type::Set { .. }
            | Type::Stream { .. }
            | Type::InputStream { .. },
            _,
        ) => {
            return Err(FrontendError::Contract(
                "Rust container does not match source metadata".to_owned(),
            ));
        }
        _ => {}
    }
    Ok(())
}

fn rust_value_binding_for_value_type(
    value_type: &ValueType,
    api: &JsApiIr,
    type_ids: &BTreeMap<TypeSourceKey, uniffi_js_abi::TypeId>,
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
    callback_role: bool,
) -> Result<RustValueBinding, FrontendError> {
    let (rust_type, carrier, conversion) =
        rust_binding_for_type(value_type, api, type_ids, type_extras, callback_role)?;
    Ok(RustValueBinding {
        rust_type,
        carrier,
        conversion,
    })
}

fn rust_stream_error_binding(
    error: Option<&ValueType>,
    api: &JsApiIr,
    type_ids: &BTreeMap<TypeSourceKey, uniffi_js_abi::TypeId>,
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
    callback_role: bool,
) -> Result<RustValueBinding, FrontendError> {
    match error {
        Some(error) => {
            rust_value_binding_for_value_type(error, api, type_ids, type_extras, callback_role)
        }
        None => Ok(RustValueBinding {
            rust_type: RustType::Path(RustPath::new(["std", "convert", "Infallible"])),
            carrier: RustCarrier::Primitive,
            conversion: ConversionRecipe::Identity,
        }),
    }
}

fn stream_handle_binding(direction: StreamDirection) -> RustReceiverBinding {
    let (rust_type, carrier, conversion) = match direction {
        StreamDirection::Input => (
            RustType::Path(RustPath::new(["uniffi", "Handle"])),
            RustCarrier::InputStream,
            ConversionRecipe::Identity,
        ),
        StreamDirection::Output => (
            RustType::Path(RustPath::new(["uniffi", "Handle"])),
            RustCarrier::OutputStream,
            ConversionRecipe::Identity,
        ),
    };
    RustReceiverBinding {
        rust_type,
        carrier,
        ownership: Ownership::Borrowed,
        conversion,
    }
}

fn stream_step_return_binding(
    item: &RustValueBinding,
    error: &RustValueBinding,
) -> RustReturnBinding {
    RustReturnBinding {
        rust_type: RustType::StreamStep {
            item: Box::new(item.rust_type.clone()),
            error: Box::new(error.rust_type.clone()),
        },
        carrier: RustCarrier::StreamStep,
        ownership: Ownership::Owned,
        conversion: ConversionRecipe::StreamStep {
            item: Box::new(item.conversion.clone()),
            error: Box::new(error.conversion.clone()),
        },
    }
}

fn rust_binding_for_type(
    ty: &ValueType,
    api: &JsApiIr,
    type_ids: &BTreeMap<TypeSourceKey, uniffi_js_abi::TypeId>,
    type_extras: &BTreeMap<TypeSourceKey, TypeExtra>,
    callback_role: bool,
) -> Result<(RustType, RustCarrier, ConversionRecipe), FrontendError> {
    Ok(match ty {
        ValueType::Scalar(scalar) => {
            let (carrier, conversion) = match scalar {
                uniffi_js_abi::ScalarType::I64 | uniffi_js_abi::ScalarType::U64 => {
                    (RustCarrier::BigInt, ConversionRecipe::BigInt)
                }
                uniffi_js_abi::ScalarType::Bytes => (RustCarrier::Bytes, ConversionRecipe::Bytes),
                _ => (RustCarrier::Primitive, ConversionRecipe::Identity),
            };
            (RustType::Scalar(*scalar), carrier, conversion)
        }
        ValueType::Timestamp => (
            RustType::Timestamp,
            RustCarrier::Timestamp,
            ConversionRecipe::Timestamp,
        ),
        ValueType::Duration => (
            RustType::Duration,
            RustCarrier::Duration,
            ConversionRecipe::Duration,
        ),
        ValueType::Named(key) => {
            let id = *type_ids
                .get(key)
                .ok_or_else(|| FrontendError::UnknownTypeOwner(key.to_string()))?;
            let kind = api
                .types
                .iter()
                .find(|ty| ty.id == id)
                .map(|ty| &ty.kind)
                .ok_or_else(|| FrontendError::UnknownTypeOwner(key.to_string()))?;
            let path = type_extras
                .get(key)
                .ok_or_else(|| FrontendError::UnknownTypeOwner(key.to_string()))?
                .rust_path
                .clone();
            let (carrier, conversion) = match kind {
                JsTypeKind::Record { .. } => {
                    (RustCarrier::LocalAdapter, ConversionRecipe::Record(id))
                }
                JsTypeKind::Enum { .. } => (RustCarrier::LocalAdapter, ConversionRecipe::Enum(id)),
                JsTypeKind::Error { .. } => {
                    (RustCarrier::LocalAdapter, ConversionRecipe::Error(id))
                }
                JsTypeKind::Custom { builtin, .. } => {
                    let (_, _, inner) =
                        rust_binding_for_type(builtin, api, type_ids, type_extras, callback_role)?;
                    (
                        RustCarrier::LocalAdapter,
                        ConversionRecipe::Custom(id, Box::new(inner)),
                    )
                }
                JsTypeKind::Object {
                    kind: ObjectKind::TraitBoth | ObjectKind::TraitForeignOnly,
                } if callback_role => (RustCarrier::CallbackProxy, ConversionRecipe::Callback(id)),
                JsTypeKind::Object { .. } => {
                    (RustCarrier::OpaqueHandle, ConversionRecipe::Object(id))
                }
                JsTypeKind::Callback => {
                    (RustCarrier::CallbackProxy, ConversionRecipe::Callback(id))
                }
            };
            (RustType::Path(path), carrier, conversion)
        }
        ValueType::Optional(inner) => {
            let (rust, carrier, conversion) =
                rust_binding_for_type(inner, api, type_ids, type_extras, callback_role)?;
            (
                RustType::Option(Box::new(rust)),
                carrier,
                ConversionRecipe::Optional(Box::new(conversion)),
            )
        }
        ValueType::Sequence(inner) => {
            let (rust, _, conversion) =
                rust_binding_for_type(inner, api, type_ids, type_extras, callback_role)?;
            (
                RustType::Sequence(Box::new(rust)),
                RustCarrier::LocalAdapter,
                ConversionRecipe::Sequence(Box::new(conversion)),
            )
        }
        ValueType::Map(key, value) => {
            let (key_rust, _, key_conversion) =
                rust_binding_for_type(key, api, type_ids, type_extras, callback_role)?;
            let (value_rust, _, value_conversion) =
                rust_binding_for_type(value, api, type_ids, type_extras, callback_role)?;
            (
                RustType::Map(Box::new(key_rust), Box::new(value_rust)),
                RustCarrier::LocalAdapter,
                ConversionRecipe::Map(Box::new(key_conversion), Box::new(value_conversion)),
            )
        }
        ValueType::Set(inner) => {
            let (rust, _, conversion) =
                rust_binding_for_type(inner, api, type_ids, type_extras, callback_role)?;
            (
                RustType::Set(Box::new(rust)),
                RustCarrier::LocalAdapter,
                ConversionRecipe::Set(Box::new(conversion)),
            )
        }
        ValueType::InputStream {
            item,
            error,
            is_send,
        } => {
            let (rust, _, conversion) =
                rust_binding_for_type(item, api, type_ids, type_extras, callback_role)?;
            let error_binding = rust_stream_error_binding(
                error.as_deref(),
                api,
                type_ids,
                type_extras,
                callback_role,
            )?;
            let error_rust = error_binding.rust_type;
            let error_conversion = error_binding.conversion;
            (
                RustType::InputStream {
                    item: Box::new(rust),
                    error: Box::new(error_rust),
                    is_send: *is_send,
                },
                RustCarrier::InputStream,
                ConversionRecipe::InputStream {
                    item: Box::new(conversion),
                    error: Box::new(error_conversion),
                },
            )
        }
        ValueType::OutputStream {
            item,
            error,
            is_send,
        } => {
            let (rust, _, conversion) =
                rust_binding_for_type(item, api, type_ids, type_extras, callback_role)?;
            let error_binding = rust_stream_error_binding(
                error.as_deref(),
                api,
                type_ids,
                type_extras,
                callback_role,
            )?;
            let error_rust = error_binding.rust_type;
            let error_conversion = error_binding.conversion;
            (
                RustType::Stream {
                    item: Box::new(rust),
                    error: Box::new(error_rust),
                    is_send: *is_send,
                },
                RustCarrier::OutputStream,
                ConversionRecipe::OutputStream {
                    item: Box::new(conversion),
                    error: Box::new(error_conversion),
                },
            )
        }
    })
}

fn resolve_config(
    components: &[&Component<JsConfig>],
    crate_owners: &BTreeMap<String, ComponentKey>,
    _type_ids: &BTreeMap<TypeSourceKey, uniffi_js_abi::TypeId>,
) -> ResolvedJsConfig {
    let mut custom_types = BTreeMap::new();
    for component in components {
        let Ok(component_key) =
            owner_key_for_module(&component.ci, component.ci.crate_name(), crate_owners)
        else {
            continue;
        };
        for custom in component.ci.custom_type_definitions() {
            let key = TypeSourceKey::new(component_key.clone(), custom.name.clone()).unwrap();
            custom_types.insert(
                key,
                custom_type_config(component.config.custom_type(&custom.name), &custom.name),
            );
        }
    }
    ResolvedJsConfig {
        custom_types,
        lifecycle: Default::default(),
        wasm_platform_exports: components
            .iter()
            .flat_map(|component| component.config.wasm_platform_exports.iter().cloned())
            .collect(),
    }
}

fn custom_type_config(config: Option<&CustomTypeConfig>, fallback: &str) -> JsCustomTypeConfig {
    JsCustomTypeConfig {
        public_type_name: config
            .map(|config| config.public_type(fallback).to_owned())
            .unwrap_or_else(|| fallback.to_owned()),
        imports: config
            .map(|config| config.imports.clone())
            .unwrap_or_default(),
        into_custom: config
            .map(|config| config.into_custom.clone())
            .unwrap_or_default(),
        from_custom: config
            .map(|config| config.from_custom.clone())
            .unwrap_or_default(),
    }
}

fn convert_variant(
    variant: &uniffi_bindgen::interface::Variant,
    crate_owners: &BTreeMap<String, ComponentKey>,
) -> Result<SourceVariant, FrontendError> {
    let shape = if variant.fields().is_empty() {
        SourceVariantShape::Unit
    } else if variant
        .fields()
        .iter()
        .all(|field| !field.name().is_empty())
    {
        SourceVariantShape::Named
    } else if variant.fields().iter().all(|field| field.name().is_empty()) {
        SourceVariantShape::Tuple
    } else {
        return Err(FrontendError::Contract(format!(
            "variant {:?} mixes named and tuple fields",
            variant.name()
        )));
    };
    Ok(SourceVariant {
        // `name()` is the resolved UniFFI-facing spelling.  Do not apply a
        // language casing pass here: an explicit `#[uniffi(name = ...)]`
        // must survive unchanged (for example `Unknown` -> `unknown`).
        public_name: variant.name().to_owned(),
        rust_name: variant.rust_name().to_owned(),
        fields: variant
            .fields()
            .iter()
            .enumerate()
            .map(|(index, field)| {
                Ok(SourceField {
                    // Tuple payloads have no source field names.  The public
                    // graph still needs checked, addressable field entries,
                    // so use a deterministic positional spelling; the Rust
                    // lowering table retains the tuple shape and never treats
                    // this synthetic name as a Rust member.
                    public_name: if shape == SourceVariantShape::Tuple {
                        format!("field{index}")
                    } else {
                        // Preserve explicit UniFFI names; only the default
                        // source spelling is projected to JS lower camel.
                        if field.name() == field.rust_name() {
                            field.name().to_lower_camel_case()
                        } else {
                            field.name().to_owned()
                        }
                    },
                    rust_name: field.rust_name().to_owned(),
                    ty: convert_type(&field.as_type(), crate_owners)?,
                    rust_type: field.as_type(),
                    default: field.default_value().map(convert_default),
                })
            })
            .collect::<Result<Vec<_>, FrontendError>>()?,
        shape,
    })
}

fn convert_bridge_variant(variant: &SourceVariant) -> Result<EnumVariant, FrontendError> {
    EnumVariant::new(
        variant.public_name.clone(),
        variant
            .fields
            .iter()
            .map(|field| {
                FieldDefinition::new(field.public_name.clone(), field.ty.clone())
                    .map_err(|error| FrontendError::Contract(error.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?,
    )
    .map_err(|error| FrontendError::Contract(error.to_string()))
}

fn convert_default(value: &DefaultValue) -> JsDefaultValue {
    use uniffi_bindgen::interface::Literal;
    match value {
        DefaultValue::Default => JsDefaultValue::Unspecified,
        DefaultValue::Literal(literal) => match literal {
            Literal::Boolean(value) => JsDefaultValue::Boolean(*value),
            Literal::String(value) => JsDefaultValue::String(value.clone()),
            Literal::UInt(value, _, _) => JsDefaultValue::Integer {
                value: *value as i128,
                unsigned: true,
            },
            Literal::Int(value, _, _) => JsDefaultValue::Integer {
                value: *value as i128,
                unsigned: false,
            },
            Literal::Float(value, _) => JsDefaultValue::Float(value.clone()),
            Literal::Enum(value, _) => JsDefaultValue::Enum(value.clone()),
            Literal::EmptySequence => JsDefaultValue::EmptySequence,
            Literal::EmptyMap => JsDefaultValue::EmptyMap,
            Literal::EmptySet => JsDefaultValue::EmptySet,
            Literal::None => JsDefaultValue::None,
            Literal::Some { inner } => JsDefaultValue::Some(Box::new(convert_default(inner))),
        },
    }
}

fn convert_type(
    ty: &Type,
    crate_owners: &BTreeMap<String, ComponentKey>,
) -> Result<ValueType, FrontendError> {
    Ok(match ty {
        Type::UInt8 => ValueType::Scalar(uniffi_js_abi::ScalarType::U8),
        Type::Int8 => ValueType::Scalar(uniffi_js_abi::ScalarType::I8),
        Type::UInt16 => ValueType::Scalar(uniffi_js_abi::ScalarType::U16),
        Type::Int16 => ValueType::Scalar(uniffi_js_abi::ScalarType::I16),
        Type::UInt32 => ValueType::Scalar(uniffi_js_abi::ScalarType::U32),
        Type::Int32 => ValueType::Scalar(uniffi_js_abi::ScalarType::I32),
        Type::UInt64 => ValueType::Scalar(uniffi_js_abi::ScalarType::U64),
        Type::Int64 => ValueType::Scalar(uniffi_js_abi::ScalarType::I64),
        Type::Float32 => ValueType::Scalar(uniffi_js_abi::ScalarType::F32),
        Type::Float64 => ValueType::Scalar(uniffi_js_abi::ScalarType::F64),
        Type::Boolean => ValueType::Scalar(uniffi_js_abi::ScalarType::Bool),
        Type::String => ValueType::Scalar(uniffi_js_abi::ScalarType::String),
        Type::Bytes => ValueType::Scalar(uniffi_js_abi::ScalarType::Bytes),
        Type::Timestamp => ValueType::Timestamp,
        Type::Duration => ValueType::Duration,
        Type::Object { .. }
        | Type::Record { .. }
        | Type::Enum { .. }
        | Type::CallbackInterface { .. }
        | Type::Custom { .. } => ValueType::Named(source_key_for_type(ty, crate_owners)?),
        Type::Box { inner_type } => convert_type(inner_type, crate_owners)?,
        Type::Optional { inner_type } => {
            ValueType::optional(convert_type(inner_type, crate_owners)?)
        }
        Type::Sequence { inner_type } => {
            ValueType::sequence(convert_type(inner_type, crate_owners)?)
        }
        Type::Map {
            key_type,
            value_type,
        } => ValueType::map(
            convert_type(key_type, crate_owners)?,
            convert_type(value_type, crate_owners)?,
        ),
        Type::Set { inner_type } => ValueType::set(convert_type(inner_type, crate_owners)?),
        Type::Stream {
            item_type,
            error_type,
            is_send,
        } => ValueType::output_stream(
            convert_type(item_type, crate_owners)?,
            error_type
                .as_deref()
                .map(|ty| convert_type(ty, crate_owners))
                .transpose()?,
            *is_send,
        ),
        Type::InputStream {
            item_type,
            error_type,
            is_send,
        } => ValueType::input_stream(
            convert_type(item_type, crate_owners)?,
            error_type
                .as_deref()
                .map(|ty| convert_type(ty, crate_owners))
                .transpose()?,
            *is_send,
        ),
    })
}

fn source_key_for_type(
    ty: &Type,
    crate_owners: &BTreeMap<String, ComponentKey>,
) -> Result<TypeSourceKey, FrontendError> {
    let name = ty
        .name()
        .ok_or_else(|| FrontendError::UnsupportedType(format!("{ty:?}")))?;
    let module_path = ty
        .module_path()
        .ok_or_else(|| FrontendError::UnsupportedType(format!("{ty:?}")))?;
    let component = crate_owners
        .get(&crate_root(module_path))
        .ok_or_else(|| FrontendError::UnknownTypeOwner(module_path.to_owned()))?;
    TypeSourceKey::new(component.clone(), name.to_owned())
        .map_err(|error| FrontendError::Contract(error.to_string()))
}

fn owner_key_for_module(
    _ci: &ComponentInterface,
    module_path: &str,
    crate_owners: &BTreeMap<String, ComponentKey>,
) -> Result<ComponentKey, FrontendError> {
    crate_owners
        .get(&crate_root(module_path))
        .cloned()
        .ok_or_else(|| FrontendError::UnknownTypeOwner(module_path.to_owned()))
}

fn crate_root(module_path: &str) -> String {
    module_path
        .split("::")
        .next()
        .unwrap_or(module_path)
        .replace('-', "_")
}

fn engine_for_target(target: PublicTarget) -> EngineKind {
    match target {
        PublicTarget::NodeNapi => EngineKind::Napi,
        PublicTarget::BrowserWasm => EngineKind::WasmBindgen,
        PublicTarget::OhosNapi => EngineKind::OhosNapi,
    }
}

fn stream_operation_suffix(kind: OperationKind) -> &'static str {
    match kind {
        OperationKind::InputStreamPull => "input_pull",
        OperationKind::InputStreamCancel => "input_cancel",
        OperationKind::OutputStreamStart => "output_start",
        OperationKind::OutputStreamNext => "output_next",
        OperationKind::OutputStreamCancel => "output_cancel",
        _ => "stream",
    }
}

fn enum_module_path(enum_: &Enum) -> String {
    enum_.as_type().module_path().unwrap_or_default().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use uniffi_js_abi::ScalarType;

    fn component(crate_name: &str, namespace: &str, body: &str) -> Component<JsConfig> {
        Component {
            ci: ComponentInterface::from_webidl(
                &format!("namespace {namespace} {{ {body} }};"),
                crate_name,
            )
            .expect("test interface should parse"),
            config: JsConfig::default(),
        }
    }

    fn component_idl(crate_name: &str, idl: &str) -> Component<JsConfig> {
        Component {
            ci: ComponentInterface::from_webidl(idl, crate_name)
                .expect("test interface should parse"),
            config: JsConfig::default(),
        }
    }

    fn metadata_component(group: uniffi_meta::MetadataGroup) -> Component<JsConfig> {
        Component {
            ci: ComponentInterface::from_metadata(group).expect("test metadata should parse"),
            config: JsConfig::default(),
        }
    }

    fn metadata_field(
        name: &str,
        orig_name: Option<&str>,
        ty: uniffi_meta::Type,
    ) -> uniffi_meta::FieldMetadata {
        uniffi_meta::FieldMetadata {
            name: name.to_owned(),
            orig_name: orig_name.map(ToOwned::to_owned),
            ty,
            default: None,
            docstring: None,
        }
    }

    fn named_type_fixture_group() -> uniffi_meta::MetadataGroup {
        use uniffi_meta::{EnumMetadata, EnumShape, VariantMetadata};

        let crate_name = "named_plan_crate";
        let object = uniffi_meta::Type::Object {
            module_path: format!("{crate_name}::types"),
            name: "PublicObject".to_owned(),
            imp: uniffi_meta::ObjectImpl::Struct,
        };
        let custom = uniffi_meta::Type::Custom {
            module_path: format!("{crate_name}::types"),
            name: "Alias".to_owned(),
            builtin: Box::new(uniffi_meta::Type::String),
        };
        let nested = uniffi_meta::Type::Optional {
            inner_type: Box::new(uniffi_meta::Type::Sequence {
                inner_type: Box::new(custom.clone()),
            }),
        };
        let mut group = uniffi_meta::MetadataGroup {
            namespace: uniffi_meta::NamespaceMetadata {
                crate_name: crate_name.to_owned(),
                name: "named_plan".to_owned(),
            },
            namespace_docstring: None,
            items: Default::default(),
        };
        group.add_item(
            uniffi_meta::CustomTypeMetadata {
                module_path: format!("{crate_name}::types"),
                name: "Alias".to_owned(),
                orig_name: None,
                builtin: uniffi_meta::Type::String,
                docstring: None,
            }
            .into(),
        );
        group.add_item(
            uniffi_meta::ObjectMetadata {
                module_path: format!("{crate_name}::types"),
                name: "PublicObject".to_owned(),
                orig_name: Some("RustObject".to_owned()),
                remote: false,
                imp: uniffi_meta::ObjectImpl::Struct,
                docstring: None,
            }
            .into(),
        );
        group.add_item(
            uniffi_meta::RecordMetadata {
                module_path: format!("{crate_name}::types"),
                name: "PublicRecord".to_owned(),
                orig_name: Some("RustRecord".to_owned()),
                rust_path: Some("domain::RustRecord".to_owned()),
                remote: false,
                fields: vec![
                    metadata_field("snake_field", Some("rust_field"), nested),
                    metadata_field("object_value", None, object.clone()),
                ],
                docstring: None,
            }
            .into(),
        );
        group.add_item(
            EnumMetadata {
                module_path: format!("{crate_name}::types"),
                name: "PublicEnum".to_owned(),
                orig_name: Some("RustEnum".to_owned()),
                rust_path: Some("domain::RustEnum".to_owned()),
                shape: EnumShape::Enum,
                remote: false,
                variants: vec![
                    VariantMetadata {
                        name: "first_variant".to_owned(),
                        orig_name: Some("RustFirst".to_owned()),
                        discr: None,
                        fields: vec![metadata_field(
                            "nested_value",
                            Some("rust_nested"),
                            uniffi_meta::Type::Map {
                                key_type: Box::new(uniffi_meta::Type::String),
                                value_type: Box::new(object.clone()),
                            },
                        )],
                        docstring: None,
                    },
                    VariantMetadata {
                        name: "tuple_payload".to_owned(),
                        orig_name: Some("RustTuple".to_owned()),
                        discr: None,
                        fields: vec![
                            metadata_field("", None, uniffi_meta::Type::UInt32),
                            metadata_field("", None, custom.clone()),
                        ],
                        docstring: None,
                    },
                    VariantMetadata {
                        name: "unit".to_owned(),
                        orig_name: Some("RustUnit".to_owned()),
                        discr: None,
                        fields: vec![],
                        docstring: None,
                    },
                ],
                discr_type: None,
                non_exhaustive: false,
                docstring: None,
            }
            .into(),
        );
        group.add_item(
            EnumMetadata {
                module_path: format!("{crate_name}::types"),
                name: "PublicError".to_owned(),
                orig_name: Some("RustError".to_owned()),
                rust_path: Some("domain::RustError".to_owned()),
                shape: EnumShape::Error { flat: false },
                remote: false,
                variants: vec![VariantMetadata {
                    name: "failed_case".to_owned(),
                    orig_name: Some("RustFailed".to_owned()),
                    discr: None,
                    fields: vec![metadata_field(
                        "error_value",
                        Some("rust_error"),
                        uniffi_meta::Type::Sequence {
                            inner_type: Box::new(uniffi_meta::Type::Optional {
                                inner_type: Box::new(custom),
                            }),
                        },
                    )],
                    docstring: None,
                }],
                discr_type: None,
                non_exhaustive: false,
                docstring: None,
            }
            .into(),
        );
        group
    }

    fn update_record_metadata(
        mut group: uniffi_meta::MetadataGroup,
        update: impl FnOnce(&mut uniffi_meta::RecordMetadata),
    ) -> uniffi_meta::MetadataGroup {
        let items = std::mem::take(&mut group.items);
        let mut updated = std::collections::BTreeSet::new();
        let mut update = Some(update);
        for item in items {
            match item {
                uniffi_meta::Metadata::Record(mut record) => {
                    update.take().expect("record fixture occurs once")(&mut record);
                    updated.insert(record.into());
                }
                other => {
                    updated.insert(other);
                }
            }
        }
        group.items = updated;
        group
    }

    fn update_enum_metadata(
        mut group: uniffi_meta::MetadataGroup,
        update: impl FnOnce(&mut uniffi_meta::EnumMetadata),
    ) -> uniffi_meta::MetadataGroup {
        let items = std::mem::take(&mut group.items);
        let mut updated = std::collections::BTreeSet::new();
        let mut update = Some(update);
        for item in items {
            match item {
                uniffi_meta::Metadata::Enum(mut enum_) if enum_.name == "PublicEnum" => {
                    update.take().expect("enum fixture occurs once")(&mut enum_);
                    updated.insert(enum_.into());
                }
                other => {
                    updated.insert(other);
                }
            }
        }
        group.items = updated;
        group
    }

    #[test]
    fn rust_named_type_plan_preserves_paths_names_order_and_recursive_bindings() {
        let package = normalize(BindingInput::new(&[metadata_component(
            named_type_fixture_group(),
        )]))
        .unwrap();
        let named = package.rust.named_types();
        assert_eq!(
            named
                .iter()
                .map(|entry| entry.id.index())
                .collect::<Vec<_>>(),
            (0..named.len() as u32).collect::<Vec<_>>()
        );

        let record = named
            .iter()
            .find(|entry| {
                entry
                    .rust_path
                    .segments
                    .ends_with(&["RustRecord".to_owned()])
            })
            .expect("record lowering entry");
        let RustNamedTypeKind::Record { fields } = &record.kind else {
            panic!("expected record lowering entry");
        };
        assert_eq!(
            fields
                .iter()
                .map(|field| (
                    field.public_name.as_str(),
                    field.rust_name.as_str(),
                    field.declaration_order
                ))
                .collect::<Vec<_>>(),
            vec![
                ("snake_field", "rust_field", 0),
                ("objectValue", "object_value", 1)
            ]
        );
        assert!(matches!(
            &fields[0].binding.rust_type,
            RustType::Option(inner) if matches!(**inner, RustType::Sequence(_))
        ));
        assert!(matches!(
            &fields[0].binding.conversion,
            ConversionRecipe::Optional(inner)
                if matches!(**inner, ConversionRecipe::Sequence(_))
        ));
        assert!(matches!(
            fields[1].binding.conversion,
            ConversionRecipe::Object(_)
        ));

        let enum_plan = named
            .iter()
            .find(|entry| entry.rust_path.segments.ends_with(&["RustEnum".to_owned()]))
            .expect("enum lowering entry");
        let RustNamedTypeKind::Enum { variants } = &enum_plan.kind else {
            panic!("expected enum lowering entry");
        };
        assert_eq!(
            variants
                .iter()
                .map(|variant| (
                    variant.public_name.as_str(),
                    variant.rust_name.as_str(),
                    variant.declaration_order
                ))
                .collect::<Vec<_>>(),
            vec![
                ("first_variant", "RustFirst", 0),
                ("tuple_payload", "RustTuple", 1),
                ("unit", "RustUnit", 2),
            ]
        );
        assert!(matches!(
            variants[0].payload,
            RustVariantPayload::Named(ref fields)
                if fields.len() == 1
                    && fields[0].public_name == "nested_value"
                    && fields[0].rust_name == "rust_nested"
                    && fields[0].declaration_order == 0
        ));
        assert!(matches!(
            variants[1].payload,
            RustVariantPayload::Tuple(ref fields)
                if fields
                    .iter()
                    .map(|field| (field.public_name.as_str(), field.declaration_order))
                    .collect::<Vec<_>>()
                    == vec![("field0", 0), ("field1", 1)]
        ));
        assert!(matches!(variants[2].payload, RustVariantPayload::Unit));

        let error_plan = named
            .iter()
            .find(|entry| {
                entry
                    .rust_path
                    .segments
                    .ends_with(&["RustError".to_owned()])
            })
            .expect("error lowering entry");
        let RustNamedTypeKind::Error { variants } = &error_plan.kind else {
            panic!("expected error lowering entry");
        };
        assert_eq!(variants[0].rust_name, "RustFailed");
        let RustVariantPayload::Named(fields) = &variants[0].payload else {
            panic!("expected named error payload");
        };
        assert!(matches!(
            &fields[0].binding.conversion,
            ConversionRecipe::Sequence(inner)
                if matches!(**inner, ConversionRecipe::Optional(_))
        ));

        let custom = named
            .iter()
            .find(|entry| entry.rust_path.segments.ends_with(&["Alias".to_owned()]))
            .expect("custom lowering entry");
        let RustNamedTypeKind::Custom {
            tag_path,
            inner,
            conversion,
        } = &custom.kind
        else {
            panic!("expected custom lowering entry");
        };
        assert_eq!(tag_path.segments, vec!["named_plan_crate", "UniFfiTag"]);
        assert_eq!(
            custom.rust_path.segments,
            vec!["named_plan_crate", "types", "Alias"]
        );
        assert_eq!(inner.rust_type, RustType::Scalar(ScalarType::String));
        assert!(
            matches!(conversion, ConversionRecipe::Custom(id, inner) if *id == custom.id && matches!(**inner, ConversionRecipe::Identity))
        );

        let object = named
            .iter()
            .find(|entry| {
                entry
                    .rust_path
                    .segments
                    .ends_with(&["r#RustObject".to_owned()])
            })
            .expect("object lowering entry");
        assert!(matches!(
            object.kind,
            RustNamedTypeKind::Object {
                kind: RustObjectKind::Struct
            }
        ));
        assert_eq!(package.rust.named_type(record.id), Some(record));
        assert!(package
            .rust
            .named_type(uniffi_js_abi::TypeId::new(999))
            .is_none());
    }

    #[test]
    fn resolved_variant_names_preserve_explicit_and_default_spelling() {
        let group = update_enum_metadata(named_type_fixture_group(), |enum_| {
            enum_.variants.push(uniffi_meta::VariantMetadata {
                name: "Unknown".to_owned(),
                orig_name: None,
                discr: None,
                fields: vec![],
                docstring: None,
            });
        });
        let package = normalize(BindingInput::new(&[metadata_component(group)])).unwrap();
        let api_enum = package
            .api
            .types
            .iter()
            .find(|ty| ty.public_name == "PublicEnum")
            .expect("enum API entry");
        let JsTypeKind::Enum { variants } = &api_enum.kind else {
            panic!("expected enum API entry");
        };
        assert_eq!(
            variants
                .iter()
                .map(|variant| variant.public_name.as_str())
                .collect::<Vec<_>>(),
            vec!["first_variant", "tuple_payload", "unit", "Unknown"]
        );

        let enum_plan = package
            .rust
            .named_types
            .iter()
            .find(|entry| entry.rust_path.segments.ends_with(&["RustEnum".to_owned()]))
            .expect("enum lowering entry");
        let RustNamedTypeKind::Enum { variants } = &enum_plan.kind else {
            panic!("expected enum lowering entry");
        };
        assert_eq!(
            variants
                .iter()
                .map(|variant| variant.public_name.as_str())
                .collect::<Vec<_>>(),
            vec!["first_variant", "tuple_payload", "unit", "Unknown"]
        );
        assert_eq!(
            package.rust.engines.keys().copied().collect::<Vec<_>>(),
            vec![
                EngineKind::Napi,
                EngineKind::WasmBindgen,
                EngineKind::OhosNapi
            ]
        );
    }

    #[test]
    fn custom_tag_path_is_explicit_for_renamed_nested_and_raw_types() {
        let crate_name = "raw-custom-crate";
        let module_path = format!("{crate_name}::domain::nested");
        let custom = uniffi_meta::Type::Custom {
            module_path: module_path.clone(),
            name: "r#type".to_owned(),
            builtin: Box::new(uniffi_meta::Type::String),
        };
        let mut group = uniffi_meta::MetadataGroup {
            namespace: uniffi_meta::NamespaceMetadata {
                crate_name: crate_name.to_owned(),
                name: "raw_custom".to_owned(),
            },
            namespace_docstring: None,
            items: Default::default(),
        };
        group.add_item(
            uniffi_meta::CustomTypeMetadata {
                module_path: module_path.clone(),
                name: "r#type".to_owned(),
                orig_name: Some("RawType".to_owned()),
                builtin: uniffi_meta::Type::String,
                docstring: None,
            }
            .into(),
        );
        group.add_item(
            uniffi_meta::FnMetadata {
                module_path: format!("{crate_name}::api"),
                name: "round_trip".to_owned(),
                orig_name: Some("rust_round_trip".to_owned()),
                is_async: false,
                rust_async: false,
                rust_return_is_result: false,
                rust_stream_item_is_result: false,
                inputs: vec![uniffi_meta::FnParamMetadata::simple(
                    "value",
                    custom.clone(),
                )],
                return_type: Some(custom),
                throws: None,
                checksum: None,
                docstring: None,
            }
            .into(),
        );
        let component = Component {
            ci: ComponentInterface::from_metadata(group).unwrap(),
            config: JsConfig {
                lifecycle: Default::default(),
                wasm_platform_exports: Default::default(),
                custom_types: std::collections::BTreeMap::from([(
                    "r#type".to_owned(),
                    CustomTypeConfig {
                        type_name: Some("RenamedAlias".to_owned()),
                        ..Default::default()
                    },
                )]),
            },
        };
        let package = normalize(BindingInput::new(&[component])).unwrap();
        let custom = package
            .rust
            .named_types()
            .iter()
            .find(|entry| entry.id.index() == 0)
            .expect("custom lowering entry");
        assert_eq!(
            custom.rust_path.segments,
            vec!["raw_custom_crate", "domain", "nested", "r#type"]
        );
        let RustNamedTypeKind::Custom { tag_path, .. } = &custom.kind else {
            panic!("expected custom lowering entry");
        };
        assert_eq!(tag_path.segments, vec!["raw_custom_crate", "UniFfiTag"]);
        assert_eq!(package.api.types[0].public_name, "RenamedAlias");

        let operation = package
            .rust
            .engines
            .get(&EngineKind::Napi)
            .unwrap()
            .operations
            .iter()
            .find(|operation| operation.kind == OperationKind::Function)
            .expect("round-trip operation");
        let RustCallTarget::FreeFunction { module, item } = &operation.call_target else {
            panic!("expected free-function call target");
        };
        assert_eq!(module.segments, vec!["raw_custom_crate", "api"]);
        assert_eq!(item, "rust_round_trip");
        assert_eq!(
            operation.arguments[0].rust_type,
            RustType::Path(RustPath::new([
                "raw_custom_crate",
                "domain",
                "nested",
                "r#type",
            ]))
        );
    }

    #[test]
    fn duplicate_rust_field_names_fail_named_type_normalization() {
        let group = update_record_metadata(named_type_fixture_group(), |record| {
            record.fields[1].orig_name = Some("rust_field".to_owned());
        });
        let error = normalize(BindingInput::new(&[metadata_component(group)])).unwrap_err();
        assert!(error.to_string().contains("duplicate Rust field name"));
    }

    #[test]
    fn duplicate_rust_variant_names_fail_named_type_normalization() {
        let group = update_enum_metadata(named_type_fixture_group(), |enum_| {
            enum_.variants[1].orig_name = Some("RustFirst".to_owned());
        });
        let error = normalize(BindingInput::new(&[metadata_component(group)])).unwrap_err();
        assert!(error.to_string().contains("duplicate Rust variant name"));
    }

    #[test]
    fn mixed_variant_payload_shape_fails_before_public_graph_output() {
        let group = update_enum_metadata(named_type_fixture_group(), |enum_| {
            enum_.variants[1].fields[0].name = "named".to_owned();
        });
        let error = normalize(BindingInput::new(&[metadata_component(group)])).unwrap_err();
        assert!(error.to_string().contains("mixes named and tuple fields"));
    }

    #[test]
    fn external_owned_child_cannot_lose_a_close_report() {
        let mut parent = component_idl(
            "parent_crate",
            r#"
                namespace parent {};
                [External="child_crate"] typedef interface Child;
                interface Parent { Child child(); [Async] void close(); };
            "#,
        );
        parent
            .config
            .lifecycle
            .close_methods
            .insert("Parent".into(), "close".into());
        parent
            .config
            .lifecycle
            .owned_methods
            .insert("Parent.child".into());
        let child = |result: &str| {
            let mut component = component_idl(
                "child_crate",
                &format!("namespace child {{}}; interface Child {{ [Async] {result} close(); }};"),
            );
            component
                .config
                .lifecycle
                .close_methods
                .insert("Child".into(), "close".into());
            component
        };
        let mut components = [parent, child("u32")];
        let error = normalize(BindingInput::new(&components)).unwrap_err();
        assert!(error.to_string().contains("with a close report"), "{error}");
        components[1] = child("void");
        normalize(BindingInput::new(&components)).unwrap();
    }

    #[test]
    fn normalizing_reversed_component_discovery_is_deterministic() {
        let forward_components = [
            component("first_crate", "first", "string hello_world();"),
            component("second_crate", "second", "i64 count();"),
        ];
        let reverse_components = [
            component("second_crate", "second", "i64 count();"),
            component("first_crate", "first", "string hello_world();"),
        ];
        let forward = normalize(BindingInput::new(&forward_components)).unwrap();
        let reverse = normalize(BindingInput::new(&reverse_components)).unwrap();
        assert_eq!(forward.api, reverse.api);
        assert_eq!(forward.bridge, reverse.bridge);
        assert_eq!(forward.rust, reverse.rust);
        assert_eq!(forward.build_targets, UNIFIED_TARGET_UNIVERSE.to_vec());
    }

    #[test]
    fn custom_tag_paths_are_deterministic_across_component_order() {
        let custom_group = |crate_name: &str, namespace: &str| {
            let mut group = uniffi_meta::MetadataGroup {
                namespace: uniffi_meta::NamespaceMetadata {
                    crate_name: crate_name.to_owned(),
                    name: namespace.to_owned(),
                },
                namespace_docstring: None,
                items: Default::default(),
            };
            group.add_item(
                uniffi_meta::CustomTypeMetadata {
                    module_path: format!("{crate_name}::nested::module"),
                    name: "Alias".to_owned(),
                    orig_name: None,
                    builtin: uniffi_meta::Type::String,
                    docstring: None,
                }
                .into(),
            );
            group
        };
        let forward = normalize(BindingInput::new(&[
            metadata_component(custom_group("custom-alpha", "alpha")),
            metadata_component(custom_group("custom-beta", "beta")),
        ]))
        .unwrap();
        let reverse = normalize(BindingInput::new(&[
            metadata_component(custom_group("custom-beta", "beta")),
            metadata_component(custom_group("custom-alpha", "alpha")),
        ]))
        .unwrap();
        assert_eq!(forward.rust, reverse.rust);
        let paths = forward
            .rust
            .named_types()
            .iter()
            .map(|entry| match &entry.kind {
                RustNamedTypeKind::Custom { tag_path, .. } => {
                    (entry.rust_path.clone(), tag_path.clone())
                }
                _ => panic!("expected custom lowering entry"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            paths
                .iter()
                .map(|(rust_path, tag_path)| {
                    (rust_path.segments.clone(), tag_path.segments.clone())
                })
                .collect::<Vec<_>>(),
            vec![
                (
                    vec![
                        "custom_alpha".to_owned(),
                        "nested".to_owned(),
                        "module".to_owned(),
                        "Alias".to_owned(),
                    ],
                    vec!["custom_alpha".to_owned(), "UniFfiTag".to_owned()],
                ),
                (
                    vec![
                        "custom_beta".to_owned(),
                        "nested".to_owned(),
                        "module".to_owned(),
                        "Alias".to_owned(),
                    ],
                    vec!["custom_beta".to_owned(), "UniFfiTag".to_owned()],
                ),
            ]
        );
    }

    #[test]
    fn close_policy_defaults_and_propagates_through_the_single_bridge_plan() {
        let components = [component("policy_crate", "policy", "string hello();")];
        let defaulted = normalize(BindingInput::new(&components)).unwrap();
        assert_eq!(defaulted.bridge.close_policy(), ClosePolicy::default());

        let short = ClosePolicy::new(7);
        let explicit = normalize(
            BindingInput::new(&components)
                .with_close_policy(short)
                .with_build_targets([PublicTarget::NodeNapi]),
        )
        .unwrap();
        assert_eq!(explicit.bridge.close_policy(), short);
        assert_ne!(
            defaulted.bridge.close_policy(),
            explicit.bridge.close_policy()
        );
    }

    #[test]
    fn crate_root_collision_is_a_stable_normalization_error() {
        let first = component("foo-bar", "alpha", "string alpha();");
        let second = component("foo_bar", "zeta", "string zeta();");
        let forward = normalize(BindingInput::new(&[first, second])).unwrap_err();

        let first = component("foo-bar", "alpha", "string alpha();");
        let second = component("foo_bar", "zeta", "string zeta();");
        let reverse = normalize(BindingInput::new(&[second, first])).unwrap_err();

        assert_eq!(forward, reverse);
        let message = forward.to_string();
        assert!(message.contains("foo_bar"));
        assert!(message.contains("alpha"));
        assert!(message.contains("zeta"));
    }

    #[test]
    fn rust_targets_keep_crate_paths_and_source_items() {
        let mut group = uniffi_meta::MetadataGroup {
            namespace: uniffi_meta::NamespaceMetadata {
                crate_name: "core-crate".to_owned(),
                name: "public_namespace".to_owned(),
            },
            namespace_docstring: None,
            items: Default::default(),
        };
        group.add_item(
            uniffi_meta::RecordMetadata {
                module_path: "core-crate::bindings".to_owned(),
                name: "PublicRecord".to_owned(),
                orig_name: Some("RustRecord".to_owned()),
                rust_path: Some("domain::nested::RustRecord".to_owned()),
                remote: false,
                fields: vec![],
                docstring: None,
            }
            .into(),
        );
        group.add_item(
            uniffi_meta::FnMetadata {
                module_path: "core-crate::api".to_owned(),
                name: "fetch".to_owned(),
                orig_name: Some("rust_fetch".to_owned()),
                is_async: false,
                rust_async: false,
                rust_return_is_result: false,
                rust_stream_item_is_result: false,
                inputs: vec![uniffi_meta::FnParamMetadata::simple(
                    "record",
                    uniffi_meta::Type::Record {
                        module_path: "core-crate::bindings".to_owned(),
                        name: "PublicRecord".to_owned(),
                    },
                )],
                return_type: None,
                throws: None,
                checksum: None,
                docstring: None,
            }
            .into(),
        );
        group.add_item(
            uniffi_meta::ObjectMetadata {
                module_path: "core-crate::bindings".to_owned(),
                name: "PublicObject".to_owned(),
                orig_name: Some("RustObject".to_owned()),
                remote: false,
                imp: uniffi_meta::ObjectImpl::Struct,
                docstring: None,
            }
            .into(),
        );
        group.add_item(
            uniffi_meta::MethodMetadata {
                module_path: "core-crate::bindings".to_owned(),
                self_name: "PublicObject".to_owned(),
                name: "public_method".to_owned(),
                orig_name: Some("rust_method".to_owned()),
                is_async: false,
                rust_async: false,
                rust_return_is_result: false,
                rust_stream_item_is_result: false,
                inputs: vec![],
                return_type: None,
                throws: None,
                takes_self_by_arc: false,
                checksum: None,
                docstring: None,
            }
            .into(),
        );
        let component = Component {
            ci: ComponentInterface::from_metadata(group).unwrap(),
            config: JsConfig::default(),
        };
        let package = normalize(BindingInput::new(&[component])).unwrap();
        let fetch = package
            .rust
            .engines
            .get(&EngineKind::Napi)
            .unwrap()
            .operations
            .iter()
            .find(|operation| operation.kind == OperationKind::Function)
            .unwrap();
        let RustCallTarget::FreeFunction { module, item } = &fetch.call_target else {
            panic!("expected free-function call target");
        };
        assert_eq!(module.segments, vec!["core_crate", "api"]);
        assert_eq!(item, "rust_fetch");

        let record = package
            .rust
            .engines
            .get(&EngineKind::Napi)
            .unwrap()
            .operations
            .iter()
            .find(|operation| operation.kind == OperationKind::Function)
            .unwrap();
        assert_eq!(
            record.arguments[0].rust_type,
            RustType::Path(RustPath::new([
                "core_crate",
                "domain",
                "nested",
                "RustRecord",
            ]))
        );
        let method = package
            .rust
            .engines
            .get(&EngineKind::Napi)
            .unwrap()
            .operations
            .iter()
            .find(|operation| operation.source_key.name() == "public_method")
            .unwrap();
        let RustCallTarget::Method { object, item, .. } = &method.call_target else {
            panic!("expected object method call target");
        };
        assert_eq!(
            object.segments,
            vec!["core_crate", "bindings", "r#RustObject"]
        );
        assert_eq!(item, "rust_method");
        assert_eq!(
            package.api.components[0].public_namespace,
            "public_namespace"
        );
    }

    #[test]
    fn empty_and_duplicate_targets_are_rejected_without_changing_universe() {
        let empty_component = component("targets_crate", "targets", "string ping();");
        let empty =
            normalize(BindingInput::new(&[empty_component]).with_build_targets([])).unwrap_err();
        assert_eq!(empty, FrontendError::NoBuildTargets);

        let duplicate_component = component("targets_crate", "targets", "string ping();");
        let duplicate = normalize(
            BindingInput::new(&[duplicate_component])
                .with_build_targets([PublicTarget::NodeNapi, PublicTarget::NodeNapi]),
        )
        .unwrap_err();
        assert_eq!(
            duplicate,
            FrontendError::DuplicateBuildTarget(PublicTarget::NodeNapi)
        );

        let selected_component = component("targets_crate", "targets", "string ping();");
        let package = normalize(
            BindingInput::new(&[selected_component])
                .with_build_targets([PublicTarget::BrowserWasm]),
        )
        .unwrap();
        assert_eq!(
            package.api.target_universe,
            UNIFIED_TARGET_UNIVERSE.to_vec()
        );
        assert_eq!(package.rust.engines.len(), 1);
    }

    #[test]
    fn callback_contracts_are_not_invented_by_the_frontend() {
        let callback = component_idl(
            "callback_crate",
            "callback interface Listener { void on_event(string value); }; namespace callback { void run(Listener listener); };",
        );
        let error = normalize(BindingInput::new(&[callback])).unwrap_err();
        assert!(error.to_string().contains("callback"));
    }

    #[test]
    fn callback_metadata_uses_source_paths_then_exposes_public_paths() {
        let callback = component_idl(
            "callback_nested_crate",
            r#"
                callback interface Listener { void on_event(string value); };
                dictionary Envelope { Listener listener_value; };
                namespace callback_nested {
                    [CallbackContract="argument[0].field[listener_value],retained,calling_thread,allowed"]
                    void run(Envelope envelope);
                };
            "#,
        );
        let package = normalize(BindingInput::new(&[callback])).unwrap();
        assert_eq!(package.bridge.callbacks().len(), 1);
        assert_eq!(
            package.bridge.callbacks()[0].path.to_string(),
            "argument[0].field[listenerValue]"
        );
    }

    #[test]
    fn callback_interface_method_ids_follow_declaration_order_not_name_order() {
        let callback = component_idl(
            "ordered_callback_crate",
            r#"
                callback interface Ordered {
                    void zeta();
                    void alpha();
                };
                namespace ordered {
                    void consume([CallbackContract="retained,calling_thread,forbidden"] Ordered value);
                };
            "#,
        );
        let package = normalize(BindingInput::new(&[callback])).unwrap();
        let ordered = package
            .api
            .types
            .iter()
            .find(|ty| ty.public_name == "Ordered")
            .unwrap();
        let method_id = |name: &str| {
            package
                .api
                .operations
                .iter()
                .find(|operation| {
                    operation.source_key.owner()
                        == &OperationOwner::Callback(ordered.source_key.clone())
                        && operation.public_name == name
                })
                .and_then(|operation| operation.callback_method_id)
        };
        assert_eq!(method_id("zeta"), Some(0));
        assert_eq!(method_id("alpha"), Some(1));
    }

    #[test]
    fn callback_trait_metadata_resolves_callback_owner_and_nested_crate_root() {
        let callback = component_idl(
            "nested::trait_callback_crate",
            r#"
                callback interface Payload { void ping(); };
                callback interface Listener {
                    [CallbackContract="argument[0],retained,calling_thread,allowed"]
                    void on_event(Payload payload);
                };
                namespace trait_callback {
                    void register([CallbackContract="retained,calling_thread,forbidden"] Listener listener);
                };
            "#,
        );
        let package = normalize(BindingInput::new(&[callback])).unwrap();
        let callback = package.bridge.callbacks();
        assert_eq!(callback.len(), 2);
        let trait_contract = callback
            .iter()
            .find(|contract| {
                package
                    .api
                    .operations
                    .iter()
                    .find(|operation| operation.id == contract.operation_id)
                    .is_some_and(|operation| operation.kind == OperationKind::CallbackMethod)
            })
            .expect("callback interface trait method contract should be retained");
        assert_eq!(trait_contract.path.to_string(), "argument[0]");
        let operation = package
            .api
            .operations
            .iter()
            .find(|operation| operation.id == trait_contract.operation_id)
            .unwrap();
        assert!(matches!(
            operation.source_key.owner(),
            OperationOwner::Callback(_)
        ));
    }

    #[test]
    fn callback_metadata_does_not_accept_public_field_aliases() {
        let callback = component_idl(
            "callback_alias_crate",
            r#"
                callback interface Listener { void on_event(string value); };
                dictionary Envelope { Listener listener_value; };
                namespace callback_alias {
                    [CallbackContract="argument[0].field[listenerValue],retained,calling_thread,allowed"]
                    void run(Envelope envelope);
                };
            "#,
        );
        let error = normalize(BindingInput::new(&[callback])).unwrap_err();
        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn foreign_trait_is_callback_capable_and_methods_have_dense_vtable_ids() {
        let trait_component = component_idl(
            "trait_callback_crate",
            r#"
                [Trait, WithForeign]
                interface Listener { void zeta(string value); void alpha(); };
                namespace traits {
                    [CallbackContract="argument[0],retained,calling_thread,forbidden"]
                    void consume(Listener listener);
                };
            "#,
        );
        let package = normalize(BindingInput::new(&[trait_component])).unwrap();
        let listener = package
            .api
            .types
            .iter()
            .find(|ty| ty.public_name == "Listener")
            .expect("foreign trait is represented in the public type graph");
        assert!(matches!(
            listener.kind,
            JsTypeKind::Object {
                kind: ObjectKind::TraitBoth
            }
        ));
        assert_eq!(package.bridge.callbacks().len(), 1);
        let methods = package
            .api
            .operations
            .iter()
            .filter(|operation| {
                operation.source_key.owner() == &OperationOwner::Object(listener.source_key.clone())
            })
            .collect::<Vec<_>>();
        assert_eq!(
            methods
                .iter()
                .map(|operation| operation.callback_method_id)
                .collect::<Vec<_>>(),
            vec![None, None]
        );
        let callback_methods = package
            .api
            .operations
            .iter()
            .filter(|operation| {
                operation.source_key.owner()
                    == &OperationOwner::Callback(listener.source_key.clone())
            })
            .collect::<Vec<_>>();
        let callback_method_id = |name: &str| {
            callback_methods
                .iter()
                .find(|operation| operation.public_name == name)
                .and_then(|operation| operation.callback_method_id)
        };
        // `ComponentInterface::vtable_methods()` is the source of truth for
        // the generated callback table; operation IDs are independently
        // sorted by source key.  The reversed names make that distinction
        // observable here.
        assert_eq!(callback_method_id("alpha"), Some(0));
        assert_eq!(callback_method_id("zeta"), Some(1));
        let object_rust_methods = package.rust.engines[&EngineKind::Napi]
            .operations
            .iter()
            .filter(|operation| {
                operation.source_key.owner() == &OperationOwner::Object(listener.source_key.clone())
            })
            .collect::<Vec<_>>();
        assert!(object_rust_methods.iter().all(|operation| matches!(
            operation.call_target,
            RustCallTarget::Method {
                object_kind: RustObjectKind::TraitBoth,
                callback_method_id: None,
                ..
            }
        )));
        let rust_methods = package.rust.engines[&EngineKind::Napi]
            .operations
            .iter()
            .filter(|operation| {
                operation.source_key.owner()
                    == &OperationOwner::Callback(listener.source_key.clone())
            })
            .collect::<Vec<_>>();
        assert!(rust_methods.iter().all(|operation| matches!(
            operation.call_target,
            RustCallTarget::CallbackMethod {
                callback_type: _,
                method_id: _,
                ..
            }
        )));
        let consume = package
            .rust
            .engines
            .get(&EngineKind::Napi)
            .unwrap()
            .operations
            .iter()
            .find(|operation| operation.source_key.name() == "consume")
            .expect("trait-consuming function");
        assert!(matches!(
            consume.arguments[0].carrier,
            RustCarrier::CallbackProxy
        ));
        assert!(matches!(
            consume.arguments[0].conversion,
            ConversionRecipe::Callback(_)
        ));
    }

    #[test]
    fn argument_borrows_survive_upstream_pass_by_metadata() {
        let component = component(
            "argument_borrows",
            "argument_borrows",
            "void classify(bytes owned, [ByRef] bytes shared, [ByMutRef] bytes mutable_data);",
        );
        let package = normalize(BindingInput::new(&[component])).unwrap();
        let expected = [
            Ownership::Owned,
            Ownership::Borrowed,
            Ownership::BorrowedMut,
        ];
        assert_eq!(
            package.api.operations[0]
                .arguments
                .iter()
                .map(|argument| argument.ownership)
                .collect::<Vec<_>>(),
            expected,
        );
        let operation = package
            .bridge
            .operations()
            .iter()
            .find(|operation| operation.operation.definition.source_key.name() == "classify")
            .expect("canonical operation");
        assert_eq!(
            operation
                .operation
                .definition
                .signature
                .arguments
                .iter()
                .map(|argument| argument.ownership)
                .collect::<Vec<_>>(),
            expected,
        );
        for (engine, plan) in &package.rust.engines {
            let operation = plan
                .operations
                .iter()
                .find(|operation| operation.source_key.name() == "classify")
                .expect("engine operation");
            assert_eq!(
                operation
                    .arguments
                    .iter()
                    .map(|argument| argument.ownership)
                    .collect::<Vec<_>>(),
                expected,
                "{engine:?} must retain both borrow kinds without borrowing owned bytes",
            );
        }
    }

    #[test]
    fn mutable_byte_borrows_cannot_cross_an_async_boundary() {
        for (is_async, rust_async) in [(true, false), (false, true), (true, true)] {
            let mut group = uniffi_meta::MetadataGroup {
                namespace: uniffi_meta::NamespaceMetadata {
                    crate_name: "async_bytes".into(),
                    name: "async_bytes".into(),
                },
                namespace_docstring: None,
                items: Default::default(),
            };
            let mut view = uniffi_meta::FnParamMetadata::simple("view", Type::Bytes);
            view.pass_by = uniffi_meta::PassBy::MutRef;
            group.add_item(
                uniffi_meta::FnMetadata {
                    module_path: "async_bytes".into(),
                    name: "fill".into(),
                    orig_name: None,
                    is_async,
                    rust_async,
                    rust_return_is_result: false,
                    rust_stream_item_is_result: false,
                    inputs: vec![view],
                    return_type: None,
                    throws: None,
                    checksum: None,
                    docstring: None,
                }
                .into(),
            );
            let error = normalize(BindingInput::new(&[metadata_component(group)])).unwrap_err();
            assert!(error.to_string().contains("[ByMutRef]"), "{error}");
        }
    }

    #[test]
    fn operation_defaults_and_arc_receiver_ownership_are_preserved() {
        let component = component_idl(
            "defaults_receiver_crate",
            r#"
                interface Counter {
                    constructor();
                    [Self=ByArc]
                    boolean add(optional Counter? other = null);
                };
                namespace defaults {
                    void greet(Counter counter);
                };
            "#,
        );
        let package = normalize(BindingInput::new(&[component])).unwrap();
        let add = package
            .api
            .operations
            .iter()
            .find(|operation| operation.public_name == "add")
            .expect("object method");
        let constructor = package
            .api
            .operations
            .iter()
            .find(|operation| operation.kind == OperationKind::Constructor)
            .expect("object constructor");
        assert!(
            constructor.receiver.is_none(),
            "constructors are owned by a type but do not take an instance receiver"
        );
        for (engine, plan) in &package.rust.engines {
            let constructor_plan = plan
                .operations
                .iter()
                .find(|operation| operation.operation_id == constructor.id)
                .expect("each engine keeps the constructor operation");
            assert!(
                constructor_plan.receiver.is_none(),
                "{engine:?} constructor must not carry a receiver"
            );
        }
        assert_eq!(
            package.rust.engines[&EngineKind::Napi]
                .operations
                .iter()
                .find(|operation| operation.operation_id == add.id)
                .and_then(|operation| operation.receiver.as_ref())
                .map(|receiver| receiver.ownership),
            Some(Ownership::Owned)
        );
        assert!(matches!(
            add.arguments[0].default,
            Some(JsDefaultValue::None)
        ));
        let rust_add = package.rust.engines[&EngineKind::Napi]
            .operations
            .iter()
            .find(|operation| operation.operation_id == add.id)
            .expect("Rust bridge method");
        assert_eq!(
            rust_add.arguments[0].rust_name, "other",
            "Rust bridge keeps source argument spelling separate from public camelCase"
        );
    }

    #[test]
    fn both_trait_method_callback_contract_is_projected_to_both_directions() {
        let trait_component = component_idl(
            "trait_contract_crate",
            r#"
                callback interface Payload { void ping(); };
                [Trait, WithForeign]
                interface Listener {
                    [CallbackContract="argument[0],retained,calling_thread,allowed"]
                    void zeta(Payload value);
                    void alpha();
                };
                namespace traits {
                    void consume([CallbackContract="retained,calling_thread,forbidden"] Listener listener);
                };
            "#,
        );
        let package = normalize(BindingInput::new(&[trait_component])).unwrap();
        let zeta_operations = package
            .api
            .operations
            .iter()
            .filter(|operation| {
                operation.public_name == "zeta"
                    && matches!(
                        operation.source_key.owner(),
                        OperationOwner::Object(_) | OperationOwner::Callback(_)
                    )
            })
            .collect::<Vec<_>>();
        assert_eq!(zeta_operations.len(), 2);
        for operation in zeta_operations {
            let contracts = package
                .bridge
                .callbacks()
                .iter()
                .filter(|contract| contract.operation_id == operation.id)
                .collect::<Vec<_>>();
            assert_eq!(contracts.len(), 1);
            assert_eq!(contracts[0].path.to_string(), "argument[0]");
        }
        let napi_operations = package.rust.engines[&EngineKind::Napi]
            .operations
            .iter()
            .filter(|operation| operation.source_key.name() == "zeta")
            .collect::<Vec<_>>();
        assert_eq!(napi_operations.len(), 2);
        let object_operation = napi_operations
            .iter()
            .find(|operation| matches!(operation.owner, OperationOwner::Object(_)))
            .unwrap();
        assert!(matches!(
            object_operation.arguments[0].carrier,
            RustCarrier::CallbackProxy
        ));
        let callback_operation = napi_operations
            .iter()
            .find(|operation| matches!(operation.owner, OperationOwner::Callback(_)))
            .unwrap();
        assert!(matches!(
            callback_operation.arguments[0].carrier,
            RustCarrier::CallbackProxy
        ));
    }

    #[test]
    fn output_streams_get_dense_canonical_operation_slots() {
        let mut group = uniffi_meta::MetadataGroup {
            namespace: uniffi_meta::NamespaceMetadata {
                crate_name: "stream_slots_crate".to_owned(),
                name: "stream_slots".to_owned(),
            },
            namespace_docstring: None,
            items: Default::default(),
        };
        group.add_item(
            uniffi_meta::FnMetadata {
                module_path: "stream_slots_crate".to_owned(),
                name: "events".to_owned(),
                orig_name: None,
                is_async: false,
                rust_async: false,
                rust_return_is_result: false,
                rust_stream_item_is_result: true,
                inputs: vec![],
                return_type: Some(uniffi_meta::Type::Stream {
                    item_type: Box::new(uniffi_meta::Type::UInt32),
                    error_type: Some(Box::new(uniffi_meta::Type::String)),
                    is_send: false,
                }),
                throws: None,
                checksum: None,
                docstring: None,
            }
            .into(),
        );
        let component = Component {
            ci: ComponentInterface::from_metadata(group).unwrap(),
            config: JsConfig::default(),
        };
        let package = normalize(BindingInput::new(&[component])).unwrap();
        assert_eq!(package.api.operations.len(), 1);
        assert_eq!(package.bridge.streams().len(), 1);
        let rust_operations = &package.rust.engines[&EngineKind::WasmBindgen].operations;
        assert_eq!(rust_operations.len(), 3);
        assert_eq!(
            rust_operations
                .iter()
                .map(|operation| operation.kind)
                .collect::<Vec<_>>(),
            vec![
                OperationKind::OutputStreamStart,
                OperationKind::OutputStreamNext,
                OperationKind::OutputStreamCancel,
            ]
        );
        let group = &rust_operations[0].stream_resources[0];
        assert_eq!(group.slot_operation_ids.len(), 3);
        assert_eq!(
            group
                .slot_operation_ids
                .values()
                .map(|id| id.index())
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(group.item.rust_type, RustType::Scalar(ScalarType::U32));
        assert_eq!(group.error.rust_type, RustType::Scalar(ScalarType::String));
        assert!(!group.is_send);
        assert!(matches!(
            rust_operations[0].call_target,
            RustCallTarget::FreeFunction { .. }
        ));
        assert!(!rust_operations.iter().any(|operation| matches!(
            operation.call_target,
            RustCallTarget::StreamHook {
                hook: RustResourceHook::StartOutputStream,
                ..
            }
        )));
        assert_eq!(
            package.engines[0]
                .operation_ids
                .iter()
                .map(|id| id.index())
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn output_stream_source_throws_are_lowered_by_stream_start() {
        let mut group = uniffi_meta::MetadataGroup {
            namespace: uniffi_meta::NamespaceMetadata {
                crate_name: "stream_throws_crate".to_owned(),
                name: "stream_throws".to_owned(),
            },
            namespace_docstring: None,
            items: Default::default(),
        };
        group.add_item(
            uniffi_meta::EnumMetadata {
                module_path: "stream_throws_crate".to_owned(),
                name: "StreamError".to_owned(),
                orig_name: None,
                rust_path: None,
                shape: uniffi_meta::EnumShape::Error { flat: false },
                remote: false,
                variants: vec![uniffi_meta::VariantMetadata {
                    name: "Failed".to_owned(),
                    orig_name: None,
                    discr: None,
                    fields: vec![],
                    docstring: None,
                }],
                discr_type: None,
                non_exhaustive: false,
                docstring: None,
            }
            .into(),
        );
        group.add_item(
            uniffi_meta::FnMetadata {
                module_path: "stream_throws_crate".to_owned(),
                name: "events".to_owned(),
                orig_name: None,
                is_async: false,
                rust_async: false,
                rust_return_is_result: true,
                rust_stream_item_is_result: true,
                inputs: vec![],
                return_type: Some(uniffi_meta::Type::Stream {
                    item_type: Box::new(uniffi_meta::Type::UInt32),
                    error_type: Some(Box::new(uniffi_meta::Type::String)),
                    is_send: false,
                }),
                throws: Some(uniffi_meta::Type::Enum {
                    module_path: "stream_throws_crate".to_owned(),
                    name: "StreamError".to_owned(),
                }),
                checksum: None,
                docstring: None,
            }
            .into(),
        );
        let component = Component {
            ci: ComponentInterface::from_metadata(group).unwrap(),
            config: JsConfig::default(),
        };
        let package = normalize(BindingInput::new(&[component])).unwrap();
        let start = package.rust.engines[&EngineKind::WasmBindgen]
            .operations
            .iter()
            .find(|operation| operation.kind == OperationKind::OutputStreamStart)
            .expect("fallible output stream start is retained");
        assert!(start.throws.is_some());
        assert!(matches!(
            start
                .return_value
                .as_ref()
                .map(|binding| &binding.rust_type),
            Some(RustType::Stream { .. })
        ));
        assert!(start.stream_resources.iter().any(|resource| {
            resource.direction == StreamDirection::Output
                && resource.error.rust_type == RustType::Scalar(ScalarType::String)
        }));
    }

    #[test]
    fn direct_input_stream_gets_typed_async_slots() {
        let mut group = uniffi_meta::MetadataGroup {
            namespace: uniffi_meta::NamespaceMetadata {
                crate_name: "input_stream_slots_crate".to_owned(),
                name: "input_stream_slots".to_owned(),
            },
            namespace_docstring: None,
            items: Default::default(),
        };
        group.add_item(
            uniffi_meta::FnMetadata {
                module_path: "input_stream_slots_crate".to_owned(),
                name: "consume".to_owned(),
                orig_name: None,
                is_async: false,
                rust_async: false,
                rust_return_is_result: false,
                rust_stream_item_is_result: false,
                inputs: vec![uniffi_meta::FnParamMetadata::simple(
                    "source",
                    uniffi_meta::Type::InputStream {
                        item_type: Box::new(uniffi_meta::Type::UInt32),
                        error_type: Some(Box::new(uniffi_meta::Type::String)),
                        is_send: false,
                    },
                )],
                return_type: None,
                throws: None,
                checksum: None,
                docstring: None,
            }
            .into(),
        );
        let component = Component {
            ci: ComponentInterface::from_metadata(group).unwrap(),
            config: JsConfig::default(),
        };
        let package = normalize(BindingInput::new(&[component])).unwrap();
        let operations = &package.rust.engines[&EngineKind::Napi].operations;
        assert_eq!(operations.len(), 3);
        let source = operations
            .iter()
            .find(|operation| operation.kind == OperationKind::Function)
            .unwrap();
        assert_eq!(source.stream_resources.len(), 1);
        let resource = &source.stream_resources[0];
        assert_eq!(resource.direction, StreamDirection::Input);
        assert_eq!(resource.item.rust_type, RustType::Scalar(ScalarType::U32));
        assert_eq!(
            resource.error.rust_type,
            RustType::Scalar(ScalarType::String)
        );
        assert!(!resource.is_send);
        assert_eq!(resource.slot_operation_ids.len(), 2);
        assert!(resource.hooks.contains(&RustResourceHook::StartInputStream));
        assert!(resource.hooks.contains(&RustResourceHook::CloseInputStream));
        let pull = operations
            .iter()
            .find(|operation| operation.kind == OperationKind::InputStreamPull)
            .unwrap();
        assert_eq!(pull.async_kind, AsyncKind::Async);
        assert_eq!(
            pull.receiver.as_ref().unwrap().ownership,
            Ownership::Borrowed
        );
        assert!(matches!(
            pull.return_value.as_ref().unwrap().rust_type,
            RustType::StreamStep { .. }
        ));
        assert!(matches!(
            pull.call_target,
            RustCallTarget::StreamHook {
                hook: RustResourceHook::PullInputStream,
                use_site_id: _,
                ..
            }
        ));
        let cancel = operations
            .iter()
            .find(|operation| operation.kind == OperationKind::InputStreamCancel)
            .unwrap();
        assert_eq!(cancel.async_kind, AsyncKind::Async);
        assert!(cancel.return_value.is_none());
    }

    #[test]
    fn direct_input_and_bidi_streams_get_typed_async_slots() {
        let stream = |item, error, is_send| uniffi_meta::Type::InputStream {
            item_type: Box::new(item),
            error_type: Some(Box::new(error)),
            is_send,
        };
        let output = |item, error, is_send| uniffi_meta::Type::Stream {
            item_type: Box::new(item),
            error_type: Some(Box::new(error)),
            is_send,
        };
        let mut group = uniffi_meta::MetadataGroup {
            namespace: uniffi_meta::NamespaceMetadata {
                crate_name: "bidi_streams_crate".to_owned(),
                name: "bidi_streams".to_owned(),
            },
            namespace_docstring: None,
            items: Default::default(),
        };
        group.add_item(
            uniffi_meta::FnMetadata {
                module_path: "bidi_streams_crate".to_owned(),
                name: "consume".to_owned(),
                orig_name: None,
                is_async: false,
                rust_async: false,
                rust_return_is_result: false,
                rust_stream_item_is_result: false,
                inputs: vec![uniffi_meta::FnParamMetadata::simple(
                    "source",
                    stream(uniffi_meta::Type::UInt32, uniffi_meta::Type::String, false),
                )],
                return_type: None,
                throws: None,
                checksum: None,
                docstring: None,
            }
            .into(),
        );
        group.add_item(
            uniffi_meta::FnMetadata {
                module_path: "bidi_streams_crate".to_owned(),
                name: "events".to_owned(),
                orig_name: None,
                is_async: false,
                rust_async: false,
                rust_return_is_result: false,
                rust_stream_item_is_result: true,
                inputs: vec![uniffi_meta::FnParamMetadata::simple(
                    "source",
                    stream(uniffi_meta::Type::UInt32, uniffi_meta::Type::String, false),
                )],
                return_type: Some(output(
                    uniffi_meta::Type::String,
                    uniffi_meta::Type::UInt32,
                    false,
                )),
                throws: None,
                checksum: None,
                docstring: None,
            }
            .into(),
        );
        let component = Component {
            ci: ComponentInterface::from_metadata(group).unwrap(),
            config: JsConfig::default(),
        };
        let package = normalize(BindingInput::new(&[component])).unwrap();
        let operations = &package.rust.engines[&EngineKind::Napi].operations;
        assert_eq!(operations.len(), 8);
        let events = operations
            .iter()
            .find(|operation| operation.source_key.name() == "events")
            .unwrap();
        assert_eq!(events.kind, OperationKind::OutputStreamStart);
        let resources = &events.stream_resources;
        assert_eq!(resources.len(), 2);
        let input = resources
            .iter()
            .find(|resource| resource.direction == StreamDirection::Input)
            .unwrap();
        let output = resources
            .iter()
            .find(|resource| resource.direction == StreamDirection::Output)
            .unwrap();
        assert_eq!(input.slot_operation_ids.len(), 2);
        assert_eq!(output.slot_operation_ids.len(), 3);
        assert_eq!(
            output.slot_operation_ids[&OperationKind::OutputStreamStart],
            events.operation_id
        );
        assert!(!input.is_send && !output.is_send);
        let input_pull = operations
            .iter()
            .find(|operation| operation.kind == OperationKind::InputStreamPull)
            .unwrap();
        assert_eq!(input_pull.async_kind, AsyncKind::Async);
        assert_eq!(
            input_pull.receiver.as_ref().unwrap().ownership,
            Ownership::Borrowed
        );
        assert!(matches!(
            input_pull.return_value.as_ref().unwrap().rust_type,
            RustType::StreamStep { .. }
        ));
        assert!(matches!(
            input_pull.call_target,
            RustCallTarget::StreamHook {
                hook: RustResourceHook::PullInputStream,
                use_site_id: _,
                ..
            }
        ));
        let input_cancel = operations
            .iter()
            .find(|operation| operation.kind == OperationKind::InputStreamCancel)
            .unwrap();
        assert!(input_cancel.return_value.is_none());
        let output_next = operations
            .iter()
            .find(|operation| operation.kind == OperationKind::OutputStreamNext)
            .unwrap();
        assert!(matches!(
            output_next.return_value.as_ref().unwrap().rust_type,
            RustType::StreamStep { .. }
        ));
        let output_cancel = operations
            .iter()
            .find(|operation| operation.kind == OperationKind::OutputStreamCancel)
            .unwrap();
        assert!(output_cancel.return_value.is_none());
    }

    #[test]
    fn named_map_nested_streams_have_complete_resource_groups() {
        let stream_item = |ty| uniffi_meta::Type::InputStream {
            item_type: Box::new(ty),
            error_type: Some(Box::new(uniffi_meta::Type::String)),
            is_send: true,
        };
        let mut group = uniffi_meta::MetadataGroup {
            namespace: uniffi_meta::NamespaceMetadata {
                crate_name: "nested_streams_crate".to_owned(),
                name: "nested_streams".to_owned(),
            },
            namespace_docstring: None,
            items: Default::default(),
        };
        group.add_item(
            uniffi_meta::RecordMetadata {
                module_path: "nested_streams_crate".to_owned(),
                name: "Envelope".to_owned(),
                orig_name: None,
                rust_path: None,
                remote: false,
                fields: vec![uniffi_meta::FieldMetadata {
                    name: "streams".to_owned(),
                    orig_name: None,
                    ty: uniffi_meta::Type::Map {
                        key_type: Box::new(stream_item(uniffi_meta::Type::UInt32)),
                        value_type: Box::new(uniffi_meta::Type::Stream {
                            item_type: Box::new(uniffi_meta::Type::String),
                            error_type: Some(Box::new(uniffi_meta::Type::String)),
                            is_send: true,
                        }),
                    },
                    default: None,
                    docstring: None,
                }],
                docstring: None,
            }
            .into(),
        );
        group.add_item(
            uniffi_meta::FnMetadata {
                module_path: "nested_streams_crate".to_owned(),
                name: "consume".to_owned(),
                orig_name: None,
                is_async: false,
                rust_async: false,
                rust_return_is_result: false,
                rust_stream_item_is_result: false,
                inputs: vec![uniffi_meta::FnParamMetadata::simple(
                    "envelope",
                    uniffi_meta::Type::Record {
                        module_path: "nested_streams_crate".to_owned(),
                        name: "Envelope".to_owned(),
                    },
                )],
                return_type: None,
                throws: None,
                checksum: None,
                docstring: None,
            }
            .into(),
        );
        let component = Component {
            ci: ComponentInterface::from_metadata(group).unwrap(),
            config: JsConfig::default(),
        };
        let package = normalize(BindingInput::new(&[component])).unwrap();
        let operation = package.rust.engines[&EngineKind::Napi]
            .operations
            .iter()
            .find(|operation| operation.source_key.name() == "consume")
            .expect("nested stream operation should be present");
        assert_eq!(operation.stream_resources.len(), 2);
        let input = operation
            .stream_resources
            .iter()
            .find(|resource| resource.direction == StreamDirection::Input)
            .expect("map key input stream should be present");
        let output = operation
            .stream_resources
            .iter()
            .find(|resource| resource.direction == StreamDirection::Output)
            .expect("map value output stream should be present");
        assert_eq!(input.path.to_string(), "argument[0].field[streams].key");
        assert_eq!(output.path.to_string(), "argument[0].field[streams].value");
        assert_eq!(input.item.rust_type, RustType::Scalar(ScalarType::U32));
        assert_eq!(input.error.rust_type, RustType::Scalar(ScalarType::String));
        assert_eq!(output.item.rust_type, RustType::Scalar(ScalarType::String));
        assert_eq!(output.error.rust_type, RustType::Scalar(ScalarType::String));
        assert!(input.is_send && output.is_send);
        assert_eq!(input.slot_operation_ids.len(), 2);
        assert_eq!(output.slot_operation_ids.len(), 2);
    }
}

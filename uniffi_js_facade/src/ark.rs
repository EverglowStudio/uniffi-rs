//! Strict ArkTS package printer.
//!
//! This module deliberately owns the ArkTS policy.  It consumes the public AST
//! built by `lib.rs`, sorts every table by its canonical dense ID, and emits a
//! single package-root implementation/declaration pair.  There is no
//! intermediate JavaScript source and no descriptor interpreter in the output:
//! conversion helpers are generated for each operation/type use site.
//! Named helpers are reserved before their bodies and reused within the same
//! operation and remaining resource-path context. Recursive data types thus
//! produce finite code without borrowing callback contracts from another path.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use uniffi_js_abi::{
    AsyncKind, DefaultValue, ObjectKind, OperationKind, OperationOwner, ScalarType, TypeSourceKey,
    ValueType,
};
use uniffi_js_engine_schema::{
    CallbackReentrancy, CallbackRetention, CallbackThreading, StreamDirection,
};

use crate::{
    append_call_options, call_options_name, custom_type_import_alias, rewrite_custom_type_import,
    AstCallbackUseSite, AstComponent, AstOperation, AstStreamResource, AstType, AstTypeKind,
    AstVariant, FacadeError, PublicAst, PublicFile, PublicFileRole,
};

const THROWN_ERROR_PATH: &str = "error";

#[derive(Clone, Debug)]
struct Model<'a> {
    ast: &'a PublicAst,
    components: Vec<&'a AstComponent>,
    types: Vec<&'a AstType>,
    operations: Vec<&'a AstOperation>,
    type_names: BTreeMap<TypeSourceKey, String>,
    component_names: BTreeMap<uniffi_js_abi::ComponentId, String>,
    custom_imports: Vec<String>,
}

impl<'a> Model<'a> {
    fn new(ast: &'a PublicAst) -> Result<Self, FacadeError> {
        let mut components = ast.components.iter().collect::<Vec<_>>();
        components.sort_by_key(|component| component.id);
        let mut types = ast.types.iter().collect::<Vec<_>>();
        types.sort_by_key(|ty| ty.id);
        let mut operations = ast.operations.iter().collect::<Vec<_>>();
        operations.sort_by_key(|operation| operation.id);
        let mut callback_ids = BTreeMap::<TypeSourceKey, BTreeSet<u32>>::new();
        for operation in &operations {
            // Callback contracts are represented by the dedicated callback-owner
            // operations.  TraitBoth also emits an Object/Method operation for
            // the JS -> Rust call path; that operation is not a callback adapter
            // method and must not participate in callback-ID validation.
            let callback_method = operation.kind == OperationKind::CallbackMethod
                && matches!(operation.source_key.owner(), OperationOwner::Callback(_));
            if callback_method {
                let Some(method_id) = operation.callback_method_id else {
                    return Err(FacadeError::MissingCallbackMethodId { id: operation.id });
                };
                let owner = match operation.source_key.owner() {
                    OperationOwner::Object(key)
                    | OperationOwner::Value(key)
                    | OperationOwner::Callback(key) => Some(key),
                    OperationOwner::Namespace => operation.receiver_type.and_then(|id| {
                        ast.types
                            .iter()
                            .find(|ty| ty.id == id)
                            .map(|ty| &ty.source_key)
                    }),
                };
                if let Some(owner) = owner {
                    if !callback_ids
                        .entry(owner.clone())
                        .or_default()
                        .insert(method_id)
                    {
                        return Err(FacadeError::DuplicateCallbackMethodId { id: operation.id });
                    }
                }
            }
        }

        let mut component_names = BTreeMap::new();
        let mut used_component_names = HashSet::new();
        for component in &components {
            let base = safe_ident(&component.namespace);
            let mut name = base.clone();
            let mut suffix = 2usize;
            while !used_component_names.insert(name.clone()) {
                name = format!("{base}_{suffix}");
                suffix += 1;
            }
            component_names.insert(component.id, name);
        }

        // Public names are kept when they are globally unique.  A component
        // prefix is required for a duplicate (including record/object pairs)
        // so one package class/factory can never be shadowed by another owner.
        let mut counts = BTreeMap::<String, usize>::new();
        for ty in &types {
            *counts.entry(ty.name.clone()).or_default() += 1;
        }
        let mut type_names = BTreeMap::new();
        let mut used = HashSet::new();
        let reserved = [
            "ArkValue",
            "ArkRecord",
            "ArkMap",
            "ArkSet",
            "ArkErrorData",
            "ArkCallResult",
            "ArkStreamStep",
            "UniFfiError",
            "BackendSession",
            "BackendSessionOptions",
            "CallControl",
            "CallOptions",
            "CallSignal",
            "CallController",
            "Host",
            "CallbackRegistry",
            "ObjectLease",
            "Namespace",
        ];
        for ty in &types {
            let component = safe_ident(ty.source_key.component().namespace());
            let base = safe_ident(&ty.name);
            let mut name = if counts.get(&ty.name).copied().unwrap_or(0) > 1 {
                format!("{component}_{base}")
            } else {
                base
            };
            if reserved.iter().any(|reserved_name| *reserved_name == name) {
                name = format!("{component}_{name}");
            }
            if !used.insert(name.clone()) {
                let mut suffix = 2usize;
                while !used.insert(format!("{name}_{suffix}")) {
                    suffix += 1;
                }
                name = format!("{name}_{suffix}");
            }
            type_names.insert(ty.source_key.clone(), name);
        }

        let mut custom_imports = BTreeSet::new();
        for ty in &types {
            if let AstTypeKind::Custom { config, .. } = &ty.kind {
                let private_name = custom_type_import_alias(ty);
                for import in &config.imports {
                    let line = ark_import_line(import, ty.source_key.component().namespace())
                        .ok_or_else(|| FacadeError::UnsupportedArkImport {
                            import: import.clone(),
                        })?;
                    if !line.is_empty() {
                        custom_imports.insert(
                            rewrite_custom_type_import(
                                &line,
                                &config.public_type_name,
                                &private_name,
                            )
                            .unwrap_or(line),
                        );
                    }
                }
            }
        }

        Ok(Self {
            ast,
            components,
            types,
            operations,
            type_names,
            component_names,
            custom_imports: custom_imports.into_iter().collect(),
        })
    }

    fn type_name(&self, key: &TypeSourceKey) -> String {
        self.type_names
            .get(key)
            .cloned()
            .unwrap_or_else(|| "never".to_owned())
    }

    fn component_name(&self, id: uniffi_js_abi::ComponentId) -> String {
        self.component_names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("Component{}", id.index()))
    }

    fn ty_for(&self, key: &TypeSourceKey) -> Option<&AstType> {
        self.types.iter().copied().find(|ty| ty.source_key == *key)
    }

    fn operations_for_component(&self, component: &AstComponent) -> Vec<&AstOperation> {
        self.operations
            .iter()
            .copied()
            .filter(|operation| operation.component_id == component.id)
            .collect()
    }

    fn callback_use(
        &self,
        operation_id: uniffi_js_abi::OperationId,
        path: &str,
    ) -> Option<&AstCallbackUseSite> {
        self.ast.callbacks.iter().find(|callback| {
            callback.operation_id == operation_id && callback.path.to_string() == path
        })
    }

    fn named_helper_key(
        &self,
        ty: &ValueType,
        path: &str,
        operation_id: Option<uniffi_js_abi::OperationId>,
    ) -> Option<NamedHelperKey> {
        let ValueType::Named(type_key) = ty else {
            return None;
        };
        // Distinguish an exception from a return value of the same error type.
        // Keeping the full value path would create a new key on every recursive
        // edge; keeping only the type would mix distinct callback contracts.
        let relative_path = |resource_path: &str| {
            let suffix = resource_path.strip_prefix(path)?;
            (suffix.is_empty() || suffix.starts_with('.')).then(|| suffix.to_owned())
        };
        let callbacks = self
            .ast
            .callbacks
            .iter()
            .enumerate()
            .filter(|(_, site)| Some(site.operation_id) == operation_id)
            .filter_map(|(index, site)| {
                relative_path(&site.path.to_string()).map(|suffix| (index, suffix))
            })
            .collect();
        let streams = self
            .ast
            .streams
            .iter()
            .filter(|site| Some(site.operation_id) == operation_id)
            .filter_map(|site| relative_path(&site.path).map(|suffix| (site.id, suffix)))
            .collect();
        Some(NamedHelperKey {
            type_key: type_key.clone(),
            operation_id,
            thrown_error: path == THROWN_ERROR_PATH,
            callbacks,
            streams,
        })
    }

    fn stream_resource<'b>(
        &self,
        operation: &'b AstOperation,
        direction: StreamDirection,
    ) -> Result<&'b AstStreamResource, FacadeError> {
        let mut matches = operation
            .stream_resources
            .iter()
            .filter(|resource| resource.direction == direction);
        let Some(resource) = matches.next() else {
            return Err(FacadeError::MissingStreamSlot {
                operation: operation.id,
            });
        };
        if matches.next().is_some() {
            return Err(FacadeError::AmbiguousStreamResource {
                operation: operation.id,
            });
        }
        Ok(resource)
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct NamedHelperKey {
    type_key: TypeSourceKey,
    operation_id: Option<uniffi_js_abi::OperationId>,
    thrown_error: bool,
    callbacks: Vec<(usize, String)>,
    streams: Vec<(uniffi_js_abi::StreamUseSiteId, String)>,
}

#[derive(Default)]
struct Helpers {
    lower: Vec<String>,
    lift: Vec<String>,
    named_lower: BTreeMap<NamedHelperKey, String>,
    named_lift: BTreeMap<NamedHelperKey, String>,
    callback: Vec<String>,
    counter: usize,
}

impl Helpers {
    fn next(&mut self, prefix: &str) -> String {
        let name = format!("__ark_{prefix}_{}", self.counter);
        self.counter += 1;
        name
    }
}

pub(crate) fn render_inventory(ast: &PublicAst) -> Result<Vec<PublicFile>, FacadeError> {
    let model = Model::new(ast)?;
    let implementation = render_implementation(&model)?;
    let declaration = render_declaration(&model)?;
    let mut names = vec![
        "UniffiError".to_owned(),
        "CallOptions".to_owned(),
        "CallSignal".to_owned(),
        "UniFfiStream".to_owned(),
        "UniFfiInputStream".to_owned(),
        "ArkStreamStep".to_owned(),
    ];
    for ty in &model.types {
        names.push(model.type_name(&ty.source_key).to_owned());
        if let AstTypeKind::Error { variants } = &ty.kind {
            names.extend(
                variants
                    .iter()
                    .filter(|variant| !variant.fields.is_empty())
                    .map(|variant| error_payload_name(&model, ty, variant)),
            );
        }
    }
    for component in &model.components {
        names.push(format!("{}Api", model.component_name(component.id)));
    }
    let public = format!("// AUTOGENERATED business declarations and values.\nexport {{ {} }} from \"./platform\";\n", names.join(", "));
    Ok(vec![
        PublicFile::new(
            "platform.ets",
            implementation.into_bytes(),
            PublicFileRole::Implementation,
        ),
        PublicFile::new(
            "platform.d.ets",
            declaration.into_bytes(),
            PublicFileRole::Declaration,
        ),
        PublicFile::new(
            "Index.ets",
            public.clone().into_bytes(),
            PublicFileRole::Implementation,
        ),
        PublicFile::new(
            "Index.d.ets",
            public.into_bytes(),
            PublicFileRole::Declaration,
        ),
    ])
}

fn safe_ident(value: &str) -> String {
    let mut output = String::new();
    for character in value.chars() {
        if character.is_ascii_alphanumeric() || character == '_' {
            output.push(character);
        } else {
            output.push('_');
        }
    }
    if output.is_empty() {
        "Component".to_owned()
    } else if output
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_digit())
    {
        format!("_{output}")
    } else {
        output
    }
}

fn ark_import_line(import: &str, component_namespace: &str) -> Option<String> {
    let trimmed = import.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() {
        return Some(String::new());
    }
    // Custom modules are supplied by the consumer. Preserve the import shape;
    // package-relative paths are rebased below for the ArkTS root facade.
    let line = if trimmed.starts_with("import ") {
        format!("{trimmed};\n")
    } else {
        format!("import {trimmed};\n")
    };
    rebase_ark_import(&line, component_namespace)
}

/// Custom import paths are authored relative to the shared component module
/// (`components/<namespace>/index.js`).  ArkTS has one package-root facade, so
/// resolve the same package file and emit a module specifier relative to
/// `Index.ets`.  Imports which escape the generated source root are rejected:
/// managed custom support must be copied into that atomic root.
fn rebase_ark_import(line: &str, component_namespace: &str) -> Option<String> {
    let quote_end = line.rfind(['"', '\''])?;
    let quote = line.as_bytes()[quote_end] as char;
    let quote_start = line[..quote_end].rfind(quote)?;
    let specifier = &line[quote_start + 1..quote_end];
    if !specifier.starts_with('.') {
        return Some(line.to_owned());
    }

    let mut resolved = vec!["components", component_namespace];
    for segment in specifier.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                resolved.pop()?;
            }
            value => resolved.push(value),
        }
    }
    let rebased = format!("./{}", resolved.join("/"));
    Some(format!(
        "{}{}{}",
        &line[..quote_start + 1],
        rebased,
        &line[quote_end..]
    ))
}

fn render_implementation(model: &Model<'_>) -> Result<String, FacadeError> {
    let mut out = String::new();
    for import in &model.custom_imports {
        out.push_str(import);
    }
    if !model.custom_imports.is_empty() {
        out.push('\n');
    }
    out.push_str(ARK_RUNTIME);
    out.push('\n');
    out.push_str(&render_type_definitions(model, false));
    out.push('\n');
    out.push_str(&render_api_declarations(model, false));
    out.push('\n');

    let mut helpers = Helpers::default();
    // Callback adapters are emitted before operation wrappers so generated
    // functions can refer to them without an opaque method table.
    for ty in &model.types {
        if matches!(ty.kind, AstTypeKind::Callback)
            || matches!(
                ty.kind,
                AstTypeKind::Object {
                    kind: ObjectKind::TraitBoth | ObjectKind::TraitForeignOnly
                }
            )
        {
            out.push_str(&render_callback_interface_adapter(model, ty, &mut helpers)?);
            out.push('\n');
        }
    }
    out.push_str(&render_object_classes(model));
    out.push('\n');

    let mut operation_bodies = String::new();
    for operation in &model.operations {
        // Callback methods are invoked through the generated adapter and are
        // not exposed as package namespace functions.
        if matches!(operation.source_key.owner(), OperationOwner::Callback(_)) {
            continue;
        }
        operation_bodies.push_str(&render_operation_helpers(model, operation, &mut helpers)?);
        operation_bodies.push('\n');
    }
    out.push_str(&helpers.lower.join("\n"));
    if !helpers.lower.is_empty() {
        out.push('\n');
    }
    out.push_str(&helpers.lift.join("\n"));
    if !helpers.lift.is_empty() {
        out.push('\n');
    }
    out.push_str(&helpers.callback.join("\n"));
    if !helpers.callback.is_empty() {
        out.push('\n');
    }
    out.push_str(&operation_bodies);
    out.push_str(&render_factory_and_namespace(model));
    Ok(out)
}

fn render_declaration(model: &Model<'_>) -> Result<String, FacadeError> {
    let mut out = String::new();
    for import in &model.custom_imports {
        out.push_str(import);
    }
    if !model.custom_imports.is_empty() {
        out.push('\n');
    }
    out.push_str("// AUTOGENERATED strict ArkTS declaration; package-root facade.\n");
    out.push_str(&render_runtime_declarations());
    out.push('\n');
    out.push_str(&render_type_definitions(model, true));
    out.push('\n');
    out.push_str(&render_api_declarations(model, true));
    out.push('\n');
    out.push_str(&render_object_declarations(model));
    out.push_str("export declare function createNamespace(session: BackendSession): Namespace;\n");
    Ok(out)
}

fn render_type_name(model: &Model<'_>, ty: &ValueType) -> String {
    match ty {
        ValueType::Scalar(scalar) => match scalar {
            ScalarType::Bool => "boolean".to_owned(),
            ScalarType::I64 | ScalarType::U64 => "bigint".to_owned(),
            ScalarType::Bytes => "Uint8Array".to_owned(),
            ScalarType::String => "string".to_owned(),
            _ => "number".to_owned(),
        },
        ValueType::Timestamp => "Date".to_owned(),
        ValueType::Duration => "number".to_owned(),
        ValueType::Named(key) => model.type_name(key),
        ValueType::Optional(inner) => format!("{} | null", render_type_name(model, inner)),
        ValueType::Sequence(inner) => format!("Array<{}>", render_type_name(model, inner)),
        ValueType::Map(key, value) => format!(
            "Map<{}, {}>",
            render_type_name(model, key),
            render_type_name(model, value)
        ),
        ValueType::Set(inner) => format!("Set<{}>", render_type_name(model, inner)),
        ValueType::InputStream { item: inner, .. } => {
            format!("UniFfiInputStream<{}>", render_type_name(model, inner))
        }
        ValueType::OutputStream { item: inner, .. } => {
            format!("UniFfiStream<{}>", render_type_name(model, inner))
        }
    }
}

fn render_type_definitions(model: &Model<'_>, declaration: bool) -> String {
    let mut out = String::new();
    // Error payloads contain lifted domain values. Keep their finite union
    // separate from ArkValue, which is used only at the backend boundary.
    let mut error_payloads = vec!["ArkValue".to_owned()];
    for ty in &model.types {
        if let AstTypeKind::Error { variants } = &ty.kind {
            for variant in variants.iter().filter(|variant| !variant.fields.is_empty()) {
                error_payloads.push(error_payload_name(model, ty, variant));
            }
        }
    }
    out.push_str(&format!(
        "export type ArkErrorData = {};\n",
        error_payloads.join(" | ")
    ));
    for ty in &model.types {
        let name = model.type_name(&ty.source_key);
        match &ty.kind {
            AstTypeKind::Record { fields } => {
                out.push_str(&format!("export interface {name} {{\n"));
                for field in fields {
                    out.push_str(&format!(
                        "  {}{}: {};\n",
                        field.name,
                        if field.default.is_some() { "?" } else { "" },
                        render_type_name(model, &field.ty)
                    ));
                }
                out.push_str("}\n");
            }
            AstTypeKind::Enum { variants } => {
                render_enum_definition(model, &mut out, ty, name, variants, declaration)
            }
            AstTypeKind::Error { variants } => {
                let mut payloads = Vec::new();
                for variant in variants.iter().filter(|variant| !variant.fields.is_empty()) {
                    let payload = error_payload_name(model, ty, variant);
                    out.push_str(&format!("export interface {payload} {{\n"));
                    for field in &variant.fields {
                        out.push_str(&format!(
                            "  readonly {}: {};\n",
                            field.name,
                            render_type_name(model, &field.ty)
                        ));
                    }
                    out.push_str("}\n");
                    payloads.push(payload);
                }
                payloads.push("null".to_owned());
                let data_type = payloads.join(" | ");
                if declaration {
                    out.push_str(&format!(
                        "export declare class {name} extends UniffiError {{\n  readonly data: {data_type};\n  constructor(message?: string, variant?: string | null, data?: {data_type});\n}}\n"
                    ));
                } else {
                    out.push_str(&format!(
                        "export class {name} extends UniffiError {{\n  readonly data: {data_type};\n  constructor(message: string = \"\", variant: string | null = null, data: {data_type} = null) {{ super(\"{}\", message, variant, data); this.data = data; }}\n}}\n",
                        name
                    ));
                }
            }
            AstTypeKind::Custom { config, builtin } => {
                let private_name = custom_type_import_alias(ty);
                let uses_import_alias = config.imports.iter().any(|import| {
                    ark_import_line(import, ty.source_key.component().namespace()).is_some_and(
                        |line| {
                            rewrite_custom_type_import(
                                &line,
                                &config.public_type_name,
                                &private_name,
                            )
                            .is_some()
                        },
                    )
                });
                let public_type = if uses_import_alias {
                    private_name
                } else if config.public_type_name.is_empty() {
                    render_type_name(model, builtin)
                } else {
                    config.public_type_name.clone()
                };
                out.push_str(&format!("export type {name} = {public_type};\n"));
            }
            AstTypeKind::Object {
                kind: ObjectKind::TraitForeignOnly,
            } => {
                out.push_str(&format!("export interface {name} {{\n"));
                for operation in model.operations.iter().copied().filter(|operation| {
                    matches!(operation.source_key.owner(), OperationOwner::Callback(key) if key == &ty.source_key && operation.kind == OperationKind::CallbackMethod)
                }) {
                    out.push_str(&format_callback_signature(model, operation));
                }
                out.push_str("}\n");
            }
            AstTypeKind::Object { .. } => {}
            AstTypeKind::Callback => {
                out.push_str(&format!("export interface {name} {{\n"));
                for operation in model.operations.iter().copied().filter(|operation| {
                    matches!(operation.source_key.owner(), OperationOwner::Callback(key) if key == &ty.source_key && operation.kind == OperationKind::CallbackMethod)
                }) {
                    out.push_str(&format_callback_signature(model, operation));
                }
                out.push_str("}\n");
            }
        }
    }
    if !declaration {
        out.push_str(&render_record_field_readers(model));
    }
    out
}

fn error_payload_name(model: &Model<'_>, ty: &AstType, variant: &AstVariant) -> String {
    format!(
        "{}_{}Data",
        model.type_name(&ty.source_key),
        safe_ident(&variant.name)
    )
}

/// Return the private reader name for a tagged value carrier.  The reader is
/// generated from the named type's public fields, so ArkTS never has to use a
/// dynamic property/index signature to consume an OHOS N-API plain object.
fn record_field_reader_name(type_id: u32) -> String {
    format!("__arkRecordField{type_id}")
}

fn render_record_field_readers(model: &Model<'_>) -> String {
    let mut out = String::new();
    for ty in &model.types {
        let fields = match &ty.kind {
            AstTypeKind::Record { fields } => fields,
            AstTypeKind::Enum { variants } | AstTypeKind::Error { variants } => {
                // Tagged N-API enum/error carriers put the discriminator and
                // all variant payload fields on one plain object.  Keep one
                // statically declared carrier per named type and de-duplicate
                // fields shared by multiple variants.
                let mut names = BTreeSet::from(["tag".to_owned()]);
                let mut fields = Vec::new();
                for variant in variants {
                    for field in &variant.fields {
                        if names.insert(field.name.clone()) {
                            fields.push(field.clone());
                        }
                    }
                }
                let carrier_name = format!("__ArkRecordCarrier{}", ty.id.index());
                out.push_str(&format!("interface {carrier_name} {{\n"));
                out.push_str("  tag?: ArkValue;\n");
                for field in &fields {
                    out.push_str(&format!("  {}?: ArkValue;\n", field.name));
                }
                out.push_str("}\n");
                out.push_str(&render_record_field_reader_body(
                    ty.id.index(),
                    &carrier_name,
                    std::iter::once("tag".to_owned())
                        .chain(fields.iter().map(|field| field.name.clone())),
                ));
                continue;
            }
            _ => continue,
        };
        let carrier_name = format!("__ArkRecordCarrier{}", ty.id.index());
        out.push_str(&format!("interface {carrier_name} {{\n"));
        for field in fields {
            out.push_str(&format!("  {}?: ArkValue;\n", field.name));
        }
        out.push_str("}\n");
        out.push_str(&render_record_field_reader_body(
            ty.id.index(),
            &carrier_name,
            fields.iter().map(|field| field.name.clone()),
        ));
    }
    out
}

fn render_record_field_reader_body(
    type_id: u32,
    carrier_name: &str,
    fields: impl IntoIterator<Item = String>,
) -> String {
    let reader = record_field_reader_name(type_id);
    let mut out = format!(
        "function {reader}(value: ArkValue, name: string): ArkValue {{\n  if (value instanceof ArkRecord) return value.get(name);\n  const raw: {carrier_name} = value as {carrier_name};\n"
    );
    for field in fields {
        out.push_str(&format!(
            "  if (name === \"{}\") {{ const field: ArkValue | undefined = raw.{}; if (field === undefined) throw new UniffiError(\"UniffiRecordField\", \"missing record field \" + name); return field; }}\n",
            escape_string(&field),
            field,
        ));
    }
    out.push_str(
        "  throw new UniffiError(\"UniffiRecordField\", \"invalid record field \" + name);\n}\n",
    );
    out
}

fn render_enum_definition(
    model: &Model<'_>,
    out: &mut String,
    ty: &AstType,
    name: String,
    variants: &[AstVariant],
    declaration: bool,
) {
    let variant_names = variants
        .iter()
        .map(|variant| format!("{name}_{}", safe_ident(&variant.name)))
        .collect::<Vec<_>>();
    out.push_str(&format!(
        "export type {name} = {};\n",
        variant_names.join(" | ")
    ));
    for variant in variants {
        let variant_name = format!("{name}_{}", safe_ident(&variant.name));
        out.push_str(&format!(
            "export interface {variant_name} {{\n  readonly tag: \"{}\";\n",
            variant.name
        ));
        for field in &variant.fields {
            out.push_str(&format!(
                "  readonly {}: {};\n",
                field.name,
                render_type_name(model, &field.ty)
            ));
        }
        out.push_str("}\n");
        if !variant.fields.is_empty() {
            out.push_str(&format!("export interface {variant_name}Input {{\n"));
            for field in &variant.fields {
                out.push_str(&format!(
                    "  readonly {}: {};\n",
                    field.name,
                    render_type_name(model, &field.ty)
                ));
            }
            out.push_str("}\n");
        }
    }
    out.push_str(&format!("export interface {name}Value {{\n"));
    for variant in variants {
        let variant_name = format!("{name}_{}", safe_ident(&variant.name));
        if variant.fields.is_empty() {
            out.push_str(&format!("  readonly {}: {variant_name};\n", variant.name));
        } else {
            out.push_str(&format!(
                "  readonly {}: (value: {variant_name}Input) => {variant_name};\n",
                variant.name
            ));
        }
    }
    for operation in model.operations.iter().copied().filter(|operation| {
        matches!(operation.source_key.owner(), OperationOwner::Value(key) if key == &ty.source_key)
    }) {
        out.push_str(&format_api_value_operation_signature(
            model, operation, "  ",
        ));
    }
    out.push_str("}\n");
    // ArkTS forbids a type alias and value declaration from sharing a name.
    // Keep the enum value namespace package-local; public consumers reach it
    // through the component API (`namespace.<component>.{name}`).
    if declaration {
        return;
    }
    let value_name = format!("__arkEnum_{}", safe_ident(&name));
    let variants_type = format!("__ArkEnum{}Variants", safe_ident(&name));
    out.push_str(&format!("interface {variants_type} {{\n"));
    for variant in variants {
        let variant_name = format!("{name}_{}", safe_ident(&variant.name));
        if variant.fields.is_empty() {
            out.push_str(&format!("  readonly {}: {variant_name};\n", variant.name));
        } else {
            out.push_str(&format!(
                "  readonly {}: (value: {variant_name}Input) => {variant_name};\n",
                variant.name
            ));
        }
    }
    out.push_str("}\n");
    out.push_str(&format!("const {value_name}: {variants_type} = {{\n"));
    for variant in variants {
        let variant_name = format!("{name}_{}", safe_ident(&variant.name));
        if variant.fields.is_empty() {
            out.push_str(&format!(
                "  {}: {{ tag: \"{}\" }} as {},\n",
                variant.name, variant.name, variant_name
            ));
        } else {
            out.push_str(&format!(
                "  {}: (value: {variant_name}Input): {variant_name} => {{ const result: {variant_name} = {{ tag: \"{}\"",
                variant.name, variant.name
            ));
            for field in &variant.fields {
                out.push_str(&format!(", {}: value.{}", field.name, field.name));
            }
            out.push_str(" }; return result; },\n");
        }
    }
    out.push_str("};\n");
}

fn format_callback_signature(model: &Model<'_>, operation: &AstOperation) -> String {
    let args = operation
        .arguments
        .iter()
        .map(|argument| {
            format!(
                "{}: {}",
                argument.name,
                render_type_name(model, &argument.ty)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let return_type = operation
        .return_type
        .as_ref()
        .map(|value| render_type_name(model, value))
        .unwrap_or_else(|| "void".to_owned());
    let return_type = if operation.async_kind == AsyncKind::Async {
        format!("Promise<{return_type}>")
    } else {
        return_type
    };
    format!("  {}({args}): {return_type};\n", operation.name)
}

fn render_api_declarations(model: &Model<'_>, declaration: bool) -> String {
    let mut out = String::new();
    for component in &model.components {
        let component_name = model.component_name(component.id);
        out.push_str(&format!("export interface {component_name}Api {{\n"));
        let operations = model.operations_for_component(component);
        for operation in operations.iter().copied().filter(|operation| {
            operation.receiver_type.is_none()
                && matches!(operation.source_key.owner(), OperationOwner::Namespace)
                && !matches!(
                    operation.kind,
                    OperationKind::OutputStreamNext
                        | OperationKind::OutputStreamCancel
                        | OperationKind::InputStreamPull
                        | OperationKind::InputStreamCancel
                )
        }) {
            out.push_str(&format_api_operation_signature(model, operation, "  "));
        }
        for ty in model
            .types
            .iter()
            .copied()
            .filter(|ty| ty.source_key.component().namespace() == component.namespace)
        {
            let value_ops = model
                .operations
                .iter()
                .copied()
                .filter(|operation| {
                    matches!(operation.source_key.owner(), OperationOwner::Value(key) if key == &ty.source_key)
                })
                .collect::<Vec<_>>();
            if !value_ops.is_empty() || matches!(ty.kind, AstTypeKind::Enum { .. }) {
                out.push_str(&format!(
                    "  readonly {}: {}Value;\n",
                    model.type_name(&ty.source_key),
                    model.type_name(&ty.source_key)
                ));
            }
            if matches!(ty.kind, AstTypeKind::Object { .. }) {
                let constructors = model
                    .operations
                    .iter()
                    .copied()
                    .filter(|operation| {
                        operation.kind == OperationKind::Constructor
                            && matches!(operation.source_key.owner(), OperationOwner::Object(key) if key == &ty.source_key)
                    })
                    .collect::<Vec<_>>();
                if !constructors.is_empty() {
                    out.push_str(&format!(
                        "  readonly {}: {}Constructor;\n",
                        model.type_name(&ty.source_key),
                        model.type_name(&ty.source_key)
                    ));
                }
            }
        }
        out.push_str("}\n");

        // Value and constructor interfaces are owner-scoped through the
        // component API.  Their type names are canonical owner names even
        // when a foreign component uses them in a signature.
        for ty in model
            .types
            .iter()
            .copied()
            .filter(|ty| ty.source_key.component().namespace() == component.namespace)
        {
            let value_ops = model
                .operations
                .iter()
                .copied()
                .filter(|operation| {
                    matches!(operation.source_key.owner(), OperationOwner::Value(key) if key == &ty.source_key)
                })
                .collect::<Vec<_>>();
            if !value_ops.is_empty() && !matches!(ty.kind, AstTypeKind::Enum { .. }) {
                out.push_str(&format!(
                    "export interface {}Value {{\n",
                    model.type_name(&ty.source_key)
                ));
                for operation in value_ops {
                    out.push_str(&format_api_value_operation_signature(
                        model, operation, "  ",
                    ));
                }
                out.push_str("}\n");
            }
            if matches!(ty.kind, AstTypeKind::Object { .. }) {
                let constructors = model
                    .operations
                    .iter()
                    .copied()
                    .filter(|operation| {
                        operation.kind == OperationKind::Constructor
                            && matches!(operation.source_key.owner(), OperationOwner::Object(key) if key == &ty.source_key)
                    })
                    .collect::<Vec<_>>();
                if !constructors.is_empty() {
                    out.push_str(&format!(
                        "export interface {}Constructor {{\n",
                        model.type_name(&ty.source_key)
                    ));
                    for operation in constructors {
                        out.push_str(&format_api_constructor_signature(
                            model,
                            operation,
                            "  ",
                            &model.type_name(&ty.source_key),
                        ));
                    }
                    out.push_str("}\n");
                }
            }
        }
    }
    out.push_str("export interface Namespace {\n");
    for component in &model.components {
        let name = model.component_name(component.id);
        out.push_str(&format!("  readonly {name}: {name}Api;\n"));
    }
    out.push_str("}\n");
    let _ = declaration;
    out
}

fn format_operation_signature(model: &Model<'_>, operation: &AstOperation, indent: &str) -> String {
    let args = operation
        .arguments
        .iter()
        .map(|argument| {
            format!(
                "{}{}: {}",
                argument.name,
                if argument.default.is_some() { "?" } else { "" },
                render_type_name(model, &argument.ty)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let args = append_call_options(operation, args, true);
    let return_type = operation_return_type(model, operation);
    format!("{indent}{}({args}): {return_type};\n", operation.name)
}

fn format_api_operation_signature(
    model: &Model<'_>,
    operation: &AstOperation,
    indent: &str,
) -> String {
    let args = operation
        .arguments
        .iter()
        .map(|argument| {
            format!(
                "{}{}: {}",
                argument.name,
                if argument.default.is_some() { "?" } else { "" },
                render_type_name(model, &argument.ty)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let args = append_call_options(operation, args, true);
    format!(
        "{indent}readonly {}: ({args}) => {};\n",
        operation.name,
        operation_return_type(model, operation)
    )
}

fn format_api_value_operation_signature(
    model: &Model<'_>,
    operation: &AstOperation,
    indent: &str,
) -> String {
    let owner = match operation.source_key.owner() {
        OperationOwner::Value(key) => model.type_name(key),
        _ => return format_api_operation_signature(model, operation, indent),
    };
    let mut args = if operation.kind == OperationKind::Constructor {
        Vec::new()
    } else {
        vec![format!("self_: {owner}")]
    };
    args.extend(operation.arguments.iter().map(|argument| {
        format!(
            "{}{}: {}",
            argument.name,
            if argument.default.is_some() { "?" } else { "" },
            render_type_name(model, &argument.ty)
        )
    }));
    format!(
        "{indent}readonly {}: ({}) => {};\n",
        operation.name,
        append_call_options(operation, args.join(", "), true),
        operation_return_type(model, operation)
    )
}

fn format_api_constructor_signature(
    model: &Model<'_>,
    operation: &AstOperation,
    indent: &str,
    object_name: &str,
) -> String {
    let args = operation
        .arguments
        .iter()
        .map(|argument| {
            format!(
                "{}{}: {}",
                argument.name,
                if argument.default.is_some() { "?" } else { "" },
                render_type_name(model, &argument.ty)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let args = append_call_options(operation, args, true);
    let return_type = if operation.async_kind == AsyncKind::Async {
        format!("Promise<{object_name}>")
    } else {
        object_name.to_owned()
    };
    format!(
        "{indent}readonly {}: ({args}) => {return_type};\n",
        operation.name
    )
}

fn operation_return_type(model: &Model<'_>, operation: &AstOperation) -> String {
    let return_type = operation
        .return_type
        .as_ref()
        .map(|value| render_type_name(model, value))
        .unwrap_or_else(|| "void".to_owned());
    if operation.async_kind == AsyncKind::Async {
        format!("Promise<{return_type}>")
    } else {
        return_type
    }
}

fn render_object_classes(model: &Model<'_>) -> String {
    let mut out = String::new();
    for ty in &model.types {
        if !matches!(ty.kind, AstTypeKind::Object { .. })
            || matches!(
                ty.kind,
                AstTypeKind::Object {
                    kind: ObjectKind::TraitForeignOnly
                }
            )
        {
            continue;
        }
        let name = model.type_name(&ty.source_key);
        out.push_str(&format!(
            "export class {name} {{\n  private constructor(token: ArkObjectToken, handle: ArkValue) {{ __registerObject(this, token.session, handle, {}, {}); }}\n  static __arkCreate(token: ArkObjectToken, handle: ArkValue): {name} {{ if (token.ownerTypeId !== {}) throw new UniffiError(\"UniffiObjectOwner\", \"object token owner mismatch\"); return new {name}(token, handle); }}\n",
            ty.id.index(),
            model.ast.lifecycle.close_methods.contains_key(&ty.id),
            ty.id.index()
        ));
        for operation in model.operations.iter().copied().filter(|operation| {
            operation.receiver_type == Some(ty.id)
                && !matches!(
                    operation.kind,
                    OperationKind::OutputStreamNext
                        | OperationKind::OutputStreamCancel
                        | OperationKind::InputStreamPull
                        | OperationKind::InputStreamCancel
                )
        }) {
            out.push_str(
                &format_operation_signature(model, operation, "  ").replace(";\n", " {\n"),
            );
            let args = operation
                .arguments
                .iter()
                .map(|argument| argument.name.clone())
                .collect::<Vec<_>>()
                .join(", ");
            let args = if model.ast.lifecycle.cleanup_methods.contains(&operation.id) {
                args
            } else {
                append_call_options(operation, args, false)
            };
            let call_args = if args.is_empty() {
                String::new()
            } else {
                format!(", {args}")
            };
            let call = format!("__invokeObject{}(this, __objectSession(this), (): ArkValue => __objectHandle(this, __objectSession(this)){call_args})", operation.id.index());
            if model.ast.lifecycle.close_methods.get(&ty.id) == Some(&operation.id) {
                let result = operation_return_type(model, operation);
                let reports = operation.return_type.is_some();
                out.push_str(&format!("    return __closeObject(this, {reports}, (session: BackendSession, handle: ArkValue): {result} => __invokeObject{}(this, session, (): ArkValue => handle));\n  }}\n", operation.id.index()));
            } else if model.ast.lifecycle.owned_methods.contains(&operation.id) {
                let return_type =
                    render_type_name(model, operation.return_type.as_ref().expect("owned return"));
                let cached = model.ast.lifecycle.cached_methods.contains(&operation.id);
                if cached {
                    out.push_str(&format!("    const cached: Object | undefined = __cachedService(this, {});\n    if (cached !== undefined) return cached as {return_type};\n", operation.id.index()));
                }
                let attach = format!(
                    "__ownService(this, result, {}, {cached}) as {return_type}",
                    operation.id.index()
                );
                if operation.async_kind == AsyncKind::Async {
                    out.push_str(&format!("    return {call}.then((result: {return_type}): {return_type} => {attach});\n  }}\n"));
                } else {
                    out.push_str(&format!(
                        "    const result: {return_type} = {call};\n    return {attach};\n  }}\n"
                    ));
                }
            } else {
                out.push_str(&format!("    return {call};\n  }}\n"));
            }
        }
        out.push_str("}\n");
    }
    out
}

fn render_object_declarations(model: &Model<'_>) -> String {
    let mut out = String::new();
    for ty in &model.types {
        if !matches!(ty.kind, AstTypeKind::Object { .. })
            || matches!(
                ty.kind,
                AstTypeKind::Object {
                    kind: ObjectKind::TraitForeignOnly
                }
            )
        {
            continue;
        }
        let name = model.type_name(&ty.source_key);
        out.push_str(&format!(
            "export declare class {name} {{\n  private constructor();\n"
        ));
        for operation in model.operations.iter().copied().filter(|operation| {
            operation.receiver_type == Some(ty.id)
                && !matches!(
                    operation.kind,
                    OperationKind::OutputStreamNext
                        | OperationKind::OutputStreamCancel
                        | OperationKind::InputStreamPull
                        | OperationKind::InputStreamCancel
                )
        }) {
            out.push_str(&format_operation_signature(model, operation, "  "));
        }
        out.push_str("}\n");
    }
    out
}

const ARK_RUNTIME: &str = r#"// AUTOGENERATED strict ArkTS runtime; package-local and self-contained.
class __ArkDetachedMarker {}
const __DETACHED: __ArkDetachedMarker = new __ArkDetachedMarker();
export interface CallControl { readonly create: number; readonly cancel: number; readonly release: number; readonly operations: Array<number>; }
export interface BackendSessionOptions { readonly callControl: CallControl; }
export interface CallSignal {
  readonly aborted: boolean;
  addEventListener(type: "abort", listener: () => void): void;
  removeEventListener(type: "abort", listener: () => void): void;
}
export interface CallOptions { readonly signal?: CallSignal; }
class ArkCallSignal implements CallSignal {
  private cancelled: boolean = false;
  private readonly listeners: Set<() => void> = new Set<() => void>();
  get aborted(): boolean { return this.cancelled; }
  addEventListener(_type: "abort", listener: () => void): void { this.listeners.add(listener); }
  removeEventListener(_type: "abort", listener: () => void): void { this.listeners.delete(listener); }
  abort(): void {
    if (this.cancelled) return;
    this.cancelled = true;
    for (const listener of Array.from(this.listeners)) { try { listener(); } catch (_) {} }
    this.listeners.clear();
  }
}
export class CallController {
  private readonly state: ArkCallSignal = new ArkCallSignal();
  readonly signal: CallSignal = this.state;
  abort(): void { this.state.abort(); }
}
interface ArkPendingCall {
  readonly cancel: () => void;
  promise: Promise<ArkValue> | null;
  cancelled: boolean;
  controlError: Error | null;
}
function __environmentDestroyed(): UniffiError { return new UniffiError("UniffiEnvironmentDestroyed", "execution environment destroyed before cleanup completed"); }
export type ArkPrimitive = string | number | boolean | bigint;
export class ArkRecord {
  private readonly values: Map<string, ArkValue> = new Map<string, ArkValue>();
  set(name: string, value: ArkValue): void { this.values.set(name, value); }
  has(name: string): boolean { return this.values.has(name); }
  get(name: string): ArkValue {
    const value: ArkValue | undefined = this.values.get(name);
    if (value === undefined) throw new UniffiError("UniffiRecordField", "missing record field " + name);
    return value;
  }
}
export type ArkValue = ArkPrimitive | Uint8Array | Date | ArkRecord | Array<ArkValue> | Map<ArkValue, ArkValue> | Set<ArkValue> | null;
interface __ArkStreamHandle { readonly handle?: ArkValue; }
interface __ArkStreamStepCarrier { kind?: ArkValue; value?: ArkValue; error?: ArkValue; }
function __arkStreamStepField(value: ArkValue, name: string): ArkValue {
  if (value instanceof ArkRecord) return value.get(name);
  const raw: __ArkStreamStepCarrier = value as __ArkStreamStepCarrier;
  if (name === "kind") { const field: ArkValue | undefined = raw.kind; if (field === undefined) throw new UniffiError("UniffiRecordField", "missing stream step field " + name); return field; }
  if (name === "value") { const field: ArkValue | undefined = raw.value; if (field === undefined) throw new UniffiError("UniffiRecordField", "missing stream step field " + name); return field; }
  if (name === "error") { const field: ArkValue | undefined = raw.error; if (field === undefined) throw new UniffiError("UniffiRecordField", "missing stream step field " + name); return field; }
  throw new UniffiError("UniffiRecordField", "invalid stream step field " + name);
}
export interface ArkFailure {
  readonly errorName: string;
  readonly message: string;
  readonly variant: string | null;
  readonly data: ArkValue | null;
}
export interface ArkCallbackResult {
  readonly ok: boolean;
  readonly value?: ArkValue;
  readonly error?: ArkValue;
  readonly error_message?: string;
}
export class ArkValueResult { readonly kind: "value" = "value"; readonly value: ArkValue; constructor(value: ArkValue) { this.value = value; } }
export class ArkErrorResult { readonly kind: "error" = "error"; readonly error: ArkFailure; constructor(error: ArkFailure) { this.error = error; } }
export type ArkCallResult = ArkValueResult | ArkErrorResult;
export interface ArkBackend {
  invokeSync(operationId: number, args: Array<ArkValue>): ArkCallResult;
  invokeAsync(operationId: number, args: Array<ArkValue>): Promise<ArkCallResult>;
  releaseObject(handle: ArkValue): void;
  releaseOutputStream(handle: ArkValue): void;
  close?(): Promise<void> | void;
}
export class UniffiError extends Error {
  readonly errorName: string;
  readonly variant: string | null;
  readonly data: ArkErrorData | null;
  constructor(errorName: string = "UniffiUnknownError", message: string = "", variant: string | null = null, data: ArkErrorData | null = null) {
    super(message);
    this.name = "UniffiError";
    this.errorName = errorName;
    this.variant = variant;
    this.data = data;
  }
  static fromFailure(failure: ArkFailure): UniffiError {
    return new __ArkWireError(failure.errorName, failure.message, failure.variant, failure.data);
  }
}
class __ArkWireError extends UniffiError {
  readonly data: ArkValue | null;
  constructor(errorName: string, message: string, variant: string | null, data: ArkValue | null) {
    super(errorName, message, variant, data);
    this.data = data;
  }
}
function __arkInfallibleInputError(_error: ArkValue | UniffiError): never { throw new UniffiError("UniffiInputStreamError", "infallible input stream failed"); }
function __arkAsUniffiError(error: Error): UniffiError | null {
  const candidate: UniffiError = error as UniffiError;
  return candidate.errorName === undefined ? null : candidate;
}
export class ArkItemStep<T> { readonly kind: "item" = "item"; readonly value: T; constructor(value: T) { this.value = value; } }
export class ArkDoneStep { readonly kind: "done" = "done"; }
export class ArkErrorStep { readonly kind: "error" = "error"; readonly error: UniffiError; constructor(error: UniffiError) { this.error = error; } }
export type ArkStreamStep<T> = ArkItemStep<T> | ArkDoneStep | ArkErrorStep;
export class ArkHostErrorStep { readonly kind: "error" = "error"; readonly error: ArkValue; constructor(error: ArkValue) { this.error = error; } }
export type ArkHostStreamStep = ArkItemStep<ArkValue> | ArkDoneStep | ArkHostErrorStep;
export interface UniFfiStream<T> {
  next(): Promise<ArkStreamStep<T>>;
  cancel(): Promise<void>;
  release?(): Promise<void>;
}
export interface UniFfiInputStream<T> {
  next(): Promise<ArkStreamStep<T>>;
  cancel(): Promise<void>;
  release(): Promise<void>;
}
export interface ArkCallbackAdapter {
  invokeSync(methodId: number, args: Array<ArkValue>): ArkValue;
  invokeAsync(methodId: number, invocationId: number, args: Array<ArkValue>): Promise<ArkValue>;
}
export interface ArkCallbackContract {
  readonly retention: "scoped" | "retained";
  readonly threading: "callingThread" | "mayCrossThread";
  readonly reentrancy: "forbidden" | "allowed";
}
interface ArkCallbackEntry {
  readonly callback: ArkCallbackAdapter;
  readonly contract: ArkCallbackContract;
  frameRefs: number;
  leases: number;
  hostLeases: number;
  activeSync: boolean;
  readonly activeAsync: Set<number>;
}
export class CallbackRegistry {
  private readonly session: BackendSession | null;
  private readonly entries: Map<number, Map<number, ArkCallbackEntry>> = new Map<number, Map<number, ArkCallbackEntry>>();
  private readonly nextIds: Map<number, number> = new Map<number, number>();
  constructor(session: BackendSession | null = null) { this.session = session; }
  private bucket(callbackType: number, create: boolean): Map<number, ArkCallbackEntry> | null {
    const current: Map<number, ArkCallbackEntry> | undefined = this.entries.get(callbackType);
    if (current !== undefined) return current;
    if (!create) return null;
    const created: Map<number, ArkCallbackEntry> = new Map<number, ArkCallbackEntry>();
    this.entries.set(callbackType, created);
    return created;
  }
  register(callbackType: number, callback: ArkCallbackAdapter, contract: ArkCallbackContract): number {
    const bucket: Map<number, ArkCallbackEntry> = this.bucket(callbackType, true) as Map<number, ArkCallbackEntry>;
    const current: number | undefined = this.nextIds.get(callbackType);
    const id: number = current === undefined ? 1 : current;
    this.nextIds.set(callbackType, id + 1);
    const entry: ArkCallbackEntry = {
      callback,
      contract,
      frameRefs: 0,
      leases: 0,
      hostLeases: 0,
      activeSync: false,
      activeAsync: new Set<number>(),
    };
    bucket.set(id, entry);
    return id;
  }
  private entry(callbackType: number, callbackId: number): ArkCallbackEntry {
    const bucket: Map<number, ArkCallbackEntry> | null = this.bucket(callbackType, false);
    const value: ArkCallbackEntry | undefined = bucket === null ? undefined : bucket.get(callbackId);
    if (value === undefined) throw new UniffiError("UniffiCallbackMissing", "callback is not registered");
    return value;
  }
  private cleanup(callbackType: number, callbackId: number, entry: ArkCallbackEntry): void {
    if (entry.frameRefs !== 0 || entry.leases !== 0 || entry.hostLeases !== 0 || entry.activeSync || entry.activeAsync.size !== 0) return;
    const bucket: Map<number, ArkCallbackEntry> | null = this.bucket(callbackType, false);
    if (bucket === null) return;
    bucket.delete(callbackId);
    if (bucket.size === 0) this.entries.delete(callbackType);
  }
  retain(callbackType: number, callbackId: number): ArkCallbackLease {
    const entry: ArkCallbackEntry = this.entry(callbackType, callbackId);
    entry.leases += 1;
    let released: boolean = false;
    return new ArkCallbackLease((): void => {
      if (released) return;
      released = true;
      entry.leases -= 1;
      this.cleanup(callbackType, callbackId, entry);
    });
  }
  release(callbackType: number, callbackId: number): void {
    const bucket: Map<number, ArkCallbackEntry> | null = this.bucket(callbackType, false);
    const entry: ArkCallbackEntry | undefined = bucket === null ? undefined : bucket.get(callbackId);
    if (entry === undefined) return;
    if (entry.leases > 0) entry.leases -= 1;
    this.cleanup(callbackType, callbackId, entry);
  }
  hostRetain(callbackType: number, callbackId: number): void { this.entry(callbackType, callbackId).hostLeases += 1; }
  hostRelease(callbackType: number, callbackId: number): void {
    const bucket: Map<number, ArkCallbackEntry> | null = this.bucket(callbackType, false);
    const entry: ArkCallbackEntry | undefined = bucket === null ? undefined : bucket.get(callbackId);
    if (entry === undefined) return;
    if (entry.hostLeases > 0) entry.hostLeases -= 1;
    this.cleanup(callbackType, callbackId, entry);
  }
  frameRetain(callbackType: number, callbackId: number): void { this.entry(callbackType, callbackId).frameRefs += 1; }
  frameRelease(callbackType: number, callbackId: number): void {
    const bucket: Map<number, ArkCallbackEntry> | null = this.bucket(callbackType, false);
    const entry: ArkCallbackEntry | undefined = bucket === null ? undefined : bucket.get(callbackId);
    if (entry === undefined) return;
    if (entry.frameRefs > 0) entry.frameRefs -= 1;
    this.cleanup(callbackType, callbackId, entry);
  }
  invokeSync(callbackType: number, callbackId: number, methodId: number, args: Array<ArkValue>): ArkValue {
    this.session?.assertCallbackOpen();
    const entry: ArkCallbackEntry = this.entry(callbackType, callbackId);
    if (entry.contract.reentrancy === "forbidden" && (entry.activeSync || entry.activeAsync.size > 0)) {
      throw new UniffiError("UniffiCallbackReentrancy", "forbidden callback reentrancy");
    }
    entry.activeSync = true;
    try { return entry.callback.invokeSync(methodId, args); }
    finally { entry.activeSync = false; this.cleanup(callbackType, callbackId, entry); }
  }
  async invokeAsync(callbackType: number, callbackId: number, methodId: number, invocationId: number, args: Array<ArkValue>): Promise<ArkValue> {
    this.session?.assertCallbackOpen();
    const entry: ArkCallbackEntry = this.entry(callbackType, callbackId);
    if (entry.activeAsync.has(invocationId)) throw new UniffiError("UniffiCallbackInvocation", "duplicate callback invocation");
    if (entry.contract.reentrancy === "forbidden" && (entry.activeSync || entry.activeAsync.size > 0)) {
      throw new UniffiError("UniffiCallbackReentrancy", "forbidden callback reentrancy");
    }
    entry.activeAsync.add(invocationId);
    const generation: number | undefined = this.session?.generation;
    try {
      const result: ArkValue | Promise<ArkValue> = entry.callback.invokeAsync(methodId, invocationId, args);
      const guarded: ArkValue | __ArkDetachedMarker = this.session === null
        ? await result
        : await this.session.guardPromise(result, generation as number);
      if (guarded === __DETACHED) throw new UniffiError("UniffiSessionClosed", "backend session is closed");
      return guarded as ArkValue;
    }
      finally { entry.activeAsync.delete(invocationId); this.cleanup(callbackType, callbackId, entry); }
  }
  detach(): void { this.entries.clear(); }
}
export class ArkCallbackLease {
  private readonly releaseFunction: () => void;
  constructor(releaseFunction: () => void) { this.releaseFunction = releaseFunction; }
  release(): void { this.releaseFunction(); }
}
export class Host {
  private callbackRegistry: CallbackRegistry | null = null;
  private inputRegistry: ArkInputRegistry | null = null;
  private boundSession: BackendSession | null = null;
  attachRegistry(registry: CallbackRegistry, session: BackendSession): void {
    if (this.boundSession !== null && this.boundSession !== session) throw new UniffiError("UniffiHostSession", "host is already bound to another session");
    if (this.callbackRegistry !== null && this.callbackRegistry !== registry) throw new UniffiError("UniffiHostSession", "callback registry is already attached");
    this.boundSession = session;
    this.callbackRegistry = registry;
  }
  attachInputRegistry(registry: ArkInputRegistry, session: BackendSession): void {
    if (this.boundSession !== null && this.boundSession !== session) throw new UniffiError("UniffiHostSession", "host is already bound to another session");
    if (this.inputRegistry !== null && this.inputRegistry !== registry) throw new UniffiError("UniffiHostSession", "input registry is already attached");
    this.boundSession = session;
    this.inputRegistry = registry;
  }
  retainCallback(callbackType: number, callbackId: number): void { this.boundSession?.assertCallbackOpen(); if (this.callbackRegistry === null) throw new UniffiError("UniffiCallbackMissing", "callback registry is not attached"); this.callbackRegistry.hostRetain(callbackType, callbackId); }
  releaseCallback(callbackType: number, callbackId: number): void { if (this.boundSession?.isDetached()) return; this.callbackRegistry?.hostRelease(callbackType, callbackId); }
  invokeCallbackSync(callbackType: number, callbackId: number, methodId: number, args: Array<ArkValue> = []): ArkValue {
    this.boundSession?.assertCallbackOpen();
    if (this.callbackRegistry === null) throw new UniffiError("UniffiCallbackMissing", "callback registry is not attached");
    return this.callbackRegistry.invokeSync(callbackType, callbackId, methodId, args);
  }
  invokeCallbackAsync(callbackType: number, callbackId: number, methodId: number, invocationId: number, args: Array<ArkValue> = []): Promise<ArkValue> {
    try { this.boundSession?.assertCallbackOpen(); } catch (error) { return Promise.reject(error); }
    if (this.callbackRegistry === null) return Promise.reject(new UniffiError("UniffiCallbackMissing", "callback registry is not attached"));
    const result: Promise<ArkValue> = this.callbackRegistry.invokeAsync(callbackType, callbackId, methodId, invocationId, args);
    return this.boundSession === null ? result : this.boundSession.trackCallResult(result);
  }
  invokeCallbackSyncResult(callbackType: number, callbackId: number, methodId: number, args: Array<ArkValue> = []): ArkCallbackResult {
    try { return { ok: true, value: this.invokeCallbackSync(callbackType, callbackId, methodId, args) }; }
    catch (error) {
      const failure: ArkFailure = __arkCallbackFailure(error);
      const carrier: ArkValue | null = __arkCallbackErrorCarrier(failure);
      return carrier === null ? { ok: false, error_message: failure.message } : { ok: false, error: carrier, error_message: failure.message };
    }
  }
  async invokeCallbackAsyncResult(callbackType: number, callbackId: number, methodId: number, invocationId: number, args: Array<ArkValue> = []): Promise<ArkCallbackResult> {
    try { return { ok: true, value: await this.invokeCallbackAsync(callbackType, callbackId, methodId, invocationId, args) }; }
    catch (error) {
      const failure: ArkFailure = __arkCallbackFailure(error);
      const carrier: ArkValue | null = __arkCallbackErrorCarrier(failure);
      return carrier === null ? { ok: false, error_message: failure.message } : { ok: false, error: carrier, error_message: failure.message };
    }
  }
  pullInputStream(handle: ArkValue): Promise<ArkHostStreamStep> {
    if (this.inputRegistry === null) return Promise.reject(new UniffiError("UniffiInputStreamMissing", "input stream registry is not attached"));
    return this.inputRegistry.pull(handle);
  }
  cancelInputStream(handle: ArkValue): Promise<void> {
    if (this.inputRegistry === null) return Promise.resolve();
    return this.inputRegistry.cancel(handle);
  }
  releaseInputStream(handle: ArkValue): Promise<void> { return this.inputRegistry === null ? Promise.resolve() : this.inputRegistry.release(handle); }
}
function __arkCallbackFailure(error: Error): ArkFailure {
  if (error instanceof __ArkWireError) return { errorName: error.errorName, message: error.message, variant: error.variant, data: error.data };
  const candidate: UniffiError | null = __arkAsUniffiError(error);
  if (candidate !== null) return { errorName: candidate.errorName, message: candidate.message, variant: null, data: null };
  return { errorName: error.name, message: error.message, variant: null, data: null };
}
function __arkCallbackErrorCarrier(failure: ArkFailure): ArkValue | null {
  if (failure.variant === null) return null;
  if (failure.data === null) return failure.variant;
  return failure.data;
}
interface ArkInputSlot { readonly pull: () => Promise<ArkHostStreamStep>; readonly close: () => Promise<void>; readonly detach: () => void; }
class ArkInputRegistry {
  private nextHandle: number = 1;
  private readonly slots: Map<number, ArkInputSlot> = new Map<number, ArkInputSlot>();
  register<T>(source: UniFfiStream<T>, lower: (value: T) => ArkValue, lowerError: (error: UniffiError) => ArkValue): number {
    const handle: number = this.nextHandle++;
    let pending: Promise<ArkStreamStep<T>> | null = null;
    let closed: boolean = false;
    let detached: boolean = false;
    let closePromise: Promise<void> | null = null;
    const close: () => Promise<void> = (): Promise<void> => {
      if (closePromise !== null) return closePromise;
      closed = true;
      closePromise = Promise.resolve().then(async (): Promise<void> => {
        if (detached) throw __environmentDestroyed();
        const errors: Array<Error> = [];
        // cancel is the producer's awaitable cleanup contract. The transport
        // next is joined separately, never the wrapper waiting for this close.
        await Promise.all([Promise.resolve().then((): Promise<void> => source.cancel()).catch((error: Error): void => { errors.push(error); }), pending?.then((): void => undefined, (): void => undefined)]);
        try { await source.release?.(); } catch (error) { errors.push(error); }
        this.slots.delete(handle);
        if (errors.length > 0) throw errors[0];
      });
      closePromise.catch((): void => undefined);
      return closePromise;
    };
    const slot: ArkInputSlot = {
      pull: async (): Promise<ArkHostStreamStep> => {
        if (closed) { await closePromise; return new ArkDoneStep(); }
        if (pending !== null) throw new UniffiError("UniffiInputStreamConcurrentNext", "concurrent input stream pull");
        pending = Promise.resolve().then((): Promise<ArkStreamStep<T>> => source.next());
        try {
          const step: ArkStreamStep<T> = await pending;
          if (detached) throw __environmentDestroyed();
          if (closed) { await closePromise; return new ArkDoneStep(); }
          if (step.kind === "item") return new ArkItemStep<ArkValue>(lower(step.value));
          await close();
          return step.kind === "done" ? new ArkDoneStep() : new ArkHostErrorStep(lowerError(step.error));
        } catch (error) {
          await close();
          // The generated lowerer validates the declared error class and
          // payload; unrelated framework errors still reject the host pull.
          const declared: UniffiError | null = __arkAsUniffiError(error);
          if (declared !== null) return new ArkHostErrorStep(lowerError(declared));
          throw error as Error;
        } finally { pending = null; }
      },
      close,
      detach: (): void => { detached = true; closed = true; },
    };
    this.slots.set(handle, slot);
    return handle;
  }
  pull(handle: ArkValue): Promise<ArkHostStreamStep> {
    const slot: ArkInputSlot | undefined = this.slots.get(handle as number);
    return slot === undefined ? Promise.resolve(new ArkDoneStep()) : slot.pull();
  }
  cancel(handle: ArkValue): Promise<void> {
    const slot: ArkInputSlot | undefined = this.slots.get(handle as number);
    return slot === undefined ? Promise.resolve() : slot.close();
  }
  release(handle: ArkValue): Promise<void> { return this.cancel(handle); }
  close(): Promise<void> {
    const errors: Array<Error> = [];
    const pending: Array<Promise<void>> = Array.from(this.slots.values()).map((slot: ArkInputSlot): Promise<void> => slot.close().catch((error: Error): void => { errors.push(error); }));
    return Promise.all(pending).then((): void => { if (errors.length > 0) throw errors[0]; });
  }
  detach(): void { for (const slot of this.slots.values()) slot.detach(); this.slots.clear(); }
}
class ArkInputView<T> implements UniFfiInputStream<T> {
  private readonly session: BackendSession;
  private readonly handle: ArkValue;
  private readonly lift: (value: ArkValue) => T;
  private readonly liftError: (value: ArkValue) => UniffiError;
  private closePromise: Promise<void> | null = null;
  constructor(session: BackendSession, handle: ArkValue, lift: (value: ArkValue) => T, liftError: (value: ArkValue) => UniffiError) { this.session = session; this.handle = handle; this.lift = lift; this.liftError = liftError; }
  async next(): Promise<ArkStreamStep<T>> {
    if (this.closePromise !== null) { await this.closePromise; return new ArkDoneStep(); }
    const step: ArkHostStreamStep = await this.session.pullInputStream(this.handle);
    if (step.kind === "item") return new ArkItemStep<T>(this.lift(step.value));
    await this.release();
    return step.kind === "done" ? new ArkDoneStep() : new ArkErrorStep(this.liftError(step.error));
  }
  cancel(): Promise<void> { return this.release(); }
  release(): Promise<void> {
    if (this.closePromise === null) this.closePromise = this.session.cancelInputStream(this.handle).finally((): Promise<void> => this.session.releaseInputStream(this.handle));
    return this.closePromise;
  }
}
export interface ArkOutputSpec<T> {
  readonly handle?: ArkValue;
  readonly start: () => Promise<ArkValue> | ArkValue;
  readonly next: (handle: ArkValue) => Promise<ArkCallResult>;
  readonly cancel: (handle: ArkValue) => Promise<void>;
  readonly lift: (value: ArkValue) => T;
  readonly error: (value: ArkValue) => UniffiError;
  readonly release: (handle: ArkValue) => Promise<void> | void;
  readonly onClose?: () => Promise<void> | void;
}
// Owners and sessions manage heterogeneous streams without reading their items.
// Keep the lifted item type on the stream returned to the business caller.
interface ArkStreamLifecycle {
  cancel(): Promise<void>;
  closeFromOwner(): Promise<void>;
  detach(): void;
}
class ArkOutputStream<T> implements UniFfiStream<T>, ArkStreamLifecycle {
  private readonly session: BackendSession;
  private readonly spec: ArkOutputSpec<T>;
  private phase: "idle" | "starting" | "active" | "done" | "cancelled" | "closed" = "idle";
  private handle: ArkValue | null = null;
  private pending: boolean = false;
  private detached: boolean = false;
  private startPromise: Promise<ArkValue> | null = null;
  private nextPromise: Promise<ArkCallResult> | null = null;
  private closePromise: Promise<void> | null = null;
  private releasePromise: Promise<void> | null = null;
  constructor(session: BackendSession, spec: ArkOutputSpec<T>) { this.session = session; this.spec = spec; if (spec.handle !== undefined) this.handle = spec.handle; }
  private cancelled(): boolean { return this.phase === "cancelled"; }
  private closed(): boolean { return this.phase === "closed"; }
  private finish(): Promise<void> {
    if (this.releasePromise !== null) return this.releasePromise;
    this.releasePromise = Promise.resolve().then(async (): Promise<void> => {
      if (this.detached) throw __environmentDestroyed();
      try {
        if (this.handle !== null) {
          try { await this.session.confirmOutputStreamClose(this.handle); }
          finally { await this.spec.release(this.handle); }
        }
      } finally {
        this.session.untrackOutputStream(this);
        await this.spec.onClose?.();
      }
    });
    this.releasePromise.catch((): void => undefined);
    return this.releasePromise;
  }
  private ensureStarted(): Promise<ArkValue> {
    if (this.startPromise !== null) return this.startPromise;
    this.phase = "starting";
    // Enter the factory before session teardown. A reentrant close joins
    // this promise in its queued cleanup, after assignment has completed.
    this.startPromise = new Promise<ArkValue>((resolve, reject): void => {
      try { resolve(this.spec.start()); } catch (error) { reject(error as Error); }
    }).then((handle: ArkValue): ArkValue => {
      if (this.detached) throw __environmentDestroyed();
      this.handle = handle;
      if (this.phase === "starting") this.phase = "active";
      return handle;
    });
    this.startPromise.catch((): void => undefined);
    return this.startPromise;
  }
  next(): Promise<ArkStreamStep<T>> {
    if (this.pending) return Promise.reject(new UniffiError("UniffiStreamConcurrentNext", "concurrent output stream pull"));
    return this.session.trackCallResult(this.nextInner());
  }
  private async nextInner(): Promise<ArkStreamStep<T>> {
    if (this.detached) throw __environmentDestroyed();
    if (this.phase === "done" || this.phase === "cancelled" || this.phase === "closed") { if (this.closePromise !== null) await this.closePromise; return new ArkDoneStep(); }
    this.pending = true;
    try {
      await this.ensureStarted();
      if (this.phase !== "active") { await this.closePromise; return this.closed() ? new ArkDoneStep() : new ArkErrorStep(new UniffiError("UniffiCancelled", "stream cancelled")); }
      const handle: ArkValue = this.handle as ArkValue;
      this.nextPromise = Promise.resolve().then((): Promise<ArkCallResult> => this.spec.next(handle));
      let raw: ArkCallResult | __ArkDetachedMarker;
      try { raw = await this.session.guardPromise(this.nextPromise); }
      catch (error) {
        // Owner close interrupts the raw native pull. Factory, business-step
        // and cleanup failures are outside this cancellation boundary.
        const reason: UniffiError | null = __arkAsUniffiError(error);
        if (!this.closed() || reason === null || reason.errorName !== "UniffiCancelled") throw error as Error;
        await this.closePromise;
        return new ArkDoneStep();
      }
      if (raw === __DETACHED || this.detached) throw __environmentDestroyed();
      if (this.phase !== "active") await this.closePromise;
      if (this.cancelled()) return new ArkErrorStep(new UniffiError("UniffiCancelled", "stream cancelled"));
      const value: ArkValue = __decodeResult(raw as ArkCallResult);
      const kind: ArkValue = __arkStreamStepField(value, "kind");
      if (kind !== "item" && kind !== "done" && kind !== "error") throw new UniffiError("UniffiStreamProtocol", "invalid stream step tag");
      if (this.phase === "active") {
        if (kind === "item") return new ArkItemStep<T>(this.spec.lift(__arkStreamStepField(value, "value")));
        this.phase = "done";
        await this.finish();
      }
      return kind === "error" ? new ArkErrorStep(this.spec.error(__arkStreamStepField(value, "error"))) : new ArkDoneStep();
    } catch (error) {
      if (this.detached) throw __environmentDestroyed();
      if (this.cancelled()) { await this.closePromise; return new ArkErrorStep(new UniffiError("UniffiCancelled", "stream cancelled")); }
      if (this.closed()) await this.closePromise;
      else if (this.phase !== "done") await this.cancel();
      const reason: UniffiError | null = __arkAsUniffiError(error);
      return new ArkErrorStep(reason === null ? new UniffiError("UniffiStreamError", error.message) : reason);
    } finally { this.pending = false; this.nextPromise = null; }
  }
  cancel(): Promise<void> { return this.close("cancelled"); }
  // Internal concrete stream method; UniFfiStream keeps its public cancel API.
  closeFromOwner(): Promise<void> { return this.close("closed"); }
  private close(terminalPhase: "cancelled" | "closed"): Promise<void> {
    if (this.closePromise !== null) return this.closePromise;
    if (this.phase === "done") return this.finish();
    this.phase = terminalPhase;
    this.closePromise = Promise.resolve().then(async (): Promise<void> => {
      const errors: Array<Error> = [];
      if (this.startPromise !== null) {
        try { await this.startPromise; }
        catch (error) { const reason: UniffiError | null = __arkAsUniffiError(error); if (reason === null || reason.errorName !== "UniffiCancelled") errors.push(error); }
      }
      const stopping: Promise<void> = this.handle === null ? Promise.resolve() : this.spec.cancel(this.handle);
      // Await the transport next, never nextInner, which waits for this close.
      await Promise.all([stopping.catch((error: Error): void => { errors.push(error); }), this.nextPromise?.then((): void => undefined, (): void => undefined)]);
      await this.finish();
      if (errors.length > 0) throw errors[0];
    });
    this.closePromise.catch((): void => undefined);
    return this.closePromise;
  }
  detach(): void { this.detached = true; this.phase = "cancelled"; this.session.untrackOutputStream(this); }
}
// Session/owner records never contain wrappers. Only in-flight frames and
// wrapper-keyed caches hold them strongly; ordinary references can be collected.
class ArkObjectState {
  readonly session: BackendSession;
  readonly ownerTypeId: number;
  handle: ArkValue;
  readonly resource: boolean;
  disposed: boolean = false;
  active: number = 0;
  releaseRequested: boolean = false;
  closing: boolean = false;
  closePromise: Promise<Object | null | void> | null = null;
  owner: ArkObjectState | null = null;
  readonly children: Set<ArkObjectState> = new Set<ArkObjectState>();
  readonly streams: Set<ArkStreamLifecycle> = new Set<ArkStreamLifecycle>();
  readonly idle: Set<() => void> = new Set<() => void>();
  constructor(session: BackendSession, handle: ArkValue, ownerTypeId: number, resource: boolean) {
    this.session = session; this.handle = handle; this.ownerTypeId = ownerTypeId; this.resource = resource;
  }
}
const __objectStates: WeakMap<Object, ArkObjectState> = new WeakMap<Object, ArkObjectState>();
const __objectOwners: WeakMap<Object, Object> = new WeakMap<Object, Object>();
const __objectServices: WeakMap<Object, Map<number, Object>> = new WeakMap<Object, Map<number, Object>>();
const __objectFinalizer: FinalizationRegistry<ArkObjectState> = new FinalizationRegistry<ArkObjectState>((state: ArkObjectState): void => __releaseObjectState(state));
class ArkObjectToken {
  readonly session: BackendSession;
  readonly ownerTypeId: number;
  constructor(session: BackendSession, ownerTypeId: number) { this.session = session; this.ownerTypeId = ownerTypeId; }
}
export interface ArkObjectFactory { readonly ownerTypeId: number; readonly create: (session: BackendSession, handle: ArkValue) => Object; }
function __registerObject(value: Object, session: BackendSession, handle: ArkValue, ownerTypeId: number, resource: boolean): void {
  const state: ArkObjectState = new ArkObjectState(session, handle, ownerTypeId, resource);
  __objectStates.set(value, state);
  session.trackObject(state);
  // Finalization releases references only. Resources require awaited close.
  if (!resource) __objectFinalizer.register(value, state, state);
}
function __objectState(value: Object): ArkObjectState {
  const state: ArkObjectState | undefined = __objectStates.get(value);
  if (state === undefined) throw new UniffiError("UniffiUseAfterDispose", "object wrapper was disposed");
  return state;
}
function __assertObjectOpen(state: ArkObjectState): void {
  let owner: ArkObjectState | null = state;
  while (owner !== null) {
    if (owner.closing) throw new UniffiError("UniffiObjectClosed", "object owner is closing or closed");
    owner = owner.owner;
  }
  if (state.disposed || state.releaseRequested) throw new UniffiError("UniffiUseAfterDispose", "object wrapper was disposed");
  owner = state.owner;
  while (owner !== null) {
    if (owner.disposed || owner.releaseRequested) throw new UniffiError("UniffiObjectClosed", "object owner is closing or closed");
    owner = owner.owner;
  }
}
function __objectSession(value: Object): BackendSession {
  const state: ArkObjectState = __objectState(value); __assertObjectOpen(state); return state.session;
}
function __assertObjectSession(value: Object, expected: BackendSession): void {
  const state: ArkObjectState = __objectState(value);
  if (state.disposed) throw new UniffiError("UniffiUseAfterDispose", "object wrapper was disposed");
  if (expected !== state.session) throw new UniffiError("UniffiObjectSession", "object belongs to another backend session");
}
function __releaseObjectState(state: ArkObjectState): void {
  if (state.disposed) return;
  state.releaseRequested = true;
  if (state.active > 0) return;
  state.disposed = true;
  __objectFinalizer.unregister(state);
  for (const child of Array.from(state.children)) __releaseObjectState(child);
  state.children.clear();
  state.owner?.children.delete(state);
  state.session.untrackObject(state);
  const handle: ArkValue = state.handle; state.handle = null;
  state.session.releaseObject(handle);
}
function __cachedService(value: Object, id: number): Object | undefined {
  __assertObjectOpen(__objectState(value));
  const cached: Object | undefined = __objectServices.get(value)?.get(id);
  if (cached === undefined) return undefined;
  const state: ArkObjectState = __objectState(cached);
  return state.disposed || state.releaseRequested ? undefined : cached;
}
function __ownService(value: Object, service: Object, id: number, cached: boolean): Object {
  const state: ArkObjectState = __objectState(value);
  const child: ArkObjectState = __objectState(service);
  try { __assertObjectOpen(state); } catch (error) { __releaseObjectState(child); throw error as Error; }
  child.owner = state; state.children.add(child); __objectOwners.set(service, value);
  if (cached) {
    let cache: Map<number, Object> | undefined = __objectServices.get(value);
    if (cache === undefined) { cache = new Map<number, Object>(); __objectServices.set(value, cache); }
    cache.set(id, service);
  }
  return service;
}
async function __awaitObjectIdle(state: ArkObjectState): Promise<void> {
  await Promise.all(Array.from(state.children).map((child: ArkObjectState): Promise<void> => __awaitObjectIdle(child)));
  if (state.active > 0) await new Promise<void>((resolve: () => void): void => { state.idle.add(resolve); });
}
function __inheritObjectClose(state: ArkObjectState, completion: Promise<void>): void {
  for (const child of Array.from(state.children)) {
    if (child.resource && child.closePromise === null) { child.closing = true; child.closePromise = completion; }
    __inheritObjectClose(child, completion);
  }
}
function __closeObject<T extends Object | null | void>(value: Object, reports: boolean, cleanup: (session: BackendSession, handle: ArkValue) => Promise<T>): Promise<T> {
  const state: ArkObjectState = __objectState(value);
  // Each class has a single configured close signature. Owned children
  // joining a parent close are validated to return void.
  if (state.closePromise !== null) return state.closePromise as Promise<T>;
  __assertObjectOpen(state);
  state.closing = true;
  state.active += 1;
  const closing = Promise.resolve().then(async (): Promise<T> => {
    try {
      const errors: Array<Error> = [];
      const result = cleanup(state.session, state.handle);
      const pending: Array<Promise<void>> = [result.then((): void => undefined), __closeObjectStreams(state)];
      await Promise.all(pending.map((promise: Promise<void>): Promise<void> => promise.catch((error: Error): void => { errors.push(error); })));
      if (errors.length > 0) throw errors[0];
      return await result;
    }
    finally { __releaseObjectCall(state); await __awaitObjectIdle(state); __releaseObjectState(state); __objectServices.delete(value); }
  });
  state.closePromise = closing;
  const completion: Promise<void> = reports ? closing.then((): void => undefined) : closing as Promise<void>;
  __inheritObjectClose(state, completion);
  completion.catch((): void => undefined);
  return closing;
}
function __trackOwnedStream(value: Object, stream: ArkStreamLifecycle): void { __objectState(value).streams.add(stream); }
function __untrackOwnedStream(value: Object, stream: ArkStreamLifecycle): void { __objectState(value).streams.delete(stream); }
async function __closeObjectStreams(state: ArkObjectState): Promise<void> {
  const errors: Array<Error> = [];
  const pending: Array<Promise<void>> = Array.from(state.streams).map((stream: ArkStreamLifecycle): Promise<void> => stream.closeFromOwner());
  for (const child of Array.from(state.children)) pending.push(__closeObjectStreams(child));
  await Promise.all(pending.map((promise: Promise<void>): Promise<void> => promise.catch((error: Error): void => { errors.push(error); })));
  if (errors.length > 0) throw errors[0];
}
function __releaseObjectCall(state: ArkObjectState): void {
  state.active -= 1;
  if (state.active === 0) {
    for (const resolve of Array.from(state.idle)) resolve(); state.idle.clear();
    if (state.releaseRequested) __releaseObjectState(state);
  }
}
export function releaseReference(value: Object): void {
  const state: ArkObjectState = __objectState(value);
  if (state.resource) throw new UniffiError("UniffiResourceCloseRequired", "await resource close");
  __releaseObjectState(state);
}
function __objectHandle(value: Object, session: BackendSession, ownerTypeId?: number): ArkValue {
  const state: ArkObjectState = __objectState(value); __assertObjectOpen(state); __assertObjectSession(value, session);
  if (ownerTypeId !== undefined && state.ownerTypeId !== ownerTypeId) throw new UniffiError("UniffiObjectOwner", "object wrapper belongs to another owner type");
  session.retainObjectInFrame(value);
  return state.handle;
}
function __decodeResult(raw: ArkCallResult): ArkValue {
  if (raw.kind === "error") throw UniffiError.fromFailure(raw.error);
  return raw.value;
}
function __singleArgument(value: ArkValue): Array<ArkValue> { const result: Array<ArkValue> = new Array<ArkValue>(); result.push(value); return result; }
function __arkLowerBool(value: boolean): ArkValue { if (value !== true && value !== false) throw new UniffiError("UniffiBooleanType", "boolean required"); return value; }
function __arkLiftBool(value: ArkValue): boolean { return __arkLowerBool(value as boolean) as boolean; }
function __arkLowerString(value: string): ArkValue { return value; }
function __arkLiftString(value: ArkValue): string { return __arkLowerString(value as string) as string; }
function __arkLowerBytes(value: Uint8Array): ArkValue { return value; }
function __arkLiftBytes(value: ArkValue): Uint8Array { return __arkLowerBytes(value as Uint8Array) as Uint8Array; }
function __arkLowerI64(value: bigint): ArkValue { return value; }
function __arkLiftI64(value: ArkValue): bigint { return __arkLowerI64(value as bigint) as bigint; }
function __arkLowerU64(value: bigint): ArkValue { if (value < 0n || value > (1n << 64n) - 1n) throw new UniffiError("UniffiNumericError", "U64 is out of range"); return value; }
function __arkLiftU64(value: ArkValue): bigint { return __arkLowerU64(value as bigint) as bigint; }
function __arkNumber(value: number, low: number, high: number, integer: boolean, name: string): ArkValue { if (integer && !Number.isInteger(value)) throw new UniffiError("UniffiNumericError", name + " requires an integer"); if (value < low || value > high || !Number.isFinite(value)) throw new UniffiError("UniffiNumericError", name + " is out of range"); return value; }
function __arkLowerI8(value: number): ArkValue { return __arkNumber(value, -128, 127, true, "I8"); }
function __arkLiftI8(value: ArkValue): number { return __arkNumber(value as number, -128, 127, true, "I8") as number; }
function __arkLowerU8(value: number): ArkValue { return __arkNumber(value, 0, 255, true, "U8"); }
function __arkLiftU8(value: ArkValue): number { return __arkNumber(value as number, 0, 255, true, "U8") as number; }
function __arkLowerI16(value: number): ArkValue { return __arkNumber(value, -32768, 32767, true, "I16"); }
function __arkLiftI16(value: ArkValue): number { return __arkNumber(value as number, -32768, 32767, true, "I16") as number; }
function __arkLowerU16(value: number): ArkValue { return __arkNumber(value, 0, 65535, true, "U16"); }
function __arkLiftU16(value: ArkValue): number { return __arkNumber(value as number, 0, 65535, true, "U16") as number; }
function __arkLowerI32(value: number): ArkValue { return __arkNumber(value, -2147483648, 2147483647, true, "I32"); }
function __arkLiftI32(value: ArkValue): number { return __arkNumber(value as number, -2147483648, 2147483647, true, "I32") as number; }
function __arkLowerU32(value: number): ArkValue { return __arkNumber(value, 0, 4294967295, true, "U32"); }
function __arkLiftU32(value: ArkValue): number { return __arkNumber(value as number, 0, 4294967295, true, "U32") as number; }
function __arkLowerF32(value: number): ArkValue { return __arkNumber(value, -3.4028235e38, 3.4028235e38, false, "F32"); }
function __arkLiftF32(value: ArkValue): number { return __arkNumber(value as number, -3.4028235e38, 3.4028235e38, false, "F32") as number; }
function __arkLowerF64(value: number): ArkValue { if (!Number.isFinite(value)) throw new UniffiError("UniffiNumericError", "F64 requires a finite number"); return value; }
function __arkLiftF64(value: ArkValue): number { return __arkLowerF64(value as number) as number; }
function __arkLowerTimestamp(value: Date): ArkValue { if (!(value instanceof Date) || Number.isNaN(value.getTime())) throw new UniffiError("UniffiTimestampType", "timestamp requires a valid Date"); return value; }
function __arkLiftTimestamp(value: ArkValue): Date { return __arkLowerTimestamp(value as Date) as Date; }
function __arkLowerDuration(value: number): ArkValue { if (!Number.isFinite(value) || value < 0) throw new UniffiError("UniffiDurationType", "duration requires a finite non-negative number"); return value; }
function __arkLiftDuration(value: ArkValue): number { return __arkLowerDuration(value as number) as number; }
function __arkLiftVoid(_value: ArkValue): void { return; }
function __arkLiftStreamError(value: ArkValue): UniffiError { return value instanceof UniffiError ? value : new UniffiError("UniffiStreamError", "stream item failed", null, value); }
export class ArkCallbackRegistration {
  readonly callbackType: number;
  readonly callbackId: number;
  constructor(callbackType: number, callbackId: number) { this.callbackType = callbackType; this.callbackId = callbackId; }
}
export class ArkCallbackFrame {
  readonly objects: Set<Object> = new Set<Object>();
  readonly registrations: Array<ArkCallbackRegistration> = new Array<ArkCallbackRegistration>();
  readonly inputStreams: Array<number> = new Array<number>();
  ended: boolean = false;
  cleanup: Promise<void> | undefined = undefined;
}
export class BackendSession {
  readonly backend: ArkBackend;
  readonly host: Host;
  readonly callbacks: CallbackRegistry;
  private readonly inputRegistry: ArkInputRegistry = new ArkInputRegistry();
  private readonly factories: Map<number, ArkObjectFactory> = new Map<number, ArkObjectFactory>();
  private readonly objects: Set<ArkObjectState> = new Set<ArkObjectState>();
  private readonly streams: Array<ArkStreamLifecycle> = [];
  private readonly frames: Array<ArkCallbackFrame> = [];
  private phase: "open" | "closing" | "closed" = "open";
  private detached: boolean = false;
  private closePromise: Promise<void> | null = null;
  private readonly callControl: CallControl;
  private readonly managedOperations: Set<number>;
  private readonly calls: Map<number, ArkPendingCall> = new Map<number, ArkPendingCall>();
  private nextCallId: number = 1;
  private callIdLimit: number = 0;
  private readonly completions: Set<Promise<void>> = new Set<Promise<void>>();
  private closeResolve: (() => void) | null = null;
  private closeReject: ((reason?: Error) => void) | null = null;
  private readonly waiters: Set<() => void> = new Set<() => void>();
  private readonly idleWaiters: Set<() => void> = new Set<() => void>();
  private activeGuards: number = 0;
  private currentGeneration: number = 1;
  constructor(backend: ArkBackend, host: Host | undefined, options: BackendSessionOptions) {
    const control: CallControl = options.callControl;
    if (!Number.isSafeInteger(control.create) || control.create < 0 || control.cancel !== control.create + 1 || control.release !== control.create + 2 || !Array.isArray(control.operations)) throw new UniffiError("UniffiCallControl", "explicit call control IDs and managed operations are required");
    this.managedOperations = new Set<number>();
    for (const id of control.operations) {
      if (!Number.isInteger(id) || id < 0 || id >= control.create || this.managedOperations.has(id)) throw new UniffiError("UniffiCallControl", "invalid managed operation ID");
      this.managedOperations.add(id);
    }
    this.callControl = { create: control.create, cancel: control.cancel, release: control.release, operations: control.operations.slice() };
    this.backend = backend;
    this.host = host === undefined ? new Host() : host;
    this.callbacks = new CallbackRegistry(this);
    this.host.attachRegistry(this.callbacks, this);
    this.host.attachInputRegistry(this.inputRegistry, this);
  }
  get generation(): number { return this.currentGeneration; }
  isOpen(): boolean { return this.phase === "open"; }
  isDetached(): boolean { return this.detached || this.phase === "closed"; }
  assertCallbackOpen(): void { if (this.phase !== "open") throw new UniffiError("UniffiSessionClosed", "backend session is closed"); }
  private ensureOpen(): void { if (this.phase !== "open") throw new UniffiError("UniffiSessionClosed", "backend session is closed"); }
  private generationActive(generation: number): boolean { return generation === this.currentGeneration && !this.detached && this.phase !== "closed"; }
  guardPromise<T>(promise: Promise<T> | T, generation: number = this.currentGeneration): Promise<T | __ArkDetachedMarker> {
    let settle: () => void;
    this.activeGuards += 1;
    const guarded: Promise<T | __ArkDetachedMarker> = new Promise<T | __ArkDetachedMarker>((resolve, reject) => {
      settle = (): void => { if (!this.waiters.delete(settle)) return; this.activeGuards -= 1; this.notifyIdle(); resolve(__DETACHED); };
      this.waiters.add(settle);
      Promise.resolve(promise).then((value: T): void => { if (!this.waiters.delete(settle)) return; this.activeGuards -= 1; this.notifyIdle(); resolve(this.generationActive(generation) ? value : __DETACHED); }).catch((error: Error): void => { if (!this.waiters.delete(settle)) return; this.activeGuards -= 1; this.notifyIdle(); if (this.generationActive(generation)) reject(error); else resolve(__DETACHED); });
    });
    guarded.catch((): void => undefined);
    return guarded;
  }
  private notifyIdle(): void { if (this.activeGuards !== 0) return; for (const resolve of Array.from(this.idleWaiters)) { this.idleWaiters.delete(resolve); resolve(); } }
  private awaitIdle(): Promise<void> { if (this.activeGuards === 0) return Promise.resolve(); return new Promise<void>((resolve): void => { this.idleWaiters.add(resolve); }); }
  invokeSync(operationId: number, args: Array<ArkValue>): ArkValue { this.ensureOpen(); return __decodeResult(this.backend.invokeSync(operationId, args)); }
  private control(operationId: number, args: Array<ArkValue>): ArkValue {
    if (this.detached || this.phase === "closed") throw __environmentDestroyed();
    return __decodeResult(this.backend.invokeSync(operationId, args));
  }
  invokeAsync(operationId: number, args: Array<ArkValue>, options?: CallOptions): Promise<ArkValue> {
    return this.invokeAsyncCall(operationId, args, options, false);
  }
  invokeCleanupAsync(operationId: number, args: Array<ArkValue>): Promise<ArkValue> {
    return this.invokeAsyncCall(operationId, args, undefined, true);
  }
  private invokeAsyncCall(operationId: number, args: Array<ArkValue>, options: CallOptions | undefined, cleanup: boolean): Promise<ArkValue> {
    try {
      if (!cleanup) this.ensureOpen();
      else if (this.isDetached()) throw __environmentDestroyed();
      if (!Number.isInteger(operationId) || operationId < 0) throw new UniffiError("UniffiOperationId", "invalid operation ID");
    } catch (error) { return Promise.reject(error); }
    if (!this.managedOperations.has(operationId)) {
      if (options !== undefined && options.signal !== undefined) return Promise.reject(new UniffiError("UniffiCallOptions", "operation does not support call cancellation"));
      const plain: Promise<ArkValue> = Promise.resolve().then((): Promise<ArkCallResult> => {
        if (this.detached) throw __environmentDestroyed();
        return this.backend.invokeAsync(operationId, args);
      }).then((raw: ArkCallResult): ArkValue => __decodeResult(raw));
      return this.guardPromise(plain).then((raw: ArkValue | __ArkDetachedMarker): ArkValue => {
        if (raw === __DETACHED) throw __environmentDestroyed();
        return raw as ArkValue;
      });
    }
    const signal: CallSignal | undefined = options === undefined ? undefined : options.signal;
    let callId: number;
    try {
      if (signal !== undefined && signal.aborted) throw new UniffiError("UniffiCancelled", "call cancelled");
      if (this.nextCallId > this.callIdLimit) {
        const blockStart: number = this.control(this.callControl.create, new Array<ArkValue>()) as number;
        if (!Number.isSafeInteger(blockStart) || blockStart < 1 || blockStart > Number.MAX_SAFE_INTEGER - 4095 || blockStart <= this.callIdLimit) throw new UniffiError("UniffiCallControl", "create must reserve a fresh block of 4096 safe integer call IDs");
        this.nextCallId = blockStart;
        this.callIdLimit = blockStart + 4095;
      }
      callId = this.nextCallId++;
    } catch (error) { return Promise.reject(error); }
    const state: ArkPendingCall = { promise: null, cancelled: false, controlError: null, cancel: (): void => {
      if (state.cancelled || this.detached) return;
      state.cancelled = true;
      try { this.control(this.callControl.cancel, __singleArgument(callId)); }
      catch (error) { state.controlError = error; }
    } };
    this.calls.set(callId, state);
    signal?.addEventListener("abort", state.cancel);
    if (signal?.aborted) state.cancel();
    const nativeArgs: Array<ArkValue> = args.slice();
    nativeArgs.push(callId);
    const call: Promise<ArkValue> = Promise.resolve().then((): Promise<ArkCallResult> => {
      if (this.detached) throw __environmentDestroyed();
      return this.backend.invokeAsync(operationId, nativeArgs);
    }).then((raw: ArkCallResult): ArkValue => __decodeResult(raw));
    const exposed: Promise<ArkValue> = this.guardPromise(call).then((raw: ArkValue | __ArkDetachedMarker): ArkValue => {
      if (raw === __DETACHED) throw __environmentDestroyed();
      if (state.controlError !== null) throw state.controlError;
      return raw as ArkValue;
    }).finally((): void => {
      signal?.removeEventListener("abort", state.cancel);
      try { if (!this.detached && state.cancelled) this.control(this.callControl.release, __singleArgument(callId)); }
      finally { this.calls.delete(callId); }
    });
    state.promise = exposed;
    exposed.catch((): void => undefined);
    return exposed;
  }
  trackCallResult<T>(promise: Promise<T>): Promise<T> {
    const settled: Promise<void> = promise.then((): void => undefined, (): void => undefined);
    this.completions.add(settled);
    settled.then((): void => { this.completions.delete(settled); });
    return promise;
  }
  registerCallback(callbackType: number, callback: ArkCallbackAdapter, contract: ArkCallbackContract): number { this.ensureOpen(); const id: number = this.callbacks.register(callbackType, callback, contract); const frame: ArkCallbackFrame | undefined = this.frames[this.frames.length - 1]; if (frame !== undefined && contract.retention === "scoped") { this.callbacks.frameRetain(callbackType, id); frame.registrations.push(new ArkCallbackRegistration(callbackType, id)); } return id; }
  retainCallback(callbackType: number, callbackId: number): ArkCallbackLease { return this.callbacks.retain(callbackType, callbackId); }
  releaseCallback(callbackType: number, callbackId: number): void { this.callbacks.release(callbackType, callbackId); }
  retainObjectInFrame(object: Object): void { const frame: ArkCallbackFrame | undefined = this.frames[this.frames.length - 1]; if (frame !== undefined && !frame.objects.has(object)) { const state: ArkObjectState = __objectState(object); __assertObjectOpen(state); state.active += 1; frame.objects.add(object); } }
  beginCallFrame(): ArkCallbackFrame { const frame: ArkCallbackFrame = new ArkCallbackFrame(); this.frames.push(frame); return frame; }
  leaveCallFrame(frame: ArkCallbackFrame): void { const index: number = this.frames.indexOf(frame); if (index >= 0) this.frames.splice(index, 1); }
  endCallFrame(frame: ArkCallbackFrame): Promise<void> | undefined {
    if (frame.ended) return frame.cleanup;
    frame.ended = true;
    this.leaveCallFrame(frame);
    for (const registration of frame.registrations) this.callbacks.frameRelease(registration.callbackType, registration.callbackId);
    if (frame.inputStreams.length > 0) {
      const pending: Array<Promise<void>> = frame.inputStreams.map((handle: number): Promise<void> => this.cancelInputStream(handle).finally((): Promise<void> => this.releaseInputStream(handle)));
      const errors: Array<Error> = [];
      frame.cleanup = this.trackCallResult(Promise.all(pending.map((task: Promise<void>): Promise<void> => task.catch((error: Error): void => { errors.push(error); }))).then((): void => { if (errors.length > 0) throw errors[0]; }));
      frame.cleanup.catch((): void => undefined);
    }
    const release: () => void = (): void => { for (const object of Array.from(frame.objects)) __releaseObjectCall(__objectState(object)); frame.objects.clear(); };
    if (frame.cleanup !== undefined) { frame.cleanup = frame.cleanup.finally(release); frame.cleanup.catch((): void => undefined); }
    else release();
    return frame.cleanup;
  }
  trackObject(state: ArkObjectState): void { this.objects.add(state); }
  untrackObject(state: ArkObjectState): void { this.objects.delete(state); }
  releaseObject(handle: ArkValue): void { if (this.isDetached()) return; try { this.backend.releaseObject(handle); } catch (_) {} }
  registerObjectFactory(typeId: number, factory: ArkObjectFactory): void {
    const existing: ArkObjectFactory | undefined = this.factories.get(typeId);
    if (existing === undefined) this.factories.set(typeId, factory);
    else if (existing.ownerTypeId !== factory.ownerTypeId) throw new UniffiError("UniffiObjectFactory", "owner type ID has multiple factories");
  }
  liftObject<T extends Object>(typeId: number, handle: ArkValue): T { const factory: ArkObjectFactory | undefined = this.factories.get(typeId); if (factory === undefined) throw new UniffiError("UniffiObjectFactory", "missing owner object factory"); if (factory.ownerTypeId !== typeId) throw new UniffiError("UniffiObjectFactory", "owner factory type mismatch"); return factory.create(this, handle) as T; }
  createInputStream<T>(source: UniFfiStream<T>, lower: (value: T) => ArkValue, lowerError: (error: UniffiError) => ArkValue): number {
    this.ensureOpen();
    const handle: number = this.inputRegistry.register(source, lower, lowerError);
    const frame: ArkCallbackFrame | undefined = this.frames[this.frames.length - 1];
    if (frame !== undefined) frame.inputStreams.push(handle);
    return handle;
  }
  createInputView<T>(handle: ArkValue, lift: (value: ArkValue) => T, liftError: (value: ArkValue) => UniffiError): UniFfiInputStream<T> { return new ArkInputView<T>(this, handle, lift, liftError); }
  pullInputStream(handle: ArkValue): Promise<ArkHostStreamStep> {
    if (this.isDetached()) return Promise.resolve(new ArkDoneStep());
    const generation: number = this.currentGeneration;
    const guarded: Promise<ArkHostStreamStep | __ArkDetachedMarker> = this.guardPromise(this.host.pullInputStream(handle), generation);
    const result: Promise<ArkHostStreamStep> = guarded.then((step: ArkHostStreamStep | __ArkDetachedMarker): ArkHostStreamStep => step === __DETACHED ? new ArkDoneStep() : step as ArkHostStreamStep);
    result.catch((): void => undefined);
    return result;
  }
  async cancelInputStream(handle: ArkValue): Promise<void> {
    if (this.isDetached()) throw __environmentDestroyed();
    const result: void | __ArkDetachedMarker = await this.guardPromise(this.host.cancelInputStream(handle));
    if (result === __DETACHED) throw __environmentDestroyed();
  }
  releaseInputStream(handle: ArkValue): Promise<void> { if (this.isDetached()) return Promise.reject(__environmentDestroyed()); return this.host.releaseInputStream(handle); }
  async confirmOutputStreamClose(handle: ArkValue): Promise<void> {
    const carrier: __ArkStreamHandle = handle as __ArkStreamHandle;
    const raw: number = (Number.isSafeInteger(handle as number) ? handle : carrier?.handle) as number;
    if (!Number.isSafeInteger(raw) || raw <= 0) throw new UniffiError("UniffiStreamHandle", "invalid output stream handle");
    const acknowledged: ArkValue = await this.invokeCleanupAsync(this.callControl.create + 3, __singleArgument(raw));
    if (acknowledged !== 1) throw new UniffiError("UniffiCleanupFailed", "stream cleanup failed");
  }
  untrackOutputStream(stream: ArkStreamLifecycle): void { const index: number = this.streams.indexOf(stream); if (index >= 0) this.streams.splice(index, 1); }
  releaseOutputStream(handle: ArkValue): void { if (this.isDetached()) return; try { this.backend.releaseOutputStream(handle); } catch (_) {} }
  createOutputStream<T>(spec: ArkOutputSpec<T>): ArkOutputStream<T> {
    this.ensureOpen();
    const stream = new ArkOutputStream<T>(this, spec);
    this.streams.push(stream);
    return stream;
  }
  close(): Promise<void> {
    if (this.closePromise !== null) return this.closePromise;
    if (this.detached) return Promise.reject(__environmentDestroyed());
    if (this.phase === "closed") return Promise.resolve();
    this.phase = "closing";
    this.closePromise = new Promise<void>((resolve, reject): void => { this.closeResolve = resolve; this.closeReject = reject; });
    this.closePromise.catch((): void => undefined);
    this.runTeardown().catch((error: Error): Array<Error> => [error]).then((errors: Array<Error>): void => this.finishNaturalClose(errors)).catch((): void => undefined);
    return this.closePromise;
  }
  private async runTeardown(): Promise<Array<Error>> {
    const errors: Array<Error> = [];
    const pending: Array<Promise<void>> = [];
    for (const call of Array.from(this.calls.values())) {
      call.cancel();
      if (call.promise !== null) pending.push(call.promise.then((): void => undefined).catch((error: Error): void => { const failure: UniffiError | null = __arkAsUniffiError(error); if (failure === null || failure.errorName !== "UniffiCancelled") errors.push(error); }));
    }
    for (const stream of this.streams.slice()) {
      try {
        const result: Promise<void> | void = stream.cancel();
        pending.push(this.guardPromise(result, this.currentGeneration).then((): void => undefined).catch((error: Error): void => { if (!this.detached) errors.push(error); }));
      } catch (error) { if (!this.detached) errors.push(error); }
    }
    try {
      const inputClose: Promise<void> = this.inputRegistry.close();
      pending.push(this.guardPromise(inputClose, this.currentGeneration).then((): void => undefined).catch((error: Error): void => { if (!this.detached) errors.push(error); }));
    } catch (error) { if (!this.detached) errors.push(error); }
    await Promise.all(pending);
    if (this.detached) throw __environmentDestroyed();
    await this.awaitIdle();
    while (!this.detached && this.completions.size > 0) await Promise.all(Array.from(this.completions));
    if (this.detached) throw __environmentDestroyed();
    for (const state of Array.from(this.objects)) __releaseObjectState(state);
    if (this.backend.close !== undefined) {
      try {
        const backendClose: Promise<void> | void = this.backend.close();
        pending.push(this.guardPromise(backendClose, this.currentGeneration).then((): void => undefined).catch((error: Error): void => { if (!this.detached) errors.push(error); }));
      } catch (error) { if (!this.detached) errors.push(error); }
    }
    await Promise.all(pending);
    if (!this.detached) await this.awaitIdle();
    return errors;
  }
  private finishNaturalClose(errors: Array<Error>): void {
    if (this.phase === "closed") return;
    if (!this.detached) { this.callbacks.detach(); this.phase = "closed"; this.currentGeneration += 1; }
    const resolve: (() => void) | null = this.closeResolve; const reject: ((reason?: Error) => void) | null = this.closeReject; this.closeResolve = null; this.closeReject = null;
    if (errors.length === 0) resolve?.(); else reject?.(errors[0]);
  }
  environmentDestroyed(): void {
    if (this.phase === "closed" || this.detached) return;
    this.detached = true; this.phase = "closed"; this.currentGeneration += 1;
    for (const settle of Array.from(this.waiters)) settle();
    for (const resolve of Array.from(this.idleWaiters)) { this.idleWaiters.delete(resolve); resolve(); }
    for (const stream of this.streams.splice(0)) stream.detach();
    this.inputRegistry.detach();
    for (const state of Array.from(this.objects)) __releaseObjectState(state);
    this.objects.clear();
    this.callbacks.detach();
    this.frames.splice(0);
    const reject: ((reason?: Error) => void) | null = this.closeReject; this.closeResolve = null; this.closeReject = null; reject?.(__environmentDestroyed() as Error);
  }
}
export function createBackendSession(factory: (host: Host) => ArkBackend, host: Host | undefined, options: BackendSessionOptions): BackendSession { const actualHost: Host = host === undefined ? new Host() : host; return new BackendSession(factory(actualHost), actualHost, options); }
"#;

fn render_runtime_declarations() -> String {
    // Keep this declaration text in lock-step with ARK_RUNTIME's public names.
    r#"export interface CallControl { readonly create: number; readonly cancel: number; readonly release: number; readonly operations: Array<number>; }
export interface BackendSessionOptions { readonly callControl: CallControl; }
export interface CallSignal { readonly aborted: boolean; addEventListener(type: "abort", listener: () => void): void; removeEventListener(type: "abort", listener: () => void): void; }
export interface CallOptions { readonly signal?: CallSignal; }
export declare class CallController { readonly signal: CallSignal; abort(): void; }
export type ArkPrimitive = string | number | boolean | bigint;
export declare class ArkRecord { set(name: string, value: ArkValue): void; has(name: string): boolean; get(name: string): ArkValue; }
export type ArkValue = ArkPrimitive | Uint8Array | Date | ArkRecord | Array<ArkValue> | Map<ArkValue, ArkValue> | Set<ArkValue> | null;
export interface ArkFailure { readonly errorName: string; readonly message: string; readonly variant: string | null; readonly data: ArkValue | null; }
export interface ArkCallbackResult { readonly ok: boolean; readonly value?: ArkValue; readonly error?: ArkValue; readonly error_message?: string; }
export declare class ArkValueResult { readonly kind: "value"; readonly value: ArkValue; constructor(value: ArkValue); }
export declare class ArkErrorResult { readonly kind: "error"; readonly error: ArkFailure; constructor(error: ArkFailure); }
export type ArkCallResult = ArkValueResult | ArkErrorResult;
export interface ArkBackend { invokeSync(operationId: number, args: Array<ArkValue>): ArkCallResult; invokeAsync(operationId: number, args: Array<ArkValue>): Promise<ArkCallResult>; releaseObject(handle: ArkValue): void; releaseOutputStream(handle: ArkValue): void; close?(): Promise<void> | void; }
export declare class UniffiError extends Error { readonly errorName: string; readonly variant: string | null; readonly data: ArkErrorData | null; constructor(errorName?: string, message?: string, variant?: string | null, data?: ArkErrorData | null); static fromFailure(failure: ArkFailure): UniffiError; }
export declare class ArkItemStep<T> { readonly kind: "item"; readonly value: T; constructor(value: T); }
export declare class ArkDoneStep { readonly kind: "done"; }
export declare class ArkErrorStep { readonly kind: "error"; readonly error: UniffiError; constructor(error: UniffiError); }
export type ArkStreamStep<T> = ArkItemStep<T> | ArkDoneStep | ArkErrorStep;
export declare class ArkHostErrorStep { readonly kind: "error"; readonly error: ArkValue; constructor(error: ArkValue); }
export type ArkHostStreamStep = ArkItemStep<ArkValue> | ArkDoneStep | ArkHostErrorStep;
export interface UniFfiStream<T> { next(): Promise<ArkStreamStep<T>>; cancel(): Promise<void>; release?(): Promise<void>; }
export interface UniFfiInputStream<T> { next(): Promise<ArkStreamStep<T>>; cancel(): Promise<void>; release(): Promise<void>; }
export interface ArkCallbackAdapter { invokeSync(methodId: number, args: Array<ArkValue>): ArkValue; invokeAsync(methodId: number, invocationId: number, args: Array<ArkValue>): Promise<ArkValue>; }
export interface ArkCallbackContract { readonly retention: "scoped" | "retained"; readonly threading: "callingThread" | "mayCrossThread"; readonly reentrancy: "forbidden" | "allowed"; }
export declare class ArkCallbackLease { release(): void; }
export declare class CallbackRegistry { register(callbackType: number, callback: ArkCallbackAdapter, contract: ArkCallbackContract): number; retain(callbackType: number, callbackId: number): ArkCallbackLease; release(callbackType: number, callbackId: number): void; invokeSync(callbackType: number, callbackId: number, methodId: number, args: Array<ArkValue>): ArkValue; invokeAsync(callbackType: number, callbackId: number, methodId: number, invocationId: number, args: Array<ArkValue>): Promise<ArkValue>; }
export declare class Host { retainCallback(callbackType: number, callbackId: number): void; releaseCallback(callbackType: number, callbackId: number): void; invokeCallbackSync(callbackType: number, callbackId: number, methodId: number, args?: Array<ArkValue>): ArkValue; invokeCallbackAsync(callbackType: number, callbackId: number, methodId: number, invocationId: number, args?: Array<ArkValue>): Promise<ArkValue>; invokeCallbackSyncResult(callbackType: number, callbackId: number, methodId: number, args?: Array<ArkValue>): ArkCallbackResult; invokeCallbackAsyncResult(callbackType: number, callbackId: number, methodId: number, invocationId: number, args?: Array<ArkValue>): Promise<ArkCallbackResult>; pullInputStream(handle: ArkValue): Promise<ArkHostStreamStep>; cancelInputStream(handle: ArkValue): Promise<void>; releaseInputStream(handle: ArkValue): Promise<void>; }
export declare class ArkCallbackRegistration { readonly callbackType: number; readonly callbackId: number; }
export declare class ArkCallbackFrame { readonly registrations: Array<ArkCallbackRegistration>; }
export declare class BackendSession { readonly backend: ArkBackend; readonly host: Host; readonly callbacks: CallbackRegistry; constructor(backend: ArkBackend, host: Host | undefined, options: BackendSessionOptions); invokeSync(operationId: number, args: Array<ArkValue>): ArkValue; invokeAsync(operationId: number, args: Array<ArkValue>, options?: CallOptions): Promise<ArkValue>; registerCallback(callbackType: number, callback: ArkCallbackAdapter, contract: ArkCallbackContract): number; retainCallback(callbackType: number, callbackId: number): ArkCallbackLease; releaseCallback(callbackType: number, callbackId: number): void; beginCallFrame(): ArkCallbackFrame; leaveCallFrame(frame: ArkCallbackFrame): void; endCallFrame(frame: ArkCallbackFrame): Promise<void> | undefined; createInputStream<T>(source: UniFfiStream<T>, lower: (value: T) => ArkValue, lowerError: (error: UniffiError) => ArkValue): number; createInputView<T>(handle: ArkValue, lift: (value: ArkValue) => T, liftError: (value: ArkValue) => UniffiError): UniFfiInputStream<T>; pullInputStream(handle: ArkValue): Promise<ArkHostStreamStep>; cancelInputStream(handle: ArkValue): Promise<void>; releaseInputStream(handle: ArkValue): Promise<void>; releaseOutputStream(handle: ArkValue): void; close(): Promise<void>; environmentDestroyed(): void; }
export declare function releaseReference(value: Object): void;
export declare function releaseReference(value: object): void;
export function createBackendSession(factory: (host: Host) => ArkBackend, host: Host | undefined, options: BackendSessionOptions): BackendSession;
"#
    .to_owned()
}

fn render_callback_interface_adapter(
    model: &Model<'_>,
    ty: &AstType,
    helpers: &mut Helpers,
) -> Result<String, FacadeError> {
    let name = model.type_name(&ty.source_key);
    let adapter_name = format!("__ArkCallbackAdapter_{}", ty.id.index());
    let methods = model
        .operations
        .iter()
        .copied()
        .filter(|operation| {
            matches!(operation.source_key.owner(), OperationOwner::Callback(key) if key == &ty.source_key && operation.kind == OperationKind::CallbackMethod)
        })
        .collect::<Vec<_>>();
    let mut out = String::new();
    for operation in &methods {
        if let Some(error_key) = &operation.throws {
            out.push_str(&render_callback_error_helper(
                model, operation, error_key, helpers,
            ));
        }
    }
    out.push_str(&format!(
        "function __makeCallbackAdapter{ty_id}(callback: {name}, session: BackendSession): ArkCallbackAdapter {{\n",
        ty_id = ty.id.index()
    ));
    out.push_str("  return new ");
    out.push_str(&adapter_name);
    out.push_str("(callback, session);\n}\n");
    out.push_str(&format!(
        "class {adapter_name} implements ArkCallbackAdapter {{\n  private readonly callback: {name};\n  private readonly session: BackendSession;\n  constructor(callback: {name}, session: BackendSession) {{ this.callback = callback; this.session = session; }}\n"
    ));
    out.push_str("  invokeSync(methodId: number, args: Array<ArkValue>): ArkValue {\n    switch (methodId) {\n");
    for operation in &methods {
        let method_id = operation
            .callback_method_id
            .ok_or(FacadeError::MissingCallbackMethodId { id: operation.id })?;
        if operation.async_kind == AsyncKind::Async {
            out.push_str(&format!("      case {}: throw new UniffiError(\"UniffiCallbackProtocol\", \"async callback method invoked synchronously\");\n", method_id));
            continue;
        }
        let mut lower_args = Vec::new();
        for (index, argument) in operation.arguments.iter().enumerate() {
            let helper_name = lift_helper(
                model,
                helpers,
                &format!(
                    "callback_{}_{}_arg_{index}",
                    ty.id.index(),
                    operation.id.index()
                ),
                &argument.ty,
                &format!("argument[{index}]"),
                Some(operation.id),
            );
            lower_args.push(format!("{}(args[{index}], this.session)", helper_name));
        }
        let return_call = if let Some(return_type) = &operation.return_type {
            let lower_name = lower_helper(
                model,
                helpers,
                &format!("callback_{}_{}_return", ty.id.index(), operation.id.index()),
                return_type,
                "callback.return",
                Some(operation.id),
            );
            let call = format!(
                "this.callback.{}({})",
                operation.name,
                lower_args.join(", ")
            );
            if operation.throws.is_some() {
                format!("try {{ return {}({}, this.session); }} catch (error) {{ throw __arkLowerCallbackError{}(error, this.session); }}", lower_name, call, operation.id.index())
            } else {
                format!("return {}({}, this.session);", lower_name, call)
            }
        } else {
            let call = format!(
                "this.callback.{}({})",
                operation.name,
                lower_args.join(", ")
            );
            if operation.throws.is_some() {
                format!("try {{ {}; return null; }} catch (error) {{ throw __arkLowerCallbackError{}(error, this.session); }}", call, operation.id.index())
            } else {
                format!("{}; return null;", call)
            }
        };
        out.push_str(&format!("      case {}: {}\n", method_id, return_call));
    }
    out.push_str("      default: throw new UniffiError(\"UniffiCallbackMethod\", \"unrecognized callback method ID\");\n    }\n  }\n");
    out.push_str("  async invokeAsync(methodId: number, invocationId: number, args: Array<ArkValue>): Promise<ArkValue> {\n    switch (methodId) {\n");
    for operation in &methods {
        let method_id = operation
            .callback_method_id
            .ok_or(FacadeError::MissingCallbackMethodId { id: operation.id })?;
        if operation.async_kind != AsyncKind::Async {
            out.push_str(&format!(
                "      case {}: return Promise.reject(new UniffiError(\"UniffiCallbackProtocol\", \"sync callback method invoked asynchronously\"));\n",
                method_id
            ));
            continue;
        }
        let mut lower_args = Vec::new();
        for (index, argument) in operation.arguments.iter().enumerate() {
            let helper_name = lift_helper(
                model,
                helpers,
                &format!(
                    "callback_async_{}_{}_arg_{index}",
                    ty.id.index(),
                    operation.id.index()
                ),
                &argument.ty,
                &format!("argument[{index}]"),
                Some(operation.id),
            );
            lower_args.push(format!("{}(args[{index}], this.session)", helper_name));
        }
        if let Some(return_type) = &operation.return_type {
            let lower_name = lower_helper(
                model,
                helpers,
                &format!(
                    "callback_async_{}_{}_return",
                    ty.id.index(),
                    operation.id.index()
                ),
                return_type,
                "callback.return",
                Some(operation.id),
            );
            let call = if operation.async_kind == AsyncKind::Async {
                format!(
                    "await this.callback.{}({})",
                    operation.name,
                    lower_args.join(", ")
                )
            } else {
                format!(
                    "this.callback.{}({})",
                    operation.name,
                    lower_args.join(", ")
                )
            };
            if operation.throws.is_some() {
                out.push_str(&format!(
                    "      case {}: try {{ return {}({}, this.session); }} catch (error) {{ throw __arkLowerCallbackError{}(error, this.session); }}\n",
                    method_id, lower_name, call, operation.id.index()
                ));
            } else {
                out.push_str(&format!(
                    "      case {}: return {}({}, this.session);\n",
                    method_id, lower_name, call
                ));
            }
        } else {
            let call = if operation.async_kind == AsyncKind::Async {
                format!(
                    "await this.callback.{}({})",
                    operation.name,
                    lower_args.join(", ")
                )
            } else {
                format!(
                    "this.callback.{}({})",
                    operation.name,
                    lower_args.join(", ")
                )
            };
            if operation.throws.is_some() {
                out.push_str(&format!(
                    "      case {}: try {{ {}; return null; }} catch (error) {{ throw __arkLowerCallbackError{}(error, this.session); }}\n",
                    method_id, call, operation.id.index()
                ));
            } else {
                out.push_str(&format!(
                    "      case {}: {}; return null;\n",
                    method_id, call
                ));
            }
        }
    }
    out.push_str("      default: return Promise.reject(new UniffiError(\"UniffiCallbackMethod\", \"unrecognized callback method ID\"));\n    }\n  }\n}\n");
    Ok(out)
}

fn render_callback_error_helper(
    model: &Model<'_>,
    operation: &AstOperation,
    error_key: &TypeSourceKey,
    helpers: &mut Helpers,
) -> String {
    let Some(error_type) = model.ty_for(error_key) else {
        return format!(
            "function __arkLowerCallbackError{}(error: Error, _session: BackendSession): UniffiError {{ const candidate: UniffiError | null = __arkAsUniffiError(error); return candidate === null ? new UniffiError(\"UniffiCallbackError\", \"callback error is not declared\") : candidate; }}\n",
            operation.id.index()
        );
    };
    let error_name = model.type_name(error_key);
    let lower = lower_helper(
        model,
        helpers,
        &format!("callback_error_{}", operation.id.index()),
        &ValueType::Named(error_type.source_key.clone()),
        "callback.error",
        Some(operation.id),
    );
    format!(
        "function __arkLowerCallbackError{}(error: Error, session: BackendSession): UniffiError {{\n  if (!(error instanceof {error_name})) return new UniffiError(\"UniffiCallbackError\", \"callback error is not declared\");\n  const declared: {error_name} = error as {error_name};\n  return new __ArkWireError(\"{}\", declared.message, declared.variant, {lower}(declared, session));\n}}\n",
        operation.id.index(),
        escape_string(&error_name),
    )
}

fn render_operation_helpers(
    model: &Model<'_>,
    operation: &AstOperation,
    helpers: &mut Helpers,
) -> Result<String, FacadeError> {
    let mut out = String::new();
    let mut lower_names = Vec::new();
    for (index, argument) in operation.arguments.iter().enumerate() {
        lower_names.push(lower_helper(
            model,
            helpers,
            &format!("operation_{}_argument_{index}", operation.id.index()),
            &argument.ty,
            &format!("argument[{index}]"),
            Some(operation.id),
        ));
    }
    let lift_name = operation
        .return_type
        .as_ref()
        .filter(|return_type| !matches!(return_type, ValueType::OutputStream { .. }))
        .map(|return_type| {
            lift_helper(
                model,
                helpers,
                &format!("operation_{}_return", operation.id.index()),
                return_type,
                "return",
                Some(operation.id),
            )
        });

    let receiver_lower_name = match operation.source_key.owner() {
        OperationOwner::Value(key) if operation.kind != OperationKind::Constructor => {
            Some(lower_helper(
                model,
                helpers,
                &format!("operation_{}_receiver", operation.id.index()),
                &ValueType::Named(key.clone()),
                "receiver",
                Some(operation.id),
            ))
        }
        _ => None,
    };

    let receiver_type_name = operation
        .receiver_type
        .and_then(|type_id| model.types.iter().find(|ty| ty.id == type_id))
        .filter(|ty| matches!(ty.kind, AstTypeKind::Object { .. }))
        .map(|ty| model.type_name(&ty.source_key));
    let function_name = if receiver_type_name.is_some() {
        format!("__invokeObject{}", operation.id.index())
    } else if matches!(operation.source_key.owner(), OperationOwner::Value(_)) {
        format!("__invokeValue{}", operation.id.index())
    } else {
        format!("__invokeOperation{}", operation.id.index())
    };
    let mut signature = String::new();
    if let Some(receiver) = &receiver_type_name {
        signature.push_str(&format!(
            "self: {receiver}, session: BackendSession, getHandle: () => ArkValue"
        ));
    } else if matches!(operation.source_key.owner(), OperationOwner::Value(_))
        && operation.kind != OperationKind::Constructor
    {
        let owner = model.type_name(match operation.source_key.owner() {
            OperationOwner::Value(key) => key,
            _ => unreachable!(),
        });
        signature.push_str(&format!("self: {owner}, session: BackendSession"));
    } else {
        signature.push_str("session: BackendSession");
    }
    for argument in &operation.arguments {
        signature.push_str(&format!(
            ", {}{}: {}",
            argument.name,
            if argument.default.is_some() { "?" } else { "" },
            render_type_name(model, &argument.ty)
        ));
    }
    signature = append_call_options(operation, signature, true);
    let call_options = call_options_name(operation)
        .map(|name| format!(", {name}"))
        .unwrap_or_default();
    let return_type = operation_return_type(model, operation);
    let normalize_error = operation
        .throws
        .as_ref()
        .and_then(|key| model.ty_for(key))
        .map(|ty| {
            let error_name = model.type_name(&ty.source_key);
            let lift = lift_helper(
                model,
                helpers,
                &format!("operation_{}_error", operation.id.index()),
                &ValueType::Named(ty.source_key.clone()),
                THROWN_ERROR_PATH,
                Some(operation.id),
            );
            format!(
                "if (__uniffiError instanceof __ArkWireError && __uniffiError.errorName === \"{}\") {{ const lifted: {error_name} = {lift}(__uniffiError.data === null ? __uniffiError.variant : __uniffiError.data, session); throw new {error_name}(__uniffiError.message, lifted.variant, lifted.data); }} ",
                escape_string(&error_name)
            )
        })
        .unwrap_or_default();
    let propagate_error = format!(
        "const __uniffiError: UniffiError | null = __arkAsUniffiError(error); {}if (__uniffiError !== null) throw __uniffiError; throw new UniffiError(\"UniffiOperation\", \"operation failed\"); ",
        normalize_error
    );
    out.push_str(&format!(
        "{}function {function_name}({signature}): {return_type} {{\n",
        if operation.async_kind == AsyncKind::Async {
            "async "
        } else {
            ""
        }
    ));
    out.push_str("  const __frame: ArkCallbackFrame = session.beginCallFrame();\n  const __endFrame: () => Promise<void> | undefined = (): Promise<void> | undefined => session.endCallFrame(__frame);\n  const __endSync: () => void = (): void => { if (__endFrame() !== undefined) throw new UniffiError(\"UniffiAsyncCleanup\", \"synchronous call requires asynchronous resource cleanup\"); };\n  const __args: Array<ArkValue> = new Array<ArkValue>();\n  try {\n");
    for (argument, lower_name) in operation.arguments.iter().zip(lower_names.iter()) {
        let value = &argument.name;
        let default = argument
            .default
            .as_ref()
            .map(|default| render_default_for_type(default, &argument.ty));
        if matches!(argument.default, Some(DefaultValue::Unspecified)) {
            out.push_str(&format!(
                "  if ({value} === undefined) {{ __args.length += 1; }} else {{ __args.push({lower_name}({value} as {}, session)); }}\n",
                render_type_name(model, &argument.ty)
            ));
        } else if let Some(default) = default {
            out.push_str(&format!(
                "  if ({value} === undefined) __args.push({lower_name}({default} as {}, session)); else __args.push({lower_name}({value} as {}, session));\n",
                render_type_name(model, &argument.ty),
                render_type_name(model, &argument.ty)
            ));
        } else {
            out.push_str(&format!(
                "  if ({value} === undefined) throw new UniffiError(\"UniffiUndefined\", \"undefined is not a UniFFI value\"); __args.push({lower_name}({value} as {}, session));\n",
                render_type_name(model, &argument.ty)
            ));
        }
    }
    if receiver_type_name.is_some() {
        out.push_str("  __assertObjectSession(self, session);\n  __args.unshift(getHandle());\n");
    } else if matches!(operation.source_key.owner(), OperationOwner::Value(_))
        && operation.kind != OperationKind::Constructor
    {
        out.push_str(&format!(
            "  __args.unshift({}(self, session));\n",
            receiver_lower_name
                .as_deref()
                .unwrap_or("__arkLowerInvalidReceiver")
        ));
    }

    if call_options_name(operation).is_some() {
        let receiver_count = usize::from(
            receiver_type_name.is_some()
                || (matches!(operation.source_key.owner(), OperationOwner::Value(_))
                    && operation.kind != OperationKind::Constructor),
        );
        // Reserve omitted business slots before BackendSession appends callId.
        out.push_str(&format!(
            "  __args.length = {};\n",
            operation.arguments.len() + receiver_count
        ));
    }
    out.push_str(&format!(
        "    session.leaveCallFrame(__frame);\n  }} catch (error) {{ {} throw error as Error; }}\n",
        if operation.async_kind == AsyncKind::Async {
            "await __endFrame();"
        } else {
            "__endSync();"
        }
    ));

    if is_output_stream_return(operation) {
        let item = match operation.return_type.as_ref() {
            Some(ValueType::OutputStream { item, .. }) => item.as_ref(),
            _ => unreachable!(),
        };
        let item_lift = lift_helper(
            model,
            helpers,
            &format!("operation_{}_stream_item", operation.id.index()),
            item,
            "return.item",
            Some(operation.id),
        );
        let resource = model.stream_resource(operation, StreamDirection::Output)?;
        let error_decoder = match &resource.error {
            Some(error @ ValueType::Named(key))
                if model
                    .ty_for(key)
                    .is_some_and(|ty| matches!(ty.kind, AstTypeKind::Error { .. })) =>
            {
                let helper = lift_helper(
                    model,
                    helpers,
                    &format!("operation_{}_stream_error", operation.id.index()),
                    error,
                    "return.error",
                    Some(operation.id),
                );
                format!(
                    "(value: ArkValue): UniffiError => {}(value, session) as UniffiError",
                    helper
                )
            }
            _ => "(value: ArkValue): UniffiError => __arkLiftStreamError(value)".to_owned(),
        };
        let start_id = resource
            .slot_operation_ids
            .get(&OperationKind::OutputStreamStart)
            .copied()
            .ok_or(FacadeError::MissingStreamSlot {
                operation: operation.id,
            })?;
        if start_id != operation.id {
            return Err(FacadeError::MissingStreamSlot {
                operation: operation.id,
            });
        }
        let next_id = resource
            .slot_operation_ids
            .get(&OperationKind::OutputStreamNext)
            .copied()
            .ok_or(FacadeError::MissingStreamSlot {
                operation: operation.id,
            })?;
        let cancel_id = resource
            .slot_operation_ids
            .get(&OperationKind::OutputStreamCancel)
            .copied()
            .ok_or(FacadeError::MissingStreamSlot {
                operation: operation.id,
            })?;
        let cancel = format!("(handle: ArkValue): Promise<void> => session.invokeCleanupAsync({}, __singleArgument(handle)).then((): void => undefined)", cancel_id.index());
        let start = if operation.async_kind == AsyncKind::Async {
            out.push_str(&format!(
                "  return session.trackCallResult(session.invokeAsync({}, __args{call_options}).then(async (handle: ArkValue): Promise<UniFfiStream<{}>> => {{\n    if (!session.isOpen()) {{ try {{ await session.invokeCleanupAsync({}, __singleArgument(handle)); }} finally {{ try {{ await session.confirmOutputStreamClose(handle); }} finally {{ session.releaseOutputStream(handle); await __endFrame(); }} }} throw new UniffiError(\"UniffiSessionClosed\", \"backend session is closed\"); }}\n",
                start_id.index(), render_type_name(model, item), cancel_id.index()
            ));
            if receiver_type_name.is_some() {
                out.push_str(&format!(
                    "    try {{ __assertObjectOpen(__objectState(self)); }} catch (error) {{ try {{ await session.invokeCleanupAsync({}, __singleArgument(handle)); }} finally {{ try {{ await session.confirmOutputStreamClose(handle); }} finally {{ session.releaseOutputStream(handle); await __endFrame(); }} }} throw error as Error; }}\n",
                    cancel_id.index()
                ));
            }
            "start: (): ArkValue => handle, handle: handle".to_owned()
        } else {
            format!(
                "start: (): ArkValue => {{ try {{ return session.invokeSync({}, __args); }} catch (error) {{ {propagate_error} }} }}",
                start_id.index()
            )
        };
        let stream_type = render_type_name(model, item);
        let (on_close, stream_return) = if receiver_type_name.is_some() {
            out.push_str(&format!(
                "  let __ownedStream: ArkOutputStream<{stream_type}>;\n"
            ));
            ("{ __untrackOwnedStream(self, __ownedStream); return __endFrame(); }".to_owned(),
             "__ownedStream = session.createOutputStream(__outputSpec); __trackOwnedStream(self, __ownedStream); return __ownedStream;".to_owned())
        } else {
            (
                "__endFrame()".to_owned(),
                "return session.createOutputStream(__outputSpec);".to_owned(),
            )
        };
        out.push_str(&format!(
            "  const __outputSpec: ArkOutputSpec<{}> = {{ {start}, next: (handle: ArkValue): Promise<ArkCallResult> => session.invokeAsync({}, __singleArgument(handle)).then((value: ArkValue): ArkCallResult => new ArkValueResult(value)), cancel: {cancel}, lift: (value: ArkValue): {} => {item_lift}(value, session), error: {error_decoder}, release: (handle: ArkValue): void => session.releaseOutputStream(handle), onClose: (): Promise<void> | undefined => {on_close} }};\n  {stream_return}\n",
            render_type_name(model, item),
            next_id.index(),
            render_type_name(model, item)
        ));
        if operation.async_kind == AsyncKind::Async {
            out.push_str(&format!(
                "  }}).catch(async (error: Error): Promise<UniFfiStream<{}>> => {{ await __endFrame(); {} }}));\n",
                render_type_name(model, item),
                propagate_error
            ));
        }
        out.push_str("}\n");
        return Ok(out);
    }

    if operation.async_kind == AsyncKind::Async {
        let resolved_return = operation
            .return_type
            .as_ref()
            .map(|value| render_type_name(model, value))
            .unwrap_or_else(|| "void".to_owned());
        let lift_call = lift_name
            .as_deref()
            .map(|name| format!("{name}(value, session)"))
            .unwrap_or_else(|| "__arkLiftVoid(value)".to_owned());
        out.push_str(&format!(
            "  return session.trackCallResult(session.invokeAsync({}, __args{call_options}).then(async (value: ArkValue): Promise<{}> => {{ await __endFrame(); return {}; }}).catch(async (error: Error): Promise<{}> => {{ await __endFrame(); {} }}));\n",
            operation.id.index(),
            resolved_return,
            lift_call,
            resolved_return,
            propagate_error
        ));
    } else if operation.return_type.is_some() {
        out.push_str(&format!(
            "  try {{ const __value: ArkValue = session.invokeSync({}, __args); const __result: {} = {}(__value, session); __endSync(); return __result; }} catch (error) {{ __endSync(); {} }}\n",
            operation.id.index(),
            return_type,
            lift_name.as_deref().unwrap_or("__arkLiftVoid"),
            propagate_error
        ));
    } else {
        out.push_str(&format!(
            "  try {{ session.invokeSync({}, __args); __endSync(); return; }} catch (error) {{ __endSync(); {} }}\n",
            operation.id.index(),
            propagate_error
        ));
    }
    out.push_str("}\n");
    Ok(out)
}

fn is_output_stream_return(operation: &AstOperation) -> bool {
    matches!(operation.return_type, Some(ValueType::OutputStream { .. }))
}

fn lower_helper(
    model: &Model<'_>,
    helpers: &mut Helpers,
    label: &str,
    ty: &ValueType,
    path: &str,
    operation_id: Option<uniffi_js_abi::OperationId>,
) -> String {
    lower_conversion_helper(
        model,
        helpers,
        &format!("lower_{}", safe_ident(label)),
        ty,
        path,
        operation_id,
    )
}

fn lower_conversion_helper(
    model: &Model<'_>,
    helpers: &mut Helpers,
    prefix: &str,
    ty: &ValueType,
    path: &str,
    operation_id: Option<uniffi_js_abi::OperationId>,
) -> String {
    let key = model.named_helper_key(ty, path, operation_id);
    if let Some(name) = key.as_ref().and_then(|key| helpers.named_lower.get(key)) {
        return name.clone();
    }
    let helper_name = helpers.next(prefix);
    if let Some(key) = key {
        // Reserve before traversing fields so self/mutual references call the
        // same function. Emitted functions recurse over finite values only.
        helpers.named_lower.insert(key, helper_name.clone());
    }
    let parameter_type = render_type_name(model, ty);
    let body = lower_body(model, helpers, ty, "value", path, operation_id);
    helpers.lower.push(format!(
        "function {helper_name}(value: {parameter_type}, session: BackendSession): ArkValue {{\n{body}\n}}"
    ));
    helper_name
}

fn lower_body(
    model: &Model<'_>,
    helpers: &mut Helpers,
    ty: &ValueType,
    expression: &str,
    path: &str,
    operation_id: Option<uniffi_js_abi::OperationId>,
) -> String {
    match ty {
        ValueType::Scalar(scalar) => {
            format!("return __arkLower{}({expression});", scalar_name(*scalar))
        }
        ValueType::Timestamp => format!("return __arkLowerTimestamp({expression});"),
        ValueType::Duration => format!("return __arkLowerDuration({expression});"),
        ValueType::Optional(inner) => {
            let nested = lower_nested_call(model, helpers, inner, expression, path, operation_id);
            format!(
                "if ({expression} === undefined) throw new UniffiError(\"UniffiUndefined\", \"undefined is not a UniFFI value; use null for optional\");\nif ({expression} === null) return null;\nreturn {nested};"
            )
        }
        ValueType::Sequence(inner) => {
            let item_type = render_type_name(model, inner);
            let nested = lower_nested_call(
                model,
                helpers,
                inner,
                "item",
                &format!("{path}.item"),
                operation_id,
            );
            format!(
                "if (!({expression} instanceof Array)) throw new UniffiError(\"UniffiSequenceType\", \"sequence requires Array\");\nconst result: Array<ArkValue> = new Array<ArkValue>();\nfor (const item of {expression}) {{ result.push({nested}); }}\nreturn result; // {item_type}"
            )
        }
        ValueType::Map(key, value) => {
            let key_call = lower_nested_call(
                model,
                helpers,
                key,
                "entryKey",
                &format!("{path}.key"),
                operation_id,
            );
            let value_call = lower_nested_call(
                model,
                helpers,
                value,
                "entryValue",
                &format!("{path}.value"),
                operation_id,
            );
            format!(
                "if (!({expression} instanceof Map)) throw new UniffiError(\"UniffiMapType\", \"expected JavaScript Map\");\nconst result: Map<ArkValue, ArkValue> = new Map<ArkValue, ArkValue>();\n{expression}.forEach((entryValue: {value_type}, entryKey: {key_type}): void => {{ result.set({key_call}, {value_call}); }});\nreturn result;",
                value_type = render_type_name(model, value),
                key_type = render_type_name(model, key)
            )
        }
        ValueType::Set(inner) => {
            let nested = lower_nested_call(
                model,
                helpers,
                inner,
                "item",
                &format!("{path}.set-item"),
                operation_id,
            );
            format!(
                "const result: Set<ArkValue> = new Set<ArkValue>();\n{expression}.forEach((item: {item_type}): void => {{ result.add({nested}); }});\nreturn result;",
                item_type = render_type_name(model, inner)
            )
        }
        ValueType::InputStream {
            item: inner, error, ..
        }
        | ValueType::OutputStream {
            item: inner, error, ..
        } => {
            let nested = lower_nested_call(
                model,
                helpers,
                inner,
                "item",
                &format!("{path}.item"),
                operation_id,
            );
            let lower_error = match error.as_deref() {
                Some(error) => lower_nested_call(
                    model,
                    helpers,
                    error,
                    &format!("error as {}", render_type_name(model, error)),
                    &format!("{path}.error"),
                    operation_id,
                ),
                None => "__arkInfallibleInputError(error)".into(),
            };
            format!(
                "return session.createInputStream<{item_type}>({expression}, (item: {item_type}): ArkValue => {nested}, (error: UniffiError): ArkValue => {lower_error}) as ArkValue;",
                item_type = render_type_name(model, inner)
            )
        }
        ValueType::Named(key) => {
            let named = model.ty_for(key);
            let Some(named) = named else {
                return "throw new UniffiError(\"UniffiTypeDescriptor\", \"missing named type\");"
                    .to_owned();
            };
            match &named.kind {
                AstTypeKind::Custom { builtin, config } => {
                    let converted = custom_expression(&config.from_custom, expression);
                    let builtin_call =
                        lower_nested_call(model, helpers, builtin, &converted, path, operation_id);
                    format!("return {builtin_call};")
                }
                AstTypeKind::Object { kind } => {
                    let callback = operation_id.and_then(|id| model.callback_use(id, path));
                    if matches!(kind, ObjectKind::TraitForeignOnly) && callback.is_none() {
                        return "throw new UniffiError(\"UniffiCallbackContract\", \"foreign trait requires a callback contract\");".to_owned();
                    }
                    if let Some(callback) = callback {
                        let contract = callback_contract_literal(callback);
                        return format!(
                            "const __contract: ArkCallbackContract = {contract};\nreturn session.registerCallback({}, __makeCallbackAdapter{}({expression}, session), __contract) as ArkValue;",
                            callback.callback_type.index(),
                            callback.callback_type.index()
                        );
                    }
                    format!(
                        "return __objectHandle({expression}, session, {});",
                        named.id.index()
                    )
                }
                AstTypeKind::Callback => {
                    if let Some(operation_id) = operation_id {
                        if let Some(callback) = model.callback_use(operation_id, path) {
                            let contract = callback_contract_literal(callback);
                            return format!(
                                "const __contract: ArkCallbackContract = {contract};\nreturn session.registerCallback({}, __makeCallbackAdapter{}({expression}, session), __contract) as ArkValue;",
                                callback.callback_type.index(),
                                callback.callback_type.index()
                            );
                        }
                    }
                    "throw new UniffiError(\"UniffiCallbackContract\", \"missing canonical callback contract\");".to_owned()
                }
                AstTypeKind::Record { fields } => {
                    let carrier_name = format!("__ArkRecordCarrier{}", named.id.index());
                    let mut body = format!("const result: {carrier_name} = {{}};\n");
                    for field in fields {
                        let field_type = render_type_name(model, &field.ty);
                        let field_path = format!("{path}.field[{}]", field.name);
                        let field_name = format!("fieldValue_{}", safe_ident(&field.name));
                        let field_call = lower_nested_call(
                            model,
                            helpers,
                            &field.ty,
                            &field_name,
                            &field_path,
                            operation_id,
                        );
                        body.push_str(&format!(
                            "const fieldValue_{field_name}: {field_type} = {expression}.{field_name} as {field_type};\n",
                            field_name = safe_ident(&field.name)
                        ));
                        if let Some(default) = &field.default {
                            if matches!(default, DefaultValue::Unspecified) {
                                body.push_str(&format!(
                                    "if ({field_name} !== undefined) result.{field} = {field_call};\n",
                                    field = escape_string(&field.name),
                                    field_call = field_call
                                ));
                            } else {
                                let literal = render_default_for_type(default, &field.ty);
                                body.push_str(&format!(
                                    "if ({field_name} === undefined) result.{field} = {lower_default}; else result.{field} = {field_call};\n",
                                    field = escape_string(&field.name),
                                    lower_default = lower_nested_call(model, helpers, &field.ty, &literal, &field_path, operation_id)
                                ));
                            }
                        } else {
                            body.push_str(&format!(
                                "if ({field_name} === undefined) throw new UniffiError(\"UniffiRecordField\", \"missing record field {field}\"); result.{field} = {field_call};\n",
                                field = escape_string(&field.name)
                            ));
                        }
                    }
                    body.push_str("return result as ArkValue;");
                    body
                }
                AstTypeKind::Enum { variants } => {
                    if variants.iter().all(|variant| variant.fields.is_empty()) {
                        let mut body = String::new();
                        for variant in variants {
                            body.push_str(&format!(
                                "if ({expression}.tag === \"{}\") return \"{}\" as ArkValue;\n",
                                variant.name, variant.name
                            ));
                        }
                        body.push_str("throw new UniffiError(\"UniffiEnumVariant\", \"unrecognized enum variant\");");
                        return body;
                    }
                    let carrier_name = format!("__ArkRecordCarrier{}", named.id.index());
                    let mut body = String::new();
                    for variant in variants {
                        body.push_str(&format!("if ({expression}.tag === \"{}\") {{ const result: {carrier_name} = {{ tag: \"{}\" }};\n", variant.name, variant.name));
                        for field in &variant.fields {
                            let field_path =
                                format!("{path}.variant[{}].field[{}]", variant.name, field.name);
                            let nested = lower_nested_call(
                                model,
                                helpers,
                                &field.ty,
                                &format!("{expression}.{}", field.name),
                                &field_path,
                                operation_id,
                            );
                            body.push_str(&format!("result.{} = {};\n", field.name, nested));
                        }
                        body.push_str("return result as ArkValue; }\n");
                    }
                    body.push_str("throw new UniffiError(\"UniffiEnumVariant\", \"unrecognized enum variant\");");
                    body
                }
                AstTypeKind::Error { variants } => {
                    let error_name = model.type_name(key);
                    if variants.iter().all(|variant| variant.fields.is_empty()) {
                        let mut body = format!(
                            "if (!({expression} instanceof {error_name})) throw new UniffiError(\"UniffiErrorType\", \"expected {error_name}\");\nconst declared: {error_name} = {expression} as {error_name};\nconst variant: string | null = declared.variant;\n"
                        );
                        for variant in variants {
                            body.push_str(&format!(
                                "if (variant === \"{}\") return \"{}\" as ArkValue;\n",
                                variant.name, variant.name
                            ));
                        }
                        body.push_str("throw new UniffiError(\"UniffiErrorVariant\", \"unrecognized error variant\");");
                        return body;
                    }
                    let carrier_name = format!("__ArkRecordCarrier{}", named.id.index());
                    let mut body = format!(
                        "if (!({expression} instanceof {error_name})) throw new UniffiError(\"UniffiErrorType\", \"expected {error_name}\");\nconst declared: {error_name} = {expression} as {error_name};\nconst variant: string | null = declared.variant;\nconst result: {carrier_name} = {{}};\n"
                    );
                    for variant in variants {
                        body.push_str(&format!(
                            "if (variant === \"{}\") {{ result.tag = \"{}\";\n",
                            variant.name, variant.name
                        ));
                        if variant.fields.is_empty() {
                            body.push_str("return result as ArkValue; }\n");
                            continue;
                        }
                        body.push_str(&format!(
                            "if (declared.data === null) throw new UniffiError(\"UniffiErrorPayload\", \"error payload is missing\"); const payload: {} = declared.data as {};\n",
                            error_payload_name(model, named, variant),
                            error_payload_name(model, named, variant),
                        ));
                        for field in &variant.fields {
                            let field_path =
                                format!("{path}.variant[{}].field[{}]", variant.name, field.name);
                            let nested = lower_nested_call(
                                model,
                                helpers,
                                &field.ty,
                                &format!("payload.{}", field.name),
                                &field_path,
                                operation_id,
                            );
                            body.push_str(&format!("result.{} = {};\n", field.name, nested));
                        }
                        body.push_str("return result as ArkValue; }\n");
                    }
                    body.push_str("throw new UniffiError(\"UniffiErrorVariant\", \"unrecognized error variant\");");
                    body
                }
            }
        }
    }
}

fn lower_nested_call(
    model: &Model<'_>,
    helpers: &mut Helpers,
    ty: &ValueType,
    expression: &str,
    path: &str,
    operation_id: Option<uniffi_js_abi::OperationId>,
) -> String {
    let label = lower_conversion_helper(
        model,
        helpers,
        &format!("nested_lower_{}", safe_ident(path)),
        ty,
        path,
        operation_id,
    );
    let parameter_type = render_type_name(model, ty);
    format!("{label}({expression} as {parameter_type}, session)")
}

fn lift_helper(
    model: &Model<'_>,
    helpers: &mut Helpers,
    label: &str,
    ty: &ValueType,
    path: &str,
    operation_id: Option<uniffi_js_abi::OperationId>,
) -> String {
    lift_conversion_helper(
        model,
        helpers,
        &format!("lift_{}", safe_ident(label)),
        ty,
        path,
        operation_id,
    )
}

fn lift_conversion_helper(
    model: &Model<'_>,
    helpers: &mut Helpers,
    prefix: &str,
    ty: &ValueType,
    path: &str,
    operation_id: Option<uniffi_js_abi::OperationId>,
) -> String {
    let key = model.named_helper_key(ty, path, operation_id);
    if let Some(name) = key.as_ref().and_then(|key| helpers.named_lift.get(key)) {
        return name.clone();
    }
    let helper_name = helpers.next(prefix);
    if let Some(key) = key {
        helpers.named_lift.insert(key, helper_name.clone());
    }
    let return_type = render_type_name(model, ty);
    let body = lift_body(model, helpers, ty, "value", path, operation_id);
    helpers.lift.push(format!(
        "function {helper_name}(value: ArkValue, session: BackendSession): {return_type} {{\n{body}\n}}"
    ));
    helper_name
}

fn lift_body(
    model: &Model<'_>,
    helpers: &mut Helpers,
    ty: &ValueType,
    expression: &str,
    path: &str,
    operation_id: Option<uniffi_js_abi::OperationId>,
) -> String {
    match ty {
        ValueType::Scalar(scalar) => {
            format!("return __arkLift{}({expression});", scalar_name(*scalar))
        }
        ValueType::Timestamp => format!("return __arkLiftTimestamp({expression});"),
        ValueType::Duration => format!("return __arkLiftDuration({expression});"),
        ValueType::Optional(inner) => {
            let nested = lift_nested_call(model, helpers, inner, expression, path, operation_id);
            format!("if ({expression} === null) return null; if ({expression} === undefined) throw new UniffiError(\"UniffiUndefined\", \"backend omitted required value\"); return {nested};")
        }
        ValueType::Sequence(inner) => {
            let nested = lift_nested_call(
                model,
                helpers,
                inner,
                "item",
                &format!("{path}.item"),
                operation_id,
            );
            format!("const source: Array<ArkValue> = {expression} as Array<ArkValue>; const result: Array<{}> = new Array<{}>(); for (const item of source) result.push({nested}); return result;", render_type_name(model, inner), render_type_name(model, inner))
        }
        ValueType::Map(key, value) => {
            let key_call = lift_nested_call(
                model,
                helpers,
                key,
                "entryKey",
                &format!("{path}.key"),
                operation_id,
            );
            let value_call = lift_nested_call(
                model,
                helpers,
                value,
                "entryValue",
                &format!("{path}.value"),
                operation_id,
            );
            format!("const source: Map<ArkValue, ArkValue> = {expression} as Map<ArkValue, ArkValue>; if (!(source instanceof Map)) throw new UniffiError(\"UniffiMapType\", \"expected JavaScript Map\"); const result: Map<{}, {}> = new Map<{}, {}>(); source.forEach((entryValue: ArkValue, entryKey: ArkValue): void => {{ result.set({key_call}, {value_call}); }}); return result;", render_type_name(model, key), render_type_name(model, value), render_type_name(model, key), render_type_name(model, value))
        }
        ValueType::Set(inner) => {
            let nested = lift_nested_call(
                model,
                helpers,
                inner,
                "item",
                &format!("{path}.set-item"),
                operation_id,
            );
            format!("const source: Set<ArkValue> = {expression} as Set<ArkValue>; const result: Set<{}> = new Set<{}>(); source.forEach((item: ArkValue): void => result.add({nested})); return result;", render_type_name(model, inner), render_type_name(model, inner))
        }
        ValueType::InputStream {
            item: inner, error, ..
        } => {
            let nested = lift_nested_call(
                model,
                helpers,
                inner,
                "item",
                &format!("{path}.item"),
                operation_id,
            );
            let lift_error = match error.as_deref() {
                Some(error) => lift_nested_call(
                    model,
                    helpers,
                    error,
                    "error",
                    &format!("{path}.error"),
                    operation_id,
                ),
                None => "__arkInfallibleInputError(error)".into(),
            };
            format!("return session.createInputView<{}>({expression}, (item: ArkValue): {} => {nested}, (error: ArkValue): UniffiError => {lift_error});", render_type_name(model, inner), render_type_name(model, inner))
        }
        ValueType::OutputStream {
            item: inner,
            error,
            is_send,
        } => format!(
            "return {expression} as {};",
            render_type_name(
                model,
                &ValueType::OutputStream {
                    item: inner.clone(),
                    error: error.clone(),
                    is_send: *is_send,
                },
            )
        ),
        ValueType::Named(key) => {
            let Some(named) = model.ty_for(key) else {
                return "throw new UniffiError(\"UniffiTypeDescriptor\", \"missing named type\");"
                    .to_owned();
            };
            match &named.kind {
                AstTypeKind::Custom { builtin, config } => {
                    let nested =
                        lift_nested_call(model, helpers, builtin, expression, path, operation_id);
                    format!(
                        "return ({}) as {};",
                        custom_expression(&config.into_custom, &nested),
                        render_type_name(model, ty)
                    )
                }
                AstTypeKind::Object { kind } => {
                    let callback = operation_id.and_then(|id| model.callback_use(id, path));
                    if matches!(kind, ObjectKind::TraitForeignOnly) && callback.is_none() {
                        return "throw new UniffiError(\"UniffiCallbackContract\", \"foreign trait requires a callback contract\");".to_owned();
                    }
                    if callback.is_some() {
                        format!("return {expression} as {};", render_type_name(model, ty))
                    } else {
                        format!(
                            "return session.liftObject<{}>({}, {expression});",
                            render_type_name(model, ty),
                            named.id.index()
                        )
                    }
                }
                AstTypeKind::Callback => {
                    format!("return {expression} as {};", render_type_name(model, ty))
                }
                AstTypeKind::Record { fields } => {
                    let mut body = format!("const result: {} = {{", render_type_name(model, ty));
                    for field in fields {
                        let nested = lift_nested_call(
                            model,
                            helpers,
                            &field.ty,
                            &format!(
                                "{}({}, \"{}\")",
                                record_field_reader_name(named.id.index()),
                                expression,
                                escape_string(&field.name)
                            ),
                            &format!("{path}.field[{}]", field.name),
                            operation_id,
                        );
                        body.push_str(&format!(" {}: {},", field.name, nested));
                    }
                    body.push_str(" }; return result;");
                    body
                }
                AstTypeKind::Enum { variants } => {
                    let unit_only = variants.iter().all(|variant| variant.fields.is_empty());
                    let mut body = if unit_only {
                        format!(
                            "const rawValue: ArkValue = {expression}; const rawCarrier: __ArkRecordCarrier{} = rawValue as __ArkRecordCarrier{}; const rawTag: ArkValue | undefined = rawValue instanceof ArkRecord ? {}(rawValue, \"tag\") : rawCarrier.tag; const tag: string = (rawTag === undefined ? rawValue : rawTag) as string;\n",
                            named.id.index(),
                            named.id.index(),
                            record_field_reader_name(named.id.index())
                        )
                    } else {
                        format!(
                            "const tag: string = {}({}, \"tag\") as string;\n",
                            record_field_reader_name(named.id.index()),
                            expression
                        )
                    };
                    for variant in variants {
                        let variant_name =
                            format!("{}_{}", model.type_name(key), safe_ident(&variant.name));
                        let mut fields = format!("{{ tag: \"{}\"", variant.name);
                        for field in &variant.fields {
                            let nested = lift_nested_call(
                                model,
                                helpers,
                                &field.ty,
                                &format!(
                                    "{}({}, \"{}\")",
                                    record_field_reader_name(named.id.index()),
                                    expression,
                                    escape_string(&field.name)
                                ),
                                &format!("{path}.variant[{}].field[{}]", variant.name, field.name),
                                operation_id,
                            );
                            fields.push_str(&format!(", {}: {}", field.name, nested));
                        }
                        fields.push_str(" }");
                        body.push_str(&format!(
                            "if (tag === \"{}\") return {} as {};\n",
                            variant.name, fields, variant_name
                        ));
                    }
                    body.push_str("throw new UniffiError(\"UniffiEnumVariant\", \"unrecognized enum variant from backend\");");
                    body
                }
                AstTypeKind::Error { variants } => {
                    let error_name = model.type_name(key);
                    // Native ErrorData uses a string for every fieldless exception.
                    // Ordinary values of a mixed error type always carry a tag.
                    let allow_string_tag = path == THROWN_ERROR_PATH
                        || variants.iter().all(|variant| variant.fields.is_empty());
                    let mut body = if allow_string_tag {
                        format!(
                            "const rawValue: ArkValue = {expression}; const rawCarrier: __ArkRecordCarrier{} = rawValue as __ArkRecordCarrier{}; const rawTag: ArkValue | undefined = rawValue instanceof ArkRecord ? {}(rawValue, \"tag\") : rawCarrier.tag; const tag: string = (rawTag === undefined ? rawValue : rawTag) as string;\n",
                            named.id.index(),
                            named.id.index(),
                            record_field_reader_name(named.id.index())
                        )
                    } else {
                        format!(
                            "const tag: string = {}({}, \"tag\") as string;\n",
                            record_field_reader_name(named.id.index()),
                            expression
                        )
                    };
                    for variant in variants {
                        if variant.fields.is_empty() {
                            body.push_str(&format!(
                                "if (tag === \"{}\") return new {}(\"\", tag, null);\n",
                                variant.name, error_name
                            ));
                            continue;
                        }
                        body.push_str(&format!(
                            "if (tag === \"{}\") {{ const data: {} = {{\n",
                            variant.name,
                            error_payload_name(model, named, variant),
                        ));
                        for field in &variant.fields {
                            let nested = lift_nested_call(
                                model,
                                helpers,
                                &field.ty,
                                &format!(
                                    "{}({}, \"{}\")",
                                    record_field_reader_name(named.id.index()),
                                    expression,
                                    escape_string(&field.name)
                                ),
                                &format!("{path}.variant[{}].field[{}]", variant.name, field.name),
                                operation_id,
                            );
                            body.push_str(&format!("  {}: {},\n", field.name, nested));
                        }
                        body.push_str(&format!(
                            "}}; return new {}(\"\", tag, data); }}\n",
                            error_name
                        ));
                    }
                    body.push_str("throw new UniffiError(\"UniffiErrorVariant\", \"unrecognized error variant from backend\");");
                    body
                }
            }
        }
    }
}

fn lift_nested_call(
    model: &Model<'_>,
    helpers: &mut Helpers,
    ty: &ValueType,
    expression: &str,
    path: &str,
    operation_id: Option<uniffi_js_abi::OperationId>,
) -> String {
    let prefix = format!("nested_lift_{}", helpers.counter);
    let label = lift_conversion_helper(model, helpers, &prefix, ty, path, operation_id);
    format!("{label}({expression} as ArkValue, session)")
}

fn custom_expression(expression: &str, value: &str) -> String {
    if expression.is_empty() {
        value.to_owned()
    } else {
        expression.replace("{}", value)
    }
}

fn callback_contract_literal(callback: &AstCallbackUseSite) -> String {
    format!(
        "{{ retention: \"{}\", threading: \"{}\", reentrancy: \"{}\" }}",
        match callback.contract.retention {
            CallbackRetention::Scoped => "scoped",
            CallbackRetention::Retained => "retained",
        },
        match callback.contract.threading {
            CallbackThreading::CallingThread => "callingThread",
            CallbackThreading::MayCrossThread => "mayCrossThread",
        },
        match callback.contract.reentrancy {
            CallbackReentrancy::Forbidden => "forbidden",
            CallbackReentrancy::Allowed => "allowed",
        }
    )
}

fn render_default_for_type(value: &DefaultValue, ty: &ValueType) -> String {
    if let DefaultValue::Some(inner) = value {
        let inner_type = match ty {
            ValueType::Optional(inner_type) => inner_type.as_ref(),
            _ => ty,
        };
        return render_default_for_type(inner, inner_type);
    }
    match value {
        DefaultValue::Unspecified => "undefined".to_owned(),
        DefaultValue::Boolean(value) => value.to_string(),
        DefaultValue::String(value) | DefaultValue::Enum(value) => {
            format!("\"{}\"", escape_string(value))
        }
        DefaultValue::Integer { value, .. } => {
            if matches!(ty, ValueType::Scalar(ScalarType::I64 | ScalarType::U64)) {
                format!("{value}n")
            } else {
                value.to_string()
            }
        }
        DefaultValue::Float(value) => value.clone(),
        DefaultValue::EmptySequence => "new Array<ArkValue>()".to_owned(),
        DefaultValue::EmptyMap => "new Map<ArkValue, ArkValue>()".to_owned(),
        DefaultValue::EmptySet => "new Set<ArkValue>()".to_owned(),
        DefaultValue::None => "null".to_owned(),
        DefaultValue::Some(_) => unreachable!(),
    }
}

fn escape_string(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn scalar_name(scalar: ScalarType) -> &'static str {
    match scalar {
        ScalarType::Bool => "Bool",
        ScalarType::I8 => "I8",
        ScalarType::U8 => "U8",
        ScalarType::I16 => "I16",
        ScalarType::U16 => "U16",
        ScalarType::I32 => "I32",
        ScalarType::U32 => "U32",
        ScalarType::I64 => "I64",
        ScalarType::U64 => "U64",
        ScalarType::F32 => "F32",
        ScalarType::F64 => "F64",
        ScalarType::String => "String",
        ScalarType::Bytes => "Bytes",
    }
}

fn render_factory_and_namespace(model: &Model<'_>) -> String {
    let mut out = String::new();
    for ty in &model.types {
        if !matches!(
            &ty.kind,
            AstTypeKind::Object { kind } if *kind != ObjectKind::TraitForeignOnly
        ) {
            continue;
        }
        let name = model.type_name(&ty.source_key);
        out.push_str(&format!(
            "const __factory{}: ArkObjectFactory = {{ ownerTypeId: {}, create: (session: BackendSession, handle: ArkValue): Object => {}.__arkCreate(new ArkObjectToken(session, {}), handle) }};\n",
            ty.id.index(),
            ty.id.index(),
            name,
            ty.id.index()
        ));
    }
    out.push_str("export function createNamespace(session: BackendSession): Namespace {\n");
    for ty in &model.types {
        if matches!(
            &ty.kind,
            AstTypeKind::Object { kind } if *kind != ObjectKind::TraitForeignOnly
        ) {
            out.push_str(&format!(
                "  session.registerObjectFactory({}, __factory{});\n",
                ty.id.index(),
                ty.id.index()
            ));
        }
    }
    for component in &model.components {
        let component_name = model.component_name(component.id);
        let component_types = model
            .types
            .iter()
            .copied()
            .filter(|ty| ty.source_key.component().namespace() == component.namespace)
            .collect::<Vec<_>>();
        // Build each nested API value as a separately typed binding.  ArkTS
        // rejects nested object literals when their contextual interface type
        // is inferred through a component API object.
        for ty in &component_types {
            let value_ops = model
                .operations
                .iter()
                .copied()
                .filter(|operation| {
                    matches!(operation.source_key.owner(), OperationOwner::Value(key) if key == &ty.source_key)
                })
                .collect::<Vec<_>>();
            if !value_ops.is_empty() || matches!(ty.kind, AstTypeKind::Enum { .. }) {
                let value_name = model.type_name(&ty.source_key);
                let binding = format!(
                    "__{}_{}",
                    safe_ident(&component_name),
                    safe_ident(&value_name)
                );
                out.push_str(&format!("  const {binding}: {value_name}Value = {{\n"));
                if let AstTypeKind::Enum { variants } = &ty.kind {
                    let enum_value_name = format!("__arkEnum_{}", safe_ident(&value_name));
                    for variant in variants {
                        out.push_str(&format!(
                            "    {}: {}.{},\n",
                            variant.name, enum_value_name, variant.name
                        ));
                    }
                }
                for operation in value_ops {
                    let mut args = Vec::new();
                    if operation.kind != OperationKind::Constructor {
                        args.push(format!("self_: {}", value_name));
                    }
                    args.extend(operation.arguments.iter().map(|argument| {
                        format!(
                            "{}{}: {}",
                            argument.name,
                            if argument.default.is_some() { "?" } else { "" },
                            render_type_name(model, &argument.ty)
                        )
                    }));
                    let mut invoke_args = Vec::new();
                    if operation.kind != OperationKind::Constructor {
                        invoke_args.push("self_".to_owned());
                    }
                    invoke_args.push("session".to_owned());
                    invoke_args.extend(
                        operation
                            .arguments
                            .iter()
                            .map(|argument| argument.name.clone()),
                    );
                    out.push_str(&format!(
                        "    {}: ({}): {} => __invokeValue{}({}),\n",
                        operation.name,
                        append_call_options(operation, args.join(", "), true),
                        operation_return_type(model, operation),
                        operation.id.index(),
                        append_call_options(operation, invoke_args.join(", "), false)
                    ));
                }
                out.push_str("  };\n");
            }
            if matches!(ty.kind, AstTypeKind::Object { .. }) {
                let constructors = model
                    .operations
                    .iter()
                    .copied()
                    .filter(|operation| {
                        operation.kind == OperationKind::Constructor
                            && matches!(operation.source_key.owner(), OperationOwner::Object(key) if key == &ty.source_key)
                    })
                    .collect::<Vec<_>>();
                if !constructors.is_empty() {
                    let type_name = model.type_name(&ty.source_key);
                    let binding = format!(
                        "__{}_{}",
                        safe_ident(&component_name),
                        safe_ident(&type_name)
                    );
                    out.push_str(&format!("  const {binding}: {type_name}Constructor = {{\n"));
                    for operation in constructors {
                        let args = operation
                            .arguments
                            .iter()
                            .map(|argument| {
                                format!(
                                    "{}{}: {}",
                                    argument.name,
                                    if argument.default.is_some() { "?" } else { "" },
                                    render_type_name(model, &argument.ty)
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        let call_args = operation
                            .arguments
                            .iter()
                            .map(|argument| argument.name.clone())
                            .collect::<Vec<_>>()
                            .join(", ");
                        let args = append_call_options(operation, args, true);
                        let call_args = append_call_options(operation, call_args, false);
                        let suffix = if call_args.is_empty() {
                            String::new()
                        } else {
                            format!(", {call_args}")
                        };
                        out.push_str(&format!(
                            "    {}: ({}): {} => __invokeOperation{}(session{}),\n",
                            operation.name,
                            args,
                            operation_return_type(model, operation),
                            operation.id.index(),
                            suffix
                        ));
                    }
                    out.push_str("  };\n");
                }
            }
        }
        out.push_str(&format!(
            "  const __{component_name}: {component_name}Api = {{\n"
        ));
        let operations = model.operations_for_component(component);
        for operation in operations.iter().copied().filter(|operation| {
            operation.receiver_type.is_none()
                && matches!(operation.source_key.owner(), OperationOwner::Namespace)
                && !matches!(
                    operation.kind,
                    OperationKind::OutputStreamNext
                        | OperationKind::OutputStreamCancel
                        | OperationKind::InputStreamPull
                        | OperationKind::InputStreamCancel
                )
        }) {
            let args = operation
                .arguments
                .iter()
                .map(|argument| {
                    format!(
                        "{}{}: {}",
                        argument.name,
                        if argument.default.is_some() { "?" } else { "" },
                        render_type_name(model, &argument.ty)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let call_args = operation
                .arguments
                .iter()
                .map(|argument| argument.name.clone())
                .collect::<Vec<_>>()
                .join(", ");
            let args = append_call_options(operation, args, true);
            let call_args = append_call_options(operation, call_args, false);
            let suffix = if call_args.is_empty() {
                String::new()
            } else {
                format!(", {call_args}")
            };
            out.push_str(&format!(
                "    {}: ({}): {} => __invokeOperation{}(session{}),\n",
                operation.name,
                args,
                operation_return_type(model, operation),
                operation.id.index(),
                suffix
            ));
        }
        for ty in &component_types {
            let value_ops = model
                .operations
                .iter()
                .copied()
                .filter(|operation| {
                    matches!(operation.source_key.owner(), OperationOwner::Value(key) if key == &ty.source_key)
                })
                .collect::<Vec<_>>();
            if !value_ops.is_empty() || matches!(ty.kind, AstTypeKind::Enum { .. }) {
                let value_name = model.type_name(&ty.source_key);
                let binding = format!(
                    "__{}_{}",
                    safe_ident(&component_name),
                    safe_ident(&value_name)
                );
                out.push_str(&format!("    {value_name}: {binding},\n"));
            }
            if matches!(ty.kind, AstTypeKind::Object { .. }) {
                let constructors = model
                    .operations
                    .iter()
                    .copied()
                    .filter(|operation| {
                        operation.kind == OperationKind::Constructor
                            && matches!(operation.source_key.owner(), OperationOwner::Object(key) if key == &ty.source_key)
                    })
                    .collect::<Vec<_>>();
                if !constructors.is_empty() {
                    let type_name = model.type_name(&ty.source_key);
                    let binding = format!(
                        "__{}_{}",
                        safe_ident(&component_name),
                        safe_ident(&type_name)
                    );
                    out.push_str(&format!("    {type_name}: {binding},\n"));
                }
            }
        }
        out.push_str("  };\n");
    }
    out.push_str("  return {\n");
    for component in &model.components {
        let name = model.component_name(component.id);
        out.push_str(&format!("    {name}: __{name},\n"));
    }
    out.push_str("  };\n}\n");
    out
}

use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::Result;
use anyhow::anyhow;
use starlark::any::ProvidesStaticType;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::starlark_module;
use starlark::values::NoSerialize;
use starlark::values::StarlarkValue;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::list::ListRef;
use starlark::values::none::NoneOr;
use starlark::values::starlark_value;
use starlark::values::tuple::UnpackTuple;

use crate::model::CanonicalProviderId;
use crate::model::RawAttrValue;
use crate::starlark::conv_attr::starlark_to_raw_attr;
use crate::starlark::impl_simple_alloc;
use crate::starlark::providers::ProviderType;

/// Deferred reference to a provider type's canonical ID, stamped when its `.bzl` finishes loading.
#[derive(Debug, Clone)]
pub struct ProviderRef {
    id: Arc<OnceLock<CanonicalProviderId>>,
}

impl ProviderRef {
    /// Wraps a `ProviderType` ID slot for lazy resolution at analysis time.
    pub fn from_slot(id: Arc<OnceLock<CanonicalProviderId>>) -> Self {
        Self { id }
    }

    /// Resolves the stamped canonical provider ID or fails if the provider is anonymous.
    pub fn resolve(&self) -> Result<CanonicalProviderId> {
        self.id
            .get()
            .cloned()
            .ok_or_else(|| anyhow!("provider must be assigned to a top-level name in a .bzl file"))
    }
}

impl PartialEq for ProviderRef {
    fn eq(&self, other: &Self) -> bool {
        match (self.id.get(), other.id.get()) {
            (Some(lhs), Some(rhs)) => lhs == rhs,
            _ => Arc::ptr_eq(&self.id, &other.id),
        }
    }
}

impl Eq for ProviderRef {}

/// Schema descriptor for a declared rule attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttrKind {
    Bool,
    String,
    Int,
    Enum(Vec<String>),
    Source { allow_directory: bool },
    Dep { providers: Vec<ProviderRef> },
    ExecDep { providers: Vec<ProviderRef> },
    ToolchainDep { providers: Vec<ProviderRef> },
    List(Box<AttrKind>),
    Dict(Box<AttrKind>, Box<AttrKind>),
    Option(Box<AttrKind>),
    OneOf(Vec<AttrKind>),
    Arg,
    NamedSet(Box<AttrKind>),
}

/// Complete attribute specification stored inside a `RuleValue`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct AttrSpec {
    pub kind: AttrKind,
    pub default: Option<RawAttrValue>,
    pub has_default: bool,
    pub doc: String,
}

/// Namespace object returned by `attrs` global.
#[derive(Debug, Clone, Copy, ProvidesStaticType, NoSerialize)]
pub struct AttrsNamespace;

impl AttrSpec {
    /// Builds a required attribute specification with no default.
    pub fn required(kind: AttrKind, doc: String) -> Self {
        Self {
            kind,
            default: None,
            has_default: false,
            doc,
        }
    }

    /// Builds an optional attribute specification with an explicit default.
    pub fn with_default(kind: AttrKind, default: RawAttrValue, doc: String) -> Self {
        Self {
            kind,
            default: Some(default),
            has_default: true,
            doc,
        }
    }
}

impl Display for AttrSpec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "attr({:?})", self.kind)
    }
}

impl Display for AttrsNamespace {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("attrs")
    }
}

#[starlark_value(type = "attr_spec")]
impl<'v> StarlarkValue<'v> for AttrSpec {}

#[starlark_value(type = "attrs_namespace")]
impl<'v> StarlarkValue<'v> for AttrsNamespace {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("attrs_namespace", attrs_methods);
        Some(RES.methods())
    }
}

impl_simple_alloc!(AttrSpec, AttrsNamespace);

#[starlark_module]
fn attrs_methods(builder: &mut MethodsBuilder) {
    fn bool(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(default = NoneOr::None)] default: NoneOr<bool>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        let doc_text = doc.into_option().unwrap_or_default();
        Ok(match default.into_option() {
            Some(flag) => {
                AttrSpec::with_default(AttrKind::Bool, RawAttrValue::Bool(flag), doc_text)
            }
            None => AttrSpec::required(AttrKind::Bool, doc_text),
        })
    }

    fn string(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(default = NoneOr::None)] default: NoneOr<String>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        Ok(opt_string_attr(AttrKind::String, default, doc))
    }

    fn int(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(default = NoneOr::None)] default: NoneOr<i64>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        let doc_text = doc.into_option().unwrap_or_default();
        Ok(match default.into_option() {
            Some(num) => AttrSpec::with_default(AttrKind::Int, RawAttrValue::Int(num), doc_text),
            None => AttrSpec::required(AttrKind::Int, doc_text),
        })
    }

    fn r#enum(
        #[starlark(this)] _this: Value<'_>,
        variants: Value<'_>,
        #[starlark(default = NoneOr::None)] default: NoneOr<String>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        let list = ListRef::from_value(variants).ok_or_else(|| {
            starlark::Error::new_other(anyhow!("attrs.enum expects list of strings"))
        })?;
        let mut items = Vec::with_capacity(list.len());
        for entry in list.iter() {
            let text = entry.unpack_str().ok_or_else(|| {
                starlark::Error::new_other(anyhow!("attrs.enum variant must be string"))
            })?;
            items.push(text.to_string());
        }
        Ok(opt_string_attr(AttrKind::Enum(items), default, doc))
    }

    fn source(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(default = false)] allow_directory: bool,
        #[starlark(default = NoneOr::None)] default: NoneOr<String>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        Ok(opt_string_attr(
            AttrKind::Source { allow_directory },
            default,
            doc,
        ))
    }

    fn dep(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(default = NoneOr::None)] providers: NoneOr<Value<'_>>,
        #[starlark(default = NoneOr::None)] default: NoneOr<String>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        let provs = unpack_provider_refs(providers).map_err(starlark::Error::new_other)?;
        Ok(opt_string_attr(
            AttrKind::Dep { providers: provs },
            default,
            doc,
        ))
    }

    fn exec_dep(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(default = NoneOr::None)] providers: NoneOr<Value<'_>>,
        #[starlark(default = NoneOr::None)] default: NoneOr<String>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        let provs = unpack_provider_refs(providers).map_err(starlark::Error::new_other)?;
        Ok(opt_string_attr(
            AttrKind::ExecDep { providers: provs },
            default,
            doc,
        ))
    }

    fn toolchain_dep(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(default = NoneOr::None)] providers: NoneOr<Value<'_>>,
        #[starlark(default = NoneOr::None)] default: NoneOr<String>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        let provs = unpack_provider_refs(providers).map_err(starlark::Error::new_other)?;
        Ok(opt_string_attr(
            AttrKind::ToolchainDep { providers: provs },
            default,
            doc,
        ))
    }

    fn list(
        #[starlark(this)] _this: Value<'_>,
        inner: Value<'_>,
        #[starlark(default = NoneOr::None)] default: NoneOr<Value<'_>>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        let inner_spec = require_attr_spec(inner).map_err(starlark::Error::new_other)?;
        container_attr(AttrKind::List(Box::new(inner_spec.kind)), default, doc)
    }

    fn dict(
        #[starlark(this)] _this: Value<'_>,
        key: Value<'_>,
        value: Value<'_>,
        #[starlark(default = NoneOr::None)] default: NoneOr<Value<'_>>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        let key_spec = require_attr_spec(key).map_err(starlark::Error::new_other)?;
        let val_spec = require_attr_spec(value).map_err(starlark::Error::new_other)?;
        container_attr(
            AttrKind::Dict(Box::new(key_spec.kind), Box::new(val_spec.kind)),
            default,
            doc,
        )
    }

    fn option(
        #[starlark(this)] _this: Value<'_>,
        inner: Value<'_>,
        #[starlark(default = NoneOr::None)] default: NoneOr<Value<'_>>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        let inner_spec = require_attr_spec(inner).map_err(starlark::Error::new_other)?;
        let val = match default {
            NoneOr::None => RawAttrValue::None,
            NoneOr::Other(raw) => starlark_to_raw_attr(raw).map_err(starlark::Error::new_other)?,
        };
        Ok(AttrSpec::with_default(
            AttrKind::Option(Box::new(inner_spec.kind)),
            val,
            doc.into_option().unwrap_or_default(),
        ))
    }

    fn one_of(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(args)] inners: UnpackTuple<Value<'_>>,
        #[starlark(default = NoneOr::None)] default: NoneOr<Value<'_>>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        let mut kinds = Vec::with_capacity(inners.items.len());
        for inner in inners.items {
            kinds.push(
                require_attr_spec(inner)
                    .map_err(starlark::Error::new_other)?
                    .kind,
            );
        }
        container_attr(AttrKind::OneOf(kinds), default, doc)
    }

    fn arg(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(default = NoneOr::None)] default: NoneOr<String>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        Ok(opt_string_attr(AttrKind::Arg, default, doc))
    }

    fn named_set(
        #[starlark(this)] _this: Value<'_>,
        inner: Value<'_>,
        #[starlark(default = NoneOr::None)] default: NoneOr<Value<'_>>,
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
    ) -> starlark::Result<AttrSpec> {
        let inner_spec = require_attr_spec(inner).map_err(starlark::Error::new_other)?;
        container_attr(AttrKind::NamedSet(Box::new(inner_spec.kind)), default, doc)
    }
}

fn opt_string_attr(kind: AttrKind, default: NoneOr<String>, doc: NoneOr<String>) -> AttrSpec {
    let doc_text = doc.into_option().unwrap_or_default();
    match default.into_option() {
        Some(text) => AttrSpec::with_default(kind, RawAttrValue::Str(text), doc_text),
        None => AttrSpec::required(kind, doc_text),
    }
}

fn container_attr(
    kind: AttrKind,
    default: NoneOr<Value<'_>>,
    doc: NoneOr<String>,
) -> starlark::Result<AttrSpec> {
    let doc_text = doc.into_option().unwrap_or_default();
    let NoneOr::Other(raw) = default else {
        return Ok(AttrSpec::required(kind, doc_text));
    };
    let val = starlark_to_raw_attr(raw).map_err(starlark::Error::new_other)?;
    Ok(AttrSpec::with_default(kind, val, doc_text))
}

fn require_attr_spec(value: Value<'_>) -> Result<AttrSpec> {
    value
        .downcast_ref::<AttrSpec>()
        .cloned()
        .ok_or_else(|| anyhow!("expected attrs.* specification, got '{}'", value.get_type()))
}

fn unpack_provider_refs(value: NoneOr<Value<'_>>) -> Result<Vec<ProviderRef>> {
    let NoneOr::Other(raw) = value else {
        return Ok(Vec::new());
    };
    let list = ListRef::from_value(raw)
        .ok_or_else(|| anyhow!("providers constraint expects a list of provider types"))?;
    let mut refs = Vec::with_capacity(list.len());
    for entry in list.iter() {
        let prov = entry
            .downcast_ref::<ProviderType>()
            .ok_or_else(|| anyhow!("providers constraint entry must be a provider type"))?;
        refs.push(ProviderRef::from_slot(prov.id.clone()));
    }
    Ok(refs)
}

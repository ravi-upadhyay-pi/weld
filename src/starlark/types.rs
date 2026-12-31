use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use parking_lot::Mutex;
use starlark::any::ProvidesStaticType;
use starlark::collections::SmallMap;
use starlark::eval::Arguments;
use starlark::eval::Evaluator;
use starlark::values::AllocFrozenValue;
use starlark::values::AllocValue;
use starlark::values::Freeze;
use starlark::values::Freezer;
use starlark::values::FrozenHeap;
use starlark::values::FrozenHeapRef;
use starlark::values::FrozenValue;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::StarlarkValue;
use starlark::values::Trace;
use starlark::values::Tracer;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;
use starlark::values::structs::AllocStruct;
use starlark::values::tuple::UnpackTuple;

use crate::model::CanonicalProviderId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ProviderValue;
use crate::model::RawAttrValue;
use crate::model::RuleId;
use crate::model::SelectExpr;
use crate::model::TSet;
use crate::model::TSetNode;
use crate::starlark::actions_api::StarlarkArtifact;
use crate::starlark::value_conv::append_cmd_arg;
use crate::starlark::value_conv::concat_raw_values;
use crate::starlark::value_conv::parse_traversal_order;
use crate::starlark::value_conv::project_tset_args;
use crate::starlark::value_conv::project_tset_json;
use crate::starlark::value_conv::provider_value_to_starlark;
use crate::starlark::value_conv::starlark_to_provider_value;
use crate::starlark::value_conv::starlark_to_raw_attr;

/// Schema descriptor for a declared rule attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttrKind {
    Bool,
    String,
    Int,
    Enum(Vec<String>),
    Source { allow_directory: bool },
    Dep { providers: Vec<CanonicalProviderId> },
    ExecDep { providers: Vec<CanonicalProviderId> },
    ToolchainDep { providers: Vec<CanonicalProviderId> },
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

/// Declarative Starlark rule returned by `rule(impl, attrs = ...)`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct RuleValue {
    pub id: Arc<OnceLock<RuleId>>,
    pub impl_fn: Arc<FrozenFuncHolder>,
    pub attrs: BTreeMap<String, AttrSpec>,
    pub doc: String,
    pub is_test: bool,
    pub is_toolchain: bool,
}

/// Opaque frozen holder allowing a rule implementation function to be invoked across modules.
#[derive(Debug, Default)]
pub struct FrozenFuncHolder {
    pub frozen_value: OnceLock<FrozenValue>,
    pub frozen_heap: OnceLock<FrozenHeapRef>,
}

/// Optional field metadata returned by `provider_field(...)`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct ProviderFieldSpec {
    pub default: Option<ProviderValue>,
    pub has_default: bool,
    pub doc: String,
}

/// Canonical Starlark provider type returned by `provider(...)`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct ProviderType {
    pub id: Arc<OnceLock<CanonicalProviderId>>,
    pub doc: String,
    pub fields: Vec<String>,
    pub defaults: BTreeMap<String, ProviderValue>,
}

/// Instantiated provider value carrying its canonical identity and field map.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct ProviderInstance {
    pub type_id: Arc<OnceLock<CanonicalProviderId>>,
    pub fields: BTreeMap<String, ProviderValue>,
}

/// Conditional attribute selector (`select({...})`) supporting `+` concatenation.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct SelectValue {
    pub raw: RawAttrValue,
}

/// Builder type returned by `transitive_set(args_projections = ..., json_projections = ...)`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct TSetType {
    pub args_projections: BTreeMap<String, Arc<FrozenFuncHolder>>,
    pub json_projections: BTreeMap<String, Arc<FrozenFuncHolder>>,
}

/// Evaluated deduplicated transitive set DAG exposed to Starlark.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct TSetValue {
    pub data: TSet,
}

/// Declarative command-line argument builder supporting `.add`, `.hidden`, `.relative_to`, `.absolute_suffix`.
#[derive(Debug, ProvidesStaticType, NoSerialize)]
pub struct CmdArgsValue {
    pub spec: Mutex<CmdArgsSpec>,
}

impl Clone for CmdArgsValue {
    fn clone(&self) -> Self {
        Self::from_spec(self.to_spec())
    }
}

/// Namespace object returned by `json` global (`encode`, `decode`).
#[derive(Debug, Clone, Copy, ProvidesStaticType, NoSerialize)]
pub struct JsonNamespace;

/// Namespace object returned by `attrs` global.
#[derive(Debug, Clone, Copy, ProvidesStaticType, NoSerialize)]
pub struct AttrsNamespace;

unsafe impl Send for FrozenFuncHolder {}
unsafe impl Sync for FrozenFuncHolder {}

impl FrozenFuncHolder {
    /// Stores the resolved frozen callable and keeps its owning heap alive.
    pub fn bind(&self, value: FrozenValue, heap_ref: FrozenHeapRef) {
        let _ = self.frozen_value.set(value);
        let _ = self.frozen_heap.set(heap_ref);
    }

    /// Invokes the frozen Starlark callable on `eval` with positional arguments.
    pub fn call<'v>(
        &self,
        eval: &mut Evaluator<'v, '_, '_>,
        args: &[Value<'v>],
    ) -> starlark::Result<Value<'v>> {
        let func = self.frozen_value.get().ok_or_else(|| {
            starlark::Error::new_other(anyhow!("frozen callable was never bound"))
        })?;
        eval.eval_function(func.to_value(), args, &[])
    }
}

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

impl RuleValue {
    /// Stamps the canonical `RuleId` onto this rule if not yet stamped.
    pub fn stamp_id(&self, rule_id: RuleId) {
        let _ = self.id.set(rule_id);
    }

    /// Returns the stamped canonical `RuleId`.
    pub fn canonical_id(&self) -> Result<RuleId> {
        self.id
            .get()
            .cloned()
            .ok_or_else(|| anyhow!("rule must be assigned to a top-level name in a .bzl file"))
    }
}

impl ProviderType {
    /// Builds a built-in provider type with a pre-stamped canonical ID.
    pub fn builtin(
        id: CanonicalProviderId,
        fields: &[&str],
        defaults: BTreeMap<String, ProviderValue>,
    ) -> Self {
        let slot = Arc::new(OnceLock::new());
        let _ = slot.set(id);
        Self {
            id: slot,
            doc: String::new(),
            fields: fields.iter().map(|name| (*name).to_string()).collect(),
            defaults,
        }
    }

    /// Stamps the canonical provider ID onto this type if not yet stamped.
    pub fn stamp_id(&self, provider_id: CanonicalProviderId) {
        let _ = self.id.set(provider_id);
    }

    /// Returns the stamped canonical provider ID.
    pub fn canonical_id(&self) -> Result<CanonicalProviderId> {
        self.id
            .get()
            .cloned()
            .ok_or_else(|| anyhow!("provider must be assigned to a top-level name in a .bzl file"))
    }
}

impl ProviderInstance {
    /// Creates a provider instance bound to an explicit canonical ID.
    pub fn from_id(id: CanonicalProviderId, fields: BTreeMap<String, ProviderValue>) -> Self {
        let slot = Arc::new(OnceLock::new());
        let _ = slot.set(id);
        Self {
            type_id: slot,
            fields,
        }
    }

    /// Returns the canonical ID of this provider instance.
    pub fn id(&self) -> Result<CanonicalProviderId> {
        self.type_id
            .get()
            .cloned()
            .ok_or_else(|| anyhow!("provider instance has no canonical provider id"))
    }
}

impl SelectValue {
    /// Wraps a `SelectExpr` as a `SelectValue`.
    pub fn from_expr(expr: SelectExpr) -> Self {
        Self {
            raw: RawAttrValue::Select(expr),
        }
    }

    /// Wraps a `RawAttrValue::Concat` list as a `SelectValue`.
    pub fn from_concat(parts: Vec<RawAttrValue>) -> Self {
        Self {
            raw: RawAttrValue::Concat(parts),
        }
    }

    /// Returns the underlying `RawAttrValue`.
    pub fn to_raw_attr(&self) -> RawAttrValue {
        self.raw.clone()
    }
}

impl TSetValue {
    /// Wraps a `TSet` DAG as a Starlark value.
    pub fn new(data: TSet) -> Self {
        Self { data }
    }
}

impl CmdArgsValue {
    /// Creates a `CmdArgsValue` from an existing `CmdArgsSpec`.
    pub fn from_spec(spec: CmdArgsSpec) -> Self {
        Self {
            spec: Mutex::new(spec),
        }
    }

    /// Clones the current `CmdArgsSpec`.
    pub fn to_spec(&self) -> CmdArgsSpec {
        self.spec.lock().clone()
    }
}

impl Display for AttrSpec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "attr({:?})", self.kind)
    }
}

impl Display for RuleValue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.id.get() {
            Some(id) => write!(f, "rule({}//{}:{})", id.repo, id.bzl_path, id.name),
            None => f.write_str("rule(<anonymous>)"),
        }
    }
}

impl Display for ProviderFieldSpec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("provider_field")
    }
}

impl Display for ProviderType {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.id.get() {
            Some(id) => write!(f, "provider({id})"),
            None => f.write_str("provider(<anonymous>)"),
        }
    }
}

impl Display for ProviderInstance {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.type_id.get() {
            Some(id) => write!(f, "{id}({:?})", self.fields),
            None => write!(f, "provider_instance({:?})", self.fields),
        }
    }
}

impl Display for SelectValue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "select({:?})", self.raw)
    }
}

impl Display for TSetType {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("transitive_set_type")
    }
}

impl Display for TSetValue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "tset({})", self.data.root_id)
    }
}

impl Display for CmdArgsValue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "cmd_args({:?})", self.spec.lock().parts)
    }
}

impl Display for JsonNamespace {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("json")
    }
}

impl Display for AttrsNamespace {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("attrs")
    }
}

#[starlark_value(type = "attr_spec")]
impl<'v> StarlarkValue<'v> for AttrSpec {}

#[starlark_value(type = "rule")]
impl<'v> StarlarkValue<'v> for RuleValue {
    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        crate::starlark::eval::invoke_rule_decl(self, args, eval)
    }
}

#[starlark_value(type = "provider_field")]
impl<'v> StarlarkValue<'v> for ProviderFieldSpec {}

#[starlark_value(type = "provider_type")]
impl<'v> StarlarkValue<'v> for ProviderType {
    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let map = args.names_map()?;
        let mut fields = self.defaults.clone();
        for (name, val) in map {
            let key = name.as_str();
            if !self.fields.is_empty() && !self.fields.iter().any(|allowed| allowed == key) {
                return Err(starlark::Error::new_other(anyhow!(
                    "unexpected field '{key}' for {self}"
                )));
            }
            let converted = starlark_to_provider_value(val).map_err(starlark::Error::new_other)?;
            fields.insert(key.to_string(), converted);
        }
        for required in &self.fields {
            if !fields.contains_key(required) {
                fields.insert(required.clone(), ProviderValue::None);
            }
        }
        normalize_builtin_provider_fields(self, &mut fields).map_err(starlark::Error::new_other)?;
        Ok(eval.heap().alloc(ProviderInstance {
            type_id: self.id.clone(),
            fields,
        }))
    }
}

#[starlark_value(type = "provider")]
impl<'v> StarlarkValue<'v> for ProviderInstance {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        self.fields
            .get(attribute)
            .map(|val| provider_value_to_starlark(val, heap))
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        self.fields.contains_key(attribute)
    }

    fn dir_attr(&self) -> Vec<String> {
        self.fields.keys().cloned().collect()
    }
}

#[starlark_value(type = "select")]
impl<'v> StarlarkValue<'v> for SelectValue {
    fn add(&self, rhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        let right = starlark_to_raw_attr(rhs).map_err(starlark::Error::new_other);
        match right {
            Ok(val) => Some(Ok(heap.alloc(SelectValue {
                raw: concat_raw_values(self.raw.clone(), val),
            }))),
            Err(err) => Some(Err(err)),
        }
    }

    fn radd(&self, lhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        let left = starlark_to_raw_attr(lhs).map_err(starlark::Error::new_other);
        match left {
            Ok(val) => Some(Ok(heap.alloc(SelectValue {
                raw: concat_raw_values(val, self.raw.clone()),
            }))),
            Err(err) => Some(Err(err)),
        }
    }
}

#[starlark_value(type = "transitive_set_type")]
impl<'v> StarlarkValue<'v> for TSetType {}

#[starlark_value(type = "transitive_set")]
impl<'v> StarlarkValue<'v> for TSetValue {
    fn get_methods() -> Option<&'static starlark::environment::Methods> {
        static RES: starlark::environment::MethodsStatic =
            starlark::environment::MethodsStatic::new("transitive_set", tset_methods);
        Some(RES.methods())
    }
}

#[starlark_value(type = "cmd_args")]
impl<'v> StarlarkValue<'v> for CmdArgsValue {
    fn get_methods() -> Option<&'static starlark::environment::Methods> {
        static RES: starlark::environment::MethodsStatic =
            starlark::environment::MethodsStatic::new("cmd_args", cmd_args_methods);
        Some(RES.methods())
    }
}

#[starlark_value(type = "json_namespace")]
impl<'v> StarlarkValue<'v> for JsonNamespace {
    fn get_methods() -> Option<&'static starlark::environment::Methods> {
        static RES: starlark::environment::MethodsStatic =
            starlark::environment::MethodsStatic::new("json_namespace", json_methods);
        Some(RES.methods())
    }
}

#[starlark_value(type = "attrs_namespace")]
impl<'v> StarlarkValue<'v> for AttrsNamespace {
    fn get_methods() -> Option<&'static starlark::environment::Methods> {
        static RES: starlark::environment::MethodsStatic =
            starlark::environment::MethodsStatic::new("attrs_namespace", attrs_methods);
        Some(RES.methods())
    }
}

macro_rules! impl_simple_alloc {
    ($($ty:ty),* $(,)?) => {
        $(
            impl allocative::Allocative for $ty {
                fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
                    visitor.visit_simple_sized::<Self>();
                }
            }
            impl AllocFrozenValue for $ty {
                fn alloc_frozen_value(self, heap: &FrozenHeap) -> FrozenValue {
                    heap.alloc_simple(self)
                }
            }
            impl<'v> AllocValue<'v> for $ty {
                fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
                    heap.alloc_simple(self)
                }
            }
            impl Freeze for $ty {
                type Frozen = Self;
                fn freeze(self, _freezer: &Freezer) -> starlark::values::FreezeResult<Self> {
                    Ok(self)
                }
            }
            unsafe impl<'v> Trace<'v> for $ty {
                fn trace(&mut self, _tracer: &Tracer<'v>) {}
            }
        )*
    };
}

impl_simple_alloc!(
    AttrSpec,
    RuleValue,
    ProviderFieldSpec,
    ProviderType,
    ProviderInstance,
    SelectValue,
    TSetType,
    TSetValue,
    CmdArgsValue,
    JsonNamespace,
    AttrsNamespace,
);

#[starlark::starlark_module]
fn tset_methods(builder: &mut starlark::environment::MethodsBuilder) {
    fn traverse<'v>(
        this: Value<'v>,
        #[starlark(default = "preorder")] ordering: &str,
        heap: Heap<'v>,
    ) -> starlark::Result<Vec<Value<'v>>> {
        let tset = this.downcast_ref::<TSetValue>().expect("receiver is tset");
        let order = parse_traversal_order(ordering).map_err(starlark::Error::new_other)?;
        let mut out = Vec::new();
        for (_, node) in tset.data.traverse(order) {
            if let Some(val) = &node.value {
                out.push(provider_value_to_starlark(val, heap));
            }
        }
        Ok(out)
    }

    fn project_as_args<'v>(
        this: Value<'v>,
        name: &str,
        #[starlark(default = "preorder")] ordering: &str,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let tset = this.downcast_ref::<TSetValue>().expect("receiver is tset");
        let order = parse_traversal_order(ordering).map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(CmdArgsValue::from_spec(project_tset_args(
            &tset.data, name, order,
        ))))
    }

    fn project_as_json<'v>(
        this: Value<'v>,
        name: &str,
        #[starlark(default = "preorder")] ordering: &str,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let tset = this.downcast_ref::<TSetValue>().expect("receiver is tset");
        let order = parse_traversal_order(ordering).map_err(starlark::Error::new_other)?;
        let values: Vec<Value<'v>> = project_tset_json(&tset.data, name, order)
            .into_iter()
            .map(|val| crate::starlark::value_conv::json_to_starlark(&val, heap))
            .collect();
        Ok(heap.alloc(values))
    }
}

#[starlark::starlark_module]
fn cmd_args_methods(builder: &mut starlark::environment::MethodsBuilder) {
    fn add<'v>(
        this: Value<'v>,
        #[starlark(args)] items: UnpackTuple<Value<'v>>,
    ) -> starlark::Result<Value<'v>> {
        let cmd = this
            .downcast_ref::<CmdArgsValue>()
            .expect("receiver is cmd_args");
        let mut spec = cmd.spec.lock();
        for item in items.items {
            append_cmd_arg(item, &mut spec.parts).map_err(starlark::Error::new_other)?;
        }
        drop(spec);
        Ok(this)
    }

    fn hidden<'v>(
        this: Value<'v>,
        #[starlark(args)] items: UnpackTuple<Value<'v>>,
    ) -> starlark::Result<Value<'v>> {
        let cmd = this
            .downcast_ref::<CmdArgsValue>()
            .expect("receiver is cmd_args");
        let mut spec = cmd.spec.lock();
        for item in items.items {
            collect_hidden_artifacts(item, &mut spec.hidden).map_err(starlark::Error::new_other)?;
        }
        drop(spec);
        Ok(this)
    }

    fn relative_to<'v>(this: Value<'v>, dir: Value<'v>) -> starlark::Result<Value<'v>> {
        let cmd = this
            .downcast_ref::<CmdArgsValue>()
            .expect("receiver is cmd_args");
        let base = if let Some(text) = dir.unpack_str() {
            text.to_string()
        } else if let Some(art) = dir.downcast_ref::<StarlarkArtifact>() {
            art.id.canonical_rel_path()
        } else {
            return Err(starlark::Error::new_other(anyhow!(
                "relative_to expects string or artifact"
            )));
        };
        cmd.spec.lock().relative_to = Some(base);
        Ok(this)
    }

    fn absolute_suffix<'v>(
        this: Value<'v>,
        suffix: &str,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let cmd = this
            .downcast_ref::<CmdArgsValue>()
            .expect("receiver is cmd_args");
        let mut spec = cmd.spec.lock().clone();
        spec.absolute = true;
        if !suffix.is_empty() {
            spec.parts.push(CmdArgPart::Literal(suffix.to_string()));
        }
        Ok(heap.alloc(CmdArgsValue::from_spec(spec)))
    }
}

#[starlark::starlark_module]
fn json_methods(builder: &mut starlark::environment::MethodsBuilder) {
    fn encode(#[starlark(this)] _this: Value<'_>, value: Value<'_>) -> starlark::Result<String> {
        let mut unused_inputs = Vec::new();
        let encoded = crate::starlark::value_conv::starlark_to_json(value, &mut unused_inputs)
            .map_err(starlark::Error::new_other)?;
        serde_json::to_string(&encoded).map_err(starlark::Error::new_other)
    }

    fn decode<'v>(
        #[starlark(this)] _this: Value<'v>,
        raw: &str,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let parsed: serde_json::Value =
            serde_json::from_str(raw).map_err(starlark::Error::new_other)?;
        Ok(crate::starlark::value_conv::json_to_starlark(&parsed, heap))
    }
}

#[starlark::starlark_module]
fn attrs_methods(builder: &mut starlark::environment::MethodsBuilder) {
    fn bool(
        #[starlark(this)] _this: Value<'_>,
        default: Option<bool>,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<AttrSpec> {
        Ok(match default {
            Some(flag) => {
                AttrSpec::with_default(AttrKind::Bool, RawAttrValue::Bool(flag), doc.to_string())
            }
            None => AttrSpec::required(AttrKind::Bool, doc.to_string()),
        })
    }

    fn string(
        #[starlark(this)] _this: Value<'_>,
        default: Option<String>,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<AttrSpec> {
        Ok(match default {
            Some(text) => {
                AttrSpec::with_default(AttrKind::String, RawAttrValue::Str(text), doc.to_string())
            }
            None => AttrSpec::required(AttrKind::String, doc.to_string()),
        })
    }

    fn int(
        #[starlark(this)] _this: Value<'_>,
        default: Option<i64>,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<AttrSpec> {
        Ok(match default {
            Some(num) => {
                AttrSpec::with_default(AttrKind::Int, RawAttrValue::Int(num), doc.to_string())
            }
            None => AttrSpec::required(AttrKind::Int, doc.to_string()),
        })
    }

    fn r#enum(
        #[starlark(this)] _this: Value<'_>,
        variants: Value<'_>,
        default: Option<String>,
        #[starlark(default = "")] doc: &str,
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
        Ok(match default {
            Some(val) => AttrSpec::with_default(
                AttrKind::Enum(items),
                RawAttrValue::Str(val),
                doc.to_string(),
            ),
            None => AttrSpec::required(AttrKind::Enum(items), doc.to_string()),
        })
    }

    fn source(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(default = false)] allow_directory: bool,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<AttrSpec> {
        Ok(AttrSpec::required(
            AttrKind::Source { allow_directory },
            doc.to_string(),
        ))
    }

    fn dep(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(default = NoneType)] providers: Value<'_>,
        default: Option<String>,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<AttrSpec> {
        let provs = unpack_provider_ids(providers).map_err(starlark::Error::new_other)?;
        Ok(match default {
            Some(label) => AttrSpec::with_default(
                AttrKind::Dep { providers: provs },
                RawAttrValue::Str(label),
                doc.to_string(),
            ),
            None => AttrSpec::required(AttrKind::Dep { providers: provs }, doc.to_string()),
        })
    }

    fn exec_dep(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(default = NoneType)] providers: Value<'_>,
        default: Option<String>,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<AttrSpec> {
        let provs = unpack_provider_ids(providers).map_err(starlark::Error::new_other)?;
        Ok(match default {
            Some(label) => AttrSpec::with_default(
                AttrKind::ExecDep { providers: provs },
                RawAttrValue::Str(label),
                doc.to_string(),
            ),
            None => AttrSpec::required(AttrKind::ExecDep { providers: provs }, doc.to_string()),
        })
    }

    fn toolchain_dep(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(default = NoneType)] providers: Value<'_>,
        default: Option<String>,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<AttrSpec> {
        let provs = unpack_provider_ids(providers).map_err(starlark::Error::new_other)?;
        Ok(match default {
            Some(label) => AttrSpec::with_default(
                AttrKind::ToolchainDep { providers: provs },
                RawAttrValue::Str(label),
                doc.to_string(),
            ),
            None => {
                AttrSpec::required(AttrKind::ToolchainDep { providers: provs }, doc.to_string())
            }
        })
    }

    fn list(
        #[starlark(this)] _this: Value<'_>,
        inner: Value<'_>,
        #[starlark(default = NoneType)] default: Value<'_>,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<AttrSpec> {
        let inner_spec = require_attr_spec(inner).map_err(starlark::Error::new_other)?;
        let kind = AttrKind::List(Box::new(inner_spec.kind));
        if default.is_none() {
            return Ok(AttrSpec::required(kind, doc.to_string()));
        }
        let val = starlark_to_raw_attr(default).map_err(starlark::Error::new_other)?;
        Ok(AttrSpec::with_default(kind, val, doc.to_string()))
    }

    fn dict(
        #[starlark(this)] _this: Value<'_>,
        key: Value<'_>,
        value: Value<'_>,
        #[starlark(default = NoneType)] default: Value<'_>,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<AttrSpec> {
        let key_spec = require_attr_spec(key).map_err(starlark::Error::new_other)?;
        let val_spec = require_attr_spec(value).map_err(starlark::Error::new_other)?;
        let kind = AttrKind::Dict(Box::new(key_spec.kind), Box::new(val_spec.kind));
        if default.is_none() {
            return Ok(AttrSpec::required(kind, doc.to_string()));
        }
        let val = starlark_to_raw_attr(default).map_err(starlark::Error::new_other)?;
        Ok(AttrSpec::with_default(kind, val, doc.to_string()))
    }

    fn option(
        #[starlark(this)] _this: Value<'_>,
        inner: Value<'_>,
        #[starlark(default = NoneType)] default: Value<'_>,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<AttrSpec> {
        let inner_spec = require_attr_spec(inner).map_err(starlark::Error::new_other)?;
        let kind = AttrKind::Option(Box::new(inner_spec.kind));
        let val = starlark_to_raw_attr(default).map_err(starlark::Error::new_other)?;
        Ok(AttrSpec::with_default(kind, val, doc.to_string()))
    }

    fn one_of(
        #[starlark(this)] _this: Value<'_>,
        #[starlark(args)] inners: UnpackTuple<Value<'_>>,
        #[starlark(default = NoneType)] default: Value<'_>,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<AttrSpec> {
        let mut kinds = Vec::with_capacity(inners.items.len());
        for inner in inners.items {
            kinds.push(
                require_attr_spec(inner)
                    .map_err(starlark::Error::new_other)?
                    .kind,
            );
        }
        let kind = AttrKind::OneOf(kinds);
        if default.is_none() {
            return Ok(AttrSpec::required(kind, doc.to_string()));
        }
        let val = starlark_to_raw_attr(default).map_err(starlark::Error::new_other)?;
        Ok(AttrSpec::with_default(kind, val, doc.to_string()))
    }

    fn arg(
        #[starlark(this)] _this: Value<'_>,
        default: Option<String>,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<AttrSpec> {
        Ok(match default {
            Some(text) => {
                AttrSpec::with_default(AttrKind::Arg, RawAttrValue::Str(text), doc.to_string())
            }
            None => AttrSpec::required(AttrKind::Arg, doc.to_string()),
        })
    }

    fn named_set(
        #[starlark(this)] _this: Value<'_>,
        inner: Value<'_>,
        #[starlark(default = NoneType)] default: Value<'_>,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<AttrSpec> {
        let inner_spec = require_attr_spec(inner).map_err(starlark::Error::new_other)?;
        let kind = AttrKind::NamedSet(Box::new(inner_spec.kind));
        if default.is_none() {
            return Ok(AttrSpec::required(kind, doc.to_string()));
        }
        let val = starlark_to_raw_attr(default).map_err(starlark::Error::new_other)?;
        Ok(AttrSpec::with_default(kind, val, doc.to_string()))
    }
}

/// Constructs a `TSetNode` and merges direct child `TSet` DAGs into a deduplicated `TSet`.
pub fn build_tset_node<'v>(
    tset_type: &TSetType,
    value: Option<Value<'v>>,
    children: Vec<Value<'v>>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> Result<TSet> {
    let mut nodes: BTreeMap<String, TSetNode> = BTreeMap::new();
    let mut deps = Vec::with_capacity(children.len());
    for child in children {
        let Some(child_tset) = child.downcast_ref::<TSetValue>() else {
            bail!("tset children must be transitive_set values");
        };
        deps.push(child_tset.data.root_id.clone());
        for (id, node) in &child_tset.data.nodes {
            nodes.entry(id.clone()).or_insert_with(|| node.clone());
        }
    }
    let mut args_projections = BTreeMap::new();
    let mut json_projections = BTreeMap::new();
    let stored_value = match value {
        Some(val) => {
            for (name, func) in &tset_type.args_projections {
                let projected = func.call(eval, &[val]).map_err(|err| anyhow!("{err}"))?;
                let spec = value_to_cmd_args_spec(projected)?;
                args_projections.insert(name.clone(), spec);
            }
            for (name, func) in &tset_type.json_projections {
                let projected = func.call(eval, &[val]).map_err(|err| anyhow!("{err}"))?;
                let mut unused = Vec::new();
                json_projections.insert(
                    name.clone(),
                    crate::starlark::value_conv::starlark_to_json(projected, &mut unused)?,
                );
            }
            Some(Box::new(starlark_to_provider_value(val)?))
        }
        None => None,
    };
    let node = TSetNode {
        value: stored_value,
        deps,
        args_projections,
        json_projections,
    };
    let digest = crate::fs_util::sha256_bytes(&serde_json::to_vec(&node)?);
    nodes.entry(digest.clone()).or_insert(node);
    Ok(TSet {
        root_id: digest,
        nodes,
    })
}

/// Converts a `CmdArgsValue`, string, artifact, or list into a `CmdArgsSpec`.
pub fn value_to_cmd_args_spec(value: Value<'_>) -> Result<CmdArgsSpec> {
    if let Some(cmd) = value.downcast_ref::<CmdArgsValue>() {
        return Ok(cmd.to_spec());
    }
    let mut parts = Vec::new();
    append_cmd_arg(value, &mut parts)?;
    Ok(CmdArgsSpec {
        parts,
        ..CmdArgsSpec::default()
    })
}

/// Captures a callable value onto the active module so freezing binds it together with its closures.
pub fn capture_callable<'v>(
    value: Value<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> Result<Arc<FrozenFuncHolder>> {
    if let Some(frozen) = value.unpack_frozen() {
        let holder = Arc::new(FrozenFuncHolder::default());
        let _ = holder.frozen_value.set(frozen);
        return Ok(holder);
    }
    let extra = crate::starlark::eval::require_eval_extra(eval).map_err(|err| anyhow!("{err}"))?;
    let holder = Arc::new(FrozenFuncHolder::default());
    let slot_name = extra.register_pending_callable(holder.clone());
    eval.module().set(&slot_name, value);
    Ok(holder)
}

/// Allocates a `struct(...)` holding host OS and CPU boolean flags.
pub fn alloc_host_info_struct<'v>(host: crate::config::HostInfo, heap: Heap<'v>) -> Value<'v> {
    let os_struct = heap.alloc(AllocStruct([
        (
            "is_linux",
            Value::new_bool(host.os == crate::config::Os::Linux),
        ),
        (
            "is_macos",
            Value::new_bool(host.os == crate::config::Os::MacOs),
        ),
        (
            "is_windows",
            Value::new_bool(host.os == crate::config::Os::Windows),
        ),
    ]));
    let arch_struct = heap.alloc(AllocStruct([
        (
            "is_x86_64",
            Value::new_bool(host.arch == crate::config::Arch::X86_64),
        ),
        (
            "is_aarch64",
            Value::new_bool(host.arch == crate::config::Arch::Aarch64),
        ),
    ]));
    heap.alloc(AllocStruct([("os", os_struct), ("arch", arch_struct)]))
}

/// Extracts a `SmallMap<String, Value>` from a Starlark dict argument.
pub fn unpack_string_dict<'v>(
    value: Value<'v>,
    context: &str,
) -> Result<SmallMap<String, Value<'v>>> {
    let dict = DictRef::from_value(value).ok_or_else(|| anyhow!("{context} expects a dict"))?;
    let mut out = SmallMap::with_capacity(dict.len());
    for (key, val) in dict.iter() {
        let key_str = key
            .unpack_str()
            .ok_or_else(|| anyhow!("{context} key must be a string"))?;
        out.insert(key_str.to_string(), val);
    }
    Ok(out)
}

fn require_attr_spec(value: Value<'_>) -> Result<AttrSpec> {
    value
        .downcast_ref::<AttrSpec>()
        .cloned()
        .ok_or_else(|| anyhow!("expected attrs.* specification, got '{}'", value.get_type()))
}

fn unpack_provider_ids(value: Value<'_>) -> Result<Vec<CanonicalProviderId>> {
    if value.is_none() {
        return Ok(Vec::new());
    }
    let list = ListRef::from_value(value)
        .ok_or_else(|| anyhow!("providers constraint expects a list of provider types"))?;
    let mut ids = Vec::with_capacity(list.len());
    for entry in list.iter() {
        let prov = entry
            .downcast_ref::<ProviderType>()
            .ok_or_else(|| anyhow!("providers constraint entry must be a provider type"))?;
        ids.push(prov.canonical_id()?);
    }
    Ok(ids)
}

fn collect_hidden_artifacts(
    value: Value<'_>,
    out: &mut Vec<crate::model::ArtifactId>,
) -> Result<()> {
    if let Some(artifact) = value.downcast_ref::<StarlarkArtifact>() {
        out.push(artifact.id.clone());
        return Ok(());
    }
    if let Some(list) = ListRef::from_value(value) {
        for item in list.iter() {
            collect_hidden_artifacts(item, out)?;
        }
        return Ok(());
    }
    bail!(
        "cmd_args.hidden expects artifact(s), got '{}'",
        value.get_type()
    )
}

fn normalize_builtin_provider_fields(
    provider: &ProviderType,
    fields: &mut BTreeMap<String, ProviderValue>,
) -> Result<()> {
    let Some(id) = provider.id.get() else {
        return Ok(());
    };
    if *id != CanonicalProviderId::default_info() {
        return Ok(());
    }
    let default_output = fields
        .get("default_output")
        .cloned()
        .unwrap_or(ProviderValue::None);
    let default_outputs = fields
        .get("default_outputs")
        .cloned()
        .unwrap_or(ProviderValue::None);
    match (&default_output, &default_outputs) {
        (ProviderValue::Artifact(art), ProviderValue::None) => {
            fields.insert(
                "default_outputs".to_string(),
                ProviderValue::List(vec![ProviderValue::Artifact(art.clone())]),
            );
        }
        (ProviderValue::Artifact(art), ProviderValue::List(items)) if items.is_empty() => {
            fields.insert(
                "default_outputs".to_string(),
                ProviderValue::List(vec![ProviderValue::Artifact(art.clone())]),
            );
        }
        (ProviderValue::None, ProviderValue::List(items)) if items.len() == 1 => {
            fields.insert("default_output".to_string(), items[0].clone());
        }
        (_, ProviderValue::None) => {
            fields.insert(
                "default_outputs".to_string(),
                ProviderValue::List(Vec::new()),
            );
        }
        _ => {}
    }
    if matches!(
        fields.get("other_outputs"),
        None | Some(ProviderValue::None)
    ) {
        fields.insert("other_outputs".to_string(), ProviderValue::List(Vec::new()));
    }
    if matches!(fields.get("sub_targets"), None | Some(ProviderValue::None)) {
        fields.insert(
            "sub_targets".to_string(),
            ProviderValue::Dict(BTreeMap::new()),
        );
    }
    Ok(())
}

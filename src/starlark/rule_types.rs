use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::Result;
use anyhow::anyhow;
use serde_json::Value as JsonValue;
use starlark::any::ProvidesStaticType;
use starlark::collections::SmallMap;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::eval::Arguments;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::FrozenHeapRef;
use starlark::values::FrozenValue;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::StarlarkValue;
use starlark::values::Value;
use starlark::values::dict::DictRef;
use starlark::values::starlark_value;
use starlark::values::structs::AllocStruct;

use crate::config::Arch;
use crate::config::HostInfo;
use crate::config::Os;
use crate::model::RawAttrValue;
use crate::model::RuleId;
use crate::model::SelectExpr;
use crate::starlark::attr_schema::AttrSpec;
use crate::starlark::conv_attr::concat_raw_values;
use crate::starlark::conv_attr::starlark_to_raw_attr;
use crate::starlark::conv_cmd_json::json_to_starlark;
use crate::starlark::conv_cmd_json::starlark_to_json;
use crate::starlark::eval::invoke_rule_decl;
use crate::starlark::eval::require_eval_extra;
use crate::starlark::impl_simple_alloc;

/// Declarative Starlark rule returned by `rule(impl, attrs = ...)`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct RuleValue {
    pub id: Arc<OnceLock<RuleId>>,
    pub impl_fn: Arc<FrozenFuncHolder>,
    pub attrs: BTreeMap<String, AttrSpec>,
    pub doc: String,
    pub is_test: bool,
    pub is_toolchain: bool,
    pub exec_compatible_with: Vec<String>,
}

/// Opaque frozen holder allowing a rule implementation function to be invoked across modules.
#[derive(Debug, Default)]
pub struct FrozenFuncHolder {
    pub frozen_value: OnceLock<FrozenValue>,
    pub frozen_heap: OnceLock<FrozenHeapRef>,
}

/// Conditional attribute selector (`select({...})`) supporting `+` concatenation.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct SelectValue {
    pub raw: RawAttrValue,
}

/// Namespace object returned by `json` global (`encode`, `decode`).
#[derive(Debug, Clone, Copy, ProvidesStaticType, NoSerialize)]
pub struct JsonNamespace;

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

impl SelectValue {
    /// Wraps a `SelectExpr` as a `SelectValue`.
    pub fn from_expr(expr: SelectExpr) -> Self {
        Self {
            raw: RawAttrValue::Select(expr),
        }
    }

    /// Returns the underlying `RawAttrValue`.
    pub fn to_raw_attr(&self) -> RawAttrValue {
        self.raw.clone()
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

impl Display for SelectValue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "select({:?})", self.raw)
    }
}

impl Display for JsonNamespace {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("json")
    }
}

#[starlark_value(type = "rule")]
impl<'v> StarlarkValue<'v> for RuleValue {
    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        invoke_rule_decl(self, args, eval)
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

#[starlark_value(type = "json_namespace")]
impl<'v> StarlarkValue<'v> for JsonNamespace {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("json_namespace", json_methods);
        Some(RES.methods())
    }
}

impl_simple_alloc!(RuleValue, SelectValue, JsonNamespace);

/// Captures a callable onto the active module so freezing binds it together with its owning heap.
pub fn capture_callable<'v>(
    value: Value<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> Result<Arc<FrozenFuncHolder>> {
    let extra = require_eval_extra(eval).map_err(|err| anyhow!("{err}"))?;
    let holder = Arc::new(FrozenFuncHolder::default());
    let slot_name = extra.register_pending_callable(holder.clone());
    eval.module().set(&slot_name, value);
    Ok(holder)
}

/// Allocates a `struct(...)` holding host OS and CPU boolean flags.
pub fn alloc_host_info_struct<'v>(host: HostInfo, heap: Heap<'v>) -> Value<'v> {
    let os_struct = heap.alloc(AllocStruct([
        ("is_linux", Value::new_bool(host.os == Os::Linux)),
        ("is_macos", Value::new_bool(host.os == Os::MacOs)),
        ("is_windows", Value::new_bool(host.os == Os::Windows)),
    ]));
    let arch_struct = heap.alloc(AllocStruct([
        ("is_x86_64", Value::new_bool(host.arch == Arch::X86_64)),
        ("is_aarch64", Value::new_bool(host.arch == Arch::Aarch64)),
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

#[starlark_module]
fn json_methods(builder: &mut MethodsBuilder) {
    fn encode<'v>(
        #[starlark(this)] _this: Value<'v>,
        value: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<String> {
        let extra = require_eval_extra(eval)?;
        let mut sink = Vec::new();
        let encoded = starlark_to_json(value, &mut sink, &|id| extra.resolve_tset_node(id))
            .map_err(starlark::Error::new_other)?;
        serde_json::to_string(&encoded).map_err(starlark::Error::new_other)
    }

    fn decode<'v>(
        #[starlark(this)] _this: Value<'v>,
        raw: &str,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let parsed: JsonValue = serde_json::from_str(raw).map_err(starlark::Error::new_other)?;
        Ok(json_to_starlark(&parsed, heap))
    }
}

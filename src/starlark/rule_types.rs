use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::Result;
use anyhow::anyhow;
use starlark::any::ProvidesStaticType;
use starlark::eval::Arguments;
use starlark::eval::Evaluator;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::OwnedFrozenValue;
use starlark::values::StarlarkValue;
use starlark::values::Value;
use starlark::values::starlark_value;

use crate::model::RawAttrValue;
use crate::model::RuleId;
use crate::model::SelectExpr;
use crate::starlark::attr_schema::AttrSpec;
use crate::starlark::conv_attr::concat_raw_values;
use crate::starlark::conv_attr::starlark_to_raw_attr;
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
    inner: OnceLock<OwnedFrozenValue>,
}

/// Conditional attribute selector (`select({...})`) supporting `+` concatenation.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct SelectValue {
    pub raw: RawAttrValue,
}

impl FrozenFuncHolder {
    /// Stores the resolved frozen callable together with its owning heap reference.
    pub fn bind(&self, value: OwnedFrozenValue) {
        let _ = self.inner.set(value);
    }

    /// Invokes the frozen Starlark callable on `eval` with positional arguments.
    pub fn call<'v>(
        &self,
        eval: &mut Evaluator<'v, '_, '_>,
        args: &[Value<'v>],
    ) -> starlark::Result<Value<'v>> {
        let owned = self.inner.get().ok_or_else(|| {
            starlark::Error::new_other(anyhow!("frozen callable was never bound"))
        })?;
        // Keep the owning frozen heap alive for the evaluator module's lifetime `'v`.
        eval.frozen_heap().add_reference(owned.owner());
        let func = owned
            .value()
            .unpack_frozen()
            .expect("OwnedFrozenValue always holds a FrozenValue")
            .to_value();
        eval.eval_function(func, args, &[])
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

    fn concat_with<'v>(
        &self,
        other: Value<'v>,
        heap: Heap<'v>,
        self_first: bool,
    ) -> Option<starlark::Result<Value<'v>>> {
        Some(
            starlark_to_raw_attr(other)
                .map_err(starlark::Error::new_other)
                .map(|val| {
                    let (left, right) = if self_first {
                        (self.raw.clone(), val)
                    } else {
                        (val, self.raw.clone())
                    };
                    heap.alloc(SelectValue {
                        raw: concat_raw_values(left, right),
                    })
                }),
        )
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
        self.concat_with(rhs, heap, true)
    }

    fn radd(&self, lhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        self.concat_with(lhs, heap, false)
    }
}

impl_simple_alloc!(RuleValue, SelectValue);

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

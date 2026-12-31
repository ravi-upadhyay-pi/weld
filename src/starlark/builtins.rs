use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::anyhow;
use starlark::any::ProvidesStaticType;
use starlark::collections::SmallMap;
use starlark::environment::GlobalsBuilder;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::StarlarkValue;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::list::UnpackList;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;
use starlark::values::structs::AllocStruct;
use starlark::values::tuple::UnpackTuple;

use crate::config::HostInfo;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgsSpec;
use crate::model::ProviderValue;
use crate::starlark::attr_schema::AttrSpec;
use crate::starlark::attr_schema::AttrsNamespace;
use crate::starlark::cmd_args::CmdArgsValue;
use crate::starlark::conv_attr::build_select_expr;
use crate::starlark::conv_attr::starlark_to_provider_value;
use crate::starlark::conv_attr::starlark_to_raw_attr;
use crate::starlark::conv_cmd_json::append_cmd_arg;
use crate::starlark::conv_cmd_json::collect_hidden_artifacts;
use crate::starlark::eval::require_eval_extra;
use crate::starlark::globals::lookup_prelude_rule;
use crate::starlark::globals::prelude_module;
use crate::starlark::impl_simple_alloc;
use crate::starlark::providers::ProviderFieldSpec;
use crate::starlark::providers::ProviderType;
use crate::starlark::providers::TSetType;
use crate::starlark::rule_types::JsonNamespace;
use crate::starlark::rule_types::RuleValue;
use crate::starlark::rule_types::SelectValue;
use crate::starlark::rule_types::alloc_host_info_struct;
use crate::starlark::rule_types::capture_callable;
use crate::starlark::rule_types::unpack_string_dict;

/// Namespace exposing prelude rules plus `glob`, `package_name`, `repo_name`, and config helpers.
#[derive(Debug, Clone, Copy, ProvidesStaticType, NoSerialize)]
pub struct NativeNamespace;

impl Display for NativeNamespace {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("native")
    }
}

#[starlark_value(type = "native_namespace")]
impl<'v> StarlarkValue<'v> for NativeNamespace {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        if attribute.starts_with('_') {
            return None;
        }
        lookup_prelude_rule(attribute).map(|rule| heap.alloc(rule))
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        !attribute.starts_with('_') && lookup_prelude_rule(attribute).is_some()
    }

    fn dir_attr(&self) -> Vec<String> {
        let mut names = Vec::new();
        for name in prelude_module().names() {
            let text = name.as_str();
            if !text.starts_with('_') && lookup_prelude_rule(text).is_some() {
                names.push(text.to_string());
            }
        }
        names
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("native_namespace", native_methods);
        Some(RES.methods())
    }
}

impl_simple_alloc!(NativeNamespace);

#[starlark_module]
fn native_methods(builder: &mut MethodsBuilder) {
    fn glob(
        #[starlark(this)] _this: Value<'_>,
        include: UnpackList<String>,
        #[starlark(default = UnpackList::default())] exclude: UnpackList<String>,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> starlark::Result<Vec<String>> {
        require_eval_extra(eval)?
            .run_glob(&include.items, &exclude.items)
            .map_err(starlark::Error::new_other)
    }

    fn package_name(
        #[starlark(this)] _this: Value<'_>,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> starlark::Result<String> {
        Ok(require_eval_extra(eval)?.package().to_string())
    }

    fn repo_name(
        #[starlark(this)] _this: Value<'_>,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> starlark::Result<String> {
        Ok(require_eval_extra(eval)?.display_repo_name().to_string())
    }

    fn read_config<'v>(
        #[starlark(this)] _this: Value<'v>,
        section: &str,
        key: &str,
        #[starlark(default = NoneType)] default: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        eval_read_config(section, key, default, eval)
    }

    fn read_root_config<'v>(
        #[starlark(this)] _this: Value<'v>,
        section: &str,
        key: &str,
        #[starlark(default = NoneType)] default: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        eval_read_config(section, key, default, eval)
    }
}

/// Registers Weld's built-in rule engine globals onto `builder`.
#[starlark_module]
pub fn register_weld_globals(builder: &mut GlobalsBuilder) {
    const attrs: AttrsNamespace = AttrsNamespace;
    const json: JsonNamespace = JsonNamespace;
    const native: NativeNamespace = NativeNamespace;

    #[allow(clippy::too_many_arguments)]
    fn rule<'v>(
        #[starlark(require = named)] r#impl: Value<'v>,
        #[starlark(require = named, default = NoneType)] attrs: Value<'v>,
        #[starlark(require = named, default = "")] doc: &str,
        #[starlark(require = named, default = false)] is_test: bool,
        #[starlark(require = named, default = false)] is_toolchain: bool,
        #[starlark(require = named, default = false)] is_toolchain_rule: bool,
        #[starlark(require = named, default = NoneType)] exec_compatible_with: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<RuleValue> {
        let mut attr_specs = BTreeMap::new();
        if !attrs.is_none() {
            let map =
                unpack_string_dict(attrs, "rule attrs").map_err(starlark::Error::new_other)?;
            for (name, val) in map {
                let spec = val.downcast_ref::<AttrSpec>().cloned().ok_or_else(|| {
                    starlark::Error::new_other(anyhow!(
                        "rule attribute '{name}' must be an attrs.* spec"
                    ))
                })?;
                attr_specs.insert(name, spec);
            }
        }
        let exec_compat = unpack_opt_string_list(exec_compatible_with, "exec_compatible_with")?;
        let frozen_impl = capture_callable(r#impl, eval).map_err(starlark::Error::new_other)?;
        Ok(RuleValue {
            id: Arc::new(OnceLock::new()),
            impl_fn: frozen_impl,
            attrs: attr_specs,
            doc: doc.to_string(),
            is_test,
            is_toolchain: is_toolchain || is_toolchain_rule,
            exec_compatible_with: exec_compat,
        })
    }

    fn provider(
        #[starlark(default = "")] doc: &str,
        #[starlark(default = NoneType)] fields: Value<'_>,
    ) -> starlark::Result<ProviderType> {
        let mut field_names = Vec::new();
        let mut defaults = BTreeMap::new();
        if !fields.is_none() {
            if let Some(list) = ListRef::from_value(fields) {
                for item in list.iter() {
                    let name = item.unpack_str().ok_or_else(|| {
                        starlark::Error::new_other(anyhow!("provider field name must be string"))
                    })?;
                    field_names.push(name.to_string());
                }
            } else if let Some(dict) = DictRef::from_value(fields) {
                for (key, spec) in dict.iter() {
                    let name = key.unpack_str().ok_or_else(|| {
                        starlark::Error::new_other(anyhow!("provider field name must be string"))
                    })?;
                    field_names.push(name.to_string());
                    if let Some(field_spec) = spec.downcast_ref::<ProviderFieldSpec>()
                        && field_spec.has_default
                        && let Some(val) = &field_spec.default
                    {
                        defaults.insert(name.to_string(), val.clone());
                    }
                }
            } else {
                return Err(starlark::Error::new_other(anyhow!(
                    "provider fields must be a list of strings or dict of provider_field()"
                )));
            }
        }
        Ok(ProviderType {
            id: Arc::new(OnceLock::new()),
            doc: doc.to_string(),
            fields: field_names,
            defaults,
        })
    }

    fn provider_field(
        #[starlark(default = NoneType)] _typ: Value<'_>,
        #[starlark(default = NoneType)] default: Value<'_>,
        #[starlark(default = "")] doc: &str,
    ) -> starlark::Result<ProviderFieldSpec> {
        if default.is_none() {
            return Ok(ProviderFieldSpec {
                default: None,
                has_default: false,
                doc: doc.to_string(),
            });
        }
        let converted = starlark_to_provider_value(default).map_err(starlark::Error::new_other)?;
        Ok(ProviderFieldSpec {
            default: Some(converted),
            has_default: true,
            doc: doc.to_string(),
        })
    }

    fn select(branches: Value<'_>) -> starlark::Result<SelectValue> {
        let dict = DictRef::from_value(branches)
            .ok_or_else(|| starlark::Error::new_other(anyhow!("select() expects a dict")))?;
        let mut parsed = Vec::with_capacity(dict.len());
        for (key, val) in dict.iter() {
            let cond = key.unpack_str().ok_or_else(|| {
                starlark::Error::new_other(anyhow!("select() condition key must be string"))
            })?;
            parsed.push((
                cond.to_string(),
                starlark_to_raw_attr(val).map_err(starlark::Error::new_other)?,
            ));
        }
        Ok(SelectValue::from_expr(build_select_expr(parsed)))
    }

    #[allow(clippy::too_many_arguments)]
    fn cmd_args(
        #[starlark(args)] items: UnpackTuple<Value<'_>>,
        delimiter: Option<String>,
        format: Option<String>,
        #[starlark(default = NoneType)] hidden: Value<'_>,
        prepend: Option<String>,
        relative_to: Option<String>,
        #[starlark(default = false)] absolute: bool,
    ) -> starlark::Result<CmdArgsValue> {
        let mut spec = CmdArgsSpec {
            delimiter,
            format,
            prepend,
            relative_to,
            absolute,
            ..CmdArgsSpec::default()
        };
        for item in items.items {
            append_cmd_arg(item, &mut spec.parts).map_err(starlark::Error::new_other)?;
        }
        if !hidden.is_none() {
            collect_hidden_artifacts(hidden, &mut spec.hidden)
                .map_err(starlark::Error::new_other)?;
        }
        Ok(CmdArgsValue::from_spec(spec))
    }

    fn transitive_set<'v>(
        #[starlark(default = NoneType)] args_projections: Value<'v>,
        #[starlark(default = NoneType)] json_projections: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<TSetType> {
        let mut args_map = BTreeMap::new();
        if !args_projections.is_none() {
            for (name, func) in unpack_string_dict(args_projections, "args_projections")
                .map_err(starlark::Error::new_other)?
            {
                args_map.insert(
                    name,
                    capture_callable(func, eval).map_err(starlark::Error::new_other)?,
                );
            }
        }
        let mut json_map = BTreeMap::new();
        if !json_projections.is_none() {
            for (name, func) in unpack_string_dict(json_projections, "json_projections")
                .map_err(starlark::Error::new_other)?
            {
                json_map.insert(
                    name,
                    capture_callable(func, eval).map_err(starlark::Error::new_other)?,
                );
            }
        }
        Ok(TSetType {
            args_projections: args_map,
            json_projections: json_map,
        })
    }

    fn host_info<'v>(heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        Ok(alloc_host_info_struct(HostInfo::detect(), heap))
    }

    fn read_config<'v>(
        section: &str,
        key: &str,
        #[starlark(default = NoneType)] default: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        eval_read_config(section, key, default, eval)
    }

    fn read_root_config<'v>(
        section: &str,
        key: &str,
        #[starlark(default = NoneType)] default: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        eval_read_config(section, key, default, eval)
    }

    fn r#struct<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        Ok(heap.alloc(AllocStruct(kwargs)))
    }

    fn package_name(eval: &mut Evaluator<'_, '_, '_>) -> starlark::Result<String> {
        Ok(require_eval_extra(eval)?.package().to_string())
    }

    fn repo_name(eval: &mut Evaluator<'_, '_, '_>) -> starlark::Result<String> {
        Ok(require_eval_extra(eval)?.display_repo_name().to_string())
    }

    fn glob(
        include: UnpackList<String>,
        #[starlark(default = UnpackList::default())] exclude: UnpackList<String>,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> starlark::Result<Vec<String>> {
        require_eval_extra(eval)?
            .run_glob(&include.items, &exclude.items)
            .map_err(starlark::Error::new_other)
    }

    fn ValidationSpec<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(require = named)] validation_result: Value<'v>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        Ok(heap.alloc(AllocStruct([
            ("name", heap.alloc(name)),
            ("validation_result", validation_result),
        ])))
    }
}

/// Registers all built-in provider constructors onto `builder`.
pub fn register_builtin_providers(builder: &mut GlobalsBuilder) {
    let mut default_defaults = BTreeMap::new();
    default_defaults.insert("default_output".to_string(), ProviderValue::None);
    default_defaults.insert(
        "default_outputs".to_string(),
        ProviderValue::List(Vec::new()),
    );
    default_defaults.insert("other_outputs".to_string(), ProviderValue::List(Vec::new()));
    default_defaults.insert(
        "sub_targets".to_string(),
        ProviderValue::Dict(BTreeMap::new()),
    );
    builder.set(
        "DefaultInfo",
        ProviderType::builtin(
            CanonicalProviderId::default_info(),
            &[
                "default_output",
                "default_outputs",
                "other_outputs",
                "sub_targets",
            ],
            default_defaults,
        ),
    );
    builder.set(
        "RunInfo",
        ProviderType::builtin(CanonicalProviderId::run_info(), &["args"], BTreeMap::new()),
    );
    let mut test_defaults = BTreeMap::new();
    test_defaults.insert("env".to_string(), ProviderValue::Dict(BTreeMap::new()));
    test_defaults.insert("cases".to_string(), ProviderValue::List(Vec::new()));
    test_defaults.insert("discover".to_string(), ProviderValue::Bool(false));
    test_defaults.insert("batch".to_string(), ProviderValue::Bool(false));
    test_defaults.insert(
        "run_from_project_root".to_string(),
        ProviderValue::Bool(false),
    );
    test_defaults.insert("type".to_string(), ProviderValue::Str("weld".to_string()));
    test_defaults.insert("suite_tests".to_string(), ProviderValue::List(Vec::new()));
    builder.set(
        "TestInfo",
        ProviderType::builtin(
            CanonicalProviderId::test_info(),
            &[
                "name",
                "command",
                "env",
                "cases",
                "discover",
                "batch",
                "run_from_project_root",
                "type",
                "suite_tests",
            ],
            test_defaults,
        ),
    );
    builder.set(
        "ValidationInfo",
        ProviderType::builtin(
            CanonicalProviderId::validation_info(),
            &["validations"],
            BTreeMap::new(),
        ),
    );
    builder.set(
        "ConstraintSettingInfo",
        ProviderType::builtin(
            CanonicalProviderId::constraint_setting_info(),
            &["label"],
            BTreeMap::new(),
        ),
    );
    builder.set(
        "ConstraintValueInfo",
        ProviderType::builtin(
            CanonicalProviderId::constraint_value_info(),
            &["label", "setting"],
            BTreeMap::new(),
        ),
    );
    builder.set(
        "ConfigSettingInfo",
        ProviderType::builtin(
            CanonicalProviderId::config_setting_info(),
            &["constraint_values", "values"],
            BTreeMap::new(),
        ),
    );
    builder.set(
        "PlatformInfo",
        ProviderType::builtin(
            CanonicalProviderId::platform_info(),
            &["constraints"],
            BTreeMap::new(),
        ),
    );
}

fn eval_read_config<'v>(
    section: &str,
    key: &str,
    default: Value<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let extra = require_eval_extra(eval)?;
    match extra.read_config(section, key) {
        Some(val) => Ok(eval.heap().alloc(val)),
        None => Ok(default),
    }
}

fn unpack_opt_string_list(value: Value<'_>, context: &str) -> starlark::Result<Vec<String>> {
    if value.is_none() {
        return Ok(Vec::new());
    }
    let list = ListRef::from_value(value).ok_or_else(|| {
        starlark::Error::new_other(anyhow!("{context} expects a list of strings"))
    })?;
    let mut out = Vec::with_capacity(list.len());
    for entry in list.iter() {
        let text = entry.unpack_str().ok_or_else(|| {
            starlark::Error::new_other(anyhow!("{context} entries must be strings"))
        })?;
        out.push(text.to_string());
    }
    Ok(out)
}

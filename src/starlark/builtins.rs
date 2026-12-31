use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::anyhow;
use starlark::environment::GlobalsBuilder;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::Heap;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::list::UnpackList;
use starlark::values::none::NoneType;
use starlark::values::structs::AllocStruct;
use starlark::values::tuple::UnpackTuple;

use crate::config::HostInfo;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgsSpec;
use crate::model::ProviderValue;
use crate::starlark::eval::require_eval_extra;
use crate::starlark::types::AttrSpec;
use crate::starlark::types::AttrsNamespace;
use crate::starlark::types::CmdArgsValue;
use crate::starlark::types::JsonNamespace;
use crate::starlark::types::ProviderFieldSpec;
use crate::starlark::types::ProviderType;
use crate::starlark::types::RuleValue;
use crate::starlark::types::SelectValue;
use crate::starlark::types::TSetType;
use crate::starlark::types::alloc_host_info_struct;
use crate::starlark::types::capture_callable;
use crate::starlark::types::unpack_string_dict;
use crate::starlark::value_conv::append_cmd_arg;
use crate::starlark::value_conv::build_select_expr;
use crate::starlark::value_conv::starlark_to_provider_value;
use crate::starlark::value_conv::starlark_to_raw_attr;

/// Registers Weld's built-in rule engine globals onto `builder`.
#[starlark_module]
pub fn register_weld_globals(builder: &mut GlobalsBuilder) {
    const attrs: AttrsNamespace = AttrsNamespace;
    const json: JsonNamespace = JsonNamespace;

    fn rule<'v>(
        #[starlark(require = named)] r#impl: Value<'v>,
        #[starlark(require = named, default = NoneType)] attrs: Value<'v>,
        #[starlark(require = named, default = "")] doc: &str,
        #[starlark(require = named, default = false)] is_test: bool,
        #[starlark(require = named, default = false)] is_toolchain: bool,
        #[starlark(require = named, default = false)] is_toolchain_rule: bool,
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
        let frozen_impl = capture_callable(r#impl, eval).map_err(starlark::Error::new_other)?;
        Ok(RuleValue {
            id: Arc::new(OnceLock::new()),
            impl_fn: frozen_impl,
            attrs: attr_specs,
            doc: doc.to_string(),
            is_test,
            is_toolchain: is_toolchain || is_toolchain_rule,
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
            if let Some(art) =
                hidden.downcast_ref::<crate::starlark::actions_api::StarlarkArtifact>()
            {
                spec.hidden.push(art.id.clone());
            } else if let Some(list) = ListRef::from_value(hidden) {
                for item in list.iter() {
                    let art = item
                        .downcast_ref::<crate::starlark::actions_api::StarlarkArtifact>()
                        .ok_or_else(|| {
                            starlark::Error::new_other(anyhow!("cmd_args hidden expects artifacts"))
                        })?;
                    spec.hidden.push(art.id.clone());
                }
            }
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
        let extra = require_eval_extra(eval)?;
        match extra.read_config(section, key) {
            Some(val) => Ok(eval.heap().alloc(val)),
            None => Ok(default),
        }
    }

    fn read_root_config<'v>(
        section: &str,
        key: &str,
        #[starlark(default = NoneType)] default: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let extra = require_eval_extra(eval)?;
        match extra.read_config(section, key) {
            Some(val) => Ok(eval.heap().alloc(val)),
            None => Ok(default),
        }
    }

    fn r#struct<'v>(
        #[starlark(kwargs)] kwargs: starlark::collections::SmallMap<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        Ok(heap.alloc(AllocStruct(kwargs)))
    }

    fn package_name(eval: &mut Evaluator<'_, '_, '_>) -> starlark::Result<String> {
        Ok(require_eval_extra(eval)?.package().to_string())
    }

    fn repo_name(eval: &mut Evaluator<'_, '_, '_>) -> starlark::Result<String> {
        Ok(require_eval_extra(eval)?.repo().as_str().to_string())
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

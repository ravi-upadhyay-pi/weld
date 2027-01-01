use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::Result;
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
use starlark::values::none::NoneOr;
use starlark::values::starlark_value;
use starlark::values::structs::AllocStruct;
use starlark::values::tuple::UnpackTuple;

use crate::config::Arch;
use crate::config::HostInfo;
use crate::config::Os;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgsSpec;
use crate::model::ProviderValue;
use crate::starlark::attr_schema::AttrSpec;
use crate::starlark::attr_schema::AttrsNamespace;
use crate::starlark::cmd_args::CmdArgsValue;
use crate::starlark::cmd_args::unpack_relative_to;
use crate::starlark::conv_attr::build_select_expr;
use crate::starlark::conv_attr::starlark_to_provider_value;
use crate::starlark::conv_attr::starlark_to_raw_attr;
use crate::starlark::conv_cmd_json::JsonNamespace;
use crate::starlark::conv_cmd_json::append_cmd_arg;
use crate::starlark::conv_cmd_json::collect_hidden_artifacts;
use crate::starlark::eval::require_eval_extra;
use crate::starlark::globals::lookup_prelude_rule;
use crate::starlark::globals::module_has_rule;
use crate::starlark::globals::prelude_module;
use crate::starlark::impl_simple_alloc;
use crate::starlark::providers::ProviderFieldSpec;
use crate::starlark::providers::ProviderType;
use crate::starlark::providers::TSetType;
use crate::starlark::rule_types::FrozenFuncHolder;
use crate::starlark::rule_types::RuleValue;
use crate::starlark::rule_types::SelectValue;
use crate::starlark::rule_types::capture_callable;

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
        !attribute.starts_with('_') && module_has_rule(prelude_module(), attribute)
    }

    fn dir_attr(&self) -> Vec<String> {
        let prelude = prelude_module();
        let mut names = Vec::new();
        for name in prelude.names() {
            let text = name.as_str();
            if !text.starts_with('_') && module_has_rule(prelude, text) {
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

/// Registers Weld's built-in rule engine globals onto `builder`.
#[starlark_module]
pub fn register_weld_globals(builder: &mut GlobalsBuilder) {
    const attrs: AttrsNamespace = AttrsNamespace;
    const json: JsonNamespace = JsonNamespace;
    const native: NativeNamespace = NativeNamespace;

    #[allow(clippy::too_many_arguments)]
    fn rule<'v>(
        #[starlark(require = named)] r#impl: Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] attrs: NoneOr<Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] doc: NoneOr<String>,
        #[starlark(require = named, default = false)] is_test: bool,
        #[starlark(require = named, default = false)] is_toolchain: bool,
        #[starlark(require = named, default = NoneOr::None)] exec_compatible_with: NoneOr<
            Value<'v>,
        >,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<RuleValue> {
        let mut attr_specs = BTreeMap::new();
        if let NoneOr::Other(raw_attrs) = attrs {
            let map =
                unpack_string_dict(raw_attrs, "rule attrs").map_err(starlark::Error::new_other)?;
            for (name, val) in map {
                let spec = val.downcast_ref::<AttrSpec>().cloned().ok_or_else(|| {
                    starlark::Error::new_other(anyhow!(
                        "rule attribute '{name}' must be an attrs.* spec"
                    ))
                })?;
                attr_specs.insert(name, spec);
            }
        }
        let exec_compat = unpack_string_list(exec_compatible_with, "exec_compatible_with")
            .map_err(starlark::Error::new_other)?;
        let frozen_impl = capture_callable(r#impl, eval).map_err(starlark::Error::new_other)?;
        Ok(RuleValue {
            id: Arc::new(OnceLock::new()),
            impl_fn: frozen_impl,
            attrs: attr_specs,
            doc: doc.into_option().unwrap_or_default(),
            is_test,
            is_toolchain,
            exec_compatible_with: exec_compat,
        })
    }

    fn provider(
        #[starlark(default = NoneOr::None)] doc: NoneOr<String>,
        #[starlark(default = NoneOr::None)] fields: NoneOr<Value<'_>>,
    ) -> starlark::Result<ProviderType> {
        let mut field_names = Vec::new();
        let mut defaults = BTreeMap::new();
        if let NoneOr::Other(raw_fields) = fields {
            if let Some(list) = ListRef::from_value(raw_fields) {
                for item in list.iter() {
                    let name = item.unpack_str().ok_or_else(|| {
                        starlark::Error::new_other(anyhow!("provider field name must be string"))
                    })?;
                    field_names.push(name.to_string());
                }
            } else if let Some(dict) = DictRef::from_value(raw_fields) {
                for (key, spec) in dict.iter() {
                    let name = key.unpack_str().ok_or_else(|| {
                        starlark::Error::new_other(anyhow!("provider field name must be string"))
                    })?;
                    let field_spec = spec.downcast_ref::<ProviderFieldSpec>().ok_or_else(|| {
                        starlark::Error::new_other(anyhow!(
                            "provider field '{name}' spec must be provider_field()"
                        ))
                    })?;
                    field_names.push(name.to_string());
                    if let Some(val) = &field_spec.default {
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
            doc: doc.into_option().unwrap_or_default(),
            fields: field_names,
            defaults,
        })
    }

    fn provider_field(
        #[starlark(default = NoneOr::None)] _typ: NoneOr<Value<'_>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'_>>,
    ) -> starlark::Result<ProviderFieldSpec> {
        let mut doc_text = String::new();
        let mut default = None;
        for (key, val) in kwargs {
            match key.as_str() {
                "default" => {
                    default =
                        Some(starlark_to_provider_value(val).map_err(starlark::Error::new_other)?);
                }
                "doc" => {
                    if let Some(text) = val.unpack_str() {
                        doc_text = text.to_string();
                    } else if !val.is_none() {
                        return Err(starlark::Error::new_other(anyhow!(
                            "provider_field doc must be string or None"
                        )));
                    }
                }
                other => {
                    return Err(starlark::Error::new_other(anyhow!(
                        "unexpected keyword argument '{other}' in provider_field()"
                    )));
                }
            }
        }
        Ok(ProviderFieldSpec {
            default,
            doc: doc_text,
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
        #[starlark(default = NoneOr::None)] delimiter: NoneOr<String>,
        #[starlark(default = NoneOr::None)] format: NoneOr<String>,
        #[starlark(default = NoneOr::None)] hidden: NoneOr<Value<'_>>,
        #[starlark(default = NoneOr::None)] prepend: NoneOr<String>,
        #[starlark(default = NoneOr::None)] relative_to: NoneOr<Value<'_>>,
        #[starlark(default = false)] absolute: bool,
    ) -> starlark::Result<CmdArgsValue> {
        let relative_base = relative_to
            .into_option()
            .map(unpack_relative_to)
            .transpose()
            .map_err(starlark::Error::new_other)?;
        let mut spec = CmdArgsSpec {
            delimiter: delimiter.into_option(),
            format: format.into_option(),
            prepend: prepend.into_option(),
            relative_to: relative_base,
            absolute,
            ..CmdArgsSpec::default()
        };
        for item in items.items {
            append_cmd_arg(item, &mut spec.parts).map_err(starlark::Error::new_other)?;
        }
        if let NoneOr::Other(raw_hidden) = hidden {
            collect_hidden_artifacts(raw_hidden, &mut spec).map_err(starlark::Error::new_other)?;
        }
        Ok(CmdArgsValue::from_spec(spec))
    }

    fn transitive_set<'v>(
        #[starlark(default = NoneOr::None)] args_projections: NoneOr<Value<'v>>,
        #[starlark(default = NoneOr::None)] json_projections: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<TSetType> {
        Ok(TSetType {
            args_projections: unpack_projections(args_projections, "args_projections", eval)?,
            json_projections: unpack_projections(json_projections, "json_projections", eval)?,
        })
    }

    fn host_info<'v>(heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        Ok(alloc_host_info_struct(HostInfo::detect(), heap))
    }

    fn read_config<'v>(
        section: &str,
        key: &str,
        #[starlark(default = NoneOr::None)] default: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        eval_read_config(section, key, default, false, eval)
    }

    fn read_root_config<'v>(
        section: &str,
        key: &str,
        #[starlark(default = NoneOr::None)] default: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        eval_read_config(section, key, default, true, eval)
    }

    fn read_config_bool(
        section: &str,
        key: &str,
        #[starlark(default = false)] default: bool,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> starlark::Result<bool> {
        eval_read_config_bool(section, key, default, eval)
    }

    fn read_config_int(
        section: &str,
        key: &str,
        #[starlark(default = 0)] default: i64,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> starlark::Result<i64> {
        eval_read_config_int(section, key, default, eval)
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
    let mut run_defaults = BTreeMap::new();
    run_defaults.insert("watch_notify".to_string(), ProviderValue::Bool(false));
    builder.set(
        "RunInfo",
        ProviderType::builtin(
            CanonicalProviderId::run_info(),
            &["args", "watch_notify"],
            run_defaults,
        ),
    );
    let mut test_defaults = BTreeMap::new();
    test_defaults.insert("command".to_string(), ProviderValue::None);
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

pub(crate) fn unpack_string_list(value: NoneOr<Value<'_>>, context: &str) -> Result<Vec<String>> {
    let NoneOr::Other(raw) = value else {
        return Ok(Vec::new());
    };
    let list =
        ListRef::from_value(raw).ok_or_else(|| anyhow!("{context} expects a list of strings"))?;
    let mut out = Vec::with_capacity(list.len());
    for entry in list.iter() {
        let text = entry.unpack_str().ok_or_else(|| {
            anyhow!(
                "{context} entries must be strings, got '{}'",
                entry.get_type()
            )
        })?;
        out.push(text.to_string());
    }
    Ok(out)
}

fn unpack_string_dict<'v>(value: Value<'v>, context: &str) -> Result<SmallMap<String, Value<'v>>> {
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

fn unpack_projections<'v>(
    raw: NoneOr<Value<'v>>,
    context: &str,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<BTreeMap<String, Arc<FrozenFuncHolder>>> {
    let mut map = BTreeMap::new();
    let NoneOr::Other(value) = raw else {
        return Ok(map);
    };
    for (name, func) in unpack_string_dict(value, context).map_err(starlark::Error::new_other)? {
        map.insert(
            name,
            capture_callable(func, eval).map_err(starlark::Error::new_other)?,
        );
    }
    Ok(map)
}

fn alloc_host_info_struct<'v>(host: HostInfo, heap: Heap<'v>) -> Value<'v> {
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
        #[starlark(default = NoneOr::None)] default: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        eval_read_config(section, key, default, false, eval)
    }

    fn read_root_config<'v>(
        #[starlark(this)] _this: Value<'v>,
        section: &str,
        key: &str,
        #[starlark(default = NoneOr::None)] default: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        eval_read_config(section, key, default, true, eval)
    }

    fn read_config_bool(
        #[starlark(this)] _this: Value<'_>,
        section: &str,
        key: &str,
        #[starlark(default = false)] default: bool,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> starlark::Result<bool> {
        eval_read_config_bool(section, key, default, eval)
    }

    fn read_config_int(
        #[starlark(this)] _this: Value<'_>,
        section: &str,
        key: &str,
        #[starlark(default = 0)] default: i64,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> starlark::Result<i64> {
        eval_read_config_int(section, key, default, eval)
    }
}

fn eval_read_config<'v>(
    section: &str,
    key: &str,
    default: NoneOr<Value<'v>>,
    root_only: bool,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let extra = require_eval_extra(eval)?;
    let value = if root_only {
        extra.read_root_config(section, key)
    } else {
        extra.read_config(section, key)
    };
    match value {
        Some(val) => Ok(eval.heap().alloc(val)),
        None => Ok(default.into_option().unwrap_or_else(Value::new_none)),
    }
}

fn eval_read_config_bool(
    section: &str,
    key: &str,
    default: bool,
    eval: &mut Evaluator<'_, '_, '_>,
) -> starlark::Result<bool> {
    let Some(raw) = require_eval_extra(eval)?.read_config(section, key) else {
        return Ok(default);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(starlark::Error::new_other(anyhow!(
            "invalid bool config value for '{section}.{key}': '{raw}' (expected true, false, 1, or 0)"
        ))),
    }
}

fn eval_read_config_int(
    section: &str,
    key: &str,
    default: i64,
    eval: &mut Evaluator<'_, '_, '_>,
) -> starlark::Result<i64> {
    let Some(raw) = require_eval_extra(eval)?.read_config(section, key) else {
        return Ok(default);
    };
    raw.trim().parse::<i64>().map_err(|_| {
        starlark::Error::new_other(anyhow!(
            "invalid int config value for '{section}.{key}': '{raw}'"
        ))
    })
}

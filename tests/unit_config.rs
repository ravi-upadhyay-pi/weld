use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::config::Arch;
use crate::config::ConfigContext;
use crate::config::ConfigValues;
use crate::config::Os;
use crate::config::PlatformSpec;
use crate::config::select::ConfigSettingSpec;
use crate::config::select::resolve_attr_value;
use crate::config::select::resolve_select;
use crate::config::toolchain::ToolchainRegistry;
use crate::config::toolchain::ToolchainSpec;
use crate::config::toolchain::is_compatible;
use crate::model::CanonicalLabel;
use crate::model::RawAttrValue;
use crate::model::RepoId;
use crate::model::SelectExpr;

fn label(raw: &str) -> CanonicalLabel {
    CanonicalLabel::parse(raw, &RepoId::root(), "").unwrap()
}

fn nested_values(entries: &[(&str, &str, &str)]) -> ConfigValues {
    let mut map: ConfigValues = BTreeMap::new();
    for (section, key, value) in entries {
        map.entry((*section).to_string())
            .or_default()
            .insert((*key).to_string(), (*value).to_string());
    }
    map
}

fn config_with(constraints: &[&str], values: &[(&str, &str, &str)]) -> ConfigContext {
    let constraint_set: BTreeSet<CanonicalLabel> = constraints.iter().map(|c| label(c)).collect();
    let platform = PlatformSpec {
        os: Os::Linux,
        arch: Arch::X86_64,
        constraints: constraint_set,
    };
    ConfigContext::new(platform.clone(), platform, nested_values(values))
}

#[test]
fn os_macos_serde_round_trip_matches_as_str() {
    // Arrange: the MacOs variant.
    let os = Os::MacOs;

    // Act: serialize and deserialize using serde_json.
    let encoded = serde_json::to_string(&os).unwrap();
    let decoded: Os = serde_json::from_str(&encoded).unwrap();

    // Assert: wire form matches `Os::as_str()` exactly.
    assert_eq!(encoded, format!("\"{}\"", os.as_str()));
    assert_eq!(decoded, os);
}

#[test]
fn config_id_ignores_config_values_and_hashes_platforms() {
    // Arrange: base context, value override, and platform constraint change.
    let base = config_with(&["//os:linux"], &[("build", "mode", "debug")]);
    let parsed = ConfigContext::parse_override("build.mode=release").unwrap();
    let other_platform = config_with(&["//os:macos"], &[("build", "mode", "debug")]);

    // Act: apply value override and round-trip via JSON.
    let updated = base.with_overrides(&[parsed]);
    let round_tripped: ConfigContext =
        serde_json::from_str(&serde_json::to_string(&updated).unwrap()).unwrap();

    // Assert: value overrides preserve ConfigId while platform changes alter it.
    assert_eq!(round_tripped, updated);
    assert_eq!(base.config_id(), updated.config_id());
    assert_ne!(base.config_id(), other_platform.config_id());
    assert_eq!(updated.get("build", "mode"), Some("release"));
}

#[test]
fn resolve_select_more_specific_branch_wins_over_subset() {
    // Arrange: `linux` and `linux_opt` where `linux_opt` strictly refines `linux`.
    let settings = BTreeMap::from([
        (
            "//cfg:linux".to_string(),
            ConfigSettingSpec {
                constraint_values: BTreeSet::from([label("//os:linux")]),
                config_values: BTreeMap::new(),
            },
        ),
        (
            "//cfg:linux_opt".to_string(),
            ConfigSettingSpec {
                constraint_values: BTreeSet::from([label("//os:linux")]),
                config_values: nested_values(&[("build", "opt", "3")]),
            },
        ),
    ]);
    let expr = SelectExpr {
        branches: vec![
            (
                "//cfg:linux".to_string(),
                RawAttrValue::Str("base".to_string()),
            ),
            (
                "//cfg:linux_opt".to_string(),
                RawAttrValue::Str("fast".to_string()),
            ),
            (
                "DEFAULT".to_string(),
                RawAttrValue::Str("fallback".to_string()),
            ),
        ],
    };
    let config = config_with(&["//os:linux"], &[("build", "opt", "3")]);

    // Act: resolve select expression.
    let chosen = resolve_select(&expr, &settings, &config).unwrap();

    // Assert: strictly refined branch wins.
    assert_eq!(chosen, &RawAttrValue::Str("fast".to_string()));
}

#[test]
fn resolve_select_refines_same_section_more_keys_wins() {
    // Arrange: two settings sharing section `rust`, where one adds a second key.
    let settings = BTreeMap::from([
        (
            "//cfg:opt".to_string(),
            ConfigSettingSpec {
                constraint_values: BTreeSet::new(),
                config_values: nested_values(&[("rust", "opt", "3")]),
            },
        ),
        (
            "//cfg:opt_lto".to_string(),
            ConfigSettingSpec {
                constraint_values: BTreeSet::new(),
                config_values: nested_values(&[("rust", "opt", "3"), ("rust", "lto", "true")]),
            },
        ),
    ]);
    let expr = SelectExpr {
        branches: vec![
            (
                "//cfg:opt".to_string(),
                RawAttrValue::Str("opt".to_string()),
            ),
            (
                "//cfg:opt_lto".to_string(),
                RawAttrValue::Str("opt_lto".to_string()),
            ),
        ],
    };
    let config = config_with(&[], &[("rust", "opt", "3"), ("rust", "lto", "true")]);

    // Act: resolve select expression.
    let chosen = resolve_select(&expr, &settings, &config).unwrap();

    // Assert: setting with more keys in the same section refines the smaller one.
    assert_eq!(chosen, &RawAttrValue::Str("opt_lto".to_string()));
}

#[test]
fn resolve_select_duplicate_branch_returns_error() {
    // Arrange: a select expression repeating the same branch key.
    let expr = SelectExpr {
        branches: vec![
            ("DEFAULT".to_string(), RawAttrValue::Str("a".to_string())),
            ("DEFAULT".to_string(), RawAttrValue::Str("b".to_string())),
        ],
    };
    let config = config_with(&[], &[]);

    // Act: resolve the malformed select expression.
    let result = resolve_select(&expr, &BTreeMap::new(), &config);

    // Assert: duplicate branch keys are rejected.
    assert!(result.is_err());
}

#[test]
fn resolve_select_ambiguous_tie_returns_error() {
    // Arrange: two orthogonal conditions that both match without refining each other.
    let settings = BTreeMap::from([
        (
            "//cfg:linux".to_string(),
            ConfigSettingSpec {
                constraint_values: BTreeSet::from([label("//os:linux")]),
                config_values: BTreeMap::new(),
            },
        ),
        (
            "//cfg:x64".to_string(),
            ConfigSettingSpec {
                constraint_values: BTreeSet::from([label("//cpu:x86_64")]),
                config_values: BTreeMap::new(),
            },
        ),
    ]);
    let expr = SelectExpr {
        branches: vec![
            (
                "//cfg:linux".to_string(),
                RawAttrValue::Str("l".to_string()),
            ),
            ("//cfg:x64".to_string(), RawAttrValue::Str("x".to_string())),
        ],
    };
    let config = config_with(&["//os:linux", "//cpu:x86_64"], &[]);

    // Act: resolve ambiguous select.
    let result = resolve_select(&expr, &settings, &config);

    // Assert: ambiguity errors explicitly and names both conditions.
    let message = result.unwrap_err().to_string();
    assert!(message.contains("ambiguous"));
    assert!(message.contains("//cfg:linux"));
    assert!(message.contains("//cfg:x64"));
}

#[test]
fn resolve_attr_value_concat_select_and_list_flattens_cleanly() {
    // Arrange: `["a"] + select({"DEFAULT": ["b", "c"]})`.
    let raw = RawAttrValue::Concat(vec![
        RawAttrValue::List(vec![RawAttrValue::Str("a".to_string())]),
        RawAttrValue::Select(SelectExpr {
            branches: vec![(
                "DEFAULT".to_string(),
                RawAttrValue::List(vec![
                    RawAttrValue::Str("b".to_string()),
                    RawAttrValue::Str("c".to_string()),
                ]),
            )],
        }),
    ]);
    let config = config_with(&[], &[]);

    // Act: resolve attribute value.
    let resolved = resolve_attr_value(&raw, &BTreeMap::new(), &config).unwrap();

    // Assert: concatenated list contains all items in order.
    assert_eq!(
        resolved,
        RawAttrValue::List(vec![
            RawAttrValue::Str("a".to_string()),
            RawAttrValue::Str("b".to_string()),
            RawAttrValue::Str("c".to_string()),
        ])
    );
}

#[test]
fn resolve_attr_value_empty_concat_returns_error() {
    // Arrange: an empty concatenation expression.
    let raw = RawAttrValue::Concat(Vec::new());
    let config = config_with(&[], &[]);

    // Act: resolve the empty concat.
    let result = resolve_attr_value(&raw, &BTreeMap::new(), &config);

    // Assert: empty concat is rejected.
    assert!(result.is_err());
}

#[test]
fn toolchain_registry_register_preserves_priority_and_compatibility() {
    // Arrange: compatible toolchains across two types plus an incompatible toolchain and duplicate.
    let rust_type = label("//tc:rust_type");
    let cc_type = label("//tc:cc_type");
    let mut registry = ToolchainRegistry::new();
    for spec in [
        ToolchainSpec {
            label: label("//tc:mac"),
            toolchain_type: rust_type.clone(),
            exec_compatible_with: vec![label("//os:macos")],
            target_compatible_with: vec![],
        },
        ToolchainSpec {
            label: label("//tc:cc_linux"),
            toolchain_type: cc_type.clone(),
            exec_compatible_with: vec![label("//os:linux")],
            target_compatible_with: vec![],
        },
        ToolchainSpec {
            label: label("//tc:root_linux"),
            toolchain_type: rust_type.clone(),
            exec_compatible_with: vec![label("//os:linux")],
            target_compatible_with: vec![label("//cpu:x86_64")],
        },
        ToolchainSpec {
            label: label("//tc:dep_linux"),
            toolchain_type: rust_type.clone(),
            exec_compatible_with: vec![label("//os:linux")],
            target_compatible_with: vec![],
        },
        ToolchainSpec {
            label: label("//tc:root_linux"),
            toolchain_type: cc_type,
            exec_compatible_with: vec![],
            target_compatible_with: vec![],
        },
    ] {
        registry.register(spec);
    }
    let config = config_with(&["//os:linux", "//cpu:x86_64"], &[]);

    // Act: filter registered entries by toolchain type and compatibility.
    let matches: Vec<_> = registry
        .entries()
        .iter()
        .filter(|spec| spec.toolchain_type == rust_type && is_compatible(spec, &config))
        .map(|spec| &spec.label)
        .collect();

    // Assert: duplicates are ignored and incompatible/other-type entries are excluded in order.
    assert_eq!(registry.entries().len(), 4);
    assert_eq!(
        matches,
        vec![&label("//tc:root_linux"), &label("//tc:dep_linux")]
    );
}

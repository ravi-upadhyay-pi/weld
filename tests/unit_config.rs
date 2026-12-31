use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::config::Arch;
use crate::config::ConfigContext;
use crate::config::Os;
use crate::config::PlatformSpec;
use crate::config::select::ConfigSettingSpec;
use crate::config::select::resolve_attr_value;
use crate::config::select::resolve_select;
use crate::config::toolchain::ToolchainRegistry;
use crate::config::toolchain::ToolchainSpec;
use crate::model::CanonicalLabel;
use crate::model::RawAttrValue;
use crate::model::RepoId;
use crate::model::SelectExpr;

fn label(raw: &str) -> CanonicalLabel {
    CanonicalLabel::parse(raw, &RepoId::root(), "").unwrap()
}

fn config_with(constraints: &[&str], values: &[(&str, &str, &str)]) -> ConfigContext {
    let constraint_set: BTreeSet<CanonicalLabel> = constraints.iter().map(|c| label(c)).collect();
    let platform = PlatformSpec {
        os: Os::Linux,
        arch: Arch::X86_64,
        constraints: constraint_set,
    };
    let map = values
        .iter()
        .map(|(s, k, v)| ((s.to_string(), k.to_string()), v.to_string()))
        .collect();
    ConfigContext::new(platform.clone(), platform, map)
}

#[test]
fn config_id_override_changes_hash_deterministically() {
    // Arrange: base context and parsed CLI override.
    let base = config_with(&["//os:linux"], &[("build", "mode", "debug")]);
    let parsed = ConfigContext::parse_override("build.mode=release").unwrap();

    // Act: apply override twice and compare IDs.
    let updated_a = base.with_overrides(std::slice::from_ref(&parsed));
    let updated_b = base.with_overrides(&[parsed]);

    // Assert: identical overrides hash identically, differ from base, and JSON round-trips.
    let round_tripped: ConfigContext =
        serde_json::from_str(&serde_json::to_string(&updated_a).unwrap()).unwrap();
    assert_eq!(round_tripped, updated_a);
    assert_eq!(updated_a.config_id(), updated_b.config_id());
    assert_ne!(base.config_id(), updated_a.config_id());
    assert_eq!(updated_a.get("build", "mode"), Some("release"));
}

#[test]
fn resolve_select_more_specific_branch_wins_over_subset() {
    // Arrange: `linux` and `linux_opt` where `linux_opt` strictly refines `linux`.
    let mut settings = BTreeMap::new();
    settings.insert(
        "//cfg:linux".to_string(),
        ConfigSettingSpec {
            constraint_values: vec![label("//os:linux")],
            config_values: BTreeMap::new(),
        },
    );
    settings.insert(
        "//cfg:linux_opt".to_string(),
        ConfigSettingSpec {
            constraint_values: vec![label("//os:linux")],
            config_values: BTreeMap::from([(
                ("build".to_string(), "opt".to_string()),
                "3".to_string(),
            )]),
        },
    );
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
fn resolve_select_ambiguous_tie_returns_error() {
    // Arrange: two orthogonal conditions that both match without refining each other.
    let mut settings = BTreeMap::new();
    settings.insert(
        "//cfg:linux".to_string(),
        ConfigSettingSpec {
            constraint_values: vec![label("//os:linux")],
            config_values: BTreeMap::new(),
        },
    );
    settings.insert(
        "//cfg:x64".to_string(),
        ConfigSettingSpec {
            constraint_values: vec![label("//cpu:x86_64")],
            config_values: BTreeMap::new(),
        },
    );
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
fn toolchain_registry_resolve_respects_priority_and_constraints() {
    // Arrange: root incompatible toolchain, root compatible toolchain, and transitive compatible toolchain.
    let mut registry = ToolchainRegistry::new();
    registry.extend([
        ToolchainSpec {
            label: label("//tc:mac"),
            exec_compatible_with: vec![label("//os:macos")],
            target_compatible_with: vec![],
        },
        ToolchainSpec {
            label: label("//tc:root_linux"),
            exec_compatible_with: vec![label("//os:linux")],
            target_compatible_with: vec![label("//cpu:x86_64")],
        },
        ToolchainSpec {
            label: label("//tc:dep_linux"),
            exec_compatible_with: vec![label("//os:linux")],
            target_compatible_with: vec![],
        },
        ToolchainSpec {
            label: label("//tc:root_linux"),
            exec_compatible_with: vec![],
            target_compatible_with: vec![],
        },
    ]);
    let config = config_with(&["//os:linux", "//cpu:x86_64"], &[]);

    // Act: resolve matching toolchains.
    let matches = registry.resolve(&config);

    // Assert: incompatible toolchains excluded and root priority preserved.
    assert_eq!(
        matches,
        vec![&label("//tc:root_linux"), &label("//tc:dep_linux")]
    );
    assert_eq!(
        registry.resolve_first(&config),
        Some(&label("//tc:root_linux"))
    );
}

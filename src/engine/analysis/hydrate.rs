use std::collections::BTreeMap;
use std::collections::BTreeSet;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use starlark::values::Heap;
use starlark::values::Value;
use starlark::values::dict::Dict;
use starlark::values::structs::AllocStruct;

use crate::engine::CommandSession;
use crate::fs_util::is_abs_host_path;
use crate::model::ArtifactId;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::LabelRef;
use crate::model::ProviderMap;
use crate::model::ProviderValue;
use crate::model::RawAttrValue;
use crate::model::RepoId;
use crate::model::TargetDecl;
use crate::model::label::join_repo_rel;
use crate::model::label::scan_embedded_locations;
use crate::starlark::AttrKind;
use crate::starlark::ProviderRef;
use crate::starlark::RuleValue;
use crate::starlark::StarlarkArtifact;
use crate::starlark::StarlarkDep;
use crate::starlark::conv_attr::raw_attr_to_starlark;

pub type ResolvedDepEntry = (CanonicalLabel, Option<String>, ProviderMap);
pub type ResolvedDepMap = BTreeMap<String, ResolvedDepEntry>;

/// Collects every dependency label referenced by `attr_name` (including `cmd[0]` and tool attrs).
pub fn collect_dep_refs_for_attr(
    session: &CommandSession<'_>,
    owner: &CanonicalLabel,
    attr_name: &str,
    raw: &RawAttrValue,
    kind: Option<&AttrKind>,
    alias_reads: &mut BTreeSet<(RepoId, String)>,
    out: &mut BTreeMap<String, (LabelRef, bool)>,
) -> Result<()> {
    if let Some((text, is_tool_attr)) = implicit_tool_ref(attr_name, raw)
        && is_label_like(text)
    {
        record_dep_ref(session, owner, text, true, alias_reads, out)?;
        if is_tool_attr {
            return Ok(());
        }
    }
    collect_dep_refs(session, owner, raw, kind, alias_reads, out)
}

/// Builds the hydrated `ctx.attrs` struct for rule implementation execution.
pub fn build_attrs_struct<'v>(
    decl: &TargetDecl,
    rule: &RuleValue,
    resolved_attrs: &BTreeMap<String, RawAttrValue>,
    dep_cache: &ResolvedDepMap,
    root_repo_name: &str,
    heap: Heap<'v>,
) -> Result<Value<'v>> {
    let mut pairs = Vec::with_capacity(resolved_attrs.len() + 2);
    pairs.push(("name".to_string(), heap.alloc(decl.label.name.as_str())));
    let mut tool_deps: Vec<Value<'v>> = Vec::new();
    for (attr_name, val) in resolved_attrs {
        let attr_kind = rule.attrs.get(attr_name).map(|spec| &spec.kind);
        let hydrated =
            hydrate_attr_value(&decl.label, val, attr_kind, dep_cache, root_repo_name, heap)?;
        if let Some((text, _)) = implicit_tool_ref(attr_name, val)
            && let Some((target, sub, providers)) = dep_cache.get(text)
        {
            tool_deps.push(alloc_starlark_dep(
                target,
                sub,
                providers,
                root_repo_name,
                heap,
            ));
        }
        pairs.push((attr_name.clone(), hydrated));
    }
    if !tool_deps.is_empty() {
        pairs.push(("_resolved_tools".to_string(), heap.alloc(tool_deps)));
    }
    Ok(heap.alloc(AllocStruct(pairs)))
}

/// Returns true when `raw` begins with a target label prefix (`:`, `//`, or `@`).
pub(crate) fn is_label_like(raw: &str) -> bool {
    raw.starts_with(':') || raw.starts_with("//") || raw.starts_with('@')
}

fn record_dep_ref(
    session: &CommandSession<'_>,
    owner: &CanonicalLabel,
    raw: &str,
    is_exec: bool,
    alias_reads: &mut BTreeSet<(RepoId, String)>,
    out: &mut BTreeMap<String, (LabelRef, bool)>,
) -> Result<()> {
    // Preserve exec configuration if any attribute references the same raw label as a tool/exec dep.
    if let Some(existing) = out.get_mut(raw) {
        existing.1 |= is_exec;
        return Ok(());
    }
    let resolved = session.resolve_dep_label_tracked(owner, raw, alias_reads)?;
    out.insert(raw.to_string(), (resolved, is_exec));
    Ok(())
}

fn implicit_tool_ref<'a>(attr_name: &str, raw: &'a RawAttrValue) -> Option<(&'a str, bool)> {
    match attr_name {
        "tool" | "discover_tool" | "run_tool" => match raw {
            RawAttrValue::Str(text) => Some((text.as_str(), true)),
            _ => None,
        },
        "cmd" | "discover_cmd" | "run_cmd" => leading_command_token(raw).map(|tok| (tok, false)),
        _ => None,
    }
}

fn alloc_starlark_dep<'v>(
    target: &CanonicalLabel,
    sub: &Option<String>,
    providers: &ProviderMap,
    root_repo_name: &str,
    heap: Heap<'v>,
) -> Value<'v> {
    heap.alloc(StarlarkDep::new(
        target.clone(),
        sub.clone(),
        providers.clone(),
        root_repo_name,
    ))
}

fn collect_dep_refs(
    session: &CommandSession<'_>,
    owner: &CanonicalLabel,
    raw: &RawAttrValue,
    kind: Option<&AttrKind>,
    alias_reads: &mut BTreeSet<(RepoId, String)>,
    out: &mut BTreeMap<String, (LabelRef, bool)>,
) -> Result<()> {
    match (raw, kind) {
        (val, Some(AttrKind::Option(inner))) => {
            collect_dep_refs(session, owner, val, Some(inner), alias_reads, out)?;
        }
        (RawAttrValue::Str(text), str_kind) => {
            collect_str_dep_refs(session, owner, text, str_kind, alias_reads, out)?;
        }
        (RawAttrValue::List(items), Some(AttrKind::List(inner) | AttrKind::NamedSet(inner))) => {
            for item in items {
                collect_dep_refs(session, owner, item, Some(inner), alias_reads, out)?;
            }
        }
        (RawAttrValue::List(items), Some(AttrKind::OneOf(inners))) => {
            let elem_kind = inners.iter().find_map(|k| match k {
                AttrKind::List(elem) => Some(elem.as_ref()),
                _ => None,
            });
            for item in items {
                collect_dep_refs(session, owner, item, elem_kind, alias_reads, out)?;
            }
        }
        (RawAttrValue::List(items), _) => {
            for item in items {
                collect_dep_refs(session, owner, item, None, alias_reads, out)?;
            }
        }
        (RawAttrValue::Dict(entries), Some(AttrKind::Dict(key_kind, val_kind))) => {
            for (k, v) in entries {
                collect_str_dep_refs(session, owner, k, Some(key_kind), alias_reads, out)?;
                collect_dep_refs(session, owner, v, Some(val_kind), alias_reads, out)?;
            }
        }
        (RawAttrValue::Dict(entries), Some(AttrKind::NamedSet(val_kind))) => {
            for v in entries.values() {
                collect_dep_refs(session, owner, v, Some(val_kind), alias_reads, out)?;
            }
        }
        (RawAttrValue::Dict(entries), Some(AttrKind::OneOf(inners))) => {
            let pair = inners.iter().find_map(|k| match k {
                AttrKind::Dict(kk, vk) => Some((kk.as_ref(), vk.as_ref())),
                _ => None,
            });
            for (k, v) in entries {
                let (kk, vk) = match pair {
                    Some((kk, vk)) => (Some(kk), Some(vk)),
                    None => (None, None),
                };
                if kk.is_some() {
                    collect_str_dep_refs(session, owner, k, kk, alias_reads, out)?;
                }
                collect_dep_refs(session, owner, v, vk, alias_reads, out)?;
            }
        }
        (RawAttrValue::Dict(entries), _) => {
            for val in entries.values() {
                collect_dep_refs(session, owner, val, None, alias_reads, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn collect_str_dep_refs(
    session: &CommandSession<'_>,
    owner: &CanonicalLabel,
    text: &str,
    kind: Option<&AttrKind>,
    alias_reads: &mut BTreeSet<(RepoId, String)>,
    out: &mut BTreeMap<String, (LabelRef, bool)>,
) -> Result<()> {
    match kind {
        Some(AttrKind::Option(inner)) => {
            collect_str_dep_refs(session, owner, text, Some(inner), alias_reads, out)
        }
        Some(AttrKind::Dep { .. }) => record_dep_ref(session, owner, text, false, alias_reads, out),
        Some(AttrKind::ExecDep { .. } | AttrKind::ToolchainDep { .. }) => {
            record_dep_ref(session, owner, text, true, alias_reads, out)
        }
        Some(AttrKind::Source { .. }) if is_label_like(text) => {
            record_dep_ref(session, owner, text, false, alias_reads, out)
        }
        Some(AttrKind::OneOf(inners)) if is_label_like(text) && has_label_attr_kind(inners) => {
            let is_exec = inners
                .iter()
                .any(|k| matches!(k, AttrKind::ExecDep { .. } | AttrKind::ToolchainDep { .. }));
            record_dep_ref(session, owner, text, is_exec, alias_reads, out)
        }
        _ => collect_embedded_locations(session, owner, text, alias_reads, out),
    }
}

fn collect_embedded_locations(
    session: &CommandSession<'_>,
    owner: &CanonicalLabel,
    text: &str,
    alias_reads: &mut BTreeSet<(RepoId, String)>,
    out: &mut BTreeMap<String, (LabelRef, bool)>,
) -> Result<()> {
    for (inner, is_exec) in scan_embedded_locations(text) {
        if is_label_like(inner) {
            record_dep_ref(session, owner, inner, is_exec, alias_reads, out)?;
        }
    }
    Ok(())
}

fn hydrate_attr_value<'v>(
    owner: &CanonicalLabel,
    raw: &RawAttrValue,
    kind: Option<&AttrKind>,
    dep_cache: &ResolvedDepMap,
    root_repo_name: &str,
    heap: Heap<'v>,
) -> Result<Value<'v>> {
    match (raw, kind) {
        (RawAttrValue::None, _) => Ok(Value::new_none()),
        (val, Some(AttrKind::Option(inner))) => {
            hydrate_attr_value(owner, val, Some(inner), dep_cache, root_repo_name, heap)
        }
        (RawAttrValue::Str(text), str_kind) => {
            hydrate_str_attr(owner, text, str_kind, dep_cache, root_repo_name, heap)
        }
        (RawAttrValue::List(items), Some(AttrKind::List(inner) | AttrKind::NamedSet(inner))) => {
            hydrate_list(owner, items, Some(inner), dep_cache, root_repo_name, heap)
        }
        (RawAttrValue::List(items), Some(AttrKind::OneOf(inners))) => {
            let elem_kind = inners.iter().find_map(|k| match k {
                AttrKind::List(elem) => Some(elem.as_ref()),
                _ => None,
            });
            hydrate_list(owner, items, elem_kind, dep_cache, root_repo_name, heap)
        }
        (RawAttrValue::Dict(entries), Some(AttrKind::Dict(key_kind, val_kind))) => hydrate_dict(
            owner,
            entries,
            Some(key_kind),
            Some(val_kind),
            dep_cache,
            root_repo_name,
            heap,
        ),
        (RawAttrValue::Dict(entries), Some(AttrKind::NamedSet(val_kind))) => hydrate_dict(
            owner,
            entries,
            None,
            Some(val_kind),
            dep_cache,
            root_repo_name,
            heap,
        ),
        (RawAttrValue::Dict(entries), Some(AttrKind::OneOf(inners))) => {
            let (kk, vk) = inners
                .iter()
                .find_map(|k| match k {
                    AttrKind::Dict(kk, vk) => Some((Some(kk.as_ref()), Some(vk.as_ref()))),
                    _ => None,
                })
                .unwrap_or((None, None));
            hydrate_dict(owner, entries, kk, vk, dep_cache, root_repo_name, heap)
        }
        (other, _) => Ok(raw_attr_to_starlark(other, heap)),
    }
}

fn hydrate_str_attr<'v>(
    owner: &CanonicalLabel,
    text: &str,
    kind: Option<&AttrKind>,
    dep_cache: &ResolvedDepMap,
    root_repo_name: &str,
    heap: Heap<'v>,
) -> Result<Value<'v>> {
    match kind {
        Some(AttrKind::Option(inner)) => {
            hydrate_str_attr(owner, text, Some(inner), dep_cache, root_repo_name, heap)
        }
        Some(AttrKind::Enum(variants)) => {
            if !variants.iter().any(|allowed| allowed == text) {
                bail!(
                    "invalid enum value '{text}' on '{}' (allowed: {})",
                    owner.canonical(),
                    variants.join(", ")
                );
            }
            Ok(heap.alloc(text))
        }
        Some(AttrKind::Source { .. }) => {
            if is_label_like(text)
                && let Some((target, _, providers)) = dep_cache.get(text)
            {
                let artifact = unwrap_single_default_output(target, providers)?;
                return Ok(heap.alloc(StarlarkArtifact::new(artifact)));
            }
            alloc_source_artifact(owner, text, heap)
        }
        Some(
            AttrKind::Dep { providers: req }
            | AttrKind::ExecDep { providers: req }
            | AttrKind::ToolchainDep { providers: req },
        ) => {
            let Some((target, sub, providers)) = dep_cache.get(text) else {
                bail!("unresolved dependency '{text}' on '{}'", owner.canonical());
            };
            verify_required_providers(owner, target, providers, req)?;
            Ok(alloc_starlark_dep(
                target,
                sub,
                providers,
                root_repo_name,
                heap,
            ))
        }
        Some(AttrKind::OneOf(inners)) => {
            hydrate_one_of_str(owner, text, inners, dep_cache, root_repo_name, heap)
        }
        _ => Ok(heap.alloc(text)),
    }
}

fn hydrate_one_of_str<'v>(
    owner: &CanonicalLabel,
    text: &str,
    inners: &[AttrKind],
    dep_cache: &ResolvedDepMap,
    root_repo_name: &str,
    heap: Heap<'v>,
) -> Result<Value<'v>> {
    if has_label_attr_kind(inners)
        && is_label_like(text)
        && let Some((target, sub, providers)) = dep_cache.get(text)
    {
        let mut dep_found = false;
        let mut last_err = None;
        for inner in inners {
            let (AttrKind::Dep { providers: req }
            | AttrKind::ExecDep { providers: req }
            | AttrKind::ToolchainDep { providers: req }) = inner
            else {
                continue;
            };
            dep_found = true;
            if let Err(err) = verify_required_providers(owner, target, providers, req) {
                last_err = Some(err);
                continue;
            }
            return Ok(alloc_starlark_dep(
                target,
                sub,
                providers,
                root_repo_name,
                heap,
            ));
        }
        if inners.iter().any(|k| matches!(k, AttrKind::Source { .. })) {
            let artifact = unwrap_single_default_output(target, providers)?;
            return Ok(heap.alloc(StarlarkArtifact::new(artifact)));
        }
        if dep_found {
            return Err(last_err.expect("dep variant failed provider check"));
        }
    }
    if !is_abs_host_path(text)
        && inners.iter().any(|k| matches!(k, AttrKind::Source { .. }))
        && !inners.iter().any(|k| matches!(k, AttrKind::String))
    {
        return alloc_source_artifact(owner, text, heap);
    }
    Ok(heap.alloc(text))
}

fn alloc_source_artifact<'v>(
    owner: &CanonicalLabel,
    text: &str,
    heap: Heap<'v>,
) -> Result<Value<'v>> {
    let rel = join_repo_rel(&owner.package, text)?;
    Ok(heap.alloc(StarlarkArtifact::new(ArtifactId::Source {
        repo: owner.repo.clone(),
        path: rel,
        package: owner.package.clone(),
    })))
}

fn hydrate_list<'v>(
    owner: &CanonicalLabel,
    items: &[RawAttrValue],
    elem_kind: Option<&AttrKind>,
    dep_cache: &ResolvedDepMap,
    root_repo_name: &str,
    heap: Heap<'v>,
) -> Result<Value<'v>> {
    let vals = items
        .iter()
        .map(|item| hydrate_attr_value(owner, item, elem_kind, dep_cache, root_repo_name, heap))
        .collect::<Result<Vec<_>>>()?;
    Ok(heap.alloc(vals))
}

fn hydrate_dict<'v>(
    owner: &CanonicalLabel,
    entries: &BTreeMap<String, RawAttrValue>,
    key_kind: Option<&AttrKind>,
    val_kind: Option<&AttrKind>,
    dep_cache: &ResolvedDepMap,
    root_repo_name: &str,
    heap: Heap<'v>,
) -> Result<Value<'v>> {
    let mut dict = Dict::default();
    for (k, v) in entries {
        let key_val = hydrate_str_attr(owner, k, key_kind, dep_cache, root_repo_name, heap)?;
        let hashed = key_val
            .get_hashed()
            .map_err(|err| anyhow!("dict key '{k}' is not hashable: {err}"))?;
        let val = hydrate_attr_value(owner, v, val_kind, dep_cache, root_repo_name, heap)?;
        dict.insert_hashed(hashed, val);
    }
    Ok(heap.alloc(dict))
}

fn unwrap_single_default_output(
    target: &CanonicalLabel,
    providers: &ProviderMap,
) -> Result<ArtifactId> {
    let Some(default_info) = providers.get(&CanonicalProviderId::default_info()) else {
        bail!(
            "source target '{}' does not provide DefaultInfo",
            target.canonical()
        );
    };
    if let Some(ProviderValue::Artifact(id)) = default_info.get("default_output") {
        return Ok(id.clone());
    }
    if let Some(ProviderValue::List(items)) = default_info.get("default_outputs") {
        if items.len() == 1
            && let ProviderValue::Artifact(id) = &items[0]
        {
            return Ok(id.clone());
        }
        bail!(
            "source target '{}' must produce exactly 1 default output (found {})",
            target.canonical(),
            items.len()
        );
    }
    bail!(
        "source target '{}' exposes no default output",
        target.canonical()
    )
}

fn verify_required_providers(
    owner: &CanonicalLabel,
    dep: &CanonicalLabel,
    providers: &ProviderMap,
    required: &[ProviderRef],
) -> Result<()> {
    for req_ref in required {
        let req_id = req_ref.resolve()?;
        if !providers.contains(&req_id) {
            bail!(
                "dependency '{}' required by '{}' is missing provider {req_id}",
                dep.canonical(),
                owner.canonical()
            );
        }
    }
    Ok(())
}

fn leading_command_token(raw: &RawAttrValue) -> Option<&str> {
    match raw {
        RawAttrValue::Str(text) => Some(text.as_str()),
        RawAttrValue::List(items) => match items.first() {
            Some(RawAttrValue::Str(first)) => Some(first.as_str()),
            _ => None,
        },
        _ => None,
    }
}

fn has_label_attr_kind(inners: &[AttrKind]) -> bool {
    inners.iter().any(|kind| {
        matches!(
            kind,
            AttrKind::Dep { .. }
                | AttrKind::ExecDep { .. }
                | AttrKind::ToolchainDep { .. }
                | AttrKind::Source { .. }
        )
    })
}

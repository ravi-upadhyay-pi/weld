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
use crate::model::label::is_label_like;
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
    if let Some((text, is_tool_attr)) = implicit_tool_ref(attr_name, raw, kind)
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
    let mut seen_tool_labels: BTreeSet<&str> = BTreeSet::new();
    for (attr_name, val) in resolved_attrs {
        let attr_kind = rule.attrs.get(attr_name).map(|spec| &spec.kind);
        let hydrated =
            hydrate_attr_value(&decl.label, val, attr_kind, dep_cache, root_repo_name, heap)?;
        let mut skip_embedded = false;
        if let Some((text, is_tool_attr)) = implicit_tool_ref(attr_name, val, attr_kind)
            && is_label_like(text)
        {
            push_tool_dep(
                text,
                dep_cache,
                root_repo_name,
                heap,
                &mut seen_tool_labels,
                &mut tool_deps,
            );
            skip_embedded = is_tool_attr;
        }
        if !skip_embedded {
            collect_embedded_tool_deps(
                val,
                attr_kind,
                dep_cache,
                root_repo_name,
                heap,
                &mut seen_tool_labels,
                &mut tool_deps,
            );
        }
        pairs.push((attr_name.clone(), hydrated));
    }
    if !tool_deps.is_empty() {
        pairs.push(("_resolved_tools".to_string(), heap.alloc(tool_deps)));
    }
    Ok(heap.alloc(AllocStruct(pairs)))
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

fn implicit_tool_ref<'a>(
    attr_name: &str,
    raw: &'a RawAttrValue,
    kind: Option<&AttrKind>,
) -> Option<(&'a str, bool)> {
    if !is_string_or_cmd_kind(kind) {
        return None;
    }
    match attr_name {
        "tool" | "discover_tool" | "run_tool" => match raw {
            RawAttrValue::Str(text) => Some((text.as_str(), true)),
            _ => None,
        },
        "cmd" | "discover_cmd" | "run_cmd" => leading_command_token(raw).map(|tok| (tok, false)),
        _ => None,
    }
}

fn is_string_or_cmd_kind(kind: Option<&AttrKind>) -> bool {
    match kind {
        None | Some(AttrKind::String) => true,
        Some(AttrKind::Option(inner)) => is_string_or_cmd_kind(Some(inner)),
        Some(AttrKind::List(inner)) => matches!(inner.as_ref(), AttrKind::String),
        Some(AttrKind::OneOf(inners)) => {
            !inners.is_empty() && inners.iter().all(|k| is_string_or_cmd_kind(Some(k)))
        }
        _ => false,
    }
}

fn push_tool_dep<'a, 'v>(
    text: &'a str,
    dep_cache: &ResolvedDepMap,
    root_repo_name: &str,
    heap: Heap<'v>,
    seen: &mut BTreeSet<&'a str>,
    tool_deps: &mut Vec<Value<'v>>,
) {
    if !is_label_like(text) || !seen.insert(text) {
        return;
    }
    let Some((target, sub, providers)) = dep_cache.get(text) else {
        return;
    };
    tool_deps.push(alloc_starlark_dep(
        target,
        sub,
        providers,
        root_repo_name,
        heap,
    ));
}

fn collect_embedded_tool_deps<'a, 'v>(
    raw: &'a RawAttrValue,
    kind: Option<&AttrKind>,
    dep_cache: &ResolvedDepMap,
    root_repo_name: &str,
    heap: Heap<'v>,
    seen: &mut BTreeSet<&'a str>,
    tool_deps: &mut Vec<Value<'v>>,
) {
    match (raw, kind) {
        (val, Some(AttrKind::Option(inner))) => collect_embedded_tool_deps(
            val,
            Some(inner),
            dep_cache,
            root_repo_name,
            heap,
            seen,
            tool_deps,
        ),
        (RawAttrValue::Str(text), str_kind) => collect_str_embedded_tool_deps(
            text,
            str_kind,
            dep_cache,
            root_repo_name,
            heap,
            seen,
            tool_deps,
        ),
        (RawAttrValue::List(items), list_kind) => {
            let elem_kind = list_elem_kind(list_kind);
            for item in items {
                collect_embedded_tool_deps(
                    item,
                    elem_kind,
                    dep_cache,
                    root_repo_name,
                    heap,
                    seen,
                    tool_deps,
                );
            }
        }
        (RawAttrValue::Dict(entries), dict_kind) => {
            let (kk, vk) = dict_entry_kinds(dict_kind);
            for (k, v) in entries {
                if kk.is_some() {
                    collect_str_embedded_tool_deps(
                        k,
                        kk,
                        dep_cache,
                        root_repo_name,
                        heap,
                        seen,
                        tool_deps,
                    );
                }
                collect_embedded_tool_deps(v, vk, dep_cache, root_repo_name, heap, seen, tool_deps);
            }
        }
        _ => {}
    }
}

fn collect_str_embedded_tool_deps<'a, 'v>(
    text: &'a str,
    kind: Option<&AttrKind>,
    dep_cache: &ResolvedDepMap,
    root_repo_name: &str,
    heap: Heap<'v>,
    seen: &mut BTreeSet<&'a str>,
    tool_deps: &mut Vec<Value<'v>>,
) {
    match kind {
        Some(AttrKind::Option(inner)) => collect_str_embedded_tool_deps(
            text,
            Some(inner),
            dep_cache,
            root_repo_name,
            heap,
            seen,
            tool_deps,
        ),
        Some(AttrKind::Dep { .. } | AttrKind::ExecDep { .. } | AttrKind::ToolchainDep { .. }) => {}
        Some(AttrKind::Source { .. }) if is_label_like(text) => {}
        Some(AttrKind::OneOf(inners)) if is_label_like(text) && has_label_attr_kind(inners) => {}
        _ => {
            for (inner, _) in scan_embedded_locations(text) {
                push_tool_dep(inner, dep_cache, root_repo_name, heap, seen, tool_deps);
            }
        }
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
        (RawAttrValue::List(items), list_kind) => {
            let elem_kind = list_elem_kind(list_kind);
            for item in items {
                collect_dep_refs(session, owner, item, elem_kind, alias_reads, out)?;
            }
        }
        (RawAttrValue::Dict(entries), dict_kind) => {
            let (kk, vk) = dict_entry_kinds(dict_kind);
            for (k, v) in entries {
                if kk.is_some() {
                    collect_str_dep_refs(session, owner, k, kk, alias_reads, out)?;
                }
                collect_dep_refs(session, owner, v, vk, alias_reads, out)?;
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
        (RawAttrValue::List(items), Some(list_kind)) => hydrate_list(
            owner,
            items,
            list_elem_kind(Some(list_kind)),
            dep_cache,
            root_repo_name,
            heap,
        ),
        (RawAttrValue::Dict(entries), Some(dict_kind)) => {
            let (kk, vk) = dict_entry_kinds(Some(dict_kind));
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
            validate_enum_value(owner, text, variants)?;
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
        Some(inner) if dep_required_providers(inner).is_some() => {
            let req = dep_required_providers(inner).expect("checked Some above");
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
    let has_source = inners.iter().any(|k| matches!(k, AttrKind::Source { .. }));
    let has_string = inners
        .iter()
        .any(|k| matches!(k, AttrKind::String | AttrKind::Arg));
    if has_label_attr_kind(inners)
        && is_label_like(text)
        && let Some((target, sub, providers)) = dep_cache.get(text)
    {
        let mut dep_found = false;
        let mut last_err = None;
        for inner in inners {
            let Some(req) = dep_required_providers(inner) else {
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
        if has_source {
            let artifact = unwrap_single_default_output(target, providers)?;
            return Ok(heap.alloc(StarlarkArtifact::new(artifact)));
        }
        if dep_found {
            return Err(last_err.expect("dep variant failed provider check"));
        }
    }
    let mut enum_allowed: Vec<&str> = Vec::new();
    for inner in inners {
        if let AttrKind::Enum(variants) = inner {
            if variants.iter().any(|allowed| allowed == text) {
                return Ok(heap.alloc(text));
            }
            enum_allowed.extend(variants.iter().map(String::as_str));
        }
    }
    if !is_abs_host_path(text) && has_source && !has_string {
        return alloc_source_artifact(owner, text, heap);
    }
    if !has_string {
        if has_source && is_abs_host_path(text) {
            bail!(
                "invalid value '{text}' on '{}': absolute host paths are not allowed for source attributes",
                owner.canonical()
            );
        }
        if !enum_allowed.is_empty() {
            return Err(invalid_enum_error(owner, text, &enum_allowed));
        }
        bail!(
            "unresolved dependency or invalid value '{text}' on '{}'",
            owner.canonical()
        );
    }
    Ok(heap.alloc(text))
}

fn list_elem_kind(kind: Option<&AttrKind>) -> Option<&AttrKind> {
    match kind {
        Some(AttrKind::List(inner) | AttrKind::NamedSet(inner)) => Some(inner.as_ref()),
        Some(AttrKind::OneOf(inners)) => inners.iter().find_map(|inner| match inner {
            AttrKind::List(elem) | AttrKind::NamedSet(elem) => Some(elem.as_ref()),
            _ => None,
        }),
        _ => None,
    }
}

fn dict_entry_kinds(kind: Option<&AttrKind>) -> (Option<&AttrKind>, Option<&AttrKind>) {
    match kind {
        Some(AttrKind::Dict(kk, vk)) => (Some(kk.as_ref()), Some(vk.as_ref())),
        Some(AttrKind::NamedSet(vk)) => (None, Some(vk.as_ref())),
        Some(AttrKind::OneOf(inners)) => inners
            .iter()
            .find_map(|inner| match inner {
                AttrKind::Dict(kk, vk) => Some((Some(kk.as_ref()), Some(vk.as_ref()))),
                AttrKind::NamedSet(vk) => Some((None, Some(vk.as_ref()))),
                _ => None,
            })
            .unwrap_or((None, None)),
        _ => (None, None),
    }
}

fn dep_required_providers(kind: &AttrKind) -> Option<&[ProviderRef]> {
    match kind {
        AttrKind::Dep { providers }
        | AttrKind::ExecDep { providers }
        | AttrKind::ToolchainDep { providers } => Some(providers.as_slice()),
        _ => None,
    }
}

fn invalid_enum_error(owner: &CanonicalLabel, text: &str, allowed: &[&str]) -> anyhow::Error {
    anyhow!(
        "invalid enum value '{text}' on '{}' (allowed: {})",
        owner.canonical(),
        allowed.join(", ")
    )
}

fn validate_enum_value(owner: &CanonicalLabel, text: &str, variants: &[String]) -> Result<()> {
    if !variants.iter().any(|allowed| allowed == text) {
        let allowed: Vec<&str> = variants.iter().map(String::as_str).collect();
        return Err(invalid_enum_error(owner, text, &allowed));
    }
    Ok(())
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
        return match items.as_slice() {
            [ProviderValue::Artifact(id)] => Ok(id.clone()),
            [_] => bail!(
                "source target '{}' default output is not an artifact",
                target.canonical()
            ),
            _ => bail!(
                "source target '{}' must produce exactly 1 default output (found {})",
                target.canonical(),
                items.len()
            ),
        };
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

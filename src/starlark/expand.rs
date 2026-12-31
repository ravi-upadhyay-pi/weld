use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;

use crate::exec::local::is_abs_host_path;
use crate::model::ArtifactId;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::LabelRef;
use crate::model::ProviderValue;
use crate::starlark::actions::AnalysisCollector;
use crate::starlark::artifact::StarlarkArtifact;
use crate::starlark::artifact::StarlarkDep;
use crate::starlark::conv_cmd_json::provider_value_to_cmd_args_spec;
use crate::starlark::eval::EvalHost;

/// Expands `$(SRCS)`, `$(OUTS)`, `$(OUT ...)`, `$(location ...)`, and `$(exe ...)` macros,
/// including inline occurrences within larger string tokens.
#[allow(clippy::too_many_arguments)]
pub fn expand_command_value<'v>(
    owner: &CanonicalLabel,
    collector: &AnalysisCollector,
    host: &dyn EvalHost,
    cmd: Value<'v>,
    srcs: Value<'v>,
    deps: Value<'v>,
    tools: Value<'v>,
    outs: Value<'v>,
    ordered_outs: Value<'v>,
    allow_leading_label: bool,
) -> Result<CmdArgsSpec> {
    let tokens = unpack_cmd_tokens(cmd)?;
    let src_list = unpack_value_list(srcs);
    let dep_list = unpack_value_list(deps);
    let tool_list = unpack_value_list(tools);
    let out_dict = DictRef::from_value(outs);
    let out_list = unpack_value_list(ordered_outs);
    let hidden = collect_hidden_inputs(collector, &src_list, &dep_list, &tool_list);
    let ctx = ExpandInputs {
        owner,
        collector,
        host,
        srcs: &src_list,
        deps: &dep_list,
        tools: &tool_list,
        out_dict: out_dict.as_ref(),
        out_list: &out_list,
        allow_leading_label,
    };
    let mut parts = Vec::new();
    for (idx, token) in tokens.into_iter().enumerate() {
        expand_single_token(&ctx, idx, &token, &mut parts)?;
    }
    Ok(CmdArgsSpec {
        parts,
        hidden,
        ..CmdArgsSpec::default()
    })
}

struct ExpandInputs<'a, 'v> {
    owner: &'a CanonicalLabel,
    collector: &'a AnalysisCollector,
    host: &'a dyn EvalHost,
    srcs: &'a [Value<'v>],
    deps: &'a [Value<'v>],
    tools: &'a [Value<'v>],
    out_dict: Option<&'a DictRef<'v>>,
    out_list: &'a [Value<'v>],
    allow_leading_label: bool,
}

fn expand_single_token(
    ctx: &ExpandInputs<'_, '_>,
    idx: usize,
    token: &str,
    out: &mut Vec<CmdArgPart>,
) -> Result<()> {
    if token == "$(SRCS)" {
        for src in ctx.srcs {
            if let Some(art) = src.downcast_ref::<StarlarkArtifact>() {
                out.push(CmdArgPart::Artifact(art.id.clone()));
            }
        }
        return Ok(());
    }
    if token == "$(OUTS)" {
        for output in ctx.out_list {
            if let Some(art) = output.downcast_ref::<StarlarkArtifact>() {
                out.push(CmdArgPart::Output(art.id.clone()));
            }
        }
        return Ok(());
    }
    if ctx.allow_leading_label && idx == 0 && is_label_prefix(token) {
        let part = resolve_exe_or_location(ctx, token, true)?;
        out.push(part);
        return Ok(());
    }
    if !token.contains("$(") {
        if is_abs_host_path(token) {
            ctx.collector.record_host_file(token);
        }
        out.push(CmdArgPart::Literal(token.to_string()));
        return Ok(());
    }
    if let Some((macro_name, arg)) = parse_whole_macro(token) {
        expand_macro_token(ctx, macro_name, arg, out)?;
        return Ok(());
    }
    let mut inline_parts = Vec::new();
    let mut rest = token;
    while let Some(start) = rest.find("$(") {
        if start > 0 {
            inline_parts.push(CmdArgPart::Literal(rest[..start].to_string()));
        }
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find(')') else {
            inline_parts.push(CmdArgPart::Literal(rest[start..].to_string()));
            rest = "";
            break;
        };
        let body = &after_open[..end];
        expand_inline_macro_body(ctx, body, &mut inline_parts)?;
        rest = &after_open[end + 1..];
    }
    if !rest.is_empty() {
        inline_parts.push(CmdArgPart::Literal(rest.to_string()));
    }
    out.push(CmdArgPart::Nested(CmdArgsSpec {
        parts: inline_parts,
        delimiter: Some(String::new()),
        ..CmdArgsSpec::default()
    }));
    Ok(())
}

fn expand_inline_macro_body(
    ctx: &ExpandInputs<'_, '_>,
    body: &str,
    out: &mut Vec<CmdArgPart>,
) -> Result<()> {
    if body == "SRCS" {
        let joined: Vec<CmdArgPart> = ctx
            .srcs
            .iter()
            .filter_map(|s| {
                s.downcast_ref::<StarlarkArtifact>()
                    .map(|art| CmdArgPart::Artifact(art.id.clone()))
            })
            .collect();
        out.push(CmdArgPart::Nested(CmdArgsSpec {
            parts: joined,
            delimiter: Some(" ".to_string()),
            ..CmdArgsSpec::default()
        }));
        return Ok(());
    }
    if body == "OUTS" {
        let joined: Vec<CmdArgPart> = ctx
            .out_list
            .iter()
            .filter_map(|o| {
                o.downcast_ref::<StarlarkArtifact>()
                    .map(|art| CmdArgPart::Output(art.id.clone()))
            })
            .collect();
        out.push(CmdArgPart::Nested(CmdArgsSpec {
            parts: joined,
            delimiter: Some(" ".to_string()),
            ..CmdArgsSpec::default()
        }));
        return Ok(());
    }
    if let Some((macro_name, arg)) = body.split_once(' ') {
        return expand_macro_token(ctx, macro_name, arg.trim(), out);
    }
    out.push(CmdArgPart::Literal(format!("$({body})")));
    Ok(())
}

fn expand_macro_token(
    ctx: &ExpandInputs<'_, '_>,
    macro_name: &str,
    arg: &str,
    out: &mut Vec<CmdArgPart>,
) -> Result<()> {
    match macro_name {
        "OUT" => {
            let art = ctx
                .out_dict
                .and_then(|dict| {
                    dict.iter()
                        .find(|(k, _)| k.unpack_str() == Some(arg))
                        .map(|(_, v)| v)
                })
                .and_then(|v| v.downcast_ref::<StarlarkArtifact>())
                .ok_or_else(|| anyhow!("unknown output '{arg}' in $(OUT {arg})"))?;
            out.push(CmdArgPart::Output(art.id.clone()));
            Ok(())
        }
        "location" => {
            out.push(resolve_exe_or_location(ctx, arg, false)?);
            Ok(())
        }
        "exe" => {
            out.push(resolve_exe_or_location(ctx, arg, true)?);
            Ok(())
        }
        _ => {
            out.push(CmdArgPart::Literal(format!("$({macro_name} {arg})")));
            Ok(())
        }
    }
}

fn resolve_exe_or_location(
    ctx: &ExpandInputs<'_, '_>,
    raw: &str,
    prefer_run_info: bool,
) -> Result<CmdArgPart> {
    if is_label_prefix(raw) {
        let parsed = parse_label_with_alias(ctx.owner, ctx.host, raw)?;
        for candidate in ctx.deps.iter().chain(ctx.tools.iter()) {
            if let Some(dep) = candidate.downcast_ref::<StarlarkDep>()
                && dep.label == parsed.target
                && dep.sub_target == parsed.subtarget
            {
                if prefer_run_info
                    && let Some(run_info) = dep.providers.get(&CanonicalProviderId::run_info())
                    && let Some(args) = run_info.get("args")
                {
                    return Ok(CmdArgPart::Nested(provider_value_to_cmd_args_spec(args)?));
                }
                return Ok(CmdArgPart::Artifact(first_dep_output(dep)?));
            }
        }
        bail!(
            "$({} {raw}) target not found in deps or tools of '{}'",
            if prefer_run_info { "exe" } else { "location" },
            ctx.owner.canonical()
        );
    }
    for src in ctx.srcs.iter().chain(ctx.tools.iter()) {
        if let Some(art) = src.downcast_ref::<StarlarkArtifact>() {
            let short = art.short_path();
            if short == raw || short.ends_with(&format!("/{raw}")) {
                return Ok(CmdArgPart::Artifact(art.id.clone()));
            }
        }
    }
    bail!(
        "$({} {raw}) source not found in srcs or tools of '{}'",
        if prefer_run_info { "exe" } else { "location" },
        ctx.owner.canonical()
    )
}

fn parse_label_with_alias(
    owner: &CanonicalLabel,
    host: &dyn EvalHost,
    raw: &str,
) -> Result<LabelRef> {
    let parsed = LabelRef::parse(raw, &owner.repo, &owner.package)?;
    if parsed.target.repo == owner.repo {
        return Ok(parsed);
    }
    let resolved_repo = host.resolve_repo_alias(&owner.repo, parsed.target.repo.as_str())?;
    Ok(LabelRef {
        target: CanonicalLabel {
            repo: resolved_repo,
            ..parsed.target
        },
        subtarget: parsed.subtarget,
    })
}

fn collect_hidden_inputs<'v>(
    collector: &AnalysisCollector,
    srcs: &[Value<'v>],
    deps: &[Value<'v>],
    tools: &[Value<'v>],
) -> Vec<ArtifactId> {
    let mut hidden = Vec::new();
    for src in srcs {
        if let Some(art) = src.downcast_ref::<StarlarkArtifact>() {
            hidden.push(art.id.clone());
        }
    }
    for dep in deps {
        if let Some(dep_val) = dep.downcast_ref::<StarlarkDep>() {
            append_dep_default_outputs(dep_val, &mut hidden);
        }
    }
    for tool in tools {
        if let Some(art) = tool.downcast_ref::<StarlarkArtifact>() {
            hidden.push(art.id.clone());
        } else if let Some(dep) = tool.downcast_ref::<StarlarkDep>() {
            append_dep_default_outputs(dep, &mut hidden);
        } else if let Some(path) = tool.unpack_str()
            && is_abs_host_path(path)
        {
            collector.record_host_file(path);
        }
    }
    hidden
}

fn append_dep_default_outputs(dep_val: &StarlarkDep, out: &mut Vec<ArtifactId>) {
    let Some(default_info) = dep_val.providers.get(&CanonicalProviderId::default_info()) else {
        return;
    };
    if let Some(ProviderValue::List(items)) = default_info.get("default_outputs") {
        for item in items {
            if let ProviderValue::Artifact(id) = item {
                out.push(id.clone());
            }
        }
    }
}

fn first_dep_output(dep: &StarlarkDep) -> Result<ArtifactId> {
    let Some(default_info) = dep.providers.get(&CanonicalProviderId::default_info()) else {
        bail!("dependency '{}' has no DefaultInfo", dep.label.canonical());
    };
    if let Some(ProviderValue::Artifact(id)) = default_info.get("default_output") {
        return Ok(id.clone());
    }
    if let Some(ProviderValue::List(items)) = default_info.get("default_outputs")
        && let Some(ProviderValue::Artifact(id)) = items.first()
    {
        return Ok(id.clone());
    }
    bail!(
        "dependency '{}' exposes no default output",
        dep.label.canonical()
    )
}

fn parse_whole_macro(token: &str) -> Option<(&str, &str)> {
    let inner = token.strip_prefix("$(")?.strip_suffix(')')?;
    if inner.contains(')') || inner.contains("$(") {
        return None;
    }
    let (name, arg) = inner.split_once(' ')?;
    let trimmed = arg.trim();
    if !matches!(name, "OUT" | "location" | "exe") || trimmed.is_empty() {
        return None;
    }
    Some((name, trimmed))
}

fn unpack_cmd_tokens(cmd: Value<'_>) -> Result<Vec<String>> {
    if let Some(single) = cmd.unpack_str() {
        return Ok(vec![single.to_string()]);
    }
    let list = ListRef::from_value(cmd).ok_or_else(|| anyhow!("cmd must be string or list"))?;
    let mut out = Vec::with_capacity(list.len());
    for item in list.iter() {
        let text = item
            .unpack_str()
            .ok_or_else(|| anyhow!("cmd entry must be string, got '{}'", item.get_type()))?;
        out.push(text.to_string());
    }
    Ok(out)
}

fn unpack_value_list<'v>(value: Value<'v>) -> Vec<Value<'v>> {
    ListRef::from_value(value)
        .map(|list| list.iter().collect())
        .unwrap_or_default()
}

fn is_label_prefix(raw: &str) -> bool {
    raw.starts_with(':') || raw.starts_with("//") || raw.starts_with('@')
}

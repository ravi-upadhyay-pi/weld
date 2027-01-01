use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::iter::once;

use anyhow::Result;
use sha2::Digest;
use sha2::Sha256;
use starlark::syntax::AstModule;
use starlark::syntax::ast::ArgumentP;
use starlark::syntax::ast::AssignOp;
use starlark::syntax::ast::AssignP;
use starlark::syntax::ast::AssignTargetP;
use starlark::syntax::ast::AstArgument;
use starlark::syntax::ast::AstAssignTarget;
use starlark::syntax::ast::AstExpr;
use starlark::syntax::ast::AstLiteral;
use starlark::syntax::ast::AstNoPayload;
use starlark::syntax::ast::AstParameter;
use starlark::syntax::ast::AstStmt;
use starlark::syntax::ast::AstTypeExpr;
use starlark::syntax::ast::BinOp;
use starlark::syntax::ast::ClauseP;
use starlark::syntax::ast::DefP;
use starlark::syntax::ast::ExprP;
use starlark::syntax::ast::ForClauseP;
use starlark::syntax::ast::ForP;
use starlark::syntax::ast::LambdaP;
use starlark::syntax::ast::LoadArgP;
use starlark::syntax::ast::LoadP;
use starlark::syntax::ast::ParameterP;
use starlark::syntax::ast::StmtP;

use crate::fs_util::hex_encode;
use crate::model::RepoId;

const MUTATING_METHODS: &[&str] = &[
    "add",
    "append",
    "clear",
    "extend",
    "hidden",
    "insert",
    "pop",
    "popitem",
    "relative_to",
    "remove",
    "setdefault",
    "update",
];

const PURE_CALLABLES: &[&str] = &[
    "cmd_args",
    "glob",
    "provider",
    "provider_field",
    "read_config",
    "read_config_bool",
    "read_config_int",
    "read_root_config",
    "rule",
    "select",
    "struct",
    "transitive_set",
];

/// Resolved `load(...)` statement mapping `(dep_repo, dep_path)` to `(local, remote)` symbol pairs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLoad {
    pub repo: RepoId,
    pub path: String,
    pub symbols: Vec<(String, String)>,
}

/// Static per-binding digest index extracted from a parsed `.bzl` AST without spans or comments.
#[derive(Debug, Clone, Default)]
pub struct BzlExportIndex {
    module_init_hashes: Vec<String>,
    module_init_refs: BTreeSet<String>,
    top_level_stmt_hashes: Vec<String>,
    has_rebinding: bool,
    pending_assign_checks: Vec<PendingAssignInit>,
    bindings: BTreeMap<String, BindingSummary>,
}

#[derive(Debug, Clone, Default)]
struct BindingSummary {
    own_hashes: Vec<String>,
    free_refs: BTreeSet<String>,
    called_idents: BTreeSet<String>,
    is_local_def: bool,
    may_mutate_any: bool,
    has_unknown_call: bool,
    calls_attrs: bool,
}

#[derive(Debug, Clone)]
struct PendingAssignInit {
    digest: String,
    refs: BTreeSet<String>,
    called_idents: BTreeSet<String>,
    has_unknown_call: bool,
    calls_attrs: bool,
}

#[derive(Default)]
struct EffectFlags {
    mutates_global: bool,
    may_mutate_any: bool,
    called_idents: BTreeSet<String>,
    has_unknown_call: bool,
    calls_attrs: bool,
}

#[derive(Default)]
struct TopLevelCalls {
    called_idents: BTreeSet<String>,
    has_unknown_call: bool,
    calls_attrs: bool,
}

impl BzlExportIndex {
    /// Computes each top-level binding's transitive SHA-256 digest, folding module init and config reads into every export.
    pub fn finalize_digests(
        &self,
        config_digest_entries: &[(Option<&str>, &str, &str, Option<String>)],
    ) -> Result<BTreeMap<String, String>> {
        let attrs_shadowed = self.bindings.contains_key("attrs");
        let mut init_hashes = self.module_init_hashes.clone();
        let mut init_refs = self.module_init_refs.clone();
        for pending in &self.pending_assign_checks {
            if pending.has_unknown_call
                || (pending.calls_attrs && attrs_shadowed)
                || pending
                    .called_idents
                    .iter()
                    .any(|callee| self.callee_may_mutate(callee, attrs_shadowed))
            {
                init_hashes.push(pending.digest.clone());
                init_refs.extend(pending.refs.iter().cloned());
            }
        }
        let init_binding_digests = self.closure_entries(init_refs.iter().map(String::as_str));
        let order_hashes: &[String] = if self.has_rebinding || !init_hashes.is_empty() {
            &self.top_level_stmt_hashes
        } else {
            &[]
        };
        let mut init_hasher = AstHasher::new();
        init_hasher.tag("module_init");
        init_hasher.str_slice(&init_hashes);
        init_hasher.binding_entries(&init_binding_digests);
        init_hasher.config_entries(config_digest_entries);
        init_hasher.str_slice(order_hashes);
        let module_init_digest = init_hasher.finish();
        let mut out = BTreeMap::new();
        for name in self.bindings.keys() {
            let entries = self.closure_entries(once(name.as_str()));
            let mut hasher = AstHasher::new();
            hasher.tag("export");
            hasher.str(&module_init_digest);
            hasher.binding_entries(&entries);
            out.insert(name.clone(), hasher.finish());
        }
        Ok(out)
    }

    fn callee_may_mutate(&self, name: &str, attrs_shadowed: bool) -> bool {
        let mut queue = VecDeque::from([name]);
        let mut visited = BTreeSet::new();
        while let Some(sym) = queue.pop_front() {
            if !visited.insert(sym) {
                continue;
            }
            let Some(entry) = self.bindings.get(sym) else {
                if PURE_CALLABLES.contains(&sym) {
                    continue;
                }
                return true;
            };
            if !entry.is_local_def
                || entry.may_mutate_any
                || entry.has_unknown_call
                || (entry.calls_attrs && attrs_shadowed)
            {
                return true;
            }
            for callee in &entry.called_idents {
                if !visited.contains(callee.as_str()) {
                    queue.push_back(callee.as_str());
                }
            }
        }
        false
    }

    fn closure_entries<'a>(
        &'a self,
        seeds: impl IntoIterator<Item = &'a str>,
    ) -> Vec<(&'a str, &'a [String])> {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        for seed in seeds {
            if let Some((key, _)) = self.bindings.get_key_value(seed)
                && visited.insert(key.as_str())
            {
                queue.push_back(key.as_str());
            }
        }
        while let Some(name) = queue.pop_front() {
            let Some(entry) = self.bindings.get(name) else {
                continue;
            };
            for dep in &entry.free_refs {
                if let Some((key, _)) = self.bindings.get_key_value(dep.as_str())
                    && visited.insert(key.as_str())
                {
                    queue.push_back(key.as_str());
                }
            }
        }
        visited
            .into_iter()
            .filter_map(|sym| {
                self.bindings
                    .get_key_value(sym)
                    .map(|(key, entry)| (key.as_str(), entry.own_hashes.as_slice()))
            })
            .collect()
    }

    fn add_binding(
        &mut self,
        name: String,
        hash: String,
        refs: BTreeSet<String>,
        is_local_def: bool,
        flags: &EffectFlags,
    ) {
        if let Some(existing) = self.bindings.get(&name) {
            self.has_rebinding = true;
            self.module_init_hashes
                .extend(existing.own_hashes.iter().cloned());
            self.module_init_refs
                .extend(existing.free_refs.iter().cloned());
            self.module_init_hashes.push(hash.clone());
            self.module_init_refs.extend(refs.iter().cloned());
        }
        let entry = self.bindings.entry(name).or_default();
        entry.own_hashes.push(hash);
        entry.free_refs.extend(refs);
        entry
            .called_idents
            .extend(flags.called_idents.iter().cloned());
        entry.is_local_def |= is_local_def;
        entry.may_mutate_any |= flags.may_mutate_any;
        entry.has_unknown_call |= flags.has_unknown_call;
        entry.calls_attrs |= flags.calls_attrs;
    }

    fn add_module_init(&mut self, hash: String, refs: BTreeSet<String>) {
        self.module_init_hashes.push(hash);
        self.module_init_refs.extend(refs);
    }

    fn record_effect_check(
        &mut self,
        digest: &str,
        refs: &BTreeSet<String>,
        mutates_global: bool,
        calls: TopLevelCalls,
    ) {
        if mutates_global {
            self.add_module_init(digest.to_string(), refs.clone());
        } else if calls.has_unknown_call || calls.calls_attrs || !calls.called_idents.is_empty() {
            self.pending_assign_checks.push(PendingAssignInit {
                digest: digest.to_string(),
                refs: refs.clone(),
                called_idents: calls.called_idents,
                has_unknown_call: calls.has_unknown_call,
                calls_attrs: calls.calls_attrs,
            });
        }
    }
}

/// Extracts span-free, comment-free binding digests and intra-module reference closures from `ast`.
pub fn extract_bzl_exports(
    ast: &AstModule,
    loads: &[ParsedLoad],
    loaded_export_digests: &BTreeMap<(RepoId, String, String), String>,
) -> BzlExportIndex {
    let mut index = BzlExportIndex::default();
    let mut load_cursor = 0usize;
    let mut top_level_stmts = Vec::new();
    flatten_statements(ast.statement(), &mut top_level_stmts);
    for stmt in top_level_stmts {
        record_top_level_stmt(
            stmt,
            loads,
            &mut load_cursor,
            loaded_export_digests,
            &mut index,
        );
    }
    index
}

fn flatten_statements<'a>(stmt: &'a AstStmt, out: &mut Vec<&'a AstStmt>) {
    match &stmt.node {
        StmtP::Statements(items) => {
            for item in items {
                flatten_statements(item, out);
            }
        }
        _ => out.push(stmt),
    }
}

fn record_top_level_stmt(
    stmt: &AstStmt,
    loads: &[ParsedLoad],
    load_cursor: &mut usize,
    loaded_export_digests: &BTreeMap<(RepoId, String, String), String>,
    index: &mut BzlExportIndex,
) {
    match &stmt.node {
        StmtP::Pass => {}
        StmtP::Def(def) => record_top_level_def(def, index),
        StmtP::Assign(assign) => record_top_level_assign(assign, index),
        StmtP::Load(load) => {
            let resolved = loads.get(*load_cursor);
            *load_cursor += 1;
            record_top_level_load(load, resolved, loaded_export_digests, index);
        }
        _ => {
            let mut hasher = AstHasher::new();
            hasher.hash_stmt(stmt);
            let digest = hasher.finish();
            let mut refs = BTreeSet::new();
            let locals = BTreeSet::new();
            let mut flags = EffectFlags::default();
            collect_stmt_refs(stmt, &locals, &mut refs, &mut flags);
            index.top_level_stmt_hashes.push(digest.clone());
            index.add_module_init(digest, refs);
        }
    }
}

fn record_top_level_def(def: &DefP<AstNoPayload>, index: &mut BzlExportIndex) {
    let mut hasher = AstHasher::new();
    hasher.hash_def(def);
    let mut refs = BTreeSet::new();
    let mut flags = EffectFlags::default();
    let mut param_calls = TopLevelCalls::default();
    collect_def_refs(
        def,
        &BTreeSet::new(),
        &mut refs,
        &mut flags,
        Some(&mut param_calls),
    );
    let digest = hasher.finish();
    index.top_level_stmt_hashes.push(digest.clone());
    index.record_effect_check(&digest, &refs, flags.mutates_global, param_calls);
    index.add_binding(def.name.node.ident.clone(), digest, refs, true, &flags);
}

fn record_top_level_assign(assign: &AssignP<AstNoPayload>, index: &mut BzlExportIndex) {
    let mut hasher = AstHasher::new();
    hasher.hash_assign(assign);
    let mut bound_names = Vec::new();
    let digest = hasher.finish();
    index.top_level_stmt_hashes.push(digest.clone());
    if !extract_pure_target_names(&assign.lhs, &mut bound_names) {
        let mut refs = BTreeSet::new();
        let mut flags = EffectFlags::default();
        collect_assign_refs(assign, &BTreeSet::new(), &mut refs, &mut flags);
        index.add_module_init(digest, refs);
        return;
    }
    let mut refs = BTreeSet::new();
    let mut flags = EffectFlags::default();
    let mut calls = TopLevelCalls::default();
    if let Some(ty) = &assign.ty {
        collect_expr_refs(
            &ty.expr,
            &BTreeSet::new(),
            &mut refs,
            &mut flags,
            Some(&mut calls),
        );
    }
    collect_expr_refs(
        &assign.rhs,
        &BTreeSet::new(),
        &mut refs,
        &mut flags,
        Some(&mut calls),
    );
    index.record_effect_check(&digest, &refs, flags.mutates_global, calls);
    let last_idx = bound_names.len().saturating_sub(1);
    let mut digest = Some(digest);
    let mut refs = Some(refs);
    for (idx, name) in bound_names.into_iter().enumerate() {
        let (item_digest, item_refs) = if idx == last_idx {
            (digest.take().expect("digest"), refs.take().expect("refs"))
        } else {
            (
                digest.as_ref().expect("digest").clone(),
                refs.as_ref().expect("refs").clone(),
            )
        };
        index.add_binding(name, item_digest, item_refs, false, &flags);
    }
}

fn record_top_level_load(
    load: &LoadP<AstNoPayload>,
    resolved: Option<&ParsedLoad>,
    loaded_export_digests: &BTreeMap<(RepoId, String, String), String>,
    index: &mut BzlExportIndex,
) {
    for arg in &load.args {
        let LoadArgP { local, their, .. } = arg;
        let mut hasher = AstHasher::new();
        hasher.tag("load");
        if let Some(parsed) = resolved {
            hasher.str(parsed.repo.as_str());
            hasher.str(&parsed.path);
            hasher.str(&their.node);
            let dep_digest = loaded_export_digests
                .get(&(parsed.repo.clone(), parsed.path.clone(), their.node.clone()))
                .map(String::as_str)
                .unwrap_or("");
            hasher.str(dep_digest);
        } else {
            hasher.str(&load.module.node);
            hasher.str(&their.node);
        }
        let digest = hasher.finish();
        index.top_level_stmt_hashes.push(digest.clone());
        index.add_binding(
            local.node.ident.clone(),
            digest,
            BTreeSet::new(),
            false,
            &EffectFlags::default(),
        );
    }
}

fn extract_pure_target_names(target: &AstAssignTarget, out: &mut Vec<String>) -> bool {
    match &target.node {
        AssignTargetP::Identifier(ident) => {
            out.push(ident.node.ident.clone());
            true
        }
        AssignTargetP::Tuple(items) => items
            .iter()
            .all(|item| extract_pure_target_names(item, out)),
        AssignTargetP::Index(_) | AssignTargetP::Dot(_, _) => false,
    }
}

fn collect_def_refs(
    def: &DefP<AstNoPayload>,
    outer_locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
    mut param_calls: Option<&mut TopLevelCalls>,
) {
    let mut inner_locals = outer_locals.clone();
    for param in &def.params {
        collect_param_outer_refs(param, outer_locals, refs, flags, param_calls.as_deref_mut());
        if let Some(ident) = param.ident() {
            inner_locals.insert(ident.node.ident.clone());
        }
    }
    if let Some(ret_ty) = &def.return_type {
        collect_expr_refs(&ret_ty.expr, outer_locals, refs, flags, param_calls);
    }
    collect_local_bindings(&def.body, &mut inner_locals);
    collect_stmt_refs(&def.body, &inner_locals, refs, flags);
}

fn collect_param_outer_refs(
    param: &AstParameter,
    outer_locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
    mut param_calls: Option<&mut TopLevelCalls>,
) {
    match &param.node {
        ParameterP::Slash | ParameterP::NoArgs => {}
        ParameterP::Normal(_, ty, default) => {
            if let Some(ty_expr) = ty {
                collect_expr_refs(
                    &ty_expr.expr,
                    outer_locals,
                    refs,
                    flags,
                    param_calls.as_deref_mut(),
                );
            }
            if let Some(default_expr) = default {
                collect_expr_refs(default_expr, outer_locals, refs, flags, param_calls);
            }
        }
        ParameterP::Args(_, ty) | ParameterP::KwArgs(_, ty) => {
            if let Some(ty_expr) = ty {
                collect_expr_refs(&ty_expr.expr, outer_locals, refs, flags, param_calls);
            }
        }
    }
}

fn collect_local_bindings(stmt: &AstStmt, locals: &mut BTreeSet<String>) {
    match &stmt.node {
        StmtP::Statements(items) => {
            for item in items {
                collect_local_bindings(item, locals);
            }
        }
        StmtP::Assign(assign) => collect_target_bindings(&assign.lhs, locals),
        StmtP::For(for_stmt) => {
            collect_target_bindings(&for_stmt.var, locals);
            collect_local_bindings(&for_stmt.body, locals);
        }
        StmtP::If(_, then_stmt) => collect_local_bindings(then_stmt, locals),
        StmtP::IfElse(_, branches) => {
            collect_local_bindings(&branches.0, locals);
            collect_local_bindings(&branches.1, locals);
        }
        StmtP::Def(def) => {
            locals.insert(def.name.node.ident.clone());
        }
        StmtP::Break
        | StmtP::Continue
        | StmtP::Pass
        | StmtP::Return(_)
        | StmtP::Expression(_)
        | StmtP::AssignModify(_, _, _)
        | StmtP::Load(_) => {}
    }
}

fn collect_target_bindings(target: &AstAssignTarget, locals: &mut BTreeSet<String>) {
    match &target.node {
        AssignTargetP::Identifier(ident) => {
            locals.insert(ident.node.ident.clone());
        }
        AssignTargetP::Tuple(items) => {
            for item in items {
                collect_target_bindings(item, locals);
            }
        }
        AssignTargetP::Index(_) | AssignTargetP::Dot(_, _) => {}
    }
}

fn collect_stmt_refs(
    stmt: &AstStmt,
    locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
) {
    match &stmt.node {
        StmtP::Break | StmtP::Continue | StmtP::Pass | StmtP::Load(_) => {}
        StmtP::Return(Some(expr)) | StmtP::Expression(expr) => {
            collect_expr_refs(expr, locals, refs, flags, None);
        }
        StmtP::Return(None) => {}
        StmtP::Assign(assign) => collect_assign_refs(assign, locals, refs, flags),
        StmtP::AssignModify(target, _, rhs) => {
            flags.may_mutate_any = true;
            mark_if_mutates_nonlocal(target, locals, &mut flags.mutates_global);
            collect_target_expr_refs(target, locals, refs, flags);
            collect_expr_refs(rhs, locals, refs, flags, None);
        }
        StmtP::Statements(items) => {
            for item in items {
                collect_stmt_refs(item, locals, refs, flags);
            }
        }
        StmtP::If(cond, body) => {
            collect_expr_refs(cond, locals, refs, flags, None);
            collect_stmt_refs(body, locals, refs, flags);
        }
        StmtP::IfElse(cond, branches) => {
            collect_expr_refs(cond, locals, refs, flags, None);
            collect_stmt_refs(&branches.0, locals, refs, flags);
            collect_stmt_refs(&branches.1, locals, refs, flags);
        }
        StmtP::For(for_stmt) => {
            mark_if_mutates_nonlocal(&for_stmt.var, locals, &mut flags.mutates_global);
            mark_target_mutation(&for_stmt.var, locals, flags);
            collect_expr_refs(&for_stmt.over, locals, refs, flags, None);
            collect_target_expr_refs(&for_stmt.var, locals, refs, flags);
            collect_stmt_refs(&for_stmt.body, locals, refs, flags);
        }
        StmtP::Def(def) => collect_def_refs(def, locals, refs, flags, None),
    }
}

fn collect_assign_refs(
    assign: &AssignP<AstNoPayload>,
    locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
) {
    mark_target_mutation(&assign.lhs, locals, flags);
    collect_target_expr_refs(&assign.lhs, locals, refs, flags);
    if let Some(ty) = &assign.ty {
        collect_expr_refs(&ty.expr, locals, refs, flags, None);
    }
    collect_expr_refs(&assign.rhs, locals, refs, flags, None);
}

fn mark_target_mutation(
    target: &AstAssignTarget,
    locals: &BTreeSet<String>,
    flags: &mut EffectFlags,
) {
    match &target.node {
        AssignTargetP::Identifier(_) => {}
        AssignTargetP::Tuple(items) => {
            for item in items {
                mark_target_mutation(item, locals, flags);
            }
        }
        AssignTargetP::Index(_) | AssignTargetP::Dot(_, _) => {
            flags.may_mutate_any = true;
            mark_if_mutates_nonlocal(target, locals, &mut flags.mutates_global);
        }
    }
}

fn collect_target_expr_refs(
    target: &AstAssignTarget,
    locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
) {
    match &target.node {
        AssignTargetP::Identifier(_) => {}
        AssignTargetP::Tuple(items) => {
            for item in items {
                collect_target_expr_refs(item, locals, refs, flags);
            }
        }
        AssignTargetP::Index(pair) => {
            collect_expr_refs(&pair.0, locals, refs, flags, None);
            collect_expr_refs(&pair.1, locals, refs, flags, None);
        }
        AssignTargetP::Dot(base, _) => {
            collect_expr_refs(base, locals, refs, flags, None);
        }
    }
}

fn mark_if_mutates_nonlocal(
    target: &AstAssignTarget,
    locals: &BTreeSet<String>,
    mutates_global: &mut bool,
) {
    match &target.node {
        AssignTargetP::Identifier(ident) => {
            if !locals.contains(&ident.node.ident) {
                *mutates_global = true;
            }
        }
        AssignTargetP::Index(pair) => {
            if !expr_root_ident(&pair.0).is_some_and(|root| locals.contains(root)) {
                *mutates_global = true;
            }
        }
        AssignTargetP::Dot(base, _) => {
            if !expr_root_ident(base).is_some_and(|root| locals.contains(root)) {
                *mutates_global = true;
            }
        }
        AssignTargetP::Tuple(items) => {
            for item in items {
                mark_if_mutates_nonlocal(item, locals, mutates_global);
            }
        }
    }
}

fn is_builtin_attrs_dot(callee: &AstExpr, locals: &BTreeSet<String>) -> bool {
    matches!(
        &callee.node,
        ExprP::Dot(base, _)
            if matches!(&base.node, ExprP::Identifier(ident) if ident.node.ident == "attrs" && !locals.contains("attrs"))
    )
}

fn mark_unknown_call(flags: &mut EffectFlags, top_calls: Option<&mut TopLevelCalls>) {
    flags.has_unknown_call = true;
    if let Some(calls) = top_calls {
        calls.has_unknown_call = true;
    }
}

fn record_call_effects(
    callee: &AstExpr,
    locals: &BTreeSet<String>,
    flags: &mut EffectFlags,
    top_calls: Option<&mut TopLevelCalls>,
) {
    if is_builtin_attrs_dot(callee, locals) {
        flags.calls_attrs = true;
        if let Some(calls) = top_calls {
            calls.calls_attrs = true;
        }
        return;
    }
    let ExprP::Identifier(ident) = &callee.node else {
        mark_unknown_call(flags, top_calls);
        return;
    };
    if locals.contains(&ident.node.ident) {
        mark_unknown_call(flags, top_calls);
        return;
    }
    flags.called_idents.insert(ident.node.ident.clone());
    if let Some(calls) = top_calls {
        calls.called_idents.insert(ident.node.ident.clone());
    }
}

fn expr_root_ident(expr: &AstExpr) -> Option<&str> {
    match &expr.node {
        ExprP::Identifier(ident) => Some(ident.node.ident.as_str()),
        ExprP::Dot(base, _) => expr_root_ident(base),
        ExprP::Index(pair) => expr_root_ident(&pair.0),
        _ => None,
    }
}

fn collect_expr_refs(
    expr: &AstExpr,
    locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
    mut top_calls: Option<&mut TopLevelCalls>,
) {
    match &expr.node {
        ExprP::Identifier(ident) => {
            if !locals.contains(&ident.node.ident) {
                refs.insert(ident.node.ident.clone());
            }
        }
        ExprP::Literal(_) => {}
        ExprP::Tuple(items) | ExprP::List(items) => {
            for item in items {
                collect_expr_refs(item, locals, refs, flags, top_calls.as_deref_mut());
            }
        }
        ExprP::Dot(base, _)
        | ExprP::Not(base)
        | ExprP::Minus(base)
        | ExprP::Plus(base)
        | ExprP::BitNot(base) => {
            collect_expr_refs(base, locals, refs, flags, top_calls.as_deref_mut());
        }
        ExprP::Call(callee, call_args) => {
            if let ExprP::Dot(receiver, attr) = &callee.node
                && MUTATING_METHODS.contains(&attr.node.as_str())
            {
                flags.may_mutate_any = true;
                if !expr_root_ident(receiver).is_some_and(|root| locals.contains(root)) {
                    flags.mutates_global = true;
                }
            }
            record_call_effects(callee, locals, flags, top_calls.as_deref_mut());
            collect_expr_refs(callee, locals, refs, flags, top_calls.as_deref_mut());
            for arg in &call_args.args {
                collect_expr_refs(arg.expr(), locals, refs, flags, top_calls.as_deref_mut());
            }
        }
        ExprP::Index(pair) => {
            collect_expr_refs(&pair.0, locals, refs, flags, top_calls.as_deref_mut());
            collect_expr_refs(&pair.1, locals, refs, flags, top_calls.as_deref_mut());
        }
        ExprP::Index2(triple) => {
            collect_expr_refs(&triple.0, locals, refs, flags, top_calls.as_deref_mut());
            collect_expr_refs(&triple.1, locals, refs, flags, top_calls.as_deref_mut());
            collect_expr_refs(&triple.2, locals, refs, flags, top_calls.as_deref_mut());
        }
        ExprP::Slice(base, start, stop, step) => {
            collect_expr_refs(base, locals, refs, flags, top_calls.as_deref_mut());
            for part in [start, stop, step].into_iter().flatten() {
                collect_expr_refs(part, locals, refs, flags, top_calls.as_deref_mut());
            }
        }
        ExprP::Op(lhs, _, rhs) => {
            collect_expr_refs(lhs, locals, refs, flags, top_calls.as_deref_mut());
            collect_expr_refs(rhs, locals, refs, flags, top_calls.as_deref_mut());
        }
        ExprP::If(triple) => {
            collect_expr_refs(&triple.0, locals, refs, flags, top_calls.as_deref_mut());
            collect_expr_refs(&triple.1, locals, refs, flags, top_calls.as_deref_mut());
            collect_expr_refs(&triple.2, locals, refs, flags, top_calls.as_deref_mut());
        }
        ExprP::Dict(entries) => {
            for (k, v) in entries {
                collect_expr_refs(k, locals, refs, flags, top_calls.as_deref_mut());
                collect_expr_refs(v, locals, refs, flags, top_calls.as_deref_mut());
            }
        }
        ExprP::Lambda(lambda) => collect_lambda_refs(lambda, locals, refs, flags),
        ExprP::ListComprehension(body, first_for, clauses) => {
            let comp_locals = collect_comp_clauses_refs(
                first_for,
                clauses,
                locals,
                refs,
                flags,
                top_calls.as_deref_mut(),
            );
            collect_expr_refs(body, &comp_locals, refs, flags, top_calls.as_deref_mut());
        }
        ExprP::DictComprehension(pair, first_for, clauses) => {
            let comp_locals = collect_comp_clauses_refs(
                first_for,
                clauses,
                locals,
                refs,
                flags,
                top_calls.as_deref_mut(),
            );
            collect_expr_refs(&pair.0, &comp_locals, refs, flags, top_calls.as_deref_mut());
            collect_expr_refs(&pair.1, &comp_locals, refs, flags, top_calls.as_deref_mut());
        }
        ExprP::FString(fstr) => {
            for item in &fstr.expressions {
                collect_expr_refs(item, locals, refs, flags, top_calls.as_deref_mut());
            }
        }
    }
}

fn collect_lambda_refs(
    lambda: &LambdaP<AstNoPayload>,
    outer_locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
) {
    let mut inner_locals = outer_locals.clone();
    for param in &lambda.params {
        collect_param_outer_refs(param, outer_locals, refs, flags, None);
        if let Some(ident) = param.ident() {
            inner_locals.insert(ident.node.ident.clone());
        }
    }
    collect_expr_refs(&lambda.body, &inner_locals, refs, flags, None);
}

fn collect_comp_clauses_refs(
    first_for: &ForClauseP<AstNoPayload>,
    clauses: &[ClauseP<AstNoPayload>],
    outer_locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
    mut top_calls: Option<&mut TopLevelCalls>,
) -> BTreeSet<String> {
    let mut comp_locals = outer_locals.clone();
    collect_expr_refs(
        &first_for.over,
        &comp_locals,
        refs,
        flags,
        top_calls.as_deref_mut(),
    );
    collect_target_bindings(&first_for.var, &mut comp_locals);
    for clause in clauses {
        match clause {
            ClauseP::For(for_clause) => {
                collect_expr_refs(
                    &for_clause.over,
                    &comp_locals,
                    refs,
                    flags,
                    top_calls.as_deref_mut(),
                );
                collect_target_bindings(&for_clause.var, &mut comp_locals);
            }
            ClauseP::If(cond) => {
                collect_expr_refs(cond, &comp_locals, refs, flags, top_calls.as_deref_mut());
            }
        }
    }
    comp_locals
}

struct AstHasher {
    hasher: Sha256,
}

impl AstHasher {
    fn new() -> Self {
        Self {
            hasher: Sha256::new(),
        }
    }

    fn tag(&mut self, value: &str) {
        self.hasher.update((value.len() as u64).to_le_bytes());
        self.hasher.update(value.as_bytes());
    }

    fn str(&mut self, value: &str) {
        self.tag(value);
    }

    fn len(&mut self, count: usize) {
        self.hasher.update((count as u64).to_le_bytes());
    }

    fn opt<T>(&mut self, value: &Option<T>, mut f: impl FnMut(&mut Self, &T)) {
        match value {
            Some(inner) => {
                self.hasher.update([1]);
                f(self, inner);
            }
            None => self.hasher.update([0]),
        }
    }

    fn finish(self) -> String {
        hex_encode(&self.hasher.finalize())
    }

    fn str_slice(&mut self, values: &[String]) {
        self.len(values.len());
        for value in values {
            self.str(value);
        }
    }

    fn binding_entries(&mut self, entries: &[(&str, &[String])]) {
        self.len(entries.len());
        for (name, hashes) in entries {
            self.str(name);
            self.str_slice(hashes);
        }
    }

    fn config_entries(&mut self, entries: &[(Option<&str>, &str, &str, Option<String>)]) {
        self.len(entries.len());
        for (repo, section, key, value) in entries {
            self.opt(repo, |hasher, item| hasher.str(item));
            self.str(section);
            self.str(key);
            self.opt(value, |hasher, item| hasher.str(item));
        }
    }

    fn hash_stmt(&mut self, stmt: &AstStmt) {
        match &stmt.node {
            StmtP::Break => self.tag("break"),
            StmtP::Continue => self.tag("continue"),
            StmtP::Pass => self.tag("pass"),
            StmtP::Return(expr) => {
                self.tag("return");
                self.opt(expr, Self::hash_expr);
            }
            StmtP::Expression(expr) => {
                self.tag("expr");
                self.hash_expr(expr);
            }
            StmtP::Assign(assign) => self.hash_assign(assign),
            StmtP::AssignModify(target, op, rhs) => self.hash_assign_modify(target, *op, rhs),
            StmtP::Statements(items) => {
                self.tag("stmts");
                self.len(items.len());
                for item in items {
                    self.hash_stmt(item);
                }
            }
            StmtP::If(cond, body) => {
                self.tag("if");
                self.hash_expr(cond);
                self.hash_stmt(body);
            }
            StmtP::IfElse(cond, branches) => {
                self.tag("if_else");
                self.hash_expr(cond);
                self.hash_stmt(&branches.0);
                self.hash_stmt(&branches.1);
            }
            StmtP::For(for_stmt) => self.hash_for(for_stmt),
            StmtP::Def(def) => self.hash_def(def),
            StmtP::Load(load) => {
                self.tag("load_stmt");
                self.str(&load.module.node);
                self.len(load.args.len());
                for arg in &load.args {
                    self.str(&arg.local.node.ident);
                    self.str(&arg.their.node);
                }
            }
        }
    }

    fn hash_assign(&mut self, assign: &AssignP<AstNoPayload>) {
        self.tag("assign");
        self.hash_assign_target(&assign.lhs);
        self.opt(&assign.ty, Self::hash_type_expr);
        self.hash_expr(&assign.rhs);
    }

    fn hash_assign_modify(&mut self, target: &AstAssignTarget, op: AssignOp, rhs: &AstExpr) {
        self.tag("assign_mod");
        self.str(&format!("{op:?}"));
        self.hash_assign_target(target);
        self.hash_expr(rhs);
    }

    fn hash_for(&mut self, for_stmt: &ForP<AstNoPayload>) {
        self.tag("for");
        self.hash_assign_target(&for_stmt.var);
        self.hash_expr(&for_stmt.over);
        self.hash_stmt(&for_stmt.body);
    }

    fn hash_def(&mut self, def: &DefP<AstNoPayload>) {
        self.tag("def");
        self.str(&def.name.node.ident);
        self.len(def.params.len());
        for param in &def.params {
            self.hash_param(param);
        }
        self.opt(&def.return_type, |hasher, ty| hasher.hash_type_expr(ty));
        self.hash_stmt(&def.body);
    }

    fn hash_param(&mut self, param: &AstParameter) {
        match &param.node {
            ParameterP::Slash => self.tag("param_slash"),
            ParameterP::NoArgs => self.tag("param_noargs"),
            ParameterP::Normal(ident, ty, default) => {
                self.tag("param_normal");
                self.str(&ident.node.ident);
                self.opt(ty, |hasher, t| hasher.hash_type_expr(t));
                self.opt(default, |hasher, d| hasher.hash_expr(d));
            }
            ParameterP::Args(ident, ty) => {
                self.tag("param_args");
                self.str(&ident.node.ident);
                self.opt(ty, |hasher, t| hasher.hash_type_expr(t));
            }
            ParameterP::KwArgs(ident, ty) => {
                self.tag("param_kwargs");
                self.str(&ident.node.ident);
                self.opt(ty, |hasher, t| hasher.hash_type_expr(t));
            }
        }
    }

    fn hash_type_expr(&mut self, ty: &AstTypeExpr) {
        self.tag("type");
        self.hash_expr(&ty.expr);
    }

    fn hash_assign_target(&mut self, target: &AstAssignTarget) {
        match &target.node {
            AssignTargetP::Identifier(ident) => {
                self.tag("target_ident");
                self.str(&ident.node.ident);
            }
            AssignTargetP::Tuple(items) => {
                self.tag("target_tuple");
                self.len(items.len());
                for item in items {
                    self.hash_assign_target(item);
                }
            }
            AssignTargetP::Index(pair) => {
                self.tag("target_index");
                self.hash_expr(&pair.0);
                self.hash_expr(&pair.1);
            }
            AssignTargetP::Dot(base, attr) => {
                self.tag("target_dot");
                self.hash_expr(base);
                self.str(&attr.node);
            }
        }
    }

    fn hash_expr(&mut self, expr: &AstExpr) {
        match &expr.node {
            ExprP::Tuple(items) => self.hash_expr_seq("tuple", items),
            ExprP::List(items) => self.hash_expr_seq("list", items),
            ExprP::Dot(base, attr) => {
                self.tag("dot");
                self.hash_expr(base);
                self.str(&attr.node);
            }
            ExprP::Call(callee, call_args) => {
                self.tag("call");
                self.hash_expr(callee);
                self.len(call_args.args.len());
                for arg in &call_args.args {
                    self.hash_arg(arg);
                }
            }
            ExprP::Index(pair) => {
                self.tag("index");
                self.hash_expr(&pair.0);
                self.hash_expr(&pair.1);
            }
            ExprP::Index2(triple) => {
                self.tag("index2");
                self.hash_expr(&triple.0);
                self.hash_expr(&triple.1);
                self.hash_expr(&triple.2);
            }
            ExprP::Slice(base, start, stop, step) => {
                self.tag("slice");
                self.hash_expr(base);
                self.opt(start, |hasher, e| hasher.hash_expr(e));
                self.opt(stop, |hasher, e| hasher.hash_expr(e));
                self.opt(step, |hasher, e| hasher.hash_expr(e));
            }
            ExprP::Identifier(ident) => {
                self.tag("ident");
                self.str(&ident.node.ident);
            }
            ExprP::Lambda(lambda) => {
                self.tag("lambda");
                self.len(lambda.params.len());
                for param in &lambda.params {
                    self.hash_param(param);
                }
                self.hash_expr(&lambda.body);
            }
            ExprP::Literal(lit) => self.hash_literal(lit),
            ExprP::Not(inner) => self.hash_unary("not", inner),
            ExprP::Minus(inner) => self.hash_unary("minus", inner),
            ExprP::Plus(inner) => self.hash_unary("plus", inner),
            ExprP::BitNot(inner) => self.hash_unary("bitnot", inner),
            ExprP::Op(lhs, op, rhs) => self.hash_binop(lhs, *op, rhs),
            ExprP::If(triple) => {
                self.tag("cond");
                self.hash_expr(&triple.0);
                self.hash_expr(&triple.1);
                self.hash_expr(&triple.2);
            }
            ExprP::Dict(entries) => {
                self.tag("dict");
                self.len(entries.len());
                for (k, v) in entries {
                    self.hash_expr(k);
                    self.hash_expr(v);
                }
            }
            ExprP::ListComprehension(body, first_for, clauses) => {
                self.tag("list_comp");
                self.hash_expr(body);
                self.hash_for_clause(first_for);
                self.hash_clauses(clauses);
            }
            ExprP::DictComprehension(pair, first_for, clauses) => {
                self.tag("dict_comp");
                self.hash_expr(&pair.0);
                self.hash_expr(&pair.1);
                self.hash_for_clause(first_for);
                self.hash_clauses(clauses);
            }
            ExprP::FString(fstr) => {
                self.tag("fstr");
                self.str(&fstr.format.node);
                self.len(fstr.expressions.len());
                for item in &fstr.expressions {
                    self.hash_expr(item);
                }
            }
        }
    }

    fn hash_expr_seq(&mut self, label: &str, items: &[AstExpr]) {
        self.tag(label);
        self.len(items.len());
        for item in items {
            self.hash_expr(item);
        }
    }

    fn hash_unary(&mut self, label: &str, inner: &AstExpr) {
        self.tag(label);
        self.hash_expr(inner);
    }

    fn hash_binop(&mut self, lhs: &AstExpr, op: BinOp, rhs: &AstExpr) {
        self.tag("op");
        self.str(&format!("{op:?}"));
        self.hash_expr(lhs);
        self.hash_expr(rhs);
    }

    fn hash_arg(&mut self, arg: &AstArgument) {
        match &arg.node {
            ArgumentP::Positional(expr) => {
                self.tag("arg_pos");
                self.hash_expr(expr);
            }
            ArgumentP::Named(name, expr) => {
                self.tag("arg_named");
                self.str(&name.node);
                self.hash_expr(expr);
            }
            ArgumentP::Args(expr) => {
                self.tag("arg_star");
                self.hash_expr(expr);
            }
            ArgumentP::KwArgs(expr) => {
                self.tag("arg_kw");
                self.hash_expr(expr);
            }
        }
    }

    fn hash_literal(&mut self, lit: &AstLiteral) {
        match lit {
            AstLiteral::Int(val) => {
                self.tag("int");
                self.str(&val.node.to_string());
            }
            AstLiteral::Float(val) => {
                self.tag("float");
                self.hasher.update(val.node.to_bits().to_le_bytes());
            }
            AstLiteral::String(val) => {
                self.tag("str");
                self.str(&val.node);
            }
            AstLiteral::Bytes(val) => {
                self.tag("bytes");
                self.len(val.node.len());
                self.hasher.update(&val.node);
            }
            AstLiteral::Ellipsis => self.tag("ellipsis"),
        }
    }

    fn hash_for_clause(&mut self, clause: &ForClauseP<AstNoPayload>) {
        self.tag("for_clause");
        self.hash_assign_target(&clause.var);
        self.hash_expr(&clause.over);
    }

    fn hash_clauses(&mut self, clauses: &[ClauseP<AstNoPayload>]) {
        self.len(clauses.len());
        for clause in clauses {
            match clause {
                ClauseP::For(for_clause) => self.hash_for_clause(for_clause),
                ClauseP::If(cond) => {
                    self.tag("if_clause");
                    self.hash_expr(cond);
                }
            }
        }
    }
}

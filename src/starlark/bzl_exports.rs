use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::collections::btree_map::Entry;
use std::iter::once;
use std::mem;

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

#[derive(Debug, Clone, Default)]
struct CallSummary {
    called_idents: BTreeSet<String>,
    has_unknown_call: bool,
    calls_attrs: bool,
}

impl CallSummary {
    fn is_non_empty(&self) -> bool {
        self.has_unknown_call || self.calls_attrs || !self.called_idents.is_empty()
    }

    fn merge(&mut self, other: &Self) {
        self.called_idents
            .extend(other.called_idents.iter().cloned());
        self.has_unknown_call |= other.has_unknown_call;
        self.calls_attrs |= other.calls_attrs;
    }
}

#[derive(Debug, Clone, Default)]
struct BindingSummary {
    own_hashes: Vec<String>,
    free_refs: BTreeSet<String>,
    calls: CallSummary,
    is_local_def: bool,
    may_mutate_any: bool,
}

#[derive(Debug, Clone)]
struct PendingAssignInit {
    digest: String,
    refs: BTreeSet<String>,
    calls: CallSummary,
}

#[derive(Default)]
struct EffectFlags {
    mutates_global: bool,
    may_mutate_any: bool,
    calls: CallSummary,
    init_calls: CallSummary,
    in_deferred_body: bool,
}

impl EffectFlags {
    fn deferred() -> Self {
        Self {
            in_deferred_body: true,
            ..Self::default()
        }
    }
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
            if pending.calls.has_unknown_call
                || (pending.calls.calls_attrs && attrs_shadowed)
                || pending
                    .calls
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
                || entry.calls.has_unknown_call
                || (entry.calls.calls_attrs && attrs_shadowed)
            {
                return true;
            }
            for callee in &entry.calls.called_idents {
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
        let mut visited: BTreeMap<&'a str, &'a [String]> = BTreeMap::new();
        let mut queue: VecDeque<&'a BindingSummary> = VecDeque::new();
        for seed in seeds {
            if let Some((key, entry)) = self.bindings.get_key_value(seed)
                && let Entry::Vacant(slot) = visited.entry(key.as_str())
            {
                slot.insert(entry.own_hashes.as_slice());
                queue.push_back(entry);
            }
        }
        while let Some(entry) = queue.pop_front() {
            for dep in &entry.free_refs {
                if let Some((key, dep_entry)) = self.bindings.get_key_value(dep.as_str())
                    && let Entry::Vacant(slot) = visited.entry(key.as_str())
                {
                    slot.insert(dep_entry.own_hashes.as_slice());
                    queue.push_back(dep_entry);
                }
            }
        }
        visited.into_iter().collect()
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
            if existing.own_hashes.len() == 1 {
                self.module_init_hashes
                    .extend(existing.own_hashes.iter().cloned());
                self.module_init_refs
                    .extend(existing.free_refs.iter().cloned());
            }
            self.module_init_hashes.push(hash.clone());
            self.module_init_refs.extend(refs.iter().cloned());
        }
        let entry = self.bindings.entry(name).or_default();
        entry.own_hashes.push(hash);
        entry.free_refs.extend(refs);
        entry.calls.merge(&flags.calls);
        entry.is_local_def |= is_local_def;
        entry.may_mutate_any |= flags.may_mutate_any;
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
        calls: CallSummary,
    ) {
        if mutates_global {
            self.add_module_init(digest.to_string(), refs.clone());
        } else if calls.is_non_empty() {
            self.pending_assign_checks.push(PendingAssignInit {
                digest: digest.to_string(),
                refs: refs.clone(),
                calls,
            });
        }
    }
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
            let mut flags = EffectFlags::deferred();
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
    collect_def_refs(def, &BTreeSet::new(), &mut refs, &mut flags);
    let digest = hasher.finish();
    index.top_level_stmt_hashes.push(digest.clone());
    index.record_effect_check(
        &digest,
        &refs,
        flags.mutates_global,
        mem::take(&mut flags.init_calls),
    );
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
        let mut flags = EffectFlags::deferred();
        collect_assign_refs(assign, &BTreeSet::new(), &mut refs, &mut flags);
        index.add_module_init(digest, refs);
        return;
    }
    let mut refs = BTreeSet::new();
    let mut flags = EffectFlags::default();
    if let Some(ty) = &assign.ty {
        collect_expr_refs(&ty.expr, &BTreeSet::new(), &mut refs, &mut flags);
    }
    collect_expr_refs(&assign.rhs, &BTreeSet::new(), &mut refs, &mut flags);
    index.record_effect_check(
        &digest,
        &refs,
        flags.mutates_global,
        mem::take(&mut flags.init_calls),
    );
    if let Some(last) = bound_names.pop() {
        for name in bound_names {
            index.add_binding(name, digest.clone(), refs.clone(), false, &flags);
        }
        index.add_binding(last, digest, refs, false, &flags);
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
) {
    let mut inner_locals = collect_params_refs(&def.params, outer_locals, refs, flags);
    if let Some(ret_ty) = &def.return_type {
        collect_expr_refs(&ret_ty.expr, outer_locals, refs, flags);
    }
    collect_local_bindings(&def.body, &mut inner_locals);
    let was_deferred = mem::replace(&mut flags.in_deferred_body, true);
    collect_stmt_refs(&def.body, &inner_locals, refs, flags);
    flags.in_deferred_body = was_deferred;
}

fn collect_params_refs(
    params: &[AstParameter],
    outer_locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
) -> BTreeSet<String> {
    let mut inner_locals = outer_locals.clone();
    for param in params {
        collect_param_outer_refs(param, outer_locals, refs, flags);
        if let Some(ident) = param.ident() {
            inner_locals.insert(ident.node.ident.clone());
        }
    }
    inner_locals
}

fn collect_param_outer_refs(
    param: &AstParameter,
    outer_locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
) {
    match &param.node {
        ParameterP::Slash | ParameterP::NoArgs => {}
        ParameterP::Normal(_, ty, default) => {
            if let Some(ty_expr) = ty {
                collect_expr_refs(&ty_expr.expr, outer_locals, refs, flags);
            }
            if let Some(default_expr) = default {
                collect_expr_refs(default_expr, outer_locals, refs, flags);
            }
        }
        ParameterP::Args(_, ty) | ParameterP::KwArgs(_, ty) => {
            if let Some(ty_expr) = ty {
                collect_expr_refs(&ty_expr.expr, outer_locals, refs, flags);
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
            collect_expr_refs(expr, locals, refs, flags);
        }
        StmtP::Return(None) => {}
        StmtP::Assign(assign) => collect_assign_refs(assign, locals, refs, flags),
        StmtP::AssignModify(target, _, rhs) => {
            flags.may_mutate_any = true;
            mark_target_effects(target, locals, flags, true);
            collect_target_expr_refs(target, locals, refs, flags);
            collect_expr_refs(rhs, locals, refs, flags);
        }
        StmtP::Statements(items) => {
            for item in items {
                collect_stmt_refs(item, locals, refs, flags);
            }
        }
        StmtP::If(cond, body) => {
            collect_expr_refs(cond, locals, refs, flags);
            collect_stmt_refs(body, locals, refs, flags);
        }
        StmtP::IfElse(cond, branches) => {
            collect_expr_refs(cond, locals, refs, flags);
            collect_stmt_refs(&branches.0, locals, refs, flags);
            collect_stmt_refs(&branches.1, locals, refs, flags);
        }
        StmtP::For(for_stmt) => {
            mark_target_effects(&for_stmt.var, locals, flags, true);
            collect_expr_refs(&for_stmt.over, locals, refs, flags);
            collect_target_expr_refs(&for_stmt.var, locals, refs, flags);
            collect_stmt_refs(&for_stmt.body, locals, refs, flags);
        }
        StmtP::Def(def) => collect_def_refs(def, locals, refs, flags),
    }
}

fn collect_assign_refs(
    assign: &AssignP<AstNoPayload>,
    locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
) {
    mark_target_effects(&assign.lhs, locals, flags, false);
    collect_target_expr_refs(&assign.lhs, locals, refs, flags);
    if let Some(ty) = &assign.ty {
        collect_expr_refs(&ty.expr, locals, refs, flags);
    }
    collect_expr_refs(&assign.rhs, locals, refs, flags);
}

fn mark_target_effects(
    target: &AstAssignTarget,
    locals: &BTreeSet<String>,
    flags: &mut EffectFlags,
    include_ident_as_nonlocal: bool,
) {
    match &target.node {
        AssignTargetP::Identifier(ident) => {
            if include_ident_as_nonlocal
                && !flags.in_deferred_body
                && !locals.contains(&ident.node.ident)
            {
                flags.mutates_global = true;
            }
        }
        AssignTargetP::Tuple(items) => {
            for item in items {
                mark_target_effects(item, locals, flags, include_ident_as_nonlocal);
            }
        }
        AssignTargetP::Index(pair) => mark_mutating_base(&pair.0, locals, flags),
        AssignTargetP::Dot(base, _) => mark_mutating_base(base, locals, flags),
    }
}

fn mark_mutating_base(base: &AstExpr, locals: &BTreeSet<String>, flags: &mut EffectFlags) {
    flags.may_mutate_any = true;
    if !flags.in_deferred_body && !expr_root_ident(base).is_some_and(|root| locals.contains(root)) {
        flags.mutates_global = true;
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
            collect_expr_refs(&pair.0, locals, refs, flags);
            collect_expr_refs(&pair.1, locals, refs, flags);
        }
        AssignTargetP::Dot(base, _) => {
            collect_expr_refs(base, locals, refs, flags);
        }
    }
}

fn collect_expr_refs(
    expr: &AstExpr,
    locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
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
                collect_expr_refs(item, locals, refs, flags);
            }
        }
        ExprP::Dot(base, _)
        | ExprP::Not(base)
        | ExprP::Minus(base)
        | ExprP::Plus(base)
        | ExprP::BitNot(base) => {
            collect_expr_refs(base, locals, refs, flags);
        }
        ExprP::Call(callee, call_args) => {
            if let ExprP::Dot(receiver, attr) = &callee.node
                && MUTATING_METHODS.contains(&attr.node.as_str())
            {
                mark_mutating_base(receiver, locals, flags);
            }
            record_call_effects(callee, locals, flags);
            collect_expr_refs(callee, locals, refs, flags);
            for arg in &call_args.args {
                collect_expr_refs(arg.expr(), locals, refs, flags);
            }
        }
        ExprP::Index(pair) => {
            collect_expr_refs(&pair.0, locals, refs, flags);
            collect_expr_refs(&pair.1, locals, refs, flags);
        }
        ExprP::Index2(triple) => {
            collect_expr_refs(&triple.0, locals, refs, flags);
            collect_expr_refs(&triple.1, locals, refs, flags);
            collect_expr_refs(&triple.2, locals, refs, flags);
        }
        ExprP::Slice(base, start, stop, step) => {
            collect_expr_refs(base, locals, refs, flags);
            for part in [start, stop, step].into_iter().flatten() {
                collect_expr_refs(part, locals, refs, flags);
            }
        }
        ExprP::Op(lhs, _, rhs) => {
            collect_expr_refs(lhs, locals, refs, flags);
            collect_expr_refs(rhs, locals, refs, flags);
        }
        ExprP::If(triple) => {
            collect_expr_refs(&triple.0, locals, refs, flags);
            collect_expr_refs(&triple.1, locals, refs, flags);
            collect_expr_refs(&triple.2, locals, refs, flags);
        }
        ExprP::Dict(entries) => {
            for (k, v) in entries {
                collect_expr_refs(k, locals, refs, flags);
                collect_expr_refs(v, locals, refs, flags);
            }
        }
        ExprP::Lambda(lambda) => collect_lambda_refs(lambda, locals, refs, flags),
        ExprP::ListComprehension(body, first_for, clauses) => {
            let comp_locals = collect_comp_clauses_refs(first_for, clauses, locals, refs, flags);
            collect_expr_refs(body, &comp_locals, refs, flags);
        }
        ExprP::DictComprehension(pair, first_for, clauses) => {
            let comp_locals = collect_comp_clauses_refs(first_for, clauses, locals, refs, flags);
            collect_expr_refs(&pair.0, &comp_locals, refs, flags);
            collect_expr_refs(&pair.1, &comp_locals, refs, flags);
        }
        ExprP::FString(fstr) => {
            for item in &fstr.expressions {
                collect_expr_refs(item, locals, refs, flags);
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

fn mark_unknown_call(flags: &mut EffectFlags) {
    flags.calls.has_unknown_call = true;
    if !flags.in_deferred_body {
        flags.init_calls.has_unknown_call = true;
    }
}

fn record_call_effects(callee: &AstExpr, locals: &BTreeSet<String>, flags: &mut EffectFlags) {
    if is_builtin_attrs_dot(callee, locals) {
        flags.calls.calls_attrs = true;
        if !flags.in_deferred_body {
            flags.init_calls.calls_attrs = true;
        }
        return;
    }
    let ExprP::Identifier(ident) = &callee.node else {
        mark_unknown_call(flags);
        return;
    };
    if locals.contains(&ident.node.ident) {
        mark_unknown_call(flags);
        return;
    }
    flags.calls.called_idents.insert(ident.node.ident.clone());
    if !flags.in_deferred_body {
        flags
            .init_calls
            .called_idents
            .insert(ident.node.ident.clone());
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

fn collect_lambda_refs(
    lambda: &LambdaP<AstNoPayload>,
    outer_locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
) {
    let inner_locals = collect_params_refs(&lambda.params, outer_locals, refs, flags);
    let was_deferred = mem::replace(&mut flags.in_deferred_body, true);
    collect_expr_refs(&lambda.body, &inner_locals, refs, flags);
    flags.in_deferred_body = was_deferred;
}

fn collect_comp_clauses_refs(
    first_for: &ForClauseP<AstNoPayload>,
    clauses: &[ClauseP<AstNoPayload>],
    outer_locals: &BTreeSet<String>,
    refs: &mut BTreeSet<String>,
    flags: &mut EffectFlags,
) -> BTreeSet<String> {
    let mut comp_locals = outer_locals.clone();
    collect_expr_refs(&first_for.over, &comp_locals, refs, flags);
    collect_target_bindings(&first_for.var, &mut comp_locals);
    for clause in clauses {
        match clause {
            ClauseP::For(for_clause) => {
                collect_expr_refs(&for_clause.over, &comp_locals, refs, flags);
                collect_target_bindings(&for_clause.var, &mut comp_locals);
            }
            ClauseP::If(cond) => {
                collect_expr_refs(cond, &comp_locals, refs, flags);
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

    fn opt<T: ?Sized>(&mut self, value: Option<&T>, mut f: impl FnMut(&mut Self, &T)) {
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
            self.opt(*repo, Self::str);
            self.str(section);
            self.str(key);
            self.opt(value.as_deref(), Self::str);
        }
    }

    fn hash_stmt(&mut self, stmt: &AstStmt) {
        match &stmt.node {
            StmtP::Break => self.tag("break"),
            StmtP::Continue => self.tag("continue"),
            StmtP::Pass => self.tag("pass"),
            StmtP::Return(expr) => {
                self.tag("return");
                self.opt(expr.as_ref(), Self::hash_expr);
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
        self.opt(assign.ty.as_ref(), Self::hash_type_expr);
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
        self.opt(def.return_type.as_deref(), Self::hash_type_expr);
        self.hash_stmt(&def.body);
    }

    fn hash_param(&mut self, param: &AstParameter) {
        match &param.node {
            ParameterP::Slash => self.tag("param_slash"),
            ParameterP::NoArgs => self.tag("param_noargs"),
            ParameterP::Normal(ident, ty, default) => {
                self.tag("param_normal");
                self.str(&ident.node.ident);
                self.opt(ty.as_deref(), Self::hash_type_expr);
                self.opt(default.as_deref(), Self::hash_expr);
            }
            ParameterP::Args(ident, ty) | ParameterP::KwArgs(ident, ty) => {
                self.tag(if matches!(&param.node, ParameterP::Args(..)) {
                    "param_args"
                } else {
                    "param_kwargs"
                });
                self.str(&ident.node.ident);
                self.opt(ty.as_deref(), Self::hash_type_expr);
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
                self.opt(start.as_deref(), Self::hash_expr);
                self.opt(stop.as_deref(), Self::hash_expr);
                self.opt(step.as_deref(), Self::hash_expr);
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
                self.hash_expr_items(&fstr.expressions);
            }
        }
    }

    fn hash_expr_seq(&mut self, label: &str, items: &[AstExpr]) {
        self.tag(label);
        self.hash_expr_items(items);
    }

    fn hash_expr_items(&mut self, items: &[AstExpr]) {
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

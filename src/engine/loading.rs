use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fs;
use std::mem;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use parking_lot::Mutex;
use serde_json::json;
use starlark::environment::FrozenModule;
use starlark::syntax::AstModule;
use starlark::values::Value as StarlarkValue;

use crate::engine::CachedBzlModule;
use crate::engine::CommandSession;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::ComputedNode;
use crate::engine::scheduler::make_edge;
use crate::fs_util::sha256_bytes;
use crate::model::CanonicalLabel;
use crate::model::DirObservation;
use crate::model::Edge;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::RepoId;
use crate::model::RuleId;
use crate::model::TSetNode;
use crate::model::TargetDecl;
use crate::model::TargetPattern;
use crate::model::Value;
use crate::model::label::package_matches_prefix;
use crate::model::label::parent_rel_dir;
use crate::starlark::EvalHost;
use crate::starlark::PRELUDE_BZL_PATH;
use crate::starlark::ParsedLoad;
use crate::starlark::RuleValue;
use crate::starlark::eval_build_file;
use crate::starlark::eval_bzl_module_with_names;
use crate::starlark::eval_json_module;
use crate::starlark::extract_bzl_exports;
use crate::starlark::lookup_bzl_rule;
use crate::starlark::lookup_prelude_rule;
use crate::starlark::parse_module;

const MAX_BZL_DEPTH: usize = 64;

/// Adapter bridging `CommandSession` into Starlark's `EvalHost` trait while recording alias reads.
pub struct SessionEvalHost<'a, 'rt> {
    pub session: &'a CommandSession<'rt>,
    alias_reads: Mutex<BTreeSet<(RepoId, String)>>,
}

impl<'a, 'rt> SessionEvalHost<'a, 'rt> {
    /// Creates an eval host bound to `session` with an empty alias-read set.
    pub fn new(session: &'a CommandSession<'rt>) -> Self {
        Self {
            session,
            alias_reads: Mutex::new(BTreeSet::new()),
        }
    }

    /// Drains all `(from_repo, alias)` lookups performed through this host.
    pub fn take_alias_reads(&self) -> BTreeSet<(RepoId, String)> {
        mem::take(&mut *self.alias_reads.lock())
    }
}

impl EvalHost for SessionEvalHost<'_, '_> {
    fn resolve_repo_alias(&self, from_repo: &RepoId, alias: &str) -> Result<RepoId> {
        let resolved = self.session.repo_graph.resolve_alias(from_repo, alias)?;
        self.alias_reads
            .lock()
            .insert((from_repo.clone(), alias.to_string()));
        Ok(resolved)
    }

    fn read_config(&self, section: &str, key: &str) -> Option<String> {
        self.session.config.get(section, key).map(str::to_string)
    }

    fn read_repo_config(&self, repo: &RepoId, section: &str, key: &str) -> Option<String> {
        self.session.read_repo_config(repo, section, key)
    }

    fn observe_dirs_batch(
        &self,
        repo_root: &Path,
        packages: &[String],
    ) -> Result<Vec<DirObservation>> {
        self.session
            .change_source
            .observe_dirs_batch(repo_root, packages)
    }

    fn root_repo_name(&self) -> &str {
        self.session.root_repo_name()
    }

    fn get_tset_node(&self, node_id: &str) -> Option<Arc<TSetNode>> {
        self.session.resolve_tset(node_id)
    }

    fn resolve_callback(
        &self,
        owner_repo: &RepoId,
        owner_bzl: &str,
        func: StarlarkValue<'_>,
    ) -> Option<(RepoId, String, String)> {
        self.session.find_bzl_callback(owner_repo, owner_bzl, func)
    }
}

struct PreparedBzlLoads {
    modules: HashMap<(RepoId, String), FrozenModule>,
    export_digests: BTreeMap<(RepoId, String, String), String>,
    loaded_modules: Vec<(RepoId, String)>,
    dep_digests: Vec<(String, String)>,
}

struct ParsedBzlModule {
    package: String,
    ast: AstModule,
    loads: Vec<ParsedLoad>,
    alias_reads: BTreeSet<(RepoId, String)>,
}

impl CommandSession<'_> {
    /// Expands CLI target patterns strictly within each pattern's bound repository.
    pub fn expand_patterns(
        &self,
        patterns: &[String],
        current_repo: &RepoId,
        current_pkg: &str,
        stack: &CallStack,
    ) -> Result<Vec<(CanonicalLabel, Option<String>)>> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for raw in patterns {
            let parsed = TargetPattern::parse(raw, current_repo, current_pkg)?;
            let resolved_repo = match &parsed {
                TargetPattern::Single(label) => {
                    self.resolve_pattern_repo(current_repo, &label.target.repo)?
                }
                TargetPattern::Package(repo, _) | TargetPattern::Recursive(repo, _) => {
                    self.resolve_pattern_repo(current_repo, repo)?
                }
            };
            match parsed {
                TargetPattern::Single(label_ref) => {
                    let label = CanonicalLabel {
                        repo: resolved_repo,
                        ..label_ref.target
                    };
                    if seen.insert((label.clone(), label_ref.subtarget.clone())) {
                        out.push((label, label_ref.subtarget));
                    }
                }
                TargetPattern::Package(_, pkg) => {
                    let pkg_rec = self.demand_node(
                        &Key::BuildPackage {
                            repo: resolved_repo,
                            pkg,
                        },
                        stack,
                    )?;
                    collect_package_targets(&pkg_rec.value, &mut seen, &mut out)?;
                }
                TargetPattern::Recursive(_, prefix) => {
                    let repos_rec = self.demand_node(
                        &Key::RepoPackages {
                            repo: resolved_repo.clone(),
                        },
                        stack,
                    )?;
                    let Some(Value::RepoPackages { packages }) = repos_rec.value.as_deref() else {
                        bail!("missing repo packages for '{resolved_repo}'");
                    };
                    let matched_pkgs: Vec<String> = packages
                        .iter()
                        .filter(|pkg| package_matches_prefix(pkg, &prefix))
                        .cloned()
                        .collect();
                    let loaded = self.scheduler.map_parallel(matched_pkgs, |pkg| {
                        self.demand_node(
                            &Key::BuildPackage {
                                repo: resolved_repo.clone(),
                                pkg,
                            },
                            stack,
                        )
                    });
                    for item in loaded {
                        let pkg_rec = item?;
                        collect_package_targets(&pkg_rec.value, &mut seen, &mut out)?;
                    }
                }
            }
        }
        Ok(out)
    }

    /// Ensures the rule referenced by `rule_id` is loaded into memory and returns it plus its owning module.
    pub fn lookup_rule(
        &self,
        rule_id: &RuleId,
        stack: &CallStack,
    ) -> Result<(RuleValue, Option<FrozenModule>, Option<NodeRecord>)> {
        if rule_id.bzl_path == PRELUDE_BZL_PATH {
            let rule = lookup_prelude_rule(&rule_id.name)
                .ok_or_else(|| anyhow!("unknown prelude rule '{}'", rule_id.name))?;
            return Ok((rule, None, None));
        }
        let export_rec = self.demand_node(
            &Key::BzlExport {
                repo: rule_id.repo.clone(),
                path: rule_id.bzl_path.clone(),
                symbol: rule_id.name.clone(),
            },
            stack,
        )?;
        let frozen = self.load_bzl_for_module(&rule_id.repo, &rule_id.bzl_path)?;
        let rule = lookup_bzl_rule(&frozen, &rule_id.name).ok_or_else(|| {
            anyhow!(
                "rule '{}' not exported from '{}'",
                rule_id.name,
                rule_id.bzl_path
            )
        })?;
        Ok((rule, Some(frozen), Some(export_rec)))
    }

    /// Loads `decl` for `label` through the scheduler.
    pub fn demand_target_decl(
        &self,
        label: &CanonicalLabel,
        stack: &CallStack,
    ) -> Result<(TargetDecl, NodeRecord)> {
        let rec = self.demand_node(
            &Key::TargetDecl {
                label: label.clone(),
            },
            stack,
        )?;
        let Some(Value::TargetDecl(decl)) = rec.value.as_deref() else {
            bail!("missing TargetDecl value for '{label}'");
        };
        Ok((decl.clone(), rec))
    }

    /// Loads a frozen `.bzl` or `.json` module (and its transitive loads) into the content-addressed cache.
    pub fn load_bzl_into_memory(
        &self,
        repo: &RepoId,
        path: &str,
        visiting: &mut Vec<(RepoId, String)>,
    ) -> Result<FrozenModule> {
        let pair = (repo.clone(), path.to_string());
        if let Some(module) = self.cached_bzl_if_fresh(repo, path) {
            return Ok(module);
        }
        if let Some(pos) = visiting.iter().position(|item| item == &pair) {
            let mut cycle: Vec<String> = visiting[pos..]
                .iter()
                .map(|(r, p)| format!("{r}//{p}"))
                .collect();
            cycle.push(format!("{repo}//{path}"));
            bail!("dependency cycle detected: {}", cycle.join(" -> "));
        }
        if visiting.len() >= MAX_BZL_DEPTH {
            bail!("bzl load depth limit ({MAX_BZL_DEPTH}) exceeded while loading '{path}'");
        }
        visiting.push(pair);
        let outcome = if is_json_load(path) {
            self.load_json_uncached(repo, path)
        } else {
            self.load_bzl_uncached(repo, path, visiting)
        };
        visiting.pop();
        outcome
    }

    /// Finds the defining `(repo, bzl_path, export_name)` across transitively loaded `.bzl` modules.
    pub fn find_bzl_callback(
        &self,
        owner_repo: &RepoId,
        owner_bzl: &str,
        func: StarlarkValue<'_>,
    ) -> Option<(RepoId, String, String)> {
        let mut queue = VecDeque::from([(owner_repo.clone(), owner_bzl.to_string())]);
        let mut visited = BTreeSet::new();
        while let Some((repo, path)) = queue.pop_front() {
            if !visited.insert((repo.clone(), path.clone())) {
                continue;
            }
            let encoded = Key::BzlModule {
                repo: repo.clone(),
                path: path.clone(),
            }
            .encode();
            let Ok(Some(rec)) = self.store.get_node(&encoded) else {
                continue;
            };
            let Some(Value::BzlModule {
                loaded_bzl,
                transitive_sha256,
                ..
            }) = rec.value.as_deref()
            else {
                continue;
            };
            if let Some(cached) = self.runtime.bzl_cache.get(&(repo.clone(), path.clone()))
                && cached.0 == *transitive_sha256
                && let Some(name) = find_callable_name_in_module(&cached.1, func)
            {
                return Some((repo, path, name));
            }
            for dep in loaded_bzl {
                queue.push_back(dep.clone());
            }
        }
        None
    }

    /// Loads a frozen `.bzl` or `.json` module matching the store's latest `BzlModule` and transitive dep digests.
    pub(super) fn load_bzl_for_module(&self, repo: &RepoId, path: &str) -> Result<FrozenModule> {
        self.load_bzl_into_memory(repo, path, &mut Vec::new())
    }

    pub(super) fn compute_repo_packages(&self, repo: &RepoId) -> Result<ComputedNode> {
        let root = self.repo_root_of(repo)?;
        let packages = self.change_source.discover_packages(&root)?;
        Ok(ComputedNode {
            value: Value::RepoPackages { packages },
            edges: Vec::new(),
        })
    }

    pub(super) fn compute_bzl_module(
        &self,
        repo: &RepoId,
        path: &str,
        stack: &CallStack,
    ) -> Result<ComputedNode> {
        let src_rec = self.demand_node(
            &Key::SourceFile {
                repo: repo.clone(),
                path: path.to_string(),
            },
            stack,
        )?;
        let Some(Value::SourceFile(FileObservation::File { sha256, .. })) =
            src_rec.value.as_deref()
        else {
            bail!("missing loaded file '{repo}//{path}'");
        };
        if is_json_load(path) {
            return self.compute_json_module(repo, path, sha256, &src_rec);
        }
        let parsed = self.read_parse_bzl(repo, path)?;
        let mut edges = vec![make_edge(0, &src_rec)];
        let mut alias_reads = parsed.alias_reads;
        let prepared = self.prepare_bzl_loads(&parsed.loads, stack, &mut edges)?;
        let export_index =
            extract_bzl_exports(&parsed.ast, &parsed.loads, &prepared.export_digests);
        let (frozen, all_names, config_reads, eval_aliases) =
            self.eval_bzl_counted(repo, path, &parsed.package, parsed.ast, &prepared.modules)?;
        alias_reads.extend(eval_aliases);
        self.record_alias_edges(&alias_reads, stack, &mut edges)?;
        self.record_config_edges(&config_reads, stack, &mut edges)?;
        let config_digest_entries: Vec<(Option<&str>, &str, &str, Option<String>)> = config_reads
            .iter()
            .map(|(obs_repo, section, key)| {
                (
                    obs_repo.as_ref().map(RepoId::as_str),
                    section.as_str(),
                    key.as_str(),
                    self.read_config_key(obs_repo.as_ref(), section, key),
                )
            })
            .collect();
        let export_digests = export_index.finalize_digests(&config_digest_entries)?;
        let transitive_sha256 = sha256_bytes(&serde_json::to_vec(&json!({
            "content": sha256,
            "deps": prepared.dep_digests,
            "config": config_digest_entries,
        }))?);
        self.cache_bzl_with_deps(
            repo,
            path,
            transitive_sha256.clone(),
            frozen,
            all_names,
            &prepared.loaded_modules,
        );
        Ok(ComputedNode {
            value: Value::BzlModule {
                content_sha256: sha256.clone(),
                loaded_bzl: prepared.loaded_modules,
                transitive_sha256,
                export_digests,
            },
            edges,
        })
    }

    pub(super) fn compute_bzl_export(
        &self,
        repo: &RepoId,
        path: &str,
        symbol: &str,
        stack: &CallStack,
    ) -> Result<ComputedNode> {
        let bzl_rec = self.demand_node(
            &Key::BzlModule {
                repo: repo.clone(),
                path: path.to_string(),
            },
            stack,
        )?;
        let Some(Value::BzlModule {
            transitive_sha256,
            export_digests,
            ..
        }) = bzl_rec.value.as_deref()
        else {
            bail!("invalid BzlModule value for '{repo}//{path}'");
        };
        let digest = export_digests
            .get(symbol)
            .cloned()
            .unwrap_or_else(|| transitive_sha256.clone());
        Ok(ComputedNode {
            value: Value::BzlExport(digest),
            edges: vec![make_edge(0, &bzl_rec)],
        })
    }

    pub(super) fn compute_build_package(
        &self,
        repo: &RepoId,
        pkg: &str,
        stack: &CallStack,
    ) -> Result<ComputedNode> {
        let build_path = if pkg.is_empty() {
            "BUILD".to_string()
        } else {
            format!("{pkg}/BUILD")
        };
        let src_rec = self.demand_node(
            &Key::SourceFile {
                repo: repo.clone(),
                path: build_path.clone(),
            },
            stack,
        )?;
        let Some(Value::SourceFile(FileObservation::File { .. })) = src_rec.value.as_deref() else {
            bail!("missing BUILD file '{repo}//{build_path}'");
        };
        let repo_root = self.repo_root_of(repo)?;
        let source = fs::read_to_string(repo_root.join(&build_path))
            .with_context(|| format!("read BUILD '{repo}//{build_path}'"))?;
        let host = SessionEvalHost::new(self);
        let (ast, loads) = parse_module(&build_path, &source, repo, pkg, false, &host)?;
        let mut alias_reads = host.take_alias_reads();
        let mut edges = vec![make_edge(0, &src_rec)];
        let prepared = self.prepare_bzl_loads(&loads, stack, &mut edges)?;
        self.counters
            .starlark_build_evals
            .fetch_add(1, Ordering::Relaxed);
        let eval_out = eval_build_file(repo, pkg, &repo_root, ast, &prepared.modules, &host)?;
        alias_reads.extend(host.take_alias_reads());
        self.record_alias_edges(&alias_reads, stack, &mut edges)?;
        for dir in eval_out.observed_dirs {
            let dir_rec = self.demand_node(
                &Key::PackageDir {
                    repo: repo.clone(),
                    pkg: dir,
                },
                stack,
            )?;
            edges.push(make_edge(edges.len(), &dir_rec));
        }
        self.record_config_edges(&eval_out.config_reads, stack, &mut edges)?;
        Ok(ComputedNode {
            value: Value::BuildPackage {
                repo: repo.clone(),
                pkg: pkg.to_string(),
                targets: eval_out.targets,
                loaded_bzl: prepared.loaded_modules,
            },
            edges,
        })
    }

    pub(super) fn compute_target_decl(
        &self,
        label: &CanonicalLabel,
        stack: &CallStack,
    ) -> Result<ComputedNode> {
        let pkg_rec = self.demand_node(
            &Key::BuildPackage {
                repo: label.repo.clone(),
                pkg: label.package.clone(),
            },
            stack,
        )?;
        let Some(Value::BuildPackage { targets, .. }) = pkg_rec.value.as_deref() else {
            bail!("invalid package value for '{label}'");
        };
        let decl = targets.get(&label.canonical()).cloned().ok_or_else(|| {
            anyhow!(
                "target '{}' not found in package '{}//{}'",
                label.canonical(),
                label.repo,
                label.package
            )
        })?;
        Ok(ComputedNode {
            value: Value::TargetDecl(decl),
            edges: vec![make_edge(0, &pkg_rec)],
        })
    }

    pub(super) fn record_alias_edges(
        &self,
        reads: &BTreeSet<(RepoId, String)>,
        stack: &CallStack,
        edges: &mut Vec<Edge>,
    ) -> Result<()> {
        for (repo, alias) in reads {
            let rec = self.demand_node(
                &Key::RepoAlias {
                    repo: repo.clone(),
                    alias: alias.clone(),
                },
                stack,
            )?;
            edges.push(make_edge(edges.len(), &rec));
        }
        Ok(())
    }

    pub(super) fn record_config_edges(
        &self,
        reads: &[(Option<RepoId>, String, String)],
        stack: &CallStack,
        edges: &mut Vec<Edge>,
    ) -> Result<()> {
        for (repo, section, key) in reads {
            let rec = self.demand_node(
                &Key::ConfigValue {
                    repo: repo.clone(),
                    section: section.clone(),
                    key: key.clone(),
                },
                stack,
            )?;
            edges.push(make_edge(edges.len(), &rec));
        }
        Ok(())
    }

    fn compute_json_module(
        &self,
        repo: &RepoId,
        path: &str,
        sha256: &str,
        src_rec: &NodeRecord,
    ) -> Result<ComputedNode> {
        self.eval_and_cache_json(repo, path, Some(sha256.to_string()))?;
        Ok(ComputedNode {
            value: Value::BzlModule {
                content_sha256: sha256.to_string(),
                loaded_bzl: Vec::new(),
                transitive_sha256: sha256.to_string(),
                export_digests: BTreeMap::from([("value".to_string(), sha256.to_string())]),
            },
            edges: vec![make_edge(0, src_rec)],
        })
    }

    fn eval_and_cache_json(
        &self,
        repo: &RepoId,
        path: &str,
        known_sha: Option<String>,
    ) -> Result<FrozenModule> {
        let root = self.repo_root_of(repo)?;
        let source = fs::read_to_string(root.join(path))
            .with_context(|| format!("read JSON '{repo}//{path}'"))?;
        let frozen = eval_json_module(&source)
            .with_context(|| format!("parse JSON module '{repo}//{path}'"))?;
        let sha = known_sha.unwrap_or_else(|| sha256_bytes(source.as_bytes()));
        self.cache_bzl_module(
            repo,
            path,
            sha,
            frozen.clone(),
            Arc::from(["value".to_string()]),
            Vec::new(),
        );
        Ok(frozen)
    }

    fn eval_bzl_counted(
        &self,
        repo: &RepoId,
        path: &str,
        package: &str,
        ast: AstModule,
        modules: &HashMap<(RepoId, String), FrozenModule>,
    ) -> Result<(
        FrozenModule,
        Vec<String>,
        Vec<(Option<RepoId>, String, String)>,
        BTreeSet<(RepoId, String)>,
    )> {
        let host = SessionEvalHost::new(self);
        self.counters
            .starlark_bzl_evals
            .fetch_add(1, Ordering::Relaxed);
        let (frozen, all_names, config_reads) =
            eval_bzl_module_with_names(repo, path, package, ast, modules, &host)?;
        Ok((frozen, all_names, config_reads, host.take_alias_reads()))
    }

    fn cache_bzl_with_deps(
        &self,
        repo: &RepoId,
        path: &str,
        sha: String,
        frozen: FrozenModule,
        all_names: Vec<String>,
        direct_deps: &[(RepoId, String)],
    ) {
        let dep_digests = self.collect_cached_dep_digests(direct_deps);
        self.cache_bzl_module(repo, path, sha, frozen, Arc::from(all_names), dep_digests);
    }

    fn load_json_uncached(&self, repo: &RepoId, path: &str) -> Result<FrozenModule> {
        let lock = self.bzl_load_lock(repo, path);
        let _guard = lock.lock();
        if let Some(module) = self.cached_bzl_if_fresh(repo, path) {
            return Ok(module);
        }
        self.eval_and_cache_json(repo, path, self.bzl_transitive_sha256(repo, path))
    }

    fn load_bzl_uncached(
        &self,
        repo: &RepoId,
        path: &str,
        visiting: &mut Vec<(RepoId, String)>,
    ) -> Result<FrozenModule> {
        let parsed = self.read_parse_bzl(repo, path)?;
        let mut modules = HashMap::new();
        let mut unique_loads = BTreeSet::new();
        for load in parsed.loads {
            unique_loads.insert((load.repo, load.path));
        }
        let direct_deps: Vec<(RepoId, String)> = unique_loads.into_iter().collect();
        // Load transitive deps before locking this module to avoid lock-ordering cycles.
        for (dep_repo, dep_path) in &direct_deps {
            let frozen = self.load_bzl_into_memory(dep_repo, dep_path, visiting)?;
            modules.insert((dep_repo.clone(), dep_path.clone()), frozen);
        }
        let lock = self.bzl_load_lock(repo, path);
        let _guard = lock.lock();
        if let Some(module) = self.cached_bzl_if_fresh(repo, path) {
            return Ok(module);
        }
        let (frozen, all_names, _, _) =
            self.eval_bzl_counted(repo, path, &parsed.package, parsed.ast, &modules)?;
        if let Some(sha) = self.bzl_transitive_sha256(repo, path) {
            self.cache_bzl_with_deps(repo, path, sha, frozen.clone(), all_names, &direct_deps);
        }
        Ok(frozen)
    }

    fn bzl_load_lock(&self, repo: &RepoId, path: &str) -> Arc<Mutex<()>> {
        self.runtime
            .bzl_load_locks
            .entry((repo.clone(), path.to_string()))
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn cache_bzl_module(
        &self,
        repo: &RepoId,
        path: &str,
        sha: String,
        module: FrozenModule,
        names: Arc<[String]>,
        dep_digests: Vec<(RepoId, String, String)>,
    ) {
        self.runtime.bzl_cache.insert(
            (repo.clone(), path.to_string()),
            (
                sha,
                CachedBzlModule {
                    module,
                    names,
                    dep_digests,
                },
            ),
        );
    }

    fn cached_bzl_if_fresh(&self, repo: &RepoId, path: &str) -> Option<FrozenModule> {
        let expected_sha = self.bzl_transitive_sha256(repo, path)?;
        let key = (repo.clone(), path.to_string());
        // Clone and drop the DashMap shard guard before calling bzl_transitive_sha256 to avoid blocking writers.
        let (module, dep_digests) = {
            let entry = self.runtime.bzl_cache.get(&key)?;
            if entry.0 != expected_sha {
                return None;
            }
            (entry.1.module.clone(), entry.1.dep_digests.clone())
        };
        let deps_fresh = dep_digests.iter().all(|(dep_repo, dep_path, dep_sha)| {
            self.bzl_transitive_sha256(dep_repo, dep_path).as_deref() == Some(dep_sha.as_str())
        });
        deps_fresh.then_some(module)
    }

    fn collect_cached_dep_digests(
        &self,
        direct_deps: &[(RepoId, String)],
    ) -> Vec<(RepoId, String, String)> {
        let mut digests = BTreeMap::new();
        for (dep_repo, dep_path) in direct_deps {
            let key = (dep_repo.clone(), dep_path.clone());
            if let Some(entry) = self.runtime.bzl_cache.get(&key) {
                digests.entry(key).or_insert_with(|| entry.0.clone());
                for (trans_repo, trans_path, trans_sha) in &entry.1.dep_digests {
                    digests
                        .entry((trans_repo.clone(), trans_path.clone()))
                        .or_insert_with(|| trans_sha.clone());
                }
            } else if let Some(sha) = self.bzl_transitive_sha256(dep_repo, dep_path) {
                digests.entry(key).or_insert(sha);
            }
        }
        digests
            .into_iter()
            .map(|((repo, path), sha)| (repo, path, sha))
            .collect()
    }

    fn bzl_transitive_sha256(&self, repo: &RepoId, path: &str) -> Option<String> {
        let encoded = Key::BzlModule {
            repo: repo.clone(),
            path: path.to_string(),
        }
        .encode();
        let rec = self.store.get_node(&encoded).ok()??;
        let Value::BzlModule {
            transitive_sha256, ..
        } = rec.value.as_deref()?
        else {
            return None;
        };
        Some(transitive_sha256.clone())
    }

    fn prepare_bzl_loads(
        &self,
        loads: &[ParsedLoad],
        stack: &CallStack,
        edges: &mut Vec<Edge>,
    ) -> Result<PreparedBzlLoads> {
        let mut modules = HashMap::new();
        let mut export_digests = BTreeMap::new();
        let mut loaded_set = BTreeSet::new();
        let mut seen_exports = BTreeSet::new();
        let mut dep_digests = Vec::new();
        for load in loads {
            loaded_set.insert((load.repo.clone(), load.path.clone()));
            if load.symbols.is_empty() {
                let dep_rec = self.demand_node(
                    &Key::BzlModule {
                        repo: load.repo.clone(),
                        path: load.path.clone(),
                    },
                    stack,
                )?;
                edges.push(make_edge(edges.len(), &dep_rec));
                let Some(Value::BzlModule {
                    transitive_sha256, ..
                }) = dep_rec.value.as_deref()
                else {
                    bail!("invalid BzlModule value for '{}//{}'", load.repo, load.path);
                };
                dep_digests.push((
                    format!("{}//{}", load.repo, load.path),
                    transitive_sha256.clone(),
                ));
            } else {
                for (_, remote) in &load.symbols {
                    let export_key = (load.repo.clone(), load.path.clone(), remote.clone());
                    if !seen_exports.insert(export_key.clone()) {
                        continue;
                    }
                    let export_rec = self.demand_node(
                        &Key::BzlExport {
                            repo: load.repo.clone(),
                            path: load.path.clone(),
                            symbol: remote.clone(),
                        },
                        stack,
                    )?;
                    edges.push(make_edge(edges.len(), &export_rec));
                    let Some(Value::BzlExport(digest)) = export_rec.value.as_deref() else {
                        bail!(
                            "invalid BzlExport value for '{}//{}:{remote}'",
                            load.repo,
                            load.path
                        );
                    };
                    dep_digests.push((
                        format!("{}//{}:{remote}", load.repo, load.path),
                        digest.clone(),
                    ));
                    export_digests.insert(export_key, digest.clone());
                }
            }
            let module_key = (load.repo.clone(), load.path.clone());
            if !modules.contains_key(&module_key) {
                let frozen = self.load_bzl_for_module(&load.repo, &load.path)?;
                modules.insert(module_key, frozen);
            }
        }
        Ok(PreparedBzlLoads {
            modules,
            export_digests,
            loaded_modules: loaded_set.into_iter().collect(),
            dep_digests,
        })
    }

    fn read_parse_bzl(&self, repo: &RepoId, path: &str) -> Result<ParsedBzlModule> {
        let root = self.repo_root_of(repo)?;
        let source = fs::read_to_string(root.join(path))
            .with_context(|| format!("read .bzl '{repo}//{path}'"))?;
        let package = parent_rel_dir(path);
        let host = SessionEvalHost::new(self);
        let (ast, loads) = parse_module(path, &source, repo, &package, true, &host)?;
        Ok(ParsedBzlModule {
            package,
            ast,
            loads,
            alias_reads: host.take_alias_reads(),
        })
    }

    fn resolve_pattern_repo(&self, from_repo: &RepoId, parsed_repo: &RepoId) -> Result<RepoId> {
        if parsed_repo == from_repo {
            return Ok(from_repo.clone());
        }
        match self
            .repo_graph
            .resolve_alias(from_repo, parsed_repo.as_str())
        {
            Ok(aliased) => Ok(aliased),
            Err(_) if self.repo_graph.get(parsed_repo).is_some() => Ok(parsed_repo.clone()),
            Err(err) => Err(err),
        }
    }
}

fn find_callable_name_in_module(
    cached: &CachedBzlModule,
    func: StarlarkValue<'_>,
) -> Option<String> {
    for text in cached.names.iter() {
        if let Ok((owned, _)) = cached.module.get_any_visibility(text)
            && owned.value().ptr_eq(func)
        {
            return Some(text.clone());
        }
    }
    None
}

fn is_json_load(path: &str) -> bool {
    path.ends_with(".json")
}

fn collect_package_targets(
    pkg_val: &Option<Arc<Value>>,
    seen: &mut HashSet<(CanonicalLabel, Option<String>)>,
    out: &mut Vec<(CanonicalLabel, Option<String>)>,
) -> Result<()> {
    let Some(Value::BuildPackage { targets, .. }) = pkg_val.as_deref() else {
        bail!("invalid BuildPackage value");
    };
    for decl in targets.values() {
        if seen.insert((decl.label.clone(), None)) {
            out.push((decl.label.clone(), None));
        }
    }
    Ok(())
}

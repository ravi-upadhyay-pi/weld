use std::collections::HashMap;
use std::fs;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use starlark::environment::FrozenModule;
use starlark::syntax::AstModule;

use super::Engine;
use super::graph::edge;
use crate::cas::sha256_hex;
use crate::label::TargetLabel;
use crate::label::parent_rel_dir;
use crate::model::Edge;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::Value;
use crate::starlark_eval::eval_build_file;
use crate::starlark_eval::eval_bzl_module;
use crate::starlark_eval::parse_module;

pub(super) const MAX_BZL_DEPTH: usize = 64;

impl Engine {
    pub(super) fn compute_bzl_module(&mut self, path: &str) -> Result<(Value, Vec<Edge>)> {
        if self.bzl_eval_depth >= MAX_BZL_DEPTH {
            bail!("bzl load depth limit ({MAX_BZL_DEPTH}) exceeded while loading '{path}'");
        }
        self.bzl_eval_depth += 1;
        let result = self.compute_bzl_module_inner(path);
        self.bzl_eval_depth -= 1;
        result
    }

    fn compute_bzl_module_inner(&mut self, path: &str) -> Result<(Value, Vec<Edge>)> {
        let src_rec = self.demand_key(&Key::SourceFile {
            path: path.to_string(),
        })?;
        let Some(Value::SourceFile(FileObservation::File { ref sha256, .. })) = src_rec.value
        else {
            bail!("missing .bzl file '{path}'");
        };
        let sha256 = sha256.clone();
        let (package, ast, loads) = self.read_parse_bzl(path)?;
        let mut edges = vec![edge(0, &src_rec)];
        let prepared = self.prepare_bzl_loads(&loads, &mut edges)?;
        let transitive_sha256 = sha256_hex(&serde_json::to_vec(&serde_json::json!({
            "content": sha256,
            "deps": prepared.digests,
        }))?);
        self.eval_and_cache_bzl(path, ast, &package, &prepared.modules)?;
        Ok((
            Value::BzlModule {
                content_sha256: sha256,
                loaded_bzl: loads,
                transitive_sha256,
            },
            edges,
        ))
    }

    pub(super) fn load_bzl_into_memory(&mut self, path: &str) -> Result<()> {
        let mut visiting = Vec::new();
        self.load_bzl_into_memory_inner(path, &mut visiting)
    }

    fn load_bzl_into_memory_inner(&mut self, path: &str, visiting: &mut Vec<String>) -> Result<()> {
        if let Some(pos) = visiting.iter().position(|seen| seen == path) {
            let mut cycle = visiting[pos..].to_vec();
            cycle.push(path.to_string());
            bail!("dependency cycle detected: {}", cycle.join(" -> "));
        }
        if visiting.len() >= MAX_BZL_DEPTH {
            bail!("bzl load depth limit ({MAX_BZL_DEPTH}) exceeded while loading '{path}'");
        }
        visiting.push(path.to_string());
        let result = (|| {
            let (package, ast, loads) = self.read_parse_bzl(path)?;
            let mut loaded_modules = HashMap::new();
            for dep_path in &loads {
                if !self.bzl_cache.contains_key(dep_path) {
                    self.load_bzl_into_memory_inner(dep_path, visiting)?;
                }
                if let Some(frozen) = self.bzl_cache.get(dep_path) {
                    loaded_modules.insert(dep_path.clone(), frozen.clone());
                }
            }
            self.eval_and_cache_bzl(path, ast, &package, &loaded_modules)
        })();
        visiting.pop();
        result
    }

    pub(super) fn compute_build_package(&mut self, package: &str) -> Result<(Value, Vec<Edge>)> {
        let build_path = if package.is_empty() {
            "BUILD".to_string()
        } else {
            format!("{package}/BUILD")
        };
        let src_rec = self.demand_key(&Key::SourceFile {
            path: build_path.clone(),
        })?;
        let Some(Value::SourceFile(FileObservation::File { .. })) = src_rec.value else {
            bail!("missing BUILD file '{build_path}'");
        };
        let source = fs::read_to_string(self.repo_root.join(&build_path))
            .with_context(|| format!("read BUILD '{build_path}'"))?;
        let (ast, loads) = parse_module(&build_path, &source, package, false)?;
        let mut edges = vec![edge(0, &src_rec)];
        let prepared = self.prepare_bzl_loads(&loads, &mut edges)?;
        self.stats.starlark_build_evals += 1;
        let eval_out = eval_build_file(ast, &self.repo_root, package, &prepared.modules)?;
        for dir in eval_out.observed_dirs {
            let dir_rec = self.demand_key(&Key::PackageDir { package: dir })?;
            edges.push(edge(edges.len(), &dir_rec));
        }
        Ok((
            Value::BuildPackage {
                package: package.to_string(),
                targets: eval_out.targets,
                loaded_bzl: loads,
            },
            edges,
        ))
    }

    pub(super) fn compute_target_decl(&mut self, label: &str) -> Result<(Value, Vec<Edge>)> {
        let parsed = TargetLabel::parse(label, "")?;
        let pkg_rec = self.demand_key(&Key::BuildPackage {
            package: parsed.package.clone(),
        })?;
        let Some(Value::BuildPackage { targets, .. }) = pkg_rec.value.as_ref() else {
            bail!("invalid package record for '{}'", parsed.package);
        };
        let decl = targets.get(&parsed.canonical()).cloned().ok_or_else(|| {
            anyhow!(
                "target '{}' not found in package '{}'",
                parsed.canonical(),
                parsed.package
            )
        })?;
        Ok((Value::TargetDecl(decl), vec![edge(0, &pkg_rec)]))
    }

    fn prepare_bzl_loads(
        &mut self,
        loads: &[String],
        edges: &mut Vec<Edge>,
    ) -> Result<PreparedBzlLoads> {
        let mut modules = HashMap::new();
        let mut digests = Vec::with_capacity(loads.len());
        for dep_path in loads {
            let dep_rec = self.demand_key(&Key::BzlModule {
                path: dep_path.clone(),
            })?;
            edges.push(edge(edges.len(), &dep_rec));
            let Some(Value::BzlModule {
                transitive_sha256, ..
            }) = dep_rec.value.as_ref()
            else {
                bail!("invalid module value for '{dep_path}'");
            };
            digests.push((dep_path.clone(), transitive_sha256.clone()));
            let frozen = self
                .bzl_cache
                .get(dep_path)
                .cloned()
                .ok_or_else(|| anyhow!("missing frozen module for '{dep_path}'"))?;
            modules.insert(dep_path.clone(), frozen);
        }
        Ok(PreparedBzlLoads { modules, digests })
    }

    fn read_parse_bzl(&self, path: &str) -> Result<(String, AstModule, Vec<String>)> {
        let source = fs::read_to_string(self.repo_root.join(path))
            .with_context(|| format!("read .bzl '{path}'"))?;
        let package = parent_rel_dir(path);
        let (ast, loads) = parse_module(path, &source, &package, true)?;
        Ok((package, ast, loads))
    }

    fn eval_and_cache_bzl(
        &mut self,
        path: &str,
        ast: AstModule,
        package: &str,
        modules: &HashMap<String, FrozenModule>,
    ) -> Result<()> {
        self.stats.starlark_bzl_evals += 1;
        let frozen = eval_bzl_module(ast, package, modules)?;
        self.bzl_cache.insert(path.to_string(), frozen);
        Ok(())
    }
}

struct PreparedBzlLoads {
    modules: HashMap<String, FrozenModule>,
    digests: Vec<(String, String)>,
}

use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::hash::Hash;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::Value as JsonValue;
use starlark::any::ProvidesStaticType;
use starlark::collections::StarlarkHasher;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::starlark_module;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::StarlarkValue;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::starlark_value;

use crate::model::ArtifactId;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::ProviderMap;
use crate::model::label::normalize_rel_path;
use crate::model::label::parent_rel_dir;
use crate::starlark::conv_cmd_json::json_to_starlark;
use crate::starlark::impl_simple_alloc;
use crate::starlark::providers::ProviderInstance;
use crate::starlark::providers::ProviderType;

/// Starlark wrapper around a source, declared, or projected `ArtifactId`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct StarlarkArtifact {
    pub id: ArtifactId,
    pub as_output: bool,
}

/// Starlark wrapper around a canonical target label with optional subtarget and display repo name.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct StarlarkLabel {
    pub label: CanonicalLabel,
    pub sub_target: Option<String>,
    pub repo_display: String,
}

/// Starlark wrapper representing a resolved dependency and its providers.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct StarlarkDep {
    pub label: CanonicalLabel,
    pub sub_target: Option<String>,
    pub repo_display: String,
    pub providers: ProviderMap,
}

/// Read-only materialized artifact handle passed to `dynamic_output` callbacks.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct DynamicInputArtifact {
    pub id: ArtifactId,
    pub content: String,
}

impl StarlarkArtifact {
    /// Wraps `id` as an input artifact.
    pub fn new(id: ArtifactId) -> Self {
        Self {
            id,
            as_output: false,
        }
    }

    /// Returns the package-relative short path for sources or output short path for declared artifacts.
    pub fn short_path(&self) -> &str {
        self.id.short_path()
    }

    fn basename(&self) -> &str {
        let path = self.short_path();
        path.rsplit('/').next().unwrap_or(path)
    }

    fn dirname(&self) -> String {
        parent_rel_dir(self.short_path())
    }

    fn is_dir(&self) -> bool {
        matches!(self.id, ArtifactId::Declared { is_dir: true, .. })
    }

    fn extension(&self) -> &str {
        let base = self.basename();
        match base.rfind('.') {
            Some(idx) if idx > 0 => &base[idx..],
            _ => "",
        }
    }
}

impl StarlarkLabel {
    /// Creates a new `StarlarkLabel` with an optional subtarget and root repo display name.
    pub fn new(label: CanonicalLabel, sub_target: Option<String>) -> Self {
        let repo_display = label.repo.as_str().to_string();
        Self {
            label,
            sub_target,
            repo_display,
        }
    }

    /// Creates a `StarlarkLabel` displaying `root_repo_name` from `ctx.label.repo` for root targets.
    pub fn with_root_repo_name(
        label: CanonicalLabel,
        sub_target: Option<String>,
        root_repo_name: &str,
    ) -> Self {
        let repo_display = resolve_repo_display(&label, root_repo_name);
        Self {
            label,
            sub_target,
            repo_display,
        }
    }

    /// Formats this label in canonical `//pkg:name` or `//pkg:name[sub]` form.
    pub fn display_string(&self) -> String {
        format_label_with_subtarget(&self.label, self.sub_target.as_deref())
    }
}

impl StarlarkDep {
    /// Creates a `StarlarkDep` carrying the root repo's declared display name.
    pub fn new(
        label: CanonicalLabel,
        sub_target: Option<String>,
        providers: ProviderMap,
        root_repo_name: &str,
    ) -> Self {
        let repo_display = resolve_repo_display(&label, root_repo_name);
        Self {
            label,
            sub_target,
            repo_display,
            providers,
        }
    }
}

impl DynamicInputArtifact {
    /// Wraps materialized UTF-8 file contents for a `dynamic_output` callback input.
    pub fn new(id: ArtifactId, content: String) -> Self {
        Self { id, content }
    }
}

impl Display for StarlarkArtifact {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "artifact({})", self.id.canonical_rel_path())
    }
}

impl Display for StarlarkLabel {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_string())
    }
}

impl Display for StarlarkDep {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "dep({})",
            format_label_with_subtarget(&self.label, self.sub_target.as_deref())
        )
    }
}

impl Display for DynamicInputArtifact {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "artifact_value({})", self.id.canonical_rel_path())
    }
}

#[starlark_value(type = "artifact")]
impl<'v> StarlarkValue<'v> for StarlarkArtifact {
    fn equals(&self, other: Value<'v>) -> starlark::Result<bool> {
        Ok(other
            .downcast_ref::<StarlarkArtifact>()
            .is_some_and(|rhs| self.id == rhs.id))
    }

    fn write_hash(&self, hasher: &mut StarlarkHasher) -> starlark::Result<()> {
        self.id.hash(hasher);
        Ok(())
    }

    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "short_path" => Some(heap.alloc(self.short_path())),
            "basename" => Some(heap.alloc(self.basename())),
            "dirname" => Some(heap.alloc(self.dirname())),
            "extension" => Some(heap.alloc(self.extension())),
            "is_dir" => Some(Value::new_bool(self.is_dir())),
            "is_source" => Some(Value::new_bool(matches!(
                self.id,
                ArtifactId::Source { .. }
            ))),
            "owner" => match self.id.base_declared() {
                Some((owner, _, _)) => {
                    Some(heap.alloc(StarlarkLabel::new(owner.target.clone(), None)))
                }
                None => Some(Value::new_none()),
            },
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        matches!(
            attribute,
            "short_path" | "basename" | "dirname" | "extension" | "is_dir" | "is_source" | "owner"
        )
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("artifact", artifact_methods);
        Some(RES.methods())
    }
}

#[starlark_value(type = "label")]
impl<'v> StarlarkValue<'v> for StarlarkLabel {
    fn equals(&self, other: Value<'v>) -> starlark::Result<bool> {
        Ok(other
            .downcast_ref::<StarlarkLabel>()
            .is_some_and(|rhs| self.label == rhs.label && self.sub_target == rhs.sub_target))
    }

    fn write_hash(&self, hasher: &mut StarlarkHasher) -> starlark::Result<()> {
        self.label.hash(hasher);
        self.sub_target.hash(hasher);
        Ok(())
    }

    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "name" => Some(heap.alloc(self.label.name.as_str())),
            "package" => Some(heap.alloc(self.label.package.as_str())),
            "repo" => Some(heap.alloc(self.repo_display.as_str())),
            "sub_target" => match &self.sub_target {
                Some(sub) => Some(heap.alloc(sub.as_str())),
                None => Some(Value::new_none()),
            },
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        matches!(attribute, "name" | "package" | "repo" | "sub_target")
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("label", label_methods);
        Some(RES.methods())
    }
}

#[starlark_value(type = "dependency")]
impl<'v> StarlarkValue<'v> for StarlarkDep {
    fn at(&self, index: Value<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let prov_id = provider_id_from_key(index).map_err(starlark::Error::new_other)?;
        let Some(fields) = self.providers.get(&prov_id) else {
            return Err(starlark::Error::new_other(anyhow!(
                "dependency '{}' does not provide {prov_id}",
                self.label.canonical()
            )));
        };
        Ok(heap.alloc(ProviderInstance::from_id(prov_id, fields.clone())))
    }

    fn is_in(&self, other: Value<'v>) -> starlark::Result<bool> {
        let prov_id = provider_id_from_key(other).map_err(starlark::Error::new_other)?;
        Ok(self.providers.contains(&prov_id))
    }

    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "label" => Some(heap.alloc(StarlarkLabel {
                label: self.label.clone(),
                sub_target: self.sub_target.clone(),
                repo_display: self.repo_display.clone(),
            })),
            "providers" => {
                let list: Vec<Value<'v>> = self
                    .providers
                    .iter()
                    .map(|(id, fields)| {
                        heap.alloc(ProviderInstance::from_id(id.clone(), fields.clone()))
                    })
                    .collect();
                Some(heap.alloc(list))
            }
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        matches!(attribute, "label" | "providers")
    }
}

#[starlark_value(type = "artifact_value")]
impl<'v> StarlarkValue<'v> for DynamicInputArtifact {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("artifact_value", dynamic_input_methods);
        Some(RES.methods())
    }
}

impl_simple_alloc!(
    StarlarkArtifact,
    StarlarkLabel,
    StarlarkDep,
    DynamicInputArtifact,
);

#[starlark_module]
fn artifact_methods(builder: &mut MethodsBuilder) {
    fn as_output<'v>(this: Value<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let art = this.downcast_ref::<StarlarkArtifact>().expect("artifact");
        Ok(heap.alloc(StarlarkArtifact {
            id: art.id.clone(),
            as_output: true,
        }))
    }

    fn project<'v>(this: Value<'v>, sub_path: &str, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let art = this.downcast_ref::<StarlarkArtifact>().expect("artifact");
        let norm = normalize_rel_path(sub_path).map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(StarlarkArtifact::new(ArtifactId::projected(
            art.id.clone(),
            norm,
        ))))
    }
}

#[starlark_module]
fn label_methods(builder: &mut MethodsBuilder) {
    fn raw_target(this: Value<'_>) -> starlark::Result<String> {
        let label = this.downcast_ref::<StarlarkLabel>().expect("label");
        Ok(label.label.canonical())
    }
}

#[starlark_module]
fn dynamic_input_methods(builder: &mut MethodsBuilder) {
    fn read_string<'v>(this: Value<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let handle = this
            .downcast_ref::<DynamicInputArtifact>()
            .expect("artifact_value");
        Ok(heap.alloc(handle.content.as_str()))
    }

    fn read_json<'v>(this: Value<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let handle = this
            .downcast_ref::<DynamicInputArtifact>()
            .expect("artifact_value");
        let parsed: JsonValue =
            serde_json::from_str(&handle.content).map_err(starlark::Error::new_other)?;
        Ok(json_to_starlark(&parsed, heap))
    }
}

pub(crate) fn format_label_with_subtarget(
    label: &CanonicalLabel,
    sub_target: Option<&str>,
) -> String {
    match sub_target {
        Some(sub) => format!("{}[{sub}]", label.canonical()),
        None => label.canonical(),
    }
}

fn resolve_repo_display(label: &CanonicalLabel, root_repo_name: &str) -> String {
    if label.repo.is_root() && !root_repo_name.is_empty() {
        return root_repo_name.to_string();
    }
    label.repo.as_str().to_string()
}

fn provider_id_from_key(key: Value<'_>) -> Result<CanonicalProviderId> {
    if let Some(prov_type) = key.downcast_ref::<ProviderType>() {
        return prov_type.canonical_id();
    }
    bail!(
        "dependency indexing expects a provider type, got '{}'",
        key.get_type()
    )
}

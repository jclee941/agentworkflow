//! Dynamic multi-provider model routing, discovery catalog, and directive formatting.
//!
//! Zero external runtime dependencies and strictly fail-open. Hook paths never spawn
//! subprocesses; they only perform bounded reads of `routing.json` and `_models_cache.json`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::classifier::Classification;
use crate::state::{
    acquire_lock, atomic_write_json, now_secs, resolve_state_dir, truncate_chars, try_acquire_lock,
};

pub const ROUTING_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_CACHE_TTL_SECS: u64 = 86_400;
pub const DEFAULT_DEEPSEEK_DRIVER: &str = "opencode";
pub const MODELS_CACHE_FILE: &str = "_models_cache.json";
pub const ROUTING_CONFIG_FILE: &str = "routing.json";
pub const ROUTING_TOOL_NAMES: &[&str] = &[
    "orchestrator_capabilities",
    "mcp_t3-code_orchestrator_capabilities",
    "mcp__t3_code__orchestrator_capabilities",
];

const MAX_ROUTING_CONFIG_BYTES: u64 = 64 * 1024;
const MAX_CATALOG_BYTES: u64 = 256 * 1024;
const MAX_MODEL_ID_CHARS: usize = 128;
const MAX_PROVIDER_CHARS: usize = 64;
const MAX_MODELS_PER_PROVIDER: usize = 256;

const DEFAULT_PREFERRED_PREFIXES: &[&str] = &["opencode-go/", "opencode/", "deepseek/"];

const DEFAULT_GEMINI_QUICK: &str = "gemini-4-hydrogen-medium";
const DEFAULT_GEMINI_RESEARCH: &str = "gemini-4-hydrogen-high";
const DEFAULT_GEMINI_OPS: &str = "gemini-helium-medium";
const DEFAULT_GEMINI_VISUAL: &str = "gemini-helium-high";
const DEFAULT_GEMINI_DEEP: &str = "gemini-4-neon-high";
const DEFAULT_GEMINI_XHIGH: &str = "gemini-4-neon-xhigh";
const DEFAULT_GEMINI_VERIFIER: &str = "gemini-4-neon-xhigh";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GeminiModelOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quick: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub research: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ops: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visual: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deep: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xhigh: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier: Option<String>,
}

impl GeminiModelOverrides {
    pub fn normalize(&mut self) {
        self.quick = clean_opt_str(self.quick.take(), MAX_MODEL_ID_CHARS);
        self.research = clean_opt_str(self.research.take(), MAX_MODEL_ID_CHARS);
        self.ops = clean_opt_str(self.ops.take(), MAX_MODEL_ID_CHARS);
        self.visual = clean_opt_str(self.visual.take(), MAX_MODEL_ID_CHARS);
        self.deep = clean_opt_str(self.deep.take(), MAX_MODEL_ID_CHARS);
        self.xhigh = clean_opt_str(self.xhigh.take(), MAX_MODEL_ID_CHARS);
        self.verifier = clean_opt_str(self.verifier.take(), MAX_MODEL_ID_CHARS);
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DeepSeekModelOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deep: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier: Option<String>,
}

impl DeepSeekModelOverrides {
    pub fn normalize(&mut self) {
        self.deep = clean_opt_str(self.deep.take(), MAX_MODEL_ID_CHARS);
        self.fast = clean_opt_str(self.fast.take(), MAX_MODEL_ID_CHARS);
        self.verifier = clean_opt_str(self.verifier.take(), MAX_MODEL_ID_CHARS);
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CategoryProviderOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quick: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub research: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ops: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visual: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deep: Option<String>,
}

impl CategoryProviderOverrides {
    pub fn normalize(&mut self) {
        self.quick = self.quick.take().and_then(|s| normalize_provider_choice(&s));
        self.research = self
            .research
            .take()
            .and_then(|s| normalize_provider_choice(&s));
        self.ops = self.ops.take().and_then(|s| normalize_provider_choice(&s));
        self.visual = self.visual.take().and_then(|s| normalize_provider_choice(&s));
        self.deep = self.deep.take().and_then(|s| normalize_provider_choice(&s));
    }
}

/// Sparse routing overrides shared by `~/.config/agentworkflow/routing.json`
/// and `.agentworkflow.json`'s `routing` field.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RoutingOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deepseek_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deepseek_driver: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deepseek_provider_instance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deepseek_preferred_prefixes: Option<Vec<String>>,
    pub deepseek_models: DeepSeekModelOverrides,
    pub gemini_models: GeminiModelOverrides,
    pub category_providers: CategoryProviderOverrides,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cross_review: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_driver: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_provider_instance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_ttl_secs: Option<u64>,
}

impl RoutingOverride {
    pub fn normalize(&mut self) {
        self.mode = self.mode.take().and_then(|s| normalize_mode_str(&s));
        self.deepseek_driver = clean_opt_str(self.deepseek_driver.take(), MAX_PROVIDER_CHARS)
            .map(|s| s.to_ascii_lowercase());
        self.deepseek_provider_instance =
            clean_opt_str(self.deepseek_provider_instance.take(), MAX_PROVIDER_CHARS);
        self.deepseek_preferred_prefixes = self.deepseek_preferred_prefixes.take().and_then(|list| {
            let cleaned: Vec<String> = list
                .into_iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if cleaned.is_empty() {
                None
            } else {
                Some(cleaned)
            }
        });
        self.deepseek_models.normalize();
        self.gemini_models.normalize();
        self.category_providers.normalize();
        self.cross_review = self
            .cross_review
            .take()
            .and_then(|s| normalize_cross_review_choice(&s));
        self.review_driver = clean_opt_str(self.review_driver.take(), MAX_PROVIDER_CHARS)
            .map(|s| s.to_ascii_lowercase());
        self.review_provider_instance =
            clean_opt_str(self.review_provider_instance.take(), MAX_PROVIDER_CHARS);
        self.review_model = clean_opt_str(self.review_model.take(), MAX_MODEL_ID_CHARS);
        if self.cache_ttl_secs == Some(0) {
            self.cache_ttl_secs = None;
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EffectiveRoutingConfig {
    pub mode: String,
    pub deepseek_enabled: bool,
    pub deepseek_driver: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deepseek_provider_instance: Option<String>,
    pub deepseek_preferred_prefixes: Vec<String>,
    pub deepseek_models: DeepSeekModelOverrides,
    pub gemini_quick: String,
    pub gemini_research: String,
    pub gemini_ops: String,
    pub gemini_visual: String,
    pub gemini_deep: String,
    pub gemini_xhigh: String,
    pub gemini_verifier: String,
    pub category_quick: String,
    pub category_research: String,
    pub category_ops: String,
    pub category_visual: String,
    pub category_deep: String,
    pub cross_review: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_driver: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_provider_instance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_model: Option<String>,
    pub cache_ttl_secs: u64,
}

impl Default for EffectiveRoutingConfig {
    fn default() -> Self {
        Self {
            mode: "hybrid".to_string(),
            deepseek_enabled: true,
            deepseek_driver: DEFAULT_DEEPSEEK_DRIVER.to_string(),
            deepseek_provider_instance: None,
            deepseek_preferred_prefixes: DEFAULT_PREFERRED_PREFIXES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            deepseek_models: DeepSeekModelOverrides::default(),
            gemini_quick: DEFAULT_GEMINI_QUICK.to_string(),
            gemini_research: DEFAULT_GEMINI_RESEARCH.to_string(),
            gemini_ops: DEFAULT_GEMINI_OPS.to_string(),
            gemini_visual: DEFAULT_GEMINI_VISUAL.to_string(),
            gemini_deep: DEFAULT_GEMINI_DEEP.to_string(),
            gemini_xhigh: DEFAULT_GEMINI_XHIGH.to_string(),
            gemini_verifier: DEFAULT_GEMINI_VERIFIER.to_string(),
            category_quick: "hybrid".to_string(),
            category_research: "hybrid".to_string(),
            category_ops: "hybrid".to_string(),
            category_visual: "gemini".to_string(),
            category_deep: "hybrid".to_string(),
            cross_review: "hybrid".to_string(),
            review_driver: None,
            review_provider_instance: None,
            review_model: None,
            cache_ttl_secs: DEFAULT_CACHE_TTL_SECS,
        }
    }
}

impl EffectiveRoutingConfig {
    pub fn apply_override(&mut self, ov: &RoutingOverride) {
        if let Some(ref m) = ov.mode {
            if let Some(norm) = normalize_mode_str(m) {
                self.mode = norm;
            }
        }
        if let Some(enabled) = ov.deepseek_enabled {
            self.deepseek_enabled = enabled;
        }
        if let Some(ref driver) = clean_opt_ref(ov.deepseek_driver.as_deref(), MAX_PROVIDER_CHARS) {
            self.deepseek_driver = driver.to_ascii_lowercase();
        }
        if let Some(ref inst) =
            clean_opt_ref(ov.deepseek_provider_instance.as_deref(), MAX_PROVIDER_CHARS)
        {
            self.deepseek_provider_instance = Some(inst.clone());
        }
        if let Some(ref prefixes) = ov.deepseek_preferred_prefixes {
            let cleaned: Vec<String> = prefixes
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if !cleaned.is_empty() {
                self.deepseek_preferred_prefixes = cleaned;
            }
        }
        if let Some(v) = clean_opt_ref(ov.deepseek_models.deep.as_deref(), MAX_MODEL_ID_CHARS) {
            self.deepseek_models.deep = Some(v);
        }
        if let Some(v) = clean_opt_ref(ov.deepseek_models.fast.as_deref(), MAX_MODEL_ID_CHARS) {
            self.deepseek_models.fast = Some(v);
        }
        if let Some(v) = clean_opt_ref(ov.deepseek_models.verifier.as_deref(), MAX_MODEL_ID_CHARS) {
            self.deepseek_models.verifier = Some(v);
        }
        if let Some(v) = clean_opt_ref(ov.gemini_models.quick.as_deref(), MAX_MODEL_ID_CHARS) {
            self.gemini_quick = v;
        }
        if let Some(v) = clean_opt_ref(ov.gemini_models.research.as_deref(), MAX_MODEL_ID_CHARS) {
            self.gemini_research = v;
        }
        if let Some(v) = clean_opt_ref(ov.gemini_models.ops.as_deref(), MAX_MODEL_ID_CHARS) {
            self.gemini_ops = v;
        }
        if let Some(v) = clean_opt_ref(ov.gemini_models.visual.as_deref(), MAX_MODEL_ID_CHARS) {
            self.gemini_visual = v;
        }
        if let Some(v) = clean_opt_ref(ov.gemini_models.deep.as_deref(), MAX_MODEL_ID_CHARS) {
            self.gemini_deep = v;
        }
        if let Some(v) = clean_opt_ref(ov.gemini_models.xhigh.as_deref(), MAX_MODEL_ID_CHARS) {
            self.gemini_xhigh = v;
        }
        if let Some(v) = clean_opt_ref(ov.gemini_models.verifier.as_deref(), MAX_MODEL_ID_CHARS) {
            self.gemini_verifier = v;
        }
        if let Some(v) = ov
            .category_providers
            .quick
            .as_deref()
            .and_then(normalize_provider_choice)
        {
            self.category_quick = v;
        }
        if let Some(v) = ov
            .category_providers
            .research
            .as_deref()
            .and_then(normalize_provider_choice)
        {
            self.category_research = v;
        }
        if let Some(v) = ov
            .category_providers
            .ops
            .as_deref()
            .and_then(normalize_provider_choice)
        {
            self.category_ops = v;
        }
        if let Some(v) = ov
            .category_providers
            .visual
            .as_deref()
            .and_then(normalize_provider_choice)
        {
            self.category_visual = v;
        }
        if let Some(v) = ov
            .category_providers
            .deep
            .as_deref()
            .and_then(normalize_provider_choice)
        {
            self.category_deep = v;
        }
        if let Some(v) = ov
            .cross_review
            .as_deref()
            .and_then(normalize_cross_review_choice)
        {
            self.cross_review = v;
        }
        if let Some(ref drv) = clean_opt_ref(ov.review_driver.as_deref(), MAX_PROVIDER_CHARS) {
            self.review_driver = Some(drv.to_ascii_lowercase());
        }
        if let Some(ref inst) =
            clean_opt_ref(ov.review_provider_instance.as_deref(), MAX_PROVIDER_CHARS)
        {
            self.review_provider_instance = Some(inst.clone());
        }
        if let Some(v) = clean_opt_ref(ov.review_model.as_deref(), MAX_MODEL_ID_CHARS) {
            self.review_model = Some(v);
        }
        if let Some(ttl) = ov.cache_ttl_secs {
            if ttl > 0 {
                self.cache_ttl_secs = ttl;
            }
        }
    }

    pub fn category_provider_for(&self, category: &str) -> &str {
        match category {
            "quick" => self.category_quick.as_str(),
            "research" => self.category_research.as_str(),
            "ops" => self.category_ops.as_str(),
            "visual" => self.category_visual.as_str(),
            "deep" => self.category_deep.as_str(),
            _ => "hybrid",
        }
    }

    pub fn gemini_worker_for(&self, category: &str) -> &str {
        match category {
            "quick" => self.gemini_quick.as_str(),
            "research" => self.gemini_research.as_str(),
            "ops" => self.gemini_ops.as_str(),
            "visual" => self.gemini_visual.as_str(),
            "deep" => self.gemini_deep.as_str(),
            _ => self.gemini_visual.as_str(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DiscoveredProvider {
    pub driver_kind: String,
    pub available: bool,
    pub models: Vec<String>,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ModelCatalog {
    pub schema_version: u32,
    pub updated_at: f64,
    pub providers: Vec<DiscoveredProvider>,
}

impl Default for ModelCatalog {
    fn default() -> Self {
        Self {
            schema_version: ROUTING_SCHEMA_VERSION,
            updated_at: 0.0,
            providers: Vec::new(),
        }
    }
}

impl ModelCatalog {
    pub fn find_provider(&self, driver_kind: &str) -> Option<&DiscoveredProvider> {
        let target = driver_kind.trim();
        self.providers
            .iter()
            .find(|p| p.driver_kind.eq_ignore_ascii_case(target))
    }
}

#[derive(Debug, Clone)]
pub struct CatalogStore {
    path: PathBuf,
}

impl CatalogStore {
    pub fn new(state_dir: Option<&Path>) -> Self {
        let dir = resolve_state_dir(state_dir);
        Self {
            path: dir.join(MODELS_CACHE_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load_unlocked(&self) -> Option<ModelCatalog> {
        let mut file = File::open(&self.path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_CATALOG_BYTES {
            return None;
        }
        let mut raw = String::new();
        file.read_to_string(&mut raw).ok()?;
        if raw.trim().is_empty() {
            return None;
        }
        let mut catalog: ModelCatalog = serde_json::from_str(&raw).ok()?;
        if catalog.schema_version != 0 && catalog.schema_version != ROUTING_SCHEMA_VERSION {
            return None;
        }
        if catalog.schema_version == 0 {
            catalog.schema_version = ROUTING_SCHEMA_VERSION;
        }
        Some(catalog)
    }

    /// Fast, bounded, fail-open read of `_models_cache.json`. Never spawns subprocesses.
    pub fn load(&self) -> Option<ModelCatalog> {
        self.load_unlocked()
    }

    pub fn save(&self, catalog: &ModelCatalog) -> io::Result<()> {
        let _lock = acquire_lock(&self.path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "catalog lock busy"))?;
        let mut copy = catalog.clone();
        copy.schema_version = ROUTING_SCHEMA_VERSION;
        if copy.updated_at == 0.0 {
            copy.updated_at = now_secs();
        }
        atomic_write_json(&self.path, &copy)
    }

    /// Locked read-modify-write for CLI catalog updates.
    pub fn update<F>(&self, f: F) -> io::Result<ModelCatalog>
    where
        F: FnOnce(&mut ModelCatalog),
    {
        let _lock = acquire_lock(&self.path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "catalog lock busy"))?;
        let mut catalog = self.load_unlocked().unwrap_or_default();
        f(&mut catalog);
        catalog.schema_version = ROUTING_SCHEMA_VERSION;
        if catalog.updated_at == 0.0 {
            catalog.updated_at = now_secs();
        }
        atomic_write_json(&self.path, &catalog)?;
        Ok(catalog)
    }

    /// Non-blocking locked read-modify-write for synchronous `PostToolUse` hooks.
    pub fn update_nonblocking<F>(&self, f: F) -> bool
    where
        F: FnOnce(&mut ModelCatalog),
    {
        let Some(_lock) = try_acquire_lock(&self.path) else {
            return false;
        };
        let mut catalog = self.load_unlocked().unwrap_or_default();
        f(&mut catalog);
        catalog.schema_version = ROUTING_SCHEMA_VERSION;
        if catalog.updated_at == 0.0 {
            catalog.updated_at = now_secs();
        }
        atomic_write_json(&self.path, &catalog).is_ok()
    }

    pub fn clear(&self) -> io::Result<bool> {
        let _lock = acquire_lock(&self.path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "catalog lock busy"))?;
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptProviderPref {
    Auto,
    PreferGemini,
    PreferDeepSeek,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveMode {
    Hybrid,
    Gemini,
    DeepSeek,
}

impl EffectiveMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hybrid => "hybrid",
            Self::Gemini => "gemini",
            Self::DeepSeek => "deepseek",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeepSeekTier {
    Deep,
    Fast,
    Verifier,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GeminiResolvedModels {
    pub worker: String,
    pub quick: String,
    pub research: String,
    pub ops: String,
    pub visual: String,
    pub deep: String,
    pub xhigh: String,
    pub verifier: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeepSeekResolvedModels {
    pub driver_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deep_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier_model: Option<String>,
    /// `"pin" | "catalog" | "discover"`
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_available: Option<bool>,
    pub catalog_stale: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewResolvedModel {
    /// `"web2api" | "deepseek" | "gemini" | "opencode"`
    pub provider: String,
    pub driver_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `"pin" | "catalog" | "discover" | "gemini"`
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedRouting {
    pub mode: EffectiveMode,
    pub configured_mode: String,
    pub prompt_pref: PromptProviderPref,
    pub deepseek_enabled: bool,
    pub category: String,
    pub category_provider: String,
    pub cross_review: String,
    pub gemini: GeminiResolvedModels,
    pub deepseek: DeepSeekResolvedModels,
    pub review: ReviewResolvedModel,
}

impl ResolvedRouting {
    pub fn deepseek_model_for(&self, tier: DeepSeekTier) -> Option<&str> {
        match tier {
            DeepSeekTier::Deep => self.deepseek.deep_model.as_deref(),
            DeepSeekTier::Fast => self.deepseek.fast_model.as_deref(),
            DeepSeekTier::Verifier => self.deepseek.verifier_model.as_deref(),
        }
    }

    pub fn format_deepseek_target(&self, tier: DeepSeekTier) -> String {
        let mut fields = Vec::new();
        if let Some(ref inst) = self.deepseek.provider_instance_id {
            fields.push(format!("providerInstanceId:'{}'", inst));
        } else {
            fields.push(format!("driverKind:'{}'", self.deepseek.driver_kind));
        }
        if let Some(model) = self.deepseek_model_for(tier) {
            fields.push(format!("model:'{}'", model));
            format!("target:{{{}}}", fields.join(", "))
        } else {
            format!(
                "target:{{{}}} [discover via orchestrator_capabilities(search:'deepseek')]",
                fields.join(", ")
            )
        }
    }

    pub fn format_review_target(&self) -> String {
        let mut fields = Vec::new();
        if let Some(ref inst) = self.review.provider_instance_id {
            fields.push(format!("providerInstanceId:'{}'", inst));
        } else {
            fields.push(format!("driverKind:'{}'", self.review.driver_kind));
        }
        if let Some(ref model) = self.review.model {
            fields.push(format!("model:'{}'", model));
            format!("target:{{{}}}", fields.join(", "))
        } else if self.review.provider == "deepseek" || self.cross_review == "deepseek" {
            format!(
                "target:{{{}}} [discover via orchestrator_capabilities(search:'deepseek')]",
                fields.join(", ")
            )
        } else if self.cross_review == "web2api" {
            format!(
                "target:{{{}}} [discover via orchestrator_capabilities(search:'web2api')]",
                fields.join(", ")
            )
        } else {
            format!(
                "target:{{{}}} [discover via orchestrator_capabilities(search:'web2api') or search:'deepseek']",
                fields.join(", ")
            )
        }
    }

    pub fn format_deepseek_worker_target(&self) -> String {
        let tier = if self.category == "deep" {
            DeepSeekTier::Deep
        } else {
            DeepSeekTier::Fast
        };
        self.format_deepseek_target(tier)
    }

    pub fn category_route_label(&self, is_codex: bool) -> &'static str {
        if self.category == "research" {
            return "read-only";
        }
        if is_codex {
            return match self.category.as_str() {
                "deep" | "visual" | "ops" => "delegate_task",
                _ if self.mode == EffectiveMode::DeepSeek
                    && self.category_provider != "gemini" =>
                {
                    "delegate_task"
                }
                _ => "single",
            };
        }
        match self.mode {
            EffectiveMode::Gemini => match self.category.as_str() {
                "deep" | "visual" | "ops" => "swarm",
                _ => "single",
            },
            EffectiveMode::DeepSeek => {
                if self.category_provider == "gemini" {
                    match self.category.as_str() {
                        "deep" | "visual" | "ops" => "swarm",
                        _ => "single",
                    }
                } else {
                    "delegate_task"
                }
            }
            EffectiveMode::Hybrid => match self.category.as_str() {
                "deep" | "ops" | "visual" => match self.category_provider.as_str() {
                    "deepseek" => "delegate_task",
                    "gemini" => "swarm",
                    _ => "swarm+delegate_task",
                },
                _ => "single",
            },
        }
    }
}

fn clean_opt_str(val: Option<String>, max_chars: usize) -> Option<String> {
    val.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(truncate_chars(trimmed, max_chars))
        }
    })
}

fn clean_opt_ref(val: Option<&str>, max_chars: usize) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, max_chars))
}

/// Normalize routing mode string (`"hybrid" | "auto" | "gemini" | "deepseek"`).
pub fn normalize_mode_str(raw: &str) -> Option<String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hybrid" | "auto" => Some("hybrid".to_string()),
        "gemini" | "gemini-only" | "gemini_only" => Some("gemini".to_string()),
        "deepseek" | "deepseek-only" | "deepseek_only" => Some("deepseek".to_string()),
        _ => None,
    }
}

/// Normalize provider preference string (`"hybrid" | "gemini" | "deepseek"`).
pub fn normalize_provider_choice(raw: &str) -> Option<String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hybrid" | "auto" => Some("hybrid".to_string()),
        "gemini" => Some("gemini".to_string()),
        "deepseek" => Some("deepseek".to_string()),
        _ => None,
    }
}

/// Normalize cross-review preference string (`"hybrid" | "web2api" | "gemini" | "deepseek"`).
pub fn normalize_cross_review_choice(raw: &str) -> Option<String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hybrid" | "auto" => Some("hybrid".to_string()),
        "web2api" | "web2api-neon" | "web2api_neon" | "neon" => Some("web2api".to_string()),
        "gemini" => Some("gemini".to_string()),
        "deepseek" => Some("deepseek".to_string()),
        _ => None,
    }
}

fn parse_bool_env(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Resolve global routing config path:
/// `AGENTWORKFLOW_ROUTING_CONFIG` > absolute `XDG_CONFIG_HOME` > `HOME/.config/agentworkflow/routing.json`.
pub fn resolve_global_routing_config_path() -> PathBuf {
    if let Ok(explicit) = env::var("AGENTWORKFLOW_ROUTING_CONFIG") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_absolute() {
            return PathBuf::from(trimmed)
                .join("agentworkflow")
                .join(ROUTING_CONFIG_FILE);
        }
    }
    let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join(".config")
        .join("agentworkflow")
        .join(ROUTING_CONFIG_FILE)
}

fn read_routing_override_file(path: &Path) -> Option<RoutingOverride> {
    let mut file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_ROUTING_CONFIG_BYTES {
        return None;
    }
    let mut raw = String::new();
    file.read_to_string(&mut raw).ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    let mut ov: RoutingOverride = serde_json::from_str(&raw).ok()?;
    ov.normalize();
    Some(ov)
}

/// Strict reader for mutating `routing.json`: defaults ONLY on missing or empty file,
/// refusing to silently clobber corrupt, oversized, or non-file targets.
fn read_routing_override_strict(path: &Path) -> io::Result<RoutingOverride> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(RoutingOverride::default()),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("routing config is not a regular file: {}", path.display()),
        ));
    }
    if meta.len() > MAX_ROUTING_CONFIG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("routing config exceeds {} bytes: {}", MAX_ROUTING_CONFIG_BYTES, path.display()),
        ));
    }
    let mut raw = String::new();
    file.read_to_string(&mut raw)?;
    if raw.trim().is_empty() {
        return Ok(RoutingOverride::default());
    }
    let mut ov: RoutingOverride = serde_json::from_str(&raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("corrupt routing config {}: {}", path.display(), e),
        )
    })?;
    ov.normalize();
    Ok(ov)
}

/// Persist updates to the global (or explicit) `routing.json` atomically under lock.
/// Refuses to overwrite corrupt or oversized existing configs.
pub fn save_global_routing_override(
    path_override: Option<&Path>,
    update: impl FnOnce(&mut RoutingOverride),
) -> io::Result<(PathBuf, RoutingOverride)> {
    let path = path_override
        .map(Path::to_path_buf)
        .unwrap_or_else(resolve_global_routing_config_path);
    let _lock = acquire_lock(&path)
        .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "routing config lock busy"))?;
    let mut ov = read_routing_override_strict(&path)?;
    update(&mut ov);
    ov.normalize();
    atomic_write_json(&path, &ov)?;
    Ok((path, ov))
}

pub(crate) fn load_effective_routing_config_with_options(
    project_override: &RoutingOverride,
    global_config_path: Option<&Path>,
    read_env: bool,
) -> EffectiveRoutingConfig {
    let mut cfg = EffectiveRoutingConfig::default();
    if let Some(path) = global_config_path {
        if let Some(global_ov) = read_routing_override_file(path) {
            cfg.apply_override(&global_ov);
        }
    }
    cfg.apply_override(project_override);
    if read_env {
        if let Ok(env_mode) = env::var("AGENTWORKFLOW_ROUTING_MODE") {
            if let Some(norm) = normalize_mode_str(&env_mode) {
                cfg.mode = norm;
            }
        }
        if let Ok(env_ds) = env::var("AGENTWORKFLOW_DEEPSEEK_ENABLED") {
            if let Some(b) = parse_bool_env(&env_ds) {
                cfg.deepseek_enabled = b;
            }
        }
    }
    cfg
}

/// Load merged routing config:
/// defaults -> global `~/.config/agentworkflow/routing.json` -> project `.agentworkflow.json` `routing` -> env overrides.
pub fn load_effective_routing_config(project_override: &RoutingOverride) -> EffectiveRoutingConfig {
    let global_path = resolve_global_routing_config_path();
    load_effective_routing_config_with_options(project_override, Some(&global_path), true)
}

/// Parse a numeric version tuple `(major, minor, patch)` from a model slug (after last `/`).
pub fn parse_model_version(model_id: &str) -> (u32, u32, u32) {
    let slug = model_id
        .rsplit('/')
        .next()
        .unwrap_or(model_id)
        .to_ascii_lowercase();
    let mut best = (0u32, 0u32, 0u32);
    for token in slug.split(|c: char| matches!(c, '-' | '_' | ' ' | ':' | '#')) {
        if token.len() < 2 {
            continue;
        }
        let mut chars = token.chars();
        let Some(lead) = chars.next() else {
            continue;
        };
        if lead != 'v' && lead != 'r' {
            continue;
        }
        let rest = &token[lead.len_utf8()..];
        if !rest.bytes().next().map(|b| b.is_ascii_digit()).unwrap_or(false) {
            continue;
        }
        let mut nums = [0u32; 3];
        let mut count = 0usize;
        let mut valid = true;
        for part in rest.split('.') {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                valid = false;
                break;
            }
            if count < 3 {
                match part.parse::<u32>() {
                    Ok(n) => nums[count] = n,
                    Err(_) => {
                        valid = false;
                        break;
                    }
                }
                count += 1;
            }
        }
        if valid && count > 0 {
            let candidate = (nums[0], nums[1], nums[2]);
            if candidate > best {
                best = candidate;
            }
        }
    }
    best
}

fn slug_tokens(model_id: &str) -> Vec<String> {
    let slug = model_id
        .rsplit('/')
        .next()
        .unwrap_or(model_id)
        .to_ascii_lowercase();
    slug.split(|c: char| matches!(c, '-' | '_' | ' ' | ':' | '#'))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

fn has_token(tokens: &[String], needle: &str) -> bool {
    tokens.iter().any(|t| t == needle)
}

/// Match reasoner `r` tokens consistently with `parse_model_version` (`r1`, `r2`, `r2.1`, `r10`, etc.).
fn is_reasoner_r_token(tokens: &[String]) -> bool {
    tokens.iter().any(|t| {
        let Some(rest) = t.strip_prefix('r') else {
            return false;
        };
        if rest.is_empty() {
            return false;
        }
        let mut parts = rest.split('.');
        let Some(major) = parts.next() else {
            return false;
        };
        if major.is_empty()
            || !major.bytes().all(|b| b.is_ascii_digit())
            || major.parse::<u32>().map(|n| n >= 1).unwrap_or(false) == false
        {
            return false;
        }
        parts.all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn prefix_rank(model_id: &str, preferred_prefixes: &[String]) -> usize {
    let lower = model_id.to_ascii_lowercase();
    for (idx, p) in preferred_prefixes.iter().enumerate() {
        let pl = p.trim().to_ascii_lowercase();
        if !pl.is_empty() && lower.starts_with(&pl) {
            return idx;
        }
    }
    preferred_prefixes.len()
}

fn is_ultra_fast(tokens: &[String]) -> bool {
    tokens
        .windows(2)
        .any(|w| w[0] == "ultra" && w[1] == "fast")
}

/// Select the best DeepSeek model for deep/core/review tasks using tier + version + prefix ranking.
pub fn select_best_deepseek_deep(
    models: &[String],
    preferred_prefixes: &[String],
) -> Option<String> {
    let mut candidates: Vec<(u8, (u32, u32, u32), std::cmp::Reverse<usize>, u8, u8, &str)> =
        Vec::new();
    for m in models {
        let trimmed = m.trim();
        if trimmed.is_empty() || !trimmed.to_ascii_lowercase().contains("deepseek") {
            continue;
        }
        let tokens = slug_tokens(trimmed);
        let is_free = has_token(&tokens, "free");
        let is_flash = has_token(&tokens, "flash");
        let is_fast = has_token(&tokens, "fast");
        let is_mini = has_token(&tokens, "mini");
        let is_lite = has_token(&tokens, "lite");
        let is_distill = has_token(&tokens, "distill");
        let is_ultra = is_ultra_fast(&tokens);
        let is_deep_flag = has_token(&tokens, "pro")
            || has_token(&tokens, "reasoner")
            || has_token(&tokens, "max")
            || has_token(&tokens, "thinking")
            || is_reasoner_r_token(&tokens);

        let is_heavy_clean =
            !is_flash && !is_mini && !is_lite && !is_free && !is_fast && !is_ultra && !is_distill;
        let tier = if is_deep_flag && is_heavy_clean {
            4
        } else if is_heavy_clean {
            3
        } else if is_flash && !is_free && !is_ultra {
            2
        } else {
            1
        };
        let ver = parse_model_version(trimmed);
        let pref = std::cmp::Reverse(prefix_rank(trimmed, preferred_prefixes));
        let non_free = u8::from(!is_free);
        let non_ultra = u8::from(!is_ultra);
        candidates.push((tier, ver, pref, non_free, non_ultra, trimmed));
    }
    candidates.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.3.cmp(&a.3))
            .then_with(|| b.4.cmp(&a.4))
            .then_with(|| a.5.cmp(b.5))
    });
    candidates.first().map(|c| c.5.to_string())
}

/// Select the best DeepSeek model for fast/quick/ops/research tasks using tier + version + prefix ranking.
pub fn select_best_deepseek_fast(
    models: &[String],
    preferred_prefixes: &[String],
) -> Option<String> {
    let mut candidates: Vec<(u8, (u32, u32, u32), std::cmp::Reverse<usize>, u8, u8, &str)> =
        Vec::new();
    for m in models {
        let trimmed = m.trim();
        if trimmed.is_empty() || !trimmed.to_ascii_lowercase().contains("deepseek") {
            continue;
        }
        let tokens = slug_tokens(trimmed);
        let is_free = has_token(&tokens, "free");
        let is_flash = has_token(&tokens, "flash");
        let is_fast = has_token(&tokens, "fast");
        let is_mini = has_token(&tokens, "mini");
        let is_lite = has_token(&tokens, "lite");
        let is_chat = has_token(&tokens, "chat");
        let is_ultra = is_ultra_fast(&tokens);

        let tier = if is_flash && !is_fast && !is_ultra && !is_free {
            4
        } else if ((is_flash && is_fast) || is_chat) && !is_ultra && !is_free {
            3
        } else if (is_flash || is_fast || is_mini || is_lite) && !is_free && !is_ultra {
            2
        } else if !is_free && !is_ultra {
            1
        } else {
            0
        };
        let ver = parse_model_version(trimmed);
        let pref = std::cmp::Reverse(prefix_rank(trimmed, preferred_prefixes));
        let non_free = u8::from(!is_free);
        let non_ultra = u8::from(!is_ultra);
        candidates.push((tier, ver, pref, non_free, non_ultra, trimmed));
    }
    candidates.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.3.cmp(&a.3))
            .then_with(|| b.4.cmp(&a.4))
            .then_with(|| a.5.cmp(b.5))
    });
    candidates.first().map(|c| c.5.to_string())
}

/// Parse a version tuple from prefixed (`v4.1`, `r2`) or bare numeric tokens immediately
/// following `"gemini"`/`"neon"` (`4`, `4.5`), rejecting leading-zero tokens and `major >= 100`
/// so compact or hyphenated date suffixes (`202612`, `2026-12-23`, `03-25`) never outrank versions.
fn parse_gemini_or_model_version(model_id: &str) -> (u32, u32, u32) {
    let mut best = parse_model_version(model_id);
    let tokens = slug_tokens(model_id);
    for (idx, token) in tokens.iter().enumerate() {
        if idx == 0 || !matches!(tokens[idx - 1].as_str(), "gemini" | "neon") {
            continue;
        }
        let mut parts = token.split('.');
        let Some(major_str) = parts.next() else {
            continue;
        };
        if major_str.is_empty() || !major_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if major_str.len() > 1 && major_str.starts_with('0') {
            continue;
        }
        let Ok(major) = major_str.parse::<u32>() else {
            continue;
        };
        if major >= 100 {
            continue;
        }
        let mut nums = [major, 0u32, 0u32];
        let mut count = 1usize;
        let mut valid = true;
        for part in parts {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                valid = false;
                break;
            }
            if count < 3 {
                match part.parse::<u32>() {
                    Ok(n) => nums[count] = n,
                    Err(_) => {
                        valid = false;
                        break;
                    }
                }
                count += 1;
            }
        }
        if valid {
            let candidate = (nums[0], nums[1], nums[2]);
            if candidate > best {
                best = candidate;
            }
        }
    }
    best
}

/// Select the best OpenCode `web2api/*` Neon review model (falling back to clean `web2api/gemini-*`).
pub fn select_best_web2api_neon(models: &[String]) -> Option<String> {
    const EXCLUDED_TOKENS: &[&str] = &[
        "veo", "imagen", "omni", "tts", "audio", "video", "image", "whisper", "embed",
    ];
    let mut candidates: Vec<(u8, (u32, u32, u32), u8, u8, u8, &str)> = Vec::new();
    for m in models {
        let trimmed = m.trim();
        if trimmed.is_empty() || !trimmed.to_ascii_lowercase().starts_with("web2api/") {
            continue;
        }
        let tokens = slug_tokens(trimmed);
        if EXCLUDED_TOKENS.iter().any(|t| has_token(&tokens, t))
            || tokens.iter().any(|t| t.starts_with("embed"))
        {
            continue;
        }
        let is_neon = has_token(&tokens, "neon");
        let is_gemini = has_token(&tokens, "gemini");
        if !is_neon && !is_gemini {
            continue;
        }
        let is_thinking = has_token(&tokens, "thinking");
        let is_deep_flag = is_thinking
            || has_token(&tokens, "xhigh")
            || has_token(&tokens, "pro")
            || has_token(&tokens, "max");
        let is_flash = has_token(&tokens, "flash");
        let is_fast = has_token(&tokens, "fast");
        let is_mini = has_token(&tokens, "mini");
        let is_lite = has_token(&tokens, "lite");
        let is_free = has_token(&tokens, "free");
        let is_ultra = is_ultra_fast(&tokens);
        let is_clean = !is_flash && !is_fast && !is_mini && !is_lite && !is_free && !is_ultra;

        let tier = if is_neon && is_deep_flag && is_clean {
            4
        } else if is_neon && is_clean {
            3
        } else if is_neon {
            2
        } else if is_clean {
            1
        } else {
            0
        };
        let ver = parse_gemini_or_model_version(trimmed);
        candidates.push((
            tier,
            ver,
            u8::from(is_thinking),
            u8::from(!is_free),
            u8::from(!is_ultra),
            trimmed,
        ));
    }
    candidates.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.3.cmp(&a.3))
            .then_with(|| b.4.cmp(&a.4))
            .then_with(|| a.5.cmp(b.5))
    });
    candidates.first().map(|c| c.5.to_string())
}

fn infer_review_provider_from_model(model: &str) -> &'static str {
    let lower = model.trim().to_ascii_lowercase();
    if lower.starts_with("web2api/") {
        "web2api"
    } else if lower.contains("deepseek") {
        "deepseek"
    } else if lower.starts_with("gemini-") {
        "gemini"
    } else {
        "opencode"
    }
}

fn prompt_forbids_opencode(effective_prompt: &str) -> bool {
    let trimmed = effective_prompt.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = normalize_quotes(trimmed).to_lowercase();
    let compact = compact_ko(trimmed);
    const OPENCODE_DENY_KO: &[&str] = &[
        "제미나이만",
        "gemini만",
        "오픈코드쓰지마",
        "오픈코드쓰지말",
        "오픈코드사용하지마",
        "오픈코드사용하지말",
        "오픈코드제외",
        "오픈코드말고",
        "opencode쓰지마",
        "opencode쓰지말",
        "opencode제외",
    ];
    const OPENCODE_DENY_EN: &[&str] = &[
        "gemini-only",
        "gemini only",
        "no opencode",
        "without opencode",
        "skip opencode",
        "avoid opencode",
        "never use opencode",
        "don't use opencode",
        "dont use opencode",
        "do not use opencode",
    ];
    OPENCODE_DENY_KO.iter().any(|t| compact.contains(t))
        || OPENCODE_DENY_EN.iter().any(|t| lower.contains(t))
}

fn normalize_quotes(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '’' | '‘' => '\'',
            other => other,
        })
        .collect()
}

fn compact_ko(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '’' | '‘' => '\'',
            other => other,
        })
        .collect::<String>()
        .to_lowercase()
}

/// Detect explicit per-turn provider preference (`PreferGemini` checked first so negation wins).
pub fn detect_prompt_provider_preference(effective_prompt: &str) -> PromptProviderPref {
    let trimmed = effective_prompt.trim();
    if trimmed.is_empty() {
        return PromptProviderPref::Auto;
    }
    let lower = normalize_quotes(trimmed).to_lowercase();
    let compact = compact_ko(trimmed);

    const GEMINI_KO: &[&str] = &[
        "제미나이만",
        "gemini만",
        "딥시크쓰지마",
        "딥시크쓰지말",
        "딥시크사용하지마",
        "딥시크사용하지말",
        "딥시크사용금지",
        "딥시크안쓰",
        "딥시크안써",
        "딥시크제외",
        "딥시크말고",
        "딥시크없이",
        "딥시크금지",
        "deepseek쓰지마",
        "deepseek쓰지말",
        "deepseek사용하지마",
        "deepseek사용하지말",
        "deepseek사용금지",
        "deepseek제외",
        "deepseek말고",
        "오픈코드쓰지마",
        "오픈코드쓰지말",
        "오픈코드사용하지마",
        "오픈코드사용하지말",
        "오픈코드제외",
        "오픈코드말고",
        "opencode쓰지마",
        "opencode쓰지말",
        "opencode제외",
    ];
    const GEMINI_EN: &[&str] = &[
        "gemini-only",
        "gemini only",
        "no deepseek",
        "without deepseek",
        "skip deepseek",
        "avoid deepseek",
        "never use deepseek",
        "don't use deepseek",
        "dont use deepseek",
        "do not use deepseek",
        "no opencode",
        "without opencode",
        "skip opencode",
        "avoid opencode",
        "never use opencode",
        "don't use opencode",
        "dont use opencode",
        "do not use opencode",
    ];
    if GEMINI_KO.iter().any(|t| compact.contains(t))
        || GEMINI_EN.iter().any(|t| lower.contains(t))
    {
        return PromptProviderPref::PreferGemini;
    }

    const DEEPSEEK_KO: &[&str] = &[
        "딥시크로",
        "딥시크써서",
        "딥시크사용해서",
        "딥시크사용해",
        "딥시크사용하여",
        "딥시크사용하고",
        "딥시크만",
        "딥시크위임",
        "오픈코드로",
        "deepseek로",
        "deepseek만",
    ];
    const DEEPSEEK_EN: &[&str] = &[
        "use deepseek",
        "with deepseek",
        "via deepseek",
        "deepseek-only",
        "deepseek only",
        "run on deepseek",
        "delegate to deepseek",
        "use opencode",
        "via opencode",
    ];
    if DEEPSEEK_KO.iter().any(|t| compact.contains(t))
        || DEEPSEEK_EN.iter().any(|t| lower.contains(t))
    {
        return PromptProviderPref::PreferDeepSeek;
    }

    PromptProviderPref::Auto
}

pub(crate) fn resolve_routing_with_options(
    category: &str,
    effective_prompt: &str,
    project_override: &RoutingOverride,
    state_dir: Option<&Path>,
    global_config_path: Option<&Path>,
    read_env: bool,
) -> ResolvedRouting {
    let cfg =
        load_effective_routing_config_with_options(project_override, global_config_path, read_env);
    let catalog = CatalogStore::new(state_dir).load();
    let prompt_pref = detect_prompt_provider_preference(effective_prompt);
    let now = now_secs();

    let driver_entry = catalog
        .as_ref()
        .and_then(|c| c.find_provider(&cfg.deepseek_driver));
    let catalog_available = driver_entry.map(|p| p.available);
    let catalog_stale = match driver_entry {
        Some(p) if p.updated_at > 0.0 => (now - p.updated_at) > (cfg.cache_ttl_secs as f64),
        _ => true,
    };

    // Expired catalog entries are treated as unknown so stale `available: false` or old
    // model lists trigger fresh discovery instead of permanently pinning/degrading routing.
    let effective_models: &[String] = match driver_entry {
        Some(p) if !catalog_stale => p.models.as_slice(),
        _ => &[],
    };
    let effective_available = if catalog_stale {
        None
    } else {
        catalog_available
    };

    let auto_deep = if effective_available == Some(false) {
        None
    } else {
        select_best_deepseek_deep(effective_models, &cfg.deepseek_preferred_prefixes)
    };
    let auto_fast = if effective_available == Some(false) {
        None
    } else {
        select_best_deepseek_fast(effective_models, &cfg.deepseek_preferred_prefixes)
    };
    let deepseek_catalog_empty_for_workers = effective_available == Some(true)
        && !effective_models.is_empty()
        && auto_deep.is_none()
        && auto_fast.is_none();

    let deep_model = cfg.deepseek_models.deep.clone().or_else(|| auto_deep.clone());
    let fast_model = cfg.deepseek_models.fast.clone().or_else(|| auto_fast.clone());
    let verifier_model = cfg
        .deepseek_models
        .verifier
        .clone()
        .or_else(|| deep_model.clone());
    let worker_model = if category == "deep" {
        deep_model.clone()
    } else {
        fast_model.clone()
    };

    let worker_pinned = if category == "deep" {
        cfg.deepseek_models.deep.is_some()
    } else {
        cfg.deepseek_models.fast.is_some()
    };
    let source = if worker_pinned {
        "pin"
    } else if worker_model.is_some() {
        "catalog"
    } else {
        "discover"
    }
    .to_string();

    // Dynamic degrade when fresh catalog explicitly marks driver unavailable OR confirms zero
    // DeepSeek models (e.g., web2api-only OpenCode setup) AND worker model is not pinned.
    let driver_unavailable =
        (effective_available == Some(false) || deepseek_catalog_empty_for_workers)
            && !worker_pinned;
    let user_opted_out_deepseek = !cfg.deepseek_enabled
        || prompt_pref == PromptProviderPref::PreferGemini
        || (prompt_pref == PromptProviderPref::Auto && cfg.mode == "gemini");
    let mode = if !cfg.deepseek_enabled || driver_unavailable {
        EffectiveMode::Gemini
    } else {
        match prompt_pref {
            PromptProviderPref::PreferGemini => EffectiveMode::Gemini,
            PromptProviderPref::PreferDeepSeek => EffectiveMode::DeepSeek,
            PromptProviderPref::Auto => match cfg.mode.as_str() {
                "gemini" => EffectiveMode::Gemini,
                "deepseek" => EffectiveMode::DeepSeek,
                _ => EffectiveMode::Hybrid,
            },
        }
    };

    let category_provider = if mode == EffectiveMode::Gemini {
        "gemini".to_string()
    } else if mode == EffectiveMode::DeepSeek && prompt_pref == PromptProviderPref::PreferDeepSeek {
        "deepseek".to_string()
    } else {
        cfg.category_provider_for(category).to_string()
    };

    let gemini_worker = cfg.gemini_worker_for(category).to_string();

    let review_driver = cfg
        .review_driver
        .clone()
        .unwrap_or_else(|| cfg.deepseek_driver.clone());
    let review_driver_entry = catalog
        .as_ref()
        .and_then(|c| c.find_provider(&review_driver));
    let review_catalog_stale = match review_driver_entry {
        Some(p) if p.updated_at > 0.0 => (now - p.updated_at) > (cfg.cache_ttl_secs as f64),
        _ => true,
    };
    let review_effective_models: &[String] = match review_driver_entry {
        Some(p) if !review_catalog_stale => p.models.as_slice(),
        _ => &[],
    };
    let review_effective_available = if review_catalog_stale {
        None
    } else {
        review_driver_entry.map(|p| p.available)
    };
    let auto_web2api = if review_effective_available == Some(false) {
        None
    } else {
        select_best_web2api_neon(review_effective_models)
    };
    let has_effective_legacy_pin = cfg
        .deepseek_models
        .verifier
        .as_deref()
        .map(|m| cfg.cross_review != "web2api" || m.to_ascii_lowercase().starts_with("web2api/"))
        .unwrap_or(false);
    let review_pinned = cfg.review_model.is_some() || has_effective_legacy_pin;
    let web2api_driver_unavailable = review_effective_available == Some(false) && !review_pinned;
    let deepseek_review_unavailable =
        (effective_available == Some(false) || deepseek_catalog_empty_for_workers)
            && !review_pinned
            && cfg.deepseek_models.deep.is_none();

    let cross_review = if cfg.cross_review == "gemini" || prompt_forbids_opencode(effective_prompt)
    {
        "gemini".to_string()
    } else if user_opted_out_deepseek {
        if cfg.cross_review == "web2api" && !web2api_driver_unavailable {
            "web2api".to_string()
        } else {
            "gemini".to_string()
        }
    } else {
        match cfg.cross_review.as_str() {
            "web2api" => {
                if web2api_driver_unavailable {
                    "gemini".to_string()
                } else {
                    "web2api".to_string()
                }
            }
            "deepseek" => {
                if deepseek_review_unavailable {
                    "gemini".to_string()
                } else {
                    "deepseek".to_string()
                }
            }
            _ => {
                if web2api_driver_unavailable && deepseek_review_unavailable {
                    "gemini".to_string()
                } else {
                    "hybrid".to_string()
                }
            }
        }
    };

    let review = if cross_review == "gemini" {
        ReviewResolvedModel {
            provider: "gemini".to_string(),
            driver_kind: "antigravity".to_string(),
            provider_instance_id: None,
            model: Some(cfg.gemini_verifier.clone()),
            source: "gemini".to_string(),
        }
    } else if let Some(pinned) = cfg.review_model.clone() {
        ReviewResolvedModel {
            provider: infer_review_provider_from_model(&pinned).to_string(),
            driver_kind: review_driver,
            provider_instance_id: cfg.review_provider_instance.clone(),
            model: Some(pinned),
            source: "pin".to_string(),
        }
    } else if let Some(legacy_pin) = cfg
        .deepseek_models
        .verifier
        .clone()
        .filter(|m| cross_review != "web2api" || m.to_ascii_lowercase().starts_with("web2api/"))
    {
        ReviewResolvedModel {
            provider: infer_review_provider_from_model(&legacy_pin).to_string(),
            driver_kind: cfg.deepseek_driver.clone(),
            provider_instance_id: cfg.deepseek_provider_instance.clone(),
            model: Some(legacy_pin),
            source: "pin".to_string(),
        }
    } else if cross_review == "deepseek" {
        ReviewResolvedModel {
            provider: "deepseek".to_string(),
            driver_kind: cfg.deepseek_driver.clone(),
            provider_instance_id: cfg.deepseek_provider_instance.clone(),
            model: deep_model.clone(),
            source: if cfg.deepseek_models.deep.is_some() {
                "pin"
            } else if deep_model.is_some() {
                "catalog"
            } else {
                "discover"
            }
            .to_string(),
        }
    } else if cross_review == "web2api" {
        ReviewResolvedModel {
            provider: "web2api".to_string(),
            driver_kind: review_driver,
            provider_instance_id: cfg.review_provider_instance.clone(),
            model: auto_web2api.clone(),
            source: if auto_web2api.is_some() {
                "catalog"
            } else {
                "discover"
            }
            .to_string(),
        }
    } else if let Some(w) = auto_web2api {
        ReviewResolvedModel {
            provider: "web2api".to_string(),
            driver_kind: review_driver,
            provider_instance_id: cfg.review_provider_instance.clone(),
            model: Some(w),
            source: "catalog".to_string(),
        }
    } else if !deepseek_review_unavailable {
        if let Some(d) = deep_model.clone() {
            ReviewResolvedModel {
                provider: "deepseek".to_string(),
                driver_kind: cfg.deepseek_driver.clone(),
                provider_instance_id: cfg.deepseek_provider_instance.clone(),
                model: Some(d),
                source: if cfg.deepseek_models.deep.is_some() {
                    "pin"
                } else {
                    "catalog"
                }
                .to_string(),
            }
        } else if web2api_driver_unavailable {
            ReviewResolvedModel {
                provider: "deepseek".to_string(),
                driver_kind: cfg.deepseek_driver.clone(),
                provider_instance_id: cfg.deepseek_provider_instance.clone(),
                model: None,
                source: "discover".to_string(),
            }
        } else {
            ReviewResolvedModel {
                provider: "web2api".to_string(),
                driver_kind: review_driver,
                provider_instance_id: cfg.review_provider_instance.clone(),
                model: None,
                source: "discover".to_string(),
            }
        }
    } else {
        ReviewResolvedModel {
            provider: "web2api".to_string(),
            driver_kind: review_driver,
            provider_instance_id: cfg.review_provider_instance.clone(),
            model: None,
            source: "discover".to_string(),
        }
    };

    let gemini = GeminiResolvedModels {
        worker: gemini_worker,
        quick: cfg.gemini_quick,
        research: cfg.gemini_research,
        ops: cfg.gemini_ops,
        visual: cfg.gemini_visual,
        deep: cfg.gemini_deep,
        xhigh: cfg.gemini_xhigh,
        verifier: cfg.gemini_verifier,
    };

    let deepseek = DeepSeekResolvedModels {
        driver_kind: cfg.deepseek_driver,
        provider_instance_id: cfg.deepseek_provider_instance,
        worker_model,
        deep_model,
        fast_model,
        verifier_model,
        source,
        catalog_available,
        catalog_stale,
    };

    ResolvedRouting {
        mode,
        configured_mode: cfg.mode,
        prompt_pref,
        deepseek_enabled: cfg.deepseek_enabled,
        category: category.to_string(),
        category_provider,
        cross_review,
        gemini,
        deepseek,
        review,
    }
}

/// Resolve dynamic routing plan for `(category, effective_prompt, project_override, state_dir)`.
/// Strictly fail-open and zero-subprocess.
pub fn resolve_routing(
    category: &str,
    effective_prompt: &str,
    project_override: &RoutingOverride,
    state_dir: Option<&Path>,
) -> ResolvedRouting {
    let global_path = resolve_global_routing_config_path();
    resolve_routing_with_options(
        category,
        effective_prompt,
        project_override,
        state_dir,
        Some(&global_path),
        true,
    )
}

fn format_review_clause(plan: &ResolvedRouting) -> String {
    let rev_target = plan.format_review_target();
    match plan.review.provider.as_str() {
        "gemini" => format!(
            "read-only @verifier (model:'{}')",
            plan.review.model.as_deref().unwrap_or(&plan.gemini.verifier)
        ),
        "web2api" => format!(
            "OpenCode web2api delegate_task(role:'review', {}) (PR & read-only review subagents; or @verifier model:'{}')",
            rev_target, plan.gemini.verifier
        ),
        "opencode" => format!(
            "OpenCode delegate_task(role:'review', {}) (PR & read-only review subagents; or @verifier model:'{}')",
            rev_target, plan.gemini.verifier
        ),
        _ => {
            if plan.cross_review == "deepseek" {
                format!(
                    "DeepSeek delegate_task(role:'review', {}) (fallback: @verifier model:'{}')",
                    rev_target, plan.gemini.verifier
                )
            } else if plan.mode == EffectiveMode::DeepSeek {
                format!(
                    "DeepSeek delegate_task(role:'review', {}) and/or @verifier (model:'{}')",
                    rev_target, plan.gemini.verifier
                )
            } else {
                format!(
                    "read-only @verifier (model:'{}') and/or cross-family DeepSeek delegate_task(role:'review', {})",
                    plan.gemini.verifier, rev_target
                )
            }
        }
    }
}

/// Format Antigravity `PreInvocation` directive using dynamic routing (strictly zero Codex/Claude mentions).
pub fn format_antigravity_directive(c: &Classification, plan: &ResolvedRouting) -> String {
    let cat_hint = format!("category={} route={}", c.category, plan.category_route_label(false));
    let gemini_models = if c.category == "deep" {
        format!(
            "writers [ordinary:'{}', deep:'{}', xhigh debug:'{}', quick:'{}', research:'{}'] + workspace:'inherit' @verifier [model:'{}']",
            plan.gemini.visual,
            plan.gemini.deep,
            plan.gemini.xhigh,
            plan.gemini.quick,
            plan.gemini.research,
            plan.gemini.verifier
        )
    } else {
        format!(
            "writers [model:'{}'; complex:'{}'] + workspace:'inherit' @verifier [model:'{}']",
            plan.gemini.worker, plan.gemini.deep, plan.gemini.verifier
        )
    };
    let review_clause = format_review_clause(plan);

    match plan.mode {
        EffectiveMode::Gemini => {
            let mode_label = if plan.review.provider == "web2api" {
                "Gemini workers + web2api review"
            } else if plan.review.provider == "opencode" {
                "Gemini workers + OpenCode review"
            } else {
                "Gemini-only"
            };
            match c.intent.as_str() {
                "ultrawork" => {
                    let swarm_hint = if c.should_swarm {
                        format!(
                            " (native swarm recommended: ~{} slices — swarm(title) + non-overlapping workspace:'share' {}, park via swarm_wait, cherry-pick/merge commits before kill).",
                            c.estimated_slices, gemini_models
                        )
                    } else {
                        ".".to_string()
                    };
                    format!(
                        "[agentworkflow:ultrawork] {} Autonomous completion active{} Verify edits with {} / tests before stopping ({}).",
                        cat_hint, swarm_hint, review_clause, mode_label
                    )
                }
                "auto_swarm" => {
                    if plan.review.provider == "gemini" {
                        format!(
                            "[agentworkflow:auto-swarm] {} Multi-slice task detected (~{} slices). Execute directly without /swarm: swarm(title) + non-overlapping workspace:'share' {}, park via swarm_wait, cherry-pick/merge commits before kill; Gemini-only; verify edits before stopping.",
                            cat_hint, c.estimated_slices, gemini_models
                        )
                    } else {
                        format!(
                            "[agentworkflow:auto-swarm] {} Multi-slice task detected (~{} slices). Execute directly without /swarm: swarm(title) + non-overlapping workspace:'share' {}, park via swarm_wait, cherry-pick/merge commits before kill; verify edits with {} before stopping ({}).",
                            cat_hint, c.estimated_slices, gemini_models, review_clause, mode_label
                        )
                    }
                }
                _ => format!(
                    "[agentworkflow:boulder] {} Structured multi-step task detected. Track milestones and verify edits ({} on multi-file changes; {}) before stopping.",
                    cat_hint, review_clause, mode_label
                ),
            }
        }
        EffectiveMode::Hybrid => {
            let ds_worker = plan.format_deepseek_worker_target();
            let cat_prov = plan.category_provider.as_str();
            let label = if cat_prov == "gemini" && plan.cross_review == "gemini" {
                "Gemini-only"
            } else {
                "Gemini+DeepSeek hybrid"
            };
            match c.intent.as_str() {
                "ultrawork" => {
                    let parallel_hint = if c.should_swarm {
                        match cat_prov {
                            "gemini" => format!(
                                " (native swarm recommended: ~{} slices — swarm(title) + non-overlapping workspace:'share' {}, park via swarm_wait, cherry-pick/merge commits before kill).",
                                c.estimated_slices, gemini_models
                            ),
                            "deepseek" => format!(
                                " (DeepSeek-first parallel: ~{} slices — delegate_task(isolation:'worktree', mode:'async', {}); Gemini swarm fallback [{}] available).",
                                c.estimated_slices, ds_worker, plan.gemini.worker
                            ),
                            _ => format!(
                                " (hybrid parallel recommended: ~{} slices — Gemini swarm(title) + non-overlapping workspace:'share' {}, OR DeepSeek delegate_task(isolation:'worktree', mode:'async', {}); park via swarm_wait, cherry-pick/merge commits before kill).",
                                c.estimated_slices, gemini_models, ds_worker
                            ),
                        }
                    } else if cat_prov == "gemini" {
                        ".".to_string()
                    } else {
                        format!(" (DeepSeek delegate_task available: {}).", ds_worker)
                    };
                    format!(
                        "[agentworkflow:ultrawork] {} Autonomous completion active{} Verify edits with {} / tests before stopping ({}).",
                        cat_hint, parallel_hint, review_clause, label
                    )
                }
                "auto_swarm" => {
                    let body = match cat_prov {
                        "gemini" => format!(
                            "swarm(title) + non-overlapping workspace:'share' {}, park via swarm_wait, cherry-pick/merge commits before kill;",
                            gemini_models
                        ),
                        "deepseek" => format!(
                            "DeepSeek-first routing: split independent slices via delegate_task(isolation:'worktree', mode:'async', {}); Gemini swarm fallback [{}] available;",
                            ds_worker, plan.gemini.worker
                        ),
                        _ => format!(
                            "Hybrid Gemini+DeepSeek routing: swarm(title) + non-overlapping workspace:'share' {}, and/or DeepSeek delegate_task(isolation:'worktree', mode:'async', {}); park via swarm_wait, cherry-pick/merge commits before kill;",
                            gemini_models, ds_worker
                        ),
                    };
                    format!(
                        "[agentworkflow:auto-swarm] {} Multi-slice task detected (~{} slices). {} verify edits with {} before stopping.",
                        cat_hint, c.estimated_slices, body, review_clause
                    )
                }
                _ => {
                    let avail = if cat_prov == "gemini" {
                        String::new()
                    } else {
                        format!("; DeepSeek available via {}", ds_worker)
                    };
                    format!(
                        "[agentworkflow:boulder] {} Structured multi-step task detected ({}{}). Track milestones and verify edits ({} on multi-file changes) before stopping.",
                        cat_hint, label, avail, review_clause
                    )
                }
            }
        }
        EffectiveMode::DeepSeek => {
            let cat_prov = plan.category_provider.as_str();
            if cat_prov == "gemini" {
                let label = if plan.cross_review == "gemini" {
                    "Gemini-only"
                } else {
                    "Gemini category / DeepSeek-first"
                };
                return match c.intent.as_str() {
                    "ultrawork" => {
                        let parallel_hint = if c.should_swarm {
                            format!(
                                " (native swarm recommended: ~{} slices — swarm(title) + non-overlapping workspace:'share' {}, park via swarm_wait, cherry-pick/merge commits before kill).",
                                c.estimated_slices, gemini_models
                            )
                        } else {
                            ".".to_string()
                        };
                        format!(
                            "[agentworkflow:ultrawork] {} Autonomous completion active{} Verify edits with {} / tests before stopping ({}).",
                            cat_hint, parallel_hint, review_clause, label
                        )
                    }
                    "auto_swarm" => format!(
                        "[agentworkflow:auto-swarm] {} Multi-slice task detected (~{} slices). swarm(title) + non-overlapping workspace:'share' {}, park via swarm_wait, cherry-pick/merge commits before kill; verify edits with {} before stopping.",
                        cat_hint, c.estimated_slices, gemini_models, review_clause
                    ),
                    _ => format!(
                        "[agentworkflow:boulder] {} Structured multi-step task detected ({}). Track milestones and verify edits ({} on multi-file changes) before stopping.",
                        cat_hint, label, review_clause
                    ),
                };
            }
            let ds_worker = plan.format_deepseek_worker_target();
            match c.intent.as_str() {
                "ultrawork" => {
                    let parallel_hint = if c.should_swarm {
                        format!(
                            " (DeepSeek-first parallel: ~{} slices — delegate_task(isolation:'worktree', mode:'async', {}); Gemini swarm fallback [{}] available for UI/local).",
                            c.estimated_slices, ds_worker, plan.gemini.worker
                        )
                    } else {
                        format!(" (DeepSeek-first delegate_task: {}).", ds_worker)
                    };
                    format!(
                        "[agentworkflow:ultrawork] {} Autonomous completion active{} Verify edits with {} / tests before stopping (DeepSeek-first).",
                        cat_hint, parallel_hint, review_clause
                    )
                }
                "auto_swarm" => format!(
                    "[agentworkflow:auto-swarm] {} Multi-slice task detected (~{} slices). DeepSeek-first routing: split independent slices via delegate_task(isolation:'worktree', mode:'async', {}); Gemini swarm fallback [{}] available for UI/local; verify edits with {} before stopping.",
                    cat_hint, c.estimated_slices, ds_worker, plan.gemini.worker, review_clause
                ),
                _ => format!(
                    "[agentworkflow:boulder] {} Structured multi-step task detected (DeepSeek-first via {}). Track milestones and verify edits with {} before stopping.",
                    cat_hint, ds_worker, review_clause
                ),
            }
        }
    }
}

/// Format Codex `UserPromptSubmit` directive using dynamic routing.
pub fn format_codex_directive(c: &Classification, plan: &ResolvedRouting) -> String {
    let cat_hint = format!("category={} route={}", c.category, plan.category_route_label(true));
    let ds_hint = if plan.mode != EffectiveMode::Gemini && plan.category_provider != "gemini" {
        format!(
            " DeepSeek option: delegate_task(isolation:'worktree', mode:'async', {}).",
            plan.format_deepseek_worker_target()
        )
    } else {
        String::new()
    };
    let review_hint = match plan.review.provider.as_str() {
        "gemini" => "Antigravity delegate_task(role:'review')".to_string(),
        "web2api" => format!(
            "OpenCode web2api delegate_task(role:'review', {}) (or Antigravity delegate_task(role:'review'))",
            plan.format_review_target()
        ),
        "opencode" => format!(
            "OpenCode delegate_task(role:'review', {}) (or Antigravity delegate_task(role:'review'))",
            plan.format_review_target()
        ),
        _ => format!(
            "Antigravity or DeepSeek delegate_task(role:'review', {})",
            plan.format_review_target()
        ),
    };
    match c.intent.as_str() {
        "ultrawork" => {
            let parallel_hint = if c.should_swarm {
                format!(
                    " (parallel split recommended: ~{} slices — spawn_agent or T3 delegate_task(isolation:'worktree', mode:'async')).",
                    c.estimated_slices
                )
            } else {
                ".".to_string()
            };
            format!(
                "[agentworkflow:ultrawork] {} Autonomous completion active{}{} Run {} after non-trivial multi-file edits; verify edits before stopping.",
                cat_hint, parallel_hint, ds_hint, review_hint
            )
        }
        "auto_swarm" => format!(
            "[agentworkflow:auto-swarm] {} Multi-slice task detected (~{} slices). Split independent slices via spawn_agent or T3 delegate_task(isolation:'worktree', mode:'async').{} Run {} after non-trivial multi-file edits; verify edits before stopping.",
            cat_hint, c.estimated_slices, ds_hint, review_hint
        ),
        _ => format!(
            "[agentworkflow:boulder] {} Structured multi-step task detected.{} Track milestones, run {} after non-trivial multi-file edits, and verify edits before stopping.",
            cat_hint, ds_hint, review_hint
        ),
    }
}

fn normalize_tool_name(name: &str) -> String {
    let mut s = name.trim().to_ascii_lowercase();
    if let Some(stripped) = s.strip_prefix("cortex_step_type_") {
        s = stripped.to_string();
    }
    for prefix in [
        "mcp_t3-code_",
        "mcp__t3_code__",
        "mcp__t3-code__",
        "mcp_t3_code_",
    ] {
        if let Some(stripped) = s.strip_prefix(prefix) {
            return stripped.to_string();
        }
    }
    s
}

fn parse_json_object_value(val: &Value) -> Option<Value> {
    match val {
        Value::Object(_) => Some(val.clone()),
        Value::String(raw) => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(|v| v.is_object()),
        _ => None,
    }
}

fn unwrap_mcp_response_obj(val: &Value, depth: u8) -> Option<Value> {
    let root = parse_json_object_value(val)?;
    if depth >= 3 {
        return Some(root);
    }
    for key in ["structuredContent", "structured_content"] {
        if let Some(obj) = root.get(key).and_then(parse_json_object_value) {
            return unwrap_mcp_response_obj(&obj, depth + 1).or(Some(obj));
        }
    }
    if let Some(items) = root.get("content").and_then(|v| v.as_array()) {
        for item in items {
            if let Some(text_val) = item.get("text") {
                if let Some(obj) = parse_json_object_value(text_val) {
                    return unwrap_mcp_response_obj(&obj, depth + 1).or(Some(obj));
                }
            }
        }
    }
    if let Some(output_obj) = root.get("output").and_then(parse_json_object_value) {
        return unwrap_mcp_response_obj(&output_obj, depth + 1).or(Some(output_obj));
    }
    Some(root)
}

fn model_priority_bucket(model_id: &str) -> u8 {
    let lower = model_id.to_ascii_lowercase();
    if lower.starts_with("web2api/") {
        0
    } else if lower.contains("deepseek") {
        if lower.starts_with("opencode-go/") {
            1
        } else if lower.starts_with("opencode/") {
            2
        } else {
            3
        }
    } else if lower.contains("gemini") {
        4
    } else {
        5
    }
}

/// Deduplicate case-insensitively and cap while prioritizing web2api/DeepSeek/Gemini models so
/// alphabetical lists >256 entries never drop routing-relevant models.
fn prioritize_and_cap_models(models: Vec<String>, max_len: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut buckets: [Vec<String>; 6] = [
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ];
    for raw in models {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let clean = truncate_chars(trimmed, MAX_MODEL_ID_CHARS);
        if seen.insert(clean.to_ascii_lowercase()) {
            let b = model_priority_bucket(&clean) as usize;
            buckets[b].push(clean);
        }
    }
    let mut out = Vec::new();
    for bucket in buckets {
        for item in bucket {
            if out.len() >= max_len {
                return out;
            }
            out.push(item);
        }
    }
    out
}

/// Parse T3 Code `orchestrator_capabilities` JSON (raw or MCP-wrapped) into `DiscoveredProvider` entries.
/// Returns `(providers, has_omitted_models)`.
pub fn parse_orchestrator_capabilities_detailed(val: &Value) -> (Vec<DiscoveredProvider>, bool) {
    let Some(root) = unwrap_mcp_response_obj(val, 0) else {
        return (Vec::new(), false);
    };
    let Some(arr) = root.get("providers").and_then(|v| v.as_array()) else {
        return (Vec::new(), false);
    };
    let now = now_secs();
    let mut has_omitted = false;
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, (bool, Vec<String>)> = HashMap::new();

    for entry in arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let driver = obj
            .get("driverKind")
            .or_else(|| obj.get("driver_kind"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let Some(driver_kind) = driver else {
            continue;
        };
        let can_run = obj
            .get("canRunChildTask")
            .or_else(|| obj.get("can_run_child_task"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if obj
            .get("omittedModels")
            .or_else(|| obj.get("omitted_models"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            > 0
        {
            has_omitted = true;
        }
        if !grouped.contains_key(&driver_kind) {
            order.push(driver_kind.clone());
            grouped.insert(driver_kind.clone(), (false, Vec::new()));
        }
        let bucket = grouped.get_mut(&driver_kind).expect("inserted");
        bucket.0 |= can_run;
        if let Some(models_arr) = obj.get("models").and_then(|v| v.as_array()) {
            for m in models_arr {
                if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                    bucket.1.push(id.to_string());
                } else if let Some(id) = m.as_str() {
                    bucket.1.push(id.to_string());
                }
            }
        }
    }

    let providers = order
        .into_iter()
        .filter_map(|driver_kind| {
            let (available, raw_models) = grouped.remove(&driver_kind)?;
            Some(DiscoveredProvider {
                driver_kind,
                available,
                models: prioritize_and_cap_models(raw_models, MAX_MODELS_PER_PROVIDER),
                updated_at: now,
            })
        })
        .collect();
    (providers, has_omitted)
}

/// Convenience wrapper returning only parsed providers from an `orchestrator_capabilities` payload.
pub fn parse_orchestrator_capabilities(val: &Value) -> Vec<DiscoveredProvider> {
    parse_orchestrator_capabilities_detailed(val).0
}

/// Merge discovered providers into `catalog`. When `preserve_existing_models` is true
/// (e.g., filtered `search` query or `omittedModels > 0`), incoming models are unioned with
/// existing models and prioritized so DeepSeek/Gemini entries are never displaced by the cap.
pub fn merge_catalog_providers(
    catalog: &mut ModelCatalog,
    incoming: Vec<DiscoveredProvider>,
    preserve_existing_models: bool,
) {
    let now = now_secs();
    for inc in incoming {
        let driver = inc.driver_kind.trim().to_ascii_lowercase();
        if driver.is_empty() {
            continue;
        }
        let inc_ts = if inc.updated_at > 0.0 {
            inc.updated_at
        } else {
            now
        };
        if let Some(existing) = catalog
            .providers
            .iter_mut()
            .find(|p| p.driver_kind.eq_ignore_ascii_case(&driver))
        {
            existing.available = inc.available;
            existing.updated_at = inc_ts;
            if preserve_existing_models || (inc.models.is_empty() && inc.available) {
                let mut combined = inc.models;
                combined.append(&mut existing.models);
                existing.models = prioritize_and_cap_models(combined, MAX_MODELS_PER_PROVIDER);
            } else {
                existing.models = prioritize_and_cap_models(inc.models, MAX_MODELS_PER_PROVIDER);
            }
        } else {
            catalog.providers.push(DiscoveredProvider {
                driver_kind: driver,
                available: inc.available,
                models: prioritize_and_cap_models(inc.models, MAX_MODELS_PER_PROVIDER),
                updated_at: inc_ts,
            });
        }
    }
    catalog.schema_version = ROUTING_SCHEMA_VERSION;
    catalog.updated_at = now;
}

/// Parse `opencode models` stdout lines (`provider/model`) into a `DiscoveredProvider`.
/// Evaluates `has_deepseek` across all lines BEFORE prioritizing and capping.
pub fn parse_opencode_models_output(stdout: &str) -> DiscoveredProvider {
    let mut raw_models = Vec::new();
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.contains(char::is_whitespace) {
            continue;
        }
        if !line.contains('/') {
            continue;
        }
        raw_models.push(line.to_string());
    }
    let has_deepseek = raw_models
        .iter()
        .any(|m| m.to_ascii_lowercase().contains("deepseek"));
    let has_web2api_neon = select_best_web2api_neon(&raw_models).is_some();
    DiscoveredProvider {
        driver_kind: DEFAULT_DEEPSEEK_DRIVER.to_string(),
        available: has_deepseek || has_web2api_neon,
        models: prioritize_and_cap_models(raw_models, MAX_MODELS_PER_PROVIDER),
        updated_at: now_secs(),
    }
}

/// Refresh catalog by running `<opencode_bin> models` (CLI-only; NEVER called from hooks).
pub fn refresh_catalog_from_opencode(opencode_bin: Option<&str>) -> Result<DiscoveredProvider, String> {
    let bin = opencode_bin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            env::var("OPENCODE_BIN")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "opencode".to_string());

    let output = Command::new(&bin)
        .arg("models")
        .output()
        .map_err(|e| format!("failed to execute '{} models': {}", bin, e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "'{} models' exited with {}: {}",
            bin,
            output.status,
            truncate_chars(stderr.trim(), 200)
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_opencode_models_output(&stdout))
}

/// Observe a completed `orchestrator_capabilities` tool call (raw or `tool_call`-wrapped)
/// and update `_models_cache.json` under a non-blocking lock, fail-open.
pub fn maybe_update_catalog_from_tool_call(
    tool_name: &str,
    args: Option<&Value>,
    response: Option<&Value>,
    has_error: bool,
    state_dir: Option<&Path>,
) -> bool {
    if has_error {
        return false;
    }
    let Some(resp) = response else {
        return false;
    };
    let norm = normalize_tool_name(tool_name);
    if norm == "tool_call" {
        let Some(args_val) = args else {
            return false;
        };
        let Some(inner_name) = args_val
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return false;
        };
        if normalize_tool_name(inner_name) == "tool_call" {
            return false;
        }
        let parsed_inner_args = match args_val.get("arguments") {
            Some(Value::String(raw)) => match serde_json::from_str::<Value>(raw) {
                Ok(v) => v,
                Err(_) => return false,
            },
            Some(v @ Value::Object(_)) => v.clone(),
            _ => Value::Object(serde_json::Map::new()),
        };
        return maybe_update_catalog_from_tool_call(
            inner_name,
            Some(&parsed_inner_args),
            Some(resp),
            false,
            state_dir,
        );
    }
    if norm != "orchestrator_capabilities" {
        return false;
    }

    let is_filtered_search = args
        .and_then(|a| a.get("search"))
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let (providers, has_omitted) = parse_orchestrator_capabilities_detailed(resp);
    if providers.is_empty() {
        return false;
    }

    let store = CatalogStore::new(state_dir);
    let preserve = is_filtered_search || has_omitted;
    store.update_nonblocking(|catalog| {
        merge_catalog_providers(catalog, providers, preserve);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = env::temp_dir().join(format!(
                "agentwf-routing-{}-{}-{}-{}",
                label,
                std::process::id(),
                nanos,
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn model_version_parsing_and_dynamic_ranking() {
        assert_eq!(parse_model_version("opencode-go/deepseek-v4-pro"), (4, 0, 0));
        assert_eq!(
            parse_model_version("opencode-go/deepseek-v4.1-flash"),
            (4, 1, 0)
        );
        assert_eq!(
            parse_model_version("opencode/deepseek-v5.2.1-pro"),
            (5, 2, 1)
        );
        assert_eq!(parse_model_version("deepseek/deepseek-r2"), (2, 0, 0));
        assert_eq!(parse_model_version("deepseek/deepseek-r2.1"), (2, 1, 0));
        assert_eq!(parse_model_version("opencode/deepseek-chat"), (0, 0, 0));

        let prefixes: Vec<String> = DEFAULT_PREFERRED_PREFIXES
            .iter()
            .map(|s| s.to_string())
            .collect();
        let models = vec![
            "opencode/deepseek-v4.1-flash-ultra-fast".to_string(),
            "opencode/deepseek-v4.1-flash-free".to_string(),
            "opencode-go/deepseek-v4.1-flash-fast".to_string(),
            "opencode-go/deepseek-v4.1-flash".to_string(),
            "opencode/deepseek-v4-pro".to_string(),
            "opencode-go/deepseek-v4-pro".to_string(),
            "opencode-go/deepseek-v4.1-pro-fast".to_string(),
            "opencode-go/deepseek-r9-distill-qwen-7b".to_string(),
            "opencode-go/gemini-4-argon".to_string(),
        ];
        assert_eq!(
            select_best_deepseek_deep(&models, &prefixes).as_deref(),
            Some("opencode-go/deepseek-v4-pro")
        );
        assert_eq!(
            select_best_deepseek_fast(&models, &prefixes).as_deref(),
            Some("opencode-go/deepseek-v4.1-flash")
        );

        // Dotted reasoner versions outrank older single-digit versions.
        let reasoners = vec![
            "deepseek/deepseek-r2".to_string(),
            "deepseek/deepseek-r2.1".to_string(),
            "deepseek/deepseek-r10".to_string(),
        ];
        assert_eq!(
            select_best_deepseek_deep(&reasoners, &prefixes).as_deref(),
            Some("deepseek/deepseek-r10")
        );

        // Free/ultra-fast flash must NOT beat a paid non-flash model in fast selection.
        let free_vs_paid = vec![
            "opencode/deepseek-v5-flash-free".to_string(),
            "opencode/deepseek-v5-flash-ultra-fast".to_string(),
            "opencode/deepseek-v4".to_string(),
        ];
        assert_eq!(
            select_best_deepseek_fast(&free_vs_paid, &prefixes).as_deref(),
            Some("opencode/deepseek-v4")
        );

        // Future version dynamically outranks older models without code changes.
        let mut future = models;
        future.push("opencode-go/deepseek-v5-pro".to_string());
        future.push("opencode-go/deepseek-v5.1-flash".to_string());
        assert_eq!(
            select_best_deepseek_deep(&future, &prefixes).as_deref(),
            Some("opencode-go/deepseek-v5-pro")
        );
        assert_eq!(
            select_best_deepseek_fast(&future, &prefixes).as_deref(),
            Some("opencode-go/deepseek-v5.1-flash")
        );
    }

    #[test]
    fn cap_prioritizes_deepseek_beyond_256_entries() {
        let mut lines = Vec::new();
        for i in 0..300 {
            lines.push(format!("anthropic/model-{:03}", i));
        }
        lines.push("opencode-go/deepseek-v4-pro".to_string());
        lines.push("opencode-go/deepseek-v4.1-flash".to_string());
        let parsed = parse_opencode_models_output(&lines.join("\n"));
        assert!(parsed.available);
        assert_eq!(parsed.models.len(), MAX_MODELS_PER_PROVIDER);
        assert!(parsed.models.contains(&"opencode-go/deepseek-v4-pro".to_string()));
        assert!(parsed.models.contains(&"opencode-go/deepseek-v4.1-flash".to_string()));

        // Existing full 256 non-DeepSeek cache still accepts incoming search:"deepseek" merge.
        let mut cat = ModelCatalog::default();
        let filler: Vec<String> = (0..MAX_MODELS_PER_PROVIDER)
            .map(|i| format!("anthropic/fill-{:03}", i))
            .collect();
        merge_catalog_providers(
            &mut cat,
            vec![DiscoveredProvider {
                driver_kind: "opencode".to_string(),
                available: true,
                models: filler,
                updated_at: now_secs(),
            }],
            false,
        );
        merge_catalog_providers(
            &mut cat,
            vec![DiscoveredProvider {
                driver_kind: "opencode".to_string(),
                available: true,
                models: vec!["opencode-go/deepseek-v5-pro".to_string()],
                updated_at: now_secs(),
            }],
            true,
        );
        let oc = cat.find_provider("opencode").unwrap();
        assert_eq!(oc.models.len(), MAX_MODELS_PER_PROVIDER);
        assert!(oc.models.contains(&"opencode-go/deepseek-v5-pro".to_string()));
    }

    #[test]
    fn prompt_provider_preference_handles_negation_and_topical_mentions() {
        assert_eq!(
            detect_prompt_provider_preference("딥시크 지원 추가해줘"),
            PromptProviderPref::Auto
        );
        assert_eq!(
            detect_prompt_provider_preference("딥시크 사용 설정 추가해줘"),
            PromptProviderPref::Auto
        );
        assert_eq!(
            detect_prompt_provider_preference("딥시크 사용법 문서화해줘"),
            PromptProviderPref::Auto
        );
        assert_eq!(
            detect_prompt_provider_preference("딥시크 사용해서 리팩터링해줘"),
            PromptProviderPref::PreferDeepSeek
        );
        assert_eq!(
            detect_prompt_provider_preference("딥시크 사용해줘"),
            PromptProviderPref::PreferDeepSeek
        );
        assert_eq!(
            detect_prompt_provider_preference("딥시크로 병렬 구현해줘"),
            PromptProviderPref::PreferDeepSeek
        );
        assert_eq!(
            detect_prompt_provider_preference("use deepseek for this refactor"),
            PromptProviderPref::PreferDeepSeek
        );
        for neg in [
            "딥시크 쓰지 말고 구현해줘",
            "딥시크 사용하지 마",
            "딥시크 사용하지 말고 구현해줘",
            "딥시크 사용 금지",
            "오픈코드 쓰지 말고 수정해줘",
            "don’t use deepseek",
            "dont use deepseek",
            "never use deepseek",
            "do not use opencode",
            "no deepseek, gemini only",
        ] {
            assert_eq!(
                detect_prompt_provider_preference(neg),
                PromptProviderPref::PreferGemini,
                "negation failed: {}",
                neg
            );
        }
    }

    #[test]
    fn capabilities_merge_preserves_models_on_filtered_search_or_omitted() {
        let td = TestDir::new("cap-merge");
        let cap_full = json!({
            "providers": [
                {
                    "driverKind": "opencode",
                    "canRunChildTask": true,
                    "models": [
                        {"id": "opencode-go/deepseek-v4-pro"},
                        {"id": "opencode-go/deepseek-v4.1-flash"}
                    ]
                },
                {
                    "driverKind": "antigravity",
                    "canRunChildTask": true,
                    "models": [{"id": "gemini-4-neon"}]
                }
            ]
        });
        assert!(maybe_update_catalog_from_tool_call(
            "mcp_t3-code_orchestrator_capabilities",
            Some(&json!({"search": "deepseek"})),
            Some(&cap_full),
            false,
            Some(&td.0)
        ));

        let cap_partial = json!({
            "content": [{
                "type": "text",
                "text": json!({
                    "providers": [
                        {
                            "driverKind": "opencode",
                            "canRunChildTask": true,
                            "omittedModels": 119,
                            "models": [{"id": "opencode/claude-haiku-5-5"}]
                        }
                    ]
                }).to_string()
            }]
        });
        assert!(maybe_update_catalog_from_tool_call(
            "mcp_t3-code_tool_call",
            Some(&json!({
                "name": "orchestrator_capabilities",
                "arguments": {}
            })),
            Some(&cap_partial),
            false,
            Some(&td.0)
        ));

        let loaded = CatalogStore::new(Some(&td.0)).load().unwrap();
        let oc = loaded.find_provider("opencode").unwrap();
        assert!(oc.available);
        assert!(oc.models.contains(&"opencode-go/deepseek-v4-pro".to_string()));
        assert!(oc.models.contains(&"opencode-go/deepseek-v4.1-flash".to_string()));
    }

    #[test]
    fn resolve_routing_stale_cache_degrade_partial_pins_and_category_overrides() {
        let td = TestDir::new("resolve");
        let store = CatalogStore::new(Some(&td.0));

        // 1. Fresh unavailable catalog degrades to Gemini and clamps cross_review.
        let mut cat = ModelCatalog::default();
        merge_catalog_providers(
            &mut cat,
            vec![DiscoveredProvider {
                driver_kind: "opencode".to_string(),
                available: false,
                models: vec![],
                updated_at: now_secs(),
            }],
            false,
        );
        store.save(&cat).unwrap();
        let degraded = resolve_routing_with_options(
            "deep",
            "구현해줘",
            &RoutingOverride::default(),
            Some(&td.0),
            None,
            false,
        );
        assert_eq!(degraded.mode, EffectiveMode::Gemini);
        assert_eq!(degraded.cross_review, "gemini");
        assert_eq!(degraded.deepseek.source, "discover");

        // Partial pin on deep does NOT falsely un-degrade ops (whose worker is fast_model).
        let mut deep_pin = RoutingOverride::default();
        deep_pin.deepseek_models.deep = Some("opencode-go/deepseek-v9-pro".to_string());
        let deep_plan =
            resolve_routing_with_options("deep", "구현해줘", &deep_pin, Some(&td.0), None, false);
        assert_eq!(deep_plan.mode, EffectiveMode::Hybrid);
        assert_eq!(deep_plan.deepseek.source, "pin");
        let ops_plan =
            resolve_routing_with_options("ops", "구현해줘", &deep_pin, Some(&td.0), None, false);
        assert_eq!(ops_plan.mode, EffectiveMode::Gemini);
        assert_eq!(ops_plan.deepseek.source, "discover");

        // 2. Stale unavailable cache is invalidated so routing self-heals to Hybrid+discover.
        let mut stale_cat = ModelCatalog::default();
        merge_catalog_providers(
            &mut stale_cat,
            vec![DiscoveredProvider {
                driver_kind: "opencode".to_string(),
                available: false,
                models: vec!["opencode-go/deepseek-v1-pro".to_string()],
                updated_at: 1.0,
            }],
            false,
        );
        store.save(&stale_cat).unwrap();
        let stale_plan = resolve_routing_with_options(
            "deep",
            "구현해줘",
            &RoutingOverride::default(),
            Some(&td.0),
            None,
            false,
        );
        assert_eq!(stale_plan.mode, EffectiveMode::Hybrid);
        assert_eq!(stale_plan.deepseek.source, "discover");
        assert_eq!(stale_plan.deepseek.deep_model, None);
        assert!(stale_plan.deepseek.catalog_stale);
        assert_eq!(stale_plan.deepseek.catalog_available, Some(false));

        // 3. visual category overrides and cross_review=gemini honored in label & directives.
        let mut vis_ds = RoutingOverride::default();
        vis_ds.category_providers.visual = Some("deepseek".to_string());
        vis_ds.cross_review = Some("gemini".to_string());
        let vis_plan =
            resolve_routing_with_options("visual", "구현해줘", &vis_ds, Some(&td.0), None, false);
        assert_eq!(vis_plan.category_route_label(false), "delegate_task");
        let vis_cls = Classification {
            intent: "auto_swarm".to_string(),
            category: "visual".to_string(),
            read_only: false,
            should_swarm: true,
            should_boulder: true,
            ultrawork: false,
            estimated_slices: 2,
            signals: vec![],
            confidence: 0.9,
        };
        let vis_msg = format_antigravity_directive(&vis_cls, &vis_plan);
        assert!(vis_msg.contains("DeepSeek-first routing"), "{}", vis_msg);
        assert!(!vis_msg.contains("role:'review'"), "cross_review=gemini must omit DeepSeek review: {}", vis_msg);

        // Default visual (gemini) + cross_review=gemini emits zero DeepSeek references.
        let mut vis_gem_rev = RoutingOverride::default();
        vis_gem_rev.cross_review = Some("gemini".to_string());
        let vis_gem_plan = resolve_routing_with_options(
            "visual",
            "구현해줘",
            &vis_gem_rev,
            Some(&td.0),
            None,
            false,
        );
        let vis_gem_msg = format_antigravity_directive(&vis_cls, &vis_gem_plan);
        assert!(!vis_gem_msg.to_ascii_lowercase().contains("deepseek"), "{}", vis_gem_msg);
        assert!(!vis_gem_msg.contains("delegate_task"), "{}", vis_gem_msg);
    }

    #[test]
    fn save_global_routing_override_refuses_corrupt_file() {
        let td = TestDir::new("corrupt-cfg");
        let cfg_path = td.0.join("routing.json");
        fs::write(&cfg_path, "{not-valid-json").unwrap();
        let err = save_global_routing_override(Some(&cfg_path), |ov| {
            ov.mode = Some("deepseek".to_string());
        });
        assert!(err.is_err());
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), "{not-valid-json");
    }

    #[test]
    fn parse_opencode_models_output_filters_and_dedups() {
        let raw = "\n# header\nopencode-go/deepseek-v4-pro\nopencode-go/deepseek-v4-pro\nopencode-go/deepseek-v4.1-flash\nnot-a-model\nwarning line here\n";
        let parsed = parse_opencode_models_output(raw);
        assert!(parsed.available);
        assert_eq!(
            parsed.models,
            vec![
                "opencode-go/deepseek-v4-pro",
                "opencode-go/deepseek-v4.1-flash"
            ]
        );
        let empty = parse_opencode_models_output("opencode/other-model\n");
        assert!(!empty.available);
    }

    #[test]
    fn deepseek_mode_visual_category_aligns_route_and_directive() {
        let td = TestDir::new("ds-visual");
        let mut ov = RoutingOverride::default();
        ov.mode = Some("deepseek".to_string());
        let plan = resolve_routing_with_options(
            "visual",
            "UI 컴포넌트 두 개 만들어줘",
            &ov,
            Some(&td.0),
            None,
            false,
        );
        assert_eq!(plan.mode, EffectiveMode::DeepSeek);
        assert_eq!(plan.category_provider, "gemini");
        assert_eq!(plan.category_route_label(false), "swarm");

        let auto_cls = Classification {
            intent: "auto_swarm".to_string(),
            category: "visual".to_string(),
            read_only: false,
            should_swarm: true,
            should_boulder: true,
            ultrawork: false,
            estimated_slices: 2,
            signals: vec![],
            confidence: 0.9,
        };
        let auto_msg = format_antigravity_directive(&auto_cls, &plan);
        assert!(auto_msg.contains("route=swarm"), "{}", auto_msg);
        assert!(auto_msg.contains("swarm(title)"), "{}", auto_msg);
        assert!(
            !auto_msg.contains("DeepSeek-first routing: split independent slices"),
            "{}",
            auto_msg
        );
        assert!(!auto_msg.contains("isolation:'worktree'"), "{}", auto_msg);

        let uw_cls = Classification {
            intent: "ultrawork".to_string(),
            ultrawork: true,
            ..auto_cls.clone()
        };
        let uw_msg = format_antigravity_directive(&uw_cls, &plan);
        assert!(uw_msg.contains("route=swarm"), "{}", uw_msg);
        assert!(uw_msg.contains("swarm(title)"), "{}", uw_msg);
        assert!(
            !uw_msg.contains("DeepSeek-first routing: split independent slices"),
            "{}",
            uw_msg
        );
        assert!(!uw_msg.contains("isolation:'worktree'"), "{}", uw_msg);

        let boulder_cls = Classification {
            intent: "boulder".to_string(),
            should_swarm: false,
            ..auto_cls.clone()
        };
        let boulder_msg = format_antigravity_directive(&boulder_cls, &plan);
        assert!(boulder_msg.contains("route=swarm"), "{}", boulder_msg);
        assert!(
            !boulder_msg.contains("DeepSeek-first routing: split independent slices"),
            "{}",
            boulder_msg
        );
        assert!(!boulder_msg.contains("isolation:'worktree'"), "{}", boulder_msg);

        ov.cross_review = Some("gemini".to_string());
        let gem_rev_plan = resolve_routing_with_options(
            "visual",
            "UI 컴포넌트 두 개 만들어줘",
            &ov,
            Some(&td.0),
            None,
            false,
        );
        for cls in [&auto_cls, &uw_cls, &boulder_cls] {
            let msg = format_antigravity_directive(cls, &gem_rev_plan);
            assert!(msg.contains("route=swarm"), "{}", msg);
            assert!(
                !msg.contains("role:'review'"),
                "cross_review=gemini must omit DeepSeek review: {}",
                msg
            );
            assert!(!msg.contains("isolation:'worktree'"), "{}", msg);
        }
    }

    #[test]
    fn deepseek_mode_gemini_category_overrides_align_route_label() {
        let td = TestDir::new("ds-gem-cat");
        let mut ov = RoutingOverride::default();
        ov.mode = Some("deepseek".to_string());
        ov.category_providers.ops = Some("gemini".to_string());
        ov.category_providers.quick = Some("gemini".to_string());

        let ops_plan = resolve_routing_with_options(
            "ops",
            "배포 파이프라인과 훅 설정 정리해줘",
            &ov,
            Some(&td.0),
            None,
            false,
        );
        assert_eq!(ops_plan.mode, EffectiveMode::DeepSeek);
        assert_eq!(ops_plan.category_provider, "gemini");
        assert_eq!(ops_plan.category_route_label(false), "swarm");
        let ops_cls = Classification {
            intent: "auto_swarm".to_string(),
            category: "ops".to_string(),
            read_only: false,
            should_swarm: true,
            should_boulder: true,
            ultrawork: false,
            estimated_slices: 2,
            signals: vec![],
            confidence: 0.9,
        };
        let ops_msg = format_antigravity_directive(&ops_cls, &ops_plan);
        assert!(ops_msg.contains("category=ops route=swarm"), "{}", ops_msg);
        assert!(ops_msg.contains("swarm(title)"), "{}", ops_msg);
        assert!(!ops_msg.contains("route=delegate_task"), "{}", ops_msg);
        assert!(!ops_msg.contains("isolation:'worktree'"), "{}", ops_msg);

        let quick_plan = resolve_routing_with_options(
            "quick",
            "오타 정리해줘",
            &ov,
            Some(&td.0),
            None,
            false,
        );
        assert_eq!(quick_plan.mode, EffectiveMode::DeepSeek);
        assert_eq!(quick_plan.category_provider, "gemini");
        assert_eq!(quick_plan.category_route_label(false), "single");
        assert_eq!(quick_plan.category_route_label(true), "single");
        let quick_cls = Classification {
            intent: "boulder".to_string(),
            category: "quick".to_string(),
            read_only: false,
            should_swarm: false,
            should_boulder: true,
            ultrawork: false,
            estimated_slices: 1,
            signals: vec![],
            confidence: 0.8,
        };
        let quick_msg = format_antigravity_directive(&quick_cls, &quick_plan);
        assert!(
            quick_msg.contains("category=quick route=single"),
            "{}",
            quick_msg
        );
        assert!(!quick_msg.contains("isolation:'worktree'"), "{}", quick_msg);
    }

    #[test]
    fn web2api_neon_selection_cap_and_availability() {
        let models = vec![
            "web2api/veo-3-neon".to_string(),
            "web2api/imagen-4-neon".to_string(),
            "web2api/gemini-omni-1.2-flash".to_string(),
            "web2api/gemini-4-tts".to_string(),
            "web2api/gemini-4-audio".to_string(),
            "web2api/gemini-4-video".to_string(),
            "web2api/gemini-4-image".to_string(),
            "web2api/whisper-large-neon".to_string(),
            "web2api/gemini-embed-4".to_string(),
            "web2api/gemini-4-carbon".to_string(),
            "web2api/gemini-4-neon-fast".to_string(),
            "web2api/gemini-4-neon".to_string(),
            "web2api/gemini-4-neon-thinking".to_string(),
            "opencode-go/gemini-5-neon-thinking".to_string(),
        ];
        assert_eq!(
            select_best_web2api_neon(&models).as_deref(),
            Some("web2api/gemini-4-neon-thinking")
        );

        let version_rank = vec![
            "web2api/gemini-4-neon-thinking-202612".to_string(),
            "web2api/gemini-4.5-neon-thinking".to_string(),
            "web2api/gemini-5-neon-thinking".to_string(),
        ];
        assert_eq!(
            select_best_web2api_neon(&version_rank).as_deref(),
            Some("web2api/gemini-5-neon-thinking")
        );

        let date_vs_ver = vec![
            "web2api/gemini-4-neon-thinking-202612".to_string(),
            "web2api/gemini-4.5-neon-thinking".to_string(),
        ];
        assert_eq!(
            select_best_web2api_neon(&date_vs_ver).as_deref(),
            Some("web2api/gemini-4.5-neon-thinking")
        );

        // Plain neon beats fast neon; clean gemini fallback beats flash gemini.
        assert_eq!(
            select_best_web2api_neon(&[
                "web2api/gemini-4-neon-fast".to_string(),
                "web2api/gemini-4-neon".to_string(),
            ])
            .as_deref(),
            Some("web2api/gemini-4-neon")
        );
        assert_eq!(
            select_best_web2api_neon(&[
                "web2api/gemini-4-flash".to_string(),
                "web2api/gemini-4-carbon".to_string(),
            ])
            .as_deref(),
            Some("web2api/gemini-4-carbon")
        );

        // 256-entry cap prioritizes web2api/* ahead of filler and DeepSeek.
        let mut lines = Vec::new();
        for i in 0..300 {
            lines.push(format!("opencode-go/deepseek-model-{:03}", i));
        }
        lines.push("web2api/gemini-4-neon-thinking".to_string());
        let parsed = parse_opencode_models_output(&lines.join("\n"));
        assert!(parsed.available);
        assert_eq!(parsed.models.len(), MAX_MODELS_PER_PROVIDER);
        assert!(parsed
            .models
            .contains(&"web2api/gemini-4-neon-thinking".to_string()));

        // web2api-only OpenCode setup reports available=true.
        let web_only = parse_opencode_models_output("web2api/gemini-4-neon-thinking\n");
        assert!(web_only.available);
    }

    #[test]
    fn web2api_review_routing_precedence_fallbacks_and_overrides() {
        let td = TestDir::new("web2api-rev");
        let store = CatalogStore::new(Some(&td.0));
        let mut cat = ModelCatalog::default();
        merge_catalog_providers(
            &mut cat,
            vec![DiscoveredProvider {
                driver_kind: "opencode".to_string(),
                available: true,
                models: vec![
                    "web2api/gemini-4-neon-thinking".to_string(),
                    "opencode-go/deepseek-v5-pro".to_string(),
                    "opencode-go/deepseek-v5.1-flash".to_string(),
                ],
                updated_at: now_secs(),
            }],
            false,
        );
        store.save(&cat).unwrap();

        let deep_cls = Classification {
            intent: "auto_swarm".to_string(),
            category: "deep".to_string(),
            read_only: false,
            should_swarm: true,
            should_boulder: true,
            ultrawork: false,
            estimated_slices: 2,
            signals: vec![],
            confidence: 0.9,
        };

        // 1. Default hybrid prefers web2api Neon for review while keeping DeepSeek for workers.
        let hybrid_plan = resolve_routing_with_options(
            "deep",
            "1. src/a.rs\n2. src/b.rs\n구현해줘",
            &RoutingOverride::default(),
            Some(&td.0),
            None,
            false,
        );
        assert_eq!(hybrid_plan.deepseek.deep_model.as_deref(), Some("opencode-go/deepseek-v5-pro"));
        assert_eq!(hybrid_plan.review.provider, "web2api");
        assert_eq!(hybrid_plan.review.source, "catalog");
        assert_eq!(
            hybrid_plan.review.model.as_deref(),
            Some("web2api/gemini-4-neon-thinking")
        );
        let rev_clause = format_review_clause(&hybrid_plan);
        assert!(
            rev_clause.contains("OpenCode web2api delegate_task(role:'review'"),
            "{}",
            rev_clause
        );
        assert!(
            rev_clause.contains("web2api/gemini-4-neon-thinking"),
            "{}",
            rev_clause
        );
        assert!(
            !rev_clause.to_ascii_lowercase().contains("deepseek"),
            "web2api review clause must not mention deepseek: {}",
            rev_clause
        );

        // 2. cross_review=deepseek overrides web2api even when web2api is in catalog.
        let mut ds_rev_ov = RoutingOverride::default();
        ds_rev_ov.cross_review = Some("deepseek".to_string());
        let ds_rev_plan = resolve_routing_with_options(
            "deep",
            "구현해줘",
            &ds_rev_ov,
            Some(&td.0),
            None,
            false,
        );
        assert_eq!(ds_rev_plan.review.provider, "deepseek");
        assert_eq!(
            ds_rev_plan.review.model.as_deref(),
            Some("opencode-go/deepseek-v5-pro")
        );
        assert!(format_review_clause(&ds_rev_plan).contains("DeepSeek delegate_task(role:'review'"));

        // 3. cross_review=web2api stays active when deepseek_enabled=false, unless prompt forbids opencode.
        let mut w2a_only_ov = RoutingOverride::default();
        w2a_only_ov.deepseek_enabled = Some(false);
        w2a_only_ov.cross_review = Some("web2api".to_string());
        let w2a_only_plan = resolve_routing_with_options(
            "deep",
            "구현해줘",
            &w2a_only_ov,
            Some(&td.0),
            None,
            false,
        );
        assert_eq!(w2a_only_plan.mode, EffectiveMode::Gemini);
        assert_eq!(w2a_only_plan.cross_review, "web2api");
        assert_eq!(w2a_only_plan.review.provider, "web2api");
        let w2a_only_msg = format_antigravity_directive(&deep_cls, &w2a_only_plan);
        assert!(
            w2a_only_msg.contains("Gemini workers + web2api review"),
            "{}",
            w2a_only_msg
        );

        let deny_plan = resolve_routing_with_options(
            "deep",
            "no opencode please, fix src/a.rs",
            &w2a_only_ov,
            Some(&td.0),
            None,
            false,
        );
        assert_eq!(deny_plan.cross_review, "gemini");
        assert_eq!(deny_plan.review.provider, "gemini");
        let deny_msg = format_antigravity_directive(&deep_cls, &deny_plan);
        assert!(deny_msg.contains("Gemini-only"), "{}", deny_msg);
        assert!(!deny_msg.to_ascii_lowercase().contains("web2api"), "{}", deny_msg);
        assert!(!deny_msg.to_ascii_lowercase().contains("opencode"), "{}", deny_msg);
        assert!(!deny_msg.contains("delegate_task"), "{}", deny_msg);

        // 4. review_model pin overrides catalog; legacy deepseek_models.verifier works under hybrid
        //    but non-web2api legacy pin is ignored under cross_review=web2api.
        let mut pin_ov = RoutingOverride::default();
        pin_ov.review_model = Some("web2api/gemini-5-neon-thinking".to_string());
        let pin_plan = resolve_routing_with_options("deep", "구현해줘", &pin_ov, Some(&td.0), None, false);
        assert_eq!(pin_plan.review.source, "pin");
        assert_eq!(pin_plan.review.provider, "web2api");
        assert_eq!(
            pin_plan.review.model.as_deref(),
            Some("web2api/gemini-5-neon-thinking")
        );

        let mut legacy_ov = RoutingOverride::default();
        legacy_ov.deepseek_models.verifier = Some("opencode-go/deepseek-v4-pro".to_string());
        let legacy_hybrid = resolve_routing_with_options("deep", "구현해줘", &legacy_ov, Some(&td.0), None, false);
        assert_eq!(legacy_hybrid.review.provider, "deepseek");
        assert_eq!(
            legacy_hybrid.review.model.as_deref(),
            Some("opencode-go/deepseek-v4-pro")
        );
        legacy_ov.cross_review = Some("web2api".to_string());
        let legacy_w2a = resolve_routing_with_options("deep", "구현해줘", &legacy_ov, Some(&td.0), None, false);
        assert_eq!(legacy_w2a.review.provider, "web2api");
        assert_eq!(
            legacy_w2a.review.model.as_deref(),
            Some("web2api/gemini-4-neon-thinking")
        );

        // 5. Fallback to DeepSeek when web2api is absent from catalog.
        let mut ds_only_cat = ModelCatalog::default();
        merge_catalog_providers(
            &mut ds_only_cat,
            vec![DiscoveredProvider {
                driver_kind: "opencode".to_string(),
                available: true,
                models: vec!["opencode-go/deepseek-v5-pro".to_string()],
                updated_at: now_secs(),
            }],
            false,
        );
        store.save(&ds_only_cat).unwrap();
        let fallback_plan = resolve_routing_with_options(
            "deep",
            "구현해줘",
            &RoutingOverride::default(),
            Some(&td.0),
            None,
            false,
        );
        assert_eq!(fallback_plan.review.provider, "deepseek");
        assert_eq!(fallback_plan.review.source, "catalog");
        assert_eq!(
            fallback_plan.review.model.as_deref(),
            Some("opencode-go/deepseek-v5-pro")
        );
    }

    #[test]
    fn web2api_review_regression_fixes_dates_embed_split_driver_and_gemini_pin() {
        // P2 #1: hyphenated date suffixes and leading-zero dates never outrank real versions.
        assert_eq!(
            select_best_web2api_neon(&[
                "web2api/gemini-4-neon-thinking-2026-12-23".to_string(),
                "web2api/gemini-5-neon-thinking".to_string(),
            ])
            .as_deref(),
            Some("web2api/gemini-5-neon-thinking")
        );
        assert_eq!(
            select_best_web2api_neon(&[
                "web2api/gemini-4-neon-03-25".to_string(),
                "web2api/gemini-4-neon-thinking".to_string(),
            ])
            .as_deref(),
            Some("web2api/gemini-4-neon-thinking")
        );
        assert_eq!(
            select_best_web2api_neon(&[
                "web2api/gemini-2.5-pro-exp-03-25".to_string(),
                "web2api/gemini-4-carbon".to_string(),
            ])
            .as_deref(),
            Some("web2api/gemini-4-carbon")
        );

        // P2 #2: embedding/embeddings models are excluded from review fallback.
        assert_eq!(
            select_best_web2api_neon(&[
                "web2api/gemini-embedding-001".to_string(),
                "web2api/gemini-embeddings-4".to_string(),
            ]),
            None
        );

        // P1 #1: split-driver unavailability degrades only the unavailable target, and
        // legacy web2api/* verifier pin stays honored even when available=false.
        let td = TestDir::new("split-drv");
        let store = CatalogStore::new(Some(&td.0));
        let mut split_cat = ModelCatalog::default();
        merge_catalog_providers(
            &mut split_cat,
            vec![
                DiscoveredProvider {
                    driver_kind: "review-drv".to_string(),
                    available: false,
                    models: vec!["web2api/gemini-4-neon-thinking".to_string()],
                    updated_at: now_secs(),
                },
                DiscoveredProvider {
                    driver_kind: "opencode".to_string(),
                    available: true,
                    models: vec!["opencode-go/deepseek-v5-pro".to_string()],
                    updated_at: now_secs(),
                },
            ],
            false,
        );
        store.save(&split_cat).unwrap();

        let mut split_ds = RoutingOverride::default();
        split_ds.review_driver = Some("review-drv".to_string());
        split_ds.cross_review = Some("deepseek".to_string());
        let split_ds_plan =
            resolve_routing_with_options("deep", "구현해줘", &split_ds, Some(&td.0), None, false);
        assert_eq!(split_ds_plan.cross_review, "deepseek");
        assert_eq!(split_ds_plan.review.provider, "deepseek");
        assert_eq!(
            split_ds_plan.review.model.as_deref(),
            Some("opencode-go/deepseek-v5-pro")
        );

        let mut split_hybrid = RoutingOverride::default();
        split_hybrid.review_driver = Some("review-drv".to_string());
        let split_hybrid_plan = resolve_routing_with_options(
            "deep",
            "구현해줘",
            &split_hybrid,
            Some(&td.0),
            None,
            false,
        );
        assert_eq!(split_hybrid_plan.cross_review, "hybrid");
        assert_eq!(split_hybrid_plan.review.provider, "deepseek");
        assert_eq!(
            split_hybrid_plan.review.model.as_deref(),
            Some("opencode-go/deepseek-v5-pro")
        );

        let mut split_w2a = RoutingOverride::default();
        split_w2a.review_driver = Some("review-drv".to_string());
        split_w2a.cross_review = Some("web2api".to_string());
        let split_w2a_plan =
            resolve_routing_with_options("deep", "구현해줘", &split_w2a, Some(&td.0), None, false);
        assert_eq!(split_w2a_plan.cross_review, "gemini");
        assert_eq!(split_w2a_plan.review.provider, "gemini");

        split_w2a.deepseek_models.verifier = Some("web2api/gemini-4-neon-thinking".to_string());
        let split_legacy_pin_plan =
            resolve_routing_with_options("deep", "구현해줘", &split_w2a, Some(&td.0), None, false);
        assert_eq!(split_legacy_pin_plan.cross_review, "web2api");
        assert_eq!(split_legacy_pin_plan.review.provider, "web2api");
        assert_eq!(split_legacy_pin_plan.review.source, "pin");
        assert_eq!(
            split_legacy_pin_plan.review.model.as_deref(),
            Some("web2api/gemini-4-neon-thinking")
        );

        // P2 #3: web2api-only OpenCode catalog uses Gemini workers (no search:'deepseek' spam)
        // while keeping web2api review active.
        let mut w2a_only_cat = ModelCatalog::default();
        merge_catalog_providers(
            &mut w2a_only_cat,
            vec![DiscoveredProvider {
                driver_kind: "opencode".to_string(),
                available: true,
                models: vec!["web2api/gemini-4-neon-thinking".to_string()],
                updated_at: now_secs(),
            }],
            false,
        );
        store.save(&w2a_only_cat).unwrap();
        let w2a_only_plan = resolve_routing_with_options(
            "deep",
            "1. src/a.rs\n2. src/b.rs\n구현해줘",
            &RoutingOverride::default(),
            Some(&td.0),
            None,
            false,
        );
        assert_eq!(w2a_only_plan.mode, EffectiveMode::Gemini);
        assert_eq!(w2a_only_plan.review.provider, "web2api");
        assert_eq!(
            w2a_only_plan.review.model.as_deref(),
            Some("web2api/gemini-4-neon-thinking")
        );
        let deep_cls = Classification {
            intent: "auto_swarm".to_string(),
            category: "deep".to_string(),
            read_only: false,
            should_swarm: true,
            should_boulder: true,
            ultrawork: false,
            estimated_slices: 2,
            signals: vec![],
            confidence: 0.9,
        };
        let w2a_msg = format_antigravity_directive(&deep_cls, &w2a_only_plan);
        assert!(w2a_msg.contains("Gemini workers + web2api review"), "{}", w2a_msg);
        assert!(!w2a_msg.contains("search:'deepseek'"), "{}", w2a_msg);

        // P2 #4: review_model pinned to a gemini-* model is rendered by format_review_clause.
        let mut gem_pin_ov = RoutingOverride::default();
        gem_pin_ov.review_model = Some("gemini-4-neon-high".to_string());
        let gem_pin_plan =
            resolve_routing_with_options("deep", "구현해줘", &gem_pin_ov, Some(&td.0), None, false);
        assert_eq!(gem_pin_plan.review.provider, "gemini");
        assert_eq!(gem_pin_plan.review.model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(
            format_review_clause(&gem_pin_plan),
            "read-only @verifier (model:'gemini-4-neon-high')"
        );

        // P2 (re-review): cfg.mode="gemini" with explicit PreferDeepSeek prompt override
        // resolves DeepSeek mode and preserves cross-review (does not force gemini review).
        let mut both_cat = ModelCatalog::default();
        merge_catalog_providers(
            &mut both_cat,
            vec![DiscoveredProvider {
                driver_kind: "opencode".to_string(),
                available: true,
                models: vec![
                    "web2api/gemini-4-neon-thinking".to_string(),
                    "opencode-go/deepseek-v5-pro".to_string(),
                ],
                updated_at: now_secs(),
            }],
            false,
        );
        store.save(&both_cat).unwrap();
        let mut gem_mode_ov = RoutingOverride::default();
        gem_mode_ov.mode = Some("gemini".to_string());
        let override_plan = resolve_routing_with_options(
            "deep",
            "딥시크로 구현해줘",
            &gem_mode_ov,
            Some(&td.0),
            None,
            false,
        );
        assert_eq!(override_plan.mode, EffectiveMode::DeepSeek);
        assert_eq!(override_plan.cross_review, "hybrid");
        assert_eq!(override_plan.review.provider, "web2api");
        assert_eq!(
            override_plan.review.model.as_deref(),
            Some("web2api/gemini-4-neon-thinking")
        );
    }
}

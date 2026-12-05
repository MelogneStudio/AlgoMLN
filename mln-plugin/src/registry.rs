use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use mln_lang::{Arg, Diagnostic, Expr, PluginBlock, Span, Stmt, SyntaxExtensions};
use mln_std::{std_registry, OpSpec};
use rust_decimal::Decimal;

/// Capabilities a plugin can request/be granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    /// Required to register DSL syntax/operators/comparators/suffixes/blocks.
    RegisterDsl,
    /// Read OHLCV/market series.
    ReadMarketData,
    /// Emit diagnostics during execution.
    EmitDiagnostics,
}

/// Declared default when an optional plugin is skipped during a backtest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginDefault {
    Num(Decimal),
    Bool(bool),
}

/// Identifying metadata for fingerprinting a plugin (T7-08).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PluginIdentity {
    pub id: String,
    pub version: String,
    pub content_hash: String,
}

/// Manifest describing a plugin's identity, capabilities, and optionality.
#[derive(Debug, Clone)]
pub struct PluginManifest {
    pub id: String,
    pub version: String,
    pub content_hash: String,
    pub capabilities: HashSet<Capability>,
    pub optional: bool,
    pub default_value: Option<PluginDefault>,
}

impl PluginManifest {
    pub fn identity(&self) -> PluginIdentity {
        PluginIdentity {
            id: self.id.clone(),
            version: self.version.clone(),
            content_hash: self.content_hash.clone(),
        }
    }
}

/// Hygiene-aware name generator passed to plugin expanders (T7-04).
#[derive(Debug)]
pub struct HygieneCtx {
    used_names: HashSet<String>,
    counter: usize,
}

impl HygieneCtx {
    pub(crate) fn new(used_names: HashSet<String>) -> Self {
        Self {
            used_names,
            counter: 0,
        }
    }

    /// Generates a fresh identifier that is guaranteed not to collide with any user name.
    pub fn fresh_name(&mut self, hint: &str) -> String {
        loop {
            let candidate = format!("__mln_hyg_{}_{}", self.counter, hint);
            self.counter += 1;
            if !self.used_names.contains(&candidate) {
                self.used_names.insert(candidate.clone());
                return candidate;
            }
        }
    }
}

/// Result of expanding a single expression (may emit hoisted helper statements).
#[derive(Debug, Clone)]
pub struct ExpandedExpr {
    pub hoisted: Vec<Stmt>,
    pub expr: Expr,
}

impl ExpandedExpr {
    pub fn pure(expr: Expr) -> Self {
        Self {
            hoisted: Vec::new(),
            expr,
        }
    }
}

pub type OpExpander =
    Arc<dyn Fn(&[Arg], &mut HygieneCtx, Span) -> Result<ExpandedExpr, Diagnostic> + Send + Sync>;
pub type SuffixExpander = Arc<dyn Fn(Decimal, Span) -> Result<Expr, Diagnostic> + Send + Sync>;
pub type ComparatorExpander = Arc<
    dyn Fn(Expr, Expr, &mut HygieneCtx, Span) -> Result<ExpandedExpr, Diagnostic> + Send + Sync,
>;
pub type BlockExpander =
    Arc<dyn Fn(&PluginBlock, &mut HygieneCtx) -> Result<Vec<Stmt>, Diagnostic> + Send + Sync>;

/// A namespaced plugin operator (`ns.fn(...)`) backed by an [`OpSpec`] and AST expander.
#[derive(Clone)]
pub struct PluginOperator {
    pub namespace: String,
    pub spec: OpSpec,
    pub expander: OpExpander,
}

/// A plugin number suffix (`10bps`).
#[derive(Clone)]
pub struct PluginSuffix {
    pub suffix: String,
    pub expander: SuffixExpander,
}

/// A plugin named comparator (`a crosses_above b`).
#[derive(Clone)]
pub struct PluginComparator {
    pub name: String,
    pub expander: ComparatorExpander,
}

/// A plugin generic block (`risk 5%: ...`).
#[derive(Clone)]
pub struct PluginBlockDef {
    pub keyword: String,
    pub expander: BlockExpander,
}

/// Bundle of DSL extensions submitted by a plugin via `register_dsl`.
#[derive(Default, Clone)]
pub struct DslRegistration {
    pub operators: Vec<PluginOperator>,
    pub suffixes: Vec<PluginSuffix>,
    pub comparators: Vec<PluginComparator>,
    pub blocks: Vec<PluginBlockDef>,
}

/// Central registry of installed plugins and their DSL extensions.
#[derive(Default, Clone)]
pub struct PluginRegistry {
    plugins: HashMap<String, PluginManifest>,
    plugin_order: Vec<String>,
    operators: HashMap<(String, String), (String, PluginOperator)>,
    suffixes: HashMap<String, (String, PluginSuffix)>,
    comparators: HashMap<String, (String, PluginComparator)>,
    blocks: HashMap<String, (String, PluginBlockDef)>,
    known_suffix_plugins: HashMap<String, String>,
    known_block_plugins: HashMap<String, String>,
}

const CORE_KEYWORDS: &[&str] = &[
    "def",
    "return",
    "and",
    "or",
    "not",
    "if",
    "else",
    "true",
    "false",
    "state",
    "on",
    "while",
    "score",
    "portfolio",
    "use",
    "for",
    "break",
    "continue",
    "class",
    "import",
    "lambda",
    "try",
    "except",
    "with",
    "global",
    "nonlocal",
    "pass",
    "del",
    "yield",
    "async",
    "await",
    "raise",
    "assert",
    "is",
    "in",
];

const CORE_BUILTINS: &[&str] = &[
    "open", "high", "low", "close", "volume", "entry", "exit", "position", "symbol",
];

const CORE_SUFFIXES: &[&str] = &["m", "h", "d", "w"];

fn is_core_name_collision(name: &str) -> bool {
    CORE_KEYWORDS.contains(&name)
        || CORE_BUILTINS.contains(&name)
        || std_registry().get(name).is_some()
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a plugin manifest.
    pub fn install_plugin(&mut self, manifest: PluginManifest) -> Result<(), Diagnostic> {
        if self.plugins.contains_key(&manifest.id) {
            return Err(Diagnostic::error(
                "E0700",
                format!("plugin `{}` is already registered", manifest.id),
                Span::empty(0),
            ));
        }
        self.plugin_order.push(manifest.id.clone());
        self.plugins.insert(manifest.id.clone(), manifest);
        Ok(())
    }

    /// Records a hint mapping an uninstalled suffix to a known plugin name (T7-03).
    pub fn suggest_suffix_plugin(&mut self, suffix: impl Into<String>, plugin: impl Into<String>) {
        self.known_suffix_plugins
            .insert(suffix.into(), plugin.into());
    }

    /// Records a hint mapping an uninstalled block keyword to a known plugin name (T7-03).
    pub fn suggest_block_plugin(&mut self, keyword: impl Into<String>, plugin: impl Into<String>) {
        self.known_block_plugins
            .insert(keyword.into(), plugin.into());
    }

    /// Registers DSL extensions for an installed plugin, enforcing `register_dsl` (E0701)
    /// and core keyword/built-in collision checks (E0700).
    pub fn register_dsl(
        &mut self,
        plugin_id: &str,
        reg: DslRegistration,
    ) -> Result<(), Diagnostic> {
        let Some(manifest) = self.plugins.get(plugin_id) else {
            return Err(Diagnostic::error(
                "E0701",
                format!("plugin `{plugin_id}` is not installed"),
                Span::empty(0),
            ));
        };
        if !manifest.capabilities.contains(&Capability::RegisterDsl) {
            return Err(Diagnostic::error(
                "E0701",
                format!(
                    "plugin `{plugin_id}` lacks the `register_dsl` capability and cannot register DSL extensions"
                ),
                Span::empty(0),
            ));
        }

        // Validate all names before mutating state (atomic registration).
        let mut seen_ops = HashSet::new();
        for op in &reg.operators {
            if is_core_name_collision(&op.namespace) || is_core_name_collision(op.spec.name) {
                return Err(Diagnostic::error(
                    "E0700",
                    format!(
                        "plugin operator `{}.{}` collides with a core keyword or built-in",
                        op.namespace, op.spec.name
                    ),
                    Span::empty(0),
                ));
            }
            let key = (op.namespace.clone(), op.spec.name.to_string());
            if self.operators.contains_key(&key) || !seen_ops.insert(key) {
                return Err(Diagnostic::error(
                    "E0700",
                    format!(
                        "plugin operator `{}.{}` is already registered",
                        op.namespace, op.spec.name
                    ),
                    Span::empty(0),
                ));
            }
        }

        let mut seen_suffixes = HashSet::new();
        for suf in &reg.suffixes {
            if CORE_SUFFIXES.contains(&suf.suffix.as_str())
                || is_core_name_collision(&suf.suffix)
                || self.suffixes.contains_key(&suf.suffix)
                || !seen_suffixes.insert(suf.suffix.as_str())
            {
                return Err(Diagnostic::error(
                    "E0700",
                    format!(
                        "plugin suffix `{}` collides with a core suffix, keyword, or built-in",
                        suf.suffix
                    ),
                    Span::empty(0),
                ));
            }
        }

        let mut seen_cmps = HashSet::new();
        for cmp in &reg.comparators {
            if is_core_name_collision(&cmp.name)
                || self.comparators.contains_key(&cmp.name)
                || !seen_cmps.insert(cmp.name.as_str())
            {
                return Err(Diagnostic::error(
                    "E0700",
                    format!(
                        "plugin comparator `{}` collides with a core keyword or built-in",
                        cmp.name
                    ),
                    Span::empty(0),
                ));
            }
        }

        let mut seen_blocks = HashSet::new();
        for blk in &reg.blocks {
            if is_core_name_collision(&blk.keyword)
                || self.blocks.contains_key(&blk.keyword)
                || !seen_blocks.insert(blk.keyword.as_str())
            {
                return Err(Diagnostic::error(
                    "E0700",
                    format!(
                        "plugin block keyword `{}` collides with a core keyword or built-in",
                        blk.keyword
                    ),
                    Span::empty(0),
                ));
            }
        }

        for op in reg.operators {
            let key = (op.namespace.clone(), op.spec.name.to_string());
            self.operators.insert(key, (plugin_id.to_string(), op));
        }
        for suf in reg.suffixes {
            self.suffixes
                .insert(suf.suffix.clone(), (plugin_id.to_string(), suf));
        }
        for cmp in reg.comparators {
            self.comparators
                .insert(cmp.name.clone(), (plugin_id.to_string(), cmp));
        }
        for blk in reg.blocks {
            self.blocks
                .insert(blk.keyword.clone(), (plugin_id.to_string(), blk));
        }
        Ok(())
    }

    /// Builds [`SyntaxExtensions`] for lexing and parsing programs with this registry.
    pub fn syntax_extensions(&self) -> SyntaxExtensions {
        let mut ext = SyntaxExtensions::new();
        for suf in self.suffixes.keys() {
            ext.add_suffix(suf.clone());
        }
        for kw in self.blocks.keys() {
            ext.add_block_keyword(kw.clone());
        }
        for cmp in self.comparators.keys() {
            ext.add_comparator(cmp.clone());
        }
        for (suf, plugin) in &self.known_suffix_plugins {
            ext.suggest_suffix_plugin(suf.clone(), plugin.clone());
        }
        for (kw, plugin) in &self.known_block_plugins {
            ext.suggest_block_plugin(kw.clone(), plugin.clone());
        }
        ext
    }

    pub fn get_operator(&self, ns: &str, name: &str) -> Option<&PluginOperator> {
        self.operators
            .get(&(ns.to_string(), name.to_string()))
            .map(|(_, op)| op)
    }

    pub fn get_suffix(&self, suffix: &str) -> Option<&PluginSuffix> {
        self.suffixes.get(suffix).map(|(_, s)| s)
    }

    pub fn get_comparator(&self, name: &str) -> Option<&PluginComparator> {
        self.comparators.get(name).map(|(_, c)| c)
    }

    pub fn get_block(&self, keyword: &str) -> Option<&PluginBlockDef> {
        self.blocks.get(keyword).map(|(_, b)| b)
    }

    pub fn manifests(&self) -> Vec<&PluginManifest> {
        self.plugin_order
            .iter()
            .filter_map(|id| self.plugins.get(id))
            .collect()
    }

    pub fn identities(&self) -> Vec<PluginIdentity> {
        self.manifests().into_iter().map(|m| m.identity()).collect()
    }
}

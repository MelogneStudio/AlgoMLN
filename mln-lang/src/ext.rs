use std::collections::{HashMap, HashSet};

/// Syntax extensions registered by active plugins for lexing and parsing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyntaxExtensions {
    /// Registered number suffixes (e.g., `"bps"`, `"ticks"`).
    pub suffixes: HashSet<String>,
    /// Registered generic block keywords (e.g., `"risk"`, `"alert"`).
    pub block_keywords: HashSet<String>,
    /// Registered named comparators in the comparison tier (e.g., `"crosses_above"`).
    pub comparators: HashSet<String>,
    /// Optional catalog mapping known suffixes to the plugin that provides them.
    pub known_suffix_plugins: HashMap<String, String>,
    /// Optional catalog mapping known block keywords to the plugin that provides them.
    pub known_block_plugins: HashMap<String, String>,
}

impl SyntaxExtensions {
    /// Creates an empty [`SyntaxExtensions`] configuration (core language only).
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a number suffix (e.g., `"bps"`).
    ///
    /// Note: `"m"`, `"h"`, `"d"`, and `"w"` are reserved for built-in timeframe
    /// literals and take precedence over plugin suffixes during lexing.
    pub fn add_suffix(&mut self, suffix: impl Into<String>) {
        self.suffixes.insert(suffix.into());
    }

    /// Registers a generic block keyword (e.g., `"risk"`).
    pub fn add_block_keyword(&mut self, keyword: impl Into<String>) {
        self.block_keywords.insert(keyword.into());
    }

    /// Registers a named comparator (e.g., `"crosses_above"`).
    pub fn add_comparator(&mut self, name: impl Into<String>) {
        self.comparators.insert(name.into());
    }

    /// Records a known-plugin suggestion for an uninstalled suffix.
    pub fn suggest_suffix_plugin(&mut self, suffix: impl Into<String>, plugin: impl Into<String>) {
        self.known_suffix_plugins
            .insert(suffix.into(), plugin.into());
    }

    /// Records a known-plugin suggestion for an uninstalled block keyword.
    pub fn suggest_block_plugin(&mut self, keyword: impl Into<String>, plugin: impl Into<String>) {
        self.known_block_plugins
            .insert(keyword.into(), plugin.into());
    }

    /// Formats a help hint suggesting installing the plugin that provides `suffix`.
    pub fn suffix_install_help(&self, suffix: &str) -> String {
        if let Some(plugin) = self.known_suffix_plugins.get(suffix) {
            format!("install plugin `{plugin}` which provides the `{suffix}` number suffix")
        } else {
            format!("install the plugin that provides the `{suffix}` number suffix")
        }
    }

    /// Formats a help hint suggesting installing the plugin that provides `keyword`.
    pub fn block_install_help(&self, keyword: &str) -> String {
        if let Some(plugin) = self.known_block_plugins.get(keyword) {
            format!("install plugin `{plugin}` which provides the `{keyword}` block")
        } else {
            format!("install the plugin that provides the `{keyword}` block")
        }
    }
}

//! Injectable environment access.
//!
//! Every configuration entry point that reads environment variables has a
//! `_with` variant taking a [`Environment`]. Production code uses
//! [`ProcessEnvironment`]; tests use [`MapEnvironment`] so they never mutate or
//! observe the developer's real environment.

use std::collections::BTreeMap;

/// Read-only view over environment variables.
pub trait Environment {
    /// Returns the value of `key`, or `None` when it is unset (or not
    /// representable as UTF-8).
    fn var(&self, key: &str) -> Option<String>;
}

/// The real process environment.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProcessEnvironment;

impl Environment for ProcessEnvironment {
    fn var(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

/// In-memory environment snapshot for tests and embedders.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MapEnvironment {
    vars: BTreeMap<String, String>,
}

impl MapEnvironment {
    /// Creates an empty environment.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces `key`.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.vars.insert(key.into(), value.into());
        self
    }

    /// Builder variant of [`MapEnvironment::insert`].
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.insert(key, value);
        self
    }

    /// Removes `key` if present.
    pub fn remove(&mut self, key: &str) {
        self.vars.remove(key);
    }

    /// Number of variables in the snapshot.
    pub fn len(&self) -> usize {
        self.vars.len()
    }

    /// Whether the snapshot is empty.
    pub fn is_empty(&self) -> bool {
        self.vars.is_empty()
    }
}

impl<K, V> FromIterator<(K, V)> for MapEnvironment
where
    K: Into<String>,
    V: Into<String>,
{
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut environment = Self::new();
        for (key, value) in iter {
            environment.insert(key, value);
        }
        environment
    }
}

impl Environment for MapEnvironment {
    fn var(&self, key: &str) -> Option<String> {
        self.vars.get(key).cloned()
    }
}

impl Environment for &MapEnvironment {
    fn var(&self, key: &str) -> Option<String> {
        self.vars.get(key).cloned()
    }
}

/// Returns a trimmed, non-empty environment value.
pub(crate) fn non_empty_var(env: &dyn Environment, key: &str) -> Option<String> {
    env.var(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_environment_semantics() {
        let mut env = MapEnvironment::new();
        env.insert("A", "1").insert("B", "  ");
        assert_eq!(env.var("A").as_deref(), Some("1"));
        assert_eq!(env.var("B").as_deref(), Some("  "));
        assert_eq!(env.var("C"), None);
        assert_eq!(non_empty_var(&env, "B"), None);
        assert_eq!(non_empty_var(&env, "A").as_deref(), Some("1"));
        env.remove("A");
        assert_eq!(env.var("A"), None);
        assert_eq!(env.len(), 1);

        let built: MapEnvironment = [("K", "V")].into_iter().collect();
        assert_eq!(built.var("K").as_deref(), Some("V"));
        assert!(!built.is_empty());
    }

    #[test]
    fn process_environment_reads_process_vars() {
        // Every process has PATH set on the platforms we support.
        let env = ProcessEnvironment;
        let expected = std::env::var("PATH").ok();
        assert_eq!(env.var("PATH"), expected);
    }
}

//! Tiny `--flag value` parser (no external dependency).

use std::collections::HashMap;

use forge_autonomi::network::looks_like_key;

/// An argument as an error may show it: never one that looks like a key.
fn shown(text: &str) -> &str {
    if looks_like_key(text) {
        "(a value that looks like a key, not printed)"
    } else {
        text
    }
}

/// Parsed `--flag value` pairs and bare `--switch`es.
#[derive(Debug, Default)]
pub struct Args {
    values: HashMap<String, String>,
    switches: Vec<String>,
}

impl Args {
    /// Parse `args`; `switches` lists flags that take no value.
    ///
    /// # Errors
    /// Unknown positional arguments or a missing value.
    pub fn parse(args: &[String], switches: &[&str]) -> Result<Self, String> {
        let mut out = Self::default();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let Some(name) = a.strip_prefix("--") else {
                return Err(format!("unexpected argument {}", shown(a)));
            };
            if switches.contains(&name) {
                out.switches.push(name.to_string());
                continue;
            }
            let v = it
                .next()
                .ok_or_else(|| format!("missing value for --{}", shown(name)))?;
            out.values.insert(name.to_string(), v.clone());
        }
        Ok(out)
    }

    /// Value of `--name`.
    ///
    /// # Errors
    /// Missing flag.
    pub fn req(&self, name: &str) -> Result<String, String> {
        self.values
            .get(name)
            .cloned()
            .ok_or_else(|| format!("--{name} is required"))
    }

    /// Optional value of `--name`.
    #[must_use]
    pub fn opt(&self, name: &str) -> Option<String> {
        self.values.get(name).cloned()
    }

    /// Whether `--name` was given.
    #[must_use]
    pub fn has(&self, name: &str) -> bool {
        self.switches.iter().any(|s| s == name)
    }

    /// Refuse any flag or switch not in `known`: an obsolete or misspelt one
    /// would otherwise be ignored silently.
    ///
    /// # Errors
    /// The first unknown flag, in name order.
    pub fn only(&self, known: &[&str]) -> Result<(), String> {
        let unknown = self
            .values
            .keys()
            .chain(&self.switches)
            .filter(|n| !known.contains(&n.as_str()))
            .min();
        match unknown {
            Some(name) => Err(format!("unknown option --{}", shown(name))),
            None => Ok(()),
        }
    }
}

/// Read a secret file (trimmed).
///
/// # Errors
/// IO errors as text.
pub fn read_secret(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("{path}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::Args;

    fn parse(args: &[&str]) -> Result<Args, String> {
        let owned: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
        Args::parse(&owned, &["test-hooks"])
    }

    #[test]
    fn only_refuses_a_flag_or_switch_that_is_not_known() -> Result<(), String> {
        let a = parse(&["--port", "1", "--test-hooks"])?;
        assert_eq!(a.only(&["port", "test-hooks"]), Ok(()));
        assert_eq!(
            a.only(&["port"]),
            Err("unknown option --test-hooks".to_string())
        );
        let b = parse(&["--a-typo", "x", "--port", "1", "--another", "y"])?;
        assert_eq!(
            b.only(&["port"]),
            Err("unknown option --a-typo".to_string())
        );
        Ok(())
    }
}

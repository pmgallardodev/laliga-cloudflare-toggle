//! Environment: the process environment overlaid with `<app dir>/.env`.
//!
//! The Bash script did `set -a; source .env`, so a value in .env wins over
//! the process environment, and the file is read again on every run. This
//! parser covers the subset of shell syntax a dotenv file uses: comments,
//! blank lines, an optional `export`, `KEY=value` with single quotes (literal),
//! double quotes (backslash escapes, `$VAR`/`${VAR}`) and unquoted words
//! (backslash escapes, `$VAR`/`${VAR}`), including quoted values that span
//! lines. Anything else on a line is ignored instead of being executed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct Env {
    vars: HashMap<String, String>,
}

impl Env {
    /// Process environment only (what entrypoint.sh saw).
    pub fn process() -> Self {
        Env {
            vars: std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .collect(),
        }
    }

    /// Process environment plus `.env` from `dir` (if present).
    pub fn with_dotenv(dir: &Path) -> Self {
        let mut env = Env::process();
        let file = dir.join(".env");
        if let Ok(text) = std::fs::read_to_string(&file) {
            env.apply_dotenv(&text);
        }
        env
    }

    #[cfg(test)]
    pub fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        Env {
            vars: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    /// `${NAME:-}`: unset and empty are the same.
    pub fn get(&self, name: &str) -> &str {
        self.vars.get(name).map(String::as_str).unwrap_or("")
    }

    /// `${NAME:-default}`.
    pub fn get_or<'a>(&'a self, name: &str, default: &'a str) -> &'a str {
        match self.vars.get(name) {
            Some(v) if !v.is_empty() => v,
            _ => default,
        }
    }

    pub fn path_or(&self, name: &str, default: PathBuf) -> PathBuf {
        match self.vars.get(name) {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => default,
        }
    }

    pub fn apply_dotenv(&mut self, text: &str) {
        let chars: Vec<char> = text.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            // Start of a logical line: skip blanks
            while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
            if i >= chars.len() {
                break;
            }
            if chars[i] == '\n' {
                i += 1;
                continue;
            }
            if chars[i] == '#' {
                skip_line(&chars, &mut i);
                continue;
            }
            let mut name = read_name(&chars, &mut i);
            if name == "export" && i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                    i += 1;
                }
                name = read_name(&chars, &mut i);
            }
            if name.is_empty() || i >= chars.len() || chars[i] != '=' {
                skip_line(&chars, &mut i);
                continue;
            }
            i += 1;
            match self.read_value(&chars, &mut i) {
                Some(value) => {
                    self.vars.insert(name, value);
                }
                None => break, // unterminated quote: bash would fail to source the rest
            }
            skip_line(&chars, &mut i);
        }
    }

    fn read_value(&self, c: &[char], i: &mut usize) -> Option<String> {
        let mut out = String::new();
        while *i < c.len() {
            match c[*i] {
                ' ' | '\t' | '\n' | ';' => break,
                '\'' => {
                    *i += 1;
                    let start = *i;
                    while *i < c.len() && c[*i] != '\'' {
                        *i += 1;
                    }
                    if *i >= c.len() {
                        return None;
                    }
                    out.extend(&c[start..*i]);
                    *i += 1;
                }
                '"' => {
                    *i += 1;
                    loop {
                        if *i >= c.len() {
                            return None;
                        }
                        match c[*i] {
                            '"' => {
                                *i += 1;
                                break;
                            }
                            '\\' if *i + 1 < c.len()
                                && matches!(c[*i + 1], '$' | '`' | '"' | '\\' | '\n') =>
                            {
                                if c[*i + 1] != '\n' {
                                    out.push(c[*i + 1]);
                                }
                                *i += 2;
                            }
                            '$' => self.expand(c, i, &mut out),
                            ch => {
                                out.push(ch);
                                *i += 1;
                            }
                        }
                    }
                }
                '\\' => {
                    if *i + 1 < c.len() && c[*i + 1] != '\n' {
                        out.push(c[*i + 1]);
                    }
                    *i += 2;
                }
                '$' => self.expand(c, i, &mut out),
                ch => {
                    out.push(ch);
                    *i += 1;
                }
            }
        }
        Some(out)
    }

    /// `$NAME` or `${NAME}` at c[*i] == '$'.
    fn expand(&self, c: &[char], i: &mut usize, out: &mut String) {
        let mut j = *i + 1;
        if j < c.len() && c[j] == '{' {
            let start = j + 1;
            let mut k = start;
            while k < c.len() && c[k] != '}' {
                k += 1;
            }
            if k < c.len() {
                let name: String = c[start..k].iter().collect();
                out.push_str(self.get(&name));
                *i = k + 1;
                return;
            }
        } else {
            let start = j;
            while j < c.len()
                && (c[j].is_ascii_alphanumeric() || c[j] == '_')
                && !(j == start && c[j].is_ascii_digit())
            {
                j += 1;
            }
            if j > start {
                let name: String = c[start..j].iter().collect();
                out.push_str(self.get(&name));
                *i = j;
                return;
            }
        }
        out.push('$');
        *i += 1;
    }
}

fn read_name(c: &[char], i: &mut usize) -> String {
    let start = *i;
    while *i < c.len() && (c[*i].is_ascii_alphanumeric() || c[*i] == '_') {
        *i += 1;
    }
    let name: String = c[start..*i].iter().collect();
    if name.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
        return String::new();
    }
    name
}

fn skip_line(c: &[char], i: &mut usize) {
    while *i < c.len() && c[*i] != '\n' {
        *i += 1;
    }
    if *i < c.len() {
        *i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_subset() {
        let mut env = Env::from_pairs(&[("DOMAINS", "from-process"), ("HOME", "/root")]);
        env.apply_dotenv(
            "# comment\n\
             CLOUDFLARE_API_TOKEN=\"tok en\"\n\
             DOMAINS='Z:a.test,Y:b.test'\n\
             export DRY_RUN=true\n\
             EMPTY=\n\
             LOG_FILE=\"$HOME/logs/x.log\"\n\
             TELEGRAM_CHAT_ID=-100 # trailing comment\n\
             MULTI=\"line1\n\
             line2\"\n\
             ESC=a\\ b\n",
        );
        assert_eq!(env.get("CLOUDFLARE_API_TOKEN"), "tok en");
        assert_eq!(
            env.get("DOMAINS"),
            "Z:a.test,Y:b.test",
            ".env wins over the process env"
        );
        assert_eq!(env.get("DRY_RUN"), "true");
        assert_eq!(env.get_or("EMPTY", "dflt"), "dflt");
        assert_eq!(env.get("LOG_FILE"), "/root/logs/x.log");
        assert_eq!(env.get("TELEGRAM_CHAT_ID"), "-100");
        assert_eq!(env.get("MULTI"), "line1\nline2");
        assert_eq!(env.get("ESC"), "a b");
    }
}

//! Environment: the process environment overlaid with `<app dir>/.env`.
//!
//! The Bash script did `set -a; source .env`, so a value in .env wins over
//! the process environment, and the file is read again on every run. This
//! parser covers the subset of shell syntax a dotenv file uses: comments,
//! blank lines, an optional `export`, `KEY=value` with single quotes (literal),
//! double quotes and unquoted words (backslash escapes, `$VAR`, `${VAR}` and
//! the default forms `${VAR:-w}`, `${VAR-w}`, `${VAR:=w}`, `${VAR=w}`,
//! `${VAR:+w}`, `${VAR+w}` with Bash's unset/empty semantics), including
//! quoted values that span lines.
//!
//! Anything else (a command, `$(...)`, backticks, `$((...))`, other `${...}`
//! operators, an unterminated quote, text after the value) is an error: the
//! run refuses to start instead of guessing a value such as DRY_RUN.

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

    /// Process environment plus `.env` from `dir` (if present). Err with a
    /// description when the file cannot be read, is not UTF-8 or uses
    /// syntax this parser does not support: a value such as DRY_RUN must
    /// never be lost silently.
    pub fn with_dotenv(dir: &Path) -> Result<Self, String> {
        let mut env = Env::process();
        let file = dir.join(".env");
        let bytes = match std::fs::read(&file) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(env),
            Err(e) => return Err(format!("no se pudo leer: {e}")),
        };
        let text = String::from_utf8(bytes)
            .map_err(|e| format!("no es UTF-8 valido (byte {})", e.utf8_error().valid_up_to()))?;
        env.apply_dotenv(&text)?;
        Ok(env)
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

    pub fn apply_dotenv(&mut self, text: &str) -> Result<(), String> {
        let c: Vec<char> = text.chars().collect();
        let mut i = 0;
        let mut line = 1;
        while i < c.len() {
            skip_blanks(&c, &mut i);
            if i >= c.len() {
                break;
            }
            if c[i] == '\n' {
                i += 1;
                line += 1;
                continue;
            }
            if c[i] == '#' {
                skip_line(&c, &mut i);
                line += 1;
                continue;
            }
            let mut name = read_name(&c, &mut i);
            if name == "export" && i < c.len() && (c[i] == ' ' || c[i] == '\t') {
                skip_blanks(&c, &mut i);
                name = read_name(&c, &mut i);
            }
            if name.is_empty() || i >= c.len() || c[i] != '=' {
                return Err(format!("linea {line}: no es una asignacion VAR=valor"));
            }
            i += 1;
            let start = i;
            let value = self
                .read_value(&c, &mut i)
                .map_err(|e| format!("linea {line}: {e}"))?;
            line += c[start..i].iter().filter(|&&ch| ch == '\n').count();
            // Only blanks and a comment may follow the value
            skip_blanks(&c, &mut i);
            if i < c.len() && c[i] != '\n' && c[i] != '#' {
                return Err(format!("linea {line}: texto despues del valor de {name}"));
            }
            self.vars.insert(name, value);
            skip_line(&c, &mut i);
            line += 1;
        }
        Ok(())
    }

    fn read_value(&mut self, c: &[char], i: &mut usize) -> Result<String, String> {
        let mut out = String::new();
        while *i < c.len() {
            match c[*i] {
                ' ' | '\t' | '\n' => break,
                ';' | '&' | '|' | '<' | '>' | '(' | ')' | '`' => {
                    return Err(format!("caracter '{}' no admitido", c[*i]))
                }
                '\'' => {
                    *i += 1;
                    let start = *i;
                    while *i < c.len() && c[*i] != '\'' {
                        *i += 1;
                    }
                    if *i >= c.len() {
                        return Err("comilla simple sin cerrar".into());
                    }
                    out.extend(&c[start..*i]);
                    *i += 1;
                }
                '"' => {
                    *i += 1;
                    loop {
                        if *i >= c.len() {
                            return Err("comilla doble sin cerrar".into());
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
                            '`' => return Err("comillas invertidas no admitidas".into()),
                            '$' => self.expand(c, i, &mut out)?,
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
                '$' => self.expand(c, i, &mut out)?,
                ch => {
                    out.push(ch);
                    *i += 1;
                }
            }
        }
        Ok(out)
    }

    /// Expansion at c[*i] == '$': `$NAME`, `${NAME}` and the default forms.
    fn expand(&mut self, c: &[char], i: &mut usize, out: &mut String) -> Result<(), String> {
        let j = *i + 1;
        if j < c.len() && c[j] == '(' {
            return Err("sustitucion $(...) no admitida".into());
        }
        if j < c.len() && c[j] == '{' {
            let mut k = j + 1;
            let name_start = k;
            while k < c.len() && (c[k].is_ascii_alphanumeric() || c[k] == '_') {
                k += 1;
            }
            let name: String = c[name_start..k].iter().collect();
            if name.is_empty() || name.starts_with(|ch: char| ch.is_ascii_digit()) {
                return Err("expansion ${...} no admitida".into());
            }
            // Operator, then the word up to the matching '}'
            let (colon, op) = match (c.get(k), c.get(k + 1)) {
                (Some('}'), _) => (false, None),
                (Some(':'), Some(o @ ('-' | '=' | '+'))) => (true, Some(*o)),
                (Some(o @ ('-' | '=' | '+')), _) => (false, Some(*o)),
                _ => return Err(format!("expansion ${{{name}...}} no admitida")),
            };
            let word_start = match op {
                None => k,
                Some(_) => k + if colon { 2 } else { 1 },
            };
            let mut depth = 0;
            let mut end = word_start;
            loop {
                match c.get(end) {
                    None => return Err("${ sin cerrar".into()),
                    Some('{') => depth += 1,
                    Some('}') if depth == 0 => break,
                    Some('}') => depth -= 1,
                    _ => {}
                }
                end += 1;
            }
            let word_chars: Vec<char> = c[word_start..end].to_vec();
            let current = self.vars.get(&name).cloned();
            // ":" tests unset or empty; without it, only unset
            let missing = match &current {
                None => true,
                Some(v) => colon && v.is_empty(),
            };
            match op {
                None => out.push_str(current.as_deref().unwrap_or("")),
                Some('-') | Some('=') => {
                    if missing {
                        let mut wi = 0;
                        let w = self.read_word(&word_chars, &mut wi)?;
                        if op == Some('=') {
                            self.vars.insert(name.clone(), w.clone());
                        }
                        out.push_str(&w);
                    } else {
                        out.push_str(current.as_deref().unwrap_or(""));
                    }
                }
                _ => {
                    if !missing {
                        let mut wi = 0;
                        out.push_str(&self.read_word(&word_chars, &mut wi)?);
                    }
                }
            }
            *i = end + 1;
            return Ok(());
        }
        let start = j;
        let mut k = j;
        while k < c.len() && (c[k].is_ascii_alphanumeric() || c[k] == '_') {
            if k == start && c[k].is_ascii_digit() {
                break;
            }
            k += 1;
        }
        if k > start {
            let name: String = c[start..k].iter().collect();
            out.push_str(self.get(&name));
            *i = k;
        } else {
            out.push('$');
            *i += 1;
        }
        Ok(())
    }

    /// The word of `${VAR:-word}`: quotes and expansions, blanks kept.
    fn read_word(&mut self, c: &[char], i: &mut usize) -> Result<String, String> {
        let mut out = String::new();
        while *i < c.len() {
            match c[*i] {
                '\'' | '"' => {
                    let q = c[*i];
                    *i += 1;
                    while *i < c.len() && c[*i] != q {
                        if q == '"' && c[*i] == '$' {
                            self.expand(c, i, &mut out)?;
                            continue;
                        }
                        out.push(c[*i]);
                        *i += 1;
                    }
                    if *i >= c.len() {
                        return Err("comilla sin cerrar".into());
                    }
                    *i += 1;
                }
                '`' => return Err("comillas invertidas no admitidas".into()),
                '$' => self.expand(c, i, &mut out)?,
                '\\' => {
                    if let Some(&n) = c.get(*i + 1) {
                        out.push(n);
                    }
                    *i += 2;
                }
                ch => {
                    out.push(ch);
                    *i += 1;
                }
            }
        }
        Ok(out)
    }
}

fn skip_blanks(c: &[char], i: &mut usize) {
    while *i < c.len() && (c[*i] == ' ' || c[*i] == '\t') {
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
        )
        .unwrap();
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

    fn dry(process: &[(&str, &str)], dotenv: &str) -> String {
        let mut env = Env::from_pairs(process);
        env.apply_dotenv(dotenv).unwrap();
        env.get("DRY_RUN").to_string()
    }

    #[test]
    fn default_expansions_follow_bash() {
        // Values checked against `set -a; source .env; echo "$DRY_RUN"` in bash
        let f = "DRY_RUN=${DRY_RUN:-true}\n";
        assert_eq!(dry(&[], f), "true");
        assert_eq!(dry(&[("DRY_RUN", "")], f), "true");
        assert_eq!(dry(&[("DRY_RUN", "false")], f), "false");
        assert_eq!(dry(&[("DRY_RUN", "")], "DRY_RUN=${DRY_RUN-true}\n"), "");
        assert_eq!(dry(&[], "DRY_RUN=${DRY_RUN-true}\n"), "true");
        assert_eq!(dry(&[], "DRY_RUN=\"${DRY_RUN:-true}\"\n"), "true");
        assert_eq!(dry(&[], "DRY_RUN=${X:=true}\nY=$X\n"), "true");
        assert_eq!(dry(&[("X", "1")], "DRY_RUN=${X:+true}\n"), "true");
        assert_eq!(dry(&[], "DRY_RUN=${X:+true}\n"), "");
        assert_eq!(dry(&[], "DRY_RUN=${X:-\"tr\"ue}\n"), "true");
        assert_eq!(dry(&[("D", "tr")], "DRY_RUN=${X:-${D}ue}\n"), "true");
    }

    #[test]
    fn unreadable_dotenv_fails_closed() {
        let dir = std::env::temp_dir().join(format!("toggle-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // No .env at all: fine
        assert!(Env::with_dotenv(&dir).is_ok());
        // A non-UTF-8 byte (even in a comment) must not make DRY_RUN vanish
        std::fs::write(dir.join(".env"), b"# caf\xe9\nDRY_RUN=true\n").unwrap();
        assert!(Env::with_dotenv(&dir).is_err());
        // .env that cannot be read (a directory)
        std::fs::remove_file(dir.join(".env")).unwrap();
        std::fs::create_dir(dir.join(".env")).unwrap();
        assert!(Env::with_dotenv(&dir).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unsupported_syntax_is_an_error() {
        for bad in [
            "DRY_RUN=$(echo true)\n",
            "DRY_RUN=`echo true`\n",
            "DRY_RUN=${DRY_RUN#x}\n",
            "DRY_RUN=${#DRY_RUN}\n",
            "DRY_RUN=${DRY_RUN:?missing}\n",
            "DRY_RUN=\"open\n",
            "DRY_RUN='open\n",
            "DRY_RUN=${DRY_RUN:-true\n",
            "source other.env\n",
            "DRY_RUN=true; rm -rf /\n",
            "DRY_RUN=true other\n",
            "DRY_RUN=true && x\n",
        ] {
            let mut env = Env::from_pairs(&[]);
            assert!(env.apply_dotenv(bad).is_err(), "should reject {bad:?}");
        }
    }
}

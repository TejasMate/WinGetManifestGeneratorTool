//! Import package source definitions into PkgScout rules
//! (`rules/*.toml`).
//!
//! Two formats are read: JSON files, and TypeScript files of the form
//! `export default defineShard({...})`. For TypeScript only the object
//! literal is read, with a small parser for
//! strings, numbers, regex literals, arrays and objects. A value that is
//! code (a callback for release notes, say) is kept as "code": the shard
//! is imported when the fields PkgScout needs are plain values.
//!
//! Only website sources are imported; GitHub and SourceForge shards are
//! skipped because PkgScout finds those itself. Shards that read the
//! version from inside the installer (`version: { source: ... }`) are
//! skipped too.

use crate::rules::Rule;
use serde_json::{Map, Value};
use std::path::Path;

/// Marker for values that are code, not data.
const CODE: &str = "\u{0}code";

struct Parser<'a> {
    text: &'a [u8],
    at: usize,
}

impl<'a> Parser<'a> {
    fn skip_space(&mut self) {
        loop {
            while self.at < self.text.len() && self.text[self.at].is_ascii_whitespace() {
                self.at += 1;
            }
            if self.text[self.at..].starts_with(b"//") {
                while self.at < self.text.len() && self.text[self.at] != b'\n' {
                    self.at += 1;
                }
            } else if self.text[self.at..].starts_with(b"/*") {
                match find(&self.text[self.at + 2..], b"*/") {
                    Some(end) => self.at += end + 4,
                    None => self.at = self.text.len(),
                }
            } else {
                return;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn value(&mut self) -> Result<Value, String> {
        self.skip_space();
        let start = self.at;
        let result = match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'\'') | Some(b'"') => self.string().map(Value::String),
            Some(b'`') => self.template(),
            Some(b'/') => self.regex(),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number(),
            _ => self.word(),
        };
        match result {
            Ok(value) => Ok(value),
            Err(_) => {
                // Code (a callback, an identifier, a call): skip it.
                self.at = start;
                self.skip_code()?;
                Ok(Value::String(CODE.into()))
            }
        }
    }

    fn object(&mut self) -> Result<Value, String> {
        self.at += 1;
        let mut map = Map::new();
        loop {
            self.skip_space();
            match self.peek() {
                Some(b'}') => {
                    self.at += 1;
                    return Ok(Value::Object(map));
                }
                Some(b',') => {
                    self.at += 1;
                    continue;
                }
                None => return Err("unclosed object".into()),
                _ => {}
            }
            if self.text[self.at..].starts_with(b"...") {
                return Err("spread".into());
            }
            let key = match self.peek() {
                Some(b'\'') | Some(b'"') => self.string()?,
                _ => {
                    let start = self.at;
                    while self
                        .peek()
                        .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'$')
                    {
                        self.at += 1;
                    }
                    if start == self.at {
                        return Err(format!("bad key at {}", self.at));
                    }
                    String::from_utf8_lossy(&self.text[start..self.at]).to_string()
                }
            };
            self.skip_space();
            if self.peek() == Some(b'(') {
                // Method shorthand: `key(args) { ... }`.
                self.skip_code()?;
                map.insert(key, Value::String(CODE.into()));
                continue;
            }
            if self.peek() != Some(b':') {
                return Err(format!("expected : after {key}"));
            }
            self.at += 1;
            let value = self.value()?;
            map.insert(key, value);
        }
    }

    fn array(&mut self) -> Result<Value, String> {
        self.at += 1;
        let mut items = Vec::new();
        loop {
            self.skip_space();
            match self.peek() {
                Some(b']') => {
                    self.at += 1;
                    return Ok(Value::Array(items));
                }
                Some(b',') => self.at += 1,
                None => return Err("unclosed array".into()),
                _ => items.push(self.value()?),
            }
        }
    }

    fn string(&mut self) -> Result<String, String> {
        let quote = self.text[self.at];
        self.at += 1;
        let mut out = Vec::new();
        while let Some(c) = self.peek() {
            self.at += 1;
            match c {
                b'\\' => {
                    let escaped = self.peek().ok_or("bad escape")?;
                    self.at += 1;
                    out.push(match escaped {
                        b'n' => b'\n',
                        b't' => b'\t',
                        other => other,
                    });
                }
                c if c == quote => return String::from_utf8(out).map_err(|e| e.to_string()),
                c => out.push(c),
            }
        }
        Err("unclosed string".into())
    }

    fn template(&mut self) -> Result<Value, String> {
        let end = find(&self.text[self.at + 1..], b"`").ok_or("unclosed template")?;
        let body = &self.text[self.at + 1..self.at + 1 + end];
        if find(body, b"${").is_some() {
            return Err("template with code".into());
        }
        self.at += end + 2;
        Ok(Value::String(String::from_utf8_lossy(body).to_string()))
    }

    /// `/source/flags` as the string `(?flags)source`.
    fn regex(&mut self) -> Result<Value, String> {
        self.at += 1;
        let start = self.at;
        let mut in_class = false;
        while let Some(c) = self.peek() {
            match c {
                b'\\' => self.at += 1,
                b'[' => in_class = true,
                b']' => in_class = false,
                b'/' if !in_class => break,
                b'\n' => return Err("not a regex".into()),
                _ => {}
            }
            self.at += 1;
        }
        let source = String::from_utf8_lossy(&self.text[start..self.at]).to_string();
        self.at += 1;
        let mut flags = String::new();
        while let Some(c) = self.peek().filter(|c| c.is_ascii_alphabetic()) {
            if matches!(c, b'i' | b's' | b'm') {
                flags.push(c as char);
            }
            self.at += 1;
        }
        Ok(Value::String(regex_string(&source, &flags)))
    }

    fn number(&mut self) -> Result<Value, String> {
        let start = self.at;
        self.at += 1;
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_digit() || c == b'.' || c == b'_')
        {
            self.at += 1;
        }
        let text = String::from_utf8_lossy(&self.text[start..self.at]).replace('_', "");
        text.parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(|number| {
                if text.contains('.') {
                    Value::Number(number)
                } else {
                    Value::Number(serde_json::Number::from(text.parse::<i64>().unwrap_or(0)))
                }
            })
            .ok_or_else(|| "bad number".into())
    }

    fn word(&mut self) -> Result<Value, String> {
        for (word, value) in [
            ("true", Value::Bool(true)),
            ("false", Value::Bool(false)),
            ("null", Value::Null),
        ] {
            let end = self.at + word.len();
            if self.text[self.at..].starts_with(word.as_bytes())
                && !self.text.get(end).is_some_and(|c| {
                    c.is_ascii_alphanumeric() || *c == b'_' || *c == b'.' || *c == b'('
                })
            {
                self.at = end;
                return Ok(value);
            }
        }
        Err("code".into())
    }

    /// Move past one value of code: to the next `,` or closing bracket at
    /// depth 0, skipping strings, templates and nested brackets.
    fn skip_code(&mut self) -> Result<(), String> {
        let mut depth = 0i32;
        while let Some(c) = self.peek() {
            match c {
                b'\'' | b'"' => {
                    self.string()?;
                    continue;
                }
                b'`' => {
                    self.at += 1;
                    while let Some(t) = self.peek() {
                        self.at += 1;
                        if t == b'\\' {
                            self.at += 1;
                        } else if t == b'`' {
                            break;
                        }
                    }
                    continue;
                }
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    if depth == 0 {
                        return Ok(());
                    }
                    depth -= 1;
                }
                b',' if depth == 0 => return Ok(()),
                _ => {}
            }
            self.at += 1;
        }
        Err("unexpected end in code".into())
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// A JavaScript regex source and flags as a Rust pattern string.
pub fn regex_string(source: &str, flags: &str) -> String {
    let source = source.replace("\\/", "/");
    if flags.is_empty() {
        source
    } else {
        format!("(?{flags}){source}")
    }
}

/// The object literal passed to `defineShard(...)`.
pub fn parse_ts(text: &str) -> Result<Value, String> {
    let at = text.find("defineShard(").ok_or("no defineShard(")? + "defineShard(".len();
    let mut parser = Parser {
        text: text.as_bytes(),
        at,
    };
    parser.skip_space();
    if parser.peek() != Some(b'{') {
        return Err("defineShard takes a function (custom code)".into());
    }
    parser.object()
}

fn plain(value: &Value) -> bool {
    match value {
        Value::String(text) => text != CODE,
        Value::Array(items) => items.iter().all(plain),
        Value::Object(map) => map.values().all(plain),
        _ => true,
    }
}

fn text_list(value: Option<&Value>) -> Result<Vec<String>, String> {
    match value {
        None => Ok(Vec::new()),
        Some(Value::String(text)) if text != CODE => Ok(vec![text.clone()]),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(text) if text != CODE => Ok(text.clone()),
                Value::Object(map) => match map.get("url") {
                    Some(Value::String(url)) if url != CODE => Ok(url.clone()),
                    _ => Err("installer entry without a plain url".to_string()),
                },
                _ => Err("installer entry is code".to_string()),
            })
            .collect(),
        _ => Err("value is code".into()),
    }
}

fn text(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) if text != CODE => Some(text.clone()),
        Some(Value::Number(number)) => Some(number.to_string()),
        _ => None,
    }
}

/// A shard as a rule, or why it cannot be one.
pub fn to_rule(id: &str, shard: &Value, label: Option<&str>) -> Result<Rule, String> {
    let strategy = text(shard.get("strategy")).ok_or("strategy is code (custom source)")?;
    let mut rule = Rule {
        id: id.to_string(),
        from: label.map(str::to_string),
        ..Rule::default()
    };
    let (kind, key) = match strategy.as_str() {
        "json" => ("json", "json"),
        "yaml" => ("yaml", "yaml"),
        "page-match" => ("page", "pageMatch"),
        "sort-versions" => ("sort", "sortVersions"),
        "redirect-match" => ("redirect", "redirectMatch"),
        "electron-builder" => ("electron", "electronBuilder"),
        "tauri" => ("tauri", "tauri"),
        "appinstaller" => ("appinstaller", "appinstaller"),
        "todesktop" => ("todesktop", "todesktop"),
        "ms-download-center" => ("msdownload", "msDownloadCenter"),
        "github-release" | "github-commit" | "sourceforge" => {
            return Err(format!("{strategy}: PkgScout finds these itself"));
        }
        other => return Err(format!("{other}: not supported")),
    };
    rule.kind = kind.to_string();
    let options = shard.get(key).ok_or_else(|| format!("no {key} options"))?;
    if !plain(options) {
        return Err(format!("{key} options contain code"));
    }
    match shard.get("version") {
        None => {}
        Some(Value::String(template)) if template != CODE && template.contains("{version}") => {
            rule.version = Some(template.clone());
        }
        Some(_) => return Err("version comes from the installer or code".into()),
    }
    match shard.get("versionRemove") {
        None => {}
        Some(Value::String(text)) if text != CODE => rule.version_remove = Some(text.clone()),
        Some(_) => return Err("versionRemove is code".into()),
    }
    rule.url = crate::rules::OneOrMany::Many(text_list(options.get("url"))?);
    rule.path = text(options.get("path"));
    rule.regex = text(options.get("regex"));
    rule.accept = text(options.get("accept"));
    rule.method = text(options.get("method"));
    rule.body = options.get("body").map(|body| body.to_string());
    rule.platforms = text_list(options.get("platforms"))?;
    rule.max_redirects = options
        .get("maxRedirects")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    rule.app_id = text(options.get("appId"));
    rule.ms_id = options.get("id").and_then(Value::as_u64);
    rule.installers = text_list(shard.get("urls")).map_err(|why| format!("urls: {why}"))?;
    let lists_urls = matches!(
        kind,
        "redirect" | "electron" | "tauri" | "appinstaller" | "todesktop" | "msdownload"
    );
    if rule.installers.is_empty() && !lists_urls {
        return Err("no installer URL templates".into());
    }
    if let Some(regex) = &rule.regex {
        crate::rules::compile(regex)?;
    }
    for template in rule.installers.iter().chain(rule.version.iter()) {
        if !crate::rules::template_ok(template, &rule) {
            return Err(format!("unsupported placeholder in {template}"));
        }
    }
    Ok(rule)
}

/// Import every shard below `dir` (`*.ts` and `*.json`). Returns the rules
/// and the skipped shards with the reason.
pub fn import_dir(dir: &Path, label: Option<&str>) -> (Vec<Rule>, Vec<(String, String)>) {
    let mut rules = Vec::new();
    let mut skipped = Vec::new();
    let mut files: Vec<std::path::PathBuf> = walkdir::WalkDir::new(dir)
        .into_iter()
        .flatten()
        .map(|entry| entry.path().to_path_buf())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext == "ts" || ext == "json")
        })
        .collect();
    files.sort();
    for path in files {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let id = name
            .trim_end_matches(".ts")
            .trim_end_matches(".json")
            .trim_end_matches(".Font")
            .to_string();
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let parsed = if name.ends_with(".json") {
            serde_json::from_str::<Value>(&text).map_err(|error| error.to_string())
        } else {
            parse_ts(&text)
        };
        match parsed.and_then(|shard| to_rule(&id, &shard, label)) {
            Ok(rule) => rules.push(rule),
            Err(why) => skipped.push((id, why)),
        }
    }
    (rules, skipped)
}

/// Rules as a TOML file.
pub fn to_toml(rules: &[Rule], header: &str) -> String {
    fn quote(text: &str) -> String {
        toml::Value::String(text.to_string()).to_string()
    }
    let mut out = String::new();
    for line in header.lines() {
        out.push_str(&format!("# {line}\n"));
    }
    for rule in rules {
        out.push_str("\n[[rule]]\n");
        out.push_str(&format!(
            "id = {}\nkind = {}\n",
            quote(&rule.id),
            quote(&rule.kind)
        ));
        let urls = rule.url.list();
        if !urls.is_empty() {
            out.push_str(&format!(
                "url = [{}]\n",
                urls.iter().map(|u| quote(u)).collect::<Vec<_>>().join(", ")
            ));
        }
        for (key, value) in [
            ("path", &rule.path),
            ("regex", &rule.regex),
            ("method", &rule.method),
            ("body", &rule.body),
            ("accept", &rule.accept),
            ("app_id", &rule.app_id),
            ("version", &rule.version),
            ("version_remove", &rule.version_remove),
        ] {
            if let Some(value) = value {
                out.push_str(&format!("{key} = {}\n", quote(value)));
            }
        }
        if let Some(id) = rule.ms_id {
            out.push_str(&format!("ms_id = {id}\n"));
        }
        if let Some(hops) = rule.max_redirects {
            out.push_str(&format!("max_redirects = {hops}\n"));
        }
        if !rule.platforms.is_empty() {
            out.push_str(&format!(
                "platforms = [{}]\n",
                rule.platforms
                    .iter()
                    .map(|p| quote(p))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !rule.installers.is_empty() {
            out.push_str("installers = [\n");
            for template in &rule.installers {
                out.push_str(&format!("  {},\n", quote(template)));
            }
            out.push_str("]\n");
        }
        if let Some(from) = &rule.from {
            out.push_str(&format!("from = {}\n", quote(from)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_typescript_shard_with_code_for_notes() {
        let source = r#"import x from 'y';
export default defineShard({
	strategy: 'page-match',
	pageMatch: {
		url: 'https://docs.example.com/notes.html', // comment
		regex: /https:\/\/[a-z0-9-]+\.cloudfront\.net\/WPF\/(\d+(?:\.\d+)+)\/App\.msi/i,
	},
	urls: [
		'https://d3.cloudfront.net/WPF/{version}/App.msi',
		{ url: `https://d3.cloudfront.net/ARM/{version}/App.msi`, overrides: { Architecture: 'arm64' } },
	],
	releaseNotes: ({ version }) => ({ source: 'html', regex: Notes.htmlRegex`<td>${version}</td>` }),
	ignoreOtherPrs: true,
});"#;
        let shard = parse_ts(source).unwrap();
        let rule = to_rule("Amazon.AWSVPNClient", &shard, None).unwrap();
        assert_eq!(rule.kind, "page");
        assert_eq!(
            rule.regex.as_deref(),
            Some(r"(?i)https://[a-z0-9-]+\.cloudfront\.net/WPF/(\d+(?:\.\d+)+)/App\.msi")
        );
        assert_eq!(rule.installers.len(), 2);
        assert_eq!(
            rule.installers[1],
            "https://d3.cloudfront.net/ARM/{version}/App.msi"
        );
    }

    #[test]
    fn json_shard_with_version_template_and_skips() {
        let shard: Value = serde_json::from_str(
            r#"{"strategy":"redirect-match","redirectMatch":{"url":["https://d.example.com/x"],"regex":"setup\\.(\\d+(?:\\.\\d+)+)\\.exe$"},"version":"{version}.0","urls":["https://d.example.com/setup.{version}.exe"]}"#,
        )
        .unwrap();
        let rule = to_rule("Wtf.Fast", &shard, None).unwrap();
        assert_eq!(rule.version.as_deref(), Some("{version}.0"));
        let github: Value = serde_json::from_str(
            r#"{"strategy":"github-release","github":{"owner":"a","repo":"b"}}"#,
        )
        .unwrap();
        assert!(
            to_rule("A.B", &github, None)
                .unwrap_err()
                .contains("finds these itself")
        );
        let product: Value = serde_json::from_str(
            r#"{"strategy":"json","json":{"url":"u","path":"v"},"version":{"source":"product"},"urls":["x"]}"#,
        )
        .unwrap();
        assert!(to_rule("A.B", &product, None).is_err());
        let custom = parse_ts("export default defineShard(async () => { return 1; });");
        assert!(custom.is_err());
    }

    #[test]
    fn toml_round_trip() {
        let shard: Value = serde_json::from_str(
            r#"{"strategy":"json","json":{"url":"https://x/latest.json","path":"data.0.version"},"urls":["https://x/{version}/a \"b\".exe"]}"#,
        )
        .unwrap();
        let rule = to_rule("A.B", &shard, Some("import")).unwrap();
        let text = to_toml(std::slice::from_ref(&rule), "test");
        let dir = std::env::temp_dir().join(format!("pkgscout-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.toml"), &text).unwrap();
        let loaded = crate::rules::load_dir(&dir).unwrap();
        assert_eq!(loaded["a.b"], rule);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

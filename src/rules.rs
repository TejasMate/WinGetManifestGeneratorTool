//! Source rules for packages released on ordinary websites.
//!
//! A rule says where a package's newest version is published and, when
//! needed, how to build its installer URLs. The kinds cover the common ways
//! vendors publish releases:
//!
//! | kind | reads |
//! |---|---|
//! | `json` | a JSON document; `path` (dots, numbers for list items) gives the version |
//! | `yaml` | the same for YAML |
//! | `page` | a web page; `regex` finds the version (group `version`, else the first group) |
//! | `sort` | a web page; the highest version among all `regex` matches |
//! | `redirect` | the address a link redirects to; `regex` finds the version in it |
//! | `electron` | an electron-builder `latest.yml` (version and file paths) |
//! | `tauri` | a Tauri updater JSON (version and Windows URLs) |
//! | `appinstaller` | an App Installer XML (MSIX version and URL) |
//! | `todesktop` | ToDesktop's `td-latest.json` for `app_id` |
//! | `msdownload` | a Microsoft Download Center page for `ms_id` |
//!
//! `installers` lists URL templates: `{version}`, `{captures.name}` (a named
//! regex group) and `{version|-|.}` (replace `-` with `.` in the value).
//! Without templates, the URLs the source itself lists are used.
//!
//! Rules live in `*.toml` files in `rules_dir` (default `rules/`), each
//! file a list of `[[rule]]` tables. A rule only decides where to look: the
//! found version and files still go through every plan check (version
//! style, file check, installer type, PR history, installer shape).

use regex::Regex;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

const USER_AGENT: &str = "pkgscout/0.1 (+release check)";

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl Default for OneOrMany {
    fn default() -> Self {
        OneOrMany::Many(Vec::new())
    }
}

impl OneOrMany {
    pub fn list(&self) -> Vec<String> {
        match self {
            OneOrMany::One(value) => vec![value.clone()],
            OneOrMany::Many(values) => values.clone(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub url: OneOrMany,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub regex: Option<String>,
    /// `post` for a JSON API that needs a request body.
    #[serde(default)]
    pub method: Option<String>,
    /// JSON request body (text) for `method = "post"`.
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub accept: Option<String>,
    /// Tauri platforms to take (default: every `windows-*`).
    #[serde(default)]
    pub platforms: Vec<String>,
    /// Redirect hops to follow for `redirect` (default 1).
    #[serde(default)]
    pub max_redirects: Option<usize>,
    #[serde(default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub ms_id: Option<u64>,
    #[serde(default)]
    pub installers: Vec<String>,
    /// The WinGet version built from the found one: `{version}.0`.
    /// Templates use `{version}` for the found version and
    /// `{packageVersion}` for this one.
    #[serde(default)]
    pub version: Option<String>,
    /// Text removed from the found version (`esr` in `128.6.0esr`).
    #[serde(default)]
    pub version_remove: Option<String>,
    /// Use this rule even when the package also has a GitHub repository.
    #[serde(default)]
    pub prefer: bool,
    /// Optional free-form label for where the rule came from.
    #[serde(default)]
    pub from: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RuleFile {
    #[serde(default)]
    rule: Vec<Rule>,
}

/// What a source said: the version and the installer URLs.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub version: String,
    pub urls: Vec<String>,
}

/// Every rule from `dir`, keyed by lower-case package id. A later file
/// wins over an earlier one (files are read in name order), so a
/// hand-written `manual.toml` placed after `imported-*.toml` overrides.
pub fn load_dir(dir: &Path) -> anyhow::Result<HashMap<String, Rule>> {
    let mut files: Vec<_> = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
            .collect(),
        Err(_) => return Ok(HashMap::new()),
    };
    files.sort();
    let mut rules = HashMap::new();
    for file in files {
        let text = std::fs::read_to_string(&file)?;
        let parsed: RuleFile = toml::from_str(&text)
            .map_err(|error| anyhow::anyhow!("{}: {error}", file.display()))?;
        for rule in parsed.rule {
            rules.insert(rule.id.to_ascii_lowercase(), rule);
        }
    }
    Ok(rules)
}

/// The rules of `rules_dir` in the config, loaded once.
pub fn all() -> &'static HashMap<String, Rule> {
    static RULES: OnceLock<HashMap<String, Rule>> = OnceLock::new();
    RULES.get_or_init(|| match load_dir(&crate::settings().rules_dir) {
        Ok(rules) => rules,
        Err(error) => {
            eprintln!("rules: {error}; no rules used");
            HashMap::new()
        }
    })
}

pub fn for_package(package_id: &str) -> Option<&'static Rule> {
    all().get(&package_id.to_ascii_lowercase())
}

/// Point packages that have a rule at it: their extra source becomes
/// `rule:<id>`. A package with a GitHub repository keeps it unless the
/// rule says `prefer = true`.
pub fn apply(packages: &mut [crate::index::PackageRef]) -> usize {
    let mut count = 0;
    for package in packages.iter_mut() {
        if let Some(rule) = for_package(&package.package_id)
            && (package.github_repo.is_empty() || rule.prefer)
        {
            package.github_repo.clear();
            package.extra_source = format!("rule:{}", rule.id);
            count += 1;
        }
    }
    count
}

// ---------------------------------------------------------------- HTTP

fn get_text(url: &str, accept: Option<&str>) -> Result<String, String> {
    let mut request = crate::http::get(url)
        .set("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(30));
    if let Some(accept) = accept {
        request = request.set("Accept", accept);
    }
    request
        .call()
        .map_err(|error| format!("{url}: {error}"))?
        .into_text_lossy()
        .map_err(|error| format!("{url}: {error}"))
}

fn post_json(url: &str, body: &str) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|error| format!("rule body is not JSON: {error}"))?;
    crate::http::post(url)
        .set("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(30))
        .send_json(value)
        .map_err(|error| format!("{url}: {error}"))?
        .into_string()
        .map_err(|error| format!("{url}: {error}"))
}

/// Where `url` redirects to, without following it.
fn location(url: &str) -> Result<Option<String>, String> {
    let response = crate::http::get(url)
        .set("User-Agent", USER_AGENT)
        .no_redirects()
        .timeout(Duration::from_secs(30))
        .call()
        .map_err(|error| format!("{url}: {error}"))?;
    Ok(response
        .header("location")
        .map(|target| join_url(url, target)))
}

/// `target` made absolute against `base`.
pub fn join_url(base: &str, target: &str) -> String {
    if target.contains("://") {
        return target.to_string();
    }
    let (scheme, rest) = base.split_once("://").unwrap_or(("https", base));
    let host = rest.split('/').next().unwrap_or("");
    if let Some(stripped) = target.strip_prefix("//") {
        return format!("{scheme}://{stripped}");
    }
    if target.starts_with('/') {
        return format!("{scheme}://{host}{target}");
    }
    let without_query = base.split(['?', '#']).next().unwrap_or(base);
    match without_query.rfind('/') {
        Some(slash) if slash > scheme.len() + 2 => format!("{}/{target}", &without_query[..slash]),
        _ => format!("{scheme}://{host}/{target}"),
    }
}

// ---------------------------------------------------------------- values

/// A value at a dotted path (`a.b.0.c`) in JSON.
pub fn json_path<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    path.split('.')
        .filter(|part| !part.is_empty())
        .try_fold(value, |current, part| match current {
            serde_json::Value::Array(items) => part
                .parse::<usize>()
                .ok()
                .and_then(|index| items.get(index)),
            _ => current.get(part),
        })
}

fn scalar(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => Some(text.trim().to_string()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
    .filter(|text| !text.is_empty())
}

fn yaml_to_json(value: &serde_yaml::Value) -> serde_json::Value {
    use serde_yaml::Value;
    match value {
        Value::String(text) => serde_json::Value::String(text.clone()),
        Value::Number(number) => serde_json::Value::String(number.to_string()),
        Value::Bool(flag) => serde_json::Value::Bool(*flag),
        Value::Sequence(items) => {
            serde_json::Value::Array(items.iter().map(yaml_to_json).collect())
        }
        Value::Mapping(map) => serde_json::Value::Object(
            map.iter()
                .filter_map(|(key, value)| {
                    let key = match key {
                        Value::String(text) => text.clone(),
                        Value::Number(number) => number.to_string(),
                        Value::Bool(flag) => flag.to_string(),
                        _ => return None,
                    };
                    Some((key, yaml_to_json(value)))
                })
                .collect(),
        ),
        Value::Tagged(tagged) => yaml_to_json(&tagged.value),
        Value::Null => serde_json::Value::Null,
    }
}

/// Quote bare two-part decimal scalars like `version: 1.10` so YAML float
/// parsing does not strip trailing zeros (`1.10` -> `1.1`).
fn quote_bare_decimals(text: &str) -> String {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r#"(?m)^(\s*(?:-\s+|[A-Za-z0-9_."-]+:\s*))(\d+\.\d*0)(\s*(?:#.*)?)$"#)
            .expect("decimal yaml regex")
    });
    re.replace_all(text, "${1}\"${2}\"${3}").into_owned()
}

fn parse_yaml(text: &str) -> Result<serde_json::Value, String> {
    use serde::Deserialize;
    let has_content = text
        .lines()
        .any(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'));
    if !has_content {
        return Err("empty YAML".to_string());
    }
    let prepared = quote_bare_decimals(text);
    let de = serde_yaml::Deserializer::from_str(&prepared);
    let doc = serde_yaml::Value::deserialize(de).map_err(|error| error.to_string())?;
    Ok(yaml_to_json(&doc))
}

/// A JavaScript-style regex (named groups `(?<name>...)` included) for
/// Rust. Flags are given separately by the importer as `(?i)` prefixes.
pub fn compile(pattern: &str) -> Result<Regex, String> {
    Regex::new(pattern).map_err(|error| format!("bad regex {pattern}: {error}"))
}

/// Version and named captures of the first match.
fn first_match(text: &str, regex: &Regex) -> Option<(String, BTreeMap<String, String>)> {
    let captures = regex.captures(text)?;
    let mut named = BTreeMap::new();
    for name in regex.capture_names().flatten() {
        if let Some(value) = captures.name(name) {
            named.insert(name.to_string(), value.as_str().to_string());
        }
    }
    let version = named.get("version").cloned().or_else(|| {
        captures
            .iter()
            .skip(1)
            .flatten()
            .next()
            .map(|m| m.as_str().to_string())
    })?;
    Some((version.trim().to_string(), named))
}

/// Fill `{version}`, `{captures.x}` and `{name|from|to}` placeholders.
/// Unknown placeholders make the template unusable (`None`).
pub fn fill(template: &str, version: &str, captures: &BTreeMap<String, String>) -> Option<String> {
    static PLACEHOLDER: OnceLock<Regex> = OnceLock::new();
    let placeholder = PLACEHOLDER.get_or_init(|| {
        Regex::new(r"\{([A-Za-z_][\w.]*)(?:\|([^|{}]*)\|([^{}]*))?\}").expect("placeholder regex")
    });
    let mut failed = false;
    let filled = placeholder.replace_all(template, |found: &regex::Captures| {
        let name = &found[1];
        let value = match name {
            "version" => Some(version.to_string()),
            "packageVersion" => Some(
                captures
                    .get("packageVersion")
                    .cloned()
                    .unwrap_or_else(|| version.to_string()),
            ),
            other if other.starts_with("data.") => captures.get(other).cloned(),
            other => other
                .strip_prefix("captures.")
                .and_then(|key| captures.get(key).cloned()),
        };
        match value {
            Some(value) => match (found.get(2), found.get(3)) {
                (Some(from), Some(to)) => value.replace(from.as_str(), to.as_str()),
                _ => value,
            },
            None => {
                failed = true;
                String::new()
            }
        }
    });
    (!failed).then(|| filled.to_string())
}

// ---------------------------------------------------------------- kinds

fn urls(rule: &Rule) -> Result<Vec<String>, String> {
    let list = rule.url.list();
    if list.is_empty() {
        return Err(format!("rule {}: no url", rule.id));
    }
    Ok(list)
}

fn regex_of(rule: &Rule) -> Result<Regex, String> {
    compile(
        rule.regex
            .as_deref()
            .ok_or_else(|| format!("rule {}: no regex", rule.id))?,
    )
}

fn first_url(rule: &Rule) -> Result<String, String> {
    urls(rule)?
        .into_iter()
        .next()
        .ok_or_else(|| "no url".into())
}

/// Ask the source. Returns the version, the URLs it lists (if any) and the
/// named captures for templates.
/// Scalar leaves of a document as `prefix.a.b` keys (at most 2,000).
fn flatten(prefix: &str, value: &serde_json::Value, out: &mut BTreeMap<String, String>) {
    if out.len() >= 2000 {
        return;
    }
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                flatten(&format!("{prefix}.{key}"), child, out);
            }
        }
        serde_json::Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                flatten(&format!("{prefix}.{index}"), child, out);
            }
        }
        other => {
            if let Some(text) = scalar(other) {
                out.insert(prefix.to_string(), text);
            }
        }
    }
}

/// Found version, the URLs the source lists, and named regex captures.
type Discovered = (String, Vec<String>, BTreeMap<String, String>);

fn discover(rule: &Rule) -> Result<Discovered, String> {
    let none = BTreeMap::new;
    match rule.kind.as_str() {
        "json" | "yaml" => {
            let url = first_url(rule)?;
            let text = match (rule.method.as_deref(), &rule.body) {
                (Some("post"), Some(body)) => post_json(&url, body)?,
                _ => get_text(&url, rule.accept.as_deref())?,
            };
            let data = if rule.kind == "json" {
                serde_json::from_str(&text).map_err(|error| format!("{url}: not JSON: {error}"))?
            } else {
                parse_yaml(&text)?
            };
            let path = rule.path.as_deref().unwrap_or("version");
            let version = json_path(&data, path)
                .and_then(scalar)
                .ok_or_else(|| format!("{url}: nothing at {path}"))?;
            // Every value of the document, for `{data.a.b}` placeholders.
            let mut values = BTreeMap::new();
            flatten("data", &data, &mut values);
            Ok((version, Vec::new(), values))
        }
        "page" => {
            let url = first_url(rule)?;
            let page = get_text(&url, rule.accept.as_deref())?;
            let (version, captures) = first_match(&page, &regex_of(rule)?)
                .ok_or_else(|| format!("{url}: regex found nothing"))?;
            Ok((version, Vec::new(), captures))
        }
        "sort" => {
            let url = first_url(rule)?;
            let page = get_text(&url, rule.accept.as_deref())?;
            let regex = regex_of(rule)?;
            let best = regex
                .captures_iter(&page)
                .filter_map(|found| found.get(1).map(|m| m.as_str().trim().to_string()))
                .max_by(|a, b| crate::version::compare_versions(a, b))
                .ok_or_else(|| format!("{url}: regex found nothing"))?;
            Ok((best, Vec::new(), none()))
        }
        "redirect" => {
            let regex = regex_of(rule)?;
            let hops = rule.max_redirects.unwrap_or(1).max(1);
            let mut versions = Vec::new();
            let mut found_urls = Vec::new();
            let mut captures = BTreeMap::new();
            for start in urls(rule)? {
                let mut current = start.clone();
                let mut hit = None;
                for _ in 0..hops {
                    let Some(next) = location(&current)? else {
                        break;
                    };
                    if let Some(found) = first_match(&next, &regex) {
                        hit = Some((found, next));
                        break;
                    }
                    current = next;
                }
                let ((version, named), target) = hit.ok_or_else(|| {
                    format!("{start}: no redirect with a version within {hops} hop(s)")
                })?;
                versions.push(version);
                found_urls.push(target);
                if captures.is_empty() {
                    captures = named;
                }
            }
            if versions.windows(2).any(|pair| pair[0] != pair[1]) {
                return Err(format!(
                    "redirects disagree on the version: {}",
                    versions.join(", ")
                ));
            }
            Ok((versions.remove(0), found_urls, captures))
        }
        "electron" => {
            let start = first_url(rule)?;
            let feed = location(&start)?.unwrap_or(start);
            let data = parse_yaml(&get_text(&feed, None)?)?;
            let version = data
                .get("version")
                .and_then(scalar)
                .ok_or_else(|| format!("{feed}: no version"))?;
            let mut paths: Vec<String> = data
                .get("files")
                .and_then(|files| files.as_array())
                .into_iter()
                .flatten()
                .filter_map(|file| file.get("url").and_then(scalar))
                .collect();
            if paths.is_empty() {
                paths.extend(data.get("path").and_then(scalar));
            }
            let mut list: Vec<String> = paths.iter().map(|path| join_url(&feed, path)).collect();
            list.dedup();
            Ok((version, list, none()))
        }
        "tauri" => {
            let url = first_url(rule)?;
            let data: serde_json::Value = serde_json::from_str(&get_text(&url, None)?)
                .map_err(|error| format!("{url}: {error}"))?;
            let version = data
                .get("version")
                .and_then(scalar)
                .ok_or_else(|| format!("{url}: no version"))?;
            let mut list = Vec::new();
            if let Some(platforms) = data.get("platforms").and_then(|p| p.as_object()) {
                for (name, entry) in platforms {
                    let wanted = if rule.platforms.is_empty() {
                        name.to_ascii_lowercase().starts_with("windows-")
                    } else {
                        rule.platforms.contains(name)
                    };
                    if let (true, Some(link)) = (wanted, entry.get("url").and_then(scalar))
                        && !list.contains(&link)
                    {
                        list.push(link);
                    }
                }
            } else if let Some(link) = data.get("url").and_then(scalar) {
                list.push(link);
            }
            if list.is_empty() && rule.installers.is_empty() {
                return Err(format!("{url}: no Windows URLs"));
            }
            Ok((version.trim_start_matches('v').to_string(), list, none()))
        }
        "appinstaller" => {
            let mut version = None;
            let mut list = Vec::new();
            let main = Regex::new(r#"(?s)<(?:\w+:)?Main(?:Package|Bundle)\b([^>]*)>"#)
                .expect("appinstaller regex");
            let version_attribute =
                Regex::new(r#"\bVersion="([^"]+)""#).expect("version attribute");
            let uri_attribute = Regex::new(r#"\bUri="([^"]+)""#).expect("uri attribute");
            for url in urls(rule)? {
                let xml = get_text(&url, None)?;
                let attributes = main
                    .captures(&xml)
                    .ok_or_else(|| format!("{url}: no MainPackage"))?[1]
                    .to_string();
                let attribute = |re: &Regex| re.captures(&attributes).map(|c| c[1].to_string());
                let found =
                    attribute(&version_attribute).ok_or_else(|| format!("{url}: no Version"))?;
                if version.as_ref().is_some_and(|known| known != &found) {
                    return Err("App Installer feeds disagree on the version".into());
                }
                version = Some(found);
                list.extend(attribute(&uri_attribute));
            }
            Ok((version.ok_or("no feed")?, list, none()))
        }
        "todesktop" => {
            let app = rule
                .app_id
                .as_deref()
                .ok_or("todesktop rule needs app_id")?;
            let url = format!("https://download.todesktop.com/{app}/td-latest.json");
            let data: serde_json::Value = serde_json::from_str(&get_text(&url, None)?)
                .map_err(|error| format!("{url}: {error}"))?;
            let version = data
                .get("version")
                .and_then(scalar)
                .ok_or_else(|| format!("{url}: no version"))?;
            fn collect(value: &serde_json::Value, out: &mut Vec<String>) {
                match value {
                    serde_json::Value::Object(map) => {
                        if let Some(link) = map
                            .get("url")
                            .and_then(|v| v.as_str())
                            .filter(|l| l.contains("://"))
                        {
                            out.push(link.to_string());
                        } else {
                            map.values().for_each(|v| collect(v, out));
                        }
                    }
                    serde_json::Value::Array(items) => items.iter().for_each(|v| collect(v, out)),
                    _ => {}
                }
            }
            let mut list = Vec::new();
            if let Some(artifacts) = data.get("artifacts") {
                collect(artifacts, &mut list);
            }
            list.dedup();
            Ok((version, list, none()))
        }
        "msdownload" => {
            let id = rule.ms_id.ok_or("msdownload rule needs ms_id")?;
            let url = format!("https://www.microsoft.com/download/details.aspx?id={id}");
            let page = get_text(&url, None)?;
            static DETAILS: OnceLock<Regex> = OnceLock::new();
            let details = DETAILS.get_or_init(|| {
                Regex::new(r"(?is)<script>window\.__DLCDetails__=(\{.+?\})</script>")
                    .expect("dlc regex")
            });
            let json = details
                .captures(&page)
                .ok_or_else(|| format!("{url}: no download details"))?[1]
                .to_string();
            let data: serde_json::Value =
                serde_json::from_str(&json).map_err(|error| format!("{url}: {error}"))?;
            let filter = rule.regex.as_deref().map(compile).transpose()?;
            let files: Vec<&serde_json::Value> = json_path(&data, "dlcDetailsView.downloadFile")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter(|file| {
                    let name = file.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    filter.as_ref().is_none_or(|re| re.is_match(name))
                })
                .collect();
            let mut versions: Vec<String> = files
                .iter()
                .filter_map(|f| f.get("version").and_then(scalar))
                .collect();
            versions.dedup();
            if versions.len() != 1 {
                return Err(format!(
                    "{url}: {} different versions in the matching files",
                    versions.len()
                ));
            }
            let list = files
                .iter()
                .filter_map(|f| f.get("url").and_then(scalar))
                .collect();
            Ok((versions.remove(0), list, none()))
        }
        other => Err(format!("rule {}: unknown kind {other}", rule.id)),
    }
}

/// The version and installer URLs for a rule: templates when it has them,
/// else the URLs the source listed.
pub fn found(rule: &Rule) -> Result<Found, String> {
    let (version, listed, mut captures) = discover(rule)?;
    let mut version = version.trim().trim_start_matches(['v', 'V']).to_string();
    if let Some(remove) = rule
        .version_remove
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        version = version.replace(remove, "");
    }
    if !version.starts_with(|c: char| c.is_ascii_digit()) {
        return Err(format!("rule {}: '{version}' is not a version", rule.id));
    }
    let package_version = match &rule.version {
        Some(template) => fill(template, &version, &captures).ok_or_else(|| {
            format!(
                "rule {}: version template has an unknown placeholder",
                rule.id
            )
        })?,
        None => version.clone(),
    };
    captures.insert("packageVersion".to_string(), package_version.clone());
    let urls = if rule.installers.is_empty() {
        listed
    } else {
        rule.installers
            .iter()
            .map(|template| {
                fill(template, &version, &captures).ok_or_else(|| {
                    format!(
                        "rule {}: template has an unknown placeholder: {template}",
                        rule.id
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    Ok(Found {
        version: package_version,
        urls,
    })
}

/// Named groups of `regex` with sample values, to check templates.
pub fn sample_captures(regex: Option<&str>) -> BTreeMap<String, String> {
    regex
        .and_then(|pattern| Regex::new(pattern).ok())
        .map(|re| {
            re.capture_names()
                .flatten()
                .map(|name| (name.to_string(), "1".to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a template only uses placeholders this rule can fill:
/// `{data.*}` needs a JSON or YAML source.
pub fn template_ok(template: &str, rule: &Rule) -> bool {
    let mut sample = sample_captures(rule.regex.as_deref());
    let data_source = matches!(rule.kind.as_str(), "json" | "yaml");
    if data_source {
        let re = Regex::new(r"\{(data\.[\w.]+)").expect("data placeholder");
        for found in re.captures_iter(template) {
            sample.insert(found[1].to_string(), "1".to_string());
        }
    }
    fill(template, "1.0", &sample).is_some()
}

/// Version for the sweep (`rule:<id>` extra source).
pub fn latest(id: &str) -> Option<String> {
    let rule = for_package(id)?;
    match found(rule) {
        Ok(found) => Some(found.version),
        Err(error) => {
            if std::env::var_os("PKGSCOUT_DEBUG").is_some() {
                eprintln!("  rule {id}: {error}");
            }
            None
        }
    }
}

/// Release files for the plan: the rule is asked again, and its version
/// must still be the one the sweep saw.
pub fn release(id: &str, version: &str) -> anyhow::Result<crate::planner::Release> {
    let rule = for_package(id).ok_or_else(|| anyhow::anyhow!("no rule for {id}"))?;
    let found = found(rule).map_err(|error| anyhow::anyhow!(error))?;
    let wanted = version.trim_start_matches(['v', 'V']);
    if found.version != wanted {
        anyhow::bail!(
            "the source now reports {} instead of {wanted}",
            found.version
        );
    }
    if found.urls.is_empty() {
        anyhow::bail!("the source lists no installer URLs and the rule has no templates");
    }
    Ok(crate::planner::Release {
        assets: found.urls,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_placeholders() {
        let mut captures = BTreeMap::new();
        captures.insert("build".to_string(), "2396".to_string());
        assert_eq!(
            fill(
                "https://x.com/v{version}/app-{version}.{captures.build}.exe",
                "2.11.1",
                &captures
            )
            .as_deref(),
            Some("https://x.com/v2.11.1/app-2.11.1.2396.exe")
        );
        assert_eq!(
            fill("https://x.com/{version|.|_}.exe", "1.2.3", &captures).as_deref(),
            Some("https://x.com/1_2_3.exe")
        );
        assert_eq!(fill("https://x.com/{arch}.exe", "1", &captures), None);
        captures.insert("data.FIREFOX_ESR".to_string(), "128.6.0esr".to_string());
        assert_eq!(
            fill(
                "https://m.net/releases/{data.FIREFOX_ESR}/Setup%20{data.FIREFOX_ESR}.msix",
                "128.6.0",
                &captures
            )
            .as_deref(),
            Some("https://m.net/releases/128.6.0esr/Setup%20128.6.0esr.msix")
        );
    }

    #[test]
    fn reads_paths_and_matches() {
        let data: serde_json::Value =
            serde_json::json!({"a": {"list": [{"v": "1.2"}, {"v": "1.3"}]}, "n": 5});
        assert_eq!(
            json_path(&data, "a.list.1.v").and_then(scalar).as_deref(),
            Some("1.3")
        );
        assert_eq!(json_path(&data, "n").and_then(scalar).as_deref(), Some("5"));
        let yaml = parse_yaml("version: 1.10\nfiles:\n  - url: App-1.10.exe\n").unwrap();
        assert_eq!(
            yaml.get("version").and_then(scalar).as_deref(),
            Some("1.10")
        );
        let regex =
            compile(r"(?i)AirDroid_Desktop_Client_(?<version>\d+(?:\.\d+)+)_(?<build>\d+)\.exe")
                .unwrap();
        let (version, named) =
            first_match("x/airdroid_desktop_client_3.7.2.1_42.exe", &regex).unwrap();
        assert_eq!(version, "3.7.2.1");
        assert_eq!(named.get("build").map(String::as_str), Some("42"));
    }

    #[test]
    fn joins_relative_urls() {
        assert_eq!(
            join_url("https://a.com/x/latest.yml", "App-1.exe"),
            "https://a.com/x/App-1.exe"
        );
        assert_eq!(
            join_url("https://a.com/x/latest.yml", "/d/App.exe"),
            "https://a.com/d/App.exe"
        );
        assert_eq!(
            join_url("https://a.com/x/y", "https://b.com/z"),
            "https://b.com/z"
        );
    }

    #[test]
    fn loads_rule_files_later_wins() {
        let dir = std::env::temp_dir().join(format!("pkgscout-rules-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("imported-a.toml"),
            "[[rule]]\nid = \"Foo.Bar\"\nkind = \"json\"\nurl = \"https://x/v.json\"\npath = \"version\"\nfrom = \"import\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("manual.toml"),
            "[[rule]]\nid = \"foo.bar\"\nkind = \"page\"\nurl = [\"https://x/\"]\nregex = 'v(\\d+)'\n",
        )
        .unwrap();
        let rules = load_dir(&dir).unwrap();
        assert_eq!(rules["foo.bar"].kind, "page");
        assert_eq!(rules["foo.bar"].url.list(), vec!["https://x/".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Files Pi reads from a role's config dir: installed packages, the OpenAI-compatible provider and its key.
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Stdio};

/// Name Pi knows the OpenAI-compatible provider by (`RoleConfig.provider`).
pub const CUSTOM: &str = "custom";

/// Gives the realtime role (never the worker) a soul and moods; it reads SOUL.md and IDENTIFY.md from the role dir.
pub const PERSONA_PACKAGE: &str = "npm:@smoose/pi-persona";

/// The role's configured packages plus the persona package, once.
pub fn with_persona(packages: &[String]) -> Vec<String> {
    packages.iter().cloned().chain(std::iter::once(PERSONA_PACKAGE.to_string())).collect::<std::collections::BTreeSet<_>>().into_iter().collect()
}

/// Pi package sources Wallis accepts: registry, git and https only. The text reaches a command line, so no flags or whitespace.
pub fn valid_package(source: &str) -> Result<(), String> {
    let ok = source.len() <= 200 && ["npm:", "git:", "https://"].iter().any(|prefix| source.starts_with(prefix)) && !source.chars().any(|c| c.is_whitespace() || c.is_control());
    if ok { Ok(()) } else { Err(format!("Pi package '{source}' must start with npm:, git: or https:// and contain no spaces.")) }
}

fn read_object(path: &Path) -> Result<Value, String> {
    match std::fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text).map_err(|error| format!("{} is invalid: {error}", path.display())),
        _ => Ok(json!({})),
    }
}

fn write(path: &Path, value: &Value) -> Result<(), String> {
    std::fs::write(path, value.to_string()).map_err(|error| format!("Unable to write {}: {error}", path.display()))
}

/// Merges `settings` (e.g. the worker's `shellPath`) and the package list into `<dir>/settings.json`.
pub fn write_settings(dir: &Path, packages: &[String], settings: Value) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let path = dir.join("settings.json");
    let mut root = read_object(&path)?;
    let map = root.as_object_mut().ok_or("Pi settings.json is not an object.")?;
    map.insert("packages".into(), json!(packages));
    if let Some(extra) = settings.as_object() { map.extend(extra.clone()); }
    write(&path, &root)
}

/// Registers the OpenAI-compatible endpoint (`models.json`) with exactly these models, and stores its key in `auth.json`.
pub fn write_provider(dir: &Path, base_url: &str, api_key: &str, models: &[String]) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let list: Vec<Value> = models.iter().map(|id| json!({ "id": id, "reasoning": true })).collect();
    let models_path = dir.join("models.json");
    let mut models = read_object(&models_path)?;
    models.as_object_mut().ok_or("Pi models.json is not an object.")?.entry("providers").or_insert_with(|| json!({})).as_object_mut().ok_or("Pi models.json providers is not an object.")?
        .insert(CUSTOM.into(), json!({ "baseUrl": base_url, "api": "openai-completions", "models": list }));
    write(&models_path, &models)?;
    let path = dir.join("auth.json");
    let mut root = read_object(&path)?;
    let map = root.as_object_mut().ok_or("Pi auth.json is not an object.")?;
    if api_key.is_empty() { map.remove(CUSTOM); } else { map.insert(CUSTOM.into(), json!({ "type": "api_key", "key": api_key })); }
    write(&path, &root)
}

/// Pi's built-in ChatGPT provider and where the signed-in account's live catalog is kept (synced from Windows; see `wsl::SYNC_FILES`).
pub const CODEX: &str = "openai-codex";
pub const CODEX_CATALOG: &str = "codex-models.json";

/// Ids Pi itself ships for `provider`, read offline from a pristine config dir so neither our overlay nor a cached pi.dev overlay counts.
pub fn builtin_model_ids(pi_program: &str, provider: &str) -> Result<std::collections::BTreeSet<String>, String> {
    let scratch = std::env::temp_dir().join(format!("wallis-pi-builtin-{}", std::process::id()));
    std::fs::create_dir(&scratch).map_err(|error| error.to_string())?;
    // Pi lists only providers with credentials. A placeholder OAuth entry makes the built-in list appear; `--offline` never sends it anywhere.
    std::fs::write(scratch.join("auth.json"), json!({ provider: { "type": "oauth", "access": "x", "refresh": "x", "expires": 99_999_999_999_999u64, "accountId": "x" } }).to_string()).map_err(|error| error.to_string())?;
    let output = Command::new(pi_program).args(["--offline", "--list-models"]).env("PI_CODING_AGENT_DIR", &scratch).stdin(Stdio::null()).output();
    std::fs::remove_dir_all(&scratch).ok();
    let output = output.map_err(|error| format!("Unable to run Pi: {error}"))?;
    if !output.status.success() { return Err(format!("Pi could not list models: {}", String::from_utf8_lossy(&output.stderr).trim())); }
    // Pi prints a table (`provider  model  ...`) on stdout, or on stderr in some builds.
    let text = String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
    let ids: std::collections::BTreeSet<String> = text.lines().filter_map(|line| { let mut cols = line.split_whitespace(); (cols.next()? == provider).then(|| cols.next().map(String::from)).flatten() }).collect();
    if ids.is_empty() { Err(format!("Pi listed no {provider} models; refusing to guess which ones it already knows.")) } else { Ok(ids) }
}

/// Models Pi 1.2.0 can be told about safely: a plain id that cannot carry anything but a model name into `models.json`.
fn plausible_model(model: &crate::catalog::CodexModel) -> bool {
    (1..=100).contains(&model.id.len()) && model.id.chars().all(|c| c.is_ascii_alphanumeric() || "-._:".contains(c)) && !model.efforts.is_empty()
}

/// Makes ChatGPT models the backend lists but Pi does not ship usable, without a Wallis or Pi update.
/// Adds one `openai-codex` entry per catalog id missing from `builtin` and removes entries a past call added that Pi now ships (a
/// same-id entry would *replace* Pi's richer built-in definition). Built-ins, other providers, custom endpoints and every other key stay untouched.
pub fn overlay_codex_models(root: &mut Value, catalog: &[crate::catalog::CodexModel], builtin: &std::collections::BTreeSet<String>) -> Result<(), String> {
    let providers = root.as_object_mut().ok_or("Pi models.json is not an object.")?.entry("providers").or_insert_with(|| json!({})).as_object_mut().ok_or("Pi models.json providers is not an object.")?;
    let wanted: Vec<Value> = catalog.iter().filter(|model| plausible_model(model) && !builtin.contains(&model.id)).map(|model| {
        let mut entry = json!({ "id": model.id, "name": model.label, "api": "openai-codex-responses", "baseUrl": "https://chatgpt.com/backend-api", "reasoning": true, "input": if model.vision { json!(["text", "image"]) } else { json!(["text"]) }, "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 } });
        if model.context_window > 0 { entry["contextWindow"] = json!(model.context_window); entry["maxTokens"] = json!(128_000.min(model.context_window)); }
        entry
    }).collect();
    let provider = providers.entry(CODEX).or_insert_with(|| json!({}));
    let provider = provider.as_object_mut().ok_or("Pi models.json openai-codex entry is not an object.")?;
    if wanted.is_empty() {
        provider.remove("models");
        if provider.is_empty() { providers.remove(CODEX); }
    } else {
        provider.insert("models".into(), Value::Array(wanted));
    }
    Ok(())
}

/// Installs each package into the role's own Pi dir (Pi runs `--offline`, so this is the only time it touches the network).
pub fn install_packages(pi_program: &str, dir: &Path, packages: &[String]) -> Result<(), String> {
    packages.iter().try_for_each(|source| {
        valid_package(source)?;
        let output = Command::new(pi_program).args(["install", source]).env("PI_CODING_AGENT_DIR", dir).stdin(Stdio::null()).output().map_err(|error| format!("Unable to run Pi: {error}"))?;
        if output.status.success() { Ok(()) } else { Err(format!("Installing {source} failed: {}", String::from_utf8_lossy(&output.stderr).trim())) }
    })
}

/// `GET {base}/models` as OpenAI-compatible servers answer it: model ids plus, per model and only when the server exposes them, reasoning levels.
#[derive(Debug, Default, PartialEq, serde::Serialize)]
pub struct ProviderModels { pub models: Vec<String>, pub efforts: std::collections::BTreeMap<String, Vec<String>> }

pub fn parse_models(body: &str) -> Result<ProviderModels, String> {
    let root: Value = serde_json::from_str(body).map_err(|_| "The provider did not return JSON from /models.".to_string())?;
    let items = root.get("data").and_then(Value::as_array).ok_or("The provider's /models answer has no model list.")?;
    let strings = |value: Option<&Value>| value.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from).collect::<Vec<_>>();
    let mut out = ProviderModels::default();
    for item in items {
        let Some(id) = item.get("id").and_then(Value::as_str) else { continue };
        out.models.push(id.into());
        let levels = strings(item.get("reasoning_efforts").or_else(|| item.get("supported_reasoning_efforts")));
        if !levels.is_empty() { out.efforts.insert(id.into(), levels); }
    }
    out.models.sort();
    Ok(out)
}

pub fn fetch_models(base_url: &str, api_key: &str) -> Result<ProviderModels, String> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut request = ureq::get(&url).config().timeout_global(Some(std::time::Duration::from_secs(15))).build();
    if !api_key.is_empty() { request = request.header("Authorization", &format!("Bearer {api_key}")); }
    let body = request.call().map_err(|error| format!("Unable to list models from {url}: {error}"))?.body_mut().read_to_string().map_err(|error| error.to_string())?;
    parse_models(&body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_registry_git_and_https_package_sources_pass() {
        for ok in ["npm:@scope/pkg@1.2.3", "git:github.com/user/repo@v1", "https://github.com/user/repo"] { assert!(valid_package(ok).is_ok(), "{ok}"); }
        for bad in ["--flag", "/etc/passwd", "npm:pkg; rm -rf /", "npm: pkg", ""] { assert!(valid_package(bad).is_err(), "{bad}"); }
    }

    #[test]
    fn reads_models_and_reasoning_levels_only_when_the_provider_exposes_them() {
        let plain = parse_models(r#"{"data":[{"id":"b"},{"id":"a"}]}"#).unwrap();
        assert_eq!((plain.models, plain.efforts.is_empty()), (vec!["a".to_string(), "b".into()], true));
        let rich = parse_models(r#"{"data":[{"id":"m","reasoning_efforts":["low","high"]},{"id":"n","reasoning_efforts":["high"]}]}"#).unwrap();
        assert_eq!((rich.efforts["m"].clone(), rich.efforts["n"].clone()), (vec!["low".to_string(), "high".into()], vec!["high".to_string()]));
        assert!(parse_models("<html>").is_err() && parse_models("{}").is_err());
    }

    #[test]
    fn provider_files_merge_with_existing_credentials_and_settings() {
        let dir = std::env::temp_dir().join(format!("wallis-piconfig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), r#"{"openai-codex":{"type":"oauth"}}"#).unwrap();
        write_provider(&dir, "http://localhost:1/v1", "sk-1", &["m".into()]).unwrap();
        let auth: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("auth.json")).unwrap()).unwrap();
        assert_eq!((auth["custom"]["key"].as_str(), auth["openai-codex"]["type"].as_str()), (Some("sk-1"), Some("oauth")));
        write_provider(&dir, "http://localhost:1/v1", "", &["m".into()]).unwrap();
        assert!(std::fs::read_to_string(dir.join("auth.json")).unwrap().contains("openai-codex") && !std::fs::read_to_string(dir.join("auth.json")).unwrap().contains("sk-1"));
        write_settings(&dir, &["npm:x".into()], json!({ "shellPath": "sh" })).unwrap();
        write_settings(&dir, &[], json!({})).unwrap();
        let settings: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!((settings["shellPath"].as_str(), settings["packages"].as_array().map(Vec::len)), (Some("sh"), Some(0)));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn codex_overlay_adds_only_models_pi_lacks_and_keeps_everything_else() {
        let model = |id: &str| crate::catalog::CodexModel { id: id.into(), label: id.into(), description: String::new(), efforts: vec!["low".into()], default_effort: "low".into(), supports_fast: false, context_window: 272_000, vision: true };
        let dir = std::env::temp_dir().join(format!("wallis-overlay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("models.json"), r#"{"providers":{"custom":{"baseUrl":"http://x/v1","models":[{"id":"m"}]},"openai-codex":{"models":[{"id":"gpt-old"}],"headers":{"a":"b"}}}}"#).unwrap();
        let known: std::collections::BTreeSet<String> = ["gpt-old".to_string()].into();
        let overlay = |models: &[crate::catalog::CodexModel], builtin: &std::collections::BTreeSet<String>| {
            let path = dir.join("models.json");
            let mut root = read_object(&path).unwrap();
            overlay_codex_models(&mut root, models, builtin).unwrap();
            write(&path, &root).unwrap();
        };
        overlay(&[model("gpt-old"), model("gpt-new"), model("bad id; rm"), crate::catalog::CodexModel { efforts: vec![], ..model("no-levels") }], &known);
        let read = || serde_json::from_str::<Value>(&std::fs::read_to_string(dir.join("models.json")).unwrap()).unwrap();
        let root = read();
        let ids: Vec<&str> = root["providers"]["openai-codex"]["models"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["gpt-new"], "known, malformed and level-less models are never written");
        let entry = &root["providers"]["openai-codex"]["models"][0];
        assert_eq!((entry["api"].as_str(), entry["contextWindow"].as_u64(), entry["input"][1].as_str()), (Some("openai-codex-responses"), Some(272_000), Some("image")));
        assert_eq!((root["providers"]["custom"]["models"][0]["id"].as_str(), root["providers"]["openai-codex"]["headers"]["a"].as_str()), (Some("m"), Some("b")), "custom provider and other keys survive");
        // Pi learns the model in a later release: our entry must go, or it would replace Pi's own definition.
        overlay(&[model("gpt-new")], &["gpt-new".to_string()].into());
        assert!(read()["providers"]["openai-codex"].get("models").is_none() && read()["providers"]["custom"].is_object());
        overlay(&[model("gpt-new")], &Default::default());
        let codex_block = read()["providers"]["openai-codex"].clone();
        write_provider(&dir, "http://localhost:1/v1", "", &["z".into()]).unwrap();
        assert_eq!(read()["providers"]["openai-codex"], codex_block, "writing the custom endpoint leaves the ChatGPT block alone");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Real Pi (any build on PATH): an overlay entry for an unknown id shows up, and built-in ids are detected.
    #[test]
    fn overlay_is_accepted_by_a_real_pi() {
        let Some(pi) = ["pi"].into_iter().find(|p| Command::new(p).arg("--version").output().is_ok_and(|o| o.status.success())) else { return };
        let builtin = builtin_model_ids(pi, CODEX).unwrap();
        assert!(builtin.len() > 2, "{builtin:?}");
        let dir = std::env::temp_dir().join(format!("wallis-realpi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), r#"{"openai-codex":{"type":"oauth","access":"x","refresh":"x","expires":99999999999999,"accountId":"x"}}"#).unwrap();
        let fresh = crate::catalog::CodexModel { id: "gpt-zz-test".into(), label: "ZZ".into(), description: String::new(), efforts: vec!["low".into()], default_effort: "low".into(), supports_fast: false, context_window: 272_000, vision: true };
        let known = crate::catalog::CodexModel { id: builtin.iter().next().unwrap().clone(), ..fresh.clone() };
        let mut root = json!({});
        overlay_codex_models(&mut root, &[fresh, known], &builtin).unwrap();
        write(&dir.join("models.json"), &root).unwrap();
        let listed = Command::new(pi).args(["--offline", "--list-models"]).env("PI_CODING_AGENT_DIR", &dir).output().unwrap();
        let text = String::from_utf8_lossy(&listed.stdout).into_owned() + &String::from_utf8_lossy(&listed.stderr);
        assert!(text.lines().any(|l| l.starts_with("openai-codex") && l.contains("gpt-zz-test") && l.contains("272K")), "{text}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

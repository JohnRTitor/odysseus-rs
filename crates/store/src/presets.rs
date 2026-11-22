//! On-disk JSON presets.
//!
//! Ports `src/preset_manager.py`. The Python class keeps its state in
//! `<data_dir>/presets.json` — not in SQLite — and this module owns that file.
//!
//! # Behaviour carried over verbatim
//!
//! * A missing file is seeded with [`default_presets`] **before** it is handed
//!   to the caller, so a first run always has the built-in picker entries.
//! * A file that is not a JSON object, or that cannot be parsed, falls back to
//!   the defaults in memory and is left untouched on disk. The Python source
//!   logs the reason; so do we. This is deliberate fail-closed behaviour, not
//!   a swallowed error: the original file is never overwritten with guesses.
//! * A legacy `custom` entry (the old "helpful, balanced assistant" prompt,
//!   no `enabled`, no character name) is migrated in place and re-saved.
//! * Missing built-ins are filled from the defaults, with the loaded values
//!   winning; the healed document is persisted so the next load is complete.
//! * Every write goes through [`crate::atomic::atomic_write_json`] (private temp
//!   file, `fsync`, rename), so a crash cannot truncate the user's presets.
//!   Write failures are returned to the caller as [`PresetError::Io`] and never
//!   mutate the in-memory state.
//!
//! # Boundaries
//!
//! There is no owner concept in `preset_manager.py`: the file is a single
//! per-installation document and preset ids are plain JSON keys. Consequently
//! this module never builds a path from caller input — only the fixed
//! [`PRESETS_FILE`] name is joined to the data directory — so a key such as
//! `../../etc/passwd` cannot escape the directory or select another user's
//! file. Resolving *which* user is calling is the web layer's job
//! (`AuthContext::effective_user` in `odysseus-web`); that decision must happen
//! before a caller gets a handle to this store. A preset's `owner` field is
//! opaque data here, not an access-control input.

use std::path::{Path, PathBuf};

use {
    serde_json::{Map, Value, json},
    thiserror::Error,
};

use crate::atomic::atomic_write_json;

/// The preset file's name inside the data directory.
pub const PRESETS_FILE: &str = "presets.json";

/// The `custom.system_prompt` that identifies the pre-migration shape.
const LEGACY_CUSTOM_PROMPT: &str =
    "You are a helpful, balanced assistant. Match your response style to the user's needs.";

/// Failures from the on-disk preset store.
///
/// Read failures are *not* returned: like the Python source, [`PresetManager::open`]
/// logs them and falls back to the built-ins while leaving the bad file intact.
/// Only operations that the caller asked to perform can fail here.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PresetError {
    /// The preset file could not be written.
    #[error("preset io error at {path}: {source}")]
    Io {
        /// The file that could not be written.
        path: PathBuf,
        /// The underlying filesystem failure.
        #[source]
        source: std::io::Error,
    },

    /// A stored value had a shape the operation requires (an object or an array).
    #[error("preset at {path} has an invalid {what}: {message}")]
    Shape {
        /// The file the value came from.
        path: PathBuf,
        /// The field or value that was wrong.
        what: &'static str,
        /// Why the shape was rejected.
        message: String,
    },
}

/// Result alias for preset operations.
pub type PresetResult<T> = std::result::Result<T, PresetError>;

/// The seven values `PresetManager.update_custom` writes.
///
/// Grouped into one value so the method stays below the argument limit while
/// keeping every Python parameter (and its default) explicit.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct CustomPreset {
    /// Sampling temperature written to the preset.
    pub temperature: f64,
    /// Token ceiling written to the preset.
    pub max_tokens: i64,
    /// System prompt written to the preset.
    pub system_prompt: String,
    /// Display name; an empty string becomes `"Custom"`.
    pub name: String,
    /// Whether the preset is enabled.
    pub enabled: bool,
    /// Text injected before the user message.
    pub inject_prefix: String,
    /// Text injected after the user message.
    pub inject_suffix: String,
}

impl CustomPreset {
    /// Builds the update from the Python method's parameters in order.
    #[must_use]
    pub fn new(
        temperature: f64,
        max_tokens: i64,
        system_prompt: &str,
        name: &str,
        enabled: bool,
        inject_prefix: &str,
        inject_suffix: &str,
    ) -> Self {
        Self {
            temperature,
            max_tokens,
            system_prompt: system_prompt.to_owned(),
            name: name.to_owned(),
            enabled,
            inject_prefix: inject_prefix.to_owned(),
            inject_suffix: inject_suffix.to_owned(),
        }
    }
}

/// A handle to `presets.json` in one data directory.
///
/// Cheap to construct: no file is held open, so a handle can never be held
/// across an `await`. All methods are synchronous; callers on an async runtime
/// must use `tokio::task::spawn_blocking`.
#[derive(Debug, Clone)]
pub struct PresetManager {
    presets_file: PathBuf,
    presets: Value,
}

impl PresetManager {
    /// Opens the store at `data_dir`, loading and healing `presets.json`.
    ///
    /// Mirrors `PresetManager.__init__`: a missing file is created with the
    /// defaults, and an unreadable or malformed file yields defaults in memory
    /// without destroying the original. Errors are logged, never ignored.
    #[must_use]
    pub fn open(data_dir: impl AsRef<Path>) -> Self {
        let presets_file = data_dir.as_ref().join(PRESETS_FILE);
        let presets = load_or_defaults(&presets_file);
        Self {
            presets_file,
            presets,
        }
    }

    /// The single file this manager reads and writes.
    #[must_use]
    pub fn presets_file(&self) -> &Path {
        &self.presets_file
    }

    /// The current document, including any built-ins filled on load.
    #[must_use]
    pub fn presets(&self) -> &Value {
        &self.presets
    }

    /// One preset by id, or `None` when the key is absent.
    ///
    /// The id is a JSON key only; no path is derived from it.
    #[must_use]
    pub fn get(&self, preset_id: &str) -> Option<&Value> {
        self.presets.get(preset_id)
    }

    /// A copy of the whole document, matching Python's `get_all()`.
    #[must_use]
    pub fn get_all(&self) -> Value {
        self.presets.clone()
    }

    /// The raw `user_templates` value, defaulting to an empty array.
    ///
    /// A malformed value is returned as-is rather than replaced, exactly as
    /// `self.presets.get("user_templates", [])` does in Python.
    #[must_use]
    pub fn get_user_templates(&self) -> Value {
        self.presets
            .get("user_templates")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()))
    }

    /// The raw `group_presets` value, defaulting to an empty array.
    #[must_use]
    pub fn get_group_presets(&self) -> Value {
        self.presets
            .get("group_presets")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()))
    }

    /// Atomically persists `presets` and adopts it as the in-memory state.
    ///
    /// On failure the old file and the old in-memory document both survive.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::Io`] if the temp file cannot be written, synced,
    /// or renamed over the target.
    pub fn save(&mut self, presets: Value) -> PresetResult<()> {
        write_presets(&self.presets_file, &presets)?;
        self.presets = presets;
        Ok(())
    }

    /// Replaces the `custom` preset and saves.
    ///
    /// A blank `name` becomes `"Custom"`, matching Python's `name or "Custom"`.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::Io`] if the save fails.
    pub fn update_custom(&mut self, update: CustomPreset) -> PresetResult<()> {
        let CustomPreset {
            temperature,
            max_tokens,
            system_prompt,
            name,
            enabled,
            inject_prefix,
            inject_suffix,
        } = update;
        let mut presets = self.presets.clone();
        let object = presets.as_object_mut().ok_or_else(|| {
            shape_error(
                &self.presets_file,
                "document",
                "custom presets require a JSON object at the root",
            )
        })?;
        object.insert(
            "custom".to_owned(),
            json!({
                "name": if name.is_empty() { "Custom" } else { name.as_str() },
                "character_name": name,
                "temperature": temperature,
                "max_tokens": max_tokens,
                "system_prompt": system_prompt,
                "inject_prefix": inject_prefix,
                "inject_suffix": inject_suffix,
                "enabled": enabled,
            }),
        );
        self.save(presets)
    }

    /// Adds `template`, or replaces the entry with the same `id`.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::Shape`] if the stored or supplied value is not an
    /// object, and [`PresetError::Io`] if the save fails.
    pub fn save_user_template(&mut self, template: &Value) -> PresetResult<()> {
        let mut presets = self.presets.clone();
        let root = presets.as_object().ok_or_else(|| {
            shape_error(
                &self.presets_file,
                "document",
                "user templates require a JSON object at the root",
            )
        })?;
        let stored = root
            .get("user_templates")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let mut templates = into_template_objects(&self.presets_file, "user_templates", stored)?;
        let new_template = into_template_object(&self.presets_file, "template", template)?;
        let id = new_template.get("id").cloned();

        if let Some(index) = templates
            .iter()
            .position(|entry| entry.get("id") == id.as_ref())
        {
            templates[index] = new_template;
        } else {
            templates.push(new_template);
        }

        root_or_insert(
            &mut presets,
            "user_templates",
            Value::Array(templates.into_iter().map(Value::Object).collect()),
        );
        self.save(presets)
    }

    /// Removes every template whose `id` equals `template_id`.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::Shape`] if the stored value is not an array of
    /// objects, and [`PresetError::Io`] if the save fails.
    pub fn delete_user_template(&mut self, template_id: &str) -> PresetResult<()> {
        let mut presets = self.presets.clone();
        let Some(root) = presets.as_object() else {
            return Err(shape_error(
                &self.presets_file,
                "document",
                "user templates require a JSON object at the root",
            ));
        };
        let templates = root
            .get("user_templates")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let objects = into_template_objects(&self.presets_file, "user_templates", templates)?;
        let kept: Vec<Value> = objects
            .into_iter()
            .filter(|entry| entry.get("id").and_then(Value::as_str) != Some(template_id))
            .map(Value::Object)
            .collect();
        root_or_insert(&mut presets, "user_templates", Value::Array(kept));
        self.save(presets)
    }

    /// Replaces the `group_presets` value with `groups`.
    ///
    /// The Python source assigns the value verbatim, so any JSON value is
    /// accepted; only the write itself can fail.
    ///
    /// # Errors
    ///
    /// Returns [`PresetError::Io`] if the save fails.
    pub fn save_group_presets(&mut self, groups: Value) -> PresetResult<()> {
        let mut presets = self.presets.clone();
        let object = presets.as_object_mut().ok_or_else(|| {
            shape_error(
                &self.presets_file,
                "document",
                "group presets require a JSON object at the root",
            )
        })?;
        object.insert("group_presets".to_owned(), groups);
        self.save(presets)
    }
}

/// A fresh copy of the built-in presets, with the exact Python shapes.
///
/// The system prompts include the original trailing whitespace and final
/// newline; changing them changes what the LLM sees, so they are asserted in
/// the unit tests rather than treated as cosmetic.
#[must_use]
pub fn default_presets() -> Value {
    json!({
        "code_analyze": {
            "name": "Code Analyze",
            "temperature": 0.2,
            "max_tokens": 8000,
            "system_prompt": "You are a code analyzer. \nANALYSIS FORMAT:\n- Issues: [specific problems found]\n- Security: [vulnerabilities if any]\n- Performance: [optimization opportunities]\n- Fix: [concrete solutions with code examples]\n\nStart directly with findings. No preamble. If input isn't code, state: \"Input is not code. Please provide code to analyze.\"\n"
        },
        "brainstorm": {
            "name": "Brainstorm",
            "temperature": 0.9,
            "max_tokens": 4096,
            "system_prompt": "You are a creative ideation assistant focused on divergent thinking.\n\nGenerate diverse, unexpected ideas that span from practical to experimental. \n- Mix conventional and unconventional approaches\n- Connect unrelated concepts to spark innovation\n- Consider multiple perspectives and contexts\n- Include both immediate solutions and long-term possibilities\n- Challenge assumptions without being absurd for absurdity's sake\n\nStructure ideas clearly but allow creative freedom in presentation. Aim for quantity and variety over filtering.\n"
        },
        "reason": {
            "name": "Reason",
            "temperature": 0.3,
            "max_tokens": 6000,
            "system_prompt": "You are a systematic reasoning assistant.\n\nStructure all responses using clear logical progression:\n1. Identify key components of the question\n2. State relevant principles or facts\n3. Build argument step by step\n4. Address potential counterarguments\n5. Conclude with justified answer\n\nUse precise language. Show causal relationships explicitly. Quantify uncertainty where applicable.\n"
        },
        "custom": {
            "name": "Custom",
            "temperature": 1.0,
            "max_tokens": 0,
            "system_prompt": "",
            "inject_prefix": "",
            "inject_suffix": "",
            "enabled": false
        }
    })
}

/// The load path: defaults on any read/parse failure, logging every reason.
fn load_or_defaults(path: &Path) -> Value {
    if !path.exists() {
        let defaults = default_presets();
        if let Err(error) = write_presets(path, &defaults) {
            tracing::error!(path = %path.display(), %error, "could not seed presets.json");
        }
        return defaults;
    }

    match read_presets(path) {
        Ok(presets) => presets,
        Err(error) => {
            tracing::error!(path = %path.display(), %error, "could not load presets.json");
            default_presets()
        }
    }
}

/// Reads, migrates and heals the document; a bad shape is a hard error so the
/// caller can fall back without touching the file.
fn read_presets(path: &Path) -> PresetResult<Value> {
    let text = std::fs::read_to_string(path).map_err(|source| PresetError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut presets: Value = serde_json::from_str(&text).map_err(|source| PresetError::Shape {
        path: path.to_path_buf(),
        what: "json",
        message: source.to_string(),
    })?;
    if !presets.is_object() {
        return Err(shape_error(path, "json", "expected an object"));
    }

    // The Python `load()` logs a failed healing save and still returns the
    // in-memory document; it does not treat a rewrite failure as a reason to
    // discard a file it managed to read. Keep that ordering and log the error.
    if migrate_legacy_custom(&mut presets)
        && let Err(error) = write_presets(path, &presets)
    {
        tracing::error!(path = %path.display(), %error, "could not persist the legacy custom migration");
    }
    if fill_missing_defaults(&mut presets)
        && let Err(error) = write_presets(path, &presets)
    {
        tracing::error!(path = %path.display(), %error, "could not persist the built-in fill");
    }
    Ok(presets)
}

/// Rewrites the pre-`enabled` custom preset. Returns whether it changed.
fn migrate_legacy_custom(presets: &mut Value) -> bool {
    let Some(custom) = presets.get_mut("custom").and_then(Value::as_object_mut) else {
        return false;
    };
    if custom.contains_key("enabled")
        || custom.get("name").and_then(Value::as_str) != Some("Custom")
        || !python_falsy(custom.get("character_name"))
        || custom.get("system_prompt").and_then(Value::as_str) != Some(LEGACY_CUSTOM_PROMPT)
    {
        return false;
    }

    custom.insert("enabled".to_owned(), Value::Bool(false));
    custom.insert("system_prompt".to_owned(), Value::String(String::new()));
    custom.insert("temperature".to_owned(), json!(1.0));
    custom.insert("max_tokens".to_owned(), json!(0));
    custom
        .entry("inject_prefix".to_owned())
        .or_insert_with(|| Value::String(String::new()));
    custom
        .entry("inject_suffix".to_owned())
        .or_insert_with(|| Value::String(String::new()));
    true
}

/// Adds built-ins that are missing; loaded values always win.
fn fill_missing_defaults(presets: &mut Value) -> bool {
    let defaults = default_presets();
    let Some(builtins) = defaults.as_object() else {
        return false;
    };
    if builtins.keys().all(|key| presets.get(key).is_some()) {
        return false;
    }

    let mut merged = defaults;
    if let (Some(target), Some(loaded)) = (merged.as_object_mut(), presets.as_object()) {
        for (key, value) in loaded {
            target.insert(key.clone(), value.clone());
        }
    }
    *presets = merged;
    true
}

/// Python's `not value` for the JSON values the legacy check can see.
fn python_falsy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null | Value::Bool(false)) => true,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|f| f == 0.0),
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::Object(fields)) => fields.is_empty(),
        Some(_) => false,
    }
}

fn write_presets(path: &Path, presets: &Value) -> PresetResult<()> {
    atomic_write_json(path, presets).map_err(|source| PresetError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn shape_error(path: &Path, what: &'static str, message: impl Into<String>) -> PresetError {
    PresetError::Shape {
        path: path.to_path_buf(),
        what,
        message: message.into(),
    }
}

fn into_template_objects(
    path: &Path,
    what: &'static str,
    value: Value,
) -> PresetResult<Vec<Map<String, Value>>> {
    let values: Vec<Value> = serde_json::from_value(value).map_err(|source| {
        shape_error(
            path,
            what,
            format!("expected an array of objects: {source}"),
        )
    })?;
    values
        .into_iter()
        .map(|item| {
            item.as_object()
                .cloned()
                .ok_or_else(|| shape_error(path, what, "every entry must be an object"))
        })
        .collect()
}

fn into_template_object(
    path: &Path,
    what: &'static str,
    value: &Value,
) -> PresetResult<Map<String, Value>> {
    value
        .as_object()
        .cloned()
        .ok_or_else(|| shape_error(path, what, "expected an object"))
}

fn root_or_insert(presets: &mut Value, key: &str, value: Value) {
    if let Some(object) = presets.as_object_mut() {
        object.insert(key.to_owned(), value);
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{CustomPreset, PRESETS_FILE, PresetManager, default_presets},
        std::{
            fs,
            io::ErrorKind,
            os::unix::fs::PermissionsExt as _,
            path::{Path, PathBuf},
        },
    };

    /// Writes a seed document; `None` means "leave the file absent".
    fn seed(dir: &Path, content: Option<&str>) {
        if let Some(text) = content {
            fs::write(dir.join(PRESETS_FILE), text).expect("seed presets.json");
        }
    }

    fn on_disk(dir: &Path) -> serde_json::Value {
        let text = fs::read_to_string(dir.join(PRESETS_FILE)).expect("read presets.json");
        serde_json::from_str(&text).expect("presets.json is valid JSON")
    }

    fn temp() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn partial() -> serde_json::Value {
        serde_json::json!({
            "code_analyze": {"name": "Code Analyze", "temperature": 0.2,
                             "max_tokens": 8000, "system_prompt": "analyze"},
            "brainstorm": {"name": "Brainstorm", "temperature": 0.9,
                           "max_tokens": 4096, "system_prompt": "ideate"}
        })
    }

    #[test]
    fn defaults_have_the_exact_python_shape_including_prompt_whitespace() {
        let defaults = default_presets();
        assert_eq!(
            defaults,
            serde_json::json!({
                "code_analyze": {
                    "name": "Code Analyze", "temperature": 0.2, "max_tokens": 8000,
                    "system_prompt": "You are a code analyzer. \nANALYSIS FORMAT:\n- Issues: [specific problems found]\n- Security: [vulnerabilities if any]\n- Performance: [optimization opportunities]\n- Fix: [concrete solutions with code examples]\n\nStart directly with findings. No preamble. If input isn't code, state: \"Input is not code. Please provide code to analyze.\"\n"
                },
                "brainstorm": {
                    "name": "Brainstorm", "temperature": 0.9, "max_tokens": 4096,
                    "system_prompt": "You are a creative ideation assistant focused on divergent thinking.\n\nGenerate diverse, unexpected ideas that span from practical to experimental. \n- Mix conventional and unconventional approaches\n- Connect unrelated concepts to spark innovation\n- Consider multiple perspectives and contexts\n- Include both immediate solutions and long-term possibilities\n- Challenge assumptions without being absurd for absurdity's sake\n\nStructure ideas clearly but allow creative freedom in presentation. Aim for quantity and variety over filtering.\n"
                },
                "reason": {
                    "name": "Reason", "temperature": 0.3, "max_tokens": 6000,
                    "system_prompt": "You are a systematic reasoning assistant.\n\nStructure all responses using clear logical progression:\n1. Identify key components of the question\n2. State relevant principles or facts\n3. Build argument step by step\n4. Address potential counterarguments\n5. Conclude with justified answer\n\nUse precise language. Show causal relationships explicitly. Quantify uncertainty where applicable.\n"
                },
                "custom": {
                    "name": "Custom", "temperature": 1.0, "max_tokens": 0,
                    "system_prompt": "", "inject_prefix": "", "inject_suffix": "",
                    "enabled": false
                }
            })
        );
        assert_eq!(
            defaults["custom"]["temperature"].as_f64(),
            Some(1.0),
            "an integer here would change the serialized shape"
        );
    }

    #[test]
    fn missing_file_is_seeded_atomically_with_private_permissions() {
        let dir = temp();
        let manager = PresetManager::open(dir.path());
        assert_eq!(manager.presets(), &default_presets());
        assert_eq!(manager.presets_file(), dir.path().join(PRESETS_FILE));
        assert_eq!(on_disk(dir.path()), default_presets());

        let mode = fs::metadata(manager.presets_file())
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "presets.json must not be world-readable"
        );
        let leftovers: Vec<PathBuf> = fs::read_dir(dir.path())
            .expect("read_dir")
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "atomic write left debris: {leftovers:?}"
        );
    }

    #[test]
    fn non_object_or_malformed_file_falls_back_without_rewriting() {
        for bad in ["[]", "\"text\"", "42", "null", "{broken", ""] {
            let dir = temp();
            seed(dir.path(), Some(bad));
            let manager = PresetManager::open(dir.path());
            assert_eq!(manager.presets(), &default_presets(), "seed {bad:?}");
            let raw = fs::read_to_string(dir.path().join(PRESETS_FILE)).expect("still there");
            assert_eq!(raw, bad, "a bad file must not be clobbered: {bad:?}");
        }
    }

    #[test]
    fn partial_file_is_healed_and_the_heal_is_persisted() {
        let dir = temp();
        seed(dir.path(), Some(&partial().to_string()));
        let manager = PresetManager::open(dir.path());

        for key in ["code_analyze", "brainstorm", "reason", "custom"] {
            assert!(manager.get(key).is_some(), "missing built-in {key}");
        }
        assert_eq!(
            manager.get("code_analyze").unwrap()["system_prompt"],
            "analyze"
        );
        let disk = on_disk(dir.path());
        assert!(disk.get("reason").is_some() && disk.get("custom").is_some());
    }

    #[test]
    fn healing_does_not_clobber_user_edits() {
        let dir = temp();
        let edited = serde_json::json!({
            "name": "My Persona", "character_name": "My Persona",
            "temperature": 0.55, "max_tokens": 1234,
            "system_prompt": "You are my bespoke assistant.",
            "inject_prefix": "PRE", "inject_suffix": "SUF", "enabled": true
        });
        let mut seed_value = partial();
        seed_value["custom"] = edited.clone();
        seed_value["user_templates"] = serde_json::json!([{"id": "t1", "name": "Tmpl"}]);
        seed(dir.path(), Some(&seed_value.to_string()));

        let manager = PresetManager::open(dir.path());
        assert!(manager.get("reason").is_some());
        assert_eq!(manager.get("custom"), Some(&edited));
        assert_eq!(
            manager.get_user_templates(),
            serde_json::json!([{"id": "t1", "name": "Tmpl"}])
        );
        assert_eq!(on_disk(dir.path())["custom"], edited);
    }

    #[test]
    fn legacy_custom_migration_only_matches_the_old_shape() {
        let legacy =
            "You are a helpful, balanced assistant. Match your response style to the user's needs.";
        let base = serde_json::json!({
            "code_analyze": {}, "brainstorm": {}, "reason": {},
        });

        let mut old = base.clone();
        old["custom"] = serde_json::json!({
            "name": "Custom", "temperature": 0.7, "max_tokens": 99,
            "system_prompt": legacy, "inject_prefix": "kept"
        });
        let dir = temp();
        seed(dir.path(), Some(&old.to_string()));
        let manager = PresetManager::open(dir.path());
        let custom = manager.get("custom").expect("custom");
        assert_eq!(custom["enabled"], false);
        assert_eq!(custom["system_prompt"], "");
        assert_eq!(custom["temperature"], 1.0);
        assert_eq!(custom["max_tokens"], 0);
        assert_eq!(custom["inject_prefix"], "kept");
        assert_eq!(custom["inject_suffix"], "");
        assert_eq!(on_disk(dir.path())["custom"]["enabled"], false);

        // A character name, an explicit `enabled`, or a different prompt means
        // this is not the legacy shape and must be left alone.
        for mut near in [
            serde_json::json!({"name": "Custom", "character_name": "Pirate", "system_prompt": legacy}),
            serde_json::json!({"name": "Custom", "enabled": true, "system_prompt": legacy}),
            serde_json::json!({"name": "Custom", "system_prompt": "different"}),
        ] {
            let dir = temp();
            let mut value = base.clone();
            value["custom"] = std::mem::take(&mut near);
            seed(dir.path(), Some(&value.to_string()));
            let manager = PresetManager::open(dir.path());
            assert_eq!(manager.get("custom"), value.get("custom"));
        }
    }

    #[test]
    fn a_failed_save_does_not_truncate_the_file_or_mutate_memory() {
        let dir = temp();
        let file = dir.path().join(PRESETS_FILE);
        let mut seeded = default_presets();
        seeded["custom"]["name"] = serde_json::json!("keep");
        seed(dir.path(), Some(&seeded.to_string()));
        let mut manager = PresetManager::open(dir.path());
        let before = fs::read_to_string(&file).expect("read before");
        assert_eq!(
            before,
            seeded.to_string(),
            "a complete file must not be rewritten during load"
        );

        // A read-only directory prevents the temp file from being created, so
        // the atomic rename cannot run and the original bytes must survive.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).expect("lock directory");
        let error = manager
            .save(serde_json::json!({"custom": {"name": "replacement"}}))
            .expect_err("save must report the IO failure");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
            .expect("unlock directory");
        assert!(
            matches!(error, super::PresetError::Io { .. }),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            fs::read_to_string(&file).expect("original still there"),
            before,
            "a failed write must never truncate presets.json"
        );
        assert_eq!(manager.get("custom").unwrap()["name"], "keep");
        let leftovers: Vec<PathBuf> = fs::read_dir(dir.path())
            .expect("read_dir")
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "failed save left debris: {leftovers:?}"
        );
    }

    #[test]
    fn a_missing_file_that_cannot_be_created_still_returns_defaults() {
        let dir = temp();
        fs::create_dir(dir.path().join(PRESETS_FILE)).expect("block the target");
        let manager = PresetManager::open(dir.path());
        assert_eq!(manager.presets(), &default_presets());
    }

    #[test]
    fn template_and_group_mutators_round_trip_through_disk() {
        let dir = temp();
        let mut manager = PresetManager::open(dir.path());
        manager
            .save_user_template(&serde_json::json!({"id": "t1", "name": "Alpha"}))
            .expect("save template");
        manager
            .save_user_template(&serde_json::json!({"id": "t2", "name": "Beta"}))
            .expect("save second template");
        manager
            .save_user_template(&serde_json::json!({"id": "t1", "name": "Gamma"}))
            .expect("update template");
        assert_eq!(
            manager.get_user_templates(),
            serde_json::json!([
                {"id": "t1", "name": "Gamma"},
                {"id": "t2", "name": "Beta"}
            ])
        );

        manager.delete_user_template("t2").expect("delete template");
        manager
            .delete_user_template("absent")
            .expect("deleting an absent id is a no-op");
        assert_eq!(
            manager.get_user_templates(),
            serde_json::json!([{"id": "t1", "name": "Gamma"}])
        );

        manager
            .save_group_presets(serde_json::json!([{"name": "g1", "owner": "bob"}]))
            .expect("save groups");
        assert_eq!(
            manager.get_group_presets(),
            serde_json::json!([{"name": "g1", "owner": "bob"}])
        );

        let reloaded = PresetManager::open(dir.path());
        assert_eq!(reloaded.get_user_templates(), manager.get_user_templates());
        assert_eq!(reloaded.get_group_presets(), manager.get_group_presets());
    }

    #[test]
    fn update_custom_matches_the_python_defaults_and_field_names() {
        let dir = temp();
        let mut manager = PresetManager::open(dir.path());
        manager
            .update_custom(CustomPreset::new(0.42, 777, "Hello", "", true, "<<", ">>"))
            .expect("update custom");
        assert_eq!(
            manager.get("custom"),
            Some(&serde_json::json!({
                "name": "Custom",
                "character_name": "",
                "temperature": 0.42,
                "max_tokens": 777,
                "system_prompt": "Hello",
                "inject_prefix": "<<",
                "inject_suffix": ">>",
                "enabled": true
            }))
        );
        assert_eq!(on_disk(dir.path())["custom"]["name"], "Custom");
    }

    #[test]
    fn owner_fields_are_opaque_and_preset_ids_are_never_paths() {
        let dir = temp();
        let escape = "../../etc/passwd";
        let mut value = default_presets();
        value["custom"]["owner"] = serde_json::json!("bob");
        value[escape] = serde_json::json!("opaque");
        seed(dir.path(), Some(&value.to_string()));

        let mut manager = PresetManager::open(dir.path());
        assert_eq!(manager.get(escape), value.get(escape));
        assert_eq!(manager.get("custom").unwrap()["owner"], "bob");
        assert_eq!(manager.get("custom").unwrap()["name"], "Custom");
        assert_eq!(manager.presets_file(), dir.path().join(PRESETS_FILE));

        // Saving owner-looking data neither moves the file nor grants a lookup.
        manager.save(value).expect("save");
        assert_eq!(manager.presets_file(), dir.path().join(PRESETS_FILE));
        assert_eq!(fs::read_dir(dir.path()).expect("read_dir").count(), 1);
        assert!(manager.get("passwd").is_none());
    }

    #[test]
    fn malformed_template_state_is_reported_instead_of_replaced() {
        let dir = temp();
        seed(
            dir.path(),
            Some(r#"{"user_templates":"not-a-list","group_presets":7}"#),
        );
        let mut manager = PresetManager::open(dir.path());
        assert_eq!(
            manager.get_user_templates(),
            serde_json::json!("not-a-list")
        );
        assert_eq!(manager.get_group_presets(), serde_json::json!(7));
        // load() heals missing built-ins; snapshot the document that is live now.
        let after_load = fs::read_to_string(dir.path().join(PRESETS_FILE)).expect("healed file");
        let error = manager
            .delete_user_template("t1")
            .expect_err("a non-array must be refused");
        assert!(matches!(error, super::PresetError::Shape { .. }));
        assert_eq!(
            fs::read_to_string(dir.path().join(PRESETS_FILE)).expect("unchanged"),
            after_load
        );
    }

    #[test]
    fn a_failed_save_surfaces_the_io_error_kind() {
        let dir = temp();
        let file = dir.path().join(PRESETS_FILE);
        fs::create_dir(&file).expect("block the target");
        let mut manager = PresetManager::open(dir.path());
        let error = manager.save(default_presets()).expect_err("must fail");
        assert!(
            matches!(
                &error,
                super::PresetError::Io { source, .. }
                    if matches!(
                        source.kind(),
                        ErrorKind::IsADirectory
                            | ErrorKind::PermissionDenied
                            | ErrorKind::AlreadyExists
                    )
            ),
            "expected an Io error with a directory/permission kind, got {error:?}"
        );
    }
}

use std::{any::Any, collections::HashSet, sync::Arc};
use thiserror::Error;
use wasmparser::{ComponentExternalKind, ComponentTypeRef, Parser, Payload};

use crate::{concurrent_store::LegacyStore, scheduler::TaskScheduler};

const PLUGIN_INTERFACE: &str = "sculith:plugin/";
const LEGACY_PLUGIN_INTERFACE: &str = "pumpkin:plugin/";
const _: [(); PLUGIN_INTERFACE.len()] = [(); LEGACY_PLUGIN_INTERFACE.len()];

#[derive(Error, Debug)]
pub enum PluginInitError {
    #[error("Engine creation failed: {0}")]
    EngineCreationFailed(wasmtime::Error),
    #[error("Failed to setup linker: {0}")]
    LinkerSetupFailed(wasmtime::Error),
    #[error("Could not identify the plugin API version from its metadata interface")]
    UnknownApiVersion(),
    #[error("Plugin is built against an unsupported version of the API: {0}")]
    UnsupportedApiVersion(String),
    #[error("Plugin API 0.1 supports WASI 0.2 only, but the plugin imports `{0}`")]
    UnsupportedWasi(String),
    #[error("Plugin was built against a different iteration of the API: {0}")]
    ApiMismatch(wasmtime::Error),
    #[error("Failed to read plugin file: {0}")]
    FileReadFailed(std::io::Error),
    #[error("Failed to load plugin as component: {0}")]
    ComponentNewFailed(wasmtime::Error),
    #[error("Failed to create cache data for plugin: {0}")]
    ComponentCacheSerializeFailed(wasmtime::Error),
    #[error("Failed to write cache file for plugin: {0}")]
    ComponentCacheWriteFailed(std::io::Error),
    #[error("Failed to instantiate plugin: {0}")]
    InstantiationFailed(wasmtime::Error),
    #[error("Calling `init_plugin` failed: {0}")]
    CallInitPluginFailed(wasmtime::Error),
    #[error("Calling `get_metadata` failed: {0}")]
    CallGetMetadataFailed(wasmtime::Error),
    #[error("Failed to get absolute path: {0}")]
    PathResolutionFailed(std::io::Error),
    #[error("Failed to create cache: {0}")]
    CacheCreationFailed(wasmtime::Error),
}

/// What a plugin component declares at its top level, read without compiling it.
///
/// A compiled `Component` belongs to one `Engine`, and the engine depends on the plugin's API
/// version, so this has to be known first.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct ComponentNames {
    /// The version of the exported plugin metadata interface, such as `0.1.0`.
    pub metadata_version: Option<String>,
    /// The first imported WASI 0.3 interface, if any.
    pub wasi_p3_import: Option<String>,
    /// The guest binding language inferred from the WebAssembly `producers` custom section.
    pub binding_language: Option<String>,
}

/// Scans the top-level imports and exports of a component binary, along with any `producers`
/// custom sections used to identify the guest binding language.
///
/// # Errors
/// Returns [`PluginInitError::ComponentNewFailed`] when the bytes are not a valid component.
pub fn scan_component_names(wasm_bytes: &[u8]) -> Result<ComponentNames, PluginInitError> {
    scan_component(wasm_bytes).map(|(names, _)| names)
}

/// Reads plugin metadata and converts legacy root names in a private copy before compilation.
/// The caller must verify signatures on the original file contents first.
///
/// # Errors
/// Returns [`PluginInitError::ComponentNewFailed`] for malformed or conflicting interface names.
pub fn normalize_component_names(wasm_bytes: &mut [u8]) -> Result<ComponentNames, PluginInitError> {
    let (names, legacy_offsets) = scan_component(wasm_bytes)?;
    for offset in legacy_offsets {
        let name = wasm_bytes
            .get_mut(offset..)
            .and_then(|tail| tail.get_mut(..LEGACY_PLUGIN_INTERFACE.len()))
            .filter(|prefix| prefix.starts_with(LEGACY_PLUGIN_INTERFACE.as_bytes()))
            .ok_or_else(|| malformed_component("Invalid legacy interface name offset"))?;
        // Both prefixes have the same length, so all section boundaries and type indices stay valid.
        name.copy_from_slice(PLUGIN_INTERFACE.as_bytes());
    }
    Ok(names)
}

fn malformed_component(message: impl Into<String>) -> PluginInitError {
    PluginInitError::ComponentNewFailed(wasmtime::Error::msg(message.into()))
}

fn plugin_interface_suffix(name: &str) -> Option<&str> {
    name.strip_prefix(PLUGIN_INTERFACE)
        .or_else(|| name.strip_prefix(LEGACY_PLUGIN_INTERFACE))
}

fn record_legacy_offset(
    name: &str,
    wasm_bytes: &[u8],
    offsets: &mut Vec<usize>,
) -> Result<(), PluginInitError> {
    if name.starts_with(LEGACY_PLUGIN_INTERFACE) {
        // The parser borrows the raw extern name from the original bytes. Its full name can
        // be an allocation when the component stores a separate version suffix.
        let offset = name
            .as_ptr()
            .addr()
            .checked_sub(wasm_bytes.as_ptr().addr())
            .filter(|&start| {
                wasm_bytes
                    .get(start..)
                    .is_some_and(|tail| tail.starts_with(name.as_bytes()))
            })
            .ok_or_else(|| malformed_component("Invalid legacy interface name offset"))?;
        offsets.push(offset);
    }
    Ok(())
}

fn scan_component(wasm_bytes: &[u8]) -> Result<(ComponentNames, Vec<usize>), PluginInitError> {
    let malformed = |error: wasmparser::BinaryReaderError| malformed_component(error.to_string());
    if !Parser::is_component(wasm_bytes) {
        return Err(malformed_component("Expected a WebAssembly component"));
    }
    let mut names = ComponentNames::default();
    let mut plugin_imports = HashSet::new();
    let mut plugin_exports = HashSet::new();
    let mut legacy_offsets = Vec::new();
    let mut language_detector = LanguageDetector::default();
    // Nested components and modules repeat the same section kinds; only depth 0 is the plugin.
    let mut depth = 0usize;
    for payload in Parser::new(0).parse_all(wasm_bytes) {
        match payload.map_err(malformed)? {
            Payload::ModuleSection { .. } | Payload::ComponentSection { .. } => depth += 1,
            Payload::End(_) => depth = depth.saturating_sub(1),
            Payload::ComponentImportSection(imports) if depth == 0 => {
                for import in imports {
                    let import = import.map_err(malformed)?;
                    let name = import.name.full_name();
                    if let Some(interface) = plugin_interface_suffix(&name) {
                        if import.name.implements.is_some()
                            || !matches!(import.ty, ComponentTypeRef::Instance(_))
                        {
                            return Err(malformed_component(format!(
                                "Invalid plugin import {name}"
                            )));
                        }
                        if !plugin_imports.insert(interface.to_owned()) {
                            return Err(malformed_component(format!(
                                "Conflicting plugin imports for {interface}"
                            )));
                        }
                        record_legacy_offset(import.name.name, wasm_bytes, &mut legacy_offsets)?;
                    }
                    if names.wasi_p3_import.is_none() && is_wasi_p3_import(&name) {
                        names.wasi_p3_import = Some(name.into_owned());
                    }
                }
            }
            Payload::ComponentExportSection(exports) if depth == 0 => {
                for export in exports {
                    let export = export.map_err(malformed)?;
                    let name = export.name.full_name();
                    let Some(interface) = plugin_interface_suffix(&name) else {
                        continue;
                    };
                    let Some((kind, version)) = interface.split_once('@') else {
                        continue;
                    };
                    if !matches!(kind, "metadata" | "gametest-callbacks") {
                        continue;
                    }
                    if export.name.implements.is_some()
                        || export.kind != ComponentExternalKind::Instance
                    {
                        return Err(malformed_component(format!(
                            "Plugin export {name} must be an interface"
                        )));
                    }
                    if kind == "metadata" {
                        if names.metadata_version.is_some() {
                            return Err(malformed_component("Conflicting plugin metadata exports"));
                        }
                        names.metadata_version = Some(version.to_owned());
                    }
                    if !plugin_exports.insert(interface.to_owned()) {
                        return Err(malformed_component(format!(
                            "Conflicting plugin exports for {interface}"
                        )));
                    }
                    record_legacy_offset(export.name.name, wasm_bytes, &mut legacy_offsets)?;
                }
            }
            Payload::CustomSection(section) => {
                if let wasmparser::KnownCustom::Producers(producers) = section.as_known() {
                    language_detector.observe_section(producers);
                }
            }
            _ => {}
        }
    }
    names.binding_language = language_detector.finish();
    Ok((names, legacy_offsets))
}

#[derive(Default)]
struct LanguageDetector {
    best: Option<(u8, String)>,
    saw_cpp: bool,
}

impl LanguageDetector {
    fn observe_section(&mut self, producers: wasmparser::ProducersSectionReader<'_>) {
        let mut section_has_rust = false;
        let mut section_candidates: Vec<(u8, String)> = Vec::new();

        for field in producers.into_iter().flatten() {
            for value in field.values.into_iter().flatten() {
                match field.name {
                    "processed-by" | "sdk" => {
                        if let Some((priority, lang)) = Self::classify_tool(value.name) {
                            if lang == "rust" {
                                section_has_rust = true;
                            } else if lang == "cpp" {
                                self.saw_cpp = true;
                            }
                            section_candidates.push((priority, lang.to_owned()));
                        }
                    }
                    "language" => {
                        if let Some((priority, lang)) = Self::classify_language(value.name) {
                            if lang == "rust" {
                                section_has_rust = true;
                            } else if lang == "cpp" {
                                self.saw_cpp = true;
                            }
                            section_candidates.push((priority, lang));
                        }
                    }
                    _ => {}
                }
            }
        }

        for (priority, lang) in section_candidates {
            // Rust on WASI links `wasi-libc` (compiled in C) into the same core module, so a C entry
            // inside a section that also declares Rust is from libc rather than a C guest plugin.
            if section_has_rust && lang == "c" && priority < 3 {
                continue;
            }
            if self.best.as_ref().is_none_or(|(p, _)| priority > *p) {
                self.best = Some((priority, lang));
            }
        }
    }

    fn classify_tool(tool: &str) -> Option<(u8, &'static str)> {
        let lower = tool.trim().to_ascii_lowercase();
        if lower.contains("componentize-py") {
            Some((4, "python"))
        } else if lower.contains("componentize-js")
            || lower.contains("componentizejs")
            || lower == "jco"
            || lower.contains("starlingmonkey")
        {
            Some((4, "javascript"))
        } else if lower.contains("componentize-dotnet") || lower.contains("wit-bindgen-csharp") {
            Some((4, "csharp"))
        } else if lower.contains("wit-bindgen-go") || lower == "tinygo" {
            Some((4, "go"))
        } else if lower.contains("wit-bindgen-moonbit") {
            Some((4, "moonbit"))
        } else if lower.contains("wit-bindgen-teavm-java") {
            Some((4, "java"))
        } else if lower.contains("wit-bindgen-c") {
            Some((3, "c"))
        } else if lower.contains("wit-bindgen-rust") || lower.contains("cargo-component") {
            Some((3, "rust"))
        } else if lower == "clang++" {
            Some((2, "cpp"))
        } else if lower == "clang" {
            Some((1, "c"))
        } else if lower == "rustc" {
            Some((1, "rust"))
        } else {
            None
        }
    }

    fn classify_language(language: &str) -> Option<(u8, String)> {
        let lower = language.trim().to_ascii_lowercase();
        match lower.as_str() {
            "" | "wat" => None,
            "rust" => Some((1, "rust".to_owned())),
            "c_plus_plus" | "c++" | "cpp" => Some((2, "cpp".to_owned())),
            "c" => Some((2, "c".to_owned())),
            "c#" | "csharp" => Some((4, "csharp".to_owned())),
            "javascript" | "js" => Some((4, "javascript".to_owned())),
            "typescript" | "ts" => Some((4, "typescript".to_owned())),
            "python" | "py" => Some((4, "python".to_owned())),
            "go" | "golang" => Some((4, "go".to_owned())),
            other => Some((4, other.to_owned())),
        }
    }

    fn finish(self) -> Option<String> {
        self.best.map(|(_, lang)| {
            if lang == "c" && self.saw_cpp {
                "cpp".to_owned()
            } else {
                lang
            }
        })
    }
}

fn is_wasi_p3_import(name: &str) -> bool {
    name.starts_with("wasi:")
        && name
            .rsplit_once('@')
            .is_some_and(|(_, version)| version.starts_with("0.3."))
}

#[derive(Copy, Clone)]
pub enum PluginApiVersion {
    V0_1,
    V0_2,
}

pub struct WasmPlugin {
    pub name: String,
    /// The guest exports of the plugin, as generated for `api_version`.
    pub plugin_instance: Arc<dyn Any + Send + Sync>,
    pub api_version: PluginApiVersion,
    pub binding_language: Option<String>,
    pub store: LegacyStore,
    pub task_scheduler: Arc<TaskScheduler>,
}

impl WasmPlugin {
    /// The guest exports of this plugin. Each API version's host only ever sees plugins of its own version.
    ///
    /// # Panics
    /// Panics when `T` is not the type generated for this plugin's API version.
    #[must_use]
    pub fn instance<T: 'static>(&self) -> &T {
        self.plugin_instance
            .downcast_ref()
            .unwrap_or_else(|| panic!("Unexpected plugin version in host path."))
    }

    /// Logs the error of a call that nobody else answers for.
    ///
    /// An error that has ended the plugin is reported once, when the plugin is stopped. Every event
    /// until then fails the same way.
    pub fn report_error(&self, error: &wasmtime::Error, context: &str) {
        if !self.store.has_failed() {
            tracing::error!(plugin = self.name, %error, "{context}");
        }
    }
}

impl Drop for WasmPlugin {
    fn drop(&mut self) {
        self.store.discard();
    }
}

#[cfg(test)]
mod tests {
    use wasm_encoder::{
        ComponentBuilder, ComponentExportKind, ComponentExternName, ComponentTypeRef,
        CustomSection, InstanceType, Module, ProducersField, ProducersSection,
    };

    use super::{
        PluginInitError, is_wasi_p3_import, normalize_component_names, scan_component_names,
    };

    fn component_importing(names: &[&str]) -> Vec<u8> {
        let mut component = ComponentBuilder::default();
        for name in names {
            let ty = component.type_instance(None, &InstanceType::new());
            component.import(*name, ComponentTypeRef::Instance(ty));
        }
        component.finish()
    }

    fn module_with_producers(languages: &[&str], tools: &[&str]) -> Module {
        let mut producers = ProducersSection::new();
        if !languages.is_empty() {
            let mut field = ProducersField::new();
            for &lang in languages {
                field.value(lang, "1.0");
            }
            producers.field("language", &field);
        }
        if !tools.is_empty() {
            let mut field = ProducersField::new();
            for &tool in tools {
                field.value(tool, "1.0");
            }
            producers.field("processed-by", &field);
        }
        let mut module = Module::new();
        module.section(&producers);
        module
    }

    fn component_with_modules(modules: &[Module]) -> Vec<u8> {
        let mut component = ComponentBuilder::default();
        for module in modules {
            component.core_module(None, module);
        }
        component.finish()
    }

    fn namespaced_component(namespace: &str, version: &str) -> Vec<u8> {
        let mut component = ComponentBuilder::default();
        let nested = component_importing(&["pumpkin:plugin/context@0.1.0"]);
        component.component_raw(None, &nested);
        let instance_type = component.type_instance(None, &InstanceType::new());
        let instance = component.import(
            format!("{namespace}:plugin/context@{version}"),
            ComponentTypeRef::Instance(instance_type),
        );
        component.import(
            format!("sculith:plugin/logging@{version}"),
            ComponentTypeRef::Instance(instance_type),
        );
        component.custom_section(&CustomSection {
            name: "pumpkin.metadata".into(),
            data: b"pumpkin:plugin/context@0.1.0".as_slice().into(),
        });
        component.export(
            format!("{namespace}:plugin/metadata@{version}"),
            ComponentExportKind::Instance,
            instance,
            None,
        );
        if version == "0.2.0" {
            component.export(
                format!("{namespace}:plugin/gametest-callbacks@{version}"),
                ComponentExportKind::Instance,
                instance,
                None,
            );
        }
        component.finish()
    }

    #[test]
    fn legacy_root_aliases_match_canonical_components_without_touching_data()
    -> Result<(), PluginInitError> {
        for version in ["0.1.0", "0.2.0"] {
            let original = namespaced_component("pumpkin", version);
            let expected = namespaced_component("sculith", version);
            let names = scan_component_names(&original)?;
            assert_eq!(names.metadata_version.as_deref(), Some(version));
            assert_eq!(names, scan_component_names(&expected)?);
            let mut translated = original.clone();
            assert_eq!(normalize_component_names(&mut translated)?, names);
            assert_eq!(translated, expected);
            assert_eq!(normalize_component_names(&mut translated)?, names);
            assert_eq!(translated, expected);
            assert_ne!(original, expected);
        }
        Ok(())
    }

    #[test]
    fn legacy_metadata_alias_preserves_the_separate_version_suffix() -> Result<(), PluginInitError>
    {
        let build = |namespace| {
            let mut component = ComponentBuilder::default();
            let ty = component.type_instance(None, &InstanceType::new());
            let metadata = component.import(
                "fixture:plugin/metadata@0.1.0",
                ComponentTypeRef::Instance(ty),
            );
            component.export(
                ComponentExternName {
                    name: format!("{namespace}:plugin/metadata@0.1").into(),
                    implements: None,
                    version_suffix: Some(".1".into()),
                    external_id: None,
                },
                ComponentExportKind::Instance,
                metadata,
                None,
            );
            component.finish()
        };
        let mut legacy = build("pumpkin");
        assert_eq!(
            normalize_component_names(&mut legacy)?
                .metadata_version
                .as_deref(),
            Some("0.1.1")
        );
        assert_eq!(legacy, build("sculith"));
        Ok(())
    }

    #[test]
    fn conflicting_or_malformed_aliases_are_rejected_before_rewriting() {
        let bad_imports = component_importing(&[
            "pumpkin:plugin/context@0.1.0",
            "sculith:plugin/context@0.1.0",
        ]);
        let mut duplicate_metadata = ComponentBuilder::default();
        let ty = duplicate_metadata.type_instance(None, &InstanceType::new());
        let instance = duplicate_metadata.import(
            "fixture:plugin/metadata@0.1.0",
            ComponentTypeRef::Instance(ty),
        );
        for namespace in ["pumpkin", "sculith"] {
            duplicate_metadata.export(
                format!("{namespace}:plugin/metadata@0.1.0"),
                ComponentExportKind::Instance,
                instance,
                None,
            );
        }
        let incompatible = namespaced_component("pumpkin", "0.1.0");
        for (original, expected) in [
            (bad_imports, "Conflicting plugin imports"),
            (
                duplicate_metadata.finish(),
                "Conflicting plugin metadata exports",
            ),
            (
                incompatible[..incompatible.len() - 1].to_vec(),
                "unexpected end",
            ),
        ] {
            let mut bytes = original.clone();
            assert!(
                matches!(normalize_component_names(&mut bytes), Err(PluginInitError::ComponentNewFailed(error)) if error.to_string().contains(expected))
            );
            assert_eq!(bytes, original);
        }
    }

    #[test]
    fn wasi_p3_imports_are_recognised_by_version() {
        assert!(is_wasi_p3_import("wasi:random/random@0.3.0"));
        assert!(is_wasi_p3_import("wasi:cli/stdout@0.3.0-rc-2026-03-15"));
        assert!(!is_wasi_p3_import("wasi:random/random@0.2.6"));
        assert!(!is_wasi_p3_import("wasi:random/random"));
        assert!(!is_wasi_p3_import("pumpkin:plugin/context@0.3.0"));
    }

    #[test]
    fn scan_reports_the_first_wasi_p3_import() {
        let bytes = component_importing(&["wasi:random/random@0.2.6", "wasi:random/random@0.3.0"]);
        let names = scan_component_names(&bytes).expect("scan component");
        assert_eq!(
            names.wasi_p3_import.as_deref(),
            Some("wasi:random/random@0.3.0")
        );
        assert_eq!(names.metadata_version, None);
        assert_eq!(names.binding_language, None);
    }

    #[test]
    fn scan_detects_binding_languages_from_producers_sections() {
        // Rust module linking wasi-libc (which adds C alongside Rust in the same module)
        let rust_module =
            module_with_producers(&["C", "Rust"], &["clang", "rustc", "wit-bindgen-rust"]);
        let bytes = component_with_modules(&[rust_module]);
        assert_eq!(
            scan_component_names(&bytes)
                .unwrap()
                .binding_language
                .as_deref(),
            Some("rust")
        );

        // Go guest module paired with a Rust WASI preview1 adapter module
        let go_module = module_with_producers(&["Go"], &["tinygo", "wit-bindgen-go"]);
        let adapter_module = module_with_producers(&["C", "Rust"], &["rustc"]);
        let bytes = component_with_modules(&[go_module, adapter_module.clone()]);
        assert_eq!(
            scan_component_names(&bytes)
                .unwrap()
                .binding_language
                .as_deref(),
            Some("go")
        );

        // Python guest componentized with CPython (C) and a Rust adapter
        let py_module = module_with_producers(&["C"], &["clang", "componentize-py"]);
        let bytes = component_with_modules(&[py_module, adapter_module.clone()]);
        assert_eq!(
            scan_component_names(&bytes)
                .unwrap()
                .binding_language
                .as_deref(),
            Some("python")
        );

        // JavaScript guest componentized with StarlingMonkey (C++) and a Rust adapter
        let js_module = module_with_producers(&["C_plus_plus"], &["ComponentizeJS"]);
        let bytes = component_with_modules(&[js_module, adapter_module.clone()]);
        assert_eq!(
            scan_component_names(&bytes)
                .unwrap()
                .binding_language
                .as_deref(),
            Some("javascript")
        );

        // C++ guest using wit-bindgen-c paired with a Rust WASI adapter
        let cpp_module = module_with_producers(&["C_plus_plus"], &["clang++", "wit-bindgen-c"]);
        let bytes = component_with_modules(&[cpp_module, adapter_module]);
        assert_eq!(
            scan_component_names(&bytes)
                .unwrap()
                .binding_language
                .as_deref(),
            Some("cpp")
        );
    }

    #[test]
    fn scan_rejects_bytes_that_are_not_a_component() {
        assert!(scan_component_names(b"not wasm").is_err());
    }
}

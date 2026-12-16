use std::collections::{BTreeMap, HashMap};
use zed_extension_api::serde_json::{self, Map, Value};

use crate::language_servers::{KotlinLSP, KotlinLanguageServer};

const EXTENSION_ONLY_KEYS: &[&str] = &["proxy_path", "jvm_args", "proxy_code_actions"];
const IJ_JAVA_OPTIONS_ENV: &str = "IJ_JAVA_OPTIONS";
const PROXY_CODE_ACTIONS_ENV: &str = "KOTLIN_LSP_PROXY_CODE_ACTIONS";
const KOTLIN_LSP_SECTION: &str = "jetbrains.kotlin";

fn default_kotlin_lsp_section() -> Value {
    serde_json::json!({
        "hints": {
            "parameters": true,
            "type": {
                "variable": true,
                "property": true,
                "function": {
                    "return": true
                }
            }
        }
    })
}

#[cfg(test)]
pub fn default_kotlin_lsp_config() -> Value {
    let section = default_kotlin_lsp_section();
    serde_json::json!({
        "jetbrains": {
            "kotlin": section
        },
        KOTLIN_LSP_SECTION: section
    })
}

pub fn build_workspace_configuration(language_server_id: &str, settings: Option<Value>) -> Value {
    if language_server_id == KotlinLanguageServer::LANGUAGE_SERVER_ID {
        return serde_json::json!({
            "kotlin": settings.unwrap_or_default()
        });
    }

    if language_server_id == KotlinLSP::LANGUAGE_SERVER_ID {
        let mut merged = Map::new();
        merged.insert(
            "jetbrains".to_string(),
            serde_json::json!({ "kotlin": default_kotlin_lsp_section() }),
        );

        if let Some(Value::Object(mut user_map)) = settings {
            for key in EXTENSION_ONLY_KEYS {
                user_map.remove(*key);
            }
            let expanded = expand_dotted_object(user_map);
            deep_merge_objects(&mut merged, expanded);
        }

        // Zed resolves `workspace/configuration` section queries via a literal top-level
        // `Value::get(section)` lookup rather than splitting on `.`, so mirror the merged
        // `jetbrains.kotlin` object onto the literal `"jetbrains.kotlin"` key.
        if let Some(section) = merged
            .get("jetbrains")
            .and_then(Value::as_object)
            .and_then(|jb| jb.get("kotlin"))
            .cloned()
        {
            merged.insert(KOTLIN_LSP_SECTION.to_string(), section);
        }

        return Value::Object(merged);
    }

    settings.unwrap_or_default()
}

fn expand_dotted_object(map: Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in map {
        let expanded_val = match value {
            Value::Object(nested) => Value::Object(expand_dotted_object(nested)),
            other => other,
        };

        if key.contains('.') && key.split('.').all(|seg| !seg.is_empty()) {
            let segments: Vec<&str> = key.split('.').collect();
            insert_nested_path(&mut out, &segments, expanded_val);
        } else {
            insert_merged_key(&mut out, key, expanded_val);
        }
    }
    out
}

fn insert_nested_path(target: &mut Map<String, Value>, segments: &[&str], value: Value) {
    let Some((&first, rest)) = segments.split_first() else {
        return;
    };
    if rest.is_empty() {
        insert_merged_key(target, first.to_string(), value);
        return;
    }

    let entry = target
        .entry(first.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    if let Value::Object(child) = entry {
        insert_nested_path(child, rest, value);
    }
}

fn insert_merged_key(target: &mut Map<String, Value>, key: String, value: Value) {
    match (target.get_mut(&key), value) {
        (Some(Value::Object(existing)), Value::Object(incoming)) => {
            deep_merge_objects(existing, incoming);
        }
        (_, val) => {
            target.insert(key, val);
        }
    }
}

fn deep_merge_objects(base: &mut Map<String, Value>, overlay: Map<String, Value>) {
    for (key, value) in overlay {
        insert_merged_key(base, key, value);
    }
}

pub fn build_kotlin_lsp_args(user_args: Option<&[String]>) -> Vec<String> {
    let Some(args) = user_args.filter(|a| !a.is_empty()) else {
        return vec!["--stdio".to_string()];
    };

    let has_transport = args.iter().any(|arg| {
        arg == "--stdio"
            || arg == "--socket"
            || arg.starts_with("--socket=")
            || arg == "--unix-socket"
            || arg.starts_with("--unix-socket=")
    });

    if has_transport {
        args.to_vec()
    } else {
        let mut out = Vec::with_capacity(args.len() + 1);
        out.push("--stdio".to_string());
        out.extend(args.iter().cloned());
        out
    }
}

pub fn extract_jvm_args(settings: Option<&Value>) -> Option<String> {
    let raw = settings?.get("jvm_args")?;
    match raw {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Array(items) => {
            let parts: Vec<&str> = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(" "))
            }
        }
        _ => None,
    }
}

pub fn needs_shell_ij_java_options(
    binary_env: Option<&HashMap<String, String>>,
    settings: Option<&Value>,
    case_insensitive: bool,
) -> bool {
    extract_jvm_args(settings).is_some()
        && !binary_env.is_some_and(|env| {
            env.keys()
                .any(|k| env_key_matches(k, IJ_JAVA_OPTIONS_ENV, case_insensitive))
        })
}

pub fn build_kotlin_lsp_env(
    binary_env: Option<&HashMap<String, String>>,
    settings: Option<&Value>,
    shell_ij_java_options: Option<&str>,
    case_insensitive: bool,
) -> Vec<(String, String)> {
    let mut env_map: BTreeMap<String, String> = binary_env
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    if let Some(jvm_args) = extract_jvm_args(settings) {
        let existing_key = env_map
            .keys()
            .find(|k| env_key_matches(k, IJ_JAVA_OPTIONS_ENV, case_insensitive))
            .cloned();
        let merged = match existing_key.and_then(|k| env_map.remove(&k)) {
            Some(existing) => join_jvm_options(&existing, &jvm_args),
            None => match shell_ij_java_options {
                Some(shell_opts) => join_jvm_options(shell_opts, &jvm_args),
                None => jvm_args,
            },
        };
        env_map.insert(IJ_JAVA_OPTIONS_ENV.to_string(), merged);
    }

    if settings
        .and_then(|s| s.get("proxy_code_actions"))
        .and_then(Value::as_bool)
        == Some(true)
        && !env_map
            .keys()
            .any(|k| env_key_matches(k, PROXY_CODE_ACTIONS_ENV, case_insensitive))
    {
        env_map.insert(PROXY_CODE_ACTIONS_ENV.to_string(), "1".to_string());
    }

    env_map.into_iter().collect()
}

fn env_key_matches(key: &str, target: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        key.eq_ignore_ascii_case(target)
    } else {
        key == target
    }
}

pub fn build_plain_env(binary_env: Option<&HashMap<String, String>>) -> Vec<(String, String)> {
    let env_map: BTreeMap<String, String> = binary_env
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    env_map.into_iter().collect()
}

fn join_jvm_options(base: &str, extra: &str) -> String {
    let base = base.trim();
    if base.is_empty() {
        extra.to_string()
    } else {
        format!("{base} {extra}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn kotlin_language_server_keeps_kotlin_wrapper() {
        let cfg = build_workspace_configuration(
            KotlinLanguageServer::LANGUAGE_SERVER_ID,
            Some(json!({ "compiler": { "jvm": { "target": "17" } } })),
        );
        assert_eq!(
            cfg,
            json!({ "kotlin": { "compiler": { "jvm": { "target": "17" } } } })
        );

        let empty = build_workspace_configuration(KotlinLanguageServer::LANGUAGE_SERVER_ID, None);
        assert_eq!(empty, json!({ "kotlin": null }));
    }

    #[test]
    fn kotlin_lsp_defaults_enable_singular_type_and_parameter_hints() {
        let cfg = build_workspace_configuration(KotlinLSP::LANGUAGE_SERVER_ID, None);
        let expected_section = json!({
            "hints": {
                "parameters": true,
                "type": {
                    "variable": true,
                    "property": true,
                    "function": {
                        "return": true
                    }
                }
            }
        });
        // Zed resolves `workspace/configuration` section `"jetbrains.kotlin"` via a literal
        // top-level `.get("jetbrains.kotlin")` lookup on the returned JSON object.
        assert_eq!(cfg.get("jetbrains.kotlin"), Some(&expected_section));
        assert_eq!(cfg["jetbrains"]["kotlin"], expected_section);
    }

    #[test]
    fn kotlin_lsp_expands_dotted_keys_merges_siblings_and_strips_extension_keys() {
        let cfg = build_workspace_configuration(
            KotlinLSP::LANGUAGE_SERVER_ID,
            Some(json!({
                "proxy_path": "~/bin/kotlin-lsp-proxy",
                "jvm_args": ["-Xmx4g"],
                "proxy_code_actions": true,
                "jetbrains.kotlin.hints.parameters": false,
                "jetbrains.kotlin.hints.type.variable": false,
                "jetbrains": {
                    "kotlin": {
                        "hints": {
                            "type": {
                                "property": false
                            }
                        },
                        "custom.flag": "on"
                    }
                }
            })),
        );

        assert!(cfg.get("proxy_path").is_none());
        assert!(cfg.get("jvm_args").is_none());
        assert!(cfg.get("proxy_code_actions").is_none());
        let expected_section = json!({
            "hints": {
                "parameters": false,
                "type": {
                    "variable": false,
                    "property": false,
                    "function": {
                        "return": true
                    }
                }
            },
            "custom": {
                "flag": "on"
            }
        });
        assert_eq!(cfg.get("jetbrains.kotlin"), Some(&expected_section));
        assert_eq!(cfg["jetbrains"]["kotlin"], expected_section);
    }

    #[test]
    fn kotlin_lsp_handles_non_object_settings_and_empty_segments_safely() {
        assert_eq!(
            build_workspace_configuration(KotlinLSP::LANGUAGE_SERVER_ID, Some(json!(null))),
            default_kotlin_lsp_config()
        );
        assert_eq!(
            build_workspace_configuration(KotlinLSP::LANGUAGE_SERVER_ID, Some(json!(["bad"]))),
            default_kotlin_lsp_config()
        );

        let weird = build_workspace_configuration(
            KotlinLSP::LANGUAGE_SERVER_ID,
            Some(json!({
                ".leading": 1,
                "trailing.": 2,
                "a..b": 3
            })),
        );
        assert_eq!(weird[".leading"], json!(1));
        assert_eq!(weird["trailing."], json!(2));
        assert_eq!(weird["a..b"], json!(3));
    }

    #[test]
    fn build_kotlin_lsp_args_defaults_appends_and_preserves_transport_flags() {
        assert_eq!(build_kotlin_lsp_args(None), vec!["--stdio"]);
        assert_eq!(build_kotlin_lsp_args(Some(&[])), vec!["--stdio"]);

        let extra = vec!["--log-level=DEBUG".to_string()];
        assert_eq!(
            build_kotlin_lsp_args(Some(&extra)),
            vec!["--stdio", "--log-level=DEBUG"]
        );

        for transport in [
            vec!["--stdio".to_string(), "--log-level=DEBUG".to_string()],
            vec!["--socket=9999".to_string()],
            vec!["--socket".to_string(), "9999".to_string()],
            vec!["--unix-socket=/tmp/kotlin.sock".to_string()],
            vec!["--unix-socket".to_string(), "/tmp/kotlin.sock".to_string()],
        ] {
            assert_eq!(build_kotlin_lsp_args(Some(&transport)), transport);
        }
    }

    #[test]
    fn build_kotlin_lsp_env_forwards_env_merges_jvm_args_and_preserves_shell_options() {
        let mut base = HashMap::new();
        base.insert("JAVA_HOME".to_string(), "/opt/jdk".to_string());
        base.insert("A_VAR".to_string(), "1".to_string());

        // Plain env is deterministic (sorted by key)
        assert_eq!(
            build_plain_env(Some(&base)),
            vec![
                ("A_VAR".to_string(), "1".to_string()),
                ("JAVA_HOME".to_string(), "/opt/jdk".to_string()),
            ]
        );

        // No jvm_args -> does not need shell env, does not inject IJ_JAVA_OPTIONS
        assert!(!needs_shell_ij_java_options(Some(&base), None, false));
        assert_eq!(
            build_kotlin_lsp_env(Some(&base), None, Some("-Dshell=1"), false),
            vec![
                ("A_VAR".to_string(), "1".to_string()),
                ("JAVA_HOME".to_string(), "/opt/jdk".to_string()),
            ]
        );

        // Array jvm_args without IJ_JAVA_OPTIONS in binary.env -> preserves shell IJ_JAVA_OPTIONS
        let array_settings = json!({ "jvm_args": ["-Xmx4g", " ", "-Dfoo=bar"] });
        assert!(needs_shell_ij_java_options(
            Some(&base),
            Some(&array_settings),
            false
        ));
        assert_eq!(
            build_kotlin_lsp_env(Some(&base), Some(&array_settings), Some("-Dshell=1"), false),
            vec![
                ("A_VAR".to_string(), "1".to_string()),
                (
                    "IJ_JAVA_OPTIONS".to_string(),
                    "-Dshell=1 -Xmx4g -Dfoo=bar".to_string()
                ),
                ("JAVA_HOME".to_string(), "/opt/jdk".to_string()),
            ]
        );

        // String jvm_args without shell IJ_JAVA_OPTIONS
        let str_settings = json!({ "jvm_args": "  -Xmx2g  " });
        assert_eq!(
            build_kotlin_lsp_env(None, Some(&str_settings), None, false),
            vec![("IJ_JAVA_OPTIONS".to_string(), "-Xmx2g".to_string())]
        );

        // binary.env IJ_JAVA_OPTIONS takes precedence over shell and jvm_args appends to it
        let mut with_ij = base.clone();
        with_ij.insert("IJ_JAVA_OPTIONS".to_string(), "-Dexisting=1".to_string());
        assert!(!needs_shell_ij_java_options(
            Some(&with_ij),
            Some(&array_settings),
            false
        ));
        assert_eq!(
            build_kotlin_lsp_env(
                Some(&with_ij),
                Some(&array_settings),
                Some("-Dshell=1"),
                false
            ),
            vec![
                ("A_VAR".to_string(), "1".to_string()),
                (
                    "IJ_JAVA_OPTIONS".to_string(),
                    "-Dexisting=1 -Xmx4g -Dfoo=bar".to_string()
                ),
                ("JAVA_HOME".to_string(), "/opt/jdk".to_string()),
            ]
        );
    }

    #[test]
    fn build_kotlin_lsp_env_handles_windows_case_insensitivity_and_invalid_jvm_args() {
        let mut win_env = HashMap::new();
        win_env.insert("ij_java_options".to_string(), "-Dwin=1".to_string());
        let settings = json!({ "jvm_args": ["-Xmx4g", 42, true, ""] });

        // Case-insensitive (Windows): matches existing mixed-case key and normalizes to single entry
        assert!(!needs_shell_ij_java_options(
            Some(&win_env),
            Some(&settings),
            true
        ));
        assert_eq!(
            build_kotlin_lsp_env(Some(&win_env), Some(&settings), Some("-Dshell=1"), true),
            vec![("IJ_JAVA_OPTIONS".to_string(), "-Dwin=1 -Xmx4g".to_string())]
        );

        // Blank binary.env IJ_JAVA_OPTIONS does not inherit shell and produces no leading space
        let mut blank_ij = HashMap::new();
        blank_ij.insert("IJ_JAVA_OPTIONS".to_string(), "   ".to_string());
        assert!(!needs_shell_ij_java_options(
            Some(&blank_ij),
            Some(&settings),
            false
        ));
        assert_eq!(
            build_kotlin_lsp_env(Some(&blank_ij), Some(&settings), Some("-Dshell=1"), false),
            vec![("IJ_JAVA_OPTIONS".to_string(), "-Xmx4g".to_string())]
        );

        // Blank shell IJ_JAVA_OPTIONS produces no leading space
        assert_eq!(
            build_kotlin_lsp_env(None, Some(&settings), Some("   "), false),
            vec![("IJ_JAVA_OPTIONS".to_string(), "-Xmx4g".to_string())]
        );

        // Invalid jvm_args type (number/bool) is ignored
        assert_eq!(extract_jvm_args(Some(&json!({ "jvm_args": 123 }))), None);
        assert_eq!(extract_jvm_args(Some(&json!({ "jvm_args": "   " }))), None);

        // User scalar can override a default nested object
        let scalar_override = build_workspace_configuration(
            KotlinLSP::LANGUAGE_SERVER_ID,
            Some(json!({ "jetbrains.kotlin.hints": false })),
        );
        assert_eq!(scalar_override["jetbrains"]["kotlin"]["hints"], json!(false));
        assert_eq!(scalar_override["jetbrains.kotlin"]["hints"], json!(false));

        // Literal top-level `"jetbrains.kotlin"` object merges cleanly with defaults
        let literal_section = build_workspace_configuration(
            KotlinLSP::LANGUAGE_SERVER_ID,
            Some(json!({
                "jetbrains.kotlin": {
                    "hints": { "parameters": false }
                }
            })),
        );
        assert_eq!(literal_section["jetbrains.kotlin"]["hints"]["parameters"], json!(false));
        assert_eq!(literal_section["jetbrains.kotlin"]["hints"]["type"]["variable"], json!(true));
    }

    #[test]
    fn build_kotlin_lsp_env_maps_opt_in_proxy_code_actions_and_respects_binary_env() {
        // Default / false / non-bool -> does not set KOTLIN_LSP_PROXY_CODE_ACTIONS
        for s in [
            None,
            Some(json!({})),
            Some(json!({ "proxy_code_actions": false })),
            Some(json!({ "proxy_code_actions": "true" })),
        ] {
            assert_eq!(build_kotlin_lsp_env(None, s.as_ref(), None, false), vec![]);
        }

        // Explicit true -> sets KOTLIN_LSP_PROXY_CODE_ACTIONS=1
        let enabled = json!({ "proxy_code_actions": true });
        assert_eq!(
            build_kotlin_lsp_env(None, Some(&enabled), None, false),
            vec![("KOTLIN_LSP_PROXY_CODE_ACTIONS".to_string(), "1".to_string())]
        );

        // Explicit binary.env overrides settings.proxy_code_actions (including case-insensitive Windows)
        let mut env_override = HashMap::new();
        env_override.insert("KOTLIN_LSP_PROXY_CODE_ACTIONS".to_string(), "0".to_string());
        assert_eq!(
            build_kotlin_lsp_env(Some(&env_override), Some(&enabled), None, false),
            vec![("KOTLIN_LSP_PROXY_CODE_ACTIONS".to_string(), "0".to_string())]
        );

        let mut win_override = HashMap::new();
        win_override.insert("kotlin_lsp_proxy_code_actions".to_string(), "0".to_string());
        assert_eq!(
            build_kotlin_lsp_env(Some(&win_override), Some(&enabled), None, true),
            vec![("kotlin_lsp_proxy_code_actions".to_string(), "0".to_string())]
        );
    }
}

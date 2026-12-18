use std::{net::Ipv4Addr, path::Path};

use zed::http_client::{HttpMethod, HttpRequest};
use zed::serde_json;
use zed::LanguageServerId;
use zed_extension_api::{self as zed, settings::LspSettings, Result};

mod config;
mod dap;
mod labels;
mod language_servers;

use language_servers::{KotlinLSP, KotlinLanguageServer, Proxy};

struct KotlinExtension {
    kotlin_language_server: Option<KotlinLanguageServer>,
    kotlin_lsp: Option<KotlinLSP>,
    proxy: Option<Proxy>,
}

impl zed::Extension for KotlinExtension {
    fn new() -> Self {
        Self {
            kotlin_language_server: None,
            kotlin_lsp: None,
            proxy: None,
        }
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> zed::Result<zed::Command> {
        let lsp_settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree).ok();
        let binary_settings = lsp_settings.as_ref().and_then(|s| s.binary.as_ref());

        match language_server_id.as_ref() {
            KotlinLanguageServer::LANGUAGE_SERVER_ID => {
                let kotlin_language_server = self
                    .kotlin_language_server
                    .get_or_insert_with(KotlinLanguageServer::new);

                let binary_path =
                    kotlin_language_server.language_server_binary_path(language_server_id)?;
                let args = binary_settings
                    .and_then(|b| b.arguments.clone())
                    .unwrap_or_default();
                let env = config::build_plain_env(binary_settings.and_then(|b| b.env.as_ref()));
                Ok(zed::Command {
                    command: binary_path,
                    args,
                    env,
                })
            }
            KotlinLSP::LANGUAGE_SERVER_ID => {
                let kotlin_lsp = self.kotlin_lsp.get_or_insert_with(KotlinLSP::new);
                let binary_path =
                    kotlin_lsp.language_server_binary_path(language_server_id, worktree)?;

                let configuration = lsp_settings.as_ref().and_then(|s| s.settings.clone());
                let binary_env = binary_settings.and_then(|b| b.env.as_ref());
                let server_args =
                    config::build_kotlin_lsp_args(binary_settings.and_then(|b| b.arguments.as_deref()));

                let case_insensitive_env = zed::current_platform().0 == zed::Os::Windows;
                let shell_ij_java_options = if config::needs_shell_ij_java_options(
                    binary_env,
                    configuration.as_ref(),
                    case_insensitive_env,
                ) {
                    worktree
                        .shell_env()
                        .into_iter()
                        .find(|(k, _)| {
                            if case_insensitive_env {
                                k.eq_ignore_ascii_case("IJ_JAVA_OPTIONS")
                            } else {
                                k == "IJ_JAVA_OPTIONS"
                            }
                        })
                        .map(|(_, v)| v)
                } else {
                    None
                };
                let env = config::build_kotlin_lsp_env(
                    binary_env,
                    configuration.as_ref(),
                    shell_ij_java_options.as_deref(),
                    case_insensitive_env,
                );

                let proxy = self.proxy.get_or_insert_with(Proxy::new);
                match proxy.language_server_binary_path(
                    language_server_id,
                    &configuration,
                    worktree,
                ) {
                    Ok(proxy_path) => {
                        let cwd = std::env::current_dir().ok();
                        let resolved_binary =
                            resolve_lsp_binary_arg(&binary_path, cwd.as_deref());
                        let mut proxy_env = env;
                        let has_bridge_env = proxy_env.iter().any(|(k, _)| {
                            if case_insensitive_env {
                                k.eq_ignore_ascii_case(dap::BRIDGE_FILE_ENV)
                            } else {
                                k == dap::BRIDGE_FILE_ENV
                            }
                        });
                        if !has_bridge_env {
                            if let Some(host_bridge_path) = resolve_bridge_file_env_arg(
                                &worktree.root_path(),
                                cwd.as_deref(),
                            ) {
                                let _ = std::fs::create_dir_all("proxy-bridge");
                                proxy_env.push((
                                    dap::BRIDGE_FILE_ENV.to_string(),
                                    host_bridge_path,
                                ));
                            }
                        }
                        Ok(zed::Command {
                            command: proxy_path,
                            args: compose_proxy_command_args(resolved_binary, server_args),
                            env: proxy_env,
                        })
                    }
                    Err(err) => {
                        eprintln!(
                            "kotlin-lsp-proxy unavailable ({err}); launching kotlin-lsp directly"
                        );
                        Ok(zed::Command {
                            command: binary_path,
                            args: server_args,
                            env,
                        })
                    }
                }
            }
            _ => Err(format!(
                "Unrecognized language server for Kotlin: {language_server_id}"
            )),
        }
    }

    fn language_server_initialization_options(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        Ok(LspSettings::for_worktree(language_server_id.as_ref(), worktree)
            .ok()
            .and_then(|lsp_settings| lsp_settings.initialization_options))
    }

    fn language_server_workspace_configuration(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed_extension_api::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        let settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree)
            .ok()
            .and_then(|lsp_settings| lsp_settings.settings);

        Ok(Some(config::build_workspace_configuration(
            language_server_id.as_ref(),
            settings,
        )))
    }

    fn label_for_completion(
        &self,
        _language_server_id: &LanguageServerId,
        completion: zed::lsp::Completion,
    ) -> Option<zed::CodeLabel> {
        labels::format_completion_label(&completion)
    }

    fn label_for_symbol(
        &self,
        _language_server_id: &LanguageServerId,
        symbol: zed::lsp::Symbol,
    ) -> Option<zed::CodeLabel> {
        labels::format_symbol_label(&symbol)
    }

    fn get_dap_binary(
        &mut self,
        adapter_name: String,
        config: zed::DebugTaskDefinition,
        _user_provided_debug_adapter_path: Option<String>,
        worktree: &zed::Worktree,
    ) -> std::result::Result<zed::DebugAdapterBinary, String> {
        if adapter_name != dap::ADAPTER_NAME {
            return Err(format!("Unsupported debug adapter '{adapter_name}'"));
        }

        let raw_config: serde_json::Value = serde_json::from_str(&config.config)
            .map_err(|e| format!("Invalid Kotlin debug configuration JSON: {e}"))?;
        let request = dap::parse_dap_request_kind(&raw_config)?;
        let root_path = worktree.root_path();
        let normalized = dap::normalize_dap_config(raw_config, request, &root_path, |rel| {
            worktree.read_text_file(rel).ok()
        })?;

        let bridge_rel = dap::bridge_file_relative_path(&root_path);
        let bridge_raw = std::fs::read_to_string(&bridge_rel).map_err(|_| {
            "Kotlin LSP proxy bridge is not running for this workspace. Enable 'kotlin-lsp' and open a Kotlin file first.".to_string()
        })?;
        let bridge = dap::parse_bridge_info(&bridge_raw)?;

        let http_req = HttpRequest::builder()
            .method(HttpMethod::Post)
            .url(format!(
                "http://127.0.0.1:{}/start-debug-session",
                bridge.port
            ))
            .header("Authorization", format!("Bearer {}", bridge.token))
            .header("Content-Type", "application/json")
            .body(b"{}".to_vec())
            .build()?;
        let http_resp = http_req.fetch().map_err(|e| {
            format!("Failed to reach kotlin-lsp-proxy bridge on 127.0.0.1:{}: {e}", bridge.port)
        })?;
        let dap_port = dap::parse_start_debug_response(&http_resp.body)?;

        Ok(zed::DebugAdapterBinary {
            command: None,
            arguments: Vec::new(),
            envs: Vec::new(),
            cwd: Some(root_path),
            connection: Some(zed::TcpArguments {
                host: u32::from(Ipv4Addr::LOCALHOST),
                port: dap_port,
                timeout: Some(15_000),
            }),
            request_args: zed::StartDebuggingRequestArguments {
                configuration: normalized.to_string(),
                request,
            },
        })
    }

    fn dap_request_kind(
        &mut self,
        adapter_name: String,
        config: serde_json::Value,
    ) -> std::result::Result<zed::StartDebuggingRequestArgumentsRequest, String> {
        if adapter_name != dap::ADAPTER_NAME {
            return Err(format!("Unsupported debug adapter '{adapter_name}'"));
        }
        dap::parse_dap_request_kind(&config)
    }

    fn dap_config_to_scenario(
        &mut self,
        config: zed::DebugConfig,
    ) -> std::result::Result<zed::DebugScenario, String> {
        if config.adapter != dap::ADAPTER_NAME {
            return Err(format!("Unsupported debug adapter '{}'", config.adapter));
        }
        dap::build_scenario_from_config(config)
    }

    fn dap_locator_create_scenario(
        &mut self,
        locator_name: String,
        build_task: zed::TaskTemplate,
        resolved_label: String,
        debug_adapter_name: String,
    ) -> Option<zed::DebugScenario> {
        dap::create_locator_scenario(
            &locator_name,
            &build_task,
            &resolved_label,
            &debug_adapter_name,
        )
    }

    fn run_dap_locator(
        &mut self,
        locator_name: String,
        _build_task: zed::TaskTemplate,
    ) -> std::result::Result<zed::DebugRequest, String> {
        Err(format!(
            "Kotlin debug locator '{locator_name}' does not require a separate build phase"
        ))
    }
}

fn is_absolute_path_any_os(path: &str) -> bool {
    if path.starts_with('/') || path.starts_with(r"\\") || path.starts_with("//") {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn sanitize_wasi_windows_dir(dir: &Path) -> String {
    let s = dir.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        s[1..].to_string()
    } else {
        s.into_owned()
    }
}

fn resolve_lsp_binary_arg(binary_path: &str, current_dir: Option<&Path>) -> String {
    if is_absolute_path_any_os(binary_path) {
        return binary_path.to_string();
    }
    current_dir
        .map(|dir| {
            let base = sanitize_wasi_windows_dir(dir);
            let sep = if base.ends_with('/') || base.ends_with('\\') {
                ""
            } else {
                "/"
            };
            format!("{base}{sep}{binary_path}")
        })
        .unwrap_or_else(|| binary_path.to_string())
}

fn compose_proxy_command_args(resolved_binary: String, server_args: Vec<String>) -> Vec<String> {
    let mut args = Vec::with_capacity(1 + server_args.len());
    args.push(resolved_binary);
    args.extend(server_args);
    args
}

fn resolve_bridge_file_env_arg(worktree_root: &str, current_dir: Option<&Path>) -> Option<String> {
    let dir = current_dir?;
    let base = sanitize_wasi_windows_dir(dir);
    if !is_absolute_path_any_os(&base) {
        return None;
    }
    let rel = dap::bridge_file_relative_path(worktree_root);
    let resolved = resolve_lsp_binary_arg(&rel, Some(dir));
    is_absolute_path_any_os(&resolved).then_some(resolved)
}

zed::register_extension!(KotlinExtension);

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn resolves_relative_binary_against_workdir_and_preserves_absolute() {
        let dir = Path::new("/ext/work/kotlin");
        assert_eq!(
            resolve_lsp_binary_arg("kotlin-lsp-262/bin/intellij-server", Some(dir)),
            "/ext/work/kotlin/kotlin-lsp-262/bin/intellij-server"
        );
        assert_eq!(
            resolve_lsp_binary_arg("/usr/local/bin/kotlin-lsp", Some(dir)),
            "/usr/local/bin/kotlin-lsp"
        );
        // Windows absolute paths (drive and UNC) must stay intact even under wasm32-wasip2
        assert_eq!(
            resolve_lsp_binary_arg(r"C:\Users\dev\bin\kotlin-lsp.exe", Some(dir)),
            r"C:\Users\dev\bin\kotlin-lsp.exe"
        );
        assert_eq!(
            resolve_lsp_binary_arg(r"\\server\share\kotlin-lsp.exe", Some(dir)),
            r"\\server\share\kotlin-lsp.exe"
        );
        // WASI Windows current_dir often has leading `/C:/...`; strip leading slash
        let wasi_win_dir = Path::new("/C:/Users/dev/AppData/Local/Zed/extensions/work/kotlin");
        assert_eq!(
            resolve_lsp_binary_arg(
                "kotlin-lsp-262/bin/intellij-server.exe",
                Some(wasi_win_dir)
            ),
            "C:/Users/dev/AppData/Local/Zed/extensions/work/kotlin/kotlin-lsp-262/bin/intellij-server.exe"
        );
    }

    #[test]
    fn composes_proxy_command_args_with_binary_first_then_server_args() {
        assert_eq!(
            compose_proxy_command_args(
                "/opt/bin/kotlin-lsp".to_string(),
                vec!["--stdio".to_string(), "--log-level=DEBUG".to_string()]
            ),
            vec!["/opt/bin/kotlin-lsp", "--stdio", "--log-level=DEBUG"]
        );
    }

    #[test]
    fn resolves_bridge_file_env_arg_only_when_current_dir_produces_absolute_path() {
        let dir = Path::new("/ext/work/kotlin");
        let resolved = resolve_bridge_file_env_arg("/Users/dev/proj", Some(dir)).unwrap();
        assert!(resolved.starts_with("/ext/work/kotlin/proxy-bridge/bridge-"));
        assert!(resolved.ends_with(".json"));

        // Missing, empty, or relative current_dir must return None (never leak into user workspace)
        assert_eq!(resolve_bridge_file_env_arg("/Users/dev/proj", None), None);
        assert_eq!(
            resolve_bridge_file_env_arg("/Users/dev/proj", Some(Path::new(""))),
            None
        );
        assert_eq!(
            resolve_bridge_file_env_arg("/Users/dev/proj", Some(Path::new("relative/dir"))),
            None
        );

        let wasi_win = Path::new("/C:/Users/dev/AppData/Local/Zed/extensions/work/kotlin");
        let win_resolved = resolve_bridge_file_env_arg(r"C:\Users\dev\proj", Some(wasi_win)).unwrap();
        assert!(win_resolved.starts_with("C:/Users/dev/AppData/Local/Zed/extensions/work/kotlin/proxy-bridge/bridge-"));
    }
}

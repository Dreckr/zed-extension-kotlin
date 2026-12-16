use std::path::Path;

use zed::serde_json;
use zed::LanguageServerId;
use zed_extension_api::{self as zed, settings::LspSettings, Result};

mod config;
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
        match language_server_id.as_ref() {
            KotlinLanguageServer::LANGUAGE_SERVER_ID => {
                let kotlin_language_server = self
                    .kotlin_language_server
                    .get_or_insert_with(KotlinLanguageServer::new);

                let binary_path =
                    kotlin_language_server.language_server_binary_path(language_server_id)?;
                Ok(zed::Command {
                    command: binary_path,
                    args: vec![],
                    env: Default::default(),
                })
            }
            KotlinLSP::LANGUAGE_SERVER_ID => {
                let kotlin_lsp = self.kotlin_lsp.get_or_insert_with(KotlinLSP::new);
                let binary_path =
                    kotlin_lsp.language_server_binary_path(language_server_id, worktree)?;

                let configuration = LspSettings::for_worktree(language_server_id.as_ref(), worktree)
                    .ok()
                    .and_then(|lsp_settings| lsp_settings.settings);

                let proxy = self.proxy.get_or_insert_with(Proxy::new);
                match proxy.language_server_binary_path(
                    language_server_id,
                    &configuration,
                    worktree,
                ) {
                    Ok(proxy_path) => {
                        let resolved_binary = resolve_lsp_binary_arg(
                            &binary_path,
                            std::env::current_dir().ok().as_deref(),
                        );
                        Ok(zed::Command {
                            command: proxy_path,
                            args: vec![resolved_binary, "--stdio".to_string()],
                            env: Default::default(),
                        })
                    }
                    Err(err) => {
                        eprintln!(
                            "kotlin-lsp-proxy unavailable ({err}); launching kotlin-lsp directly"
                        );
                        Ok(zed::Command {
                            command: binary_path,
                            args: vec!["--stdio".to_string()],
                            env: Default::default(),
                        })
                    }
                }
            }
            _ => Err(format!(
                "Unrecognized language server for Kotlin: {language_server_id}"
            )),
        }
    }

    fn language_server_workspace_configuration(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed_extension_api::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        let settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree)
            .ok()
            .and_then(|lsp_settings| lsp_settings.settings.clone())
            .unwrap_or_default();

        // todo! test with kotlin-lsp, is "kotlin" key required?
        Ok(Some(serde_json::json!({
            "kotlin": settings
        })))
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
}

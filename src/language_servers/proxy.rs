use std::fs;

use zed_extension_api::{self as zed, make_file_executable, serde_json::Value, Result, Worktree};

use crate::language_servers::util;

const PROXY_BINARY: &str = "kotlin-lsp-proxy";
/// Install dirs are named `kotlin-proxy-<version>`. The distinct `kotlin-proxy`
/// prefix (vs. `kotlin-lsp`) keeps its cleanup from clobbering the LSP install.
const INSTALL_PREFIX: &str = "kotlin-proxy";
const GITHUB_REPO: &str = "zed-extensions/kotlin";

/// Downloads and caches the `kotlin-lsp-proxy` binary that resolves archive-internal
/// (`jar://`, `jar!/`, `zip!/`) source URIs bidirectionally for `kotlin-lsp`.
pub struct Proxy {
    cached_binary_path: Option<String>,
}

impl Proxy {
    pub fn new() -> Self {
        Self {
            cached_binary_path: None,
        }
    }

    pub fn language_server_binary_path(
        &mut self,
        language_server_id: &zed::LanguageServerId,
        configuration: &Option<Value>,
        worktree: &Worktree,
    ) -> Result<String> {
        let home = worktree_home(worktree);
        if let Some(path) =
            select_configured_or_cached(configuration, self.cached_binary_path.as_deref(), home.as_deref())?
        {
            return Ok(path);
        }

        zed::set_language_server_installation_status(
            language_server_id,
            &zed::LanguageServerInstallationStatus::CheckingForUpdate,
        );

        let release = zed::latest_github_release(
            GITHUB_REPO,
            zed::GithubReleaseOptions {
                require_assets: true,
                pre_release: false,
            },
        )
        .map_err(|err| format!("Failed to fetch kotlin-lsp-proxy release: {err}"))?;

        let (os, arch) = zed::current_platform();
        let (asset_name, file_type) = asset_for_platform(os, arch)?;
        let version_dir = format!("{INSTALL_PREFIX}-{}", release.version);
        let binary_path = format!("{version_dir}/{}", proxy_exec(os));

        if !fs::metadata(&binary_path).is_ok_and(|m| m.is_file()) {
            let asset = release
                .assets
                .iter()
                .find(|a| a.name == asset_name)
                .ok_or_else(|| {
                    format!(
                        "No kotlin-lsp-proxy asset matching {asset_name:?} in release {}",
                        release.version
                    )
                })?;

            zed::set_language_server_installation_status(
                language_server_id,
                &zed::LanguageServerInstallationStatus::Downloading,
            );

            zed::download_file(&asset.download_url, &version_dir, file_type)
                .map_err(|err| format!("Failed to download kotlin-lsp-proxy: {err}"))?;
            make_file_executable(&binary_path)?;
            util::remove_outdated_versions(INSTALL_PREFIX, &version_dir)?;
        }

        self.cached_binary_path = Some(binary_path.clone());
        Ok(binary_path)
    }
}

fn select_configured_or_cached(
    configuration: &Option<Value>,
    cached_binary_path: Option<&str>,
    home: Option<&str>,
) -> Result<Option<String>> {
    if let Some(raw_path) = configuration
        .as_ref()
        .and_then(|cfg| cfg.pointer("/proxy_path"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return expand_leading_home(raw_path, home).map(Some);
    }

    Ok(cached_binary_path.map(str::to_owned))
}

fn asset_for_platform(
    os: zed::Os,
    arch: zed::Architecture,
) -> Result<(String, zed::DownloadedFileType)> {
    let (os_str, file_type) = match os {
        zed::Os::Mac => ("darwin", zed::DownloadedFileType::GzipTar),
        zed::Os::Linux => ("linux", zed::DownloadedFileType::GzipTar),
        zed::Os::Windows => ("windows", zed::DownloadedFileType::Zip),
    };
    let arch_str = match arch {
        zed::Architecture::Aarch64 => "aarch64",
        zed::Architecture::X8664 => "x86_64",
        _ => return Err("Unsupported architecture for kotlin-lsp-proxy".into()),
    };
    let ext = match file_type {
        zed::DownloadedFileType::Zip => "zip",
        _ => "tar.gz",
    };
    Ok((
        format!("{PROXY_BINARY}-{os_str}-{arch_str}.{ext}"),
        file_type,
    ))
}

fn proxy_exec(os: zed::Os) -> String {
    match os {
        zed::Os::Windows => format!("{PROXY_BINARY}.exe"),
        _ => PROXY_BINARY.to_string(),
    }
}

fn worktree_home(worktree: &Worktree) -> Option<String> {
    match zed::current_platform().0 {
        zed::Os::Windows => None,
        _ => worktree
            .shell_env()
            .into_iter()
            .find(|(key, _)| key == "HOME")
            .map(|(_, home)| home),
    }
}

fn expand_leading_home(path: &str, home: Option<&str>) -> Result<String> {
    if path == "~" {
        return home
            .map(str::to_owned)
            .ok_or_else(|| "Failed to expand '~': $HOME not found in shell environment".to_string());
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home
            .map(|h| format!("{h}/{rest}"))
            .ok_or_else(|| "Failed to expand '~': $HOME not found in shell environment".to_string());
    }
    Ok(path.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zed::serde_json;

    #[test]
    fn expands_only_leading_tilde_and_does_not_require_home_otherwise() {
        assert_eq!(
            expand_leading_home("~/bin/proxy", Some("/Users/dev")).unwrap(),
            "/Users/dev/bin/proxy"
        );
        assert_eq!(
            expand_leading_home("~", Some("/Users/dev")).unwrap(),
            "/Users/dev"
        );
        assert_eq!(
            expand_leading_home("/tmp/dir~1/proxy", None).unwrap(),
            "/tmp/dir~1/proxy"
        );
        assert!(expand_leading_home("~/bin/proxy", None).is_err());
    }

    #[test]
    fn maps_all_six_release_assets() {
        assert_eq!(
            asset_for_platform(zed::Os::Mac, zed::Architecture::Aarch64)
                .unwrap()
                .0,
            "kotlin-lsp-proxy-darwin-aarch64.tar.gz"
        );
        assert_eq!(
            asset_for_platform(zed::Os::Mac, zed::Architecture::X8664)
                .unwrap()
                .0,
            "kotlin-lsp-proxy-darwin-x86_64.tar.gz"
        );
        assert_eq!(
            asset_for_platform(zed::Os::Linux, zed::Architecture::X8664)
                .unwrap()
                .0,
            "kotlin-lsp-proxy-linux-x86_64.tar.gz"
        );
        assert_eq!(
            asset_for_platform(zed::Os::Linux, zed::Architecture::Aarch64)
                .unwrap()
                .0,
            "kotlin-lsp-proxy-linux-aarch64.tar.gz"
        );
        assert_eq!(
            asset_for_platform(zed::Os::Windows, zed::Architecture::X8664)
                .unwrap()
                .0,
            "kotlin-lsp-proxy-windows-x86_64.zip"
        );
        assert_eq!(
            asset_for_platform(zed::Os::Windows, zed::Architecture::Aarch64)
                .unwrap()
                .0,
            "kotlin-lsp-proxy-windows-aarch64.zip"
        );
    }

    #[test]
    fn proxy_path_setting_overrides_cached_and_clearing_reverts_to_downloaded_cache() {
        let cfg_v1 = Some(serde_json::json!({"proxy_path": "/first/proxy"}));
        let cfg_v2 = Some(serde_json::json!({"proxy_path": "/second/proxy"}));
        let cfg_none: Option<Value> = Some(serde_json::json!({}));
        let cached = Some("/downloaded/proxy");
        assert_eq!(
            select_configured_or_cached(&cfg_v2, cached, None).unwrap(),
            Some("/second/proxy".to_string())
        );
        assert_eq!(
            select_configured_or_cached(&cfg_v1, cached, None).unwrap(),
            Some("/first/proxy".to_string())
        );
        assert_eq!(
            select_configured_or_cached(&cfg_none, cached, None).unwrap(),
            Some("/downloaded/proxy".to_string())
        );
        assert_eq!(
            select_configured_or_cached(&cfg_v1, None, None).unwrap(),
            Some("/first/proxy".to_string())
        );
        assert_eq!(
            select_configured_or_cached(&cfg_none, None, None).unwrap(),
            None
        );
    }
}

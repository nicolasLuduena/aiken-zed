use std::fs;
use zed::lsp::{CompletionKind, SymbolKind};
use zed::settings::LspSettings;
use zed::{CodeLabel, CodeLabelSpan, CodeLabelSpanLiteral, LanguageServerId};
use zed_extension_api::{self as zed, Result};

const MUX_GITHUB_REPO: &str = "nicolasLuduena/aiken-zed";

struct AikenExtension {
    cached_mux_path: Option<String>,
}

impl AikenExtension {
    fn resolve_mux_binary(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<String> {
        if let Some(path) = worktree.which("aiken-lsp-mux") {
            return Ok(path);
        }

        if let Some(path) = &self.cached_mux_path {
            if fs::metadata(path).map_or(false, |stat| stat.is_file()) {
                return Ok(path.clone());
            }
        }

        zed::set_language_server_installation_status(
            language_server_id,
            &zed::LanguageServerInstallationStatus::CheckingForUpdate,
        );

        let release = zed::latest_github_release(
            MUX_GITHUB_REPO,
            zed::GithubReleaseOptions {
                require_assets: true,
                pre_release: false,
            },
        )?;

        let (platform, arch) = zed::current_platform();
        let asset_name = format!(
            "aiken-lsp-mux-{arch}-{os}.{ext}",
            arch = match arch {
                zed::Architecture::Aarch64 => "aarch64",
                zed::Architecture::X86 => "x86",
                zed::Architecture::X8664 => "x86_64",
            },
            os = match platform {
                zed::Os::Mac => "apple-darwin",
                zed::Os::Linux => "unknown-linux-musl",
                zed::Os::Windows => "pc-windows-msvc",
            },
            ext = match platform {
                zed::Os::Mac | zed::Os::Linux => "tar.gz",
                zed::Os::Windows => "zip",
            },
        );

        let asset = release
            .assets
            .iter()
            .find(|asset| asset.name == asset_name)
            .ok_or_else(|| format!("no release asset found matching {asset_name:?}"))?;

        let version_dir = format!("aiken-lsp-mux-{}", release.version);
        let binary_name = match platform {
            zed::Os::Windows => "aiken-lsp-mux.exe",
            _ => "aiken-lsp-mux",
        };
        let binary_path = format!("{version_dir}/{binary_name}");

        if !fs::metadata(&binary_path).map_or(false, |stat| stat.is_file()) {
            zed::set_language_server_installation_status(
                language_server_id,
                &zed::LanguageServerInstallationStatus::Downloading,
            );

            zed::download_file(
                &asset.download_url,
                &version_dir,
                match platform {
                    zed::Os::Mac | zed::Os::Linux => zed::DownloadedFileType::GzipTar,
                    zed::Os::Windows => zed::DownloadedFileType::Zip,
                },
            )
            .map_err(|e| format!("failed to download aiken-lsp-mux: {e}"))?;

            zed::make_file_executable(&binary_path)?;

            if let Ok(entries) = fs::read_dir(".") {
                for entry in entries.flatten() {
                    if entry.file_name().to_str() != Some(&version_dir)
                        && entry
                            .file_name()
                            .to_str()
                            .is_some_and(|n| n.starts_with("aiken-lsp-mux-"))
                    {
                        fs::remove_dir_all(entry.path()).ok();
                    }
                }
            }
        }

        zed::set_language_server_installation_status(
            language_server_id,
            &zed::LanguageServerInstallationStatus::None,
        );

        self.cached_mux_path = Some(binary_path.clone());
        Ok(binary_path)
    }

    fn resolve_aiken_binary(&self, worktree: &zed::Worktree) -> Option<String> {
        if let Ok(lsp_settings) = LspSettings::for_worktree("aiken", worktree) {
            if let Some(settings) = lsp_settings.settings {
                if let Some(path) = settings.get("aiken_path").and_then(|v| v.as_str()) {
                    if !path.is_empty() {
                        return Some(path.to_string());
                    }
                }
            }
        }
        worktree.which("aiken")
    }
}

impl zed::Extension for AikenExtension {
    fn new() -> Self {
        Self {
            cached_mux_path: None,
        }
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let lsp_settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree).ok();
        let mut env = worktree.shell_env();

        // 1. Respect explicit user binary override in Zed settings (`lsp.aiken.binary`).
        if let Some(ref settings) = lsp_settings {
            if let Some(ref binary) = settings.binary {
                if let Some(ref custom_env) = binary.env {
                    for (k, v) in custom_env {
                        env.push((k.clone(), v.clone()));
                    }
                }
                if let Some(ref custom_path) = binary.path {
                    let args = binary
                        .arguments
                        .clone()
                        .unwrap_or_else(|| vec!["lsp".to_string()]);
                    return Ok(zed::Command {
                        command: custom_path.clone(),
                        args,
                        env,
                    });
                }
            }
        }

        // Check if the user explicitly opted into bypassing `aiken-lsp-mux`.
        let direct_lsp = lsp_settings
            .as_ref()
            .and_then(|s| s.settings.as_ref())
            .and_then(|v| v.get("direct_lsp"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let aiken_bin = self.resolve_aiken_binary(worktree);

        if !direct_lsp {
            match self.resolve_mux_binary(language_server_id, worktree) {
                Ok(mux_path) => {
                    let mut args = vec!["--stdio".to_string()];
                    if let Some(ref aiken_path) = aiken_bin {
                        args.push("--aiken".to_string());
                        args.push(aiken_path.clone());
                    }
                    return Ok(zed::Command {
                        command: mux_path,
                        args,
                        env,
                    });
                }
                Err(_) => {
                    zed::set_language_server_installation_status(
                        language_server_id,
                        &zed::LanguageServerInstallationStatus::None,
                    );
                }
            }
        }

        // Fallback to running `aiken lsp` directly if `aiken-lsp-mux` is unavailable.
        let aiken_path = aiken_bin.ok_or_else(|| {
            "aiken not found on PATH; install from https://aiken-lang.org/installation-instructions"
                .to_string()
        })?;

        Ok(zed::Command {
            command: aiken_path,
            args: vec!["lsp".to_string()],
            env,
        })
    }

    fn label_for_completion(
        &self,
        _language_server_id: &LanguageServerId,
        completion: zed::lsp::Completion,
    ) -> Option<zed::CodeLabel> {
        let name = &completion.label;
        let highlight = match completion.kind {
            Some(CompletionKind::Function) => Some("function"),
            Some(CompletionKind::Method) => Some("function.method"),
            Some(CompletionKind::Constructor) | Some(CompletionKind::EnumMember) => {
                Some("constructor")
            }
            Some(CompletionKind::Struct)
            | Some(CompletionKind::Enum)
            | Some(CompletionKind::Interface)
            | Some(CompletionKind::Class)
            | Some(CompletionKind::TypeParameter) => Some("type"),
            Some(CompletionKind::Constant) => Some("constant"),
            Some(CompletionKind::Field) | Some(CompletionKind::Property) => Some("property"),
            Some(CompletionKind::Module) => Some("module"),
            Some(CompletionKind::Keyword) => Some("keyword"),
            Some(CompletionKind::Variable) => Some("variable"),
            _ => None,
        };

        let mut spans = vec![CodeLabelSpan::Literal(CodeLabelSpanLiteral {
            text: name.clone(),
            highlight_name: highlight.map(str::to_string),
        })];

        if let Some(detail) = completion.detail.as_deref() {
            let compact = strip_newlines_from_detail(detail);
            if !compact.is_empty() && compact != *name {
                spans.push(CodeLabelSpan::Literal(CodeLabelSpanLiteral {
                    text: format!("  {compact}"),
                    highlight_name: Some("comment".to_string()),
                }));
            }
        }

        Some(CodeLabel {
            code: String::new(),
            spans,
            filter_range: (0..name.len()).into(),
        })
    }

    fn label_for_symbol(
        &self,
        _language_server_id: &LanguageServerId,
        symbol: zed::lsp::Symbol,
    ) -> Option<zed::CodeLabel> {
        let name = &symbol.name;
        let (prefix, highlight) = match symbol.kind {
            SymbolKind::Function => ("fn ", "function"),
            SymbolKind::Method => ("", "function.method"),
            SymbolKind::Class => ("validator ", "type"),
            SymbolKind::Struct | SymbolKind::Enum | SymbolKind::Interface => ("type ", "type"),
            SymbolKind::EnumMember | SymbolKind::Constructor => ("", "constructor"),
            SymbolKind::Field => ("", "property"),
            SymbolKind::Constant => ("const ", "constant"),
            _ => ("", "variable"),
        };

        let mut spans = Vec::new();
        if !prefix.is_empty() {
            spans.push(CodeLabelSpan::Literal(CodeLabelSpanLiteral {
                text: prefix.to_string(),
                highlight_name: Some("keyword".to_string()),
            }));
        }
        spans.push(CodeLabelSpan::Literal(CodeLabelSpanLiteral {
            text: name.clone(),
            highlight_name: Some(highlight.to_string()),
        }));

        let filter_start = prefix.len();
        Some(CodeLabel {
            code: String::new(),
            spans,
            filter_range: (filter_start..filter_start + name.len()).into(),
        })
    }
}

zed::register_extension!(AikenExtension);

fn strip_newlines_from_detail(detail: &str) -> String {
    let without_newlines = detail
        .replace("->\n  ", "-> ")
        .replace("\n  ", "")
        .replace(",\n", "");

    without_newlines
        .split(',')
        .map(|part| part.trim())
        .collect::<Vec<_>>()
        .join(", ")
}

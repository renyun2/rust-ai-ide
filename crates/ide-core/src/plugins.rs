use crate::IdeaTheme;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// 插件自定义主题颜色覆盖（基于 0xRRGGBB 或 "#RRGGBB" 十六进制字符串）
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CustomThemeDefinition {
    pub id: String,
    pub name: String,
    pub base: String, // "islands_dark" | "darcula" | "islands_light"
    pub colors: HashMap<String, String>,
}

/// 插件自定义快捷键映射
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CustomKeymapBinding {
    pub shortcut: String,
    pub action: String,
    pub when: Option<String>,
}

/// 插件动态注册的 LSP 语言服务器
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CustomLspServerConfig {
    pub language: String,
    pub file_extensions: Vec<String>,
    pub binary: String,
    pub args: Vec<String>,
    pub initialization_options: Option<serde_json::Value>,
}

/// 插件动态注册的 DAP 调试适配器
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CustomDapAdapterConfig {
    pub id: String,
    pub language: String,
    pub binary: String,
    pub args: Vec<String>,
    /// "stdio" | "tcp"
    pub transport: String,
    pub default_port: Option<u16>,
}

/// 插件自定义外部命令 / 工具
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CustomCommandContribution {
    pub id: String,
    pub title: String,
    pub command: String,
    pub args: Vec<String>,
}

/// 插件提供的 MCP Server 定义
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CustomMcpServerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub description: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PluginContributions {
    pub themes: Vec<CustomThemeDefinition>,
    pub keymaps: Vec<CustomKeymapBinding>,
    pub lsp_servers: Vec<CustomLspServerConfig>,
    pub dap_adapters: Vec<CustomDapAdapterConfig>,
    pub commands: Vec<CustomCommandContribution>,
    pub mcp_servers: Vec<CustomMcpServerConfig>,
}

/// 插件清单（对应 `<plugin-dir>/plugin.json`）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub category: String,
    pub enabled: bool,
    #[serde(skip)]
    pub root_dir: PathBuf,
    #[serde(skip)]
    pub builtin: bool,
    pub contributes: PluginContributions,
}

impl Default for PluginManifest {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            version: "1.0.0".to_string(),
            author: "Community".to_string(),
            description: String::new(),
            category: "General".to_string(),
            enabled: true,
            root_dir: PathBuf::new(),
            builtin: false,
            contributes: PluginContributions::default(),
        }
    }
}

/// 运行时插件注册表：扫描全局插件目录与工作区插件目录，支持热加载、启停和主题/快捷键/LSP/DAP/MCP 扩展
#[derive(Debug, Clone, Default)]
pub struct PluginRegistry {
    pub plugins: Vec<PluginManifest>,
    pub disabled_ids: Vec<String>,
    pub active_custom_theme_id: Option<String>,
    pub search_dirs: Vec<PathBuf>,
    pub last_errors: Vec<String>,
}

impl PluginRegistry {
    pub fn discover(search_dirs: Vec<PathBuf>, disabled_ids: &[String]) -> Self {
        let mut reg = Self {
            plugins: Vec::new(),
            disabled_ids: disabled_ids.to_vec(),
            active_custom_theme_id: None,
            search_dirs,
            last_errors: Vec::new(),
        };
        reg.reload();
        reg
    }

    pub fn reload(&mut self) {
        self.plugins.clear();
        self.last_errors.clear();
        let mut seen_ids = std::collections::HashSet::new();

        // 内置核心扩展包（展示能力并允许状态查看）
        for builtin in Self::builtin_plugins() {
            let mut p = builtin;
            if self.disabled_ids.iter().any(|d| d == &p.id) {
                p.enabled = false;
            }
            seen_ids.insert(p.id.clone());
            self.plugins.push(p);
        }

        let dirs = self.search_dirs.clone();
        for dir in dirs {
            if !dir.is_dir() {
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let pdir = entry.path();
                if !pdir.is_dir() {
                    continue;
                }
                let manifest_path = pdir.join("plugin.json");
                if !manifest_path.is_file() {
                    continue;
                }
                match fs::read_to_string(&manifest_path)
                    .with_context(|| format!("read {}", manifest_path.display()))
                    .and_then(|raw| {
                        serde_json::from_str::<PluginManifest>(&raw)
                            .with_context(|| format!("parse {}", manifest_path.display()))
                    }) {
                    Ok(mut manifest) => {
                        if manifest.id.trim().is_empty() {
                            manifest.id = pdir
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("unnamed-plugin")
                                .to_string();
                        }
                        if manifest.name.trim().is_empty() {
                            manifest.name = manifest.id.clone();
                        }
                        manifest.root_dir = pdir;
                        manifest.builtin = false;
                        if self.disabled_ids.iter().any(|d| d == &manifest.id) {
                            manifest.enabled = false;
                        }
                        if seen_ids.insert(manifest.id.clone()) {
                            self.plugins.push(manifest);
                        }
                    }
                    Err(err) => {
                        self.last_errors.push(err.to_string());
                    }
                }
            }
        }
    }

    fn builtin_plugins() -> Vec<PluginManifest> {
        vec![
            PluginManifest {
                id: "builtin.lsp-dap-pack".to_string(),
                name: "Polyglot LSP & DAP Pack".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                author: "Rust AI IDE".to_string(),
                description: "Built-in LSP & DAP support for Rust, TypeScript/Vue/Svelte, Python, Java, Go, C/C++."
                    .to_string(),
                category: "Languages".to_string(),
                enabled: true,
                root_dir: PathBuf::new(),
                builtin: true,
                contributes: PluginContributions::default(),
            },
            PluginManifest {
                id: "builtin.fullstack-tools".to_string(),
                name: "Full-Stack Developer Tools".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                author: "Rust AI IDE".to_string(),
                description: "Built-in HTTP Client (.http), Database Explorer, Docker Services, Remote SSH/WSL & Test Runner."
                    .to_string(),
                category: "Tools".to_string(),
                enabled: true,
                root_dir: PathBuf::new(),
                builtin: true,
                contributes: PluginContributions::default(),
            },
            PluginManifest {
                id: "builtin.multi-agent-hub".to_string(),
                name: "Multi-Agent Smart Router & MCP".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                author: "Rust AI IDE".to_string(),
                description: "Antigravity ACP, Claude Code, Codex CLI, Cursor Inline Edit & Plan-First Smart Dispatcher."
                    .to_string(),
                category: "AI".to_string(),
                enabled: true,
                root_dir: PathBuf::new(),
                builtin: true,
                contributes: PluginContributions::default(),
            },
        ]
    }

    pub fn toggle_plugin(&mut self, plugin_id: &str) -> Option<bool> {
        let p = self.plugins.iter_mut().find(|p| p.id == plugin_id)?;
        p.enabled = !p.enabled;
        if p.enabled {
            self.disabled_ids.retain(|id| id != plugin_id);
        } else if !self.disabled_ids.iter().any(|id| id == plugin_id) {
            self.disabled_ids.push(plugin_id.to_string());
        }
        Some(p.enabled)
    }

    pub fn custom_themes(&self) -> Vec<&CustomThemeDefinition> {
        self.plugins
            .iter()
            .filter(|p| p.enabled)
            .flat_map(|p| p.contributes.themes.iter())
            .collect()
    }

    pub fn custom_keymaps(&self) -> Vec<&CustomKeymapBinding> {
        self.plugins
            .iter()
            .filter(|p| p.enabled)
            .flat_map(|p| p.contributes.keymaps.iter())
            .collect()
    }

    pub fn custom_lsp_servers(&self) -> Vec<&CustomLspServerConfig> {
        self.plugins
            .iter()
            .filter(|p| p.enabled)
            .flat_map(|p| p.contributes.lsp_servers.iter())
            .collect()
    }

    pub fn custom_dap_adapters(&self) -> Vec<&CustomDapAdapterConfig> {
        self.plugins
            .iter()
            .filter(|p| p.enabled)
            .flat_map(|p| p.contributes.dap_adapters.iter())
            .collect()
    }

    pub fn custom_mcp_servers(&self) -> Vec<&CustomMcpServerConfig> {
        self.plugins
            .iter()
            .filter(|p| p.enabled)
            .flat_map(|p| p.contributes.mcp_servers.iter())
            .collect()
    }

    pub fn custom_commands(&self) -> Vec<&CustomCommandContribution> {
        self.plugins
            .iter()
            .filter(|p| p.enabled)
            .flat_map(|p| p.contributes.commands.iter())
            .collect()
    }

    pub fn apply_custom_theme(&self, theme_id: &str) -> Option<IdeaTheme> {
        let def = self.custom_themes().into_iter().find(|t| t.id == theme_id)?;
        let mut theme = match def.base.to_ascii_lowercase().as_str() {
            "islands_light" | "light" => IdeaTheme::jetbrains_islands_light(),
            "darcula" => IdeaTheme::darcula_classic(),
            _ => IdeaTheme::jetbrains_islands_dark(),
        };
        for (k, v) in &def.colors {
            if let Some(rgb) = parse_hex_rgb(v) {
                match k.as_str() {
                    "window_bg" => theme.window_bg = rgb,
                    "panel_bg" => theme.panel_bg = rgb,
                    "editor_bg" => theme.editor_bg = rgb,
                    "editor_gutter_bg" => theme.editor_gutter_bg = rgb,
                    "accent_blue" => theme.accent_blue = rgb,
                    "text_primary" => theme.text_primary = rgb,
                    "text_secondary" => theme.text_secondary = rgb,
                    "syn_keyword" => theme.syn_keyword = rgb,
                    "syn_function" => theme.syn_function = rgb,
                    "syn_type" => theme.syn_type = rgb,
                    "syn_string" => theme.syn_string = rgb,
                    "syn_comment" => theme.syn_comment = rgb,
                    _ => {}
                }
            }
        }
        Some(theme)
    }

    /// 在插件目录创建一份可直接启用体验的示例扩展包（含自定义主题 + 快捷键 + 命令模板）
    pub fn scaffold_sample_plugin(plugins_dir: &Path) -> Result<PathBuf> {
        let sample_dir = plugins_dir.join("midnight-islands-extension");
        fs::create_dir_all(&sample_dir)?;
        let manifest_path = sample_dir.join("plugin.json");
        let manifest = PluginManifest {
            id: "community.midnight-islands".to_string(),
            name: "Midnight Islands Theme & Tools".to_string(),
            version: "1.0.0".to_string(),
            author: "User Extension".to_string(),
            description: "Sample extension adding a custom Midnight Islands theme, keymap override, and CLI command."
                .to_string(),
            category: "Themes & Tools".to_string(),
            enabled: true,
            root_dir: sample_dir.clone(),
            builtin: false,
            contributes: PluginContributions {
                themes: vec![CustomThemeDefinition {
                    id: "midnight-islands".to_string(),
                    name: "Midnight Islands".to_string(),
                    base: "islands_dark".to_string(),
                    colors: HashMap::from([
                        ("window_bg".to_string(), "#101218".to_string()),
                        ("panel_bg".to_string(), "#171A22".to_string()),
                        ("editor_bg".to_string(), "#14171F".to_string()),
                        ("accent_blue".to_string(), "#528BFF".to_string()),
                    ]),
                }],
                keymaps: vec![CustomKeymapBinding {
                    shortcut: "Ctrl+Alt+Shift+P".to_string(),
                    action: "OpenSettingsModal".to_string(),
                    when: Some("global".to_string()),
                }],
                lsp_servers: Vec::new(),
                dap_adapters: Vec::new(),
                commands: vec![CustomCommandContribution {
                    id: "git-status-short".to_string(),
                    title: "Git Status Short".to_string(),
                    command: "git".to_string(),
                    args: vec!["status".to_string(), "-sb".to_string()],
                }],
                mcp_servers: Vec::new(),
            },
        };
        let raw = serde_json::to_string_pretty(&manifest)?;
        fs::write(&manifest_path, raw)?;
        Ok(manifest_path)
    }
}

pub fn parse_hex_rgb(input: &str) -> Option<u32> {
    let trimmed = input.trim().trim_start_matches('#').trim_start_matches("0x");
    if trimmed.len() == 6 {
        u32::from_str_radix(trimmed, 16).ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_plugin_scaffold_discover_and_theme_override() {
        let tmp = std::env::temp_dir().join(format!(
            "rust_ai_ide_plugins_test_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let manifest_path = PluginRegistry::scaffold_sample_plugin(&tmp).unwrap();
        assert!(manifest_path.is_file());

        let mut reg = PluginRegistry::discover(vec![tmp.clone()], &[]);
        assert!(reg.plugins.iter().any(|p| p.id == "community.midnight-islands"));
        let themed = reg.apply_custom_theme("midnight-islands").unwrap();
        assert_eq!(themed.editor_bg, 0x14171F);
        assert_eq!(themed.accent_blue, 0x528BFF);

        let enabled = reg.toggle_plugin("community.midnight-islands").unwrap();
        assert!(!enabled);
        assert!(reg.apply_custom_theme("midnight-islands").is_none());

        let _ = fs::remove_dir_all(&tmp);
    }
}

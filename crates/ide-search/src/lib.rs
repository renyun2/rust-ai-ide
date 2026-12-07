use anyhow::Result;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::sinks::UTF8;
use grep_searcher::SearcherBuilder;
use ide_core::{IdeAction, KeymapScheme, LanguageId};
use ide_syntax::{
    extract_file_definitions_with_path, extract_structure_symbols, find_symbol_definition,
    find_symbol_references_in_source, pascal_to_kebab, score_definition_for_context, HighlightSpan,
    SymbolDefKind, SymbolDefinition, SymbolKind, SymbolUsageContext,
};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentSearchHit {
    pub path: PathBuf,
    pub line_number: usize,
    pub line_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SearchEverywhereItem {
    File {
        name: String,
        relative_path: String,
        full_path: PathBuf,
    },
    Symbol {
        name: String,
        kind: SymbolKind,
        line: usize,
        relative_path: String,
        full_path: PathBuf,
        language: LanguageId,
    },
    Action {
        action: IdeAction,
        title: String,
        shortcut: String,
    },
    AgentCommand {
        agent_name: String,
        description: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedWorkspaceSymbol {
    pub name: String,
    pub name_lower: String,
    pub kind: SymbolKind,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSymbolLocation {
    pub path: PathBuf,
    pub relative_path: String,
    pub line_0: usize,
    pub col_0: usize,
    pub kind: Option<SymbolDefKind>,
    pub container: Option<String>,
    pub preview: String,
    #[serde(default)]
    pub preview_spans: Vec<HighlightSpan>,
    #[serde(default)]
    pub match_text: Option<String>,
    pub score: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceFileEntry {
    pub name: String,
    pub name_lower: String,
    pub relative_path: String,
    pub relative_path_lower: String,
    pub full_path: PathBuf,
    pub language: LanguageId,
    pub symbols: Vec<IndexedWorkspaceSymbol>,
    pub definitions: Vec<SymbolDefinition>,
}

const MAX_INDEXED_WORKSPACE_FILES: usize = 50_000;
const MAX_SYMBOL_INDEXED_FILES: usize = 4_000;
const MAX_SYMBOL_INDEX_FILE_BYTES: u64 = 3 * 1024 * 1024;

fn build_workspace_walker(root: &Path) -> ignore::Walk {
    WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                ".git"
                    | "target"
                    | "node_modules"
                    | ".venv"
                    | "venv"
                    | "__pycache__"
                    | "dist"
                    | "build"
                    | "out"
                    | ".next"
                    | ".nuxt"
                    | ".gradle"
                    | ".dart_tool"
                    | ".cache"
                    | ".turbo"
                    | "coverage"
            )
        })
        .build()
}

fn extract_indexed_symbols_and_defs_for_file(
    path: &Path,
    language: LanguageId,
) -> (Vec<IndexedWorkspaceSymbol>, Vec<SymbolDefinition>) {
    if !language.supports_symbol_indexing() {
        return (Vec::new(), Vec::new());
    }
    let Ok(meta) = fs::metadata(path) else {
        return (Vec::new(), Vec::new());
    };
    if meta.len() == 0 || meta.len() > MAX_SYMBOL_INDEX_FILE_BYTES {
        return (Vec::new(), Vec::new());
    }
    let Ok(source) = fs::read_to_string(path) else {
        return (Vec::new(), Vec::new());
    };
    let symbols = extract_structure_symbols(&source, language)
        .into_iter()
        .map(|s| IndexedWorkspaceSymbol {
            name_lower: s.name.to_ascii_lowercase(),
            name: s.name,
            kind: s.kind,
            line: s.line,
        })
        .collect();
    let definitions = extract_file_definitions_with_path(&source, language, Some(path));
    (symbols, definitions)
}

/// 解析前端/ES/Vue/Svelte/Astro 模块导入路径（支持 `./`、`../`、`@/`、`~/`、`#/` 与自动补全 `.vue`/`.svelte`/`.astro`/`.ts`/`.tsx`/`.js`/`.jsx`/`/index.*`）
pub fn resolve_es_module_specifier(
    workspace_root: &Path,
    from_file: &Path,
    specifier: &str,
) -> Option<PathBuf> {
    let spec = specifier.trim().trim_matches(['\'', '"', '`']).trim();
    if spec.is_empty() {
        return None;
    }
    // Strip query string / hash (e.g. `./icon.svg?raw`, `./comp.vue?url`)
    let clean_spec = spec.split(['?', '#']).next().unwrap_or(spec).trim();
    if clean_spec.is_empty() {
        return None;
    }

    let mut base_candidates: Vec<PathBuf> = Vec::new();
    if clean_spec.starts_with("./") || clean_spec.starts_with("../") || clean_spec == "." || clean_spec == ".." {
        if let Some(dir) = from_file.parent() {
            base_candidates.push(dir.join(clean_spec));
        }
    } else if let Some(rest) = clean_spec
        .strip_prefix("@/")
        .or_else(|| clean_spec.strip_prefix("~/"))
        .or_else(|| clean_spec.strip_prefix("#/"))
    {
        // Check nearest package/project ancestor's `src/` first (monorepo-friendly), then workspace_root/src, then workspace_root
        let mut cur = from_file.parent();
        while let Some(dir) = cur {
            let pkg_src = dir.join("src");
            if dir.join("package.json").is_file() || dir.join("tsconfig.json").is_file() || dir.join("vite.config.ts").is_file() || dir.join("vite.config.js").is_file() {
                if pkg_src.is_dir() {
                    base_candidates.push(pkg_src.join(rest));
                }
                base_candidates.push(dir.join(rest));
                break;
            }
            if paths_same_ci(dir, workspace_root) {
                break;
            }
            cur = dir.parent();
        }
        base_candidates.push(workspace_root.join("src").join(rest));
        base_candidates.push(workspace_root.join(rest));
    } else if let Some(rest) = clean_spec.strip_prefix('/') {
        base_candidates.push(workspace_root.join("src").join(rest));
        base_candidates.push(workspace_root.join(rest));
    } else {
        return None;
    }

    const EXTS: &[&str] = &[
        "vue", "svelte", "astro", "ts", "tsx", "mts", "js", "jsx", "mjs", "cjs", "json", "css",
        "scss",
    ];
    const INDEX_FILES: &[&str] = &[
        "index.ts",
        "index.tsx",
        "index.js",
        "index.jsx",
        "index.vue",
        "index.svelte",
        "index.astro",
    ];

    for base in base_candidates {
        if base.is_file() {
            return Some(base);
        }
        if base.extension().is_none() {
            for ext in EXTS {
                let mut p = base.clone().into_os_string();
                p.push(".");
                p.push(ext);
                let pb = PathBuf::from(p);
                if pb.is_file() {
                    return Some(pb);
                }
            }
        }
        if base.is_dir() {
            for idx in INDEX_FILES {
                let pb = base.join(idx);
                if pb.is_file() {
                    return Some(pb);
                }
            }
        }
    }
    None
}

/// 一次性扫描工作区文件路径与多语言符号大纲并建立内存索引，供 Search Everywhere、Go to Declaration 与 Find in Files 秒级复用
pub fn index_workspace_files(root: &Path) -> Vec<WorkspaceFileEntry> {
    let mut files = Vec::new();
    let mut symbol_indexed_count = 0usize;

    for entry in build_workspace_walker(root).flatten() {
        if files.len() >= MAX_INDEXED_WORKSPACE_FILES {
            break;
        }
        if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string();
        let name_lower = name.to_ascii_lowercase();
        let relative_path_lower = rel.to_ascii_lowercase();
        let language = LanguageId::from_path(path);
        let (symbols, definitions) = if symbol_indexed_count < MAX_SYMBOL_INDEXED_FILES
            && language.supports_symbol_indexing()
        {
            let (syms, defs) = extract_indexed_symbols_and_defs_for_file(path, language);
            if !syms.is_empty() || !defs.is_empty() {
                symbol_indexed_count += 1;
            }
            (syms, defs)
        } else {
            (Vec::new(), Vec::new())
        };

        files.push(WorkspaceFileEntry {
            name,
            name_lower,
            relative_path: rel,
            relative_path_lower,
            full_path: path.to_path_buf(),
            language,
            symbols,
            definitions,
        });
    }
    files.shrink_to_fit();
    files
}

fn paths_same_ci(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    a.to_string_lossy()
        .replace('\\', "/")
        .eq_ignore_ascii_case(&b.to_string_lossy().replace('\\', "/"))
}

/// 基于上下文与内存符号索引查找所有候选声明（含字段、枚举变体、方法、类型别名、模块、宏）并按相关性降序排序
pub fn find_workspace_symbol_definitions(
    files: &[WorkspaceFileEntry],
    ctx: &SymbolUsageContext,
    import_hints: &[String],
    active_path: Option<&Path>,
    active_lang: Option<LanguageId>,
) -> Vec<WorkspaceSymbolLocation> {
    let target = ctx.symbol.trim();
    if target.is_empty() {
        return Vec::new();
    }
    let mut results = Vec::new();
    for file in files {
        let same_file = active_path.is_some_and(|p| paths_same_ci(p, &file.full_path));
        if same_file {
            // Active buffer is checked directly from live in-memory buffer by caller
            continue;
        }
        let same_lang = active_lang.is_some_and(|l| l.is_same_ecosystem(file.language));
        for def in &file.definitions {
            if def.name == target {
                let score = score_definition_for_context(
                    def,
                    ctx,
                    import_hints,
                    &file.relative_path,
                    false,
                    same_lang,
                );
                results.push(WorkspaceSymbolLocation {
                    path: file.full_path.clone(),
                    relative_path: file.relative_path.clone(),
                    line_0: def.line_0,
                    col_0: def.col_0,
                    kind: Some(def.kind),
                    container: def.container.clone(),
                    preview: def.signature.clone(),
                    preview_spans: Vec::new(),
                    match_text: None,
                    score,
                });
            }
        }
    }
    results.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.relative_path.cmp(&b.relative_path))
            .then_with(|| a.line_0.cmp(&b.line_0))
    });
    results
}

/// 当工作区内存索引尚未构建完成时，按全词边界快速筛选源码文件并抽取匹配的上下文符号定义
pub fn find_workspace_symbol_definitions_uncached(
    root: &Path,
    ctx: &SymbolUsageContext,
    import_hints: &[String],
    active_path: Option<&Path>,
    active_lang: Option<LanguageId>,
) -> Vec<WorkspaceSymbolLocation> {
    let target = ctx.symbol.trim();
    if target.is_empty() {
        return Vec::new();
    }
    let pattern = format!(r"\b{}\b", escape_regex_literal(target));
    let Ok(matcher) = RegexMatcherBuilder::new().build(&pattern) else {
        return Vec::new();
    };
    let mut searcher = SearcherBuilder::new().line_number(true).build();
    let mut candidate_files: Vec<PathBuf> = Vec::new();
    for entry in build_workspace_walker(root).flatten() {
        if candidate_files.len() >= 64 {
            break;
        }
        if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
            continue;
        }
        let path = entry.path();
        if active_path.is_some_and(|p| paths_same_ci(p, path)) {
            continue;
        }
        let lang = LanguageId::from_path(path);
        if !lang.supports_symbol_indexing() {
            continue;
        }
        if active_lang.is_some_and(|al| al.is_code_language()) && !lang.is_code_language() {
            continue;
        }
        // For Vue/Svelte/Astro SFCs, filename stem itself may match component name even if body doesn't contain it
        let sfc_name_match = lang.is_component_sfc()
            && ide_syntax::component_name_from_path(path).as_deref() == Some(target);
        let mut matched = sfc_name_match;
        if !matched {
            let _ = searcher.search_path(
                &matcher,
                path,
                UTF8(|_, _| {
                    matched = true;
                    Ok(false)
                }),
            );
        }
        if matched {
            candidate_files.push(path.to_path_buf());
        }
    }

    let mut results = Vec::new();
    for path in candidate_files {
        let lang = LanguageId::from_path(&path);
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .to_string();
        let same_lang = active_lang.is_some_and(|l| l.is_same_ecosystem(lang));
        for def in extract_file_definitions_with_path(&content, lang, Some(&path)) {
            if def.name == target {
                let score = score_definition_for_context(
                    &def,
                    ctx,
                    import_hints,
                    &rel,
                    false,
                    same_lang,
                );
                results.push(WorkspaceSymbolLocation {
                    path: path.clone(),
                    relative_path: rel.clone(),
                    line_0: def.line_0,
                    col_0: def.col_0,
                    kind: Some(def.kind),
                    container: def.container.clone(),
                    preview: def.signature,
                    preview_spans: Vec::new(),
                    match_text: None,
                    score,
                });
            }
        }
    }
    results.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.relative_path.cmp(&b.relative_path))
            .then_with(|| a.line_0.cmp(&b.line_0))
    });
    results
}

/// 基于语法词法分析的全工作区符号引用检索（排除注释、字符串与子串误匹配，而非普通全文搜索）
pub fn find_workspace_symbol_references(
    root: &Path,
    indexed_files: Option<&[WorkspaceFileEntry]>,
    symbol: &str,
    active_path: Option<&Path>,
    preferred_lang: Option<LanguageId>,
    open_buffers: &[(PathBuf, LanguageId, String)],
    exclude_pos: Option<(&Path, usize, usize)>,
    max_hits: usize,
) -> Vec<WorkspaceSymbolLocation> {
    let target = symbol.trim();
    if target.is_empty() || max_hits == 0 {
        return Vec::new();
    }

    let mut results = Vec::new();
    let mut visited_paths: HashSet<String> = HashSet::new();

    // 1. Scan open in-memory buffers first (active file prioritized)
    let mut open_ordered: Vec<&(PathBuf, LanguageId, String)> = open_buffers.iter().collect();
    open_ordered.sort_by_key(|(p, _, _)| {
        if active_path.is_some_and(|ap| paths_same_ci(ap, p)) {
            0usize
        } else {
            1usize
        }
    });
    for (path, lang, text) in open_ordered {
        let norm_key = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
        visited_paths.insert(norm_key);
        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string();
        let excl = exclude_pos
            .filter(|(ep, _, _)| paths_same_ci(ep, path))
            .map(|(_, l, c)| (l, c));
        let remaining = max_hits.saturating_sub(results.len());
        if remaining == 0 {
            break;
        }
        for hit in find_symbol_references_in_source(text, *lang, target, None, excl, remaining) {
            let is_active = active_path.is_some_and(|ap| paths_same_ci(ap, path));
            let same_lang = preferred_lang.is_some_and(|l| l.is_same_ecosystem(*lang));
            let score = if is_active { 300 } else { 100 } + if same_lang { 50 } else { 0 };
            results.push(WorkspaceSymbolLocation {
                path: path.clone(),
                relative_path: rel.clone(),
                line_0: hit.line_0,
                col_0: hit.col_0,
                kind: None,
                container: None,
                preview: hit.line_preview,
                preview_spans: hit.line_spans,
                match_text: Some(hit.match_text),
                score,
            });
        }
    }

    if results.len() >= max_hits {
        return results;
    }

    // 2. Shortlist disk files with whole-word regex (including kebab-case Vue/Svelte/Astro tag/prop form), then filter through lexer
    let web_ecosystem = preferred_lang.is_some_and(|l| {
        matches!(
            l,
            LanguageId::Vue
                | LanguageId::Svelte
                | LanguageId::Astro
                | LanguageId::Html
                | LanguageId::TypeScript
                | LanguageId::JavaScript
        )
    });
    let pattern = if web_ecosystem {
        if let Some(kebab) = pascal_to_kebab(target) {
            format!(
                r"\b(?:{}|{})\b",
                escape_regex_literal(target),
                escape_regex_literal(&kebab)
            )
        } else {
            format!(r"\b{}\b", escape_regex_literal(target))
        }
    } else {
        format!(r"\b{}\b", escape_regex_literal(target))
    };
    let Ok(matcher) = RegexMatcherBuilder::new().build(&pattern) else {
        return results;
    };
    let mut searcher = SearcherBuilder::new().line_number(true).build();
    let mut candidate_paths: Vec<(PathBuf, String, LanguageId)> = Vec::new();
    let prefer_code_only = preferred_lang.is_some_and(|l| l.is_code_language());

    if let Some(files) = indexed_files {
        // Scan same-ecosystem files before other files so unrelated files never exhaust the candidate cap
        let mut ordered_files: Vec<&WorkspaceFileEntry> = files
            .iter()
            .filter(|f| {
                f.language.supports_symbol_indexing()
                    && (!prefer_code_only || f.language.is_code_language())
            })
            .collect();
        ordered_files.sort_by_key(|f| {
            let eco_rank = if preferred_lang.is_some_and(|l| l == f.language) {
                0usize
            } else if preferred_lang.is_some_and(|l| l.is_same_ecosystem(f.language)) {
                1usize
            } else {
                2usize
            };
            (eco_rank, &f.relative_path)
        });
        for f in ordered_files {
            let norm_key = f
                .full_path
                .to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase();
            if visited_paths.contains(&norm_key) {
                continue;
            }
            let mut matched = false;
            let _ = searcher.search_path(
                &matcher,
                &f.full_path,
                UTF8(|_, _| {
                    matched = true;
                    Ok(false)
                }),
            );
            if matched {
                candidate_paths.push((f.full_path.clone(), f.relative_path.clone(), f.language));
                if candidate_paths.len() >= 160 {
                    break;
                }
            }
        }
    } else {
        for entry in build_workspace_walker(root).flatten() {
            if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                continue;
            }
            let path = entry.path();
            let lang = LanguageId::from_path(path);
            if !lang.supports_symbol_indexing() || (prefer_code_only && !lang.is_code_language()) {
                continue;
            }
            let norm_key = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
            if visited_paths.contains(&norm_key) {
                continue;
            }
            let mut matched = false;
            let _ = searcher.search_path(
                &matcher,
                path,
                UTF8(|_, _| {
                    matched = true;
                    Ok(false)
                }),
            );
            if matched {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .to_string();
                candidate_paths.push((path.to_path_buf(), rel, lang));
                if candidate_paths.len() >= 160 {
                    break;
                }
            }
        }
    }

    // Prefer same-language / same-ecosystem files first
    candidate_paths.sort_by_key(|(_, rel, lang)| {
        let lang_rank = if preferred_lang.is_some_and(|l| l == *lang) {
            0usize
        } else if preferred_lang.is_some_and(|l| l.is_same_ecosystem(*lang)) {
            1usize
        } else {
            2usize
        };
        (lang_rank, rel.clone())
    });

    for (path, rel, lang) in candidate_paths {
        let remaining = max_hits.saturating_sub(results.len());
        if remaining == 0 {
            break;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let excl = exclude_pos
            .filter(|(ep, _, _)| paths_same_ci(ep, &path))
            .map(|(_, l, c)| (l, c));
        for hit in find_symbol_references_in_source(&content, lang, target, None, excl, remaining) {
            let same_eco = preferred_lang.is_some_and(|l| l.is_same_ecosystem(lang));
            results.push(WorkspaceSymbolLocation {
                path: path.clone(),
                relative_path: rel.clone(),
                line_0: hit.line_0,
                col_0: hit.col_0,
                kind: None,
                container: None,
                preview: hit.line_preview,
                preview_spans: hit.line_spans,
                match_text: Some(hit.match_text),
                score: if same_eco { 150 } else { 100 },
            });
        }
    }

    results.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.relative_path.cmp(&b.relative_path))
            .then_with(|| a.line_0.cmp(&b.line_0))
            .then_with(|| a.col_0.cmp(&b.col_0))
    });
    results
}

fn escape_regex_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(
            c,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// 基于内存工作区符号索引在跨文件中秒级定位符号声明位置，返回 `(file_path, 0-based line, 0-based col)`
pub fn find_workspace_symbol_definition(
    files: &[WorkspaceFileEntry],
    symbol: &str,
    exclude_path: Option<&Path>,
    preferred_lang: Option<LanguageId>,
) -> Option<(PathBuf, usize, usize)> {
    let target = symbol.trim();
    if target.is_empty() {
        return None;
    }

    let mut best_hit: Option<(i32, &PathBuf, LanguageId, usize)> = None;
    for file in files {
        if exclude_path.is_some_and(|ex| ex == file.full_path) {
            continue;
        }
        for sym in &file.symbols {
            if sym.name == target || sym.name.trim_start_matches('#') == target {
                let mut score = 100;
                if preferred_lang.is_some_and(|l| l == file.language) {
                    score += 50;
                }
                if matches!(
                    sym.kind,
                    SymbolKind::Struct
                        | SymbolKind::Class
                        | SymbolKind::Enum
                        | SymbolKind::Trait
                        | SymbolKind::Interface
                        | SymbolKind::Function
                ) {
                    score += 20;
                }
                if best_hit.as_ref().is_none_or(|(best_s, ..)| score > *best_s) {
                    best_hit = Some((score, &file.full_path, file.language, sym.line));
                }
            }
        }
    }

    if let Some((_, path, lang, line_idx)) = best_hit {
        let col = fs::read_to_string(path)
            .ok()
            .and_then(|src| {
                src.lines()
                    .nth(line_idx)
                    .and_then(|l| l.find(target).map(|b| l[..b].chars().count()))
                    .or_else(|| find_symbol_definition(&src, lang, target).map(|(_, c)| c))
            })
            .unwrap_or(0);
        return Some((path.clone(), line_idx, col));
    }

    None
}

/// 基于 Ripgrep (`grep-searcher` + `ignore`) 的全局代码搜索 (Find in Path)
pub fn find_in_files(root: &Path, pattern: &str, max_hits: usize) -> Result<Vec<ContentSearchHit>> {
    if pattern.trim().is_empty() {
        return Ok(Vec::new());
    }

    let matcher = RegexMatcherBuilder::new()
        .case_smart(true)
        .fixed_strings(true)
        .build(pattern)?;

    let mut searcher = SearcherBuilder::new().line_number(true).build();
    let mut hits = Vec::new();

    for entry in build_workspace_walker(root).flatten() {
        if hits.len() >= max_hits {
            break;
        }
        if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
            continue;
        }
        let path = entry.path().to_path_buf();
        let _ = searcher.search_path(
            &matcher,
            &path,
            UTF8(|line_num, line| {
                if hits.len() < max_hits {
                    hits.push(ContentSearchHit {
                        path: path.clone(),
                        line_number: line_num as usize,
                        line_text: line.trim_end().to_string(),
                    });
                }
                Ok(hits.len() < max_hits)
            }),
        );
    }

    Ok(hits)
}

/// 基于内存文件索引的快速内容搜索，避免每次击键重复遍历目录树
pub fn find_in_files_indexed(
    files: &[WorkspaceFileEntry],
    pattern: &str,
    max_hits: usize,
) -> Result<Vec<ContentSearchHit>> {
    if pattern.trim().is_empty() {
        return Ok(Vec::new());
    }

    let matcher = RegexMatcherBuilder::new()
        .case_smart(true)
        .fixed_strings(true)
        .build(pattern)?;

    let mut searcher = SearcherBuilder::new().line_number(true).build();
    let mut hits = Vec::new();

    for file in files {
        if hits.len() >= max_hits {
            break;
        }
        let path = &file.full_path;
        let _ = searcher.search_path(
            &matcher,
            path,
            UTF8(|line_num, line| {
                if hits.len() < max_hits {
                    hits.push(ContentSearchHit {
                        path: path.clone(),
                        line_number: line_num as usize,
                        line_text: line.trim_end().to_string(),
                    });
                }
                Ok(hits.len() < max_hits)
            }),
        );
    }

    Ok(hits)
}

fn push_actions_and_agents(
    q: &str,
    max_results: usize,
    keymap: KeymapScheme,
    items: &mut Vec<SearchEverywhereItem>,
) {
    // 1. 匹配 IDE Actions
    let actions = [
        IdeAction::RunActiveConfig,
        IdeAction::RunCurrentFile,
        IdeAction::DebugActiveConfig,
        IdeAction::CheckMobileDevicesAndSdk,
        IdeAction::ToggleBreakpoint,
        IdeAction::SaveActiveFile,
        IdeAction::ToggleProjectWindow,
        IdeAction::ToggleCommitWindow,
        IdeAction::ToggleStructureWindow,
        IdeAction::ToggleAgentHubWindow,
        IdeAction::ToggleTerminalWindow,
    ];

    for action in actions {
        if items.len() >= max_results {
            return;
        }
        let title = action.title();
        if q.is_empty() || title.to_ascii_lowercase().contains(q) {
            items.push(SearchEverywhereItem::Action {
                action,
                title: title.to_string(),
                shortcut: action.shortcut_label_for(keymap).to_string(),
            });
        }
    }

    // 2. 匹配 Multi-Agent 快捷入口
    let agents = [
        ("Google Antigravity (ACP)", "Switch to Antigravity ACP Agent Session"),
        ("Claude Code CLI", "Invoke local Claude Code Agent (claude.cmd)"),
        ("OpenAI Codex CLI", "Invoke local OpenAI Codex Agent (codex.cmd)"),
    ];
    for (name, desc) in agents {
        if items.len() >= max_results {
            return;
        }
        if q.is_empty()
            || name.to_ascii_lowercase().contains(q)
            || desc.to_ascii_lowercase().contains(q)
        {
            items.push(SearchEverywhereItem::AgentCommand {
                agent_name: name.to_string(),
                description: desc.to_string(),
            });
        }
    }
}

/// 基于内存文件与符号索引执行零磁盘 IO 的 Search Everywhere 检索 (<0.1ms)
pub fn search_everywhere_indexed(
    files: &[WorkspaceFileEntry],
    query: &str,
    max_results: usize,
) -> Vec<SearchEverywhereItem> {
    search_everywhere_indexed_with_keymap(files, query, max_results, KeymapScheme::IntelliJIdea)
}

/// 支持按当前快捷键方案渲染动作快捷键标签的 Search Everywhere 检索
pub fn search_everywhere_indexed_with_keymap(
    files: &[WorkspaceFileEntry],
    query: &str,
    max_results: usize,
    keymap: KeymapScheme,
) -> Vec<SearchEverywhereItem> {
    let q = query.trim().to_ascii_lowercase();
    let mut items = Vec::with_capacity(max_results);
    push_actions_and_agents(&q, max_results, keymap, &mut items);

    for file in files {
        if items.len() >= max_results {
            break;
        }
        if q.is_empty() || file.name_lower.contains(&q) || file.relative_path_lower.contains(&q) {
            items.push(SearchEverywhereItem::File {
                name: file.name.clone(),
                relative_path: file.relative_path.clone(),
                full_path: file.full_path.clone(),
            });
        }
    }

    // 当用户输入查询词时，同步检索全工作区已索引的代码符号（类、结构体、函数、接口、枚举、常量）
    if !q.is_empty() && items.len() < max_results {
        let mut symbol_matches: Vec<(i32, SearchEverywhereItem)> = Vec::new();
        for file in files {
            for sym in &file.symbols {
                if sym.name_lower.contains(&q) {
                    let score = if sym.name_lower == q {
                        300
                    } else if sym.name_lower.starts_with(&q) {
                        200
                    } else {
                        100
                    };
                    symbol_matches.push((
                        score,
                        SearchEverywhereItem::Symbol {
                            name: sym.name.clone(),
                            kind: sym.kind,
                            line: sym.line + 1,
                            relative_path: file.relative_path.clone(),
                            full_path: file.full_path.clone(),
                            language: file.language,
                        },
                    ));
                }
            }
        }
        symbol_matches.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, item) in symbol_matches {
            if items.len() >= max_results {
                break;
            }
            items.push(item);
        }
    }

    items
}

/// IDEA 标志性的 Search Everywhere (双击 Shift) 综合检索：同时检索文件、符号、IDE Action 与 Agent 快捷指令
pub fn search_everywhere(root: &Path, query: &str, max_results: usize) -> Vec<SearchEverywhereItem> {
    let indexed = index_workspace_files(root);
    search_everywhere_indexed(&indexed, query, max_results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_indexed_search_everywhere_and_find_in_files() {
        let tmp = std::env::temp_dir().join("rust_ai_ide_search_index_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::write(
            tmp.join("src/demo.rs"),
            "pub fn fast_search_symbol() -> usize { 42 }\n",
        )
        .unwrap();

        let files = index_workspace_files(&tmp);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].symbols.len(), 1);
        assert_eq!(files[0].symbols[0].name, "fast_search_symbol");

        let se = search_everywhere_indexed(&files, "demo", 10);
        assert!(se
            .iter()
            .any(|item| matches!(item, SearchEverywhereItem::File { name, .. } if name == "demo.rs")));

        let sym_se = search_everywhere_indexed(&files, "fast_search", 10);
        assert!(sym_se.iter().any(|item| matches!(
            item,
            SearchEverywhereItem::Symbol { name, line: 1, .. } if name == "fast_search_symbol"
        )));

        let def = find_workspace_symbol_definition(&files, "fast_search_symbol", None, Some(LanguageId::Rust));
        assert!(def.is_some());

        let hits = find_in_files_indexed(&files, "fast_search_symbol", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line_number, 1);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_context_ranked_definitions_and_lexed_references() {
        let tmp = std::env::temp_dir().join("rust_ai_ide_search_nav_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        let a_path = tmp.join("src/alpha.rs");
        let b_path = tmp.join("src/beta.rs");
        let main_path = tmp.join("src/main.rs");
        fs::write(
            &a_path,
            "pub struct Alpha {\n    pub label: String,\n}\nimpl Alpha {\n    pub fn run(&self) {}\n}\n",
        )
        .unwrap();
        fs::write(
            &b_path,
            "pub struct Beta {\n    pub label: String,\n}\nimpl Beta {\n    pub fn run(&self) {}\n}\n",
        )
        .unwrap();
        let main_src = "use crate::beta::Beta;\nfn call(b: &Beta) {\n    // Beta::run in comment\n    let s = \"Beta::run\";\n    Beta::run(b);\n}\n";
        fs::write(&main_path, main_src).unwrap();

        let files = index_workspace_files(&tmp);
        let call_line = main_src.lines().position(|l| l.contains("Beta::run(b)")).unwrap();
        let run_col = main_src.lines().nth(call_line).unwrap().find("run").unwrap();
        let ctx = ide_syntax::analyze_symbol_usage_context(main_src, LanguageId::Rust, call_line, run_col).unwrap();
        let hints = ide_syntax::extract_import_hints(main_src, LanguageId::Rust, "Beta");
        let defs = find_workspace_symbol_definitions(&files, &ctx, &hints, Some(&main_path), Some(LanguageId::Rust));
        assert!(defs.len() >= 2);
        // `Beta::run` MUST outrank `Alpha::run`!
        assert_eq!(defs[0].container.as_deref(), Some("Beta"));
        assert!(defs[0].score > defs[1].score);

        // References for `Beta` skip comments and strings
        let refs = find_workspace_symbol_references(
            &tmp,
            Some(&files),
            "Beta",
            Some(&b_path),
            Some(LanguageId::Rust),
            &[(main_path.clone(), LanguageId::Rust, main_src.to_string())],
            Some((&b_path, 0, 11)),
            50,
        );
        // Matches: `use crate::beta::Beta`, `b: &Beta`, `Beta::run(b)`, `impl Beta` (in beta.rs) -> excludes comment & string & struct Beta decl
        assert!(!refs.iter().any(|r| r.preview.contains("in comment")));
        assert!(!refs.iter().any(|r| r.preview.contains("\"Beta::run\"")));
        assert!(refs.iter().any(|r| r.preview.contains("Beta::run(b)")));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_vue_cross_file_references_and_module_resolution() {
        let tmp = std::env::temp_dir().join("rust_ai_ide_vue_search_nav_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src/components")).unwrap();
        fs::create_dir_all(tmp.join("src/utils")).unwrap();

        let format_ts = tmp.join("src/utils/format.ts");
        let card_vue = tmp.join("src/components/UserCard.vue");
        let app_vue = tmp.join("src/App.vue");
        let lock_json = tmp.join("package-lock.json");

        fs::write(
            &format_ts,
            "export function formatTitle(raw: string): string {\n  return raw.trim()\n}\n",
        )
        .unwrap();
        fs::write(
            &card_vue,
            "<template>\n  <div>{{ title }}</div>\n</template>\n<script setup lang=\"ts\">\ndefineProps<{ title: string }>()\n</script>\n",
        )
        .unwrap();
        fs::write(
            &app_vue,
            "<template>\n  <UserCard :title=\"title\" />\n  <user-card :title=\"formatTitle('hi')\" />\n</template>\n<script setup lang=\"ts\">\nimport UserCard from './components/UserCard.vue'\nimport { formatTitle } from '@/utils/format'\nconst title = formatTitle('hello')\n</script>\n",
        )
        .unwrap();
        fs::write(&lock_json, "{ \"formatTitle\": \"noise\", \"UserCard\": \"noise\" }\n").unwrap();

        // Module specifier resolution (`./` and `@/` alias with extension inference)
        assert_eq!(
            resolve_es_module_specifier(&tmp, &app_vue, "./components/UserCard.vue").as_deref(),
            Some(card_vue.as_path())
        );
        assert_eq!(
            resolve_es_module_specifier(&tmp, &app_vue, "@/utils/format").as_deref(),
            Some(format_ts.as_path())
        );

        let files = index_workspace_files(&tmp);
        // `UserCard.vue` automatically exposes component definition `UserCard`
        assert!(files
            .iter()
            .find(|f| f.name == "UserCard.vue")
            .unwrap()
            .definitions
            .iter()
            .any(|d| d.name == "UserCard" && d.kind == SymbolDefKind::Class));

        // Cross-file references from TS (`format.ts`) into Vue (`App.vue`), skipping `package-lock.json`
        let fmt_refs = find_workspace_symbol_references(
            &tmp,
            Some(&files),
            "formatTitle",
            Some(&format_ts),
            Some(LanguageId::TypeScript),
            &[],
            Some((&format_ts, 0, 16)),
            50,
        );
        assert_eq!(fmt_refs.len(), 3);
        assert!(fmt_refs.iter().all(|r| r.relative_path.ends_with("App.vue")));
        assert!(fmt_refs.iter().all(|r| !r.preview_spans.is_empty()));

        // Cross-file references for Vue component `UserCard` include BOTH `<UserCard>` AND `<user-card>`!
        let card_refs = find_workspace_symbol_references(
            &tmp,
            Some(&files),
            "UserCard",
            Some(&card_vue),
            Some(LanguageId::Vue),
            &[],
            None,
            50,
        );
        assert_eq!(card_refs.len(), 3);
        assert!(card_refs.iter().any(|r| r.match_text.as_deref() == Some("user-card")));
        assert!(card_refs.iter().any(|r| r.match_text.as_deref() == Some("UserCard")));

        let _ = fs::remove_dir_all(&tmp);
    }
}

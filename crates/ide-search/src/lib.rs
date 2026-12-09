use anyhow::Result;
use globset::{Glob, GlobSet, GlobSetBuilder};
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
use regex::{NoExpand, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentSearchHit {
    pub path: PathBuf,
    pub line_number: usize,
    pub line_text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchInFilesOptions {
    pub case_sensitive: bool,
    pub use_regex: bool,
    pub whole_word: bool,
    pub file_glob: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceInFilesSummary {
    pub files_matched: usize,
    pub files_modified: usize,
    pub total_replacements: usize,
    pub modified_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TodoTag {
    Todo,
    Fixme,
    Hack,
    Bug,
    Note,
}

impl TodoTag {
    pub fn badge(&self) -> &'static str {
        match self {
            Self::Todo => "TODO",
            Self::Fixme => "FIXME",
            Self::Hack => "HACK",
            Self::Bug => "BUG",
            Self::Note => "NOTE",
        }
    }

    pub fn all() -> &'static [Self] {
        &[Self::Todo, Self::Fixme, Self::Hack, Self::Bug, Self::Note]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub path: PathBuf,
    pub relative_path: String,
    pub line_0: usize,
    pub tag: TodoTag,
    pub text: String,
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
const MAX_SYMBOL_INDEX_FILE_BYTES: u64 = 512 * 1024;
const MAX_DTS_SYMBOL_FILE_BYTES: u64 = 64 * 1024;
const MAX_NON_CODE_SYMBOL_FILE_BYTES: u64 = 128 * 1024;
const MAX_SYMBOLS_PER_CODE_FILE: usize = 256;
const MAX_DEFS_PER_CODE_FILE: usize = 256;
const MAX_SYMBOLS_PER_NON_CODE_FILE: usize = 64;
const MAX_TOTAL_INDEXED_SYMBOLS: usize = 60_000;
const MAX_TOTAL_INDEXED_DEFINITIONS: usize = 60_000;
const MAX_TEXT_SCAN_FILE_BYTES: u64 = 5 * 1024 * 1024;

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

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
                    | ".output"
                    | ".vite"
                    | ".vitepress"
                    | ".pnpm-store"
                    | ".yarn"
                    | ".pnp"
                    | ".parcel-cache"
                    | ".svelte-kit"
                    | ".astro"
                    | ".angular"
                    | ".umi"
                    | ".dumi"
                    | ".webpack"
                    | ".nx"
                    | ".nitro"
                    | ".vercel"
                    | ".netlify"
                    | ".expo"
                    | ".gradle"
                    | ".dart_tool"
                    | ".cache"
                    | ".turbo"
                    | "coverage"
                    | "storybook-static"
                    | ".storybook-static"
                    | "unpackage"
                    | "miniprogram_npm"
                    | "bower_components"
                    | "jspm_packages"
                    | "vendor"
                    | ".idea"
            )
        })
        .build()
}

fn is_skipped_symbol_file_name(name_lower: &str) -> bool {
    matches!(
        name_lower,
        "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lock"
            | "bun.lockb"
            | "cargo.lock"
            | "composer.lock"
            | "poetry.lock"
            | "gemfile.lock"
            | "npm-shrinkwrap.json"
    ) || name_lower.ends_with(".min.js")
        || name_lower.ends_with(".min.mjs")
        || name_lower.ends_with(".min.cjs")
        || name_lower.ends_with(".min.css")
        || name_lower.ends_with(".bundle.js")
        || name_lower.ends_with(".chunk.js")
        || name_lower.ends_with(".js.map")
        || name_lower.ends_with(".css.map")
        || name_lower.ends_with(".d.ts.map")
        || name_lower.ends_with(".svg")
        || name_lower.ends_with(".snap")
}

fn looks_minified_source(source: &str) -> bool {
    if source.len() < 8 * 1024 {
        return false;
    }
    let sample_len = source.len().min(4096);
    let sample = &source.as_bytes()[..sample_len];
    let newlines = sample.iter().filter(|&&b| b == b'\n').count();
    newlines < 4
}

fn read_file_into_scratch(path: &Path, max_bytes: u64, buf: &mut String) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if meta.len() == 0 || meta.len() > max_bytes {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    buf.clear();
    if file.read_to_string(buf).is_err() {
        buf.clear();
        return false;
    }
    if buf.as_bytes().contains(&0) {
        buf.clear();
        return false;
    }
    true
}

fn extract_indexed_symbols_and_defs_for_file(
    path: &Path,
    name_lower: &str,
    language: LanguageId,
    allow_symbols: bool,
    allow_defs: bool,
    read_buf: &mut String,
) -> (Vec<IndexedWorkspaceSymbol>, Vec<SymbolDefinition>) {
    if !language.supports_symbol_indexing()
        || (!allow_symbols && !allow_defs)
        || is_skipped_symbol_file_name(name_lower)
    {
        return (Vec::new(), Vec::new());
    }
    let is_code = language.is_code_language();
    let max_bytes = if name_lower.ends_with(".d.ts") {
        MAX_DTS_SYMBOL_FILE_BYTES
    } else if is_code {
        MAX_SYMBOL_INDEX_FILE_BYTES
    } else {
        MAX_NON_CODE_SYMBOL_FILE_BYTES
    };
    if !read_file_into_scratch(path, max_bytes, read_buf) {
        return (Vec::new(), Vec::new());
    }
    if looks_minified_source(read_buf) {
        return (Vec::new(), Vec::new());
    }

    let sym_cap = if is_code {
        MAX_SYMBOLS_PER_CODE_FILE
    } else {
        MAX_SYMBOLS_PER_NON_CODE_FILE
    };
    let mut symbols: Vec<IndexedWorkspaceSymbol> = if allow_symbols {
        extract_structure_symbols(read_buf, language)
            .into_iter()
            .take(sym_cap)
            .map(|s| IndexedWorkspaceSymbol {
                name_lower: s.name.to_ascii_lowercase(),
                name: s.name,
                kind: s.kind,
                line: s.line,
            })
            .collect()
    } else {
        Vec::new()
    };
    symbols.shrink_to_fit();

    let mut definitions = if is_code && allow_defs {
        let mut defs = extract_file_definitions_with_path(read_buf, language, Some(path));
        defs.truncate(MAX_DEFS_PER_CODE_FILE);
        defs
    } else {
        Vec::new()
    };
    definitions.shrink_to_fit();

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
    let mut total_symbols = 0usize;
    let mut total_defs = 0usize;
    let mut read_buf = String::with_capacity(32 * 1024);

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
        let allow_symbols = total_symbols < MAX_TOTAL_INDEXED_SYMBOLS;
        let allow_defs = total_defs < MAX_TOTAL_INDEXED_DEFINITIONS;
        let (symbols, definitions) = if symbol_indexed_count < MAX_SYMBOL_INDEXED_FILES
            && language.supports_symbol_indexing()
            && (allow_symbols || allow_defs)
        {
            let (syms, defs) = extract_indexed_symbols_and_defs_for_file(
                path,
                &name_lower,
                language,
                allow_symbols,
                allow_defs,
                &mut read_buf,
            );
            if !syms.is_empty() || !defs.is_empty() {
                symbol_indexed_count += 1;
                total_symbols += syms.len();
                total_defs += defs.len();
            }
            if read_buf.capacity() > 128 * 1024 {
                read_buf = String::with_capacity(32 * 1024);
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

fn normalize_path_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").to_ascii_lowercase()
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{stripped}"));
            }
            if let Some(stripped) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(stripped);
            }
        }
    }
    path
}

/// String keys that identify one file across slash style, case, `\\?\`, and symlink aliases
/// such as macOS `/var` → `/private/var`.
fn path_identity_keys(path: &Path) -> Vec<String> {
    let mut keys = vec![normalize_path_key(path)];
    if let Ok(canon) = std::fs::canonicalize(path) {
        let key = normalize_path_key(&strip_verbatim_prefix(canon));
        if !keys.iter().any(|existing| existing == &key) {
            keys.push(key);
        }
    }
    keys
}

fn paths_same_ci(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let a_keys = path_identity_keys(a);
    let b_keys = path_identity_keys(b);
    a_keys.iter().any(|key| b_keys.iter().any(|other| key == other))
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
    let mut walked_files = 0usize;
    for entry in build_workspace_walker(root).flatten() {
        if candidate_files.len() >= 48 || walked_files >= 2_500 {
            break;
        }
        if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
            continue;
        }
        walked_files += 1;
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
        let name_lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if is_skipped_symbol_file_name(&name_lower) {
            continue;
        }
        if fs::metadata(path).is_ok_and(|m| m.len() > MAX_SYMBOL_INDEX_FILE_BYTES) {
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
    let mut read_buf = String::with_capacity(32 * 1024);
    for path in candidate_files {
        let lang = LanguageId::from_path(&path);
        if !read_file_into_scratch(&path, MAX_SYMBOL_INDEX_FILE_BYTES, &mut read_buf)
            || looks_minified_source(&read_buf)
        {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .to_string();
        let same_lang = active_lang.is_some_and(|l| l.is_same_ecosystem(lang));
        for def in extract_file_definitions_with_path(&read_buf, lang, Some(&path)) {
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
        for key in path_identity_keys(path) {
            visited_paths.insert(key);
        }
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
        let mut scanned_files = 0usize;
        for f in ordered_files {
            if scanned_files >= 2_000 {
                break;
            }
            if is_skipped_symbol_file_name(&f.name_lower) {
                continue;
            }
            scanned_files += 1;
            let identity = path_identity_keys(&f.full_path);
            if identity.iter().any(|key| visited_paths.contains(key)) {
                continue;
            }
            if fs::metadata(&f.full_path).is_ok_and(|m| m.len() > MAX_SYMBOL_INDEX_FILE_BYTES) {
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
                if candidate_paths.len() >= 80 {
                    break;
                }
            }
        }
    } else {
        let mut walked_files = 0usize;
        for entry in build_workspace_walker(root).flatten() {
            if walked_files >= 3_000 {
                break;
            }
            if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                continue;
            }
            walked_files += 1;
            let path = entry.path();
            let lang = LanguageId::from_path(path);
            if !lang.supports_symbol_indexing() || (prefer_code_only && !lang.is_code_language()) {
                continue;
            }
            let name_lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if is_skipped_symbol_file_name(&name_lower) {
                continue;
            }
            if fs::metadata(path).is_ok_and(|m| m.len() > MAX_SYMBOL_INDEX_FILE_BYTES) {
                continue;
            }
            let identity = path_identity_keys(path);
            if identity.iter().any(|key| visited_paths.contains(key)) {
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
                if candidate_paths.len() >= 80 {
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

    let mut read_buf = String::with_capacity(32 * 1024);
    for (path, rel, lang) in candidate_paths {
        let remaining = max_hits.saturating_sub(results.len());
        if remaining == 0 {
            break;
        }
        if !read_file_into_scratch(&path, MAX_SYMBOL_INDEX_FILE_BYTES, &mut read_buf)
            || looks_minified_source(&read_buf)
        {
            continue;
        }
        let excl = exclude_pos
            .filter(|(ep, _, _)| paths_same_ci(ep, &path))
            .map(|(_, l, c)| (l, c));
        for hit in find_symbol_references_in_source(&read_buf, lang, target, None, excl, remaining) {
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

fn split_glob_patterns(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut brace_depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in input.char_indices() {
        match ch {
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.saturating_sub(1),
            ',' | ';' if brace_depth == 0 => {
                parts.push(&input[start..idx]);
                start = idx + ch.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

fn compile_file_glob(file_glob: &str) -> Result<Option<GlobSet>> {
    let trimmed = file_glob.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    let mut added = 0usize;
    for raw in split_glob_patterns(trimmed) {
        let pat = raw.trim();
        if pat.is_empty() {
            continue;
        }
        builder.add(Glob::new(pat)?);
        added += 1;
    }
    if added == 0 {
        return Ok(None);
    }
    Ok(Some(builder.build()?))
}

fn path_matches_glob(root: &Path, path: &Path, glob: Option<&GlobSet>) -> bool {
    let Some(glob_set) = glob else {
        return true;
    };
    let rel_slash = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    if glob_set.is_match(&rel_slash) {
        return true;
    }
    path.file_name().is_some_and(|name| glob_set.is_match(name))
}

fn build_search_regex_pattern(pattern: &str, options: &SearchInFilesOptions) -> String {
    let core = if options.use_regex {
        pattern.to_string()
    } else {
        regex::escape(pattern)
    };
    if options.whole_word {
        format!(r"\b(?:{core})\b")
    } else {
        core
    }
}

fn read_text_file_if_eligible(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > MAX_TEXT_SCAN_FILE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn write_file_atomically(path: &Path, content: &str) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{file_name}.{}.{seq}.ide-replace.tmp",
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);

    fs::write(&tmp_path, content.as_bytes())?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

/// 支持大小写敏感、正则、整词边界与 Glob 文件过滤的全局代码搜索 (Find in Files)
pub fn find_in_files_with_options(
    root: &Path,
    pattern: &str,
    options: &SearchInFilesOptions,
    max_hits: usize,
) -> Result<Vec<ContentSearchHit>> {
    if pattern.is_empty() || max_hits == 0 {
        return Ok(Vec::new());
    }

    let glob = compile_file_glob(&options.file_glob)?;
    let regex_pattern = build_search_regex_pattern(pattern, options);
    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(!options.case_sensitive)
        .build(&regex_pattern)?;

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
        if !path_matches_glob(root, &path, glob.as_ref()) {
            continue;
        }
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

/// 全局查找替换 (Replace in Files)，支持 dry-run 预览、Glob 过滤、正则捕获组与原子写回
pub fn replace_in_files(
    root: &Path,
    pattern: &str,
    replacement: &str,
    options: &SearchInFilesOptions,
    dry_run: bool,
) -> Result<ReplaceInFilesSummary> {
    if pattern.is_empty() {
        return Ok(ReplaceInFilesSummary::default());
    }

    let glob = compile_file_glob(&options.file_glob)?;
    let regex_pattern = build_search_regex_pattern(pattern, options);
    let re = RegexBuilder::new(&regex_pattern)
        .case_insensitive(!options.case_sensitive)
        .build()?;

    let mut summary = ReplaceInFilesSummary::default();

    for entry in build_workspace_walker(root).flatten() {
        if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
            continue;
        }
        let path = entry.path().to_path_buf();
        if !path_matches_glob(root, &path, glob.as_ref()) {
            continue;
        }
        let Some(content) = read_text_file_if_eligible(&path) else {
            continue;
        };

        let match_count = re.find_iter(&content).count();
        if match_count == 0 {
            continue;
        }

        summary.files_matched += 1;
        summary.total_replacements += match_count;

        if !dry_run {
            let replaced = if options.use_regex {
                re.replace_all(&content, replacement)
            } else {
                re.replace_all(&content, NoExpand(replacement))
            };
            if replaced.as_ref() != content.as_str() {
                write_file_atomically(&path, replaced.as_ref())?;
                summary.files_modified += 1;
                summary.modified_paths.push(path);
            }
        }
    }

    summary.modified_paths.sort();
    Ok(summary)
}

fn parse_todo_from_comment(comment: &str) -> Option<(TodoTag, String)> {
    let mut s = comment.trim();
    if s.is_empty() {
        return None;
    }

    let mut bracketed = false;
    if let Some(rest) = s.strip_prefix('@') {
        s = rest.trim_start();
    } else if let Some(rest) = s.strip_prefix('[') {
        bracketed = true;
        s = rest.trim_start();
    }

    let word_end = s
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(s.len());
    if word_end == 0 {
        return None;
    }

    let word = &s[..word_end];
    let rest = &s[word_end..];

    // Reject if immediately followed by identifier continuation chars (e.g. TODO_LIST, NOTE2)
    if let Some(next_ch) = rest.chars().next() {
        if next_ch.is_ascii_alphanumeric() || next_ch == '_' {
            return None;
        }
    }

    let (tag, is_uppercase) = match word {
        "TODO" => (TodoTag::Todo, true),
        "FIXME" => (TodoTag::Fixme, true),
        "HACK" => (TodoTag::Hack, true),
        "BUG" => (TodoTag::Bug, true),
        "NOTE" => (TodoTag::Note, true),
        _ => match word.to_ascii_uppercase().as_str() {
            "TODO" => (TodoTag::Todo, false),
            "FIXME" => (TodoTag::Fixme, false),
            "HACK" => (TodoTag::Hack, false),
            "BUG" => (TodoTag::Bug, false),
            "NOTE" => (TodoTag::Note, false),
            _ => return None,
        },
    };

    let mut tail = rest;
    if bracketed {
        tail = tail.trim_start().strip_prefix(']')?;
    }

    if !is_uppercase {
        // Lowercase/mixed-case tags require an explicit delimiter (`:` or `(` or `[tag]`)
        // to avoid matching normal prose like `// Note that this is fine`.
        let starts_delim = bracketed
            || tail.starts_with(':')
            || tail.starts_with('(');
        if !starts_delim {
            return None;
        }
    }

    let mut msg = tail.trim_start();
    if let Some(after_colon) = msg.strip_prefix(':') {
        msg = after_colon.trim_start();
    } else if let Some(after_dash) = msg.strip_prefix('-') {
        if after_dash.is_empty() || after_dash.starts_with(char::is_whitespace) {
            msg = after_dash.trim_start();
        }
    }

    Some((tag, msg.trim_end().to_string()))
}

fn skip_rust_char_literal(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if start + 2 >= bytes.len() || bytes[start] != b'\'' {
        return None;
    }
    if bytes[start + 1] == b'\\' {
        let max_end = (start + 14).min(bytes.len());
        let mut j = start + 2;
        if j < max_end {
            // Skip escaped character (e.g. `\'` or `\\`)
            j += 1;
        }
        while j < max_end {
            if bytes[j] == b'\'' {
                return Some(j + 1);
            }
            if bytes[j] == b'\n' || bytes[j] == b'\r' {
                return None;
            }
            j += 1;
        }
        return None;
    }
    let ch = s[start + 1..].chars().next()?;
    if ch == '\'' || ch == '\n' || ch == '\r' {
        return None;
    }
    let close_idx = start + 1 + ch.len_utf8();
    if close_idx < bytes.len() && bytes[close_idx] == b'\'' {
        Some(close_idx + 1)
    } else {
        None
    }
}

fn scan_line_for_todo(
    line: &str,
    is_rust: bool,
    in_block_comment: &mut bool,
    in_html_comment: &mut bool,
) -> Option<(TodoTag, String)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    if *in_block_comment {
        if let Some(rel_end) = line.find("*/") {
            let seg = line[..rel_end].trim_start().trim_start_matches('*');
            *in_block_comment = false;
            if let Some(found) = parse_todo_from_comment(seg) {
                return Some(found);
            }
            i = rel_end + 2;
        } else {
            let seg = line.trim_start().trim_start_matches('*');
            return parse_todo_from_comment(seg);
        }
    } else if *in_html_comment {
        if let Some(rel_end) = line.find("-->") {
            let seg = &line[..rel_end];
            *in_html_comment = false;
            if let Some(found) = parse_todo_from_comment(seg) {
                return Some(found);
            }
            i = rel_end + 3;
        } else {
            return parse_todo_from_comment(line);
        }
    }

    // Handle standalone block-comment continuation lines (` * TODO: ...`) even if we didn't track opening
    if i == 0 {
        let trimmed = line.trim_start();
        if let Some(after_star) = trimmed.strip_prefix('*') {
            if after_star.is_empty() || after_star.starts_with(char::is_whitespace) {
                let seg = after_star.strip_suffix("*/").unwrap_or(after_star);
                if let Some(found) = parse_todo_from_comment(seg) {
                    return Some(found);
                }
            }
        }
    }

    let mut seen_code_before = false;
    while i < len {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' => {
                i += 1;
            }
            b'"' | b'`' => {
                seen_code_before = true;
                let quote = b;
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' && quote != b'`' {
                        i = (i + 2).min(len);
                    } else if bytes[i] == quote {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                seen_code_before = true;
                if is_rust {
                    if let Some(next_i) = skip_rust_char_literal(line, i) {
                        i = next_i;
                    } else {
                        i += 1;
                    }
                } else {
                    i += 1;
                    while i < len {
                        if bytes[i] == b'\\' {
                            i = (i + 2).min(len);
                        } else if bytes[i] == b'\'' {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                }
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'/' => {
                let seg = line[i + 2..].trim_start_matches(['/', '!']);
                return parse_todo_from_comment(seg);
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                let after = &line[i + 2..];
                if let Some(rel_end) = after.find("*/") {
                    let seg = after[..rel_end].trim_start_matches(['*', '!']);
                    if let Some(found) = parse_todo_from_comment(seg) {
                        return Some(found);
                    }
                    i = i + 2 + rel_end + 2;
                    seen_code_before = true;
                } else {
                    *in_block_comment = true;
                    let seg = after.trim_start_matches(['*', '!']);
                    return parse_todo_from_comment(seg);
                }
            }
            b'<' if line[i..].starts_with("<!--") => {
                let after = &line[i + 4..];
                if let Some(rel_end) = after.find("-->") {
                    let seg = &after[..rel_end];
                    if let Some(found) = parse_todo_from_comment(seg) {
                        return Some(found);
                    }
                    i = i + 4 + rel_end + 3;
                    seen_code_before = true;
                } else {
                    *in_html_comment = true;
                    return parse_todo_from_comment(after);
                }
            }
            b'#' if !seen_code_before || (i > 0 && bytes[i - 1].is_ascii_whitespace()) => {
                let seg = line[i + 1..].trim_start_matches('#');
                return parse_todo_from_comment(seg);
            }
            b'-' if i + 1 < len
                && bytes[i + 1] == b'-'
                && (!seen_code_before || (i > 0 && bytes[i - 1].is_ascii_whitespace()))
                && (i + 2 == len
                    || bytes[i + 2].is_ascii_whitespace()
                    || bytes[i + 2] == b'-') =>
            {
                let seg = line[i + 2..].trim_start_matches('-');
                return parse_todo_from_comment(seg);
            }
            b';' if !seen_code_before => {
                let seg = line[i + 1..].trim_start_matches(';');
                return parse_todo_from_comment(seg);
            }
            _ => {
                seen_code_before = true;
                i += 1;
            }
        }
    }

    None
}

/// 扫描整个工作区代码/文本文件中的注释型 TODO / FIXME / HACK / BUG / NOTE 标记，按相对路径与行号排序返回
pub fn scan_workspace_todos(root: &Path, max_hits: usize) -> Result<Vec<TodoItem>> {
    if max_hits == 0 {
        return Ok(Vec::new());
    }

    let mut items = Vec::new();

    for entry in build_workspace_walker(root).flatten() {
        if items.len() >= max_hits {
            break;
        }
        if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
            continue;
        }
        let path = entry.path().to_path_buf();
        let name_lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if is_skipped_symbol_file_name(&name_lower) {
            continue;
        }
        let Some(content) = read_text_file_if_eligible(&path) else {
            continue;
        };
        if looks_minified_source(&content) {
            continue;
        }

        let relative_path = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let is_rust = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("rs"));

        let mut in_block_comment = false;
        let mut in_html_comment = false;
        for (line_0, line) in content.lines().enumerate() {
            if items.len() >= max_hits {
                break;
            }
            if let Some((tag, text)) =
                scan_line_for_todo(line, is_rust, &mut in_block_comment, &mut in_html_comment)
            {
                items.push(TodoItem {
                    path: path.clone(),
                    relative_path: relative_path.clone(),
                    line_0,
                    tag,
                    text,
                });
            }
        }
    }

    items.sort_by(|a, b| {
        a.relative_path
            .cmp(&b.relative_path)
            .then_with(|| a.line_0.cmp(&b.line_0))
    });
    Ok(items)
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

    #[test]
    fn test_find_in_files_with_options() {
        let tmp = std::env::temp_dir().join("rust_ai_ide_find_options_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();

        fs::write(
            tmp.join("src/engine.rs"),
            "pub fn Alpha() {}\npub fn alpha() {}\npub fn alpha_extra() {}\npub fn run_42() {}\n",
        )
        .unwrap();
        fs::write(
            tmp.join("src/engine.ts"),
            "export function Alpha() {}\nexport function run_99() {}\n",
        )
        .unwrap();

        // Case-sensitive search
        let cs_hits = find_in_files_with_options(
            &tmp,
            "Alpha",
            &SearchInFilesOptions {
                case_sensitive: true,
                use_regex: false,
                whole_word: false,
                file_glob: String::new(),
            },
            50,
        )
        .unwrap();
        assert_eq!(cs_hits.len(), 2);
        assert!(cs_hits.iter().all(|h| h.line_text.contains("Alpha")));

        // Case-insensitive + whole_word + file_glob `*.rs`
        let ww_hits = find_in_files_with_options(
            &tmp,
            "alpha",
            &SearchInFilesOptions {
                case_sensitive: false,
                use_regex: false,
                whole_word: true,
                file_glob: "*.rs".to_string(),
            },
            50,
        )
        .unwrap();
        assert_eq!(ww_hits.len(), 2);
        assert!(ww_hits.iter().all(|h| h.path.ends_with("engine.rs")));
        assert!(!ww_hits.iter().any(|h| h.line_text.contains("alpha_extra")));

        // Regex search with file_glob `*.rs`
        let re_hits = find_in_files_with_options(
            &tmp,
            r"fn\s+run_\d+",
            &SearchInFilesOptions {
                case_sensitive: true,
                use_regex: true,
                whole_word: false,
                file_glob: "*.rs".to_string(),
            },
            50,
        )
        .unwrap();
        assert_eq!(re_hits.len(), 1);
        assert!(re_hits[0].line_text.contains("run_42"));
        assert_eq!(re_hits[0].line_number, 4);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_replace_in_files_dry_run_real_and_regex_capture_groups() {
        let tmp = std::env::temp_dir().join("rust_ai_ide_replace_in_files_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();

        let rs_file = tmp.join("src/lib.rs");
        let ts_file = tmp.join("src/app.ts");
        let bin_file = tmp.join("src/data.bin");

        let original_rs =
            "fn old_alpha() { let old = 1; let older = 2; }\nfn old_beta() {}\n";
        let original_ts = "function old_gamma() { const old = 1; }\n";
        fs::write(&rs_file, original_rs).unwrap();
        fs::write(&ts_file, original_ts).unwrap();
        fs::write(&bin_file, b"old\x00binary\xffold").unwrap();

        // 1. Dry-run preview must NOT modify disk
        let dry_opts = SearchInFilesOptions {
            case_sensitive: true,
            use_regex: false,
            whole_word: true,
            file_glob: "*.rs".to_string(),
        };
        let dry_summary = replace_in_files(&tmp, "old", "fresh", &dry_opts, true).unwrap();
        assert_eq!(dry_summary.files_matched, 1);
        assert_eq!(dry_summary.files_modified, 0);
        assert_eq!(dry_summary.total_replacements, 1);
        assert!(dry_summary.modified_paths.is_empty());
        assert_eq!(fs::read_to_string(&rs_file).unwrap(), original_rs);
        assert_eq!(fs::read_to_string(&ts_file).unwrap(), original_ts);

        // 2. Real whole-word replace respecting `*.rs` glob (skips `*.ts` and `older`)
        let real_summary = replace_in_files(&tmp, "old", "fresh", &dry_opts, false).unwrap();
        assert_eq!(real_summary.files_matched, 1);
        assert_eq!(real_summary.files_modified, 1);
        assert_eq!(real_summary.total_replacements, 1);
        assert_eq!(real_summary.modified_paths, vec![rs_file.clone()]);
        assert_eq!(
            fs::read_to_string(&rs_file).unwrap(),
            "fn old_alpha() { let fresh = 1; let older = 2; }\nfn old_beta() {}\n"
        );
        // Untouched files
        assert_eq!(fs::read_to_string(&ts_file).unwrap(), original_ts);
        assert_eq!(fs::read(&bin_file).unwrap(), b"old\x00binary\xffold");

        // 3. Regex capture group replacement across `*.rs`
        let regex_opts = SearchInFilesOptions {
            case_sensitive: true,
            use_regex: true,
            whole_word: false,
            file_glob: "*.rs".to_string(),
        };
        let regex_summary =
            replace_in_files(&tmp, r"fn\s+old_(\w+)\(\)", "fn next_$1()", &regex_opts, false)
                .unwrap();
        assert_eq!(regex_summary.files_matched, 1);
        assert_eq!(regex_summary.files_modified, 1);
        assert_eq!(regex_summary.total_replacements, 2);
        assert_eq!(
            fs::read_to_string(&rs_file).unwrap(),
            "fn next_alpha() { let fresh = 1; let older = 2; }\nfn next_beta() {}\n"
        );
        // TS file still untouched due to glob
        assert_eq!(fs::read_to_string(&ts_file).unwrap(), original_ts);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_scan_workspace_todos() {
        let tmp = std::env::temp_dir().join("rust_ai_ide_todo_scanner_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();

        fs::write(
            tmp.join("src/a_rust.rs"),
            concat!(
                "pub fn method<'a>(notebook: &'a str) {\n",
                "    // TODO: refactor method signature\n",
                "    let fake = \"// TODO: inside string literal\";\n",
                "    let url = \"https://example.com\"; // NOTE: keep prod url\n",
                "    // Note that this notebook method is normal prose\n",
                "    // TODO_LIST: ignored identifier\n",
                "}\n",
            ),
        )
        .unwrap();

        fs::write(
            tmp.join("src/b_script.js"),
            concat!(
                "const notebook = 'note';\n",
                "/* HACK: temporary polyfill */\n",
                "/*\n",
                " * BUG: off-by-one when empty\n",
                " */\n",
            ),
        )
        .unwrap();

        fs::write(
            tmp.join("src/c_worker.py"),
            concat!(
                "def method():\n",
                "    # FIXME handle timeout gracefully\n",
                "    notebook = 'TODO: not a comment'\n",
            ),
        )
        .unwrap();

        fs::write(
            tmp.join("src/d_view.vue"),
            concat!(
                "<template>\n",
                "  <!-- TODO localize header title -->\n",
                "  <div>notebook method</div>\n",
                "</template>\n",
            ),
        )
        .unwrap();

        assert_eq!(TodoTag::all().len(), 5);
        assert_eq!(TodoTag::Todo.badge(), "TODO");
        assert_eq!(TodoTag::Fixme.badge(), "FIXME");
        assert_eq!(TodoTag::Hack.badge(), "HACK");
        assert_eq!(TodoTag::Bug.badge(), "BUG");
        assert_eq!(TodoTag::Note.badge(), "NOTE");

        let todos = scan_workspace_todos(&tmp, 100).unwrap();
        let summary: Vec<(&str, usize, TodoTag, &str)> = todos
            .iter()
            .map(|t| (t.relative_path.as_str(), t.line_0, t.tag, t.text.as_str()))
            .collect();

        assert_eq!(
            summary,
            vec![
                (
                    "src/a_rust.rs",
                    1,
                    TodoTag::Todo,
                    "refactor method signature"
                ),
                ("src/a_rust.rs", 3, TodoTag::Note, "keep prod url"),
                ("src/b_script.js", 1, TodoTag::Hack, "temporary polyfill"),
                ("src/b_script.js", 3, TodoTag::Bug, "off-by-one when empty"),
                (
                    "src/c_worker.py",
                    1,
                    TodoTag::Fixme,
                    "handle timeout gracefully"
                ),
                ("src/d_view.vue", 1, TodoTag::Todo, "localize header title"),
            ]
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_vue_indexing_skips_lockfiles_minified_and_vite_caches() {
        let tmp = std::env::temp_dir().join("rust_ai_ide_vue_mem_opt_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::create_dir_all(tmp.join(".vite/deps")).unwrap();
        fs::create_dir_all(tmp.join(".output/server")).unwrap();
        fs::create_dir_all(tmp.join("unpackage/dist")).unwrap();
        fs::create_dir_all(tmp.join("public")).unwrap();

        fs::write(
            tmp.join("src/App.vue"),
            concat!(
                "<template><div>{{ count }}</div></template>\n",
                "<script setup lang=\"ts\">\n",
                "const count = ref(0)\n",
                "function bump() {\n",
                "  const localScratch = 42\n",
                "  count.value += localScratch\n",
                "}\n",
                "</script>\n",
            ),
        )
        .unwrap();
        fs::write(
            tmp.join("src/SetupPage.vue"),
            concat!(
                "<template><div>{{ setupState }}</div></template>\n",
                "<script lang=\"ts\">\n",
                "export default {\n",
                "  setup() {\n",
                "    const setupState = ref(1)\n",
                "    function helper() {\n",
                "      const nestedLocal = 99\n",
                "      return nestedLocal\n",
                "    }\n",
                "    return { setupState, helper }\n",
                "  },\n",
                "}\n",
                "</script>\n",
            ),
        )
        .unwrap();
        fs::write(tmp.join(".vite/deps/chunk.js"), "export function cachedChunk() {}\n").unwrap();
        fs::write(tmp.join(".output/server/index.mjs"), "export function nuxtOut() {}\n").unwrap();
        fs::write(tmp.join("unpackage/dist/app.js"), "export function uniOut() {}\n").unwrap();
        fs::write(
            tmp.join("package-lock.json"),
            "{\n  \"name\": \"huge-lock\",\n  \"packages\": {\n    \"foo\": {}\n  }\n}\n",
        )
        .unwrap();
        fs::write(
            tmp.join("public/vendor.min.js"),
            "function a(){const b=1;return b}export function c(){}\n",
        )
        .unwrap();
        fs::write(
            tmp.join("public/logo.svg"),
            "<svg id=\"brand-logo\"><path d=\"M0 0\"/></svg>\n",
        )
        .unwrap();
        let huge_dts = format!(
            "export declare const AutoComp0: any;\n{}",
            "export declare const GeneratedType: string;\n".repeat(2000)
        );
        fs::write(tmp.join("src/components.d.ts"), huge_dts).unwrap();

        let files = index_workspace_files(&tmp);
        // `.vite`, `.output`, `unpackage` cache/build directories are excluded from walking
        assert!(!files.iter().any(|f| f.relative_path.contains(".vite")));
        assert!(!files.iter().any(|f| f.relative_path.contains(".output")));
        assert!(!files.iter().any(|f| f.relative_path.contains("unpackage")));

        // `package-lock.json`, `vendor.min.js`, `logo.svg`, and oversized `components.d.ts` have 0 symbols & 0 definitions
        for skipped_name in ["package-lock.json", "vendor.min.js", "logo.svg", "components.d.ts"] {
            let entry = files.iter().find(|f| f.name == skipped_name).unwrap();
            assert!(entry.symbols.is_empty(), "{skipped_name} should have no indexed symbols");
            assert!(entry.definitions.is_empty(), "{skipped_name} should have no indexed definitions");
        }

        // `App.vue` keeps component + top-level symbols/definitions without local function scratch vars
        let app = files.iter().find(|f| f.name == "App.vue").unwrap();
        assert!(app.definitions.iter().any(|d| d.name == "App"));
        assert!(app.definitions.iter().any(|d| d.name == "count"));
        assert!(app.definitions.iter().any(|d| d.name == "bump"));
        assert!(!app.definitions.iter().any(|d| d.name == "localScratch"));

        // `SetupPage.vue` keeps `setup()` top-level bindings without nested helper locals
        let setup_page = files.iter().find(|f| f.name == "SetupPage.vue").unwrap();
        assert!(setup_page.definitions.iter().any(|d| d.name == "SetupPage"));
        assert!(setup_page.definitions.iter().any(|d| d.name == "setupState"));
        assert!(!setup_page.definitions.iter().any(|d| d.name == "nestedLocal"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
